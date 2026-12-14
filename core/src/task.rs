//! The task model shared by the queue, the engines and the UI.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Source, net::speed::SlowCause};

/// Why an active task is not moving. The UI turns each into plain words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallReason {
    NoPeers,
    PortClosed,
    TrackerDead,
    NetworkDown,
    VpnDown,
    ServerRefused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    Paused,
    /// A finished torrent that is still uploading to other peers.
    Seeding,
    Stalled {
        reason: StallReason,
    },
    Done,
    Failed {
        error: String,
    },
}

impl State {
    /// Holds a download slot (counts against the max-active limit).
    pub fn is_active(&self) -> bool {
        matches!(self, State::Running | State::Stalled { .. })
    }

    /// An engine job exists for the task (active, or a torrent still seeding).
    pub fn has_engine(&self) -> bool {
        self.is_active() || *self == State::Seeding
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: Uuid,
    pub source: Source,
    /// Folder the download is saved in.
    pub dest: PathBuf,
    /// File name (HTTP) or torrent name; a guess until the engine knows better.
    pub name: String,
    pub state: State,
    pub total: Option<u64>,
    pub done: u64,
    /// Rolling 10-second average of bytes written to disk per second.
    pub speed_bps: u64,
    /// Why the download stays under the 5 MB/s floor, once it has for 2 minutes.
    pub slow: Option<SlowCause>,
}

/// What an engine reports about a running task.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub state: State,
    pub name: Option<String>,
    pub total: Option<u64>,
    pub done: u64,
    /// Bytes received so far, for the speed readout: a torrent's `done` moves in whole
    /// verified pieces, too coarse for a 10-second average. Starts again from 0 when the
    /// engine restarts the transfer.
    pub received: u64,
}
