//! WARP detection (Task 3.2). Cloudflare's trace page says whether this PC's traffic goes
//! through WARP (`warp=on`, or `plus` for WARP+), from which address (`ip=`) and through
//! which data center (`colo=`). The `CloudflareWARP` adapter says whether the tunnel is up.

use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Serialize;

pub const TRACE_URL: &str = "https://www.cloudflare.com/cdn-cgi/trace";
/// Name of the WARP adapter on Windows and Linux.
pub const ADAPTER: &str = "CloudflareWARP";
/// A changed status counts only after it holds this long, so a flapping tunnel does not
/// cause a pause/resume storm.
pub const HOLD: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WarpState {
    Off,
    On,
    Plus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarpStatus {
    pub state: WarpState,
    pub adapter_up: bool,
    pub egress_ip: Option<IpAddr>,
    pub colo: Option<String>,
}

impl WarpStatus {
    pub const OFF: WarpStatus = WarpStatus {
        state: WarpState::Off,
        adapter_up: false,
        egress_ip: None,
        colo: None,
    };

    /// WARP carries this PC's traffic.
    pub fn is_on(&self) -> bool {
        self.state != WarpState::Off
    }
}

/// For logs: leaves out the IP address, which is the user's own when WARP is off.
impl std::fmt::Display for WarpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.state)?;
        if let Some(c) = &self.colo {
            write!(f, " ({c})")?;
        }
        let adapter = if self.adapter_up { "up" } else { "down" };
        write!(f, ", adapter {adapter}")
    }
}

/// Reads a trace body. Pure; the caller fills `adapter_up`.
pub fn parse_trace(body: &str) -> WarpStatus {
    let mut s = WarpStatus::OFF;
    for (k, v) in body.lines().filter_map(|l| l.trim().split_once('=')) {
        match k {
            "warp" => {
                s.state = match v {
                    "on" => WarpState::On,
                    "plus" => WarpState::Plus,
                    _ => WarpState::Off,
                }
            }
            "ip" => s.egress_ip = v.parse().ok(),
            "colo" if !v.is_empty() => s.colo = Some(v.to_owned()),
            _ => {}
        }
    }
    s
}

/// Fetches the trace page with `client` (which decides the route it takes).
pub async fn fetch_trace(client: &reqwest::Client, url: &str) -> Result<WarpStatus> {
    let body = client
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("Cloudflare trace unreachable")?
        .text()
        .await?;
    Ok(parse_trace(&body))
}

/// Trace plus adapter: the full status. Where the adapter cannot be read (macOS), it
/// follows the trace.
pub async fn check(client: &reqwest::Client, url: &str) -> Result<WarpStatus> {
    let mut s = fetch_trace(client, url).await?;
    s.adapter_up = adapter_up().unwrap_or(s.is_on());
    Ok(s)
}

/// Whether the WARP adapter exists and is up; `None` where that cannot be read.
pub fn adapter_up() -> Option<bool> {
    adapter_is_up(ADAPTER)
}

#[cfg(windows)]
fn adapter_is_up(name: &str) -> Option<bool> {
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::{
            IpHelper::{
                GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
                GAA_FLAG_SKIP_UNICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::AF_UNSPEC,
    };
    let flags = GAA_FLAG_SKIP_UNICAST
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    for _ in 0..4 {
        // u64 items keep the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `buf` holds `size` writable bytes; the call writes a linked list inside it.
        let rc = unsafe {
            GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), first, &mut size)
        };
        if rc == ERROR_BUFFER_OVERFLOW {
            continue; // `size` now holds the size needed
        }
        if rc != NO_ERROR {
            return None;
        }
        let mut p = first.cast_const();
        while !p.is_null() {
            // SAFETY: every node and its name string live in `buf`, which outlives the loop.
            let a = unsafe { &*p };
            let friendly = unsafe {
                let w = a.FriendlyName;
                let len = (0..).take_while(|&i| *w.add(i) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(w, len))
            };
            if friendly == name {
                return Some(a.OperStatus == IfOperStatusUp);
            }
            p = a.Next;
        }
        return Some(false);
    }
    None
}

#[cfg(target_os = "linux")]
fn adapter_is_up(name: &str) -> Option<bool> {
    // IFF_UP is bit 0 of the interface flags; a missing interface is down.
    let flags = std::fs::read_to_string(format!("/sys/class/net/{name}/flags")).ok();
    Some(
        flags
            .and_then(|f| u32::from_str_radix(f.trim().trim_start_matches("0x"), 16).ok())
            .is_some_and(|f| f & 1 != 0),
    )
}

#[cfg(not(any(windows, target_os = "linux")))]
fn adapter_is_up(_name: &str) -> Option<bool> {
    None
}

/// Publishes a new status only once it has held for `hold`.
#[derive(Debug)]
pub struct Debounce {
    published: WarpStatus,
    candidate: Option<(WarpStatus, Instant)>,
    hold: Duration,
}

impl Debounce {
    pub fn new(first: WarpStatus, hold: Duration) -> Self {
        Debounce {
            published: first,
            candidate: None,
            hold,
        }
    }

    pub fn published(&self) -> &WarpStatus {
        &self.published
    }

    /// A change is waiting to be confirmed.
    pub fn pending(&self) -> bool {
        self.candidate.is_some()
    }

    /// Feeds one observation; returns the status to publish when it changes.
    pub fn feed(&mut self, seen: WarpStatus, now: Instant) -> Option<WarpStatus> {
        if seen == self.published {
            self.candidate = None;
            return None;
        }
        match &self.candidate {
            Some((c, since)) if *c == seen => {
                if now.duration_since(*since) < self.hold {
                    return None;
                }
                self.candidate = None;
                self.published = seen.clone();
                Some(seen)
            }
            _ => {
                self.candidate = Some((seen, now));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: &str = "fl=29f1\nh=www.cloudflare.com\nip=104.28.1.2\nts=1765700000.1\n\
        visit_scheme=https\nuag=x\ncolo=MIA\nsliver=none\nhttp=http/2\nloc=US\ntls=TLSv1.3\n\
        sni=plaintext\nwarp=on\ngateway=off\nrbi=off\nkex=X25519\n";

    #[test]
    fn trace_on() {
        let s = parse_trace(ON);
        assert_eq!(s.state, WarpState::On);
        assert_eq!(s.egress_ip, Some("104.28.1.2".parse().unwrap()));
        assert_eq!(s.colo.as_deref(), Some("MIA"));
        assert!(!s.adapter_up);
    }

    #[test]
    fn trace_plus_and_off() {
        assert_eq!(parse_trace("warp=plus\n").state, WarpState::Plus);
        assert!(parse_trace("warp=plus").is_on());
        let off = parse_trace("ip=2a09:bac1::1\ncolo=FRA\nwarp=off\n");
        assert_eq!(off.state, WarpState::Off);
        assert_eq!(off.egress_ip, Some("2a09:bac1::1".parse().unwrap()));
    }

    #[test]
    fn trace_missing_fields_and_garbage() {
        let s = parse_trace("ip=1.2.3.4\n");
        assert_eq!((s.state, s.colo), (WarpState::Off, None));
        assert_eq!(parse_trace("<html>502 Bad Gateway</html>"), WarpStatus::OFF);
        assert_eq!(
            parse_trace("warp=maybe\nip=not-an-ip\ncolo=\n"),
            WarpStatus::OFF
        );
        assert_eq!(parse_trace(""), WarpStatus::OFF);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn missing_adapter_is_down() {
        assert_eq!(adapter_is_up("udl-no-such-adapter"), Some(false));
    }

    fn on(colo: &str) -> WarpStatus {
        WarpStatus {
            state: WarpState::On,
            adapter_up: true,
            egress_ip: None,
            colo: Some(colo.into()),
        }
    }

    #[test]
    fn debounce_publishes_a_change_that_holds() {
        let t = Instant::now();
        let mut d = Debounce::new(WarpStatus::OFF, HOLD);
        assert_eq!(d.feed(on("MIA"), t), None);
        assert!(d.pending());
        assert_eq!(d.feed(on("MIA"), t + Duration::from_secs(4)), None);
        assert_eq!(d.feed(on("MIA"), t + HOLD), Some(on("MIA")));
        assert!(!d.pending());
        assert_eq!(d.feed(on("MIA"), t + Duration::from_secs(9)), None);
    }

    #[test]
    fn debounce_ignores_flapping() {
        let t = Instant::now();
        let mut d = Debounce::new(on("MIA"), HOLD);
        for i in 0..20u64 {
            let s = if i % 2 == 0 {
                WarpStatus::OFF
            } else {
                on("MIA")
            };
            assert_eq!(d.feed(s, t + Duration::from_secs(2 * i)), None);
        }
        assert_eq!(d.published(), &on("MIA"));
        // A different change restarts the wait.
        assert_eq!(d.feed(on("ATL"), t + Duration::from_secs(60)), None);
        assert_eq!(d.feed(on("LAX"), t + Duration::from_secs(66)), None);
        assert_eq!(
            d.feed(on("LAX"), t + Duration::from_secs(71)),
            Some(on("LAX"))
        );
    }
}
