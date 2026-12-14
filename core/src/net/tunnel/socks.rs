//! A SOCKS5 server on 127.0.0.1 (RFC 1928, CONNECT only, with the RFC 1929 username and
//! password) whose connections go out through the tunnel. On route Tunnel librqbit and
//! reqwest reach the internet only through it, so a dead tunnel means dead connections,
//! not a leak. The random per-run password keeps other local programs out.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

use super::wg::{TcpConn, Wg};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const COPY_BUF: usize = 64 * 1024;

// Reply codes (RFC 1928 section 6).
const SUCCEEDED: u8 = 0;
const GENERAL_FAILURE: u8 = 1;
const HOST_UNREACHABLE: u8 = 4;
const CONNECTION_REFUSED: u8 = 5;
const TTL_EXPIRED: u8 = 6;
const COMMAND_NOT_SUPPORTED: u8 = 7;
const ADDRESS_NOT_SUPPORTED: u8 = 8;

pub(crate) struct Credentials {
    pub user: String,
    pub pass: String,
}

impl Credentials {
    pub fn random() -> Self {
        Credentials {
            user: uuid::Uuid::new_v4().simple().to_string(),
            pass: uuid::Uuid::new_v4().simple().to_string(),
        }
    }
}

/// The current tunnel; `None` while it is (re)connecting.
pub(crate) type Current = watch::Receiver<Option<Arc<Wg>>>;

/// Accepts clients until the task is aborted; aborting it also ends every connection.
pub(crate) async fn serve(listener: TcpListener, creds: Arc<Credentials>, wg: Current) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((s, _)) => {
                    let (creds, wg) = (creds.clone(), wg.clone());
                    clients.spawn(async move {
                        if let Err(e) = client(s, &creds, wg).await {
                            tracing::trace!(error = %e, "SOCKS client ended");
                        }
                    });
                }
                Err(e) => {
                    tracing::debug!(error = %e, "SOCKS accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

enum Target {
    Ip(SocketAddr),
    Name(String, u16),
}

async fn client(mut s: TcpStream, creds: &Credentials, mut current: Current) -> io::Result<()> {
    let _ = s.set_nodelay(true);
    let target = tokio::time::timeout(HANDSHAKE_TIMEOUT, greet(&mut s, creds))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let Some(target) = target else {
        return Ok(()); // refused, and the client was told
    };
    // Known down: fail now rather than after the connect timeout.
    let Some(wg) = current.borrow_and_update().clone().filter(|w| w.is_up()) else {
        return reply(&mut s, GENERAL_FAILURE).await;
    };
    let conn = match open(&wg, target).await {
        Ok(c) => c,
        Err(code) => return reply(&mut s, code).await,
    };
    reply(&mut s, SUCCEEDED).await?;
    tokio::select! {
        r = pump(s, &conn) => r,
        // A rebuilt tunnel is a new stack: connections on the old one are dead.
        _ = current.changed() => Err(io::Error::other("tunnel restarted")),
    }
}

/// Method choice, login and the request. `None` means refused (already answered).
async fn greet(s: &mut TcpStream, creds: &Credentials) -> io::Result<Option<Target>> {
    let mut b = [0u8; 2];
    s.read_exact(&mut b).await?;
    if b[0] != 5 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not SOCKS5"));
    }
    let mut methods = vec![0u8; b[1].into()];
    s.read_exact(&mut methods).await?;
    if !methods.contains(&2) {
        s.write_all(&[5, 0xff]).await?; // username and password are required
        return Ok(None);
    }
    s.write_all(&[5, 2]).await?;
    s.read_exact(&mut b).await?;
    let mut user = vec![0u8; b[1].into()];
    s.read_exact(&mut user).await?;
    let mut pass = vec![0u8; s.read_u8().await?.into()];
    s.read_exact(&mut pass).await?;
    let ok = b[0] == 1 && user == creds.user.as_bytes() && pass == creds.pass.as_bytes();
    s.write_all(&[1, u8::from(!ok)]).await?;
    if !ok {
        return Ok(None);
    }
    let mut req = [0u8; 4];
    s.read_exact(&mut req).await?;
    let target = match req[3] {
        1 => {
            let mut a = [0u8; 4];
            s.read_exact(&mut a).await?;
            Target::Ip((Ipv4Addr::from(a), s.read_u16().await?).into())
        }
        3 => {
            let mut name = vec![0u8; s.read_u8().await?.into()];
            s.read_exact(&mut name).await?;
            let name = String::from_utf8_lossy(&name).into_owned();
            Target::Name(name, s.read_u16().await?)
        }
        4 => {
            let mut a = [0u8; 16];
            s.read_exact(&mut a).await?;
            Target::Ip((Ipv6Addr::from(a), s.read_u16().await?).into())
        }
        _ => {
            reply(s, ADDRESS_NOT_SUPPORTED).await?;
            return Ok(None);
        }
    };
    if req[0] != 5 || req[1] != 1 {
        reply(s, COMMAND_NOT_SUPPORTED).await?; // CONNECT only: no BIND, no UDP
        return Ok(None);
    }
    Ok(Some(target))
}

async fn open(wg: &Arc<Wg>, target: Target) -> Result<TcpConn, u8> {
    let addr = match target {
        Target::Ip(a) => a,
        Target::Name(name, port) => match name.parse::<IpAddr>() {
            Ok(ip) => (ip, port).into(),
            Err(_) => match wg.resolve(&name).await {
                Ok(ip) => (ip, port).into(),
                Err(_) => return Err(HOST_UNREACHABLE),
            },
        },
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, wg.connect_tcp(addr)).await {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(_)) => Err(CONNECTION_REFUSED),
        Err(_) => Err(TTL_EXPIRED),
    }
}

async fn reply(s: &mut TcpStream, code: u8) -> io::Result<()> {
    s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// Copies both ways until both sides have finished sending.
async fn pump(s: TcpStream, conn: &TcpConn) -> io::Result<()> {
    let (mut r, mut w) = s.into_split();
    let up = async {
        let mut buf = vec![0u8; COPY_BUF];
        loop {
            let n = r.read(&mut buf).await?;
            if n == 0 {
                conn.shutdown();
                return io::Result::Ok(());
            }
            conn.write_all(&buf[..n]).await?;
        }
    };
    let down = async {
        let mut buf = vec![0u8; COPY_BUF];
        loop {
            let n = conn.read(&mut buf).await?;
            if n == 0 {
                w.shutdown().await?;
                return io::Result::Ok(());
            }
            w.write_all(&buf[..n]).await?;
        }
    };
    tokio::try_join!(up, down).map(|_| ())
}
