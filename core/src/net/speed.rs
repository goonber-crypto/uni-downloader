//! Speed measurements (Task 3.4: the upload cap under WARP) and the speed floor check
//! (Task 5.4: why a download is under 5 MB/s).

use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::Serialize;

/// The speed floor every download should reach where the source and line allow it.
pub const FLOOR_BPS: u64 = 5_000_000;
/// A download counts as slow once it stays under the floor this long.
pub const SLOW_FOR: Duration = Duration::from_secs(120);
/// Cloudflare's documented download measurement endpoint, asked for 25 MB.
pub const DOWN_URL: &str = "https://speed.cloudflare.com/__down?bytes=25000000";

/// Why a download stays under the floor, shown in one line under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlowCause {
    /// The user's download limit sets the speed.
    Limit { limit_bps: u64 },
    /// Few peers are connected; the swarm, not the app, sets the speed.
    FewPeers { peers: u32 },
    /// All downloads together already use most of the measured line.
    Line { line_bps: u64 },
    /// The HTTP server allows only one or a few connections.
    Server,
}

/// Picks the cause of a slow download. `total_bps` is all downloads together,
/// `limit_bps` the user's download limit (0 for none), `line_bps` the last line
/// measurement, `peers` the torrent's live peers and `server_limited` whether an HTTP
/// server refused more connections or does not answer ranges.
// shortcut: the plan's `Route` cause (Direct would be faster) needs a measurement on
// each route; add it once the Task 3.1 bench has numbers.
pub fn slow_cause(
    total_bps: u64,
    limit_bps: u64,
    line_bps: Option<u64>,
    peers: Option<u32>,
    server_limited: bool,
) -> Option<SlowCause> {
    if limit_bps > 0 && total_bps.saturating_mul(10) >= limit_bps.saturating_mul(8) {
        return Some(SlowCause::Limit { limit_bps });
    }
    match (line_bps, peers) {
        (Some(line), _) if total_bps.saturating_mul(10) >= line.saturating_mul(8) => {
            Some(SlowCause::Line { line_bps: line })
        }
        (_, Some(peers)) if peers < 20 => Some(SlowCause::FewPeers { peers }),
        _ if server_limited => Some(SlowCause::Server),
        _ => None,
    }
}

/// Download speed in bytes/s for one GET of `url` through `client`.
pub async fn measure_download(client: &reqwest::Client, url: &str) -> Result<u64> {
    let start = Instant::now();
    let mut resp = client
        .get(url)
        .timeout(Duration::from_secs(120))
        .send()
        .await?
        .error_for_status()?;
    let mut got = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        got += chunk.len() as u64;
    }
    let secs = start.elapsed().as_secs_f64();
    ensure!(got > 0 && secs > 0.0, "download measurement got nothing");
    Ok((got as f64 / secs) as u64)
}

/// Cloudflare's documented upload measurement endpoint.
pub const UP_URL: &str = "https://speed.cloudflare.com/__up";
const UP_BYTES: usize = 10_000_000;
const UP_RUNS: usize = 3;
/// Peers slow down senders that upload almost nothing to them (tit-for-tat), so the cap
/// never goes below this.
pub const MIN_UPLOAD_CAP: u64 = 50_000;
/// How long a measurement stays valid.
pub const MEASURE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// Median upload speed in bytes/s over 3 POSTs of 10 MB to `url`, sent through `client`.
pub async fn measure_upload(client: &reqwest::Client, url: &str) -> Result<u64> {
    let mut speeds = Vec::with_capacity(UP_RUNS);
    for _ in 0..UP_RUNS {
        let start = Instant::now();
        client
            .post(url)
            .body(vec![0u8; UP_BYTES])
            .timeout(Duration::from_secs(180))
            .send()
            .await?
            .error_for_status()?;
        let secs = start.elapsed().as_secs_f64();
        ensure!(secs > 0.0, "upload measurement took no time");
        speeds.push((UP_BYTES as f64 / secs) as u64);
    }
    speeds.sort_unstable();
    Ok(speeds[UP_RUNS / 2])
}

/// The upload cap for a measured tunnel upload: 80% of it, so the download's
/// acknowledgements never queue behind a full upload.
pub fn upload_cap(measured_bps: u64) -> u64 {
    (measured_bps / 5 * 4).max(MIN_UPLOAD_CAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_causes() {
        // The user's own 1 MB/s limit, nearly used: that, not the swarm or the line.
        assert_eq!(
            slow_cause(950_000, 1_000_000, Some(1_000_000), Some(2), true),
            Some(SlowCause::Limit {
                limit_bps: 1_000_000
            })
        );
        // 4.5 MB/s of a 5 MB/s line: the line is the limit, whatever else is true.
        assert_eq!(
            slow_cause(4_500_000, 0, Some(5_000_000), Some(2), true),
            Some(SlowCause::Line {
                line_bps: 5_000_000
            })
        );
        // A fast line, two seeds: the swarm.
        assert_eq!(
            slow_cause(400_000, 4_000_000, Some(50_000_000), Some(2), false),
            Some(SlowCause::FewPeers { peers: 2 })
        );
        assert_eq!(slow_cause(400_000, 0, None, Some(60), false), None);
        assert_eq!(
            slow_cause(400_000, 0, None, None, true),
            Some(SlowCause::Server)
        );
        assert_eq!(slow_cause(400_000, 0, Some(50_000_000), None, false), None);
    }

    #[test]
    fn cap_is_80_percent_with_a_floor() {
        assert_eq!(upload_cap(2_000_000), 1_600_000);
        assert_eq!(upload_cap(10_000), MIN_UPLOAD_CAP);
        assert_eq!(upload_cap(0), MIN_UPLOAD_CAP);
    }
}
