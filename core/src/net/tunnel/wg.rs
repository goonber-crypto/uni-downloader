//! WireGuard (boringtun) feeding a userspace TCP/IP stack (smoltcp), onetun's design: no
//! TUN driver and no admin rights. Only connections opened on this stack use the tunnel,
//! so when the tunnel is down they fail instead of leaking.

use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    task::Poll,
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result};
use boringtun::{
    noise::{Tunn, TunnResult, errors::WireGuardError},
    x25519,
};
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::{Socket, dns, tcp},
    time::{Duration as SmolDuration, Instant},
    wire::{DnsQueryType, HardwareAddress, IpAddress, IpCidr},
};
use tokio::{net::UdpSocket, sync::Notify, task::JoinHandle};

use super::{SecretKey, TunnelConfig};

/// Per-connection receive window: 5 MB/s at 50 ms round trip fits in one connection, and
/// a torrent with many peers spreads its 1 MB at 200 ms over them (PLAN.md Task 4.3).
const RX_BUF: usize = 256 * 1024;
const TX_BUF: usize = 64 * 1024;
/// Room for any packet plus WireGuard's 32 bytes.
const PACKET_BUF: usize = 2048;
const DNS_TTL: Duration = Duration::from_secs(300);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
/// A closed connection is dropped after this even if the far end never answers.
const ORPHAN_MAX: Duration = Duration::from_secs(30);
/// No datagram for this long while connections are open: ask the far end.
const QUIET: Duration = Duration::from_millis(1500);
const PROBE_WAIT: Duration = Duration::from_millis(1500);
/// `last_rx_ms` before the first datagram.
const NEVER: u64 = u64::MAX;
/// With no connection open, the far end is asked this often.
const IDLE_PROBE_EVERY: Duration = Duration::from_secs(60);
const PROBE_NAME: &str = "cloudflare.com";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> Instant {
    Instant::now()
}

/// The smoltcp side of the tunnel: IP packets in and out of plain queues.
struct VirtualDevice {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
    mtu: usize,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let r = f(&mut packet);
        self.0.push(packet);
        r
    }
}

impl Device for VirtualDevice {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let packet = self.rx.pop_front()?;
        Some((Rx(packet), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

struct Stack {
    iface: Interface,
    dev: VirtualDevice,
    sockets: SocketSet<'static>,
    dns: SocketHandle,
    next_port: u16,
    has_v6: bool,
    /// Connections whose owner is gone, closing; removed once closed.
    orphans: Vec<(SocketHandle, StdInstant)>,
}

impl Stack {
    fn ephemeral_port(&mut self) -> u16 {
        loop {
            self.next_port = self.next_port.checked_add(1).unwrap_or(49152);
            let port = self.next_port;
            let used = self.sockets.iter().any(|(_, s)| {
                matches!(s, Socket::Tcp(t) if t.local_endpoint().is_some_and(|e| e.port == port))
            });
            if !used {
                return port;
            }
        }
    }

    fn sweep(&mut self) {
        let sockets = &mut self.sockets;
        self.orphans.retain(|&(h, since)| {
            let s = sockets.get_mut::<tcp::Socket>(h);
            if !s.is_open() {
                sockets.remove(h);
                return false;
            }
            if since.elapsed() > ORPHAN_MAX {
                s.abort();
            }
            true
        });
    }

    fn new_tcp() -> tcp::Socket<'static> {
        let mut sock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; RX_BUF]),
            tcp::SocketBuffer::new(vec![0; TX_BUF]),
        );
        sock.set_congestion_control(tcp::CongestionControl::Cubic);
        sock.set_nagle_enabled(false);
        sock.set_keep_alive(Some(SmolDuration::from_secs(60)));
        sock.set_timeout(Some(SmolDuration::from_secs(120)));
        sock
    }
}

/// One WireGuard tunnel with its TCP/IP stack.
pub(crate) struct Wg {
    stack: Mutex<Stack>,
    tunn: Mutex<Tunn>,
    udp: UdpSocket,
    /// Where datagrams go: the endpoint, then wherever authenticated datagrams come from
    /// (WireGuard roaming). `None` until known.
    peer: Mutex<Option<SocketAddr>>,
    /// Wakes the stack task: packets arrived or a socket has data to send.
    poll: Notify,
    dns_cache: Mutex<HashMap<String, (IpAddr, StdInstant)>>,
    born: StdInstant,
    /// Milliseconds after `born` of the last authenticated datagram, or `NEVER`.
    last_rx_ms: AtomicU64,
    up: AtomicBool,
    /// A DNS answer came back through this tunnel, so a DNS query works as a probe.
    dns_works: AtomicBool,
}

/// The tunnel's tasks; dropping this stops them.
pub(crate) struct Loops(Vec<JoinHandle<()>>);

impl Drop for Loops {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

impl Wg {
    /// Resolves the endpoint (outside the tunnel, necessarily) and opens the UDP socket.
    pub(crate) async fn connect(cfg: &TunnelConfig, key: &SecretKey) -> Result<Arc<Wg>> {
        let endpoint = tokio::net::lookup_host(&cfg.endpoint)
            .await
            .with_context(|| format!("Cannot find the VPN server {}", cfg.endpoint))?
            .min_by_key(|a| a.is_ipv6()) // IPv4 first: it works on more networks
            .context("The VPN server has no address.")?;
        let any: SocketAddr = match endpoint {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let udp = UdpSocket::bind(any).await?;
        Ok(Self::new(cfg, key, udp, Some(endpoint)))
    }

    /// A tunnel over `udp`, sending to `peer` (or, if `None`, to whoever first sends an
    /// authenticated datagram).
    pub(crate) fn new(
        cfg: &TunnelConfig,
        key: &SecretKey,
        udp: UdpSocket,
        peer: Option<SocketAddr>,
    ) -> Arc<Wg> {
        let tunn = Tunn::new(
            x25519::StaticSecret::from(key.private),
            x25519::PublicKey::from(cfg.peer_public_key),
            key.preshared,
            // Keeps NAT mappings open while idle.
            cfg.keepalive.or(Some(25)),
            rand_index(),
            None,
        );
        let mut dev = VirtualDevice {
            rx: VecDeque::new(),
            tx: Vec::new(),
            mtu: cfg.mtu.into(),
        };
        let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut dev, now());
        iface.update_ip_addrs(|addrs| {
            for n in &cfg.address {
                let _ = addrs.push(IpCidr::new(n.addr().into(), n.prefix_len()));
            }
        });
        // Medium::Ip needs no next hop; default routes make every address reachable.
        for n in &cfg.address {
            let _ = match n.addr() {
                IpAddr::V4(a) => iface.routes_mut().add_default_ipv4_route(a).map(|_| ()),
                IpAddr::V6(a) => iface.routes_mut().add_default_ipv6_route(a).map(|_| ()),
            };
        }
        let has_v6 = cfg.address.iter().any(|n| n.addr().is_ipv6());
        let mut servers: Vec<IpAddr> = cfg.dns.clone();
        servers.sort_by_key(|a| a.is_ipv6());
        if servers.is_empty() {
            servers.push(Ipv4Addr::new(1, 1, 1, 1).into());
        }
        let servers: Vec<IpAddress> = servers.into_iter().map(Into::into).collect();
        let mut sockets = SocketSet::new(Vec::new());
        let slots: Vec<_> = (0..16).map(|_| None).collect();
        let dns = sockets.add(dns::Socket::new(&servers, slots));
        Arc::new(Wg {
            stack: Mutex::new(Stack {
                iface,
                dev,
                sockets,
                dns,
                next_port: 49152 + (rand_index() % 16000) as u16,
                has_v6,
                orphans: Vec::new(),
            }),
            tunn: Mutex::new(tunn),
            udp,
            peer: Mutex::new(peer),
            poll: Notify::new(),
            dns_cache: Mutex::default(),
            born: StdInstant::now(),
            last_rx_ms: AtomicU64::new(NEVER),
            up: AtomicBool::new(false),
            dns_works: AtomicBool::new(false),
        })
    }

    /// Starts the handshake and the loops: UDP in, timers, the stack and the health check.
    pub(crate) fn spawn(self: &Arc<Self>) -> Loops {
        self.handshake(false);
        Loops(vec![
            tokio::spawn(rx_loop(self.clone())),
            tokio::spawn(timer_loop(self.clone())),
            tokio::spawn(stack_loop(self.clone())),
            tokio::spawn(health_loop(self.clone())),
        ])
    }

    /// Sends a handshake initiation; with `force`, even if one is under way (after a
    /// network change, or to check that the far end answers).
    pub(crate) fn handshake(&self, force: bool) {
        let mut out = [0u8; PACKET_BUF];
        let packet = match lock(&self.tunn).format_handshake_initiation(&mut out, force) {
            TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
            _ => None,
        };
        if let (Some(p), Some(peer)) = (packet, *lock(&self.peer)) {
            let _ = self.udp.try_send_to(&p, peer);
        }
    }

    /// The far end answered recently (see `health_loop`).
    pub(crate) fn is_up(&self) -> bool {
        self.up.load(Relaxed)
    }

    /// Time since the last completed handshake.
    pub(crate) fn since_handshake(&self) -> Option<Duration> {
        lock(&self.tunn).stats().0
    }

    fn since_rx(&self) -> Duration {
        match self.last_rx_ms.load(Relaxed) {
            NEVER => Duration::MAX,
            ms => self
                .born
                .elapsed()
                .saturating_sub(Duration::from_millis(ms)),
        }
    }

    fn mark_rx(&self) {
        self.last_rx_ms
            .store(self.born.elapsed().as_millis() as u64, Relaxed);
    }

    /// Some TCP connection is open, so something waits on the tunnel.
    fn busy(&self) -> bool {
        lock(&self.stack)
            .sockets
            .iter()
            .any(|(_, s)| matches!(s, Socket::Tcp(t) if t.is_active()))
    }

    /// Opens a TCP connection through the tunnel.
    pub(crate) async fn connect_tcp(self: &Arc<Self>, to: SocketAddr) -> io::Result<TcpConn> {
        let handle = {
            let mut guard = lock(&self.stack);
            let st = &mut *guard;
            let mut sock = Stack::new_tcp();
            let port = st.ephemeral_port();
            sock.connect(st.iface.context(), to, port)
                .map_err(|e| io::Error::other(format!("connect: {e:?}")))?;
            st.sockets.add(sock)
        };
        self.poll.notify_one();
        let conn = TcpConn {
            wg: self.clone(),
            handle,
        };
        poll_fn(|cx| {
            let mut st = lock(&conn.wg.stack);
            let sock = st.sockets.get_mut::<tcp::Socket>(conn.handle);
            match sock.state() {
                tcp::State::Established | tcp::State::CloseWait => Poll::Ready(Ok(())),
                tcp::State::Closed | tcp::State::TimeWait => {
                    Poll::Ready(Err(io::Error::from(io::ErrorKind::ConnectionRefused)))
                }
                _ => {
                    sock.register_send_waker(cx.waker());
                    Poll::Pending
                }
            }
        })
        .await?;
        Ok(conn)
    }

    /// Accepts one TCP connection on `port` of the tunnel address (for tests that play
    /// the far end).
    #[cfg(test)]
    pub(crate) async fn accept_tcp(self: &Arc<Self>, port: u16) -> io::Result<TcpConn> {
        let handle = {
            let mut st = lock(&self.stack);
            let mut sock = Stack::new_tcp();
            sock.listen(port)
                .map_err(|e| io::Error::other(format!("{e:?}")))?;
            st.sockets.add(sock)
        };
        let conn = TcpConn {
            wg: self.clone(),
            handle,
        };
        poll_fn(|cx| {
            let mut st = lock(&conn.wg.stack);
            let sock = st.sockets.get_mut::<tcp::Socket>(conn.handle);
            match sock.state() {
                tcp::State::Listen | tcp::State::SynReceived => {
                    sock.register_send_waker(cx.waker());
                    Poll::Pending
                }
                _ => Poll::Ready(()),
            }
        })
        .await;
        Ok(conn)
    }

    /// Looks a name up through the tunnel's DNS server (IPv4 first), with a small cache.
    pub(crate) async fn resolve(&self, name: &str) -> io::Result<IpAddr> {
        if let Some((ip, at)) = lock(&self.dns_cache).get(name)
            && at.elapsed() < DNS_TTL
        {
            return Ok(*ip);
        }
        let v6 = lock(&self.stack).has_v6;
        for qtype in [DnsQueryType::A, DnsQueryType::Aaaa] {
            if qtype == DnsQueryType::Aaaa && !v6 {
                break;
            }
            let answer = tokio::time::timeout(DNS_TIMEOUT, self.query(name, qtype))
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
            if let Some(ip) = answer {
                lock(&self.dns_cache).insert(name.to_owned(), (ip, StdInstant::now()));
                return Ok(ip);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} not found"),
        ))
    }

    /// One DNS query; `None` if the name has no address of this type.
    async fn query(&self, name: &str, qtype: DnsQueryType) -> io::Result<Option<IpAddr>> {
        let q = {
            let mut guard = lock(&self.stack);
            let st = &mut *guard;
            let sock = st.sockets.get_mut::<dns::Socket>(st.dns);
            sock.start_query(st.iface.context(), name, qtype)
                .map_err(|e| io::Error::other(format!("DNS: {e:?}")))?
        };
        let mut pending = PendingQuery {
            wg: self,
            q: Some(q),
        };
        self.poll.notify_one();
        let answer = poll_fn(|cx| {
            let mut guard = lock(&self.stack);
            let st = &mut *guard;
            let sock = st.sockets.get_mut::<dns::Socket>(st.dns);
            match sock.get_query_result(q) {
                Ok(addrs) => {
                    pending.q = None;
                    Poll::Ready(addrs.first().map(|a| IpAddr::from(*a)))
                }
                Err(dns::GetQueryResultError::Pending) => {
                    sock.register_query_waker(q, cx.waker());
                    Poll::Pending
                }
                Err(dns::GetQueryResultError::Failed) => {
                    pending.q = None;
                    Poll::Ready(None)
                }
            }
        })
        .await;
        if answer.is_some() {
            self.dns_works.store(true, Relaxed);
        }
        Ok(answer)
    }

    /// Sends something the far end must answer, and waits for any authenticated reply: a
    /// DNS query, plus a handshake while DNS has not been seen to work (some VPNs drop
    /// DNS to other servers, but every WireGuard server answers a handshake).
    async fn probe(&self) -> bool {
        let start = self.born.elapsed();
        if !self.dns_works.load(Relaxed) {
            self.handshake(true);
        }
        let deadline = tokio::time::Instant::now() + PROBE_WAIT;
        let dns = tokio::time::timeout_at(deadline, self.query(PROBE_NAME, DnsQueryType::A));
        let answered = matches!(dns.await, Ok(Ok(Some(_))));
        let last = self.last_rx_ms.load(Relaxed);
        answered || (last != NEVER && Duration::from_millis(last) > start)
    }

    async fn send(&self, datagram: &[u8]) {
        let Some(peer) = *lock(&self.peer) else {
            return;
        };
        if let Err(e) = self.udp.send_to(datagram, peer).await {
            tracing::debug!(error = %e, "tunnel send failed");
        }
    }
}

/// Frees a DNS query slot if its future is dropped before the answer.
struct PendingQuery<'a> {
    wg: &'a Wg,
    q: Option<dns::QueryHandle>,
}

impl Drop for PendingQuery<'_> {
    fn drop(&mut self) {
        if let Some(q) = self.q.take() {
            let mut guard = lock(&self.wg.stack);
            let st = &mut *guard;
            st.sockets.get_mut::<dns::Socket>(st.dns).cancel_query(q);
        }
    }
}

fn rand_index() -> u32 {
    uuid::Uuid::new_v4().as_u128() as u32
}

/// Datagrams from the server: handshake replies go back out, data goes to the stack.
async fn rx_loop(wg: Arc<Wg>) {
    let mut buf = vec![0u8; 65536];
    let mut out = vec![0u8; 65536];
    loop {
        let (n, from) = match wg.udp.recv_from(&mut buf).await {
            Ok(r) => r,
            Err(e) => {
                // Windows reports an ICMP "port unreachable" as a receive error.
                tracing::debug!(error = %e, "tunnel receive failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let mut replies = Vec::new();
        let mut got = false;
        let mut valid = false;
        {
            let mut tunn = lock(&wg.tunn);
            let mut input = &buf[..n];
            loop {
                match tunn.decapsulate(Some(from.ip()), input, &mut out) {
                    TunnResult::WriteToNetwork(p) => {
                        valid = true;
                        replies.push(p.to_vec());
                        input = &[]; // flush packets queued during the handshake
                    }
                    TunnResult::WriteToTunnelV4(p, _) | TunnResult::WriteToTunnelV6(p, _) => {
                        valid = true;
                        lock(&wg.stack).dev.rx.push_back(p.to_vec());
                        got = true;
                        break;
                    }
                    TunnResult::Done => {
                        valid |= input.len() == n; // e.g. a keepalive
                        break;
                    }
                    TunnResult::Err(e) => {
                        tracing::debug!(error = ?e, "tunnel dropped a datagram");
                        break;
                    }
                }
            }
        }
        if valid {
            wg.mark_rx();
            *lock(&wg.peer) = Some(from);
        }
        for p in &replies {
            wg.send(p).await;
        }
        if got || !replies.is_empty() {
            wg.poll.notify_one();
        }
    }
}

/// WireGuard's timers: handshake retries, rekeying and keepalives.
async fn timer_loop(wg: Arc<Wg>) {
    let mut out = [0u8; PACKET_BUF];
    let mut every = tokio::time::interval(Duration::from_millis(100));
    loop {
        every.tick().await;
        let packet = {
            let mut tunn = lock(&wg.tunn);
            match tunn.update_timers(&mut out) {
                TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
                // No session after 90 s of trying: keep trying.
                TunnResult::Err(WireGuardError::ConnectionExpired) => {
                    match tunn.format_handshake_initiation(&mut out, false) {
                        TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        if let Some(p) = packet {
            wg.send(&p).await;
        }
    }
}

/// Drives smoltcp and sends what it produces through WireGuard.
async fn stack_loop(wg: Arc<Wg>) {
    let mut out = [0u8; PACKET_BUF];
    loop {
        let (packets, delay) = {
            let mut guard = lock(&wg.stack);
            let st = &mut *guard;
            st.iface.poll(now(), &mut st.dev, &mut st.sockets);
            st.sweep();
            let delay = st.iface.poll_delay(now(), &st.sockets);
            (std::mem::take(&mut st.dev.tx), delay)
        };
        for p in &packets {
            let datagram = match lock(&wg.tunn).encapsulate(p, &mut out) {
                TunnResult::WriteToNetwork(d) => Some(d.to_vec()),
                TunnResult::Err(e) => {
                    tracing::debug!(error = ?e, "tunnel could not send a packet");
                    None
                }
                _ => None, // queued until the handshake completes
            };
            if let Some(d) = datagram {
                wg.send(&d).await;
            }
        }
        if !packets.is_empty() {
            tokio::task::yield_now().await;
            continue;
        }
        let wait = delay.map_or(Duration::from_secs(1), |d| {
            Duration::from_micros(d.total_micros())
        });
        tokio::select! {
            _ = wg.poll.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// Keeps `up` current: up while authenticated datagrams arrive; when they stop while
/// connections are open, a probe decides within `QUIET + PROBE_WAIT` (the kill switch
/// needs "down" within 5 s, PLAN.md Task 4.5). Idle, the far end is asked once a minute.
async fn health_loop(wg: Arc<Wg>) {
    let mut every = tokio::time::interval(Duration::from_millis(500));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut probed_at: Option<StdInstant> = None;
    loop {
        every.tick().await;
        if wg.since_rx() < QUIET {
            wg.up.store(true, Relaxed);
            continue;
        }
        if !wg.busy() && probed_at.is_some_and(|t| t.elapsed() < IDLE_PROBE_EVERY) {
            continue;
        }
        probed_at = Some(StdInstant::now());
        let up = wg.probe().await;
        if up != wg.up.swap(up, Relaxed) {
            tracing::info!(up, "tunnel state");
        }
    }
}

/// A TCP connection through the tunnel. Dropping it closes the connection.
pub(crate) struct TcpConn {
    wg: Arc<Wg>,
    handle: SocketHandle,
}

impl TcpConn {
    /// Reads some bytes; 0 means the far end closed.
    pub(crate) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = poll_fn(|cx| {
            let mut st = lock(&self.wg.stack);
            let sock = st.sockets.get_mut::<tcp::Socket>(self.handle);
            if sock.can_recv() {
                return Poll::Ready(match sock.recv_slice(buf) {
                    Ok(n) => Ok(n),
                    Err(tcp::RecvError::Finished) => Ok(0),
                    Err(e) => Err(io::Error::other(format!("{e:?}"))),
                });
            }
            if !sock.may_recv() {
                return Poll::Ready(match sock.state() {
                    tcp::State::Closed if sock.remote_endpoint().is_none() => {
                        Err(io::ErrorKind::ConnectionReset.into())
                    }
                    _ => Ok(0),
                });
            }
            sock.register_recv_waker(cx.waker());
            Poll::Pending
        })
        .await?;
        self.wg.poll.notify_one(); // the window opened
        Ok(n)
    }

    /// Writes some bytes.
    pub(crate) async fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let n = poll_fn(|cx| {
            let mut st = lock(&self.wg.stack);
            let sock = st.sockets.get_mut::<tcp::Socket>(self.handle);
            if sock.can_send() {
                return Poll::Ready(
                    sock.send_slice(buf)
                        .map_err(|e| io::Error::other(format!("{e:?}"))),
                );
            }
            if !sock.may_send() {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            sock.register_send_waker(cx.waker());
            Poll::Pending
        })
        .await?;
        self.wg.poll.notify_one();
        Ok(n)
    }

    pub(crate) async fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.write(buf).await?;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Sends FIN: no more data from this side.
    pub(crate) fn shutdown(&self) {
        lock(&self.wg.stack)
            .sockets
            .get_mut::<tcp::Socket>(self.handle)
            .close();
        self.wg.poll.notify_one();
    }
}

impl Drop for TcpConn {
    fn drop(&mut self) {
        let mut st = lock(&self.wg.stack);
        st.sockets.get_mut::<tcp::Socket>(self.handle).close();
        st.orphans.push((self.handle, StdInstant::now()));
        drop(st);
        self.wg.poll.notify_one();
    }
}
