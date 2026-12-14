//! BitTorrent downloads (Phase 2): librqbit behind the queue. Peer connections stay TCP
//! only (librqbit's default; uTP is never turned on) and UPnP stays off unless the
//! config asks for it (Phase 5 turns it on for the Direct route only).

use std::{
    collections::{HashMap, HashSet},
    net::{Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig,
    ListenerOptions, ManagedTorrent, ManagedTorrentState, PeerConnectionOptions, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash,
    dht::DhtPersistenceConfig,
};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use uuid::Uuid;

use librqbit::storage::StorageFactoryExt;
use librqbit_core::Id20;

use crate::{
    Source,
    db::Db,
    engine::{
        filename,
        parts::{PartsFactory, Registry},
        trackers,
    },
    net::Route,
    task::{Progress, StallReason, State},
};

/// A torrent with no peer for this long shows as stalled (it keeps looking).
const NO_PEERS_AFTER: Duration = Duration::from_secs(60);

/// How the torrent session is built. librqbit takes these at session start, so a change
/// applies at the next start (the route rule in PLAN.md).
#[derive(Debug, Clone)]
pub struct TorrentConfig {
    /// Where peers can connect to us; `None` listens nowhere.
    pub listen: Option<SocketAddr>,
    pub dht: bool,
    /// Local service discovery (multicast on the LAN).
    pub lsd: bool,
    pub upnp: bool,
    /// UDP trackers. librqbit sends them around `proxy_url`, so route Tunnel turns them
    /// off: they are removed from every torrent and magnet before librqbit sees it.
    pub udp_trackers: bool,
    /// `socks5h://user:pass@host:port` for every peer and HTTP tracker connection.
    pub proxy_url: Option<String>,
    /// Network interface to bind to (Linux and macOS only).
    pub bind_device: Option<String>,
    pub peer_limit: Option<usize>,
    pub connect_timeout: Option<Duration>,
    /// Trackers added to every public torrent (Task 5.3); UDP ones are dropped when
    /// `udp_trackers` is off.
    pub public_trackers: Vec<String>,
}

impl TorrentConfig {
    /// The profile for a route (Task 3.3). Through a tunnel no incoming connection reaches
    /// us, so fewer peers are tried and dead ones are given up sooner. On route Tunnel
    /// nothing may leave outside the tunnel's SOCKS port (PLAN.md Phase 4): no DHT (its
    /// UDP socket cannot be given to the tunnel in librqbit 9.1), no UDP trackers, no
    /// LAN discovery, no UPnP and no listening port on the real address.
    pub fn for_route(route: Route) -> Self {
        let tunnel = route != Route::Direct;
        let own = route == Route::Tunnel;
        let base = TorrentConfig::default();
        TorrentConfig {
            // shortcut: starting values from PLAN.md Task 3.3; replace them with the
            // Task 3.1 bench result once it is run.
            peer_limit: tunnel.then_some(100),
            connect_timeout: tunnel.then_some(Duration::from_secs(5)),
            listen: base.listen.filter(|_| !own),
            // Task 5.2: ask the router to forward the port; through a tunnel nothing
            // reaches it anyway.
            upnp: !tunnel,
            dht: !own,
            lsd: !own,
            udp_trackers: !own,
            ..base
        }
    }
}

impl Default for TorrentConfig {
    fn default() -> Self {
        TorrentConfig {
            listen: Some((Ipv6Addr::UNSPECIFIED, 0).into()),
            dht: true,
            lsd: true,
            upnp: false,
            udp_trackers: true,
            proxy_url: None,
            bind_device: None,
            peer_limit: None,
            connect_timeout: None,
            public_trackers: Vec::new(),
        }
    }
}

/// When a finished torrent stops seeding (Task 2.3).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SeedRules {
    /// Stop once uploaded / size reaches this. 0 = do not seed.
    pub ratio: f64,
    /// Stop after this many minutes of seeding, if set.
    pub minutes: Option<u64>,
}

impl Default for SeedRules {
    fn default() -> Self {
        SeedRules {
            ratio: 1.0,
            minutes: None,
        }
    }
}

/// One file of a torrent, for the file picker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentFile {
    pub path: String,
    pub len: u64,
    /// BEP 47 padding file: not a real file, hidden from the user.
    #[serde(default)]
    pub pad: bool,
}

/// What the queue database keeps per torrent task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TorrentMeta {
    pub info_hash: Option<String>,
    pub folder: Option<PathBuf>,
    pub files: Vec<TorrentFile>,
    /// Selected file indices; `None` = all.
    pub only: Option<Vec<usize>>,
    /// Files that did not exist before this task created them, so only these may be
    /// deleted when the user deselects them.
    pub created: Vec<usize>,
}

/// One file with its progress, for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct FileStatus {
    pub index: usize,
    pub path: String,
    pub len: u64,
    pub done: u64,
    pub selected: bool,
}

struct Job {
    handle: Mutex<Option<Arc<ManagedTorrent>>>,
    adding: Mutex<Option<JoinHandle<()>>>,
    error: Mutex<Option<String>>,
    name: Mutex<Option<String>>,
    started: Instant,
    /// Last time the torrent had a live peer (or the start).
    peer_seen: Mutex<Instant>,
    seeding_since: Mutex<Option<Instant>>,
    stopping: AtomicBool,
}

impl Job {
    fn new() -> Arc<Job> {
        Arc::new(Job {
            handle: Mutex::default(),
            adding: Mutex::default(),
            error: Mutex::default(),
            name: Mutex::default(),
            started: Instant::now(),
            peer_seen: Mutex::new(Instant::now()),
            seeding_since: Mutex::default(),
            stopping: AtomicBool::new(false),
        })
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn id20(meta: &TorrentMeta) -> Option<Id20> {
    meta.info_hash.as_deref().and_then(|h| h.parse().ok())
}

fn hash_of(meta: &TorrentMeta) -> Option<TorrentIdOrHash> {
    id20(meta).map(TorrentIdOrHash::Hash)
}

pub struct TorrentEngine {
    session: Arc<Session>,
    parts: Arc<Registry>,
    db: Db,
    jobs: Mutex<HashMap<Uuid, Arc<Job>>>,
    rules: Mutex<SeedRules>,
    udp_trackers: bool,
    /// Held while a torrent is added and while files are picked, so a pick that lands
    /// during the add is not overwritten by the add's older file choice.
    files_lock: tokio::sync::Mutex<()>,
}

impl TorrentEngine {
    /// Starts the torrent session. Torrents saved by the last run are restored paused,
    /// so the queue decides which ones run.
    pub async fn new(db: Db, data_dir: &Path, cfg: &TorrentConfig) -> Result<Arc<Self>> {
        // The session reopens saved torrents while it starts, so their plans come first.
        let parts = Arc::new(Registry::default());
        for (task, _) in db.load_tasks()? {
            let meta: TorrentMeta = db.meta(task.id)?;
            if let (Some(hash), Some(folder)) = (id20(&meta), &meta.folder) {
                parts.plan(hash, folder, meta.only.as_deref());
            }
        }
        if !cfg.udp_trackers {
            trackers::strip_saved(&data_dir.join("torrents"))
                .context("removing UDP trackers from saved torrents")?;
        }
        let opts = SessionOptions {
            dht: cfg.dht.then(|| DhtSessionConfig {
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(data_dir.join("dht.json")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(data_dir.join("torrents")),
            }),
            fastresume: true,
            listen: cfg.listen.map(|listen_addr| ListenerOptions {
                listen_addr,
                enable_upnp_port_forwarding: cfg.upnp,
                ..Default::default() // TCP only
            }),
            connect: Some(ConnectionOptions {
                proxy_url: cfg.proxy_url.clone(),
                enable_tcp: true,
                peer_opts: Some(PeerConnectionOptions {
                    connect_timeout: cfg.connect_timeout,
                    ..Default::default()
                }),
            }),
            default_storage_factory: Some(PartsFactory::new(parts.clone()).boxed()),
            disable_local_service_discovery: !cfg.lsd,
            bind_device_name: cfg.bind_device.clone(),
            peer_limit: cfg.peer_limit,
            trackers: trackers::parse_public(&cfg.public_trackers.join("\n"), cfg.udp_trackers)
                .iter()
                .filter_map(|t| t.parse().ok())
                .collect(),
            ..Default::default()
        };
        let session = Session::new_with_opts(data_dir.join("torrent-files"), opts)
            .await
            .context("starting the torrent session")?;
        let restored: Vec<Arc<ManagedTorrent>> =
            session.with_torrents(|it| it.map(|(_, h)| h.clone()).collect());
        for h in restored.iter().filter(|h| !h.is_paused()) {
            if let Err(e) = session.pause(h).await {
                tracing::warn!(error = %e, "could not pause a restored torrent");
            }
        }
        let rules = db
            .setting("seed_rules")?
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        Ok(Arc::new(TorrentEngine {
            session,
            parts,
            db,
            jobs: Mutex::default(),
            rules: Mutex::new(rules),
            udp_trackers: cfg.udp_trackers,
            files_lock: tokio::sync::Mutex::new(()),
        }))
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub fn seed_rules(&self) -> SeedRules {
        *lock(&self.rules)
    }

    pub fn set_seed_rules(&self, rules: SeedRules) -> Result<()> {
        self.db
            .set_setting("seed_rules", &serde_json::to_string(&rules)?)?;
        *lock(&self.rules) = rules;
        Ok(())
    }

    /// Forgets (without deleting files) torrents that no task refers to any more, for
    /// example after a crash between removing a task and saving the session.
    pub async fn retain(&self, metas: &[TorrentMeta]) {
        let keep: HashSet<String> = metas.iter().filter_map(|m| m.info_hash.clone()).collect();
        let orphans: Vec<_> = self.session.with_torrents(|it| {
            it.filter(|(_, h)| !keep.contains(&h.info_hash().as_string()))
                .map(|(id, _)| id)
                .collect()
        });
        for id in orphans {
            let _ = self.session.delete(TorrentIdOrHash::Id(id), false).await;
        }
    }

    /// Starts or resumes a torrent task. Returns at once; a magnet first fetches the
    /// file list from peers.
    pub fn start(self: &Arc<Self>, id: Uuid, source: &Source, dest: &Path) {
        let job = Job::new();
        if let Some(old) = lock(&self.jobs).insert(id, job.clone())
            && let Some(t) = lock(&old.adding).take()
        {
            t.abort();
        }
        let (this, source, dest, j) = (self.clone(), source.clone(), dest.to_owned(), job.clone());
        let task = tokio::spawn(async move {
            if let Err(e) = this.open(id, &source, &dest, &j).await {
                tracing::warn!(%id, error = %format!("{e:#}"), "torrent failed");
                *lock(&j.error) = Some(format!("{e:#}"));
            }
        });
        *lock(&job.adding) = Some(task);
    }

    async fn open(&self, id: Uuid, source: &Source, dest: &Path, job: &Job) -> Result<()> {
        let meta: TorrentMeta = self.db.meta(id)?;
        if let Some(h) = hash_of(&meta).and_then(|h| self.session.get(h)) {
            *lock(&job.name) = h.name();
            *lock(&job.handle) = Some(h.clone());
            if h.is_paused() {
                self.session.unpause(&h).await?;
            }
            // librqbit 9.1: an unpause during the start-up file check is lost when the
            // check began paused, so unpause again once the check is done.
            h.wait_until_initialized().await?;
            if h.with_state(|s| matches!(s, ManagedTorrentState::Paused(_))) {
                self.session.unpause(&h).await?;
            }
            return Ok(());
        }

        let add = match source {
            Source::Magnet(m) if !self.udp_trackers => {
                AddTorrent::from_url(trackers::strip_udp_magnet(m))
            }
            Source::Magnet(m) => AddTorrent::from_url(m.clone()),
            Source::TorrentFile(p) => {
                let data = tokio::fs::read(p)
                    .await
                    .with_context(|| format!("Cannot read the torrent file {}", p.display()))?;
                match self.udp_trackers {
                    true => AddTorrent::from_bytes(data),
                    false => AddTorrent::from_bytes(
                        trackers::strip_udp_torrent(&data)
                            .context("This is not a valid torrent file.")?,
                    ),
                }
            }
            Source::Http(_) => bail!("bug: an HTTP task reached the torrent engine"),
        };
        let only_list = AddTorrentOptions {
            list_only: true,
            ..Default::default()
        };
        let listed = match self.session.add_torrent(add, Some(only_list)).await? {
            AddTorrentResponse::ListOnly(l) => l,
            _ => bail!("bug: list_only added a torrent"),
        };
        let hash = listed.info_hash.as_string();
        if meta.info_hash.as_deref() != Some(&hash)
            && self
                .session
                .get(TorrentIdOrHash::Hash(listed.info_hash))
                .is_some()
        {
            bail!("This torrent is already in the list.");
        }

        let name = listed
            .info
            .name()
            .map(|n| n.into_owned())
            .unwrap_or_else(|| hash.clone());
        *lock(&job.name) = Some(name.clone());
        let files: Vec<TorrentFile> = listed
            .info
            .iter_file_details()
            .map(|fd| TorrentFile {
                path: fd.filename.to_pathbuf().to_string_lossy().into_owned(),
                len: fd.len,
                pad: fd.attrs().padding,
            })
            .collect();
        // Several files go in a folder named after the torrent, like other clients do.
        let folder = match files.iter().filter(|f| !f.pad).count() > 1 {
            true => dest.join(filename::sanitize(&name)),
            false => dest.to_owned(),
        };
        let created = files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.pad && !folder.join(&f.path).exists())
            .map(|(i, _)| i)
            .collect();
        let _files = self.files_lock.lock().await;
        let meta = TorrentMeta {
            info_hash: Some(hash),
            folder: Some(folder.clone()),
            files,
            created,
            only: self.db.meta::<TorrentMeta>(id)?.only, // a pick may have landed meanwhile
        };
        self.db.set_meta(id, &meta)?;
        self.parts
            .plan(listed.info_hash, &folder, meta.only.as_deref());

        let opts = AddTorrentOptions {
            output_folder: Some(folder.to_string_lossy().into_owned()),
            // Existing files are checked and kept, so a re-added torrent resumes.
            overwrite: true,
            only_files: meta.only.clone(),
            initial_peers: Some(listed.seen_peers),
            ..Default::default()
        };
        let handle = self
            .session
            .add_torrent(AddTorrent::from_bytes(listed.torrent_bytes), Some(opts))
            .await?
            .into_handle()
            .context("bug: torrent was not added")?;
        *lock(&job.handle) = Some(handle);
        Ok(())
    }

    pub fn progress(&self, id: Uuid) -> Option<Progress> {
        let job = lock(&self.jobs).get(&id)?.clone();
        let name = lock(&job.name).clone();
        if let Some(error) = lock(&job.error).clone() {
            return Some(Progress {
                state: State::Failed { error },
                name,
                total: None,
                done: 0,
                received: 0,
            });
        }
        let Some(h) = lock(&job.handle).clone() else {
            // Still fetching the file list from peers.
            let state = match job.started.elapsed() > NO_PEERS_AFTER {
                true => State::Stalled {
                    reason: StallReason::NoPeers,
                },
                false => State::Running,
            };
            return Some(Progress {
                state,
                name,
                total: None,
                done: 0,
                received: 0,
            });
        };
        let s = h.stats();
        let peers = s.live.as_ref().map_or(0, |l| l.snapshot.peer_stats.live);
        if peers > 0 || !matches!(s.state, TorrentStatsState::Live) {
            *lock(&job.peer_seen) = Instant::now();
        }
        let state = match s.state {
            TorrentStatsState::Error => State::Failed {
                error: s.error.unwrap_or_else(|| "Torrent error".into()),
            },
            _ if s.finished => self.seed_state(&job, &h, s.uploaded_bytes, s.total_bytes),
            _ if lock(&job.peer_seen).elapsed() > NO_PEERS_AFTER => State::Stalled {
                reason: StallReason::NoPeers,
            },
            _ => State::Running,
        };
        Some(Progress {
            state,
            name: h.name().or(name),
            total: Some(s.total_bytes),
            done: s.progress_bytes,
            // Counted per chunk as it is written; librqbit's own speed uses it too.
            received: s.live.as_ref().map_or(0, |l| l.snapshot.fetched_bytes),
        })
    }

    /// Seeding until the rules say stop, then pauses the torrent and reports Done.
    fn seed_state(&self, job: &Job, h: &Arc<ManagedTorrent>, uploaded: u64, total: u64) -> State {
        let since = *lock(&job.seeding_since).get_or_insert_with(Instant::now);
        let rules = self.seed_rules();
        let ratio_met = uploaded as f64 >= rules.ratio * total as f64;
        let time_met = rules
            .minutes
            .is_some_and(|m| since.elapsed() >= Duration::from_secs(m * 60));
        // `stopping`, not `is_paused`: a reconnect pauses for a moment too.
        if !(ratio_met || time_met || job.stopping.load(Relaxed)) {
            return State::Seeding;
        }
        if !h.is_paused() && !job.stopping.swap(true, Relaxed) {
            let (session, h) = (self.session.clone(), h.clone());
            tokio::spawn(async move {
                if let Err(e) = session.pause(&h).await {
                    tracing::warn!(error = %e, "could not stop seeding");
                }
            });
        }
        State::Done
    }

    /// Stops a torrent task. Returns its last progress.
    pub async fn pause(&self, id: Uuid) -> Option<Progress> {
        let last = self.progress(id);
        let job = lock(&self.jobs).remove(&id)?;
        let adding = lock(&job.adding).take();
        if let Some(t) = adding {
            t.abort();
            let _ = t.await;
        }
        // The add may have reached the session just before the abort.
        let h = lock(&job.handle).clone().or_else(|| {
            let meta: TorrentMeta = self.db.meta(id).ok()?;
            self.session.get(hash_of(&meta)?)
        });
        if let Some(h) = h.filter(|h| !h.is_paused())
            && let Err(e) = self.session.pause(&h).await
        {
            tracing::warn!(%id, error = %e, "could not pause torrent");
        }
        last
    }

    /// Makes every running torrent look for peers again at once, after the path to the
    /// internet changed (WARP reconnected, new egress IP): the old connections are dead.
    pub async fn reconnect_all(&self) {
        let handles: Vec<_> = lock(&self.jobs)
            .values()
            .filter_map(|j| lock(&j.handle).clone())
            .filter(|h| !h.is_paused())
            .collect();
        tracing::info!(torrents = handles.len(), "reconnecting to peers");
        for h in handles {
            self.reconnect(&h).await;
        }
    }

    /// One torrent looks for peers again (the stall doctor's fix, Task 5.3).
    pub async fn reconnect_task(&self, id: Uuid) {
        let h = lock(&self.jobs)
            .get(&id)
            .and_then(|j| lock(&j.handle).clone());
        if let Some(h) = h.filter(|h| !h.is_paused()) {
            self.reconnect(&h).await;
        }
    }

    async fn reconnect(&self, h: &Arc<ManagedTorrent>) {
        // shortcut: librqbit 9.1 has no public re-announce, so a pause/unpause restarts
        // the tracker and DHT search; use the upstream method from docs/upstream.md
        // once it exists.
        if let Err(e) = self.session.pause(h).await {
            tracing::warn!(error = %e, "reconnect: pause failed");
            return;
        }
        if let Err(e) = self.session.unpause(h).await {
            tracing::warn!(error = %e, "reconnect: unpause failed");
        }
    }

    /// Caps total upload in bytes/s; `None` removes the cap.
    pub fn set_upload_cap(&self, bps: Option<u64>) {
        let bps = bps.and_then(|b| NonZeroU32::new(b.min(u32::MAX.into()) as u32));
        self.session.ratelimits.set_upload_bps(bps);
    }

    /// Caps total download in bytes/s; `None` removes the cap. librqbit fails a block
    /// request that does not fit into one second of the cap, so keep it above 16 KiB/s.
    pub fn set_download_cap(&self, bps: Option<u64>) {
        let bps = bps.and_then(|b| NonZeroU32::new(b.min(u32::MAX.into()) as u32));
        self.session.ratelimits.set_download_bps(bps);
    }

    /// Whether a live peer of a running torrent reached us through our listening port
    /// (the port check, Task 5.2).
    pub fn incoming_seen(&self) -> bool {
        lock(&self.jobs)
            .values()
            .filter_map(|j| lock(&j.handle).clone())
            .filter_map(|h| h.live())
            .any(|l| {
                l.per_peer_stats_snapshot(Default::default())
                    .peers
                    .values()
                    .any(|p| p.counters.incoming_connections > 0)
            })
    }

    /// Live peer connections of one torrent task, once it runs.
    pub fn task_peers(&self, id: Uuid) -> Option<u32> {
        let h = lock(&self.jobs)
            .get(&id)
            .and_then(|j| lock(&j.handle).clone())?;
        h.stats().live.map(|l| l.snapshot.peer_stats.live)
    }

    /// Live peer connections over all running torrents.
    pub fn peers(&self) -> u32 {
        lock(&self.jobs)
            .values()
            .filter_map(|j| lock(&j.handle).clone())
            .filter_map(|h| h.stats().live.map(|l| l.snapshot.peer_stats.live))
            .sum()
    }

    /// Drops a job that finished or failed (the torrent stays in the session).
    pub fn forget(&self, id: Uuid) {
        lock(&self.jobs).remove(&id);
    }

    /// Removes the torrent from the session; with `delete_files`, deletes its files.
    pub async fn remove(&self, id: Uuid, delete_files: bool) -> Result<()> {
        self.pause(id).await;
        let meta: TorrentMeta = self.db.meta(id)?;
        if let Some(hash) = id20(&meta) {
            if self.session.get(TorrentIdOrHash::Hash(hash)).is_some() {
                self.session
                    .delete(TorrentIdOrHash::Hash(hash), delete_files)
                    .await?;
            }
            self.parts.forget(&hash);
            // The parts file holds only bytes of files that were not picked.
            if let Some(folder) = &meta.folder {
                let _ = std::fs::remove_file(Registry::parts_path(folder, &hash));
                if delete_files {
                    let _ = std::fs::remove_dir(folder); // only if empty
                }
            }
        }
        Ok(())
    }

    /// Picks which files of a torrent to download (Task 2.2). A file that was not
    /// picked never appears on disk; one unpicked before any piece of it finished is
    /// taken off the disk again.
    pub async fn set_files(&self, id: Uuid, picked: &[usize]) -> Result<()> {
        let _files = self.files_lock.lock().await;
        let mut meta: TorrentMeta = self.db.meta(id)?;
        let real: Vec<usize> = (0..meta.files.len())
            .filter(|&i| !meta.files[i].pad)
            .collect();
        if real.is_empty() {
            bail!("The file list is not known yet.");
        }
        let new: HashSet<usize> = picked
            .iter()
            .copied()
            .filter(|i| real.contains(i))
            .collect();
        if new.is_empty() {
            bail!("Pick at least one file.");
        }
        let old: HashSet<usize> = match &meta.only {
            Some(o) => o.iter().copied().collect(),
            None => real.iter().copied().collect(),
        };
        let h = hash_of(&meta).and_then(|h| self.session.get(h));
        if h.as_ref()
            .is_some_and(|h| h.with_state(|s| matches!(s, ManagedTorrentState::Initializing(_))))
        {
            bail!("The files are being checked. Try again in a moment.");
        }
        meta.only = (new.len() < real.len()).then(|| {
            let mut v: Vec<usize> = new.iter().copied().collect();
            v.sort_unstable();
            v
        });
        self.db.set_meta(id, &meta)?;
        let (Some(hash), Some(folder)) = (id20(&meta), &meta.folder) else {
            return Ok(()); // applies when the torrent opens
        };
        self.parts.plan(hash, folder, meta.only.as_deref());
        let Some(h) = h else { return Ok(()) };
        if let Some(files) = self.parts.files(&hash) {
            for &i in new.difference(&old) {
                files.pick(i)?;
            }
            let progress = h.stats().file_progress;
            for &i in old.difference(&new) {
                if meta.created.contains(&i) && progress.get(i).copied().unwrap_or(0) == 0 {
                    files.park(i)?;
                }
            }
        }
        self.session.update_only_files(&h, &new).await
    }

    /// Files of a torrent task with their progress, once the file list is known.
    pub fn files(&self, id: Uuid) -> Result<Vec<FileStatus>> {
        let meta: TorrentMeta = self.db.meta(id)?;
        let progress = hash_of(&meta)
            .and_then(|h| self.session.get(h))
            .map(|h| h.stats().file_progress)
            .unwrap_or_default();
        Ok(meta
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.pad)
            .map(|(i, f)| FileStatus {
                index: i,
                path: f.path.clone(),
                len: f.len,
                done: progress.get(i).copied().unwrap_or(0),
                selected: meta.only.as_ref().is_none_or(|o| o.contains(&i)),
            })
            .collect())
    }
}
