//! Network watchdog (Task 5.1): notices when the PC's path to the internet changed (another
//! network, a new address, the cable back) or the PC woke from sleep, so downloads
//! recover at once instead of after their retry backoff.

use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    time::{Duration, SystemTime},
};

/// How often the path is checked.
pub const EVERY: Duration = Duration::from_secs(5);
/// A check this much later than planned means the PC was asleep in between.
const SLEPT: Duration = Duration::from_secs(20);

/// The local IPv4 and IPv6 addresses the OS picks for traffic to the internet. They
/// change with the network, the address or the default route; `None` means no route.
pub type Fingerprint = (Option<IpAddr>, Option<IpAddr>);

/// Reads the current fingerprint. Sends nothing: connecting a UDP socket only picks the
/// route.
pub fn fingerprint() -> Fingerprint {
    fn local(bind: &str, to: SocketAddr) -> Option<IpAddr> {
        let s = UdpSocket::bind(bind).ok()?;
        s.connect(to).ok()?;
        Some(s.local_addr().ok()?.ip())
    }
    let v6 = SocketAddr::from(([0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111], 53));
    (
        local("0.0.0.0:0", SocketAddr::from(([1, 1, 1, 1], 53))),
        local("[::]:0", v6),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The path to the internet changed.
    Network,
    /// The PC woke from sleep: every connection is likely dead.
    Woke,
}

/// Compares each check with the one before.
#[derive(Debug)]
pub struct Watchdog {
    last: Fingerprint,
    at: SystemTime,
}

impl Watchdog {
    pub fn new(first: Fingerprint, now: SystemTime) -> Self {
        Watchdog {
            last: first,
            at: now,
        }
    }

    /// Feeds one check. Wall-clock time is used because it keeps running while the PC
    /// sleeps.
    pub fn feed(&mut self, now: Fingerprint, at: SystemTime) -> Option<Change> {
        let gap = at.duration_since(self.at).unwrap_or_default();
        let changed = now != self.last;
        (self.last, self.at) = (now, at);
        match () {
            _ if gap >= EVERY + SLEPT => Some(Change::Woke),
            _ if changed => Some(Change::Network),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn reports_changes_and_sleep() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let home = (ip("192.168.1.20"), None);
        let mut w = Watchdog::new(home, t0);
        assert_eq!(w.feed(home, t0 + EVERY), None, "nothing changed");
        assert_eq!(
            w.feed((None, None), t0 + 2 * EVERY),
            Some(Change::Network),
            "network gone"
        );
        assert_eq!(
            w.feed(home, t0 + 3 * EVERY),
            Some(Change::Network),
            "network back"
        );
        assert_eq!(
            w.feed((ip("10.0.0.5"), ip("2001:db8::5")), t0 + 4 * EVERY),
            Some(Change::Network),
            "another network"
        );
        let later = t0 + 4 * EVERY + Duration::from_secs(3600);
        assert_eq!(
            w.feed((ip("10.0.0.5"), ip("2001:db8::5")), later),
            Some(Change::Woke),
            "an hour asleep"
        );
        assert_eq!(
            w.feed((ip("10.0.0.5"), ip("2001:db8::5")), later + EVERY),
            None
        );
    }

    #[test]
    fn fingerprint_names_real_addresses() {
        let (v4, v6) = fingerprint();
        for ip in [v4, v6].into_iter().flatten() {
            assert!(!ip.is_unspecified(), "{ip:?}");
        }
    }
}
