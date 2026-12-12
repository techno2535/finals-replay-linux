//! Every sample of an MP4, from the container alone (no decoding): its
//! decode and presentation time, duration, size, place in the file and whether
//! it is a keyframe. Reads both plain files (moov with sample tables) and
//! fragmented ones (an empty moov, then moof/mdat pairs, what GStreamer's
//! `mp4mux` writes with `fragment-duration`).
//!
//! A fragmented file cut short by a crash is read up to its last complete
//! fragment: a sample whose bytes aren't all in the file is dropped.
//!
//! Presentation times follow the first edit of the track's edit list (a
//! leading empty edit delays, a media time trims), as players do.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};

/// Largest moov/moof read into memory.
const MAX_BOX: u64 = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Decode time, in the track's timescale.
    pub dts: i64,
    /// Presentation time (`dts` + composition offset - edit shift).
    pub pts: i64,
    pub dur: u32,
    pub size: u32,
    /// Where the sample's bytes start in the file.
    pub offset: u64,
    pub key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
    Other,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub id: u32,
    pub kind: Kind,
    pub timescale: u32,
    /// Picture size from the track header (video).
    pub width: u32,
    pub height: u32,
    /// The whole `stsd` box (sample description: avcC, esds, ...).
    pub stsd: Vec<u8>,
    pub samples: Vec<Sample>,
}

impl Track {
    /// Track ticks to 100 ns units (what upstream's health analysis uses).
    pub fn hns(&self, t: i64) -> i64 {
        (t as i128 * 10_000_000 / self.timescale.max(1) as i128) as i64
    }
}

#[derive(Debug, Clone)]
pub struct Index {
    /// The moov declares fragments (mvex).
    #[allow(dead_code)] // read by tests; kept for diagnostics
    pub fragmented: bool,
    pub tracks: Vec<Track>,
    /// The file ends inside a box or a sample (a crash while writing).
    pub truncated: bool,
}

impl Index {
    pub fn video(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == Kind::Video)
    }
    pub fn audio(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == Kind::Audio)
    }
    /// End of the last presentation, in ms, over all tracks.
    pub fn duration_ms(&self) -> Option<i64> {
        self.tracks.iter().filter_map(|t| t.samples.iter().map(|s| t.hns(s.pts + s.dur as i64)).max()).max().map(|h| h / 10_000)
    }
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    b.get(i..i + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}
fn be64(b: &[u8], i: usize) -> Option<u64> {
    b.get(i..i + 8).map(|x| u64::from_be_bytes(x.try_into().unwrap_or_default()))
}

/// The boxes directly inside `b`: (type, whole box including header, body).
fn children(b: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let size = be32(b, i).unwrap_or(0) as u64;
        let kind: [u8; 4] = [b[i + 4], b[i + 5], b[i + 6], b[i + 7]];
        let (head, size) = match size {
            1 => (16usize, be64(b, i + 8).unwrap_or(0)),
            0 => (8, (b.len() - i) as u64),
            s => (8, s),
        };
        if size < head as u64 || i as u64 + size > b.len() as u64 {
            break;
        }
        let end = i + size as usize;
        out.push((kind, &b[i..end], &b[i + head..end]));
        i = end;
    }
    out
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(b).into_iter().find(|c| &c.0 == kind).map(|c| c.2)
}

#[derive(Default, Clone, Copy)]
struct Defaults {
    dur: u32,
    size: u32,
    flags: u32,
}

struct TrackBuild {
    t: Track,
    defaults: Defaults,
    /// Presentation shift in track ticks: `pts = dts + cts - media_time + empty`.
    shift: i64,
    /// Where the next fragment's first sample starts when it has no tfdt.
    next_dts: i64,
}

/// Reads the sample index of the MP4 at `path`.
pub fn read(path: &Path) -> Result<Index> {
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    let mut builds: Vec<TrackBuild> = Vec::new();
        let mut saw_moov = false;
    let mut fragmented = false;
    let mut truncated = false;
    while pos + 8 <= len {
        let mut head = [0u8; 16];
        f.seek(SeekFrom::Start(pos))?;
        let n = f.read(&mut head)?;
        if n < 8 {
            break;
        }
        let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let kind = [head[4], head[5], head[6], head[7]];
        let (hl, size) = match size32 {
            1 if n >= 16 => (16u64, u64::from_be_bytes(head[8..16].try_into().unwrap_or_default())),
            0 => (8, len - pos),
            s => (8, s),
        };
        if size < hl {
            bail!("corrupt box at byte {pos}");
        }
        let end = pos + size;
        match &kind {
            b"moov" | b"moof" => {
                if end > len {
                    // A cut-off fragment: everything before it still reads.
                    if &kind == b"moov" {
                        bail!("the file ends inside its moov (never finished writing)");
                    }
                    truncated = true;
                    break;
                }
                if size > MAX_BOX {
                    bail!("{} box of {size} bytes", String::from_utf8_lossy(&kind));
                }
                let mut body = vec![0u8; (size - hl) as usize];
                f.seek(SeekFrom::Start(pos + hl))?;
                f.read_exact(&mut body)?;
                if &kind == b"moov" {
                    saw_moov = true;
                    parse_moov(&body, &mut builds, &mut fragmented)?;
                } else {
                    if !saw_moov {
                        bail!("a fragment before the moov");
                    }
                    parse_moof(&body, pos, &mut builds)?;
                }
            }
            _ => {
                if end > len {
                    truncated = true;
                }
            }
        }
        pos = end;
    }
    if !saw_moov {
        bail!("no moov box: not an MP4, or never finished writing");
    }
    let tracks = builds
        .into_iter()
        .map(|mut b| {
            // Drop samples whose bytes aren't in the file (cut-off mdat).
            if let Some(i) = b.t.samples.iter().position(|s| s.offset + s.size as u64 > len) {
                b.t.samples.truncate(i);
                truncated = true;
            }
            for s in &mut b.t.samples {
                s.pts += b.shift;
            }
            b.t
        })
        .collect();
    Ok(Index { fragmented, tracks, truncated })
}

/// How often a file still being written is read again when its index looks
/// torn, and how long to wait between reads.
const LIVE_READS: usize = 5;
const LIVE_PAUSE: std::time::Duration = std::time::Duration::from_millis(150);

/// Like `read`, for a file the muxer is still writing. Robust muxing rewrites
/// the moov in place about every 2 s, and a read that lands in the middle of
/// that can fail or see a mix of old and new tables. So the file is read
/// again (up to `LIVE_READS` times) until two reads in a row agree and the
/// index is whole; if that never happens, the last index that did parse is
/// used and the error is only returned when none did. Sample data needs no
/// such care: the muxer only appends it, and an index never points past what
/// it has written.
pub fn read_live(path: &Path) -> Result<Index> {
    read_live_with(|| read(path), LIVE_PAUSE)
}

fn read_live_with(mut read: impl FnMut() -> Result<Index>, pause: std::time::Duration) -> Result<Index> {
    let mut prev: Option<Index> = None;
    let mut last_err = None;
    for attempt in 0..LIVE_READS {
        if attempt > 0 {
            std::thread::sleep(pause);
        }
        match read() {
            Ok(i) if !i.truncated && prev.as_ref().is_some_and(|p| same_samples(p, &i)) => return Ok(i),
            Ok(i) => prev = Some(i),
            Err(e) => {
                log::debug!("live index read {}: {e:#}", attempt + 1);
                prev = None;
                last_err = Some(e);
            }
        }
    }
    prev.ok_or_else(|| last_err.unwrap_or_else(|| anyhow!("no read of the index")))
}

fn same_samples(a: &Index, b: &Index) -> bool {
    a.tracks.len() == b.tracks.len() && a.tracks.iter().zip(&b.tracks).all(|(x, y)| x.id == y.id && x.samples == y.samples)
}

fn parse_moov(moov: &[u8], builds: &mut Vec<TrackBuild>, fragmented: &mut bool) -> Result<()> {
    let movie_timescale = child(moov, b"mvhd").and_then(|m| if m.first() == Some(&1) { be32(m, 20) } else { be32(m, 12) }).filter(|&t| t > 0).unwrap_or(1000);
    let mut trex: Vec<(u32, Defaults)> = Vec::new();
    if let Some(mvex) = child(moov, b"mvex") {
        *fragmented = true;
        for (k, _, b) in children(mvex) {
            if &k == b"trex" {
                let d = Defaults { dur: be32(b, 12).unwrap_or(0), size: be32(b, 16).unwrap_or(0), flags: be32(b, 20).unwrap_or(0) };
                trex.push((be32(b, 4).unwrap_or(0), d));
            }
        }
    }
    for (k, _, trak) in children(moov) {
        if &k != b"trak" {
            continue;
        }
        let mut b = parse_trak(trak, movie_timescale).context("trak")?;
        b.defaults = trex.iter().find(|(id, _)| *id == b.t.id).map(|(_, d)| *d).unwrap_or_default();
        builds.push(b);
    }
    Ok(())
}

fn parse_trak(trak: &[u8], movie_ts: u32) -> Result<TrackBuild> {
    let tkhd = child(trak, b"tkhd").ok_or_else(|| anyhow!("no tkhd"))?;
    let v1 = tkhd.first() == Some(&1);
    let id = be32(tkhd, if v1 { 20 } else { 12 }).unwrap_or(0);
    let wh = tkhd.len().saturating_sub(8);
    let (width, height) = (be32(tkhd, wh).unwrap_or(0) >> 16, be32(tkhd, wh + 4).unwrap_or(0) >> 16);
    let mdia = child(trak, b"mdia").ok_or_else(|| anyhow!("no mdia"))?;
    let mdhd = child(mdia, b"mdhd").ok_or_else(|| anyhow!("no mdhd"))?;
    let timescale = (if mdhd.first() == Some(&1) { be32(mdhd, 20) } else { be32(mdhd, 12) }).filter(|&t| t > 0).ok_or_else(|| anyhow!("bad timescale"))?;
    let kind = match child(mdia, b"hdlr").and_then(|h| h.get(8..12)) {
        Some(b"vide") => Kind::Video,
        Some(b"soun") => Kind::Audio,
        _ => Kind::Other,
    };
    let stbl = child(mdia, b"minf").and_then(|m| child(m, b"stbl")).ok_or_else(|| anyhow!("no stbl"))?;
    let stsd = children(stbl).into_iter().find(|c| &c.0 == b"stsd").map(|c| c.1.to_vec()).unwrap_or_default();

    // Edit list: only the first edits matter (a delay, then where media starts).
    let mut shift = 0i64;
    if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
        let v1 = elst.first() == Some(&1);
        let n = be32(elst, 4).unwrap_or(0) as usize;
        let esz = if v1 { 20 } else { 12 };
        for i in 0..n {
            let o = 8 + i * esz;
            let (seg, media) = if v1 { (be64(elst, o).unwrap_or(0) as i64, be64(elst, o + 8).unwrap_or(0) as i64) } else { (be32(elst, o).unwrap_or(0) as i64, be32(elst, o + 4).unwrap_or(0) as i32 as i64) };
            if media == -1 {
                shift += seg * timescale as i64 / movie_ts.max(1) as i64;
            } else {
                shift -= media;
                break;
            }
        }
    }

    let mut samples = Vec::new();
    parse_stbl(stbl, &mut samples)?;
    let next_dts = samples.last().map(|s| s.dts + s.dur as i64).unwrap_or(0);
    Ok(TrackBuild { t: Track { id, kind, timescale, width, height, stsd, samples }, defaults: Defaults::default(), shift, next_dts })
}

/// Fills `out` from the sample tables (empty for a fragmented file's moov).
fn parse_stbl(stbl: &[u8], out: &mut Vec<Sample>) -> Result<()> {
    let stsz = child(stbl, b"stsz").ok_or_else(|| anyhow!("no stsz"))?;
    let fixed = be32(stsz, 4).unwrap_or(0);
    let n = be32(stsz, 8).unwrap_or(0) as usize;
    if n == 0 {
        return Ok(());
    }
    let size = |i: usize| if fixed != 0 { fixed } else { be32(stsz, 12 + i * 4).unwrap_or(0) };
    if fixed == 0 && stsz.len() < 12 + n * 4 {
        bail!("stsz is cut short");
    }
    let stts = child(stbl, b"stts").ok_or_else(|| anyhow!("no stts"))?;
    let mut durs: Vec<u32> = Vec::with_capacity(n);
    for i in 0..be32(stts, 4).unwrap_or(0) as usize {
        let (c, d) = (be32(stts, 8 + i * 8).unwrap_or(0), be32(stts, 12 + i * 8).unwrap_or(0));
        durs.extend(std::iter::repeat_n(d, c as usize));
        if durs.len() >= n {
            break;
        }
    }
    durs.resize(n, durs.last().copied().unwrap_or(0));
    let mut cts = vec![0i64; n];
    if let Some(ctts) = child(stbl, b"ctts") {
        let mut k = 0usize;
        for i in 0..be32(ctts, 4).unwrap_or(0) as usize {
            let (c, o) = (be32(ctts, 8 + i * 8).unwrap_or(0) as usize, be32(ctts, 12 + i * 8).unwrap_or(0) as i32 as i64);
            for _ in 0..c {
                if k < n {
                    cts[k] = o;
                    k += 1;
                }
            }
        }
    }
    let mut key = vec![true; n];
    if let Some(stss) = child(stbl, b"stss") {
        key.fill(false);
        for i in 0..be32(stss, 4).unwrap_or(0) as usize {
            if let Some(s) = be32(stss, 8 + i * 4)
                && let Some(k) = key.get_mut((s as usize).wrapping_sub(1))
            {
                *k = true;
            }
        }
    }
    // Chunk offsets and samples per chunk -> each sample's place.
    let (co, co_size) = match (child(stbl, b"stco"), child(stbl, b"co64")) {
        (Some(c), _) => (c, 4),
        (_, Some(c)) => (c, 8),
        _ => bail!("no stco"),
    };
    let nco = be32(co, 4).unwrap_or(0) as usize;
    let stsc = child(stbl, b"stsc").ok_or_else(|| anyhow!("no stsc"))?;
    let nsc = be32(stsc, 4).unwrap_or(0) as usize;
    let mut i = 0usize;
    let mut dts = 0i64;
    for c in 0..nco {
        let first = (c + 1) as u32;
        // The last stsc entry whose first_chunk <= this chunk.
        let mut per = 0u32;
        for e in 0..nsc {
            if be32(stsc, 8 + e * 12).unwrap_or(u32::MAX) <= first {
                per = be32(stsc, 12 + e * 12).unwrap_or(0);
            }
        }
        let mut off = if co_size == 4 { be32(co, 8 + c * 4).map(u64::from) } else { be64(co, 8 + c * 8) }.ok_or_else(|| anyhow!("stco is cut short"))?;
        for _ in 0..per {
            if i >= n {
                break;
            }
            let sz = size(i);
            out.push(Sample { dts, pts: dts + cts[i], dur: durs[i], size: sz, offset: off, key: key[i] });
            dts += durs[i] as i64;
            off += sz as u64;
            i += 1;
        }
    }
    if i != n {
        bail!("the sample tables disagree ({i} samples placed of {n})");
    }
    Ok(())
}

fn parse_moof(moof: &[u8], moof_pos: u64, builds: &mut [TrackBuild]) -> Result<()> {
    for (k, _, traf) in children(moof) {
        if &k != b"traf" {
            continue;
        }
        let Some(tfhd) = child(traf, b"tfhd") else { continue };
        let flags = be32(tfhd, 0).unwrap_or(0) & 0xff_ffff;
        let id = be32(tfhd, 4).unwrap_or(0);
        let Some(b) = builds.iter_mut().find(|b| b.t.id == id) else { continue };
        let mut o = 8usize;
        let mut base = moof_pos;
        if flags & 0x1 != 0 {
            base = be64(tfhd, o).unwrap_or(base);
            o += 8;
        }
        if flags & 0x2 != 0 {
            o += 4;
        }
        let mut d = b.defaults;
        if flags & 0x8 != 0 {
            d.dur = be32(tfhd, o).unwrap_or(0);
            o += 4;
        }
        if flags & 0x10 != 0 {
            d.size = be32(tfhd, o).unwrap_or(0);
            o += 4;
        }
        if flags & 0x20 != 0 {
            d.flags = be32(tfhd, o).unwrap_or(0);
        }
        let mut dts = match child(traf, b"tfdt") {
            Some(t) if t.first() == Some(&1) => be64(t, 4).unwrap_or(0) as i64,
            Some(t) => be32(t, 4).unwrap_or(0) as i64,
            None => b.next_dts,
        };
        let mut data_end = base;
        for (k, _, trun) in children(traf) {
            if &k != b"trun" {
                continue;
            }
            let version = trun.first().copied().unwrap_or(0);
            let tf = be32(trun, 0).unwrap_or(0) & 0xff_ffff;
            let n = be32(trun, 4).unwrap_or(0) as usize;
            let mut o = 8usize;
            let mut off = data_end;
            if tf & 0x1 != 0 {
                off = (base as i64 + be32(trun, o).unwrap_or(0) as i32 as i64) as u64;
                o += 4;
            }
            let mut first_flags = None;
            if tf & 0x4 != 0 {
                first_flags = be32(trun, o);
                o += 4;
            }
            for i in 0..n {
                let mut dur = d.dur;
                let mut size = d.size;
                let mut sflags = d.flags;
                let mut cts = 0i64;
                if tf & 0x100 != 0 {
                    dur = be32(trun, o).ok_or_else(|| anyhow!("trun is cut short"))?;
                    o += 4;
                }
                if tf & 0x200 != 0 {
                    size = be32(trun, o).ok_or_else(|| anyhow!("trun is cut short"))?;
                    o += 4;
                }
                if tf & 0x400 != 0 {
                    sflags = be32(trun, o).ok_or_else(|| anyhow!("trun is cut short"))?;
                    o += 4;
                } else if i == 0
                    && let Some(f) = first_flags
                {
                    sflags = f;
                }
                if tf & 0x800 != 0 {
                    let v = be32(trun, o).ok_or_else(|| anyhow!("trun is cut short"))?;
                    cts = if version == 0 { v as i64 } else { v as i32 as i64 };
                    o += 4;
                }
                b.t.samples.push(Sample { dts, pts: dts + cts, dur, size, offset: off, key: sflags & 0x1_0000 == 0 });
                dts += dur as i64;
                off += size as u64;
            }
            data_end = off;
        }
        b.next_dts = dts;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    use super::*;
    use crate::testmedia::{self, Spec};

    /// Every video sample must start where the index says: a length-prefixed
    /// NAL unit that fits the sample, an IDR slice exactly for the keyframes.
    fn check_video_bytes(path: &Path, t: &Track) {
        let f = std::fs::File::open(path).unwrap();
        for (i, s) in t.samples.iter().enumerate() {
            let mut head = [0u8; 5];
            f.read_exact_at(&mut head, s.offset).unwrap();
            let nal_len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
            assert!(nal_len as u64 + 4 <= s.size as u64, "sample {i}: NAL of {nal_len} in {} bytes", s.size);
            // Parameter sets may precede the slice: look through the NALs.
            let mut buf = vec![0u8; s.size as usize];
            f.read_exact_at(&mut buf, s.offset).unwrap();
            let mut types = Vec::new();
            let mut p = 0;
            while p + 4 < buf.len() {
                types.push(buf[p + 4] & 0x1f);
                p += 4 + u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]) as usize;
            }
            assert_eq!(p, buf.len(), "sample {i} isn't whole NAL units");
            assert_eq!(types.contains(&5), s.key, "sample {i}: NALs {types:?}, key {}", s.key);
        }
    }

    fn check(path: &Path, fragmented: bool) {
        let idx = read(path).unwrap();
        assert_eq!(idx.fragmented, fragmented);
        assert!(!idx.truncated);
        let v = idx.video().unwrap();
        assert_eq!((v.width, v.height), (320, 240));
        assert_eq!(v.samples.len(), 150);
        // 30 fps: every frame lasts one tick period and follows the last.
        let period = v.timescale as i64 / 30;
        for (i, s) in v.samples.iter().enumerate() {
            assert_eq!((s.dts, s.pts, s.dur as i64), (i as i64 * period, i as i64 * period, period), "frame {i}");
        }
        assert_eq!(v.samples.iter().filter(|s| s.key).count(), 5);
        assert!(v.samples[0].key && v.samples[30].key && !v.samples[1].key);
        check_video_bytes(path, v);
        let a = idx.audio().unwrap();
        assert_eq!(a.timescale, 48_000);
        assert!((235..=236).contains(&a.samples.len()), "{}", a.samples.len());
        for (i, s) in a.samples.iter().enumerate() {
            assert_eq!((s.dts, s.dur, s.key), (i as i64 * 1024, 1024, true), "audio {i}");
        }
        // Samples sit in the file in increasing places, none overlapping.
        for t in [v, a] {
            for w in t.samples.windows(2) {
                assert!(w[0].offset + w[0].size as u64 <= w[1].offset);
            }
        }
        let ms = idx.duration_ms().unwrap();
        assert!((4990..=5060).contains(&ms), "{ms}");
    }

    #[test]
    fn indexes_plain_and_fragmented_files_exactly() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("index");
        testmedia::write(&d.join("plain.mp4"), &Spec::default()).unwrap();
        testmedia::write(&d.join("frag.mp4"), &Spec { fragment_ms: Some(1000), ..Spec::default() }).unwrap();
        check(&d.join("plain.mp4"), false);
        check(&d.join("frag.mp4"), true);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fragmented_file_cut_short_reads_up_to_the_cut() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("cut");
        let p = d.join("frag.mp4");
        testmedia::write(&p, &Spec { fragment_ms: Some(1000), ..Spec::default() }).unwrap();
        let whole = read(&p).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes[..bytes.len() * 6 / 10]).unwrap();
        let cut = read(&p).unwrap();
        assert!(cut.truncated);
        let (w, c) = (whole.video().unwrap(), cut.video().unwrap());
        assert!(c.samples.len() > 30 && c.samples.len() < w.samples.len(), "{}", c.samples.len());
        // What is left is a prefix of the whole.
        assert_eq!(c.samples[..], w.samples[..c.samples.len()]);
        check_video_bytes(&p, c);
        // A file with no moov (a plain MP4 never finished) is an error.
        std::fs::write(&p, &bytes[..40]).unwrap();
        assert!(read(&p).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_torn_live_index_is_read_again() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("live-torn");
        let f = d.join("a.mp4");
        testmedia::write(&f, &Spec::default()).unwrap();
        let good = std::fs::read(&f).unwrap();
        let want = read(&f).unwrap();
        let moov = good.windows(4).position(|w| w == b"moov").unwrap() - 4;
        // Reads 1 and 2: the file ends inside the moov, then the moov is
        // garbled; read 3 is whole.
        let mut calls = 0;
        let got = read_live_with(
            || {
                calls += 1;
                match calls {
                    1 => std::fs::write(&f, &good[..moov + 100]).unwrap(),
                    2 => {
                        let mut torn = good.clone();
                        torn[moov + 40..moov + 400].fill(0xAB);
                        std::fs::write(&f, torn).unwrap();
                    }
                    _ => std::fs::write(&f, &good).unwrap(),
                }
                read(&f)
            },
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert!(calls >= 4, "{calls}: two whole reads must agree");
        assert!(same_samples(&got, &want) && !got.truncated);
        // A file that never reads is an error after the retries, not a hang.
        std::fs::write(&f, &good[..moov + 100]).unwrap();
        assert!(read_live_with(|| read(&f), std::time::Duration::ZERO).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
