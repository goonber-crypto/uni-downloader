//! The built-in VPN (Phase 4): a WireGuard client inside the app that carries only the
//! app's own downloads. No driver, no admin rights, nothing else on the PC changes.

pub mod conf;
pub mod keys;
mod socks;
#[cfg(test)]
mod tests;
pub mod warp_account;
pub(crate) mod wg;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

pub use conf::parse_wg_conf;

use crate::net::WarpStatus;
use wg::Wg;

/// One tunnel. Holds no secret: `key_ref` names the keychain entry with the keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelConfig {
    pub name: String,
    pub key_ref: String,
    pub address: Vec<IpNet>,
    /// DNS servers inside the tunnel.
    pub dns: Vec<IpAddr>,
    pub peer_public_key: [u8; 32],
    /// `host:port`; a hostname is resolved when the tunnel starts.
    pub endpoint: String,
    pub allowed_ips: Vec<IpNet>,
    /// Seconds between keepalives.
    pub keepalive: Option<u16>,
    pub mtu: u16,
}

/// The secrets of a tunnel. Kept only in memory and in the OS keychain.
#[derive(Clone, PartialEq)]
pub struct SecretKey {
    pub private: [u8; 32],
    pub preshared: Option<[u8; 32]>,
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

/// What the built-in VPN is doing (Task 4.3).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TunnelStatus {
    /// The far end answers (checked within seconds while downloads run).
    pub up: bool,
    /// Unix seconds of the last completed WireGuard handshake.
    pub last_handshake: Option<u64>,
    /// What the far side's network sees, from the last leak check.
    pub egress_ip: Option<IpAddr>,
    /// Cloudflare location of the exit, e.g. "FRA".
    pub colo: Option<String>,
    /// The exit is Cloudflare WARP (the trace says `warp=on` or `plus`).
    pub warp: bool,
}

/// A tunnel is rebuilt (endpoint looked up again, new UDP socket) after being down this
/// long: the PC may have moved to another network.
const REBUILD_AFTER: Duration = Duration::from_secs(60);
const RETRY_START: Duration = Duration::from_secs(5);

struct Shared {
    wg: watch::Sender<Option<Arc<Wg>>>,
    exit: Mutex<Option<WarpStatus>>,
}

/// A running tunnel: a SOCKS5 port on 127.0.0.1 whose connections use it. Dropping the
/// handle stops the port and the tunnel.
pub struct TunnelHandle {
    shared: Arc<Shared>,
    socks: SocketAddr,
    creds: Arc<socks::Credentials>,
    tasks: Vec<JoinHandle<()>>,
}

/// Starts the tunnel and its SOCKS5 port. Returns at once: the handshake runs in the
/// background and `status().up` turns true once the far end answers. A tunnel that
/// cannot start (no network yet) keeps retrying; until then the port refuses every
/// connection, so nothing goes out another way.
pub async fn start_tunnel(cfg: TunnelConfig, key: SecretKey) -> Result<TunnelHandle> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let socks = listener.local_addr()?;
    let creds = Arc::new(socks::Credentials::random());
    let (tx, rx) = watch::channel(None);
    let shared = Arc::new(Shared {
        wg: tx,
        exit: Mutex::default(),
    });
    let tasks = vec![
        tokio::spawn(socks::serve(listener, creds.clone(), rx)),
        tokio::spawn(supervise(cfg, key, shared.clone())),
    ];
    Ok(TunnelHandle {
        shared,
        socks,
        creds,
        tasks,
    })
}

impl TunnelHandle {
    pub fn socks_addr(&self) -> SocketAddr {
        self.socks
    }

    /// The proxy URL for reqwest and librqbit, with the per-run login. `socks5h` sends
    /// host names to the tunnel's DNS. Never log it.
    pub fn proxy_url(&self) -> String {
        format!(
            "socks5h://{}:{}@{}",
            self.creds.user, self.creds.pass, self.socks
        )
    }

    pub fn is_up(&self) -> bool {
        self.shared.wg.borrow().as_ref().is_some_and(|w| w.is_up())
    }

    pub fn status(&self) -> TunnelStatus {
        let wg = self.shared.wg.borrow().clone();
        let exit = self
            .shared
            .exit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        TunnelStatus {
            up: wg.as_ref().is_some_and(|w| w.is_up()),
            last_handshake: wg
                .and_then(|w| w.since_handshake())
                .map(|d| now.saturating_sub(d.as_secs())),
            warp: exit.as_ref().is_some_and(|e| e.is_on()),
            egress_ip: exit.as_ref().and_then(|e| e.egress_ip),
            colo: exit.and_then(|e| e.colo),
        }
    }

    /// Records what the trace page said through the tunnel (Task 4.4).
    pub fn set_exit(&self, trace: WarpStatus) {
        *self.shared.exit.lock().unwrap_or_else(|e| e.into_inner()) = Some(trace);
    }

    /// Starts a new handshake now, for example after the PC changed networks.
    pub fn kick(&self) {
        if let Some(w) = self.shared.wg.borrow().as_ref() {
            w.handshake(true);
        }
    }

    /// Waits until the tunnel is up; false if `max` passes first.
    pub async fn wait_up(&self, max: Duration) -> bool {
        let until = Instant::now() + max;
        while Instant::now() < until {
            if self.is_up() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.is_up()
    }
}

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// Keeps one tunnel running: starts it, and rebuilds it when it has been down for
/// `REBUILD_AFTER`. Connections on a replaced tunnel are closed by the SOCKS server.
async fn supervise(cfg: TunnelConfig, key: SecretKey, shared: Arc<Shared>) {
    loop {
        let wg = match Wg::connect(&cfg, &key).await {
            Ok(wg) => wg,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "tunnel did not start; retrying");
                tokio::time::sleep(RETRY_START).await;
                continue;
            }
        };
        let loops = wg.spawn();
        shared.wg.send_replace(Some(wg.clone()));
        let mut down_since: Option<Instant> = None;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if wg.is_up() {
                down_since = None;
            } else if down_since.get_or_insert_with(Instant::now).elapsed() >= REBUILD_AFTER {
                break;
            }
        }
        tracing::warn!("tunnel down for a minute: reconnecting");
        shared.wg.send_replace(None);
        drop(loops);
    }
}
