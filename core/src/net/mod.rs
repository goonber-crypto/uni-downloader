//! Network logic: which path downloads take, WARP detection and speed measurements.

pub mod speed;
pub mod tunnel;
pub mod warp;
pub mod watchdog;

use serde::{Deserialize, Serialize};

pub use tunnel::TunnelStatus;
pub use warp::{WarpState, WarpStatus};

/// The path downloads take, chosen at session start (librqbit takes it as session options).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// No tunnel: the PC's own connection.
    Direct,
    /// The 1.1.1.1 app's WARP tunnel carries all of the PC's traffic.
    Warp,
    /// The built-in VPN carries only this app's traffic.
    Tunnel,
}

/// What the status line shows (Task 3.7).
#[derive(Debug, Clone, Serialize)]
pub struct NetStatus {
    pub route: Route,
    pub warp: WarpStatus,
    /// "Only download through WARP" is on.
    pub warp_only: bool,
    /// Downloads are held because the tunnel they must use is down.
    pub held: bool,
    /// Live peer connections over all torrents.
    pub peers: u32,
    pub upload_cap_bps: Option<u64>,
    /// The user chose the built-in VPN (route Tunnel unless the 1.1.1.1 app is on).
    pub want_tunnel: bool,
    /// The built-in VPN, on route Tunnel.
    pub tunnel: Option<TunnelStatus>,
    /// Why the built-in VPN is not running although route Tunnel is in use.
    pub tunnel_error: Option<String>,
    /// A leak check saw the PC's own address through the tunnel; downloads are held.
    pub leak_blocked: bool,
    /// The route settings changed; they apply when the app restarts.
    pub restart_needed: bool,
    /// Route Direct: whether peers can connect to us (`None` until known, Task 5.2).
    pub port_open: Option<bool>,
}
