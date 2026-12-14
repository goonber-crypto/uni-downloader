//! Torrent checks for Phase 2, against a local librqbit seeder found through a tiny local
//! HTTP tracker. No internet: DHT and LSD are off on both sides.

use std::{
    net::SocketAddr,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions,
    limits::LimitsConfig,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::sleep,
};
use udl_core::{Queue, State, Task, engine::torrent::TorrentConfig};
use uuid::Uuid;

fn temp_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("udl-torrent-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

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

/// An HTTP tracker that answers every announce with one fixed peer.
async fn tracker(peer: SocketAddr) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let SocketAddr::V4(v4) = peer else { return };
                let mut body = b"d8:intervali5e5:peers6:".to_vec();
                body.extend_from_slice(&v4.ip().octets());
                body.extend_from_slice(&v4.port().to_be_bytes());
                body.push(b'e');
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    (url, task)
}

fn local_session_opts(upload_bps: Option<u32>) -> SessionOptions {
    SessionOptions {
        dht: None,
        persistence: None,
        listen: Some(ListenerOptions {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }),
        disable_local_service_discovery: true,
        ratelimits: LimitsConfig {
            upload_bps: upload_bps.and_then(NonZeroU32::new),
            download_bps: None,
        },
        ..Default::default()
    }
}

struct Seed {
    session: Arc<Session>,
    torrent: Vec<u8>,
    magnet: String,
    files: Vec<(String, Vec<u8>)>,
    _tracker: JoinHandle<()>,
}

/// A seeder sharing a folder "pack" with three files, announced on a local tracker.
async fn seeder(upload_bps: Option<u32>) -> Seed {
    let root = temp_dir();
    let dir = root.join("pack");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let files = vec![
        ("a.bin".to_owned(), bytes(1_500_000, 1)),
        ("b.bin".to_owned(), bytes(700_000, 2)),
        ("sub/c.bin".to_owned(), bytes(1_900_000, 3)),
    ];
    for (name, data) in &files {
        std::fs::write(dir.join(name), data).unwrap();
    }
    let session = Session::new_with_opts(root.clone(), local_session_opts(upload_bps))
        .await
        .unwrap();
    let addr = session.listen_addr().unwrap();
    let (url, tracker) = tracker(SocketAddr::from(([127, 0, 0, 1], addr.port()))).await;
    let (created, _) = session
        .create_and_serve_torrent(
            &dir,
            CreateTorrentOptions {
                name: Some("pack"),
                trackers: vec![url.clone()],
                piece_length: Some(65536),
            },
        )
        .await
        .unwrap();
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&dn=pack&tr={}",
        created.info_hash().as_string(),
        url
    );
    Seed {
        session,
        torrent: created.as_bytes().unwrap().to_vec(),
        magnet,
        files,
        _tracker: tracker,
    }
}

fn test_config() -> TorrentConfig {
    TorrentConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        dht: false,
        lsd: false,
        ..Default::default()
    }
}

async fn wait_state(q: &Queue, id: Uuid, secs: u64, stop: impl Fn(&Task) -> bool) -> Task {
    let start = Instant::now();
    loop {
        let t = q.list().into_iter().find(|t| t.id == id).unwrap();
        if let State::Failed { error } = &t.state {
            panic!("task failed: {error}");
        }
        if stop(&t) {
            return t;
        }
        assert!(
            start.elapsed() < Duration::from_secs(secs),
            "timed out: {t:?}"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

fn finished(t: &Task) -> bool {
    matches!(t.state, State::Seeding | State::Done)
}

fn assert_files(folder: &Path, files: &[(String, Vec<u8>)]) {
    for (name, data) in files {
        let got = std::fs::read(folder.join(name)).unwrap_or_default();
        assert!(got == *data, "{name} differs ({} bytes)", got.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_file_downloads_from_a_local_seeder() {
    let seed = seeder(None).await;
    let (data, dest) = (temp_dir(), temp_dir());
    let file = dest.join("pack.torrent");
    std::fs::write(&file, &seed.torrent).unwrap();

    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    let t = q.add(file.to_str().unwrap(), &dest).await.unwrap();
    let t = wait_state(&q, t.id, 60, finished).await;
    assert_eq!(t.name, "pack");
    assert_eq!(t.total, Some(4_100_000));
    assert_eq!(t.done, 4_100_000);
    assert_files(&dest.join("pack"), &seed.files);

    // Nobody downloads from us, so with the default ratio of 1.0 it keeps seeding.
    assert_eq!(t.state, State::Seeding);
    q.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magnet_fetches_the_file_list_then_downloads() {
    let seed = seeder(None).await;
    let (data, dest) = (temp_dir(), temp_dir());
    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    q.torrent()
        .unwrap()
        .set_seed_rules(udl_core::engine::torrent::SeedRules {
            ratio: 0.0,
            minutes: None,
        })
        .unwrap();
    let t = q.add(&seed.magnet, &dest).await.unwrap();
    assert_eq!(t.name, "pack", "name from dn= before the file list arrives");
    let t = wait_state(&q, t.id, 60, |t| t.state == State::Done).await;
    assert_files(&dest.join("pack"), &seed.files);
    assert_eq!(t.done, 4_100_000);
    // The same torrent again is refused while it is in the list.
    assert!(q.add(&seed.magnet, &dest).await.is_err());
    q.shutdown().await;
}

/// Pause halfway, close the app, open it again, resume: the download continues from the
/// pieces already on disk and the files match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_resumes_after_pause_and_restart() {
    let seed = seeder(Some(1_000_000)).await;
    let (data, dest) = (temp_dir(), temp_dir());
    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    let t = q.add(&seed.magnet, &dest).await.unwrap();
    let t = wait_state(&q, t.id, 60, |t| t.done >= 1_000_000).await;
    q.pause(t.id).await.unwrap();
    let paused_at = q.list()[0].done;
    q.shutdown().await;
    drop(q);
    sleep(Duration::from_millis(500)).await;

    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    let t = q.list().into_iter().next().unwrap();
    assert_eq!(t.state, State::Paused);
    q.resume(t.id).await.unwrap();
    let t = wait_state(&q, t.id, 60, finished).await;
    assert_files(&dest.join("pack"), &seed.files);
    let uploaded = seed
        .session
        .with_torrents(|it| it.map(|(_, h)| h.stats().uploaded_bytes).sum::<u64>());
    assert!(
        uploaded < 4_100_000 + 600_000,
        "seeder sent {uploaded} bytes: the {paused_at} bytes from before the restart were fetched again"
    );
    assert_eq!(t.done, 4_100_000);
    q.shutdown().await;
}

/// Task 2.3: with ratio 0.1, a finished torrent seeds until it has uploaded 10% of its
/// size, then goes Done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_stops_at_the_ratio() {
    let seed = seeder(None).await;
    let (data, dest) = (temp_dir(), temp_dir());
    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    let engine = q.torrent().unwrap().clone();
    engine
        .set_seed_rules(udl_core::engine::torrent::SeedRules {
            ratio: 0.1,
            minutes: None,
        })
        .unwrap();
    let t = q.add(&seed.magnet, &dest).await.unwrap();
    let t = wait_state(&q, t.id, 60, |t| t.state == State::Seeding).await;

    // The first seeder leaves; a new peer can only get the data from us.
    seed.session.stop().await;
    let ours = engine.session().listen_addr().unwrap();
    let peer = Session::new_with_opts(temp_dir(), local_session_opts(None))
        .await
        .unwrap();
    peer.add_torrent(
        AddTorrent::from_bytes(seed.torrent.clone()),
        Some(AddTorrentOptions {
            output_folder: Some(temp_dir().to_string_lossy().into_owned()),
            initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], ours.port()))]),
            disable_trackers: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    wait_state(&q, t.id, 60, |t| t.state == State::Done).await;
    q.shutdown().await;
}

/// Task 2.2: a file that is not picked never shows up on disk, even though pieces cross
/// into it; picking it later fetches it; removing with files leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unpicked_files_stay_off_the_disk() {
    // The seeder sends one 16 KiB block a second until the pick below is made, so no
    // 64 KiB piece finishes before it: a file keeps the data it already has when it is
    // unpicked, so a pick that came late would leave b.bin. (A lower limit fails each
    // block outright instead of slowing it.)
    let seed = seeder(Some(16_384)).await;
    let (data, dest) = (temp_dir(), temp_dir());
    let file = dest.join("pack.torrent");
    std::fs::write(&file, &seed.torrent).unwrap();
    let q = Queue::open_with(&data, &test_config()).await.unwrap();
    let engine = q.torrent().unwrap().clone();
    let t = q.add(file.to_str().unwrap(), &dest).await.unwrap();

    // Drop b.bin (index 1) as soon as the file list is known.
    let start = Instant::now();
    while let Err(e) = engine.set_files(t.id, &[0, 2]).await {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "set_files: {e:#}"
        );
        sleep(Duration::from_millis(20)).await;
    }
    seed.session
        .ratelimits
        .set_upload_bps(NonZeroU32::new(800_000));
    let names: Vec<(String, bool)> = engine
        .files(t.id)
        .unwrap()
        .into_iter()
        .map(|f| (f.path.replace('\\', "/"), f.selected))
        .collect();
    assert_eq!(
        names,
        [
            ("a.bin".into(), true),
            ("b.bin".into(), false),
            ("sub/c.bin".into(), true)
        ]
    );
    // The total counts whole pieces, so it is a bit more than the two files.
    let t = wait_state(&q, t.id, 60, |t| {
        finished(t) && t.total.is_some_and(|n| (3_400_000..4_100_000).contains(&n))
    })
    .await;
    let folder = dest.join("pack");
    assert_files(&folder, &[seed.files[0].clone(), seed.files[2].clone()]);
    assert!(!folder.join("b.bin").exists(), "unpicked file is on disk");

    // Pick it again: it appears and completes.
    engine.set_files(t.id, &[0, 1, 2]).await.unwrap();
    wait_state(&q, t.id, 60, |t| finished(t) && t.done == 4_100_000).await;
    assert_files(&folder, &seed.files);

    q.remove(t.id, true).await.unwrap();
    assert!(
        !folder.exists(),
        "left behind: {:?}",
        std::fs::read_dir(&folder).map(|d| d.count())
    );
    q.shutdown().await;
}
