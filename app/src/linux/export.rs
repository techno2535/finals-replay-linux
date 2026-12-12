//! Linux side of `export`: joins chunks into one MP4 without re-encoding. The
//! chunks' H.264 and AAC samples are copied byte for byte into a plain,
//! faststart MP4 (moov before mdat) that is written here, from the chunks'
//! own sample indexes (`mp4index`): a remux needs only the container's
//! numbers, and doing it directly keeps every timestamp exact and in this
//! code's hands (no muxer retiming).
//!
//! Timing is upstream's: each chunk starts where the previous one ended (the
//! later of its tracks' ends), so recording pauses between chunks vanish, and
//! every sample keeps its offset from the chunk's first one (`shifted`). A
//! track that starts later than the other (audio a few ms after video)
//! keeps that delay through an edit list, so sync holds.
//!
//! Chunks may be plain or fragmented MP4. They must share the first chunk's
//! video format (and audio format, where there is audio).

use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::shifted;
use crate::mp4index::{self, Index, Kind, Track};

/// One 100 ns tick count per second (upstream's unit for `shifted`).
const HNS: i128 = 10_000_000;
/// Samples are laid out in slices of this many hns (half a second), video
/// then audio in each, so a player reads both from nearby bytes.
const SLICE_HNS: i64 = 5_000_000;
const MOVIE_TIMESCALE_FALLBACK: u32 = 1000;

/// A sample of the merged track.
#[derive(Debug, Clone, Copy)]
struct Out {
    dts: i64,
    /// Composition offset (`pts - dts`), never negative.
    cts: i64,
    dur: u32,
    size: u32,
    key: bool,
    /// The chunk it comes from and where its bytes are there.
    src: usize,
    off: u64,
}

struct OutTrack {
    id: u32,
    kind: Kind,
    timescale: u32,
    width: u32,
    height: u32,
    stsd: Vec<u8>,
    samples: Vec<Out>,
}

impl OutTrack {
    /// Decode time of the first sample (negative when B-frames lead).
    fn first_dts(&self) -> i64 {
        self.samples.first().map(|s| s.dts).unwrap_or(0)
    }
    /// Offset of the first presented sample from the first decoded one.
    fn media_time(&self) -> i64 {
        let d0 = self.first_dts();
        self.samples.iter().map(|s| s.dts + s.cts - d0).min().unwrap_or(0)
    }
    /// When the first sample is presented in the merged video (track ticks).
    fn delay(&self) -> i64 {
        self.first_dts() + self.media_time()
    }
    /// Length of the track's media in ticks.
    fn media_len(&self) -> i64 {
        self.samples.last().map(|s| s.dts - self.first_dts() + s.dur as i64).unwrap_or(0)
    }
}

fn to_ticks(hns: i64, timescale: u32) -> i64 {
    ((hns as i128 * timescale as i128 + HNS / 2).div_euclid(HNS)) as i64
}

/// Reads an MPEG-4 descriptor header at `pos`: its tag, and where its payload
/// starts and ends (the size is 1 to 4 bytes, the high bit meaning "more").
fn descriptor(d: &[u8], pos: usize) -> Option<(u8, usize, usize)> {
    let tag = *d.get(pos)?;
    let mut size = 0usize;
    let mut at = pos + 1;
    for _ in 0..4 {
        let b = *d.get(at)?;
        at += 1;
        size = size << 7 | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            let end = at.checked_add(size)?;
            return (end <= d.len()).then_some((tag, at, end));
        }
    }
    None
}

/// Where the `esds` box's measured numbers sit (the DecoderConfigDescriptor's
/// bufferSizeDB, maxBitrate and avgBitrate), or `None` if it doesn't parse.
fn esds_bitrates(d: &[u8]) -> Option<std::ops::Range<usize>> {
    let i = d.windows(4).position(|w| w == b"esds")?;
    // After the type: version and flags, then the ES_Descriptor.
    let (tag, mut at, end) = descriptor(d, i + 8)?;
    if tag != 0x03 {
        return None;
    }
    let flags = *d.get(at + 2)?;
    at += 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + *d.get(at)? as usize;
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let (tag, body, body_end) = descriptor(d, at)?;
    // objectTypeIndication, streamType, then the three numbers.
    (tag == 0x04 && body_end <= end && body_end - body >= 13).then_some(body + 2..body + 13)
}

/// Whether two sample descriptions are the same format. `mp4mux` writes the
/// bitrate it measured for the chunk into each one (`btrt`, and the AAC
/// `esds`), so no two chunks match byte for byte; the rest (codec setup,
/// sizes) must.
fn same_format(a: &[u8], b: &[u8]) -> bool {
    fn without_btrt(d: &[u8]) -> Vec<u8> {
        let mut d = d.to_vec();
        // `btrt`: its 4-byte type, then bufferSizeDB, maxBitrate, avgBitrate.
        if let Some(i) = d.windows(4).position(|w| w == b"btrt") {
            let end = (i + 16).min(d.len());
            d[i + 4..end].fill(0);
        }
        // A box that doesn't parse is compared as it is, which is the safe side.
        if let Some(r) = esds_bitrates(&d) {
            d[r].fill(0);
        }
        d
    }
    a.len() == b.len() && without_btrt(a) == without_btrt(b)
}

/// Retimes the chunks' samples onto one timeline.
fn plan(chunks: &[Index]) -> Result<Vec<OutTrack>> {
    let first = chunks.first().ok_or_else(|| anyhow!("no footage to export"))?;
    let v0 = first.video().ok_or_else(|| anyhow!("no video in the first chunk"))?;
    let a0 = first.audio();
    let mut tracks = vec![OutTrack { id: 1, kind: Kind::Video, timescale: v0.timescale, width: v0.width, height: v0.height, stsd: v0.stsd.clone(), samples: Vec::new() }];
    if let Some(a) = a0 {
        tracks.push(OutTrack { id: 2, kind: Kind::Audio, timescale: a.timescale, width: 0, height: 0, stsd: a.stsd.clone(), samples: Vec::new() });
    }
    let mut offset = 0i64;
    for (ci, idx) in chunks.iter().enumerate() {
        let v = idx.video().ok_or_else(|| anyhow!("no video in chunk {}", ci + 1))?;
        if !same_format(&v.stsd, &v0.stsd) || v.timescale != v0.timescale || (v.width, v.height) != (v0.width, v0.height) {
            bail!("the footage changes size or quality partway through the game");
        }
        let a = idx.audio().filter(|_| a0.is_some());
        if let (Some(a), Some(a0)) = (a, a0)
            && (!same_format(&a.stsd, &a0.stsd) || a.timescale != a0.timescale)
        {
            bail!("the audio changes format partway through the game");
        }
        let used: Vec<(&Track, usize)> = std::iter::once((v, 0usize)).chain(a.map(|a| (a, 1usize))).collect();
        // The chunk's own start: its earliest presented sample.
        let base = used.iter().filter_map(|(t, _)| t.samples.iter().map(|s| t.hns(s.pts)).min()).min().unwrap_or(0);
        let mut end = 0i64;
        for (t, ti) in &used {
            // `shifted`'s arithmetic, in the track's ticks: one shift for the whole chunk.
            let shift = to_ticks(offset - base, t.timescale);
            let out = &mut tracks[*ti];
            for s in &t.samples {
                let pts = s.pts + shift;
                let dts = s.dts + shift;
                end = end.max(shifted(t.hns(s.pts + s.dur as i64), base, offset));
                out.samples.push(Out { dts, cts: (pts - dts).max(0), dur: s.dur, size: s.size, key: s.key, src: ci, off: s.offset });
            }
        }
        offset = end.max(offset);
    }
    for t in &mut tracks {
        if t.samples.is_empty() {
            if t.kind == Kind::Video {
                bail!("the footage has no video");
            }
            continue;
        }
        // Decode times strictly rise, and each sample lasts until the next
        // (closing the little gap where a chunk's other track ran longer).
        let mut prev = i64::MIN;
        for s in &mut t.samples {
            if s.dts <= prev {
                s.dts = prev + 1;
            }
            prev = s.dts;
        }
        for i in 0..t.samples.len() - 1 {
            t.samples[i].dur = (t.samples[i + 1].dts - t.samples[i].dts).clamp(1, u32::MAX as i64) as u32;
        }
    }
    tracks.retain(|t| !t.samples.is_empty());
    Ok(tracks)
}

/// A run of one track's samples stored together in the mdat.
#[derive(Debug, Clone, Copy)]
struct Run {
    track: usize,
    first: usize,
    count: usize,
}

/// The mdat's order: per source chunk, slices of time with each track's
/// samples in them. Samples of a chunk stay contiguous in their track.
fn layout(tracks: &[OutTrack]) -> Vec<Run> {
    let slice = |t: &OutTrack, s: &Out| (to_hns(s.dts + s.cts, t.timescale)).div_euclid(SLICE_HNS);
    let mut runs = Vec::new();
    let mut next: Vec<usize> = vec![0; tracks.len()];
    let chunk_count = tracks.iter().flat_map(|t| t.samples.last()).map(|s| s.src + 1).max().unwrap_or(0);
    for ci in 0..chunk_count {
        let ends: Vec<usize> = tracks.iter().map(|t| t.samples.partition_point(|s| s.src <= ci)).collect();
        while let Some(cur) = tracks.iter().enumerate().filter(|(i, _)| next[*i] < ends[*i]).map(|(i, t)| slice(t, &t.samples[next[i]])).min() {
            for (ti, t) in tracks.iter().enumerate() {
                let first = next[ti];
                while next[ti] < ends[ti] && slice(t, &t.samples[next[ti]]) <= cur {
                    next[ti] += 1;
                }
                if next[ti] > first {
                    runs.push(Run { track: ti, first, count: next[ti] - first });
                }
            }
        }
    }
    runs
}

fn to_hns(ticks: i64, timescale: u32) -> i64 {
    (ticks as i128 * HNS / timescale.max(1) as i128) as i64
}

// ------------------------------------------------------------------ boxes

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + body.len());
    v.extend_from_slice(&(8 + body.len() as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn u32_of(v: i64, what: &str) -> Result<u32> {
    u32::try_from(v).map_err(|_| anyhow!("the footage is too long for an MP4's {what}"))
}

/// Run-length entries (count, value) of `values`.
fn rle(values: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for v in values {
        match out.last_mut() {
            Some(l) if l.1 == v => l.0 += 1,
            _ => out.push((1, v)),
        }
    }
    out
}

/// The moov for `tracks`, with chunk offsets counted from `data_start`.
fn moov(tracks: &[OutTrack], runs: &[Run], data_start: u64, co64: bool, created: u32) -> Result<Vec<u8>> {
    let movie_ts = tracks.iter().find(|t| t.kind == Kind::Video).map(|t| t.timescale).unwrap_or(MOVIE_TIMESCALE_FALLBACK);
    // Where each run's bytes start, in the mdat's order.
    let mut at = data_start;
    let mut run_off: Vec<u64> = Vec::with_capacity(runs.len());
    for r in runs {
        run_off.push(at);
        at += tracks[r.track].samples[r.first..r.first + r.count].iter().map(|s| s.size as u64).sum::<u64>();
    }
    let mut movie_len = 0i64;
    let mut traks = Vec::new();
    for (ti, t) in tracks.iter().enumerate() {
        let (delay, media_time, len) = (t.delay(), t.media_time(), t.media_len());
        let mv = |ticks: i64| (ticks as i128 * movie_ts as i128 / t.timescale as i128) as i64;
        let (delay_mv, seg_mv) = (mv(delay), mv(len - media_time));
        let track_len = delay_mv + seg_mv;
        movie_len = movie_len.max(track_len);

        let tkhd = {
            let audio = t.kind == Kind::Audio;
            let mut b = u32s(&[created, created, t.id, 0, u32_of(track_len, "duration")?, 0, 0]);
            b.extend_from_slice(&[0, 0, 0, 0]);
            b.extend_from_slice(&(if audio { 0x0100u16 } else { 0 }).to_be_bytes());
            b.extend_from_slice(&[0, 0]);
            b.extend(u32s(&MATRIX));
            b.extend(u32s(&[t.width << 16, t.height << 16]));
            full(b"tkhd", 0, 3, &b)
        };
        let elst = if delay_mv > 0 || media_time > 0 {
            let mut entries = Vec::new();
            if delay_mv > 0 {
                entries.push([u32_of(delay_mv, "edit list")?, u32::MAX, 0x0001_0000]);
            }
            entries.push([u32_of(seg_mv, "edit list")?, u32_of(media_time, "edit list")?, 0x0001_0000]);
            let mut b = (entries.len() as u32).to_be_bytes().to_vec();
            for e in entries {
                b.extend(u32s(&e));
            }
            bx(b"edts", &full(b"elst", 0, 0, &b))
        } else {
            Vec::new()
        };
        let mdhd = full(b"mdhd", 0, 0, &[u32s(&[created, created, t.timescale, u32_of(len, "duration")?]), 0x55c4u16.to_be_bytes().to_vec(), vec![0, 0]].concat());
        let (handler, name) = if t.kind == Kind::Video { (b"vide", "VideoHandler") } else { (b"soun", "SoundHandler") };
        let hdlr = {
            let mut b = u32s(&[0, u32::from_be_bytes(*handler), 0, 0, 0]);
            b.extend_from_slice(name.as_bytes());
            b.push(0);
            full(b"hdlr", 0, 0, &b)
        };
        let media_header = if t.kind == Kind::Video { full(b"vmhd", 0, 1, &[0u8; 8]) } else { full(b"smhd", 0, 0, &[0u8; 4]) };
        let dinf = bx(b"dinf", &full(b"dref", 0, 0, &[1u32.to_be_bytes().to_vec(), full(b"url ", 0, 1, &[])].concat()));

        let stts = {
            let e = rle(t.samples.iter().map(|s| s.dur));
            let mut b = (e.len() as u32).to_be_bytes().to_vec();
            b.extend(e.iter().flat_map(|(c, d)| u32s(&[*c, *d])));
            full(b"stts", 0, 0, &b)
        };
        let ctts = if t.samples.iter().any(|s| s.cts != 0) {
            let e = rle(t.samples.iter().map(|s| s.cts.min(u32::MAX as i64) as u32));
            let mut b = (e.len() as u32).to_be_bytes().to_vec();
            b.extend(e.iter().flat_map(|(c, d)| u32s(&[*c, *d])));
            full(b"ctts", 0, 0, &b)
        } else {
            Vec::new()
        };
        let stss = if t.samples.iter().any(|s| !s.key) {
            let keys: Vec<u32> = t.samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32 + 1).collect();
            let mut b = (keys.len() as u32).to_be_bytes().to_vec();
            b.extend(u32s(&keys));
            full(b"stss", 0, 0, &b)
        } else {
            Vec::new()
        };
        let mine: Vec<(usize, &Run)> = runs.iter().enumerate().filter(|(_, r)| r.track == ti).collect();
        let stsc = {
            let mut entries: Vec<[u32; 3]> = Vec::new();
            for (n, (_, r)) in mine.iter().enumerate() {
                if entries.last().is_none_or(|e| e[1] != r.count as u32) {
                    entries.push([n as u32 + 1, r.count as u32, 1]);
                }
            }
            let mut b = (entries.len() as u32).to_be_bytes().to_vec();
            b.extend(entries.iter().flat_map(|e| u32s(e)));
            full(b"stsc", 0, 0, &b)
        };
        let stsz = {
            let mut b = u32s(&[0, t.samples.len() as u32]);
            b.extend(u32s(&t.samples.iter().map(|s| s.size).collect::<Vec<_>>()));
            full(b"stsz", 0, 0, &b)
        };
        let stco = if co64 {
            let mut b = (mine.len() as u32).to_be_bytes().to_vec();
            b.extend(mine.iter().flat_map(|(i, _)| run_off[*i].to_be_bytes()));
            full(b"co64", 0, 0, &b)
        } else {
            let mut b = (mine.len() as u32).to_be_bytes().to_vec();
            for (i, _) in &mine {
                b.extend(u32_of(run_off[*i] as i64, "chunk offsets")?.to_be_bytes());
            }
            full(b"stco", 0, 0, &b)
        };
        let stbl = bx(b"stbl", &[t.stsd.clone(), stts, ctts, stss, stsc, stsz, stco].concat());
        let minf = bx(b"minf", &[media_header, dinf, stbl].concat());
        let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
        traks.push(bx(b"trak", &[tkhd, elst, mdia].concat()));
    }
    let mvhd = {
        let mut b = u32s(&[created, created, movie_ts, u32_of(movie_len, "duration")?, 0x0001_0000]);
        b.extend_from_slice(&0x0100u16.to_be_bytes());
        b.extend_from_slice(&[0u8; 10]);
        b.extend(u32s(&MATRIX));
        b.extend_from_slice(&[0u8; 24]);
        b.extend(u32s(&[tracks.iter().map(|t| t.id).max().unwrap_or(1) + 1]));
        full(b"mvhd", 0, 0, &b)
    };
    Ok(bx(b"moov", &[mvhd, traks.concat()].concat()))
}

// ------------------------------------------------------------------ writing

/// Merges `chunks` (in order) into `out`. `progress` gets 0..1 as input bytes
/// are copied; `cancel` stops early (the partial file is removed).
pub fn merge_chunks(chunks: &[PathBuf], out: &Path, progress: &mut dyn FnMut(f32), cancel: &dyn Fn() -> bool) -> Result<()> {
    if chunks.is_empty() {
        bail!("no footage to export");
    }
    let tmp = out.with_extension("mp4.part");
    let res = write(chunks, &tmp, progress, cancel);
    match res {
        Ok(()) => {
            std::fs::rename(&tmp, out).with_context(|| format!("save {}", out.display()))?;
            progress(1.0);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn write(chunks: &[PathBuf], tmp: &Path, progress: &mut dyn FnMut(f32), cancel: &dyn Fn() -> bool) -> Result<()> {
    let mut indexes = Vec::with_capacity(chunks.len());
    for p in chunks {
        indexes.push(mp4index::read(p).with_context(|| format!("read {}", p.display()))?);
    }
    write_indexed(chunks, &indexes, tmp, progress, cancel)
}

/// Writes the samples `indexes` list (one per file in `chunks`, which may be
/// only part of what each file holds) as one faststart MP4.
fn write_indexed(chunks: &[PathBuf], indexes: &[Index], tmp: &Path, progress: &mut dyn FnMut(f32), cancel: &dyn Fn() -> bool) -> Result<()> {
    let tracks = plan(indexes)?;
    let runs = layout(&tracks);
    let total: u64 = tracks.iter().flat_map(|t| t.samples.iter()).map(|s| s.size as u64).sum::<u64>().max(1);

    // The moov goes first, so its size is needed before the offsets: build it
    // once to measure (the offsets' values don't change its size).
    let big = total > 3_800_000_000;
    let created = (chrono::Utc::now().timestamp() + 2_082_844_800).clamp(0, u32::MAX as i64) as u32;
    let ftyp = bx(b"ftyp", &[b"isom".to_vec(), 512u32.to_be_bytes().to_vec(), b"isomiso2avc1mp41".to_vec()].concat());
    let mdat_head = if big { 16 } else { 8 };
    let moov_len = moov(&tracks, &runs, 0, big, created)?.len() as u64;
    let data_start = ftyp.len() as u64 + moov_len + mdat_head;
    let moov = moov(&tracks, &runs, data_start, big, created)?;

    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    w.write_all(&ftyp)?;
    w.write_all(&moov)?;
    if big {
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&(16 + total).to_be_bytes())?;
    } else {
        w.write_all(&(8 + total as u32).to_be_bytes())?;
        w.write_all(b"mdat")?;
    }
    let sources: Vec<std::fs::File> = chunks.iter().map(|p| std::fs::File::open(p).with_context(|| format!("open {}", p.display()))).collect::<Result<_>>()?;
    let mut buf: Vec<u8> = Vec::new();
    let mut done = 0u64;
    let mut last_report = 0.0f32;
    for r in &runs {
        for s in &tracks[r.track].samples[r.first..r.first + r.count] {
            if cancel() {
                bail!("cancelled");
            }
            buf.resize(s.size as usize, 0);
            sources[s.src].read_exact_at(&mut buf, s.off).with_context(|| format!("read {}", chunks[s.src].display()))?;
            w.write_all(&buf)?;
            done += s.size as u64;
            let p = (done as f64 / total as f64).min(1.0) as f32;
            if p - last_report >= 0.005 {
                last_report = p;
                progress(p);
            }
        }
    }
    w.flush()?;
    w.get_ref().sync_all().context("finish the output file")?;
    Ok(())
}

/// A chunk file and when its first picture was taken (epoch ms), which is
/// what ties its container times to the wall clock.
#[derive(Debug, Clone)]
pub struct ClipSource {
    pub path: PathBuf,
    pub start_ms: i64,
}

/// What a cut clip covers, in epoch ms: from its first picture to the end of
/// its last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSpan {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Cuts the footage from `from_ms` to `to_ms` (epoch ms) out of `sources`
/// (oldest first, any of them still being written) into `out`, without
/// re-encoding: the clip starts at the keyframe at or before `from_ms` (or
/// the first one there is) and its last picture is the last one before
/// `to_ms`. Written as `out.part`, then renamed. Returns what it covers.
pub fn cut_chunks(sources: &[ClipSource], from_ms: i64, to_ms: i64, out: &Path) -> Result<ClipSpan> {
    let mut indexes = Vec::with_capacity(sources.len());
    for (n, s) in sources.iter().enumerate() {
        // Only the newest chunk can still be written (its index is rewritten in
        // place, so a read can land mid-rewrite).
        let read = if n + 1 == sources.len() { mp4index::read_live(&s.path) } else { mp4index::read(&s.path) };
        // One that can't be read (just removed, or nothing in it yet) is left out.
        let mut idx = match read {
            Ok(i) => i,
            Err(e) => {
                log::warn!("clip: skipping {}: {e:#}", s.path.display());
                indexes.push(Index { fragmented: false, tracks: Vec::new(), truncated: true });
                continue;
            }
        };
        // A file still being written has an index that can run ahead of what
        // has reached the disk: a sample that isn't all there is not usable.
        let len = std::fs::metadata(&s.path).map(|m| m.len()).unwrap_or(0);
        for t in &mut idx.tracks {
            t.samples.retain(|x| x.offset + x.size as u64 <= len);
        }
        indexes.push(idx);
    }
    let starts: Vec<i64> = sources.iter().map(|s| s.start_ms).collect();
    let (picked, span) = select(&indexes, &starts, from_ms, to_ms)?;
    let paths: Vec<PathBuf> = picked.iter().map(|(i, _)| sources[*i].path.clone()).collect();
    let picked: Vec<Index> = picked.into_iter().map(|(_, x)| x).collect();
    let tmp = out.with_extension("mp4.part");
    match write_indexed(&paths, &picked, &tmp, &mut |_| {}, &|| false) {
        Ok(()) => std::fs::rename(&tmp, out).with_context(|| format!("save {}", out.display()))?,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(span)
}

/// The part of each chunk a clip of `from_ms..to_ms` uses: (position in
/// `indexes`, the chunk's index cut down to those samples).
fn select(indexes: &[Index], starts: &[i64], from_ms: i64, to_ms: i64) -> Result<(Vec<(usize, Index)>, ClipSpan)> {
    // Every picture, in recording order: (when it is shown, chunk, sample, keyframe).
    let mut pics: Vec<(i64, usize, usize, bool)> = Vec::new();
    for (ci, idx) in indexes.iter().enumerate() {
        let Some(v) = idx.video() else { continue };
        pics.extend(v.samples.iter().enumerate().map(|(si, s)| (starts[ci] + v.hns(s.pts) / 10_000, ci, si, s.key)));
    }
    // The last picture shown before `to_ms`, in recording order.
    let last = pics.iter().rposition(|p| p.0 < to_ms).ok_or_else(|| anyhow!("no footage before the end of the clip"))?;
    let first = pics[..=last]
        .iter()
        .rposition(|p| p.3 && p.0 <= from_ms)
        .or_else(|| pics[..=last].iter().position(|p| p.3))
        .ok_or_else(|| anyhow!("no keyframe to start the clip from"))?;
    let used = &pics[first..=last];
    let begin = used.iter().map(|p| p.0).min().unwrap_or(from_ms);
    let mut end = begin;
    let mut picked = Vec::new();
    for ci in used.iter().map(|p| p.1).collect::<std::collections::BTreeSet<_>>() {
        let mine = used.iter().filter(|p| p.1 == ci).map(|p| p.2);
        let (lo, hi) = (mine.clone().min().unwrap_or(0), mine.max().unwrap_or(0));
        let mut idx = indexes[ci].clone();
        for t in &mut idx.tracks {
            if t.kind == Kind::Video {
                end = end.max(starts[ci] + t.hns(t.samples[hi].pts + t.samples[hi].dur as i64) / 10_000);
                t.samples = t.samples[lo..=hi].to_vec();
            }
        }
        picked.push((ci, idx));
    }
    let end = end.min(to_ms).max(begin + 1);
    // Sound: what starts within the pictures' span (so nothing from before the
    // first picture; the edit list restores a late start).
    for (ci, idx) in &mut picked {
        let kept: Vec<_> = match indexes[*ci].audio() {
            Some(a) => a.samples.iter().copied().filter(|s| (begin..end).contains(&(starts[*ci] + a.hns(s.pts) / 10_000))).collect(),
            None => Vec::new(),
        };
        if let Some(t) = idx.tracks.iter_mut().find(|t| t.kind == Kind::Audio) {
            t.samples = kept;
        }
    }
    Ok((picked, ClipSpan { start_ms: begin, end_ms: end }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4index::Sample;

    /// A chunk of `n` video frames at 30 fps (timescale 30000, dts from `start`
    /// ticks) and audio of 1024-sample frames at 48 kHz covering the same time.
    fn chunk(start: i64, n: usize, audio_lag_ticks: i64) -> Index {
        let video: Vec<Sample> = (0..n).map(|i| Sample { dts: start + i as i64 * 1000, pts: start + i as i64 * 1000, dur: 1000, size: 100 + i as u32, offset: 1000 + i as u64 * 200, key: i % 30 == 0 }).collect();
        let audio_start = start * 48_000 / 30_000 + audio_lag_ticks;
        let na = n * 1600 / 1024 + 1;
        let audio: Vec<Sample> = (0..na).map(|i| Sample { dts: audio_start + i as i64 * 1024, pts: audio_start + i as i64 * 1024, dur: 1024, size: 50, offset: 500_000 + i as u64 * 50, key: true }).collect();
        let t = |id, kind, timescale, samples| Track { id, kind, timescale, width: 640, height: 360, stsd: vec![id as u8; 16], samples };
        Index { fragmented: false, tracks: vec![t(1, Kind::Video, 30_000, video), t(2, Kind::Audio, 48_000, audio)], truncated: false }
    }

    #[test]
    fn chunks_join_back_to_back() {
        // 3 s, 3 s starting 7 s into its own clock (a paused-recording gap in
        // wall time doesn't show in the container), 3 s.
        let a = chunk(0, 90, 0);
        let b = chunk(7 * 30_000, 90, 0);
        let c = chunk(30_000, 90, 0);
        let t = plan(&[a, b, c]).unwrap();
        let v = &t[0];
        assert_eq!(v.samples.len(), 270);
        // Strictly rising, contiguous video: every frame lasts until the next.
        for w in v.samples.windows(2) {
            assert_eq!(w[0].dts + w[0].dur as i64, w[1].dts);
        }
        // The audio is a little longer than the video, so each later chunk
        // starts after it: 3.0 s video, 3.008 s audio (+1 frame).
        let chunk2_first = v.samples[90].dts as f64 / 30_000.0;
        assert!((chunk2_first - 3.0).abs() < 0.03, "{chunk2_first}");
        let a = &t[1];
        assert_eq!(a.first_dts(), 0);
        // Total about 9 s, no gaps in audio either.
        let end = (v.media_len() as f64) / 30_000.0;
        assert!((end - 9.0).abs() < 0.07, "{end}");
        let aend = a.media_len() as f64 / 48_000.0;
        assert!((aend - end).abs() < 0.05, "{aend} vs {end}");
    }

    /// `chunk` with its sound cut to `audio_ms` (the last packet partial).
    fn chunk_with_sound(start: i64, n: usize, audio_ms: i64) -> Index {
        let mut idx = chunk(start, n, 0);
        let want = audio_ms * 48;
        let a = idx.tracks.iter_mut().find(|t| t.kind == Kind::Audio).unwrap();
        let from = a.samples[0].dts;
        a.samples.retain(|s| s.dts - from < want);
        let last = a.samples.last_mut().unwrap();
        last.dur = (want - (last.dts - from)).min(1024) as u32;
        idx
    }

    /// The longest stretch of the joined sound that no sample covers (the
    /// merged track stretches the sample before it over the hole), in ticks.
    fn longest_sound_hole(chunks: &[Index]) -> i64 {
        let t = plan(chunks).unwrap();
        let a = &t[1];
        let natural: Vec<u32> = chunks.iter().flat_map(|c| c.audio().unwrap().samples.iter().map(|s| s.dur)).collect();
        a.samples.iter().zip(natural).map(|(s, n)| s.dur as i64 - n as i64).max().unwrap_or(0)
    }

    /// Chunks as the recorder now writes them (sound as long as the
    /// pictures, to a packet) join with no hole beyond one AAC frame; chunks
    /// recorded before, whose sound stopped about 60 ms early, show that
    /// missing sound as the hole it was.
    #[test]
    fn a_join_holds_no_more_than_an_aac_frame_of_silence() {
        let now = [chunk_with_sound(0, 90, 3000), chunk_with_sound(0, 90, 3000), chunk_with_sound(0, 90, 3000)];
        let hole = longest_sound_hole(&now);
        assert!(hole <= 1024, "{hole} ticks");
        let before = [chunk_with_sound(0, 90, 2946), chunk_with_sound(0, 90, 2946), chunk_with_sound(0, 90, 2946)];
        let old = longest_sound_hole(&before);
        assert!((old - 54 * 48).abs() <= 8, "{old} ticks");
    }

    #[test]
    fn a_late_audio_start_keeps_its_delay() {
        // Audio begins 20 ms after the video: its edit list must delay it.
        let t = plan(&[chunk(0, 60, 960)]).unwrap();
        let a = &t[1];
        assert_eq!(a.delay(), 960);
        assert_eq!(t[0].delay(), 0);
        let m = moov(&t, &layout(&t), 0, false, 0).unwrap();
        let idx = String::from_utf8_lossy(&m).contains("elst");
        assert!(idx);
    }

    #[test]
    fn layout_keeps_every_sample_once_in_track_order() {
        let t = plan(&[chunk(0, 90, 0), chunk(0, 60, 0)]).unwrap();
        let runs = layout(&t);
        for (ti, tr) in t.iter().enumerate() {
            let mut next = 0;
            for r in runs.iter().filter(|r| r.track == ti) {
                assert_eq!(r.first, next);
                next += r.count;
            }
            assert_eq!(next, tr.samples.len());
        }
        // Video and audio alternate.
        assert!(runs.windows(2).any(|w| w[0].track != w[1].track));
    }

    #[test]
    fn rejects_a_format_change() {
        let a = chunk(0, 30, 0);
        let mut b = chunk(0, 30, 0);
        b.tracks[0].stsd = vec![9; 16];
        assert!(plan(&[a, b]).is_err());
    }

    use crate::testmedia::{self, Spec};

    /// Three chunks (plain, fragmented, plain) of 5 s each, with a gap
    /// closed between them: 15 s out, nothing re-encoded, A/V in step.
    #[test]
    fn merges_three_chunks_into_one_plain_mp4() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("merge");
        let files: Vec<PathBuf> = (0..3).map(|i| d.join(format!("c{i}.mp4"))).collect();
        for (i, f) in files.iter().enumerate() {
            testmedia::write(f, &Spec { fragment_ms: (i == 1).then_some(1000), fill: Box::new(move |n| ((30 + i as u32 * 60 + n % 40) as u8, 128)), ..Spec::default() }).unwrap();
        }
        let out = d.join("all.mp4");
        let mut last = 0.0f32;
        let mut steps = 0;
        merge_chunks(&files, &out, &mut |p| {
            assert!(p >= last && p <= 1.0);
            last = p;
            steps += 1;
        }, &|| false)
        .unwrap();
        assert_eq!(last, 1.0);
        assert!(steps >= 2);
        assert!(!out.with_extension("mp4.part").exists());

        let idx = mp4index::read(&out).unwrap();
        assert!(!idx.fragmented && !idx.truncated);
        let (v, a) = (idx.video().unwrap(), idx.audio().unwrap());
        assert_eq!(v.samples.len(), 450);
        let want: usize = files.iter().map(|f| mp4index::read(f).unwrap().audio().unwrap().samples.len()).sum();
        assert_eq!(a.samples.len(), want);
        for w in v.samples.windows(2) {
            assert_eq!(w[0].dts + w[0].dur as i64, w[1].dts);
        }
        let vend = v.hns(v.samples.last().map(|s| s.pts + s.dur as i64).unwrap_or(0));
        let aend = a.hns(a.samples.last().map(|s| s.pts + s.dur as i64).unwrap_or(0));
        // Chunks ran 5.000 s of video and 5.013 s of audio; each began after the longer.
        assert!((vend as f64 / 1e7 - 15.0).abs() < 0.1, "video {}", vend as f64 / 1e7);
        assert!((aend - vend).abs() < 400_000, "audio ends {} from video", (aend - vend) as f64 / 1e7);
        // The bytes are the chunks' own: each sample reads back identically.
        let src = std::fs::read(&files[2]).unwrap();
        let src_idx = mp4index::read(&files[2]).unwrap();
        let merged = std::fs::read(&out).unwrap();
        let (m, s) = (v.samples[449], src_idx.video().unwrap().samples[149]);
        assert_eq!(merged[m.offset as usize..][..m.size as usize], src[s.offset as usize..][..s.size as usize]);
        assert_eq!(m.key, s.key);
        // Faststart: the moov comes before the mdat.
        let moov = merged.windows(4).position(|w| w == b"moov").unwrap();
        let mdat = merged.windows(4).position(|w| w == b"mdat").unwrap();
        assert!(moov < mdat);
        // And it plays: decodes to all 450 frames, 30 fps throughout.
        let mut r = crate::video::VideoReader::open(&out).unwrap();
        let mut times = Vec::new();
        r.sample(0, i64::MAX, 1, &mut |t, _| {
            times.push(t);
            Ok(true)
        })
        .unwrap();
        assert_eq!(times.len(), 450);
        // Each chunk starts after the longer of its predecessor's tracks (as
        // upstream), so the two joins may hold the audio's overhang: a pause
        // under 80 ms, nowhere else.
        let odd: Vec<i64> = times.windows(2).map(|w| w[1] - w[0]).filter(|d| !(32..=35).contains(d)).collect();
        assert!(odd.len() <= 2 && odd.iter().all(|d| *d < 80), "uneven frames {odd:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cancelling_leaves_no_file() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("merge-cancel");
        let f = d.join("c.mp4");
        testmedia::write(&f, &Spec::default()).unwrap();
        let out = d.join("o.mp4");
        let err = merge_chunks(std::slice::from_ref(&f), &out, &mut |_| {}, &|| true).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
        assert!(!out.exists() && !out.with_extension("mp4.part").exists());
        assert!(merge_chunks(&[], &out, &mut |_| {}, &|| false).is_err());
        // A chunk of another size can't be joined.
        let g = d.join("g.mp4");
        testmedia::write(&g, &Spec { width: 160, height: 120, ..Spec::default() }).unwrap();
        assert!(merge_chunks(&[f, g], &out, &mut |_| {}, &|| false).is_err());
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn chunks_differ_in_their_measured_bitrate_only() {
        let desc = |sps: u8, avg: u32| [b"avc1....avcC".as_slice(), &[sps, 1, 2], b"btrt", &0u32.to_be_bytes(), &0u32.to_be_bytes(), &avg.to_be_bytes(), b"pasp"].concat();
        assert!(same_format(&desc(7, 100), &desc(7, 99_999)));
        assert!(!same_format(&desc(7, 100), &desc(8, 100)));
        assert!(!same_format(&desc(7, 100), &desc(7, 100)[..20]));
        assert!(same_format(b"no bitrate box", b"no bitrate box"));
    }

    #[test]
    fn aac_chunks_differ_in_their_esds_bitrates_only() {
        let a = hex("0000004e6d703461000000000000000100000000000000000002001000000000bb8000000000002a6573647300000000031c0002000414401500000000038c3400027eb90505119056e500060102");
        let b = hex("0000004e6d703461000000000000000100000000000000000002001000000000bb8000000000002a6573647300000000031c000200041440150000000003e58f000285b80505119056e500060102");
        assert_ne!(a, b);
        assert!(same_format(&a, &b));
        // Another sample rate or channel layout in the AudioSpecificConfig.
        let mut c = b.clone();
        let i = c.windows(2).position(|w| w == [0x11, 0x90]).unwrap();
        c[i] = 0x12;
        assert!(!same_format(&a, &c));
        // A cut-off esds falls back to the exact comparison.
        assert!(!same_format(&a[..72], &b[..72]));
        assert!(same_format(&a[..72], &a[..72]));
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // ------------------------------------------------------------ clips

    /// Start of the first test chunk, as epoch ms (any value will do).
    const T0: i64 = 1_700_000_000_000;

    fn spans(picked: &[(usize, Index)]) -> Vec<(usize, usize, usize)> {
        picked.iter().map(|(i, x)| (*i, x.video().map_or(0, |v| v.samples.len()), x.audio().map_or(0, |a| a.samples.len()))).collect()
    }

    #[test]
    fn a_clip_starts_at_the_keyframe_before_its_start_and_ends_at_the_press() {
        // Two 3 s chunks, back to back, keyframes every second.
        let (a, b) = (chunk(0, 90, 0), chunk(0, 90, 0));
        let starts = [T0, T0 + 3000];
        // 4 s ending 5.5 s in: wanted from 1.5 s, so it starts at the 1 s keyframe.
        let (picked, span) = select(&[a, b], &starts, T0 + 1500, T0 + 5500).unwrap();
        assert_eq!(span.start_ms, T0 + 1000);
        assert_eq!(span.end_ms, T0 + 5500);
        // Chunk 1: frames 30..90. Chunk 2: the frames shown before 2.5 s in (75 of them).
        assert_eq!(spans(&picked).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), vec![(0, 60), (1, 75)]);
        let v = picked[0].1.video().unwrap();
        assert!(v.samples[0].key);
        assert_eq!(v.samples[0].pts, 30_000);
        // The last picture is the last one before the press, within a frame of it.
        let last = picked[1].1.video().unwrap().samples.last().unwrap();
        let shown = T0 + 3000 + v.hns(last.pts) / 10_000;
        assert!((T0 + 5500 - shown) <= 34 && shown < T0 + 5500, "{shown}");
        // Sound covers the same span: no sample from before the first picture or after the end.
        let a0 = picked[0].1.audio().unwrap();
        assert!(a0.hns(a0.samples[0].pts) / 10_000 >= 1000);
        let a1 = picked[1].1.audio().unwrap();
        assert!(a1.hns(a1.samples.last().unwrap().pts) / 10_000 < 2500);
    }

    #[test]
    fn a_clip_stays_in_one_chunk_when_it_fits() {
        let (a, b) = (chunk(0, 90, 0), chunk(0, 90, 0));
        let starts = [T0, T0 + 3000];
        let (picked, span) = select(&[a, b], &starts, T0 + 3500, T0 + 5000).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0, 1);
        // The keyframe at 3 s (the chunk's first picture).
        assert_eq!(span.start_ms, T0 + 3000);
    }

    #[test]
    fn a_clip_wanting_more_than_there_is_starts_at_the_first_keyframe() {
        let (picked, span) = select(&[chunk(0, 90, 0)], &[T0], T0 - 20_000, T0 + 2000).unwrap();
        assert_eq!(span.start_ms, T0);
        assert_eq!(spans(&picked)[0].1, 60);
    }

    #[test]
    fn a_press_after_the_footage_ends_takes_what_there_is() {
        // The chunk still being written: its index holds only 1.5 s.
        let live = chunk(0, 45, 0);
        let (picked, span) = select(&[chunk(0, 90, 0), live], &[T0, T0 + 3000], T0 + 2000, T0 + 9000).unwrap();
        // Everything from the 2 s keyframe to the live chunk's last picture.
        assert_eq!(spans(&picked).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), vec![(0, 30), (1, 45)]);
        assert!(span.end_ms <= T0 + 3000 + 1500 + 1 && span.end_ms > T0 + 3000 + 1450, "{span:?}");
    }

    #[test]
    fn nothing_before_the_press_is_an_error() {
        assert!(select(&[chunk(0, 90, 0)], &[T0], T0 - 5000, T0 - 100).is_err());
        assert!(select(&[], &[], 0, 1000).is_err());
    }

    #[test]
    fn a_real_clip_spans_chunks_and_plays() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("clip-cut");
        let files = [d.join("a.mp4"), d.join("b.mp4")];
        for (i, f) in files.iter().enumerate() {
            testmedia::write(f, &Spec { fill: Box::new(move |n| ((30 + i as u32 * 60 + n % 40) as u8, 128)), ..Spec::default() }).unwrap();
        }
        let sources = [ClipSource { path: files[0].clone(), start_ms: T0 }, ClipSource { path: files[1].clone(), start_ms: T0 + 5000 }];
        let out = d.join("clip.mp4");
        // 3.5 s ending 2.5 s into the second chunk; wanted from 4 s, a keyframe.
        let span = cut_chunks(&sources, T0 + 4000, T0 + 7500, &out).unwrap();
        assert_eq!(span.start_ms, T0 + 4000);
        assert!(span.end_ms <= T0 + 7500 && span.end_ms > T0 + 7450, "{span:?}");
        assert!(!out.with_extension("mp4.part").exists());
        let idx = mp4index::read(&out).unwrap();
        let (v, a) = (idx.video().unwrap(), idx.audio().expect("sound is kept"));
        assert!(v.samples[0].key);
        assert_eq!(v.samples.len(), 30 + 75);
        let dur = idx.duration_ms().unwrap();
        assert!((3400..=3650).contains(&dur), "{dur} ms");
        let a_ms = a.hns(a.samples.iter().map(|s| s.dur as i64).sum()) / 10_000;
        assert!((a_ms - 3500).abs() < 120, "sound {a_ms} ms");
        // The bytes are the chunks' own: the first picture is chunk 1's frame 120.
        let src = std::fs::read(&files[0]).unwrap();
        let s0 = mp4index::read(&files[0]).unwrap().video().unwrap().samples[120];
        let merged = std::fs::read(&out).unwrap();
        let m = v.samples[0];
        assert_eq!(merged[m.offset as usize..][..m.size as usize], src[s0.offset as usize..][..s0.size as usize]);
        // It decodes from its first picture to its last.
        let mut r = crate::video::VideoReader::open(&out).unwrap();
        let mut frames = 0;
        r.sample(0, i64::MAX, 1, &mut |_, _| {
            frames += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(frames, 105);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_clip_cut_while_the_index_is_being_rewritten_still_works() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("clip-torn");
        let (a, b) = (d.join("a.mp4"), d.join("b.mp4"));
        for f in [&a, &b] {
            testmedia::write(f, &Spec::default()).unwrap();
        }
        let sources = [ClipSource { path: a, start_ms: T0 }, ClipSource { path: b.clone(), start_ms: T0 + 5000 }];
        let good = std::fs::read(&b).unwrap();
        let want = cut_chunks(&sources, T0 + 4000, T0 + 7500, &d.join("want.mp4")).unwrap();
        // The newest chunk's moov is half-overwritten for the first 60 ms, as
        // when the muxer is mid-rewrite, then whole again.
        let moov = good.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let mut torn = good.clone();
        torn[moov + 40..moov + 400].fill(0xAB);
        std::fs::write(&b, &torn).unwrap();
        let fixer = std::thread::spawn({
            let (b, good) = (b.clone(), good.clone());
            move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                std::fs::write(b, good).unwrap();
            }
        });
        let out = d.join("clip.mp4");
        let got = cut_chunks(&sources, T0 + 4000, T0 + 7500, &out).unwrap();
        fixer.join().unwrap();
        assert_eq!(got, want);
        assert_eq!(mp4index::read(&out).unwrap().video().unwrap().samples.len(), mp4index::read(&d.join("want.mp4")).unwrap().video().unwrap().samples.len());
        let _ = std::fs::remove_dir_all(&d);
    }
}
