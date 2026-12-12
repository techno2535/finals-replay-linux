//! Linux side of `health`: every sample's time, duration and keyframe flag
//! straight from the MP4's own index (see `mp4index`), so a two-minute chunk
//! takes milliseconds and both plain and fragmented files are exact.

use std::path::Path;

use anyhow::{Result, anyhow};

use super::{ChunkHealth, Sample, analyse};
use crate::mp4index::{self, Track};

/// A track's samples in file (decode) order, times in 100 ns units.
fn samples(t: &Track) -> Vec<Sample> {
    t.samples.iter().map(|s| Sample { ts: t.hns(s.pts), dur: t.hns(s.dur as i64), key: s.key }).collect()
}

/// Frames per second from the track's own timing (total time over frames).
fn fps(t: &Track) -> f32 {
    let total: u64 = t.samples.iter().map(|s| s.dur as u64).sum();
    if total == 0 { 30.0 } else { (t.samples.len() as f64 * t.timescale as f64 / total as f64) as f32 }
}

/// Reads every sample's timestamp from the MP4 at `path` (no decoding) and
/// fills in `h`'s width, height, fps and, through `analyse`, the rest.
pub(super) fn check_into(path: &Path, h: &mut ChunkHealth) -> Result<()> {
    let index = mp4index::read(path)?;
    let video = index.video().ok_or_else(|| anyhow!("no video track"))?;
    h.width = video.width;
    h.height = video.height;
    h.fps = fps(video);
    let v = samples(video);
    let a = index.audio().map(samples);
    analyse(h, &v, a.as_deref());
    if index.truncated {
        log::warn!("health: {} ends inside a fragment", path.display());
    }
    Ok(())
}
