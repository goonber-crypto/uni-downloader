//! The download queue: one list for HTTP and torrent tasks, saved in SQLite. Starts queued
//! tasks while fewer than `max_active` run, polls the engines once a second and keeps a
//! 10-second rolling speed per task.

use std::{
    collections::VecDeque,
    net::IpAddr,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

use crate::{
    Source,
    db::Db,
    detect_source,
    engine::{
        filename,
        http::{HttpEngine, HttpMeta},
        torrent::{TorrentConfig, TorrentEngine, TorrentMeta},
        trackers,
    },
    net::{
        NetStatus, Route, WarpStatus,
        speed::{self, SlowCause},
        tunnel::{
            self, TunnelConfig, TunnelHandle,
            keys::{self, StoredSecret},
            parse_wg_conf, warp_account,
        },
        warp::{self, Debounce},
        watchdog::{self, Change, Watchdog},
    },
    task::{Progress, StallReason, State, Task},
};

pub const DEFAULT_MAX_ACTIVE: usize = 3;
const SPEED_WINDOW: Duration = Duration::from_secs(10);
/// How often a running task's byte count is written to the database.
const SAVE_DONE_EVERY: Duration = Duration::from_secs(5);

struct Entry {
    task: Task,
    samples: VecDeque<(Instant, u64)>,
    saved_state: State,
    saved_done: u64,
    saved_at: Instant,
    /// Since when the task runs under the speed floor.
    slow_since: Option<Instant>,
}

impl Entry {
    fn new(task: Task) -> Self {
        Entry {
            saved_state: task.state.clone(),
            saved_done: task.done,
            saved_at: Instant::now(),
            samples: VecDeque::new(),
            slow_since: None,
            task,
        }
    }

    fn apply(&mut self, p: Progress, now: Instant) {
        if self.samples.back().is_some_and(|&(_, r)| p.received < r) {
            self.samples.clear(); // the engine restarted its count
        }
        self.task.state = p.state;
        self.task.done = p.done;
        if p.total.is_some() {
            self.task.total = p.total;
        }
        if let Some(name) = p.name {
            self.task.name = name;
        }
        self.samples.push_back((now, p.received));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > SPEED_WINDOW)
        {
            self.samples.pop_front();
        }
        self.task.speed_bps = match (self.samples.front(), self.samples.back()) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                ((b.1 - a.1) as f64 / b.0.duration_since(a.0).as_secs_f64()) as u64
            }
            _ => 0,
        };
    }

    fn set_state(&mut self, state: State) {
        if !state.is_active() && state != State::Seeding {
            self.task.speed_bps = 0;
            self.samples.clear();
        }
        self.task.state = state;
    }

    fn needs_save(&self, now: Instant) -> bool {
        self.task.state != self.saved_state
            || (self.task.done != self.saved_done
                && now.duration_since(self.saved_at) >= SAVE_DONE_EVERY)
    }
}

struct Inner {
    db: Db,
    http: HttpEngine,
    /// The torrent session, or why it could not start (HTTP downloads still work).
    torrent: Result<Arc<TorrentEngine>, String>,
    tasks: Mutex<Vec<Entry>>,
    max_active: AtomicUsize,
    /// The download limit in bytes/s for all downloads together, 0 for none (Task 6.3),
    /// and the shares the torrent session and the HTTP engine last got.
    down_limit: AtomicU64,
    down_shares: Mutex<(u64, u64)>,
    net: Net,
}

/// Network state (Phases 3 and 4): the route this session uses, what WARP is doing and
/// the built-in VPN.
struct Net {
    route: Route,
    /// Debounced WARP status; the app forwards changes to the UI.
    warp: watch::Sender<WarpStatus>,
    /// "Only download through WARP" (Task 3.6).
    warp_only: AtomicBool,
    /// All downloads are stopped because the tunnel they must use is down.
    held: AtomicBool,
    upload_cap: Mutex<Option<u64>>,
    /// When the last upload measurement started; at most one per hour.
    measured_at: Mutex<Option<Instant>>,
    client: reqwest::Client,
    /// The user chose the built-in VPN (it runs unless the 1.1.1.1 app is on).
    want_tunnel: AtomicBool,
    /// The tunnel settings changed since this session started.
    tunnel_changed: AtomicBool,
    /// Route Tunnel: the built-in VPN, or why it is not running. Without it downloads
    /// stay held; nothing falls back to the direct path.
    tunnel: Result<TunnelHandle, String>,
    /// The proxy every download uses (route Tunnel: the tunnel's SOCKS port).
    proxy: Option<String>,
    /// A client through the tunnel, for the trace page and the upload measurement.
    tunnel_client: Option<reqwest::Client>,
    /// The PC's own address as the trace page sees it without the tunnel.
    direct_ip: Mutex<Option<IpAddr>>,
    /// The leak check saw the PC's own address through the tunnel: everything is held.
    leak: AtomicBool,
    /// When torrents last looked for peers again after a path change.
    reconnected_at: Mutex<Option<Instant>>,
    /// The last line measurement in bytes/s (Task 5.4), and when the last one started.
    line_bps: Mutex<Option<u64>>,
    line_tried: Mutex<Option<Instant>>,
    trackers_tried: Mutex<Option<Instant>>,
    /// The port check on route Direct (Task 5.2): whether a peer has reached us
    /// (`None` until known), and the seconds torrents had peers while it was watched.
    port: Mutex<(Option<bool>, u32)>,
}

impl Net {
    fn new(route: Route, warp: WarpStatus, db: &Db) -> Result<Net> {
        Ok(Net {
            route,
            warp: watch::Sender::new(warp),
            warp_only: AtomicBool::new(db.setting("warp_only")?.as_deref() == Some("true")),
            held: AtomicBool::new(false),
            upload_cap: Mutex::default(),
            measured_at: Mutex::default(),
            client: reqwest::Client::new(),
            want_tunnel: AtomicBool::new(db.setting("route")?.as_deref() == Some("tunnel")),
            tunnel_changed: AtomicBool::new(false),
            tunnel: Err("The built-in VPN is off.".into()),
            proxy: None,
            tunnel_client: None,
            direct_ip: Mutex::default(),
            leak: AtomicBool::new(false),
            reconnected_at: Mutex::default(),
            line_bps: Mutex::new(measured(db, "line_measured").map(|(bps, _)| bps)),
            line_tried: Mutex::default(),
            trackers_tried: Mutex::default(),
            port: Mutex::default(),
        })
    }

    /// Whether the user's choice asks for the built-in VPN now. The route rule: the
    /// 1.1.1.1 app wins, as WARP inside WARP only adds overhead.
    fn wants_tunnel(&self, warp_on: bool) -> bool {
        self.want_tunnel.load(Relaxed) && !warp_on
    }

    /// The built-in VPN runs and answers, and the last leak check passed.
    fn tunnel_ok(&self) -> bool {
        self.tunnel.as_ref().is_ok_and(|t| t.is_up()) && !self.leak.load(Relaxed)
    }
}

/// How often the trace page is read while nothing changes.
const TRACE_EVERY: Duration = Duration::from_secs(30);
/// The kill switch releases only after the tunnel has been back this many seconds.
const RELEASE_AFTER: u32 = warp::HOLD.as_secs() as u32;
const MEASURE_RETRY: Duration = Duration::from_secs(3600);
const LEAK_CHECK_EVERY: Duration = Duration::from_secs(300);
/// The settings a settings file carries (Task 6.4).
const EXPORTED: &[&str] = &[
    "dest",
    "max_active",
    "seed_rules",
    "warp_only",
    "upload_cap",
    "download_limit",
    "route",
];
/// The lowest download limit in bytes/s, and the lowest share of it each engine gets.
const MIN_DOWN_LIMIT: u64 = 100_000;
const MIN_DOWN_SHARE: u64 = 64 << 10;
/// Torrents look for peers again at most this often after path changes.
const RECONNECT_GAP: Duration = Duration::from_secs(30);
/// The proxy downloads get on route Tunnel when the tunnel cannot start: nothing listens
/// there, so every connection fails instead of going out directly.
const DEAD_PROXY: &str = "socks5h://127.0.0.1:9";

/// The app's download list. Cheap to clone.
#[derive(Clone)]
pub struct Queue {
    inner: Arc<Inner>,
}

impl Queue {
    /// Opens (or creates) the queue database in `data_dir` and resumes unfinished tasks.
    /// Checks WARP first: the torrent session is built for the route in use (Task 3.3),
    /// and WARP is then watched for changes.
    pub async fn open(data_dir: &Path) -> Result<Queue> {
        let client = reqwest::Client::new();
        let warp = warp::check(&client, warp::TRACE_URL)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %format!("{e:#}"), "WARP check failed at start");
                WarpStatus {
                    adapter_up: warp::adapter_up().unwrap_or(false),
                    ..WarpStatus::OFF
                }
            });
        let db = Self::open_db(data_dir)?;
        let mut net = Net::new(Route::Direct, warp.clone(), &db)?;
        net.route = match (warp.is_on(), net.wants_tunnel(warp.is_on())) {
            (true, _) => Route::Warp,
            (false, true) => Route::Tunnel,
            (false, false) => Route::Direct,
        };
        let route = net.route;
        let mut cfg = TorrentConfig::for_route(route);
        cfg.public_trackers = public_trackers(&db, cfg.udp_trackers);
        if route == Route::Tunnel {
            *lock(&net.direct_ip) = warp.egress_ip;
            match start_saved_tunnel(&db).await {
                Ok(t) => {
                    net.tunnel_client = Some(proxied_client(&t.proxy_url())?);
                    net.proxy = Some(t.proxy_url());
                    net.tunnel = Ok(t);
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    tracing::error!(error = %e, "built-in VPN did not start; downloads stay held");
                    net.proxy = Some(DEAD_PROXY.into());
                    net.tunnel = Err(e);
                }
            }
            net.held = AtomicBool::new(true); // until the tunnel answers
            cfg.proxy_url = net.proxy.clone();
        }
        if cfg!(target_os = "linux") && net.warp_only.load(Relaxed) && warp.adapter_up {
            cfg.bind_device = Some(warp::ADAPTER.into()); // Task 3.6, where binding works
        }
        let shown = TorrentConfig {
            proxy_url: cfg
                .proxy_url
                .as_ref()
                .map(|_| "(the tunnel's SOCKS port)".into()),
            ..cfg.clone()
        };
        tracing::info!(?route, %warp, cfg = ?shown, "network profile");
        let q = Self::open_inner(db, data_dir, &cfg, net).await?;
        q.inner.apply_upload_cap();
        tokio::spawn(warp_watch(Arc::downgrade(&q.inner), client, warp));
        tokio::spawn(kill_switch(Arc::downgrade(&q.inner)));
        tokio::spawn(network_watch(Arc::downgrade(&q.inner)));
        if route == Route::Tunnel {
            tokio::spawn(leak_watch(Arc::downgrade(&q.inner)));
        }
        Ok(q)
    }

    /// Like `open`, with the torrent session built from `cfg` and no network watching.
    pub async fn open_with(data_dir: &Path, cfg: &TorrentConfig) -> Result<Queue> {
        let db = Self::open_db(data_dir)?;
        let net = Net::new(Route::Direct, WarpStatus::OFF, &db)?;
        Self::open_inner(db, data_dir, cfg, net).await
    }

    fn open_db(data_dir: &Path) -> Result<Db> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating {}", data_dir.display()))?;
        Db::open(&data_dir.join("queue.sqlite3"))
    }

    async fn open_inner(db: Db, data_dir: &Path, cfg: &TorrentConfig, net: Net) -> Result<Queue> {
        let torrent = TorrentEngine::new(db.clone(), data_dir, cfg)
            .await
            .map_err(|e| {
                tracing::error!(error = %format!("{e:#}"), "torrent session did not start");
                format!("Torrents are unavailable: {e:#}")
            });
        Self::build(db, torrent, net).await
    }

    /// Route Tunnel over `tunnel`, HTTP only and without WARP watching (for tests).
    #[cfg(test)]
    pub(crate) async fn open_tunneled(data_dir: &Path, tunnel: TunnelHandle) -> Result<Queue> {
        let db = Self::open_db(data_dir)?;
        let mut net = Net::new(Route::Tunnel, WarpStatus::OFF, &db)?;
        net.tunnel_client = Some(proxied_client(&tunnel.proxy_url())?);
        net.proxy = Some(tunnel.proxy_url());
        net.tunnel = Ok(tunnel);
        net.held = AtomicBool::new(true);
        let q = Self::build(db, Err("Torrents are not available.".into()), net).await?;
        tokio::spawn(kill_switch(Arc::downgrade(&q.inner)));
        Ok(q)
    }

    /// A queue without a torrent session (HTTP only), for tests.
    pub async fn with_db(db: Db) -> Result<Queue> {
        let net = Net::new(Route::Direct, WarpStatus::OFF, &db)?;
        Self::build(db, Err("Torrents are not available.".into()), net).await
    }

    async fn build(db: Db, torrent: Result<Arc<TorrentEngine>, String>, net: Net) -> Result<Queue> {
        let max_active = db
            .setting("max_active")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_ACTIVE);
        let down_limit = db
            .setting("download_limit")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0u64);
        let tasks: Vec<Entry> = db
            .load_tasks()?
            .into_iter()
            .map(|(mut task, _input)| {
                // Tasks that were running when the app closed go back in line.
                if task.state.has_engine() {
                    task.state = State::Queued;
                }
                Entry::new(task)
            })
            .collect();
        if let Ok(t) = &torrent {
            let metas: Vec<TorrentMeta> = tasks
                .iter()
                .filter(|e| !matches!(e.task.source, Source::Http(_)))
                .filter_map(|e| db.meta(e.task.id).ok())
                .collect();
            t.retain(&metas).await;
        }
        let http = HttpEngine::new(db.clone())?;
        if let Some(p) = &net.proxy {
            http.set_proxy(Some(p))?;
        }
        let inner = Arc::new(Inner {
            http,
            torrent,
            db,
            tasks: Mutex::new(tasks),
            max_active: max_active.into(),
            down_limit: down_limit.into(),
            down_shares: Mutex::default(),
            net,
        });
        inner.share_down_limit(&inner.lock());
        tokio::spawn(ticker(Arc::downgrade(&inner)));
        inner.schedule().await;
        Ok(Queue { inner })
    }

    /// Adds one link, magnet or .torrent path, saved into folder `dest`.
    pub async fn add(&self, input: &str, dest: &Path) -> Result<Task> {
        let source = detect_source(input)?;
        // A finished torrent stays in the torrent session, so it cannot be added twice.
        let duplicate = self.inner.lock().iter().any(|e| {
            e.task.source == source
                && !matches!(
                    (&e.task.state, &source),
                    (State::Failed { .. }, _) | (State::Done, Source::Http(_))
                )
        });
        if duplicate {
            bail!("This download is already in the list.");
        }
        let task = Task {
            id: Uuid::new_v4(),
            name: guess_name(&source),
            source,
            dest: dest.to_owned(),
            state: State::Queued,
            total: None,
            done: 0,
            speed_bps: 0,
            slow: None,
        };
        self.inner
            .db
            .insert_task(&task, input.trim().trim_matches('"').trim())?;
        self.inner.lock().push(Entry::new(task.clone()));
        self.inner.schedule().await;
        Ok(task)
    }

    pub async fn pause(&self, id: Uuid) -> Result<()> {
        let task = self.inner.get(id)?;
        let last = match task.state.has_engine() {
            true => self.inner.stop_engine(&task).await,
            false => None,
        };
        if let Some(p) = last.filter(|p| matches!(p.state, State::Done | State::Failed { .. })) {
            // It ended while being stopped: keep the result, or Resume would start over.
            self.inner.update(id, |e| {
                e.apply(p, Instant::now());
                let state = e.task.state.clone();
                e.set_state(state);
            });
        } else if matches!(
            task.state,
            State::Queued | State::Running | State::Stalled { .. } | State::Seeding
        ) {
            self.inner.update(id, |e| e.set_state(State::Paused));
        }
        self.inner.schedule().await;
        Ok(())
    }

    /// Puts a paused or failed task back in line.
    pub async fn resume(&self, id: Uuid) -> Result<()> {
        let task = self.inner.get(id)?;
        if matches!(task.state, State::Paused | State::Failed { .. }) {
            self.inner.update(id, |e| e.set_state(State::Queued));
        }
        self.inner.schedule().await;
        Ok(())
    }

    /// The stall doctor's fix (Task 5.3): a stalled HTTP download tries again now instead
    /// of after its backoff; a torrent looks for peers again.
    pub async fn retry_now(&self, id: Uuid) -> Result<()> {
        let task = self.inner.get(id)?;
        match (&task.source, &self.inner.torrent) {
            (Source::Http(_), _) => self.inner.restart(&[task]).await,
            (_, Ok(t)) => t.reconnect_task(id).await,
            (_, Err(_)) => {}
        }
        Ok(())
    }

    /// Removes a task from the list; with `delete_files`, also deletes what it downloaded.
    pub async fn remove(&self, id: Uuid, delete_files: bool) -> Result<()> {
        let task = self.inner.get(id)?;
        let last = self.inner.stop_engine(&task).await;
        let done = task.state == State::Done || last.is_some_and(|p| p.state == State::Done);
        self.inner.lock().retain(|e| e.task.id != id);
        if let (Source::Magnet(_) | Source::TorrentFile(_), Ok(t)) =
            (&task.source, &self.inner.torrent)
        {
            t.remove(id, delete_files).await?;
        }
        if delete_files && let Source::Http(_) = task.source {
            let meta: HttpMeta = self.inner.db.meta(id)?;
            if let Some(file) = meta.file {
                let _ = std::fs::remove_file(task.dest.join(format!("{file}.part")));
                if done {
                    let _ = std::fs::remove_file(task.dest.join(file));
                }
            }
        }
        self.inner.db.delete_task(id)?;
        self.inner.schedule().await;
        Ok(())
    }

    pub fn list(&self) -> Vec<Task> {
        self.inner.lock().iter().map(|e| e.task.clone()).collect()
    }

    /// A saved app setting (for example the download folder).
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        self.inner.db.setting(key)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.inner.db.set_setting(key, value)
    }

    pub fn max_active(&self) -> usize {
        self.inner.max_active.load(Relaxed)
    }

    pub async fn set_max_active(&self, n: usize) -> Result<()> {
        let n = n.max(1);
        self.inner.db.set_setting("max_active", &n.to_string())?;
        self.inner.max_active.store(n, Relaxed);
        self.inner.schedule().await;
        Ok(())
    }

    pub fn route(&self) -> Route {
        self.inner.net.route
    }

    pub fn warp_status(&self) -> WarpStatus {
        self.inner.warp()
    }

    /// Changes of the (debounced) WARP status.
    pub fn subscribe_warp(&self) -> watch::Receiver<WarpStatus> {
        self.inner.net.warp.subscribe()
    }

    pub fn net_status(&self) -> NetStatus {
        let net = &self.inner.net;
        let warp = self.inner.warp();
        let tunnel_route = net.route == Route::Tunnel;
        NetStatus {
            route: net.route,
            warp_only: net.warp_only.load(Relaxed),
            held: net.held.load(Relaxed),
            peers: self.torrent().map_or(0, |t| t.peers()),
            upload_cap_bps: *lock(&net.upload_cap),
            want_tunnel: net.want_tunnel.load(Relaxed),
            tunnel: net.tunnel.as_ref().ok().map(|t| t.status()),
            tunnel_error: net.tunnel.as_ref().err().filter(|_| tunnel_route).cloned(),
            leak_blocked: net.leak.load(Relaxed),
            port_open: lock(&net.port).0,
            restart_needed: net.wants_tunnel(warp.is_on()) != tunnel_route
                || (tunnel_route && net.tunnel_changed.load(Relaxed)),
            warp,
        }
    }

    /// "Only download through WARP": downloads stop within a second of the WARP adapter
    /// going down and resume once it is back (Task 3.6).
    pub fn set_warp_only(&self, on: bool) -> Result<()> {
        self.inner.db.set_setting("warp_only", &on.to_string())?;
        self.inner.net.warp_only.store(on, Relaxed);
        Ok(())
    }

    /// Turns the built-in VPN on or off. The route is chosen at session start, so this
    /// applies after a restart; `NetStatus::restart_needed` says when one is due.
    pub fn set_want_tunnel(&self, on: bool) -> Result<()> {
        let value = if on { "tunnel" } else { "direct" };
        self.inner.db.set_setting("route", value)?;
        self.inner.net.want_tunnel.store(on, Relaxed);
        Ok(())
    }

    /// Sets the built-in VPN up with a free Cloudflare WARP device and turns it on. The
    /// device is registered once and reused after that (Task 4.6).
    pub async fn tunnel_enable_warp(&self) -> Result<()> {
        let db = &self.inner.db;
        let saved: Option<TunnelConfig> = db
            .setting("warp_tunnel")?
            .and_then(|v| serde_json::from_str(&v).ok());
        let cfg = match saved {
            Some(cfg) if keys::load(&cfg.key_ref)?.is_some() => {
                tracing::info!("reusing the registered WARP device");
                cfg
            }
            _ => {
                let r = warp_account::warp_register(&self.inner.net.client, warp_account::API)
                    .await
                    .context(
                        "Built-in VPN unavailable right now. You can install the free \
                         1.1.1.1 app instead.",
                    )?;
                keys::store(&r.config.key_ref, &r.secret)?;
                db.set_setting("warp_tunnel", &serde_json::to_string(&r.config)?)?;
                db.set_setting("warp_device", &serde_json::to_string(&r.device)?)?;
                tracing::info!(warp_plus = r.device.warp_plus, "registered a WARP device");
                r.config
            }
        };
        self.use_tunnel(&cfg)
    }

    /// Sets the built-in VPN up with the user's own WireGuard file and turns it on.
    pub fn tunnel_import(&self, name: &str, conf_text: &str) -> Result<()> {
        let (mut cfg, key) = parse_wg_conf(name, conf_text)?;
        cfg.key_ref = format!("file-{}", Uuid::new_v4());
        let secret = StoredSecret {
            key,
            warp_token: None,
        };
        keys::store(&cfg.key_ref, &secret)?;
        self.use_tunnel(&cfg)
    }

    /// The name of the built-in VPN's tunnel ("Cloudflare WARP" or the imported file's
    /// name), if one is set up.
    pub fn tunnel_name(&self) -> Result<Option<String>> {
        Ok(self
            .inner
            .db
            .setting("tunnel")?
            .and_then(|v| serde_json::from_str::<TunnelConfig>(&v).ok())
            .map(|c| c.name))
    }

    /// Makes `cfg` the built-in VPN's tunnel and turns the VPN on. The key of a replaced
    /// WireGuard file is deleted; a WARP device's key stays, so it is never registered
    /// twice.
    fn use_tunnel(&self, cfg: &TunnelConfig) -> Result<()> {
        let db = &self.inner.db;
        let old: Option<TunnelConfig> = db
            .setting("tunnel")?
            .and_then(|v| serde_json::from_str(&v).ok());
        db.set_setting("tunnel", &serde_json::to_string(cfg)?)?;
        if old.as_ref().is_none_or(|o| o.key_ref != cfg.key_ref) {
            self.inner.net.tunnel_changed.store(true, Relaxed);
        }
        if let Some(old) = old
            && old.key_ref != cfg.key_ref
            && old.key_ref.starts_with("file-")
        {
            let _ = keys::delete(&old.key_ref);
        }
        self.set_want_tunnel(true)
    }

    /// The user's settings as one JSON object, to move them to another PC (Task 6.4).
    /// Tunnels, keys and measurements stay behind: they belong to this PC.
    pub fn export_settings(&self) -> Result<String> {
        let mut out = serde_json::Map::new();
        for key in EXPORTED {
            if let Some(v) = self.inner.db.setting(key)? {
                out.insert((*key).into(), v.into());
            }
        }
        Ok(serde_json::to_string_pretty(&out)?)
    }

    /// Applies a file from `export_settings`; other keys are ignored. The route applies at
    /// the next start; a built-in VPN must be turned on again on this PC.
    pub async fn import_settings(&self, json: &str) -> Result<()> {
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json)
            .context("This is not a settings file from Uni Downloader.")?;
        for key in EXPORTED {
            let Some(v) = map.get(*key).and_then(|v| v.as_str()) else {
                continue;
            };
            match *key {
                "max_active" => {
                    self.set_max_active(v.parse().context("max_active")?)
                        .await?
                }
                "upload_cap" => self.set_upload_cap(v)?,
                "download_limit" => {
                    self.set_download_limit(v.parse().context("download_limit")?)?
                }
                "warp_only" => self.set_warp_only(v == "true")?,
                "route" => self.set_want_tunnel(v == "tunnel")?,
                "seed_rules" => {
                    let rules = serde_json::from_str(v).context("seed_rules")?;
                    match self.torrent() {
                        Some(t) => t.set_seed_rules(rules)?,
                        None => self.set_setting(key, v)?,
                    }
                }
                _ => self.set_setting(key, v)?,
            }
        }
        Ok(())
    }

    /// Reads the trace page through the current route (Task 4.4).
    pub async fn leak_check(&self) -> Result<WarpStatus> {
        self.inner.leak_check().await
    }

    /// Stops every download because the path it must use is down (shown as "Paused: VPN
    /// down"), or lets them run again. Nothing new starts while held. The kill switch
    /// loop calls this every second, so outside tests the network state decides.
    pub async fn hold(&self, on: bool) {
        self.inner.set_held(on).await
    }

    /// The download limit in bytes/s for all downloads together; 0 means none.
    pub fn download_limit(&self) -> u64 {
        self.inner.down_limit.load(Relaxed)
    }

    /// Sets the download limit in bytes/s (at least 100 KB/s); 0 removes it.
    pub fn set_download_limit(&self, bps: u64) -> Result<()> {
        let bps = if bps == 0 { 0 } else { bps.max(MIN_DOWN_LIMIT) };
        self.inner
            .db
            .set_setting("download_limit", &bps.to_string())?;
        self.inner.down_limit.store(bps, Relaxed);
        self.inner.share_down_limit(&self.inner.lock());
        Ok(())
    }

    /// The user's upload cap choice (see `set_upload_cap`).
    pub fn upload_cap(&self) -> Result<String> {
        Ok(self
            .inner
            .db
            .setting("upload_cap")?
            .unwrap_or_else(|| "auto".into()))
    }

    /// Upload cap: "auto" (80% of the measured tunnel upload while WARP is on), "off", or
    /// a number of bytes per second.
    pub fn set_upload_cap(&self, cap: &str) -> Result<()> {
        if !matches!(cap, "auto" | "off") && cap.parse::<u64>().is_err() {
            bail!("The upload cap must be auto, off or a number of bytes per second.");
        }
        self.inner.db.set_setting("upload_cap", cap)?;
        self.inner.apply_upload_cap();
        Ok(())
    }

    /// Stops all engines and saves offsets, keeping each task's state so it resumes on
    /// the next start. Call before the app exits.
    pub async fn shutdown(&self) {
        let active: Vec<Task> = self
            .list()
            .into_iter()
            .filter(|t| t.state.has_engine())
            .collect();
        for task in &active {
            self.inner.stop_engine(task).await;
        }
        for e in self.inner.lock().iter_mut() {
            let _ = self.inner.db.save_progress(&e.task);
            e.saved_state = e.task.state.clone();
        }
    }

    pub fn http(&self) -> &HttpEngine {
        &self.inner.http
    }

    pub fn torrent(&self) -> Option<&Arc<TorrentEngine>> {
        self.inner.torrent.as_ref().ok()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A saved measurement: bytes/s and the Unix time it was taken.
fn measured(db: &Db, key: &str) -> Option<(u64, u64)> {
    let v = db.setting(key).ok().flatten()?;
    let (bps, at) = v.split_once(',')?;
    Some((bps.parse().ok()?, at.parse().ok()?))
}

/// The measurement is missing or a day old.
fn stale(db: &Db, key: &str) -> bool {
    measured(db, key)
        .is_none_or(|(_, at)| unix_now().saturating_sub(at) >= speed::MEASURE_EVERY.as_secs())
}

/// The setting that holds the downloaded public tracker list for a route kind.
fn trackers_key(udp: bool) -> &'static str {
    if udp {
        "public_trackers"
    } else {
        "public_trackers_https"
    }
}

/// The public trackers for a new torrent session: the last downloaded list, else the
/// built-in one.
fn public_trackers(db: &Db, udp: bool) -> Vec<String> {
    db.setting(trackers_key(udp))
        .ok()
        .flatten()
        .map(|v| trackers::parse_public(&v, udp))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| trackers::PUBLIC.iter().map(|t| t.to_string()).collect())
}

/// True at most once an hour, so a failing measurement is not retried in a loop.
fn first_try_in_a_while(tried: &Mutex<Option<Instant>>) -> bool {
    let mut at = lock(tried);
    if at.is_some_and(|t| t.elapsed() < MEASURE_RETRY) {
        return false;
    }
    *at = Some(Instant::now());
    true
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        lock(&self.tasks)
    }

    fn warp(&self) -> WarpStatus {
        self.net.warp.borrow().clone()
    }

    /// Stops every download (state "Paused: VPN down") or lets them run again.
    async fn set_held(&self, held: bool) {
        if self.net.held.swap(held, Relaxed) == held {
            return;
        }
        let vpn_down = State::Stalled {
            reason: StallReason::VpnDown,
        };
        if held {
            let active: Vec<Task> = self
                .lock()
                .iter()
                .filter(|e| e.task.state.has_engine())
                .map(|e| e.task.clone())
                .collect();
            tracing::warn!(tasks = active.len(), "tunnel down: holding downloads");
            for t in &active {
                self.stop_engine(t).await;
                self.update(t.id, |e| e.set_state(vpn_down.clone()));
            }
        } else {
            tracing::info!("tunnel back: releasing downloads");
            let ids: Vec<Uuid> = self
                .lock()
                .iter()
                .filter(|e| e.task.state == vpn_down)
                .map(|e| e.task.id)
                .collect();
            for id in ids {
                self.update(id, |e| e.set_state(State::Queued));
            }
            self.schedule().await;
        }
    }

    async fn on_warp_change(&self, new: WarpStatus) {
        let old = self.net.warp.send_replace(new.clone());
        let ip_changed = old.egress_ip != new.egress_ip;
        tracing::info!(%old, %new, ip_changed, "WARP status changed");
        // A new egress address or a tunnel that came back means every peer connection
        // died (Task 3.5).
        let path_changed = (old.state, old.egress_ip, &old.colo)
            != (new.state, new.egress_ip, &new.colo)
            || (!old.adapter_up && new.adapter_up);
        if path_changed {
            self.recover_peers().await;
        }
        if old.is_on() != new.is_on() {
            self.apply_upload_cap();
        }
    }

    /// The path to the internet changed (Task 5.1): stalled HTTP downloads try again now
    /// instead of after their backoff, and torrents find their peers again.
    async fn on_network_change(&self, change: Change) {
        tracing::info!(?change, "network changed");
        let stalled: Vec<Task> = self
            .lock()
            .iter()
            .filter(|e| matches!(e.task.source, Source::Http(_)))
            .filter(|e| matches!(e.task.state, State::Stalled { reason } if reason != StallReason::VpnDown))
            .map(|e| e.task.clone())
            .collect();
        self.restart(&stalled).await;
        self.recover_peers().await;
    }

    /// After a path change: the built-in VPN shakes hands again from the new path (its
    /// peers are unchanged); otherwise every peer connection died (Task 3.5) and
    /// torrents look for peers again, at most once per change burst, as the WARP watcher
    /// and the network watchdog often see the same change.
    async fn recover_peers(&self) {
        if let Ok(tunnel) = &self.net.tunnel {
            tunnel.kick();
            return;
        }
        let Ok(t) = &self.torrent else { return };
        if self.net.held.load(Relaxed) {
            return;
        }
        {
            let mut at = lock(&self.net.reconnected_at);
            if at.is_some_and(|t| t.elapsed() < RECONNECT_GAP) {
                return;
            }
            *at = Some(Instant::now());
        }
        t.reconnect_all().await;
    }

    /// Starts these downloads again at once; HTTP ones continue from their saved offsets.
    async fn restart(&self, tasks: &[Task]) {
        for t in tasks.iter().filter(|t| t.state.is_active()) {
            self.stop_engine(t).await;
            self.update(t.id, |e| e.set_state(State::Queued));
        }
        self.schedule().await;
    }

    /// Sets the torrent upload cap from the user's choice, else from the measurement
    /// while WARP (or the built-in VPN) carries the traffic (Task 3.4).
    fn apply_upload_cap(&self) {
        let Ok(t) = &self.torrent else { return };
        let choice = self.db.setting("upload_cap").ok().flatten();
        let tunnel = self.warp().is_on() || self.net.route == Route::Tunnel;
        let cap = match choice.as_deref().map(|c| (c, c.parse::<u64>())) {
            Some(("off", _)) => None,
            Some((_, Ok(n))) => Some(n),
            _ if tunnel => {
                measured(&self.db, "upload_measured").map(|(bps, _)| speed::upload_cap(bps))
            }
            _ => None,
        };
        t.set_upload_cap(cap);
        if *lock(&self.net.upload_cap) != cap {
            tracing::info!(?cap, "upload cap");
        }
        *lock(&self.net.upload_cap) = cap;
    }

    /// Measures the tunnel upload once a day while WARP is on. A failed measurement keeps
    /// the last cap and is retried after an hour.
    fn measure_upload_if_due(self: &Arc<Self>) {
        let auto = self
            .db
            .setting("upload_cap")
            .ok()
            .flatten()
            .is_none_or(|c| c == "auto");
        let tunneled = self.warp().is_on() || self.net.tunnel_ok();
        if !(auto
            && tunneled
            && stale(&self.db, "upload_measured")
            && first_try_in_a_while(&self.net.measured_at))
        {
            return;
        }
        let inner = self.clone();
        let client = match &self.net.tunnel_client {
            Some(c) => c.clone(),
            None => self.net.client.clone(),
        };
        tokio::spawn(async move {
            match speed::measure_upload(&client, speed::UP_URL).await {
                Ok(bps) => {
                    tracing::info!(bps, "measured tunnel upload");
                    let v = format!("{bps},{}", unix_now());
                    if let Err(e) = inner.db.set_setting("upload_measured", &v) {
                        tracing::warn!(error = %e, "could not save the upload measurement");
                    }
                    inner.apply_upload_cap();
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "upload measurement failed"),
            }
        });
    }

    /// Measures the line once a day through the route in use, while nothing downloads
    /// (Task 5.4): the speed floor check compares downloads with it.
    fn measure_line_if_due(self: &Arc<Self>) {
        let idle = !self.lock().iter().any(|e| e.task.state.is_active());
        let path_ok = self.net.route != Route::Tunnel || self.net.tunnel_ok();
        if !(idle
            && path_ok
            && stale(&self.db, "line_measured")
            && first_try_in_a_while(&self.net.line_tried))
        {
            return;
        }
        let inner = self.clone();
        let client = self
            .net
            .tunnel_client
            .clone()
            .unwrap_or_else(|| self.net.client.clone());
        tokio::spawn(async move {
            match speed::measure_download(&client, speed::DOWN_URL).await {
                Ok(bps) => {
                    tracing::info!(bps, "measured the line");
                    *lock(&inner.net.line_bps) = Some(bps);
                    let v = format!("{bps},{}", unix_now());
                    if let Err(e) = inner.db.set_setting("line_measured", &v) {
                        tracing::warn!(error = %e, "could not save the line measurement");
                    }
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "line measurement failed"),
            }
        });
    }

    /// Downloads the public tracker list for this route once a day (Task 5.3). It
    /// applies at the next start, as librqbit takes it as a session option.
    fn refresh_trackers_if_due(self: &Arc<Self>) {
        let udp = self.net.route != Route::Tunnel;
        let key = trackers_key(udp);
        let fresh = self
            .db
            .setting(key)
            .ok()
            .flatten()
            .and_then(|v| v.lines().next()?.parse::<u64>().ok())
            .is_some_and(|at| unix_now().saturating_sub(at) < speed::MEASURE_EVERY.as_secs());
        let path_ok = udp || self.net.tunnel_ok();
        if fresh || !path_ok || !first_try_in_a_while(&self.net.trackers_tried) {
            return;
        }
        let inner = self.clone();
        let client = self
            .net
            .tunnel_client
            .clone()
            .unwrap_or_else(|| self.net.client.clone());
        tokio::spawn(async move {
            let got = async {
                let text = client
                    .get(trackers::public_list_url(udp))
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await?
                    .error_for_status()?
                    .text()
                    .await?;
                let list = trackers::parse_public(&text, udp);
                anyhow::ensure!(!list.is_empty(), "the tracker list is empty");
                let v = format!("{}\n{}", unix_now(), list.join("\n"));
                inner.db.set_setting(key, &v)?;
                anyhow::Ok(list.len())
            }
            .await;
            match got {
                Ok(n) => tracing::info!(trackers = n, "public tracker list updated"),
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "tracker list update failed"),
            }
        });
    }

    /// The port check (Task 5.2), on route Direct, where UPnP asks the router to forward
    /// the listening port: open once a peer connects in; blocked after 10 minutes of
    /// torrents with peers and none connecting in. Checked every 10 s while peers are up.
    // shortcut: no NAT-PMP/PCP mapping (routers without UPnP stay "blocked"); add it
    // if users report it.
    fn check_port(&self) {
        let Ok(t) = &self.torrent else { return };
        if self.net.route != Route::Direct {
            return;
        }
        let mut port = lock(&self.net.port);
        if port.0 == Some(true) || t.peers() == 0 {
            return;
        }
        port.1 += 1;
        if port.1.is_multiple_of(10) {
            if t.incoming_seen() {
                port.0 = Some(true);
                tracing::info!("port check: incoming connections work");
            } else if port.1 >= 600 && port.0.is_none() {
                port.0 = Some(false);
                tracing::info!("port check: no incoming connection in 10 minutes");
            }
        }
    }

    /// Why a running task stays under the speed floor, once it has for 2 minutes.
    fn slow_cause(&self, e: &mut Entry, total_bps: u64, now: Instant) -> Option<SlowCause> {
        if e.task.state != State::Running || e.task.speed_bps >= speed::FLOOR_BPS {
            e.slow_since = None;
            return None;
        }
        if now.duration_since(*e.slow_since.get_or_insert(now)) < speed::SLOW_FOR {
            return None;
        }
        let id = e.task.id;
        let (peers, limited) = match (&e.task.source, &self.torrent) {
            (Source::Http(_), _) => (None, self.http.limited(id)),
            (_, Ok(t)) => (t.task_peers(id), false),
            (_, Err(_)) => (None, false),
        };
        let limit = self.down_limit.load(Relaxed);
        speed::slow_cause(total_bps, limit, *lock(&self.net.line_bps), peers, limited)
    }

    /// Fetches the trace page through the current route. On route Tunnel, an answer
    /// that shows the PC's own address holds everything ("Leak blocked").
    async fn leak_check(&self) -> Result<WarpStatus> {
        let net = &self.net;
        let client = match (net.route, &net.tunnel_client) {
            (Route::Tunnel, Some(c)) => c,
            (Route::Tunnel, None) => bail!("The built-in VPN is not running."),
            _ => &net.client,
        };
        let trace = warp::fetch_trace(client, warp::TRACE_URL).await?;
        if let Ok(t) = &net.tunnel {
            let own = *lock(&net.direct_ip);
            let leaked = trace.egress_ip.is_some() && trace.egress_ip == own;
            if net.leak.swap(leaked, Relaxed) != leaked {
                match leaked {
                    true => tracing::error!(
                        "leak check: the PC's own address showed through the tunnel; holding"
                    ),
                    false => tracing::info!("leak check passed"),
                }
            }
            t.set_exit(trace.clone());
        }
        Ok(trace)
    }

    fn get(&self, id: Uuid) -> Result<Task> {
        self.lock()
            .iter()
            .find(|e| e.task.id == id)
            .map(|e| e.task.clone())
            .context("No such download.")
    }

    /// Changes one task and saves it.
    fn update(&self, id: Uuid, f: impl FnOnce(&mut Entry)) {
        let mut tasks = self.lock();
        if let Some(e) = tasks.iter_mut().find(|e| e.task.id == id) {
            f(e);
            self.save(e, Instant::now());
        }
    }

    fn save(&self, e: &mut Entry, now: Instant) {
        if let Err(err) = self.db.save_progress(&e.task) {
            tracing::warn!(id = %e.task.id, error = %err, "could not save task");
        }
        e.saved_state = e.task.state.clone();
        e.saved_done = e.task.done;
        e.saved_at = now;
    }

    /// Stops the task's engine job; returns its last progress if it had one.
    async fn stop_engine(&self, task: &Task) -> Option<Progress> {
        match (&task.source, &self.torrent) {
            (Source::Http(_), _) => self.http.pause(task.id).await,
            (_, Ok(t)) => t.pause(task.id).await,
            (_, Err(_)) => None,
        }
    }

    fn progress(&self, task: &Task) -> Option<Progress> {
        match (&task.source, &self.torrent) {
            (Source::Http(_), _) => self.http.progress(task.id),
            (_, Ok(t)) => t.progress(task.id),
            (_, Err(_)) => None,
        }
    }

    /// Drops the engine job of a task that finished or failed.
    fn forget(&self, task: &Task) {
        match (&task.source, &self.torrent) {
            (Source::Http(_), _) => self.http.forget(task.id),
            (_, Ok(t)) => t.forget(task.id),
            (_, Err(_)) => {}
        }
    }

    /// Splits the download limit between the torrent session and the HTTP engine by how
    /// many tasks of each kind are downloading, so both together stay under it.
    fn share_down_limit(&self, tasks: &[Entry]) {
        let limit = self.down_limit.load(Relaxed);
        let count = |http: bool| {
            tasks
                .iter()
                .filter(|e| {
                    e.task.state.is_active() && matches!(e.task.source, Source::Http(_)) == http
                })
                .count() as u64
        };
        let (t, h) = (count(false), count(true));
        let share = |n: u64| match (limit, t + h) {
            (0, _) => 0,
            (_, 0) => limit, // nothing downloads yet: whichever starts gets it all
            (_, all) => (limit * n / all).max(MIN_DOWN_SHARE),
        };
        let shares = (share(t), share(h));
        // Only on a change: setting a limit again starts its budget over.
        let mut last = lock(&self.down_shares);
        if last.0 != shares.0
            && let Ok(torrent) = &self.torrent
        {
            torrent.set_download_cap(Some(shares.0).filter(|&b| b > 0));
        }
        if last.1 != shares.1 {
            self.http.set_rate_limit(shares.1);
        }
        *last = shares;
    }

    /// Starts queued tasks while fewer than `max_active` are running.
    async fn schedule(&self) {
        if self.net.held.load(Relaxed) {
            return;
        }
        let to_start: Vec<Task> = {
            let mut tasks = self.lock();
            let max = self.max_active.load(Relaxed);
            let mut active = tasks.iter().filter(|e| e.task.state.is_active()).count();
            let mut out = Vec::new();
            for e in tasks.iter_mut() {
                if active >= max {
                    break;
                }
                if e.task.state == State::Queued {
                    e.set_state(State::Running);
                    self.save(e, Instant::now());
                    active += 1;
                    out.push(e.task.clone());
                }
            }
            out
        };
        for task in to_start {
            match (&task.source, &self.torrent) {
                (Source::Http(url), _) => self.http.start(task.id, url, &task.dest),
                (source, Ok(t)) => t.start(task.id, source, &task.dest),
                (_, Err(error)) => self.update(task.id, |e| {
                    e.set_state(State::Failed {
                        error: error.clone(),
                    })
                }),
            }
        }
    }

    async fn tick(&self) {
        let now = Instant::now();
        {
            let mut tasks = self.lock();
            for e in tasks.iter_mut() {
                if e.task.state.has_engine()
                    && let Some(p) = self.progress(&e.task)
                {
                    e.apply(p, now);
                    if matches!(e.task.state, State::Done | State::Failed { .. }) {
                        self.forget(&e.task);
                        let state = e.task.state.clone();
                        e.set_state(state);
                    }
                }
                if e.needs_save(now) {
                    self.save(e, now);
                }
            }
            let total: u64 = tasks
                .iter()
                .filter(|e| e.task.state == State::Running)
                .map(|e| e.task.speed_bps)
                .sum();
            for e in tasks.iter_mut() {
                e.task.slow = self.slow_cause(e, total, now);
            }
            self.share_down_limit(&tasks);
        }
        self.check_port();
        self.schedule().await;
    }
}

async fn ticker(inner: Weak<Inner>) {
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(inner) = inner.upgrade() else { break };
        inner.tick().await;
    }
}

/// Watches WARP (Task 3.2): the adapter every second, the trace page every 30 s and at
/// once when the adapter changes. A change counts only after it holds for 5 s.
async fn warp_watch(inner: Weak<Inner>, client: reqwest::Client, first: WarpStatus) {
    let mut debounce = Debounce::new(first.clone(), warp::HOLD);
    let mut trace = first;
    let mut fetched = Instant::now();
    let mut fetch_ok = true;
    let mut adapter = warp::adapter_up();
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let now_adapter = warp::adapter_up();
        let since = fetched.elapsed();
        if since >= TRACE_EVERY
            || now_adapter != adapter
            || ((debounce.pending() || !fetch_ok) && since >= warp::HOLD)
        {
            adapter = now_adapter;
            fetched = Instant::now();
            match warp::fetch_trace(&client, warp::TRACE_URL).await {
                Ok(t) => (trace, fetch_ok) = (t, true),
                Err(e) => {
                    fetch_ok = false;
                    tracing::debug!(error = %format!("{e:#}"), "trace failed");
                }
            }
        }
        let mut seen = trace.clone();
        seen.adapter_up = now_adapter.unwrap_or(seen.is_on());
        let Some(inner) = inner.upgrade() else { break };
        if let Some(new) = debounce.feed(seen, Instant::now()) {
            inner.on_warp_change(new).await;
        }
        inner.measure_upload_if_due();
        inner.measure_line_if_due();
        inner.refresh_trackers_if_due();
    }
}

/// The kill switch. On route Tunnel (Tasks 4.4, 4.5) downloads run only while the
/// built-in VPN answers and the leak check passes; elsewhere, with "Only download through
/// WARP" on (Task 3.6), only while the WARP adapter is up. A hold comes within a second;
/// a release only once the path has been back for 5 s (the first one after start at once).
async fn kill_switch(inner: Weak<Inner>) {
    let mut up_for = 0u32;
    let mut released = false;
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(inner) = inner.upgrade() else { break };
        let tunnel = inner.net.route == Route::Tunnel;
        let hold = (tunnel || inner.net.warp_only.load(Relaxed)) && {
            let up = match tunnel {
                true => inner.net.tunnel_ok(),
                false => warp::adapter_up().unwrap_or_else(|| inner.warp().is_on()),
            };
            up_for = if up { up_for.saturating_add(1) } else { 0 };
            let wait = if tunnel && !released {
                1
            } else {
                RELEASE_AFTER
            };
            !up || (inner.net.held.load(Relaxed) && up_for < wait)
        };
        released |= tunnel && !hold;
        inner.set_held(hold).await;
    }
}

/// The network watchdog (Task 5.1): checks the path to the internet every 5 s.
async fn network_watch(inner: Weak<Inner>) {
    let mut dog = Watchdog::new(watchdog::fingerprint(), SystemTime::now());
    let mut every = tokio::time::interval(watchdog::EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await; // the first tick comes at once
    loop {
        every.tick().await;
        let change = dog.feed(watchdog::fingerprint(), SystemTime::now());
        let Some(inner) = inner.upgrade() else { break };
        if let Some(change) = change {
            inner.on_network_change(change).await;
        }
    }
}

/// Route Tunnel (Task 4.4): reads the trace page through the tunnel once it is up and
/// every 5 minutes after that. The PC's own address is read again first, in case it
/// changed.
async fn leak_watch(inner: Weak<Inner>) {
    let mut last: Option<Instant> = None;
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(inner) = inner.upgrade() else { break };
        let up = inner.net.tunnel.as_ref().is_ok_and(|t| t.is_up());
        if !up || last.is_some_and(|t| t.elapsed() < LEAK_CHECK_EVERY) {
            continue;
        }
        last = Some(Instant::now());
        if let Ok(direct) = warp::fetch_trace(&inner.net.client, warp::TRACE_URL).await
            && direct.egress_ip.is_some()
        {
            *lock(&inner.net.direct_ip) = direct.egress_ip;
        }
        match inner.leak_check().await {
            Ok(exit) => tracing::info!(%exit, "leak check"),
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "leak check failed"),
        }
    }
}

/// Starts the built-in VPN from the saved settings and the key in the keychain.
async fn start_saved_tunnel(db: &Db) -> Result<TunnelHandle> {
    let cfg: TunnelConfig = db
        .setting("tunnel")?
        .and_then(|v| serde_json::from_str(&v).ok())
        .context("The built-in VPN is not set up yet. Turn it on in Settings.")?;
    let secret = keys::load(&cfg.key_ref)?.context(
        "The built-in VPN's key is missing from the system keychain. Turn it on again in \
         Settings.",
    )?;
    tunnel::start_tunnel(cfg, secret.key).await
}

fn proxied_client(proxy: &str) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy)?)
        .build()?)
}

/// A name to show until the engine knows the real one.
fn guess_name(source: &Source) -> String {
    match source {
        Source::Http(url) => filename::from_url(url)
            .map(|n| filename::sanitize(&n))
            .unwrap_or_else(|| url.host_str().unwrap_or("download").to_owned()),
        Source::Magnet(m) => Url::parse(m)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "dn")
                    .map(|(_, v)| v.into_owned())
            })
            .unwrap_or_else(|| "Magnet link".into()),
        Source::TorrentFile(p) => p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Torrent".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_follows_received_bytes() {
        let mut e = Entry::new(Task {
            id: Uuid::new_v4(),
            source: Source::Http(Url::parse("http://example.com/f").unwrap()),
            dest: ".".into(),
            name: "f".into(),
            state: State::Running,
            total: None,
            done: 0,
            speed_bps: 0,
            slow: None,
        });
        let p = |done, received| Progress {
            state: State::Running,
            name: None,
            total: None,
            done,
            received,
        };
        let t0 = Instant::now();
        // `done` moves in whole 1 MiB pieces; the speed comes from `received`.
        for s in 0..=12u64 {
            e.apply(p((s / 4) << 20, s * 100_000), t0 + Duration::from_secs(s));
        }
        assert_eq!(e.task.speed_bps, 100_000);
        assert_eq!(e.task.done, 3 << 20);
        // The engine restarted its count (a torrent paused and resumed): no bogus speed.
        e.apply(p(3 << 20, 0), t0 + Duration::from_secs(13));
        assert_eq!(e.task.speed_bps, 0);
        e.apply(p(3 << 20, 50_000), t0 + Duration::from_secs(14));
        assert_eq!(e.task.speed_bps, 50_000);
    }
}
