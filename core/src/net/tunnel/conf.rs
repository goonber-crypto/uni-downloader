//! WireGuard `.conf` files (Task 4.2): the `[Interface]` and the one `[Peer]` the built-in
//! VPN needs. Pure: the caller stores the private key in the keychain.

use std::net::IpAddr;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ipnet::IpNet;

use super::{SecretKey, TunnelConfig};

/// MTU for imported files that do not set one (WireGuard's usual default).
pub const DEFAULT_MTU: u16 = 1420;

/// Reads a WireGuard config. Rejects files without a private key, address, peer key or
/// endpoint, and files with more than one peer. `name` is shown to the user.
pub fn parse_wg_conf(name: &str, text: &str) -> Result<(TunnelConfig, SecretKey)> {
    #[derive(PartialEq)]
    enum Section {
        None,
        Interface,
        Peer,
        Other,
    }
    let mut section = Section::None;
    let (mut interfaces, mut peers) = (0, 0);
    let mut key = None;
    let mut address = Vec::new();
    let mut dns = Vec::new();
    let mut mtu = None;
    let mut peer_key = None;
    let mut preshared = None;
    let mut endpoint = None;
    let mut allowed = Vec::new();
    let mut keepalive = None;

    for (n, raw) in text.lines().enumerate() {
        let line = raw.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(head) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = match head.trim().to_ascii_lowercase().as_str() {
                "interface" => {
                    interfaces += 1;
                    Section::Interface
                }
                "peer" => {
                    peers += 1;
                    Section::Peer
                }
                _ => Section::Other,
            };
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .with_context(|| format!("Line {} is not `Key = Value`.", n + 1))?;
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        let list = || v.split(',').map(str::trim).filter(|s| !s.is_empty());
        match (&section, k.as_str()) {
            (Section::Interface, "privatekey") => key = Some(decode_key(v, "PrivateKey")?),
            (Section::Interface, "address") => {
                for a in list() {
                    address.push(parse_net(a).with_context(|| format!("Bad Address {a}"))?);
                }
            }
            (Section::Interface, "dns") => {
                // DNS may also hold search domains; only addresses are used.
                dns.extend(list().filter_map(|d| d.parse::<IpAddr>().ok()));
            }
            (Section::Interface, "mtu") => {
                let m: u16 = v.parse().with_context(|| format!("Bad MTU {v}"))?;
                ensure!((576..=9000).contains(&m), "MTU {m} is out of range.");
                mtu = Some(m);
            }
            (Section::Peer, "publickey") => peer_key = Some(decode_key(v, "PublicKey")?),
            (Section::Peer, "presharedkey") => preshared = Some(decode_key(v, "PresharedKey")?),
            (Section::Peer, "endpoint") => endpoint = Some(parse_endpoint(v)?),
            (Section::Peer, "allowedips") => {
                for a in list() {
                    allowed.push(parse_net(a).with_context(|| format!("Bad AllowedIPs {a}"))?);
                }
            }
            (Section::Peer, "persistentkeepalive") if v != "off" => {
                keepalive = Some(v.parse().with_context(|| format!("Bad keepalive {v}"))?)
            }
            (Section::None, _) => bail!("Line {} is outside [Interface] and [Peer].", n + 1),
            _ => {} // other keys (ListenPort, PostUp, ...) do not apply to the built-in VPN
        }
    }

    ensure!(
        interfaces == 1,
        "The file needs exactly one [Interface] section."
    );
    ensure!(peers > 0, "The file has no [Peer] section.");
    ensure!(
        peers == 1,
        "The file has {peers} [Peer] sections; the built-in VPN supports one."
    );
    let key = key.context("The file has no PrivateKey.")?;
    ensure!(!address.is_empty(), "The file has no Address.");
    let cfg = TunnelConfig {
        name: name.to_owned(),
        key_ref: String::new(),
        address,
        dns,
        peer_public_key: peer_key.context("The [Peer] has no PublicKey.")?,
        endpoint: endpoint.context("The [Peer] has no Endpoint.")?,
        allowed_ips: allowed,
        keepalive,
        mtu: mtu.unwrap_or(DEFAULT_MTU),
    };
    let secret = SecretKey {
        private: key,
        preshared,
    };
    Ok((cfg, secret))
}

fn decode_key(v: &str, what: &str) -> Result<[u8; 32]> {
    let bytes = STANDARD
        .decode(v)
        .ok()
        .with_context(|| format!("{what} is not valid base64."))?;
    bytes
        .try_into()
        .ok()
        .with_context(|| format!("{what} is not 32 bytes long."))
}

/// `10.0.0.2/32`, or a bare address (a single host).
fn parse_net(s: &str) -> Result<IpNet> {
    Ok(match s.contains('/') {
        true => s.parse()?,
        false => IpNet::from(s.parse::<IpAddr>()?),
    })
}

/// `host:port` or `[v6]:port`; hostnames are resolved when the tunnel starts.
fn parse_endpoint(v: &str) -> Result<String> {
    let (host, port) = v
        .rsplit_once(':')
        .with_context(|| format!("Endpoint {v} has no port."))?;
    port.parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .with_context(|| format!("Endpoint {v} has a bad port."))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ensure!(
        !host.is_empty() && (host.parse::<IpAddr>().is_ok() || !host.contains(':')),
        "Endpoint {v} has a bad host."
    );
    Ok(v.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
    const KEY_B: &str = "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=";

    fn minimal() -> String {
        format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 172.16.0.2/32\n\n\
             [Peer]\nPublicKey = {KEY_B}\nEndpoint = 162.159.192.1:2408\n"
        )
    }

    #[test]
    fn minimal_file() {
        let (c, k) = parse_wg_conf("Mine", &minimal()).unwrap();
        assert_eq!(c.name, "Mine");
        assert_eq!(k.private, STANDARD.decode(KEY_A).unwrap()[..]);
        assert!(k.preshared.is_none());
        assert_eq!(c.peer_public_key[..], STANDARD.decode(KEY_B).unwrap()[..]);
        assert_eq!(c.address, vec!["172.16.0.2/32".parse::<IpNet>().unwrap()]);
        assert_eq!(c.endpoint, "162.159.192.1:2408");
        assert_eq!(c.mtu, DEFAULT_MTU);
        assert!(c.dns.is_empty() && c.allowed_ips.is_empty() && c.keepalive.is_none());
        assert!(c.key_ref.is_empty());
    }

    #[test]
    fn full_file() {
        let text = format!(
            "# from my VPN\n[Interface]\nPrivateKey = {KEY_A}\n\
             Address = 10.64.0.2/32, fc00:bbbb::2/128\nDNS = 1.1.1.1, 2606:4700:4700::1111, corp\n\
             MTU = 1280\nListenPort = 51820\nPostUp = rm -rf /\n\n[Peer]\n\
             PublicKey = {KEY_B}\nPresharedKey = {KEY_A}\nAllowedIPs = 0.0.0.0/0, ::/0\n\
             Endpoint = [2606:4700:d0::a29f:c001]:2408 ; WARP\nPersistentKeepalive = 25\n"
        );
        let (c, k) = parse_wg_conf("Full", &text).unwrap();
        assert_eq!(c.address.len(), 2);
        assert_eq!(c.dns.len(), 2, "search domain skipped");
        assert_eq!(c.mtu, 1280);
        assert_eq!(c.allowed_ips.len(), 2);
        assert_eq!(c.endpoint, "[2606:4700:d0::a29f:c001]:2408");
        assert_eq!(c.keepalive, Some(25));
        assert!(k.preshared.is_some());
    }

    #[test]
    fn hostname_endpoint() {
        let text = minimal().replace("162.159.192.1:2408", "engage.cloudflareclient.com:2408");
        let (c, _) = parse_wg_conf("Host", &text).unwrap();
        assert_eq!(c.endpoint, "engage.cloudflareclient.com:2408");
    }

    #[test]
    fn missing_key() {
        let text = minimal().replace(&format!("PrivateKey = {KEY_A}\n"), "");
        let e = parse_wg_conf("x", &text).unwrap_err().to_string();
        assert_eq!(e, "The file has no PrivateKey.");
        let text = minimal().replace(&format!("PublicKey = {KEY_B}\n"), "");
        assert!(parse_wg_conf("x", &text).is_err());
        let text = minimal().replace(KEY_A, "c2hvcnQ=");
        let e = parse_wg_conf("x", &text).unwrap_err().to_string();
        assert_eq!(e, "PrivateKey is not 32 bytes long.");
    }

    #[test]
    fn two_peers() {
        let text = format!(
            "{}\n[Peer]\nPublicKey = {KEY_A}\nEndpoint = 1.2.3.4:51820\n",
            minimal()
        );
        let e = parse_wg_conf("x", &text).unwrap_err().to_string();
        assert_eq!(
            e,
            "The file has 2 [Peer] sections; the built-in VPN supports one."
        );
    }

    #[test]
    fn garbage() {
        assert!(parse_wg_conf("x", "").is_err());
        assert!(parse_wg_conf("x", "hello world").is_err());
        assert!(parse_wg_conf("x", "<html><body>404</body></html>").is_err());
        let bad_port = minimal().replace(":2408", ":99999");
        assert!(parse_wg_conf("x", &bad_port).is_err());
        let no_port = minimal().replace(":2408", "");
        assert!(parse_wg_conf("x", &no_port).is_err());
    }
}
