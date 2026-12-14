//! Built-in WARP (Task 4.6): registers a free WARP device with Cloudflare and turns the
//! answer into a WireGuard tunnel, so the 1.1.1.1 app is not needed. The request format
//! was read from wgcf (github.com/ViRb3/wgcf, MIT license); no code was copied.
//!
//! This is an unofficial API that Cloudflare can change or close at any time. Every use
//! of it is in this file, so it can be fixed or removed in one place. The app names
//! itself in the User-Agent and uses ordinary TLS; it does not pretend to be the
//! 1.1.1.1 app. If Cloudflare refuses that, the caller offers the 1.1.1.1 app instead.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use boringtun::x25519;
use ipnet::IpNet;
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};

use super::{SecretKey, TunnelConfig, keys::StoredSecret};

pub const API: &str = "https://api.cloudflareclient.com/v0a5641";
/// The version of the API contract the request follows (wgcf's).
const CLIENT_VERSION: &str = "a-6.38.9-5641";
const TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_PORT: u16 = 2408;
/// WARP's MTU, as in the 1.1.1.1 app (PLAN.md research, WARP point 7).
const MTU: u16 = 1280;

/// What the app keeps about its WARP device in the database. The device's token goes to
/// the keychain with the private key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarpDevice {
    pub id: String,
    /// Endpoints to try, the default first (Task 4.8 picks among them).
    pub endpoints: Vec<String>,
    pub warp_plus: bool,
}

pub struct Registered {
    pub config: TunnelConfig,
    pub secret: StoredSecret,
    pub device: WarpDevice,
}

#[derive(Deserialize)]
struct RegResponse {
    id: String,
    token: String,
    #[serde(default)]
    account: Account,
    config: DeviceConfig,
}

#[derive(Deserialize, Default)]
struct Account {
    #[serde(default)]
    warp_plus: bool,
}

#[derive(Deserialize)]
struct DeviceConfig {
    peers: Vec<Peer>,
    interface: Interface,
}

#[derive(Deserialize)]
struct Peer {
    public_key: String,
    endpoint: Endpoint,
}

#[derive(Deserialize)]
struct Endpoint {
    #[serde(default)]
    host: String,
    #[serde(default)]
    v4: String,
    #[serde(default)]
    v6: String,
    #[serde(default)]
    ports: Vec<u16>,
}

#[derive(Deserialize)]
struct Interface {
    addresses: Addresses,
}

#[derive(Deserialize)]
struct Addresses {
    #[serde(default)]
    v4: String,
    #[serde(default)]
    v6: String,
}

/// A new WireGuard key pair from the OS random source.
fn new_keypair() -> Result<([u8; 32], [u8; 32])> {
    let mut private = [0u8; 32];
    getrandom::fill(&mut private).map_err(|e| anyhow::anyhow!("no random source: {e}"))?;
    private[0] &= 248;
    private[31] = (private[31] & 127) | 64;
    let public = x25519::PublicKey::from(&x25519::StaticSecret::from(private));
    Ok((private, *public.as_bytes()))
}

/// Registers a new free WARP device at `api` (normally `API`). Sends only a fresh public
/// key; the private key never leaves the PC.
pub async fn warp_register(client: &reqwest::Client, api: &str) -> Result<Registered> {
    let (private, public) = new_keypair()?;
    let body = serde_json::json!({
        "key": STANDARD.encode(public),
        "install_id": "",
        "fcm_token": "",
        "tos": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "model": "PC",
        "serial_number": "",
        "locale": "en_US",
        "key_type": "curve25519",
        "tunnel_type": "wireguard",
    });
    let resp = client
        .post(format!("{api}/reg"))
        .header("CF-Client-Version", CLIENT_VERSION)
        .header(
            header::USER_AGENT,
            concat!("UniDownloader/", env!("CARGO_PKG_VERSION")),
        )
        .header(header::CONTENT_TYPE, "application/json; charset=UTF-8")
        .body(body.to_string())
        .timeout(TIMEOUT)
        .send()
        .await
        .context("Cannot reach Cloudflare.")?;
    match resp.status() {
        s if s.is_success() => {}
        StatusCode::TOO_MANY_REQUESTS => {
            bail!("Cloudflare is not taking new devices right now (too many requests).")
        }
        s => bail!("Cloudflare refused the registration (HTTP {}).", s.as_u16()),
    }
    let text = resp.text().await.context("Cannot reach Cloudflare.")?;
    let reg: RegResponse = serde_json::from_str(&text)
        .context("Cloudflare sent an answer this app does not understand.")?;
    to_tunnel(reg, private)
}

fn to_tunnel(reg: RegResponse, private: [u8; 32]) -> Result<Registered> {
    let peer = reg
        .config
        .peers
        .first()
        .context("Cloudflare sent no WARP server.")?;
    let peer_public_key: [u8; 32] = STANDARD
        .decode(&peer.public_key)
        .ok()
        .and_then(|k| k.try_into().ok())
        .context("Cloudflare sent a damaged server key.")?;
    let addresses = &reg.config.interface.addresses;
    let mut address = Vec::new();
    if let Some(IpAddr::V4(a)) = host_part(&addresses.v4).and_then(|h| h.parse().ok()) {
        address.push(IpNet::new(a.into(), 32)?);
    }
    if let Some(IpAddr::V6(a)) = host_part(&addresses.v6).and_then(|h| h.parse().ok()) {
        address.push(IpNet::new(a.into(), 128)?);
    }
    if address.is_empty() {
        bail!("Cloudflare sent no tunnel address.");
    }
    let ports = match peer.endpoint.ports.is_empty() {
        true => vec![DEFAULT_PORT],
        false => peer.endpoint.ports.clone(),
    };
    // An IP address first: no DNS lookup is needed to reach it.
    let e = &peer.endpoint;
    let hosts: Vec<String> = [&e.v4, &e.host, &e.v6]
        .into_iter()
        .filter_map(|h| host_part(h))
        .collect();
    let endpoints: Vec<String> = hosts
        .iter()
        .flat_map(|h| ports.iter().map(move |p| join(h, *p)))
        .collect();
    let endpoint = endpoints
        .first()
        .cloned()
        .context("Cloudflare sent no server address.")?;
    let dns = [
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(1, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1001)),
    ];
    Ok(Registered {
        config: TunnelConfig {
            name: "Cloudflare WARP".into(),
            key_ref: format!("warp-{}", reg.id),
            address,
            dns: dns.into(),
            peer_public_key,
            endpoint,
            allowed_ips: vec!["0.0.0.0/0".parse()?, "::/0".parse()?],
            keepalive: Some(25),
            mtu: MTU,
        },
        secret: StoredSecret {
            key: SecretKey {
                private,
                preshared: None,
            },
            warp_token: Some(reg.token),
        },
        device: WarpDevice {
            id: reg.id,
            endpoints,
            warp_plus: reg.account.warp_plus,
        },
    })
}

/// The host of "host", "host:port", "v4:port" or "[v6]:port"; `None` if empty.
fn host_part(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a.ip().to_string());
    }
    if s.parse::<IpAddr>().is_ok() {
        return Some(s.to_owned());
    }
    match s.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => Some(host.to_owned()),
        _ => Some(s.to_owned()),
    }
}

fn join(host: &str, port: u16) -> String {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(a)) => format!("[{a}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    /// Answers one request with `status` and `body`; returns the request it got.
    async fn mock(status: u16, body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len: usize = text[..end]
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if req.len() >= end + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        (format!("http://{addr}/v0a5641"), task)
    }

    // Shaped like the API's answer; the server key is WARP's published one.
    const OK: &str = r#"{"id":"dev-1","type":"a","model":"PC","account":{"id":"acc","account_type":"free","warp_plus":false,"license":"L1"},"token":"tok-1","warp_enabled":true,"config":{"client_id":"abc","peers":[{"public_key":"bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=","endpoint":{"v4":"162.159.192.1:0","v6":"[2606:4700:d0::a29f:c001]:0","host":"engage.cloudflareclient.com:2408","ports":[2408,500,1701,4500]}}],"interface":{"addresses":{"v4":"172.16.0.2","v6":"2606:4700:110:8a36::1"}},"services":{"http_proxy":"172.16.0.1:2480"}}}"#;

    #[tokio::test]
    async fn registers_and_builds_a_tunnel() {
        let (api, server) = mock(200, OK).await;
        let r = warp_register(&reqwest::Client::new(), &api).await.unwrap();
        let req = server.await.unwrap();
        assert!(req.starts_with("POST /v0a5641/reg HTTP/1.1"), "{req}");
        let lower = req.to_lowercase();
        assert!(lower.contains("cf-client-version: a-6.38.9-5641"));
        assert!(lower.contains("user-agent: unidownloader/"));
        let body: serde_json::Value =
            serde_json::from_str(&req[req.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        let public = x25519::PublicKey::from(&x25519::StaticSecret::from(r.secret.key.private));
        assert_eq!(body["key"], STANDARD.encode(public.as_bytes()));
        assert_eq!(body["tunnel_type"], "wireguard");
        assert!(
            !req.contains(&STANDARD.encode(r.secret.key.private)),
            "private key sent"
        );

        let c = &r.config;
        assert_eq!(c.endpoint, "162.159.192.1:2408");
        let addrs: Vec<String> = c.address.iter().map(|a| a.to_string()).collect();
        assert_eq!(addrs, ["172.16.0.2/32", "2606:4700:110:8a36::1/128"]);
        assert_eq!(c.mtu, 1280);
        assert_eq!(c.key_ref, "warp-dev-1");
        assert_eq!(
            STANDARD.encode(c.peer_public_key),
            "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo="
        );
        assert_eq!(r.secret.warp_token.as_deref(), Some("tok-1"));
        assert_eq!(r.device.id, "dev-1");
        assert_eq!(r.device.endpoints.len(), 12);
        assert!(
            r.device
                .endpoints
                .contains(&"162.159.192.1:500".to_string())
        );
        assert!(
            r.device
                .endpoints
                .contains(&"engage.cloudflareclient.com:4500".to_string())
        );
        assert!(
            r.device
                .endpoints
                .contains(&"[2606:4700:d0::a29f:c001]:2408".to_string())
        );
    }

    #[tokio::test]
    async fn too_many_requests() {
        let (api, _server) = mock(429, "{}").await;
        let e = warp_register(&reqwest::Client::new(), &api)
            .await
            .err()
            .unwrap();
        assert!(format!("{e:#}").contains("too many requests"), "{e:#}");
    }

    #[tokio::test]
    async fn garbage_answer() {
        let (api, _server) = mock(200, "<html>nope</html>").await;
        let e = warp_register(&reqwest::Client::new(), &api)
            .await
            .err()
            .unwrap();
        assert!(format!("{e:#}").contains("does not understand"), "{e:#}");
    }

    #[test]
    fn host_parts() {
        assert_eq!(
            host_part("162.159.192.1:0").as_deref(),
            Some("162.159.192.1")
        );
        assert_eq!(
            host_part("[2606:4700:d0::a29f:c001]:0").as_deref(),
            Some("2606:4700:d0::a29f:c001")
        );
        assert_eq!(
            host_part("2606:4700:d0::a29f:c001").as_deref(),
            Some("2606:4700:d0::a29f:c001")
        );
        assert_eq!(
            host_part("engage.cloudflareclient.com:2408").as_deref(),
            Some("engage.cloudflareclient.com")
        );
        assert_eq!(
            host_part("engage.cloudflareclient.com").as_deref(),
            Some("engage.cloudflareclient.com")
        );
        assert_eq!(host_part(" "), None);
    }
}
