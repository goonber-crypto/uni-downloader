//! Download engines. Each offers `start`, `pause` and `progress` for a task id; the queue
//! picks the engine by the task's source.

pub mod filename;
pub mod http;
pub mod parts;
pub mod torrent;
pub(crate) mod trackers;
