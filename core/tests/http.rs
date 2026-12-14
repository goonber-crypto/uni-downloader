//! HTTP engine checks for Tasks 1.2-1.4, against a small local server that can throttle,
//! refuse extra connections, ignore ranges, go down, and change the file.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use udl_core::{
    Progress, Queue, Source, StallReason, State, Task, db::Db, engine::http::HttpEngine,
};
use url::Url;
use uuid::Uuid;

const MB: usize = 1 << 20;

#[derive(Default)]
struct Site {
    body: Mutex<Arc<Vec<u8>>>,
    etag: Mutex<String>,
    no_ranges: AtomicBool,
    no_length: AtomicBool,
    /// Limits the first full-file range request (the first segment) to this many bytes/s.
    throttle_first_bps: AtomicU64,
    throttled: AtomicBool,
    /// Limits every response to this many bytes/s.
    throttle_all_bps: AtomicU64,
    /// Answer 503 beyond this many open connections (0 = no limit).
    max_conns: AtomicUsize,
    disposition: Mutex<Option<String>>,
    conns: AtomicUsize,
    sent: AtomicU64,
}

impl Site {
    fn new(body: Vec<u8>, etag: &str) -> Arc<Site> {
        let site = Site::default();
        *site.body.lock().unwrap() = Arc::new(body);
        *site.etag.lock().unwrap() = format!("\"{etag}\"");
        Arc::new(site)
    }

    fn body(&self) -> Arc<Vec<u8>> {
        self.body.lock().unwrap().clone()
    }
}

struct Server {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(site: Arc<Site>, port: u16) -> Server {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut conns = JoinSet::new(); // dropped with the task: cuts every connection
            while let Ok((sock, _)) = listener.accept().await {
                conns.spawn(handle(sock, site.clone()));
            }
        });
        Server { addr, task }
    }

    fn url(&self) -> Url {
        Url::parse(&format!("http://{}/files/test.bin", self.addr)).unwrap()
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

struct ConnGuard<'a>(&'a AtomicUsize);
impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

async fn handle(mut sock: TcpStream, site: Arc<Site>) {
    let mut head = Vec::new();
    let mut tmp = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&tmp[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let header = |name: &str| {
        head.lines().find_map(|l| {
            l.strip_prefix(name)?
                .strip_prefix(':')
                .map(|v| v.trim().to_owned())
        })
    };
    let n = site.conns.fetch_add(1, SeqCst) + 1;
    let _guard = ConnGuard(&site.conns);
    let max = site.max_conns.load(SeqCst);
    if max > 0 && n > max {
        let _ = sock
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        return;
    }

    let body = site.body();
    let etag = site.etag.lock().unwrap().clone();
    let len = body.len() as u64;
    let ranges = !site.no_ranges.load(SeqCst);
    let range = header("range").and_then(|r| {
        let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()))
    });
    let if_range_ok = header("if-range").is_none_or(|v| v == etag.to_ascii_lowercase());

    let mut out = String::new();
    let (start, end) = match range {
        Some((a, _)) if ranges && if_range_ok && a >= len => {
            let _ = sock
                .write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\ncontent-range: bytes */{len}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes())
                .await;
            return;
        }
        Some((a, b)) if ranges && if_range_ok => {
            let end = b.map_or(len, |b| (b + 1).min(len));
            out += "HTTP/1.1 206 Partial Content\r\n";
            out += &format!("content-range: bytes {a}-{}/{len}\r\n", end - 1);
            (a, end)
        }
        _ => {
            out += "HTTP/1.1 200 OK\r\n";
            (0, len)
        }
    };
    if !(site.no_length.load(SeqCst) && start == 0 && end == len) {
        out += &format!("content-length: {}\r\n", end - start);
    }
    out += &format!("etag: {etag}\r\n");
    if ranges {
        out += "accept-ranges: bytes\r\n";
    }
    if let Some(d) = site.disposition.lock().unwrap().clone() {
        out += &format!("content-disposition: {d}\r\n");
    }
    out += "connection: close\r\n\r\n";
    if sock.write_all(out.as_bytes()).await.is_err() {
        return;
    }

    let first = site.throttle_first_bps.load(SeqCst);
    let bps = if first > 0 && start == 0 && end > 1 && !site.throttled.swap(true, SeqCst) {
        first
    } else {
        site.throttle_all_bps.load(SeqCst)
    };
    let step = if bps > 0 {
        (bps / 20).max(1) as usize
    } else {
        256 << 10
    };
    let mut at = start as usize;
    while at < end as usize {
        let to = (at + step).min(end as usize);
        if sock.write_all(&body[at..to]).await.is_err() {
            return;
        }
        site.sent.fetch_add((to - at) as u64, SeqCst);
        at = to;
        if bps > 0 {
            sleep(Duration::from_millis(50)).await;
        }
    }
    let _ = sock.shutdown().await;
}

/// Deterministic pseudo-random bytes, so a misplaced segment cannot go unnoticed.
fn bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

fn temp_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("udl-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn new_task(db: &Db, url: &Url, dir: &Path) -> Uuid {
    let t = Task {
        id: Uuid::new_v4(),
        source: Source::Http(url.clone()),
        dest: dir.into(),
        name: "x".into(),
        state: State::Running,
        total: None,
        done: 0,
        speed_bps: 0,
        slow: None,
    };
    db.insert_task(&t, url.as_str()).unwrap();
    t.id
}

async fn wait_for(
    engine: &HttpEngine,
    id: Uuid,
    timeout: Duration,
    stop: impl Fn(&Progress) -> bool,
) -> Progress {
    let start = Instant::now();
    loop {
        let p = engine.progress(id).expect("job exists");
        if let State::Failed { error } = &p.state {
            panic!("download failed: {error}");
        }
        if stop(&p) {
            return p;
        }
        assert!(start.elapsed() < timeout, "timed out: {p:?}");
        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_done(engine: &HttpEngine, id: Uuid) -> Progress {
    wait_for(engine, id, Duration::from_secs(120), |p| {
        p.state == State::Done
    })
    .await
}

fn assert_file(dir: &Path, p: &Progress, expected: &[u8]) {
    let path = dir.join(p.name.as_ref().unwrap());
    let got = std::fs::read(&path).unwrap();
    assert_eq!(got.len(), expected.len(), "size of {path:?}");
    assert!(got == expected, "content of {path:?} differs");
    assert!(
        !dir.join(format!("{}.part", p.name.as_ref().unwrap()))
            .exists()
    );
}

/// Downloads `site` once and returns the time it took.
async fn timed_download(site: Arc<Site>) -> Duration {
    let server = Server::start(site.clone(), 0).await;
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &server.url(), &dir);
    let t = Instant::now();
    engine.start(id, &server.url(), &dir);
    let p = wait_done(&engine, id).await;
    let took = t.elapsed();
    assert_file(&dir, &p, &site.body());
    server.stop().await;
    let _ = std::fs::remove_dir_all(dir);
    took
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn segmented_download_matches_and_one_slow_connection_does_not_hold_it_up() {
    // Every connection is capped at 4 MB/s, like a real server, so the run takes seconds
    // and "within 20%" measures the slow connection, not fixed costs.
    let body = bytes(100 * MB, 1);
    let fast_site = Site::new(body.clone(), "a");
    fast_site.throttle_all_bps.store(4 * MB as u64, SeqCst);
    let fast = timed_download(fast_site).await;
    let slow_site = Site::new(body, "a");
    slow_site.throttle_all_bps.store(4 * MB as u64, SeqCst);
    slow_site.throttle_first_bps.store(100 << 10, SeqCst); // one segment at 100 KB/s
    let slow = timed_download(slow_site.clone()).await;
    assert!(
        slow_site.throttled.load(SeqCst),
        "the throttle was not used"
    );
    println!("100 MB at 4 MB/s per connection: normal {fast:?}, one segment at 100 KB/s {slow:?}");
    assert!(
        slow.as_secs_f64() <= fast.as_secs_f64() * 1.2,
        "throttled {slow:?} vs normal {fast:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_without_ranges_uses_one_stream_and_content_disposition_name() {
    let body = bytes(3 * MB + 7, 2);
    let site = Site::new(body.clone(), "b");
    site.no_ranges.store(true, SeqCst);
    *site.disposition.lock().unwrap() = Some("attachment; filename=\"report: 2026?.pdf\"".into());
    let server = Server::start(site.clone(), 0).await;
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &server.url(), &dir);
    engine.start(id, &server.url(), &dir);
    let p = wait_done(&engine, id).await;
    assert_eq!(p.name.as_deref(), Some("report_ 2026_.pdf"));
    assert_file(&dir, &p, &body);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_size_and_same_name_twice() {
    let body = bytes(MB + 3, 3);
    let site = Site::new(body.clone(), "c");
    site.no_ranges.store(true, SeqCst);
    site.no_length.store(true, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let first = new_task(&db, &server.url(), &dir);
    let second = new_task(&db, &server.url(), &dir);
    engine.start(first, &server.url(), &dir);
    engine.start(second, &server.url(), &dir);
    let (a, b) = (
        wait_done(&engine, first).await,
        wait_done(&engine, second).await,
    );
    assert_eq!(a.total, Some(body.len() as u64));
    let mut names = [a.name.clone().unwrap(), b.name.clone().unwrap()];
    names.sort();
    assert_eq!(names, ["test (1).bin", "test.bin"]);
    assert_file(&dir, &a, &body);
    assert_file(&dir, &b, &body);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_server_gets_fewer_connections() {
    let body = bytes(16 * MB, 4);
    let site = Site::new(body.clone(), "d");
    site.max_conns.store(3, SeqCst);
    site.throttle_all_bps.store(4 * MB as u64, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &server.url(), &dir);
    engine.start(id, &server.url(), &dir);
    let p = wait_done(&engine, id).await;
    assert_file(&dir, &p, &body);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_until_the_server_is_back() {
    let body = bytes(16 * MB, 5);
    let site = Site::new(body.clone(), "e");
    site.throttle_all_bps.store(MB as u64, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let (port, url) = (server.addr.port(), server.url());
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &url, &dir);
    engine.start(id, &url, &dir);
    wait_for(&engine, id, Duration::from_secs(30), |p| {
        p.done > 2 * MB as u64
    })
    .await;
    server.stop().await;
    let stalled = wait_for(&engine, id, Duration::from_secs(30), |p| {
        matches!(p.state, State::Stalled { .. })
    })
    .await;
    println!("while the server is down: {:?}", stalled.state);
    sleep(Duration::from_secs(3)).await;
    site.throttle_all_bps.store(0, SeqCst);
    let _server = Server::start(site.clone(), port).await;
    wait_for(&engine, id, Duration::from_secs(30), |p| {
        p.state == State::Running
    })
    .await;
    let p = wait_done(&engine, id).await;
    assert_file(&dir, &p, &body);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_pause_restarts_if_the_file_changed() {
    let site = Site::new(bytes(8 * MB, 6), "v1");
    site.throttle_all_bps.store(MB as u64, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let (db, dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &server.url(), &dir);
    engine.start(id, &server.url(), &dir);
    wait_for(&engine, id, Duration::from_secs(30), |p| p.done > MB as u64).await;
    engine.pause(id).await;
    let new_body = bytes(9 * MB + 1, 7);
    *site.body.lock().unwrap() = Arc::new(new_body.clone());
    *site.etag.lock().unwrap() = "\"v2\"".into();
    site.throttle_all_bps.store(0, SeqCst);
    engine.start(id, &server.url(), &dir);
    let p = wait_done(&engine, id).await;
    assert_file(&dir, &p, &new_body);
    let _ = std::fs::remove_dir_all(dir);
}

/// Task 1.3: kill the app mid-download (here: drop its runtime without any shutdown), then
/// start again: it continues from the saved offsets instead of from 0.
#[test]
fn resumes_from_saved_offsets_after_a_crash() {
    let main = tokio::runtime::Runtime::new().unwrap();
    let total = 24 * MB;
    let body = bytes(total, 8);
    let site = Site::new(body.clone(), "f");
    site.throttle_all_bps.store(MB as u64, SeqCst);
    let server = main.block_on(Server::start(site.clone(), 0));
    let (db, dir, url) = (Db::memory().unwrap(), temp_dir(), server.url());
    let id = new_task(&db, &url, &dir);

    let doomed = tokio::runtime::Runtime::new().unwrap();
    let engine = HttpEngine::new(db.clone()).unwrap();
    doomed.block_on(async {
        engine.start(id, &url, &dir);
        wait_for(&engine, id, Duration::from_secs(60), |p| {
            p.done > 6 * MB as u64
        })
        .await;
        sleep(Duration::from_millis(2500)).await; // let one 2-second save happen
    });
    doomed.shutdown_background(); // the "crash": no pause, no final save
    drop(engine);

    main.block_on(async {
        site.throttle_all_bps.store(0, SeqCst);
        let sent_before = site.sent.load(SeqCst);
        let engine = HttpEngine::new(db.clone()).unwrap();
        engine.start(id, &url, &dir);
        let p = wait_done(&engine, id).await;
        assert_file(&dir, &p, &body);
        let sent_after = site.sent.load(SeqCst) - sent_before;
        println!("after restart the server sent {sent_after} of {total} bytes");
        assert!(
            sent_after < total as u64 * 9 / 10,
            "did not resume: re-sent {sent_after} bytes"
        );
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_refuses_the_same_link_twice() {
    let q = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    let dir = temp_dir();
    q.add("http://127.0.0.1:9/a.iso", &dir).await.unwrap();
    let err = q.add(" http://127.0.0.1:9/a.iso ", &dir).await.unwrap_err();
    assert_eq!(err.to_string(), "This download is already in the list.");
    assert!(q.add("not a link", &dir).await.is_err());
    assert_eq!(q.list().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// Pause that lands just as the download finishes must keep it Done (found in the app:
/// Resume then started a second copy named "test (1).bin").
#[tokio::test]
async fn pause_right_after_finish_keeps_it_done() {
    let site = Site::new(bytes(64 << 10, 9), "a");
    let server = Server::start(site.clone(), 0).await;
    let dir = temp_dir();

    let (db, engine_dir) = (Db::memory().unwrap(), temp_dir());
    let engine = HttpEngine::new(db.clone()).unwrap();
    let id = new_task(&db, &server.url(), &engine_dir);
    engine.start(id, &server.url(), &engine_dir);
    wait_done(&engine, id).await;
    let last = engine.pause(id).await.expect("job was known");
    assert_eq!(last.state, State::Done);

    let queue = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    let task = queue.add(server.url().as_str(), &dir).await.unwrap();
    let start = Instant::now();
    while !queue
        .http()
        .progress(task.id)
        .is_some_and(|p| p.state == State::Done)
        && queue.list()[0].state != State::Done
    {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out");
        sleep(Duration::from_millis(5)).await;
    }
    queue.pause(task.id).await.unwrap();
    assert_eq!(queue.list()[0].state, State::Done);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "one file, no copy"
    );
    server.stop().await;
}

/// Task 5.5: of 6 queued downloads only 3 (the default `max_active`) run, so the line
/// goes to a few at full speed instead of all crawling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_three_run_at_once() {
    let site = Site::new(bytes(4 * MB, 6), "m");
    site.throttle_all_bps.store(100_000, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let dir = temp_dir();
    let q = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    for i in 0..6 {
        let mut url = server.url();
        url.set_query(Some(&i.to_string()));
        q.add(url.as_str(), &dir).await.unwrap();
    }
    let count = |s: State| q.list().iter().filter(|t| t.state == s).count();
    assert_eq!((count(State::Running), count(State::Queued)), (3, 3));
    q.shutdown().await;
    server.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// Task 6.3: the download limit holds a download that could go much faster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_limit_holds_the_speed() {
    let site = Site::new(bytes(MB, 7), "l");
    let server = Server::start(site.clone(), 0).await;
    let dir = temp_dir();
    let q = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    q.set_download_limit(50).unwrap();
    assert_eq!(q.download_limit(), 100_000, "raised to the lowest limit");
    q.set_download_limit(500_000).unwrap();
    let start = Instant::now();
    let id = q.add(server.url().as_str(), &dir).await.unwrap().id;
    // The engine's own state, as the list catches up only once a second.
    while !q
        .http()
        .progress(id)
        .is_some_and(|p| p.state == State::Done)
        && q.list()[0].state != State::Done
    {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out");
        sleep(Duration::from_millis(20)).await;
    }
    let took = start.elapsed();
    println!("1 MiB at a 500 KB/s limit: {took:?}");
    // 1 MiB at 500 KB/s is 2.1 s; unlimited, it takes milliseconds. Fetching bytes twice
    // (racing connections) would take twice as long.
    assert!(took >= Duration::from_millis(1700), "{took:?}");
    assert!(took < Duration::from_millis(3500), "{took:?}");
    q.shutdown().await;
    server.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// The kill switch (Task 3.6): a hold stops every download at once ("Paused: VPN down")
/// and starts nothing new; a release resumes them from where they stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hold_stops_downloads_and_release_resumes_them() {
    let body = bytes(4 * MB, 5);
    let site = Site::new(body.clone(), "h");
    site.throttle_all_bps.store(100_000, SeqCst);
    let server = Server::start(site.clone(), 0).await;
    let dir = temp_dir();
    let q = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    q.add(server.url().as_str(), &dir).await.unwrap();
    let start = Instant::now();
    while q.list()[0].done < 500_000 {
        assert!(start.elapsed() < Duration::from_secs(30), "no progress");
        sleep(Duration::from_millis(50)).await;
    }

    q.hold(true).await;
    let vpn_down = State::Stalled {
        reason: StallReason::VpnDown,
    };
    let held = q.list()[0].clone();
    assert_eq!(held.state, vpn_down);
    let sent = site.sent.load(SeqCst);
    let mut second = server.url();
    second.set_query(Some("2"));
    q.add(second.as_str(), &dir).await.unwrap();
    sleep(Duration::from_millis(2500)).await;
    let leaked = site.sent.load(SeqCst) - sent;
    assert!(
        leaked < 300_000,
        "server kept sending {leaked} bytes while held"
    );
    assert_eq!(q.list()[0].state, vpn_down);
    assert_eq!(
        q.list()[1].state,
        State::Queued,
        "nothing starts while held"
    );

    let before = site.sent.load(SeqCst);
    q.hold(false).await;
    let start = Instant::now();
    while q.list().iter().any(|t| t.state != State::Done) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "not done after release"
        );
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read(dir.join("test.bin")).unwrap(), body);
    // The first resumes from its offsets: only the rest of it, plus the whole second. Some
    // bytes in flight are wasted when work stealing cuts a connection short; a restart
    // from 0 would add all of `held.done` (at least 500 KB).
    let resent = site.sent.load(SeqCst) - before;
    let expected = 2 * body.len() as u64 - held.done;
    assert!(
        resent < expected + held.done / 2,
        "first download restarted ({resent} bytes sent after release, expected {expected})"
    );
    server.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}
