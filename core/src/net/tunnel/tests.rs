//! The tunnel against a second WireGuard peer in the same process: handshake, the SOCKS
//! login, TCP both ways, and "down" when the far end stops answering.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use boringtun::x25519;
use tokio::net::UdpSocket;

use super::{
    SecretKey, TunnelConfig, start_tunnel,
    wg::{Loops, Wg},
};

fn keypair() -> (SecretKey, [u8; 32]) {
    let mut private = [0u8; 32];
    getrandom::fill(&mut private).unwrap();
    let public = x25519::PublicKey::from(&x25519::StaticSecret::from(private));
    (
        SecretKey {
            private,
            preshared: None,
        },
        *public.as_bytes(),
    )
}

fn config(address: &str, peer: [u8; 32], endpoint: SocketAddr) -> TunnelConfig {
    TunnelConfig {
        name: "test".into(),
        key_ref: String::new(),
        address: vec![address.parse().unwrap()],
        dns: vec![],
        peer_public_key: peer,
        endpoint: endpoint.to_string(),
        allowed_ips: vec!["0.0.0.0/0".parse().unwrap()],
        keepalive: None,
        mtu: 1280,
    }
}

/// The far end: a WireGuard peer at 10.9.0.2 on 127.0.0.1, serving HTTP on port 80
/// inside its own stack. Dropping it stops its tunnel.
struct Far {
    endpoint: SocketAddr,
    public: [u8; 32],
    _loops: Loops,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Far {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn far_end(client_public: [u8; 32], body: usize) -> Far {
    let (key, public) = keypair();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let endpoint = udp.local_addr().unwrap();
    let wg = Wg::new(
        &config("10.9.0.2/32", client_public, endpoint),
        &key,
        udp,
        None,
    );
    let loops = wg.spawn();
    let server = tokio::spawn(serve_http(wg, body));
    Far {
        endpoint,
        public,
        _loops: loops,
        server,
    }
}

async fn serve_http(wg: Arc<Wg>, size: usize) {
    loop {
        let conn = wg.accept_tcp(80).await.unwrap();
        tokio::spawn(async move {
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n");
            conn.write_all(head.as_bytes()).await.unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            let mut left = size;
            while left > 0 {
                let n = left.min(chunk.len());
                conn.write_all(&chunk[..n]).await.unwrap();
                left -= n;
            }
            conn.shutdown();
            let _ = conn.read(&mut buf).await; // until the client closes too
        });
    }
}

fn client(proxy: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy).unwrap())
        .build()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socks_carries_http_through_wireguard() {
    let (key, public) = keypair();
    let size = 4 * 1024 * 1024;
    let far = far_end(public, size).await;
    let tunnel = start_tunnel(config("10.9.0.1/32", far.public, far.endpoint), key)
        .await
        .unwrap();
    assert!(
        tunnel.wait_up(Duration::from_secs(10)).await,
        "no handshake"
    );
    assert!(tunnel.status().last_handshake.is_some());

    let http = client(&tunnel.proxy_url());
    let started = Instant::now();
    let body = http
        .get("http://10.9.0.2/file")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let secs = started.elapsed().as_secs_f64();
    assert_eq!(body.len(), size);
    assert!(body.iter().all(|&b| b == b'x'));
    eprintln!("{:.1} MB/s through the tunnel", size as f64 / secs / 1e6);

    // The login is required.
    let wrong = tunnel.proxy_url().replacen("socks5h://", "socks5h://x", 1);
    assert!(
        client(&wrong)
            .get("http://10.9.0.2/file")
            .send()
            .await
            .is_err()
    );

    // The far end stops answering: a waiting connection makes the tunnel report down
    // within 5 s, and new connections fail at once instead of going anywhere else.
    drop(far);
    let attempt = tokio::spawn(async move { http.get("http://10.9.0.2/file").send().await });
    let t = Instant::now();
    while tunnel.is_up() {
        assert!(t.elapsed() < Duration::from_secs(6), "still up after 6 s");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("down after {:.1} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    let refused = client(&tunnel.proxy_url())
        .get("http://10.9.0.2/file")
        .send()
        .await;
    assert!(refused.is_err());
    assert!(t.elapsed() < Duration::from_secs(2));
    attempt.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_server_is_never_up() {
    let (key, _) = keypair();
    let (_, nobody) = keypair();
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap(); // reads nothing
    let tunnel = start_tunnel(
        config("10.9.0.1/32", nobody, silent.local_addr().unwrap()),
        key,
    )
    .await
    .unwrap();
    assert!(!tunnel.wait_up(Duration::from_secs(4)).await);
    let refused = client(&tunnel.proxy_url())
        .get("http://10.9.0.2/file")
        .send()
        .await;
    assert!(refused.is_err());
    assert_eq!(tunnel.status().last_handshake, None);
}

/// Task 4.5 in small: downloads wait for the tunnel, run through it, and are held as
/// "Paused: VPN down" once it stops answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_uses_the_tunnel_and_holds_when_it_dies() {
    use crate::{StallReason, State};

    let (key, public) = keypair();
    let size = 2 * 1024 * 1024;
    let far = far_end(public, size).await;
    let tunnel = start_tunnel(config("10.9.0.1/32", far.public, far.endpoint), key)
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("udl-tunnel-{}", uuid::Uuid::new_v4()));
    let q = crate::Queue::open_tunneled(&dir, tunnel).await.unwrap();
    let id = q.add("http://10.9.0.2/file.bin", &dir).await.unwrap().id;
    let t = Instant::now();
    loop {
        let task = q.list().into_iter().find(|t| t.id == id).unwrap();
        if task.state == State::Done {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "{:?}", task.state);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        std::fs::metadata(dir.join("file.bin")).unwrap().len(),
        size as u64
    );

    drop(far);
    let id = q.add("http://10.9.0.2/other.bin", &dir).await.unwrap().id;
    let vpn_down = State::Stalled {
        reason: StallReason::VpnDown,
    };
    let t = Instant::now();
    loop {
        let task = q.list().into_iter().find(|t| t.id == id).unwrap();
        if task.state == vpn_down {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", task.state);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    eprintln!("held after {:.1} s", t.elapsed().as_secs_f64());
    assert!(q.net_status().held);
    q.shutdown().await;
    drop(q);
    let _ = std::fs::remove_dir_all(&dir);
}
