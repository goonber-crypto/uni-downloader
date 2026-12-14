//! HTTP/HTTPS engine (Tasks 1.2-1.4).
//!
//! A download first asks the server for byte 0 only (`Range: bytes=0-0`). If ranges work
//! and the size is known, the file is split into segments, each fetched over its own TCP
//! connection. When a connection finishes its segment it takes part of the segment that
//! would finish last (work stealing), sized by the two connections' speeds so both should
//! finish together. Near the end, an idle connection races that segment from where it
//! stands, so one slow connection never holds up the finish. Offsets are saved every 2 s, so a restart resumes. Requests carry `If-Range`,
//! so a server whose file changed sends the whole file, which restarts the download
//! instead of producing a corrupt one.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use reqwest::{
    Client, StatusCode,
    header::{self, HeaderMap},
};
use serde::{Deserialize, Serialize};
use tokio::{
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use url::Url;
use uuid::Uuid;

use super::filename;
use crate::{
    db::{Db, SegmentRow},
    task::{Progress, StallReason, State},
};

pub const DEFAULT_CONNECTIONS: usize = 8;
pub const MAX_CONNECTIONS: usize = 16;
/// A segment is split only if at least twice this much of it is left. Small, so the last
/// pieces can still be shared out; each split costs one extra request.
const MIN_SPLIT: u64 = 256 << 10;
/// Bytes a connection buffers before each disk write.
const WRITE_BUF: usize = 256 << 10;
/// Longest a connection holds received bytes before writing them. Without it, a slow
/// connection moves progress in 256 KiB steps and the 10-second speed jumps by ~10%.
const FLUSH_EVERY: Duration = Duration::from_millis(500);
const SAVE_EVERY: Duration = Duration::from_secs(2);
const MAX_BACKOFF_SECS: u64 = 60;
/// How long after cutting connections for a busy server before cutting again.
const CUT_COOLDOWN: Duration = Duration::from_secs(5);

type HostLimits = Arc<Mutex<HashMap<String, usize>>>;

const RATE_CREDIT: Duration = Duration::from_millis(100);

/// The download limit all HTTP downloads share (Task 6.3).
#[derive(Default)]
struct RateLimit {
    /// Bytes per second; 0 means no limit.
    bps: AtomicU64,
    /// When the bytes let through so far will all have arrived at the limit.
    free_at: Mutex<Option<Instant>>,
}

impl RateLimit {
    fn set(&self, bps: u64) {
        if self.bps.swap(bps, Relaxed) != bps {
            *lock(&self.free_at) = None;
        }
    }

    /// Waits until `n` bytes just received fit under the limit. Nothing is read
    /// meanwhile, so TCP slows the server down.
    async fn take(&self, n: usize) {
        let bps = self.bps.load(Relaxed);
        if bps == 0 {
            return;
        }
        let until = {
            let mut free_at = lock(&self.free_at);
            let now = Instant::now();
            // Time lost to late wake-ups (Windows timers tick every 15.6 ms) counts as
            // credit, up to RATE_CREDIT, so the limit is reached and not undershot.
            let floor = now.checked_sub(RATE_CREDIT).unwrap_or(now);
            let t = free_at.map_or(now, |t| t.max(floor))
                + Duration::from_secs_f64(n as f64 / bps as f64);
            *free_at = Some(t);
            t
        };
        tokio::time::sleep_until(until.into()).await;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What we know about the server's file, saved so a resume can tell whether it changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpMeta {
    /// Name of the file in the destination folder (the download is `<file>.part` until done).
    pub file: Option<String>,
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// The server answers range requests.
    pub ranged: bool,
}

impl HttpMeta {
    /// Value for `If-Range`: a strong ETag, else Last-Modified.
    fn if_range(&self) -> Option<String> {
        self.etag
            .clone()
            .filter(|e| !e.starts_with("W/"))
            .or_else(|| self.last_modified.clone())
    }

    /// True if `new` describes a different file than `self`.
    fn changed(&self, new: &HttpMeta) -> bool {
        let differs =
            |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a != b);
        self.total != new.total
            || differs(&self.etag, &new.etag)
            || differs(&self.last_modified, &new.last_modified)
    }
}

/// Bytes `start..end` of the file, written up to `pos`. `end` shrinks when another
/// connection takes over the rest. `end == u64::MAX` means "size unknown".
struct Segment {
    start: u64,
    pos: AtomicU64,
    end: AtomicU64,
    workers: AtomicUsize,
    /// Last measured receive speed in bytes/s; 0 until measured.
    rate: AtomicU64,
}

impl Segment {
    fn new([start, pos, end]: SegmentRow) -> Arc<Self> {
        Arc::new(Segment {
            start,
            pos: pos.into(),
            end: end.into(),
            workers: 0.into(),
            rate: 0.into(),
        })
    }
    fn pos(&self) -> u64 {
        self.pos.load(Relaxed)
    }
    fn end(&self) -> u64 {
        self.end.load(Relaxed)
    }
    fn rate(&self) -> u64 {
        self.rate.load(Relaxed)
    }
    fn remaining(&self) -> u64 {
        self.end().saturating_sub(self.pos())
    }
    fn done(&self) -> u64 {
        self.pos().min(self.end()).saturating_sub(self.start)
    }
    fn row(&self) -> SegmentRow {
        [self.start, self.pos(), self.end()]
    }
}

#[derive(Debug, Clone, Default)]
enum Status {
    #[default]
    Running,
    Done,
    Failed(String),
}

/// State of one download, read by the queue while the job runs.
#[derive(Default)]
struct Shared {
    segments: Mutex<Vec<Arc<Segment>>>,
    name: Mutex<Option<String>>,
    total: Mutex<Option<u64>>,
    status: Mutex<Status>,
    /// Live connections, and how many of them are waiting to retry.
    active: AtomicUsize,
    failing: AtomicUsize,
    stall: Mutex<Option<StallReason>>,
    /// The server allows fewer connections than usual: no ranges, or it refused more.
    limited: AtomicBool,
}

impl Shared {
    fn done(&self) -> u64 {
        lock(&self.segments).iter().map(|s| s.done()).sum()
    }

    fn complete(&self) -> bool {
        lock(&self.segments).iter().all(|s| s.remaining() == 0)
    }

    fn rows(&self) -> Vec<SegmentRow> {
        lock(&self.segments).iter().map(|s| s.row()).collect()
    }

    fn progress(&self) -> Progress {
        let state = match lock(&self.status).clone() {
            Status::Done => State::Done,
            Status::Failed(error) => State::Failed { error },
            Status::Running => match *lock(&self.stall) {
                Some(reason) if self.failing.load(Relaxed) >= self.active.load(Relaxed).max(1) => {
                    State::Stalled { reason }
                }
                _ => State::Running,
            },
        };
        Progress {
            state,
            name: lock(&self.name).clone(),
            total: *lock(&self.total),
            done: self.done(),
            received: self.done(),
        }
    }

    /// Waits before a retry: 1, 2, 4 ... 60 s. The task shows as stalled while every
    /// connection is waiting.
    async fn wait(&self, reason: StallReason, backoff: &mut u64) {
        *lock(&self.stall) = Some(reason);
        self.failing.fetch_add(1, Relaxed);
        sleep(Duration::from_secs(*backoff)).await;
        self.failing.fetch_sub(1, Relaxed);
        *backoff = (*backoff * 2).min(MAX_BACKOFF_SECS);
    }
}

#[derive(Debug, Clone)]
enum Outcome {
    /// Give up with this message for the user.
    Fatal(String),
    /// The file on the server changed or the server ignored our range: start over.
    Restart,
}

enum Fail {
    Retry(StallReason),
    /// 429 or 503: the server wants fewer connections.
    Busy,
    Stop(Outcome),
}

/// One pass over the file with one set of connections.
struct Attempt {
    shared: Arc<Shared>,
    client: Client,
    url: Url,
    file: File,
    /// The server answers range requests, so a dropped connection resumes where it was.
    ranges: bool,
    /// Ranges and a known size: the file can be split between connections.
    split: bool,
    if_range: Option<String>,
    allowed: AtomicUsize,
    host: String,
    limits: HostLimits,
    rate: Arc<RateLimit>,
    last_cut: Mutex<Option<Instant>>,
    outcome: Mutex<Option<Outcome>>,
}

impl Attempt {
    /// Gives this connection a segment to fetch, or `None` when it should stop
    /// (it is then no longer counted as active). `my_rate` is its last speed, 0 if unknown.
    fn claim(&self, my_rate: u64) -> Option<Arc<Segment>> {
        let mut segs = lock(&self.shared.segments);
        let stop = lock(&self.outcome).is_some()
            || self.shared.active.load(Relaxed) > self.allowed.load(Relaxed);
        let pick = if stop {
            None
        } else {
            self.pick(&mut segs, my_rate)
        };
        if pick.is_none() {
            self.shared.active.fetch_sub(1, Relaxed);
        }
        pick
    }

    fn pick(&self, segs: &mut Vec<Arc<Segment>>, my_rate: u64) -> Option<Arc<Segment>> {
        if let Some(s) = segs
            .iter()
            .find(|s| s.remaining() > 0 && s.workers.load(Relaxed) == 0)
        {
            s.workers.fetch_add(1, Relaxed);
            return Some(s.clone());
        }
        if !self.split {
            return None;
        }
        // The segment that will finish last, at its connection's speed.
        let mut rated: Vec<u64> = segs.iter().map(|s| s.rate()).filter(|&r| r > 0).collect();
        rated.sort_unstable();
        // Median: one very slow connection should not drag the estimate down.
        let avg = rated.get(rated.len() / 2).copied().unwrap_or(1).max(1);
        let rate_of = |s: &Segment| match s.rate() {
            0 => avg,
            r => r,
        };
        let eta = |s: &Segment| s.remaining() as f64 / rate_of(s) as f64;
        let target = segs
            .iter()
            .filter(|s| s.remaining() > 0 && s.workers.load(Relaxed) < 2)
            .max_by(|a, b| eta(a).total_cmp(&eta(b)))?
            .clone();
        let (pos, end) = (target.pos(), target.end());
        let rem = end.saturating_sub(pos);
        if rem >= 2 * MIN_SPLIT {
            // Work stealing: take the tail, sized so both connections finish together.
            let mine = if my_rate > 0 { my_rate } else { avg } as f64;
            let theirs = rate_of(&target) as f64;
            let share = ((rem as f64 * mine / (mine + theirs)) as u64).clamp(MIN_SPLIT, rem);
            let mid = end - share;
            target.end.store(mid, Relaxed);
            let new = Segment::new([mid, mid, end]);
            new.workers.store(1, Relaxed);
            segs.push(new.clone());
            return Some(new);
        }
        // Endgame: too small to split, so race the connection that holds it. Not under a
        // download limit: both would fetch the same bytes, spending the limit twice.
        if self.rate.bps.load(Relaxed) > 0 {
            return None;
        }
        target.workers.fetch_add(1, Relaxed);
        Some(target)
    }

    async fn worker(self: Arc<Self>) {
        let mut backoff = 1;
        let mut my_rate = 0;
        while let Some(seg) = self.claim(my_rate) {
            let (wrote, res) = self.fetch(&seg).await;
            seg.workers.fetch_sub(1, Relaxed);
            my_rate = seg.rate();
            if wrote > 0 {
                backoff = 1;
                *lock(&self.shared.stall) = None;
            }
            match res {
                Ok(()) => {}
                Err(Fail::Stop(o)) => {
                    lock(&self.outcome).get_or_insert(o);
                }
                Err(Fail::Busy) => {
                    if !(self.shared.active.load(Relaxed) > 1 && self.cut_connections()) {
                        self.shared
                            .wait(StallReason::ServerRefused, &mut backoff)
                            .await;
                    }
                }
                Err(Fail::Retry(reason)) => self.shared.wait(reason, &mut backoff).await,
            }
        }
    }

    /// Halves the connection count for this host, at most once per cooldown.
    fn cut_connections(&self) -> bool {
        let mut last = lock(&self.last_cut);
        if last.is_some_and(|t| t.elapsed() < CUT_COOLDOWN) {
            return false;
        }
        *last = Some(Instant::now());
        self.shared.limited.store(true, Relaxed);
        let n = (self.shared.active.load(Relaxed) / 2).max(1);
        self.allowed.store(n, Relaxed);
        lock(&self.limits).insert(self.host.clone(), n);
        tracing::info!(host = %self.host, connections = n, "server refused extra connections; using fewer");
        true
    }

    /// Downloads what is left of `seg`. Returns the bytes written and how it ended.
    async fn fetch(&self, seg: &Segment) -> (u64, Result<(), Fail>) {
        if !self.ranges {
            seg.pos.store(seg.start, Relaxed); // cannot resume: start over
        }
        let (start, end) = (seg.pos(), seg.end());
        if start >= end {
            return (0, Ok(()));
        }
        let mut req = self.client.get(self.url.clone());
        if self.ranges {
            let range = match end {
                u64::MAX => format!("bytes={start}-"),
                end => format!("bytes={start}-{}", end - 1),
            };
            req = req.header(header::RANGE, range);
            if let Some(v) = &self.if_range {
                req = req.header(header::IF_RANGE, v.as_str());
            }
        }
        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return (0, Err(classify(&e))),
        };
        if let Err(f) = check_status(resp.status(), self.ranges) {
            return (0, Err(f));
        }
        if self.ranges && content_range(resp.headers()).map(|(s, _)| s) != Some(start) {
            return (0, Err(Fail::Stop(Outcome::Restart)));
        }

        let mut buf = Vec::with_capacity(WRITE_BUF);
        let (mut at, mut wrote) = (start, 0);
        let (mut since, mut received) = (Instant::now(), 0u64);
        let mut flushed = Instant::now();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    received += chunk.len() as u64;
                    let elapsed = since.elapsed();
                    if elapsed >= Duration::from_millis(500) {
                        seg.rate
                            .store((received as f64 / elapsed.as_secs_f64()) as u64, Relaxed);
                        (since, received) = (Instant::now(), 0);
                    }
                    buf.extend_from_slice(&chunk);
                    self.rate.take(chunk.len()).await;
                    if buf.len() >= WRITE_BUF || flushed.elapsed() >= FLUSH_EVERY {
                        match self.flush(seg, &mut at, &mut buf) {
                            Ok(n) => wrote += n,
                            Err(e) => return (wrote, Err(disk_fail(e))),
                        }
                        flushed = Instant::now();
                        // Finished, or another connection got there first.
                        if at >= seg.end() || seg.pos() >= seg.end() {
                            return (wrote, Ok(()));
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    wrote += self.flush(seg, &mut at, &mut buf).unwrap_or(0);
                    return (wrote, Err(classify(&e)));
                }
            }
        }
        match self.flush(seg, &mut at, &mut buf) {
            Ok(n) => wrote += n,
            Err(e) => return (wrote, Err(disk_fail(e))),
        }
        if end == u64::MAX {
            // The size was unknown: the end of the body is the end of the file.
            seg.end.store(at, Relaxed);
            *lock(&self.shared.total) = Some(at);
        } else if at < seg.end() && seg.pos() < seg.end() {
            return (wrote, Err(Fail::Retry(StallReason::NetworkDown))); // body cut short
        }
        (wrote, Ok(()))
    }

    /// Writes the buffer at `at`, cut off at the segment's current end.
    fn flush(&self, seg: &Segment, at: &mut u64, buf: &mut Vec<u8>) -> io::Result<u64> {
        let n = (buf.len() as u64).min(seg.end().saturating_sub(*at)) as usize;
        if n > 0 {
            write_all_at(&self.file, &buf[..n], *at)?;
            *at += n as u64;
            seg.pos.fetch_max(*at, Relaxed);
        }
        buf.clear();
        Ok(n as u64)
    }
}

/// Everything a job needs; owned by its tokio task.
struct JobCtx {
    id: Uuid,
    url: Url,
    dir: PathBuf,
    db: Db,
    client: Client,
    limits: HostLimits,
    rate: Arc<RateLimit>,
    shared: Arc<Shared>,
}

struct Probe {
    name: Option<String>,
    meta: HttpMeta,
}

async fn run(cx: JobCtx) {
    let mut restarts = 0;
    loop {
        let attempt = match cx.prepare(restarts).await {
            Ok(a) => Arc::new(a),
            Err(e) => return cx.fail(e),
        };
        let n = attempt.allowed.load(Relaxed);
        cx.shared.active.store(n, Relaxed);
        let mut set = JoinSet::new();
        for _ in 0..n {
            set.spawn(attempt.clone().worker());
        }
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut saved = Instant::now();
        loop {
            tokio::select! {
                r = set.join_next() => if r.is_none() { break },
                _ = tick.tick() => {
                    // Stop slow connections still finishing a range someone else completed.
                    if cx.shared.complete() {
                        set.abort_all();
                    }
                    if saved.elapsed() >= SAVE_EVERY {
                        cx.save();
                        saved = Instant::now();
                    }
                }
            }
        }
        cx.save();
        let outcome = lock(&attempt.outcome).clone();
        drop(attempt); // closes the file
        match outcome {
            Some(Outcome::Fatal(e)) => return cx.fail(e),
            Some(Outcome::Restart) if restarts >= 3 => {
                return cx.fail("The file on the server keeps changing.".into());
            }
            Some(Outcome::Restart) => {
                tracing::info!(id = %cx.id, "file changed on the server or range ignored; restarting");
                restarts += 1;
            }
            None if cx.shared.complete() => {
                if let Err(e) = cx.finish() {
                    cx.fail(e);
                }
                return;
            }
            None => sleep(Duration::from_secs(1)).await, // resume what is left
        }
    }
}

impl JobCtx {
    /// Probes the server and opens the `.part` file: resuming it if the server still has
    /// the same file, otherwise starting over. After two restarts, uses one connection.
    async fn prepare(&self, restarts: u32) -> Result<Attempt, String> {
        let mut backoff = 1;
        let mut probe = loop {
            match probe(&self.client, &self.url).await {
                Ok(p) => break p,
                Err(Fail::Stop(Outcome::Fatal(e))) => return Err(e),
                Err(Fail::Busy | Fail::Stop(Outcome::Restart)) => {
                    self.shared
                        .wait(StallReason::ServerRefused, &mut backoff)
                        .await
                }
                Err(Fail::Retry(reason)) => self.shared.wait(reason, &mut backoff).await,
            }
        };
        *lock(&self.shared.stall) = None;
        if restarts >= 2 {
            probe.meta.ranged = false;
        }
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("Cannot use the folder {}: {e}", self.dir.display()))?;

        let saved: HttpMeta = self.db.meta(self.id).map_err(|e| e.to_string())?;
        let saved_part = saved
            .file
            .as_ref()
            .map(|f| self.dir.join(format!("{f}.part")))
            .filter(|p| p.exists());
        let resume = restarts == 0
            && saved_part.is_some()
            && probe.meta.ranged
            && !saved.changed(&probe.meta);
        let split = probe.meta.ranged && probe.meta.total.is_some();
        let host = self.url.host_str().unwrap_or_default().to_owned();
        let conns = match split {
            true => lock(&self.limits)
                .get(&host)
                .copied()
                .unwrap_or(DEFAULT_CONNECTIONS),
            false => 1,
        };

        let (name, file, segments) = match (resume, saved.file.clone(), saved_part) {
            (true, Some(name), Some(part)) => {
                let file = open_part(&part, false)?;
                let rows = self.db.segments(self.id).map_err(|e| e.to_string())?;
                let segs = match rows.is_empty() {
                    true => fresh_segments(probe.meta.total, split, conns),
                    false => rows.into_iter().map(Segment::new).collect(),
                };
                (name, file, segs)
            }
            (_, Some(name), Some(part)) => (
                name,
                open_part(&part, true)?,
                fresh_segments(probe.meta.total, split, conns),
            ),
            _ => {
                let wanted = filename::sanitize(probe.name.as_deref().unwrap_or("download"));
                let (name, file) = create_part(&self.dir, &wanted)
                    .map_err(|e| format!("Cannot create a file in {}: {e}", self.dir.display()))?;
                (name, file, fresh_segments(probe.meta.total, split, conns))
            }
        };

        if let Some(total) = probe.meta.total {
            let written: u64 = segments.iter().map(|s| s.done()).sum();
            let need = total.saturating_sub(written);
            if let Ok(free) = fs4::available_space(&self.dir)
                && free < need
            {
                return Err(format!(
                    "Not enough free disk space: the download needs {need} more bytes, {free} are free."
                ));
            }
            if split {
                set_sparse(&file); // segments write far apart; avoid zero-filling the gaps
                file.set_len(total).map_err(|e| disk_message(&e))?;
            }
        }

        let meta = HttpMeta {
            file: Some(name.clone()),
            ..probe.meta
        };
        self.db
            .set_meta(self.id, &meta)
            .map_err(|e| e.to_string())?;
        self.db
            .set_name_total(self.id, &name, meta.total)
            .map_err(|e| e.to_string())?;
        *lock(&self.shared.name) = Some(name);
        *lock(&self.shared.total) = meta.total;
        *lock(&self.shared.segments) = segments;
        self.shared
            .limited
            .store(conns < DEFAULT_CONNECTIONS, Relaxed);
        self.save();

        Ok(Attempt {
            shared: self.shared.clone(),
            client: self.client.clone(),
            url: self.url.clone(),
            file,
            ranges: meta.ranged,
            split,
            if_range: meta.if_range(),
            allowed: conns.into(),
            host,
            limits: self.limits.clone(),
            rate: self.rate.clone(),
            last_cut: Mutex::new(None),
            outcome: Mutex::new(None),
        })
    }

    fn save(&self) {
        if let Err(e) = self.db.set_segments(self.id, &self.shared.rows()) {
            tracing::warn!(id = %self.id, error = %e, "could not save download offsets");
        }
    }

    /// Renames `<file>.part` to its final name (a new unique one if it is taken by now).
    fn finish(&self) -> Result<(), String> {
        let meta: HttpMeta = self.db.meta(self.id).map_err(|e| e.to_string())?;
        let name = meta.file.ok_or("download has no file name")?;
        let part = self.dir.join(format!("{name}.part"));
        let target = filename::unique(&self.dir, &name, |p| p.exists());
        std::fs::rename(&part, &target).map_err(|e| disk_message(&e))?;
        let final_name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(name);
        let total = *lock(&self.shared.total);
        let _ = self.db.set_meta(
            self.id,
            &HttpMeta {
                file: Some(final_name.clone()),
                ..meta
            },
        );
        let _ = self.db.set_name_total(self.id, &final_name, total);
        let _ = self.db.set_segments(self.id, &[]);
        *lock(&self.shared.name) = Some(final_name);
        *lock(&self.shared.status) = Status::Done;
        tracing::info!(id = %self.id, "download finished");
        Ok(())
    }

    fn fail(&self, error: String) {
        tracing::warn!(id = %self.id, %error, "download failed");
        *lock(&self.shared.status) = Status::Failed(error);
    }
}

async fn probe(client: &Client, url: &Url) -> Result<Probe, Fail> {
    let resp = client
        .get(url.clone())
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| classify(&e))?;
    let status = resp.status();
    let h = resp.headers();
    let (total, ranged) = match status.as_u16() {
        206 => (content_range(h).and_then(|(_, total)| total), true),
        200 => (resp.content_length(), false),
        416 => (Some(0), false), // byte 0 does not exist: empty file
        429 | 503 => return Err(Fail::Busy),
        408 | 500..=599 => return Err(Fail::Retry(StallReason::ServerRefused)),
        _ => return Err(Fail::Stop(Outcome::Fatal(status_message(status)))),
    };
    let text =
        |name: header::HeaderName| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let name = text(header::CONTENT_DISPOSITION)
        .and_then(|v| filename::from_content_disposition(&v))
        .or_else(|| filename::from_url(url))
        .or_else(|| filename::from_url(resp.url()));
    let meta = HttpMeta {
        file: None,
        total,
        etag: text(header::ETAG),
        last_modified: text(header::LAST_MODIFIED),
        ranged,
    };
    Ok(Probe { name, meta })
}

fn fresh_segments(total: Option<u64>, split: bool, conns: usize) -> Vec<Arc<Segment>> {
    match total {
        Some(0) => vec![],
        Some(total) if split => {
            let n = (total / MIN_SPLIT).clamp(1, conns as u64);
            let size = total.div_ceil(n);
            (0..n)
                .map(|k| k * size)
                .filter(|&s| s < total)
                .map(|s| Segment::new([s, s, (s + size).min(total)]))
                .collect()
        }
        Some(total) => vec![Segment::new([0, 0, total])],
        None => vec![Segment::new([0, 0, u64::MAX])],
    }
}

fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_owned();
    s.push(".part");
    s.into()
}

/// Creates `<name>.part` under the first free name, safely against other jobs.
fn create_part(dir: &Path, wanted: &str) -> io::Result<(String, File)> {
    loop {
        let path = filename::unique(dir, wanted, |p| p.exists() || part_path(p).exists());
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(part_path(&path));
        match opened {
            Ok(f) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                return Ok((name.into_owned(), f));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

fn open_part(path: &Path, truncate: bool) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(truncate)
        .open(path)
        .map_err(|e| disk_message(&e))
}

fn check_status(s: StatusCode, ranges: bool) -> Result<(), Fail> {
    match s.as_u16() {
        206 if ranges => Ok(()),
        200 if !ranges => Ok(()),
        // 200 to a range request: the file changed (If-Range) or ranges are ignored.
        200 | 206 | 416 => Err(Fail::Stop(Outcome::Restart)),
        429 | 503 => Err(Fail::Busy),
        408 | 500..=599 => Err(Fail::Retry(StallReason::ServerRefused)),
        _ => Err(Fail::Stop(Outcome::Fatal(status_message(s)))),
    }
}

fn status_message(s: StatusCode) -> String {
    let why = match s.as_u16() {
        401 | 403 => "The server refused access. The link may have expired or need a login.",
        404 | 410 => "The file is not on the server.",
        _ => "The server refused the download.",
    };
    format!("{why} (HTTP {})", s.as_u16())
}

fn classify(e: &reqwest::Error) -> Fail {
    if e.is_builder() || e.is_redirect() {
        return Fail::Stop(Outcome::Fatal(format!("Bad link: {e}")));
    }
    let refused =
        std::iter::successors(Some(e as &dyn std::error::Error), |e| e.source()).any(|e| {
            e.downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::ConnectionRefused)
        });
    Fail::Retry(match refused {
        true => StallReason::ServerRefused,
        false => StallReason::NetworkDown,
    })
}

fn disk_message(e: &io::Error) -> String {
    format!("Cannot write the file: {e}")
}

fn disk_fail(e: io::Error) -> Fail {
    Fail::Stop(Outcome::Fatal(disk_message(&e)))
}

/// `Content-Range: bytes <start>-<end>/<total or *>` as (start, total).
fn content_range(h: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let v = h.get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = v.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    Some((start, total.trim().parse().ok()))
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Marks the file sparse so writing near its end does not first zero-fill everything
/// before it (NTFS does that for non-sparse files, which stalls big downloads).
#[cfg(windows)]
fn set_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
    let mut returned = 0u32;
    // SAFETY: the handle is open for the call's duration; FSCTL_SET_SPARSE takes no buffers.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        tracing::debug!(error = %io::Error::last_os_error(), "could not mark file sparse");
    }
}

#[cfg(not(windows))]
fn set_sparse(_: &File) {}

fn build_client(proxy: Option<&str>) -> reqwest::Result<Client> {
    let builder = Client::builder()
        .user_agent(concat!("UniDownloader/", env!("CARGO_PKG_VERSION")))
        // One TCP connection per segment; HTTP/2 would multiplex them onto one.
        .http1_only()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30));
    match proxy {
        Some(p) => builder.proxy(reqwest::Proxy::all(p)?),
        None => builder.no_proxy(),
    }
    .build()
}

/// Runs HTTP downloads. One tokio task per download; the queue polls `progress`.
pub struct HttpEngine {
    db: Db,
    client: Mutex<Client>,
    limits: HostLimits,
    rate: Arc<RateLimit>,
    jobs: Mutex<HashMap<Uuid, Job>>,
}

type Job = (Arc<Shared>, JoinHandle<()>);

impl HttpEngine {
    pub fn new(db: Db) -> anyhow::Result<Self> {
        Ok(HttpEngine {
            db,
            client: Mutex::new(build_client(None)?),
            limits: HostLimits::default(),
            rate: Arc::default(),
            jobs: Mutex::default(),
        })
    }

    /// Sends downloads started from now on through `proxy` (for example
    /// `socks5h://user:pass@127.0.0.1:1080`), or directly with `None`.
    pub fn set_proxy(&self, proxy: Option<&str>) -> anyhow::Result<()> {
        *lock(&self.client) = build_client(proxy)?;
        Ok(())
    }

    /// Limits all HTTP downloads together to `bps` bytes/s; 0 removes the limit.
    pub fn set_rate_limit(&self, bps: u64) {
        self.rate.set(bps);
    }

    /// Starts or resumes a download into `dir`. Returns at once.
    pub fn start(&self, id: Uuid, url: &Url, dir: &Path) {
        let shared = Arc::new(Shared::default());
        let cx = JobCtx {
            id,
            url: url.clone(),
            dir: dir.to_owned(),
            db: self.db.clone(),
            client: lock(&self.client).clone(),
            limits: self.limits.clone(),
            rate: self.rate.clone(),
            shared: shared.clone(),
        };
        let handle = tokio::spawn(run(cx));
        if let Some((_, old)) = lock(&self.jobs).insert(id, (shared, handle)) {
            old.abort();
        }
    }

    /// Stops a download and saves its offsets. Returns its last progress, which is
    /// `Done` or `Failed` if the job ended just before it was stopped.
    pub async fn pause(&self, id: Uuid) -> Option<Progress> {
        let (shared, handle) = lock(&self.jobs).remove(&id)?;
        handle.abort();
        let _ = handle.await;
        let rows = shared.rows();
        if matches!(*lock(&shared.status), Status::Running)
            && !rows.is_empty()
            && let Err(e) = self.db.set_segments(id, &rows)
        {
            tracing::warn!(%id, error = %e, "could not save download offsets");
        }
        Some(shared.progress())
    }

    pub fn progress(&self, id: Uuid) -> Option<Progress> {
        lock(&self.jobs).get(&id).map(|(s, _)| s.progress())
    }

    /// The server limits this download to fewer connections than usual (Task 5.4).
    pub fn limited(&self, id: Uuid) -> bool {
        lock(&self.jobs)
            .get(&id)
            .is_some_and(|(s, _)| s.limited.load(Relaxed))
    }

    /// Drops a job that finished or failed.
    pub fn forget(&self, id: Uuid) {
        lock(&self.jobs).remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range() {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_RANGE, "bytes 0-0/1234".parse().unwrap());
        assert_eq!(content_range(&h), Some((0, Some(1234))));
        h.insert(header::CONTENT_RANGE, "bytes 500-999/*".parse().unwrap());
        assert_eq!(content_range(&h), Some((500, None)));
        h.insert(header::CONTENT_RANGE, "garbage".parse().unwrap());
        assert_eq!(content_range(&h), None);
    }

    #[test]
    fn splits_into_segments() {
        let rows = |segs: Vec<Arc<Segment>>| segs.iter().map(|s| s.row()).collect::<Vec<_>>();
        assert_eq!(
            rows(fresh_segments(Some(0), true, 8)),
            Vec::<SegmentRow>::new()
        );
        assert_eq!(rows(fresh_segments(Some(10), true, 8)), vec![[0, 0, 10]]);
        assert_eq!(rows(fresh_segments(None, false, 1)), vec![[0, 0, u64::MAX]]);
        let segs = rows(fresh_segments(Some(100 << 20), true, 8));
        assert_eq!(segs.len(), 8);
        assert_eq!(segs[0][0], 0);
        assert_eq!(segs[7][2], 100 << 20);
        assert!(segs.windows(2).all(|w| w[0][2] == w[1][0]));
    }

    #[test]
    fn detects_changed_file() {
        let a = HttpMeta {
            total: Some(5),
            etag: Some("\"a\"".into()),
            ..Default::default()
        };
        assert!(!a.changed(&a.clone()));
        assert!(a.changed(&HttpMeta {
            etag: Some("\"b\"".into()),
            ..a.clone()
        }));
        assert!(a.changed(&HttpMeta {
            total: Some(6),
            ..a.clone()
        }));
        assert!(!a.changed(&HttpMeta {
            etag: None,
            ..a.clone()
        }));
        assert_eq!(
            HttpMeta {
                etag: Some("W/\"x\"".into()),
                last_modified: Some("lm".into()),
                ..Default::default()
            }
            .if_range(),
            Some("lm".into())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rate_limit_is_shared_by_all_connections() {
        let rate = Arc::new(RateLimit::default());
        let t = Instant::now();
        rate.take(1 << 20).await;
        assert!(t.elapsed() < Duration::from_millis(50), "no limit set");

        rate.set(1_000_000);
        let t = Instant::now();
        let mut tasks = JoinSet::new();
        for _ in 0..4 {
            let rate = rate.clone();
            tasks.spawn(async move {
                for _ in 0..5 {
                    rate.take(25_000).await;
                }
            });
        }
        tasks.join_all().await;
        // 4 connections x 125 KB at 1 MB/s together.
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(480), "{took:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }
}
