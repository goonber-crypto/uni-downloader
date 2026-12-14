//! Uni Downloader core library. Holds the queue, the download engines and the network logic.
//! Rule: this crate never imports Tauri; the app talks to it only through Tauri commands.

pub mod db;
pub mod engine;
pub mod net;
mod queue;
mod source;
mod task;

pub use queue::Queue;
pub use source::{Source, SourceError, detect_source};
pub use task::{Progress, StallReason, State, Task};

/// Version of the core library, shown in the app so the UI-to-core link can be checked.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_matches_cargo() {
        assert_eq!(super::version(), "0.1.0");
    }
}
