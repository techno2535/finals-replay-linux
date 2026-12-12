//! An MP4's structure, for diagnosing footage that won't play: whether the
//! H.264 setup headers a decoder needs (SPS/PPS in the avcC box) are there,
//! how frames are packed and how big they are. Normal-sized frames with
//! missing headers point at the container; tiny identical frames at blank
//! input to the encoder.
//!
//! It also reads the parameter sets and the first slices' headers, and checks
//! that the slices fit the parameter sets a decoder would use (issue #2: an
//! AMD encoder's footage had SPS/PPS in avcC, normal frames, and still nothing
//! decoded). When they don't, but parameter sets carried in the frames
//! themselves (or reported by the encoder) do fit, the avcC can be rewritten
//! with those.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::Serialize;

/// Frames read from the start of the video track for the slice checks.
const FRAMES: usize = 4;
/// Bytes kept of each slice NAL unit: plenty for its header.
const SLICE_KEEP: usize = 96;

#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct Mp4Info {
    pub codec: Option<String>,
    pub width: u16,
    pub height: u16,
    pub profile: Option<u8>,
    pub level: Option<u8>,
    /// SPS / PPS stored in the avcC box (both needed to decode anything).
    pub sps: usize,
    pub pps: usize,
    /// Bytes before each NAL unit in a sample (avcC lengthSizeMinusOne + 1).
    pub nal_length_size: Option<u8>,
    pub samples: usize,
    pub sample_min: u32,
    pub sample_max: u32,
    pub sample_avg: u32,
    /// NAL unit types in the first frame (7 SPS, 8 PPS, 5 IDR, 1 slice, 9 AUD, 6 SEI, 12 filler).
    pub first_nals: Vec<u8>,
    /// The first frame starts with an Annex B start code instead of a length.
    pub first_annexb: bool,
    /// What doesn't fit between the parameter sets and the first slices.
    pub param_problems: Vec<String>,
    pub error: Option<String>,
    /// The avcC's parameter set NAL units (header byte included).
    #[serde(skip)]
    pub avcc_sps: Vec<Vec<u8>>,
    #[serde(skip)]
    pub avcc_pps: Vec<Vec<u8>>,
    /// NAL units of the first few frames; slices cut to their first bytes.
    #[serde(skip)]
    pub frames: Vec<Vec<Vec<u8>>>,
}

impl Mp4Info {
    pub fn summary(&self) -> String {
        if let Some(e) = &self.error {
            return format!("unreadable MP4: {e}");
        }
        let params = if self.param_problems.is_empty() {
            String::new()
        } else {
            let shown: Vec<&str> = self.param_problems.iter().take(4).map(String::as_str).collect();
            format!("; parameter sets don't fit the frames: {}", shown.join("; "))
        };
        format!(
            "{} {}x{} profile {} level {}, avcC {} SPS {} PPS, {}-byte NAL lengths; {} frames {}..{} bytes (avg {}); first frame NALs {:?}{}{}",
            self.codec.as_deref().unwrap_or("?"),
            self.width,
            self.height,
            self.profile.map(|p| p.to_string()).unwrap_or("?".into()),
            self.level.map(|p| p.to_string()).unwrap_or("?".into()),
            self.sps,
            self.pps,
            self.nal_length_size.map(|n| n.to_string()).unwrap_or("?".into()),
            self.samples,
            self.sample_min,
            self.sample_max,
            self.sample_avg,
            self.first_nals,
            if self.first_annexb { " (Annex B start code)" } else { "" },
            params
        )
    }
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    b.get(i..i + 2).map(|x| u16::from_be_bytes([x[0], x[1]]))
}
fn be32(b: &[u8], i: usize) -> Option<u32> {
    b.get(i..i + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}
fn be64(b: &[u8], i: usize) -> Option<u64> {
    b.get(i..i + 8).map(|x| u64::from_be_bytes(x.try_into().unwrap()))
}

/// A box inside a buffer: type, where its header starts, where its body starts, where it ends.
#[derive(Clone, Copy)]
struct Span {
    kind: [u8; 4],
    start: usize,
    body: usize,
    end: usize,
}

fn spans(b: &[u8]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let size = be32(b, i).unwrap_or(0) as u64;
        let kind: [u8; 4] = b[i + 4..i + 8].try_into().unwrap();
        let (head, size) = match size {
            1 => (16usize, be64(b, i + 8).unwrap_or(0)),
            0 => (8, (b.len() - i) as u64),
            s => (8, s),
        };
        if size < head as u64 || i as u64 + size > b.len() as u64 {
            break;
        }
        out.push(Span { kind, start: i, body: i + head, end: i + size as usize });
        i += size as usize;
    }
    out
}

/// The boxes directly inside `b`: (type, body).
fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    spans(b).into_iter().map(|s| (s.kind, &b[s.body..s.end])).collect()
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(b).into_iter().find(|(k, _)| k == kind).map(|(_, v)| v)
}

/// Fills in the avcC fields from its body.
pub fn parse_avcc(b: &[u8], info: &mut Mp4Info) {
    info.profile = b.get(1).copied();
    info.level = b.get(3).copied();
    info.nal_length_size = b.get(4).map(|x| (x & 3) + 1);
    let mut i = 5;
    let n_sps = b.get(i).map(|x| (x & 0x1f) as usize).unwrap_or(0);
    i += 1;
    for _ in 0..n_sps {
        let Some(l) = be16(b, i) else { return };
        if i + 2 + l as usize > b.len() {
            return;
        }
        info.avcc_sps.push(b[i + 2..i + 2 + l as usize].to_vec());
        i += 2 + l as usize;
        info.sps += 1;
    }
    let n_pps = b.get(i).copied().unwrap_or(0) as usize;
    i += 1;
    for _ in 0..n_pps {
        let Some(l) = be16(b, i) else { return };
        if i + 2 + l as usize > b.len() {
            return;
        }
        info.avcc_pps.push(b[i + 2..i + 2 + l as usize].to_vec());
        i += 2 + l as usize;
        info.pps += 1;
    }
}

/// An avcC body holding `sps` and `pps` (NAL units with their header byte).
pub fn build_avcc(sps: &[Vec<u8>], pps: &[Vec<u8>], nal_length_size: u8) -> Option<Vec<u8>> {
    let first = sps.first()?;
    if first.len() < 4 || pps.is_empty() || sps.len() > 31 || pps.len() > 255 {
        return None;
    }
    let mut b = vec![1, first[1], first[2], first[3], 0xfc | (nal_length_size.clamp(1, 4) - 1), 0xe0 | sps.len() as u8];
    for s in sps {
        b.extend_from_slice(&u16::try_from(s.len()).ok()?.to_be_bytes());
        b.extend_from_slice(s);
    }
    b.push(pps.len() as u8);
    for p in pps {
        b.extend_from_slice(&u16::try_from(p.len()).ok()?.to_be_bytes());
        b.extend_from_slice(p);
    }
    // High profiles carry their chroma format and bit depths too.
    if let Some(s) = parse_sps(first).ok().filter(|s| has_chroma_info(s.profile_idc)) {
        b.push(0xfc | s.chroma_format_idc as u8);
        b.push(0xf8 | (s.bit_depth_luma - 8) as u8);
        b.push(0xf8 | (s.bit_depth_chroma - 8) as u8);
        b.push(0);
    }
    Some(b)
}

/// Reads the video track out of a `moov` body. Returns the first frames'
/// file offsets and sizes.
pub fn parse_moov(moov: &[u8], info: &mut Mp4Info) -> Option<Vec<(u64, u32)>> {
    parse_moov_n(moov, info, FRAMES)
}

fn parse_moov_n(moov: &[u8], info: &mut Mp4Info, n: usize) -> Option<Vec<(u64, u32)>> {
    for (k, trak) in boxes(moov) {
        if &k != b"trak" {
            continue;
        }
        let Some(mdia) = child(trak, b"mdia") else { continue };
        if child(mdia, b"hdlr").and_then(|h| h.get(8..12)) != Some(b"vide") {
            continue;
        }
        let stbl = child(mdia, b"minf").and_then(|m| child(m, b"stbl"))?;
        if let Some(stsd) = child(stbl, b"stsd") {
            // Full box (4) + entry count (4), then the first sample entry.
            if let Some((kind, entry)) = boxes(stsd.get(8..)?).into_iter().next() {
                info.codec = Some(String::from_utf8_lossy(&kind).into_owned());
                info.width = be16(entry, 24).unwrap_or(0);
                info.height = be16(entry, 26).unwrap_or(0);
                // A visual sample entry's fields take 78 bytes; boxes follow.
                if let Some(avcc) = entry.get(78..).and_then(|e| child(e, b"avcC")) {
                    parse_avcc(avcc, info);
                }
            }
        }
        let mut sizes: Vec<u32> = Vec::new();
        if let Some(stsz) = child(stbl, b"stsz") {
            let fixed = be32(stsz, 4).unwrap_or(0);
            let n = be32(stsz, 8).unwrap_or(0) as usize;
            sizes = if fixed != 0 { vec![fixed; n] } else { (0..n).filter_map(|i| be32(stsz, 12 + i * 4)).collect() };
        }
        info.samples = sizes.len();
        if !sizes.is_empty() {
            info.sample_min = *sizes.iter().min().unwrap();
            info.sample_max = *sizes.iter().max().unwrap();
            info.sample_avg = (sizes.iter().map(|&s| s as u64).sum::<u64>() / sizes.len() as u64) as u32;
        }
        let chunks: Vec<u64> = if let Some(stco) = child(stbl, b"stco") {
            (0..be32(stco, 4).unwrap_or(0) as usize).filter_map(|i| be32(stco, 8 + i * 4).map(|o| o as u64)).collect()
        } else if let Some(co64) = child(stbl, b"co64") {
            (0..be32(co64, 4).unwrap_or(0) as usize).filter_map(|i| be64(co64, 8 + i * 8)).collect()
        } else {
            Vec::new()
        };
        let stsc: Vec<(u32, u32)> = child(stbl, b"stsc")
            .map(|s| (0..be32(s, 4).unwrap_or(0) as usize).filter_map(|i| be32(s, 8 + i * 12).zip(be32(s, 12 + i * 12))).collect())
            .unwrap_or_default();
        return Some(sample_locations(&sizes, &chunks, &stsc, n));
    }
    None
}

/// File offset and size of the first `n` samples, from the sample sizes, the
/// chunk offsets and the sample-to-chunk table ((first chunk, samples per chunk)).
pub fn sample_locations(sizes: &[u32], chunks: &[u64], stsc: &[(u32, u32)], n: usize) -> Vec<(u64, u32)> {
    let mut out = Vec::new();
    let mut s = 0usize;
    for (ci, &off) in chunks.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        let per = stsc.iter().rev().find(|(first, _)| *first <= chunk_no).map(|e| e.1).unwrap_or(1);
        let mut o = off;
        for _ in 0..per {
            if out.len() >= n || s >= sizes.len() {
                return out;
            }
            out.push((o, sizes[s]));
            o += sizes[s] as u64;
            s += 1;
        }
    }
    out
}

/// The NAL units in a frame, read with `len_size`-byte lengths.
pub fn nal_units(frame: &[u8], len_size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + len_size < frame.len() && out.len() < 32 {
        let l = frame[i..i + len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        if l == 0 || i + len_size + l > frame.len() {
            break;
        }
        out.push(&frame[i + len_size..i + len_size + l]);
        i += len_size + l;
    }
    out
}

/// NAL unit types in a frame, read with `len_size`-byte lengths.
pub fn nal_types(frame: &[u8], len_size: usize) -> Vec<u8> {
    nal_units(frame, len_size).iter().map(|n| n[0] & 0x1f).collect()
}

/// The NAL units in an Annex B stream (start-code delimited), such as the
/// sequence header an encoder reports.
pub fn annexb_units(b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map(|&n| n - 3).unwrap_or(b.len());
        // Trailing zeros belong to the next start code (00 00 00 01).
        while e > s && b[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&b[s..e]);
        }
    }
    out
}

pub fn inspect(path: &Path) -> Mp4Info {
    let mut info = Mp4Info::default();
    if let Err(e) = inspect_into(path, &mut info) {
        info.error = Some(e);
    }
    if info.error.is_none() && info.codec.as_deref().is_some_and(|c| c.starts_with("avc")) {
        info.param_problems = check_params(&info, &[], &[]).problems;
    }
    info
}

/// The top-level boxes of a file: (type, offset, size).
fn top_boxes(f: &mut std::fs::File) -> Result<Vec<([u8; 4], u64, u64)>, String> {
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut out = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).map_err(|e| e.to_string())?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        if size == 1 {
            f.read_exact(&mut h[8..16]).map_err(|e| e.to_string())?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
        } else if size == 0 {
            size = len - pos;
        }
        if size < 8 || pos + size > len {
            return Err(format!("bad box at {pos}"));
        }
        out.push((h[4..8].try_into().unwrap(), pos, size));
        pos += size;
    }
    Ok(out)
}

/// Reads the `moov` box: its offset in the file and its body.
fn read_moov(f: &mut std::fs::File) -> Result<(u64, u64, Vec<u8>), String> {
    let tops = top_boxes(f)?;
    let &(_, pos, size) = tops.iter().find(|(k, _, _)| k == b"moov").ok_or("no moov box (the file wasn't finished)")?;
    if size > 64 << 20 {
        return Err("moov box too large".into());
    }
    f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
    let mut b = vec![0u8; size as usize];
    f.read_exact(&mut b).map_err(|e| e.to_string())?;
    let head = if be32(&b, 0) == Some(1) { 16 } else { 8 };
    Ok((pos, size, b.split_off(head)))
}

/// Every video frame of a file, whole (for tests that rewrite streams).
#[cfg(all(test, windows))]
pub(crate) fn raw_frames(path: &Path) -> Vec<Vec<u8>> {
    let mut f = std::fs::File::open(path).unwrap();
    let (_, _, moov) = read_moov(&mut f).unwrap();
    let locs = parse_moov_n(&moov, &mut Mp4Info::default(), usize::MAX).unwrap();
    locs.iter()
        .map(|&(off, size)| {
            let mut b = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(off)).unwrap();
            f.read_exact(&mut b).unwrap();
            b
        })
        .collect()
}

fn inspect_into(path: &Path, info: &mut Mp4Info) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let (_, _, moov) = read_moov(&mut f)?;
    let Some(locs) = parse_moov(&moov, info) else {
        return Err("no video track".into());
    };
    let len_size = info.nal_length_size.unwrap_or(4) as usize;
    for (k, &(off, size)) in locs.iter().enumerate() {
        let mut frame = vec![0u8; size.min(4 << 20) as usize];
        f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        f.read_exact(&mut frame).map_err(|e| e.to_string())?;
        if k == 0 {
            info.first_annexb = frame.starts_with(&[0, 0, 0, 1]) || frame.starts_with(&[0, 0, 1]);
            info.first_nals = nal_types(&frame, len_size);
        }
        let units = nal_units(&frame, len_size)
            .into_iter()
            .map(|u| if matches!(u[0] & 0x1f, 1 | 5) { u[..u.len().min(SLICE_KEEP)].to_vec() } else { u.to_vec() })
            .collect();
        info.frames.push(units);
    }
    Ok(())
}

// ---------------------------------------------------------------- H.264 bitstream

/// A NAL unit's bytes with the emulation-prevention bytes (00 00 03 → 00 00) taken out.
pub fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Reads bits, Exp-Golomb codes included, from an RBSP.
pub struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }
    pub fn u(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.b.get(self.pos / 8).ok_or("ran out of bits")?;
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u64;
            self.pos += 1;
        }
        Ok(v as u32)
    }
    pub fn flag(&mut self) -> Result<bool, String> {
        Ok(self.u(1)? == 1)
    }
    /// ue(v)
    pub fn ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err("bad Exp-Golomb code".into());
            }
        }
        Ok(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }
    /// se(v)
    pub fn se(&mut self) -> Result<i32, String> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { (-(k / 2)) as i32 })
    }
    /// Index of the RBSP stop bit (the last 1 bit), if any.
    fn stop_bit(&self) -> Option<usize> {
        let i = self.b.iter().rposition(|&x| x != 0)?;
        Some(i * 8 + 7 - self.b[i].trailing_zeros() as usize)
    }
    /// more_rbsp_data(): syntax remains before the stop bit.
    pub fn more_data(&self) -> bool {
        self.stop_bit().is_some_and(|s| self.pos < s)
    }
    /// The reader stands exactly on the stop bit: everything parsed fit.
    pub fn at_stop_bit(&self) -> bool {
        self.stop_bit() == Some(self.pos)
    }
}

/// Ends the error for syntax this reader doesn't follow (not a stream fault).
const UNSUPPORTED: &str = "not supported";

fn has_chroma_info(profile: u8) -> bool {
    matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135)
}

fn skip_scaling_list(r: &mut Bits, size: usize) -> Result<(), String> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraints: u8,
    pub level_idc: u8,
    pub id: u32,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub num_ref_frames: u32,
    pub gaps_allowed: bool,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub frame_mbs_only: bool,
    pub direct_8x8: bool,
    pub width: u32,
    pub height: u32,
    pub vui: bool,
    /// num_units_in_tick, time_scale
    pub timing: Option<(u32, u32)>,
    pub hrd: bool,
    pub max_num_reorder: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
    /// Everything parsed and the reader ended on the stop bit.
    pub clean: bool,
}

impl Sps {
    pub fn mbs(&self) -> u32 {
        self.width_mbs * self.height_map_units * if self.frame_mbs_only { 1 } else { 2 }
    }
    pub fn summary(&self) -> String {
        let poc = match self.poc_type {
            0 => format!("POC type 0 ({}-bit lsb)", self.log2_max_poc_lsb),
            t => format!("POC type {t}"),
        };
        let mut s = format!(
            "id {} profile {} constraints {:02x} level {} chroma {} {}-bit, {}x{}, frame_num {}-bit, {poc}, {} ref frames{}, frame_mbs_only {}, direct_8x8 {}",
            self.id,
            self.profile_idc,
            self.constraints,
            self.level_idc,
            self.chroma_format_idc,
            self.bit_depth_luma,
            self.width,
            self.height,
            self.log2_max_frame_num,
            self.num_ref_frames,
            if self.gaps_allowed { " (gaps allowed)" } else { "" },
            self.frame_mbs_only as u8,
            self.direct_8x8 as u8
        );
        if self.vui {
            s += ", VUI";
            if let Some((n, t)) = self.timing {
                s += &format!(" timing {n}/{t}");
            }
            if self.hrd {
                s += " HRD";
            }
            if let (Some(r), Some(d)) = (self.max_num_reorder, self.max_dec_frame_buffering) {
                s += &format!(" reorder {r} dpb {d}");
            }
        }
        if !self.clean {
            s += ", trailing bits wrong";
        }
        s
    }
}

fn skip_hrd(r: &mut Bits) -> Result<(), String> {
    let cpb = r.ue()? + 1;
    if cpb > 32 {
        return Err("bad HRD".into());
    }
    r.u(8)?;
    for _ in 0..cpb {
        r.ue()?;
        r.ue()?;
        r.u(1)?;
    }
    r.u(20)?;
    Ok(())
}

/// Parses an SPS NAL unit (header byte included).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, String> {
    if nal.first().map(|h| h & 0x1f) != Some(7) {
        return Err("not an SPS".into());
    }
    let data = rbsp(&nal[1..]);
    let r = &mut Bits::new(&data);
    let mut s = Sps { profile_idc: r.u(8)? as u8, constraints: r.u(8)? as u8, level_idc: r.u(8)? as u8, id: r.ue()?, chroma_format_idc: 1, bit_depth_luma: 8, bit_depth_chroma: 8, ..Default::default() };
    if s.id > 31 {
        return Err(format!("SPS id {} out of range", s.id));
    }
    let mut separate_planes = false;
    if has_chroma_info(s.profile_idc) {
        s.chroma_format_idc = r.ue()?;
        if s.chroma_format_idc > 3 {
            return Err("bad chroma format".into());
        }
        if s.chroma_format_idc == 3 {
            separate_planes = r.flag()?;
        }
        s.bit_depth_luma = r.ue()? + 8;
        s.bit_depth_chroma = r.ue()? + 8;
        if s.bit_depth_luma > 14 || s.bit_depth_chroma > 14 {
            return Err("bad bit depth".into());
        }
        r.u(1)?;
        if r.flag()? {
            for i in 0..if s.chroma_format_idc == 3 { 12 } else { 8 } {
                if r.flag()? {
                    skip_scaling_list(r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    s.log2_max_frame_num = r.ue()? + 4;
    s.poc_type = r.ue()?;
    match s.poc_type {
        0 => s.log2_max_poc_lsb = r.ue()? + 4,
        1 => {
            s.delta_pic_order_always_zero = r.flag()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()?.min(255) {
                r.se()?;
            }
        }
        2 => {}
        t => return Err(format!("bad POC type {t}")),
    }
    if s.log2_max_frame_num > 16 || s.log2_max_poc_lsb > 16 {
        return Err("bad frame_num / POC size".into());
    }
    s.num_ref_frames = r.ue()?;
    s.gaps_allowed = r.flag()?;
    s.width_mbs = r.ue()? + 1;
    s.height_map_units = r.ue()? + 1;
    s.frame_mbs_only = r.flag()?;
    if !s.frame_mbs_only {
        r.u(1)?;
    }
    s.direct_8x8 = r.flag()?;
    let mut crop = [0u32; 4];
    if r.flag()? {
        for c in &mut crop {
            *c = r.ue()?;
        }
    }
    let chroma = if separate_planes { 0 } else { s.chroma_format_idc };
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (cx, cy) = if chroma == 0 { (1, 2 - s.frame_mbs_only as u32) } else { (sub_w, sub_h * (2 - s.frame_mbs_only as u32)) };
    s.width = (s.width_mbs * 16).saturating_sub(cx * (crop[0] + crop[1]));
    s.height = ((2 - s.frame_mbs_only as u32) * s.height_map_units * 16).saturating_sub(cy * (crop[2] + crop[3]));
    s.vui = r.flag()?;
    if s.vui {
        if r.flag()? && r.u(8)? == 255 {
            r.u(32)?;
        }
        if r.flag()? {
            r.u(1)?;
        }
        if r.flag()? {
            r.u(4)?;
            if r.flag()? {
                r.u(24)?;
            }
        }
        if r.flag()? {
            r.ue()?;
            r.ue()?;
        }
        if r.flag()? {
            s.timing = Some((r.u(32)?, r.u(32)?));
            r.u(1)?;
        }
        let nal_hrd = r.flag()?;
        if nal_hrd {
            skip_hrd(r)?;
        }
        let vcl_hrd = r.flag()?;
        if vcl_hrd {
            skip_hrd(r)?;
        }
        s.hrd = nal_hrd || vcl_hrd;
        if s.hrd {
            r.u(1)?;
        }
        r.u(1)?;
        if r.flag()? {
            r.u(1)?;
            r.ue()?;
            r.ue()?;
            r.ue()?;
            r.ue()?;
            s.max_num_reorder = Some(r.ue()?);
            s.max_dec_frame_buffering = Some(r.ue()?);
        }
    }
    s.clean = r.at_stop_bit();
    Ok(s)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub bottom_field_pic_order: bool,
    pub slice_groups: u32,
    pub ref_idx_l0: u32,
    pub ref_idx_l1: u32,
    pub weighted_pred: bool,
    pub weighted_bipred: u32,
    pub init_qp: i32,
    pub deblocking_control: bool,
    pub constrained_intra: bool,
    pub redundant_pic_cnt: bool,
    pub transform_8x8: bool,
    pub clean: bool,
}

impl Pps {
    pub fn summary(&self) -> String {
        format!(
            "id {} sps {} {}, init QP {}, refs {}/{}, weighted {}/{}, deblocking control {}, constrained intra {}, redundant_pic_cnt {}, 8x8 transform {}{}",
            self.id,
            self.sps_id,
            if self.cabac { "CABAC" } else { "CAVLC" },
            self.init_qp,
            self.ref_idx_l0,
            self.ref_idx_l1,
            self.weighted_pred as u8,
            self.weighted_bipred,
            self.deblocking_control as u8,
            self.constrained_intra as u8,
            self.redundant_pic_cnt as u8,
            self.transform_8x8 as u8,
            if self.clean { "" } else { ", trailing bits wrong" }
        )
    }
}

/// Parses a PPS NAL unit; `sps` gives the chroma format for its scaling lists.
pub fn parse_pps(nal: &[u8], sps: &[Sps]) -> Result<Pps, String> {
    if nal.first().map(|h| h & 0x1f) != Some(8) {
        return Err("not a PPS".into());
    }
    let data = rbsp(&nal[1..]);
    let r = &mut Bits::new(&data);
    let mut p = Pps { id: r.ue()?, sps_id: r.ue()?, ..Default::default() };
    if p.id > 255 || p.sps_id > 31 {
        return Err("PPS id out of range".into());
    }
    p.cabac = r.flag()?;
    p.bottom_field_pic_order = r.flag()?;
    p.slice_groups = r.ue()? + 1;
    if p.slice_groups > 1 {
        // Slice groups (Baseline FMO): not produced by any capture encoder.
        return Err(format!("slice groups {UNSUPPORTED}"));
    }
    p.ref_idx_l0 = r.ue()? + 1;
    p.ref_idx_l1 = r.ue()? + 1;
    p.weighted_pred = r.flag()?;
    p.weighted_bipred = r.u(2)?;
    p.init_qp = 26 + r.se()?;
    r.se()?;
    r.se()?;
    p.deblocking_control = r.flag()?;
    p.constrained_intra = r.flag()?;
    p.redundant_pic_cnt = r.flag()?;
    if r.more_data() {
        p.transform_8x8 = r.flag()?;
        if r.flag()? {
            let chroma = sps.iter().find(|s| s.id == p.sps_id).map(|s| s.chroma_format_idc).unwrap_or(1);
            let n = 6 + if p.transform_8x8 { if chroma == 3 { 6 } else { 2 } } else { 0 };
            for i in 0..n {
                if r.flag()? {
                    skip_scaling_list(r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
        r.se()?;
    }
    p.clean = r.at_stop_bit();
    Ok(p)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SliceHeader {
    pub nal_type: u8,
    pub ref_idc: u8,
    pub first_mb: u32,
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub idr_pic_id: Option<u32>,
    pub poc_lsb: Option<u32>,
    pub qp: i32,
    /// With CABAC, slice data starts byte-aligned after one bits; whether
    /// they were all ones (a strong sign the header was read right).
    pub cabac_aligned: Option<bool>,
}

impl SliceHeader {
    pub fn summary(&self) -> String {
        let t = ["P", "B", "I", "SP", "SI"].get(self.slice_type as usize % 5).copied().unwrap_or("?");
        let mut s = format!("NAL {} ref {} {t} mb {} pps {} frame_num {}", self.nal_type, self.ref_idc, self.first_mb, self.pps_id, self.frame_num);
        if let Some(i) = self.idr_pic_id {
            s += &format!(" idr_id {i}");
        }
        if let Some(p) = self.poc_lsb {
            s += &format!(" poc {p}");
        }
        s += &format!(" qp {}", self.qp);
        if self.cabac_aligned == Some(false) {
            s += ", CABAC alignment bits wrong";
        }
        s
    }
}

/// Parses a slice header (NAL 1 or 5, header byte included) to its end,
/// against the parameter sets in force. Ok means it parsed, not that it fits.
pub fn parse_slice(nal: &[u8], sps: &[Sps], pps: &[Pps]) -> Result<SliceHeader, String> {
    let nal_type = nal.first().map(|h| h & 0x1f).unwrap_or(0);
    if !matches!(nal_type, 1 | 5) {
        return Err("not a slice".into());
    }
    let data = rbsp(&nal[1..]);
    let r = &mut Bits::new(&data);
    let mut h = SliceHeader { nal_type, ref_idc: (nal[0] >> 5) & 3, first_mb: r.ue()?, slice_type: r.ue()?, pps_id: r.ue()?, ..Default::default() };
    if h.slice_type > 9 {
        return Err(format!("slice type {} out of range", h.slice_type));
    }
    let p = pps.iter().find(|p| p.id == h.pps_id).ok_or(format!("slice uses PPS {}, which isn't there", h.pps_id))?;
    let s = sps.iter().find(|s| s.id == p.sps_id).ok_or(format!("PPS {} uses SPS {}, which isn't there", p.id, p.sps_id))?;
    if s.chroma_format_idc == 3 {
        return Err(format!("4:4:4 {UNSUPPORTED}"));
    }
    h.frame_num = r.u(s.log2_max_frame_num)?;
    let mut field = false;
    if !s.frame_mbs_only {
        field = r.flag()?;
        if field {
            r.u(1)?;
        }
    }
    if nal_type == 5 {
        h.idr_pic_id = Some(r.ue()?);
    }
    if s.poc_type == 0 {
        h.poc_lsb = Some(r.u(s.log2_max_poc_lsb)?);
        if p.bottom_field_pic_order && !field {
            r.se()?;
        }
    }
    if s.poc_type == 1 && !s.delta_pic_order_always_zero {
        r.se()?;
        if p.bottom_field_pic_order && !field {
            r.se()?;
        }
    }
    if p.redundant_pic_cnt {
        r.ue()?;
    }
    let st = h.slice_type % 5;
    let (is_p, is_b, is_i) = (st == 0 || st == 3, st == 1, st == 2 || st == 4);
    if is_b {
        r.u(1)?;
    }
    if is_p || is_b {
        if r.flag()? {
            r.ue()?;
            if is_b {
                r.ue()?;
            }
        }
    }
    // ref_pic_list_modification
    if !is_i {
        for _ in 0..if is_b { 2 } else { 1 } {
            if r.flag()? {
                for _ in 0..64 {
                    match r.ue()? {
                        3 => break,
                        0..=2 => {
                            r.ue()?;
                        }
                        v => return Err(format!("bad modification_of_pic_nums_idc {v}")),
                    }
                }
            }
        }
    }
    if (p.weighted_pred && is_p) || (p.weighted_bipred == 1 && is_b) {
        return Err(format!("weighted prediction table {UNSUPPORTED}"));
    }
    if h.ref_idc != 0 {
        if nal_type == 5 {
            r.u(2)?;
        } else if r.flag()? {
            for _ in 0..64 {
                match r.ue()? {
                    0 => break,
                    3 => {
                        r.ue()?;
                        r.ue()?;
                    }
                    1 | 2 | 4 | 6 => {
                        r.ue()?;
                    }
                    5 => {}
                    v => return Err(format!("bad memory_management_control_operation {v}")),
                }
            }
        }
    }
    if p.cabac && !is_i {
        let idc = r.ue()?;
        if idc > 2 {
            return Err(format!("cabac_init_idc {idc} out of range"));
        }
    }
    h.qp = p.init_qp + r.se()?;
    if st == 3 || st == 4 {
        if st == 3 {
            r.u(1)?;
        }
        r.se()?;
    }
    if p.deblocking_control {
        let idc = r.ue()?;
        if idc > 2 {
            return Err(format!("disable_deblocking_filter_idc {idc} out of range"));
        }
        if idc != 1 {
            let (a, b) = (r.se()?, r.se()?);
            if !(-6..=6).contains(&a) || !(-6..=6).contains(&b) {
                return Err(format!("deblocking offsets {a}/{b} out of range"));
            }
        }
    }
    if p.cabac {
        let mut ones = true;
        while r.pos % 8 != 0 {
            ones &= r.u(1)? == 1;
        }
        h.cabac_aligned = Some(ones);
    }
    Ok(h)
}

// ---------------------------------------------------------------- parameter set check

/// What `check_params` found: lines for the log, problems, and parameter
/// sets the slices do fit when the avcC's don't.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParamReport {
    pub lines: Vec<String>,
    pub problems: Vec<String>,
    /// (where they came from, SPS, PPS)
    pub fix: Option<(String, Vec<Vec<u8>>, Vec<Vec<u8>>)>,
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Decoded parameter sets by id; later ones with the same id replace earlier ones.
#[derive(Default, Clone)]
struct Sets {
    sps: BTreeMap<u32, (Vec<u8>, Sps)>,
    pps: BTreeMap<u32, (Vec<u8>, Pps)>,
}

impl Sets {
    fn add(&mut self, nal: &[u8]) -> Result<(), String> {
        match nal.first().map(|h| h & 0x1f) {
            Some(7) => {
                let s = parse_sps(nal).map_err(|e| format!("SPS doesn't parse ({e})"))?;
                self.sps.insert(s.id, (nal.to_vec(), s));
            }
            Some(8) => {
                let p = parse_pps(nal, &self.sps_list()).map_err(|e| format!("PPS doesn't parse ({e})"))?;
                self.pps.insert(p.id, (nal.to_vec(), p));
            }
            _ => {}
        }
        Ok(())
    }
    fn from(sps: &[Vec<u8>], pps: &[Vec<u8>]) -> (Self, Vec<String>) {
        let mut s = Sets::default();
        let errs = sps.iter().chain(pps).filter_map(|n| s.add(n).err()).collect();
        (s, errs)
    }
    fn sps_list(&self) -> Vec<Sps> {
        self.sps.values().map(|v| v.1.clone()).collect()
    }
    fn pps_list(&self) -> Vec<Pps> {
        self.pps.values().map(|v| v.1.clone()).collect()
    }
    fn raw(&self) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        (self.sps.values().map(|v| v.0.clone()).collect(), self.pps.values().map(|v| v.0.clone()).collect())
    }
}

/// Reads the slices of `frames` against `sets`, as a decoder would; with
/// `inband`, parameter sets inside the frames replace earlier ones. Returns the
/// first slice of each frame and what doesn't fit.
fn fit(frames: &[Vec<Vec<u8>>], sets: &Sets, inband: bool) -> (Vec<SliceHeader>, Vec<String>) {
    let mut sets = sets.clone();
    let mut problems = Vec::new();
    let mut firsts: Vec<SliceHeader> = Vec::new();
    let mut prev: Option<(u32, u8, u32)> = None; // frame_num, ref_idc, max_frame_num
    for (fi, frame) in frames.iter().enumerate() {
        let mut first = true;
        for nal in frame {
            let t = nal[0] & 0x1f;
            if matches!(t, 7 | 8) {
                if inband && let Err(e) = sets.add(nal) {
                    problems.push(format!("frame {fi}: in-band {e}"));
                }
                continue;
            }
            if !matches!(t, 1 | 5) {
                continue;
            }
            let (sps, pps) = (sets.sps_list(), sets.pps_list());
            let h = match parse_slice(nal, &sps, &pps) {
                Ok(h) => h,
                Err(e) => {
                    // Syntax this reader skips isn't a fault in the stream.
                    if !e.ends_with(UNSUPPORTED) {
                        problems.push(format!("frame {fi}: slice header doesn't read ({e})"));
                    }
                    first = false;
                    break;
                }
            };
            let s = pps.iter().find(|p| p.id == h.pps_id).and_then(|p| sps.iter().find(|s| s.id == p.sps_id)).unwrap();
            let min_qp = -6 * (s.bit_depth_luma as i32 - 8);
            if !(min_qp..=51).contains(&h.qp) {
                problems.push(format!("frame {fi}: slice QP {} out of range", h.qp));
            }
            if h.cabac_aligned == Some(false) {
                problems.push(format!("frame {fi}: slice data doesn't start on CABAC alignment bits"));
            }
            if h.first_mb >= s.mbs() {
                problems.push(format!("frame {fi}: slice starts at macroblock {} of {}", h.first_mb, s.mbs()));
            }
            if t == 5 && h.frame_num != 0 {
                problems.push(format!("frame {fi}: IDR slice has frame_num {}", h.frame_num));
            }
            if t == 5 && !matches!(h.slice_type % 5, 2 | 4) {
                problems.push(format!("frame {fi}: IDR slice of type {}", h.slice_type));
            }
            if first {
                if let Some((pf, pref, max)) = prev
                    && t == 1
                    && !s.gaps_allowed
                {
                    let want = if pref != 0 { (pf + 1) % max } else { pf };
                    if h.frame_num != want {
                        problems.push(format!("frame {fi}: frame_num {} after {pf} (expected {want})", h.frame_num));
                    }
                }
                prev = Some((h.frame_num, h.ref_idc, 1 << s.log2_max_frame_num));
                firsts.push(h);
                first = false;
            }
        }
        if first && !frame.is_empty() {
            problems.push(format!("frame {fi}: no slice"));
        }
    }
    (firsts, problems)
}

/// Checks the avcC's parameter sets, any in the frames, any the encoder
/// reported (`encoder`: (label, Annex B sequence header)) and any seen in the
/// encoder's first keyframe before the MP4 sink dropped them (`tapped`)
/// against the first slices. Works out the parameter sets the file should
/// have: the encoder's in-band ones when they differ from the avcC's and the
/// slices fit them, else ones the slices fit when the avcC's don't.
pub fn check_params(info: &Mp4Info, encoder: &[(&str, &[u8])], tapped: &[Vec<u8>]) -> ParamReport {
    let mut rep = ParamReport::default();
    if info.avcc_sps.is_empty() || info.avcc_pps.is_empty() {
        rep.problems.push("avcC has no SPS or no PPS".into());
    }
    let (avcc, errs) = Sets::from(&info.avcc_sps, &info.avcc_pps);
    rep.problems.extend(errs.into_iter().map(|e| format!("avcC {e}")));
    for (raw, s) in avcc.sps.values() {
        rep.lines.push(format!("avcC SPS {}: {}", hex(raw), s.summary()));
        if info.profile != Some(s.profile_idc) || info.level != Some(s.level_idc) {
            rep.problems.push(format!("avcC says profile {:?} level {:?}, its SPS {} {}", info.profile, info.level, s.profile_idc, s.level_idc));
        }
        if !s.clean {
            rep.problems.push(format!("avcC SPS {} doesn't end where expected", s.id));
        }
        if (s.width, s.height) != (info.width as u32, info.height as u32) && info.width != 0 {
            rep.problems.push(format!("avcC SPS is {}x{}, the track {}x{}", s.width, s.height, info.width, info.height));
        }
        if let Some(d) = s.max_dec_frame_buffering
            && d < s.num_ref_frames
        {
            rep.problems.push(format!("SPS {} buffers {d} frames for {} references", s.id, s.num_ref_frames));
        }
    }
    for (raw, p) in avcc.pps.values() {
        rep.lines.push(format!("avcC PPS {}: {}", hex(raw), p.summary()));
        if !p.clean {
            rep.problems.push(format!("avcC PPS {} doesn't end where expected", p.id));
        }
        if !avcc.sps.contains_key(&p.sps_id) {
            rep.problems.push(format!("avcC PPS {} uses SPS {}, which isn't there", p.id, p.sps_id));
        }
    }

    // Parameter sets carried in the frames: what the encoder actually used.
    let mut inband = Sets::default();
    let mut key_inband = Sets::default();
    for (fi, frame) in info.frames.iter().enumerate() {
        for nal in frame.iter().filter(|n| matches!(n[0] & 0x1f, 7 | 8)) {
            let kind = if nal[0] & 0x1f == 7 { "SPS" } else { "PPS" };
            let same = match nal[0] & 0x1f {
                7 => info.avcc_sps.contains(nal),
                _ => info.avcc_pps.contains(nal),
            };
            rep.lines.push(format!("frame {fi} in-band {kind} {}{}", hex(nal), if same { " (same as avcC)" } else { "" }));
            if !same {
                rep.problems.push(format!("frame {fi} carries a {kind} that differs from the avcC's"));
            }
            let _ = inband.add(nal);
            if fi == 0 {
                let _ = key_inband.add(nal);
            }
        }
    }

    // The encoder's own in-band parameter sets, before the MP4 sink dropped them.
    let mut tapped_sets = Sets::default();
    for nal in tapped {
        let kind = if nal[0] & 0x1f == 7 { "SPS" } else { "PPS" };
        let same = info.avcc_sps.contains(nal) || info.avcc_pps.contains(nal);
        rep.lines.push(format!("encoder's first keyframe {kind} {}{}", hex(nal), if same { " (same as avcC)" } else { "" }));
        if !same {
            rep.problems.push(format!("the encoder's first keyframe carries a {kind} that differs from the avcC's"));
        }
        if let Err(e) = tapped_sets.add(nal) {
            rep.problems.push(format!("encoder's first keyframe {e}"));
        }
    }
    for (_, v) in tapped_sets.sps.values().filter(|(raw, _)| !info.avcc_sps.contains(raw)) {
        rep.lines.push(format!("  keyframe SPS: {}", v.summary()));
    }
    for (_, v) in tapped_sets.pps.values().filter(|(raw, _)| !info.avcc_pps.contains(raw)) {
        rep.lines.push(format!("  keyframe PPS: {}", v.summary()));
    }

    // Headers the encoder reported (at the start, and after encoding).
    let mut candidates: Vec<(String, Sets)> = Vec::new();
    let mut authoritative: Option<(String, Sets)> = None;
    if !tapped_sets.sps.is_empty() && !tapped_sets.pps.is_empty() {
        authoritative = Some(("the encoder's first keyframe's parameter sets".into(), tapped_sets));
    } else if !key_inband.sps.is_empty() && !key_inband.pps.is_empty() {
        authoritative = Some(("the first frame's in-band parameter sets".into(), key_inband));
    }
    for (label, blob) in encoder {
        let units: Vec<Vec<u8>> = annexb_units(blob).into_iter().map(<[u8]>::to_vec).collect();
        let sps: Vec<Vec<u8>> = units.iter().filter(|u| u[0] & 0x1f == 7).cloned().collect();
        let pps: Vec<Vec<u8>> = units.iter().filter(|u| u[0] & 0x1f == 8).cloned().collect();
        let others: Vec<u8> = units.iter().map(|u| u[0] & 0x1f).filter(|t| !matches!(t, 7 | 8)).collect();
        let same = sps == info.avcc_sps && pps == info.avcc_pps;
        rep.lines.push(format!(
            "encoder sequence header ({label}, {} bytes): {}{}",
            blob.len(),
            if same { "same as avcC".to_string() } else { format!("SPS {} PPS {}", sps.iter().map(|s| hex(s)).collect::<Vec<_>>().join(","), pps.iter().map(|s| hex(s)).collect::<Vec<_>>().join(",")) },
            if others.is_empty() { String::new() } else { format!(", other NAL types {others:?}") }
        ));
        if !same {
            rep.problems.push(format!("encoder sequence header ({label}) differs from the avcC's"));
            let (s, errs) = Sets::from(&sps, &pps);
            if errs.is_empty() && !s.sps.is_empty() && !s.pps.is_empty() {
                for (_, v) in s.sps.values() {
                    rep.lines.push(format!("  encoder SPS: {}", v.summary()));
                }
                for (_, v) in s.pps.values() {
                    rep.lines.push(format!("  encoder PPS: {}", v.summary()));
                }
                candidates.push((format!("the encoder's sequence header ({label})"), s));
            }
        }
    }

    // The slices as a decoder reads them (in-band sets taking over)...
    let (firsts, decoded) = fit(&info.frames, &avcc, true);
    for (i, h) in firsts.iter().enumerate() {
        rep.lines.push(format!("frame {i} slice: {}", h.summary()));
    }
    rep.problems.extend(decoded);
    // ...and with the avcC alone, which is all some players use.
    let (_, avcc_only) = fit(&info.frames, &avcc, false);
    if !inband.sps.is_empty() && !avcc_only.is_empty() {
        rep.problems.push(format!("with only the avcC's parameter sets: {}", avcc_only.join("; ")));
    }
    // Parameter sets the encoder sent with its frames are what it encoded
    // with: when they differ from the avcC's, they replace them (if the slices
    // fit them; a header check can't see every difference, such as VUI).
    if let Some((label, sets)) = authoritative {
        let (sps, pps) = sets.raw();
        if sps != info.avcc_sps || pps != info.avcc_pps {
            let (_, p) = fit(&info.frames, &sets, false);
            if p.is_empty() {
                rep.lines.push(format!("the slices fit {label}"));
                rep.fix = Some((label, sps, pps));
                return rep;
            }
            rep.problems.push(format!("the slices don't fit {label} either: {}", p.join("; ")));
        }
    }
    if !avcc_only.is_empty() {
        for (label, sets) in candidates {
            let (_, p) = fit(&info.frames, &sets, false);
            if p.is_empty() {
                let (sps, pps) = sets.raw();
                rep.lines.push(format!("the slices fit {label}"));
                rep.fix = Some((label, sps, pps));
                break;
            }
        }
    }
    rep
}

// ---------------------------------------------------------------- avcC rewrite

/// Rebuilds a box body: the first child of `kind` after `prefix` bytes gets
/// the body `f` returns, everything else is copied as is.
fn replace_child(body: &[u8], prefix: usize, pick: impl Fn(&Span, &[u8]) -> bool, f: impl FnOnce(&[u8]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let inner = body.get(prefix..)?;
    let sp = spans(inner);
    let target = sp.iter().position(|s| pick(s, inner))?;
    let mut out = body[..prefix].to_vec();
    let mut f = Some(f);
    for (i, s) in sp.iter().enumerate() {
        if i == target {
            let nb = (f.take()?)(&inner[s.body..s.end])?;
            out.extend_from_slice(&u32::try_from(nb.len() + 8).ok()?.to_be_bytes());
            out.extend_from_slice(&s.kind);
            out.extend_from_slice(&nb);
        } else {
            out.extend_from_slice(&inner[s.start..s.end]);
        }
    }
    // Anything after the last whole box (padding) stays.
    out.extend_from_slice(&inner[sp.last().map(|s| s.end).unwrap_or(0)..]);
    Some(out)
}

fn kind_is(k: &'static [u8; 4]) -> impl Fn(&Span, &[u8]) -> bool {
    move |s: &Span, _: &[u8]| &s.kind == k
}

/// A `moov` body with the video track's avcC body replaced by `avcc`.
pub fn moov_with_avcc(moov: &[u8], avcc: &[u8]) -> Option<Vec<u8>> {
    let is_video = |s: &Span, b: &[u8]| {
        &s.kind == b"trak" && child(&b[s.body..s.end], b"mdia").and_then(|m| child(m, b"hdlr")).and_then(|h| h.get(8..12)) == Some(b"vide")
    };
    replace_child(moov, 0, is_video, |trak| {
        replace_child(trak, 0, kind_is(b"mdia"), |mdia| {
            replace_child(mdia, 0, kind_is(b"minf"), |minf| {
                replace_child(minf, 0, kind_is(b"stbl"), |stbl| {
                    replace_child(stbl, 0, kind_is(b"stsd"), |stsd| {
                        replace_child(stsd, 8, |_, _| true, |entry| replace_child(entry, 78, kind_is(b"avcC"), |_| Some(avcc.to_vec())))
                    })
                })
            })
        })
    })
}

/// Rewrites the video track's avcC in an MP4 file whose `moov` comes last
/// (as Media Foundation's MP4 sink writes it), so no media moves.
pub fn rewrite_avcc(path: &Path, avcc: &[u8]) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let (pos, size, moov) = read_moov(&mut f)?;
    let new = moov_with_avcc(&moov, avcc).ok_or("no avcC to replace")?;
    let total = u32::try_from(new.len() + 8).map_err(|_| "moov too large")?;
    if pos + size != len && total as u64 != size {
        return Err("moov isn't at the end of the file".into());
    }
    let mut out = total.to_be_bytes().to_vec();
    out.extend_from_slice(b"moov");
    out.extend_from_slice(&new);
    f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
    f.write_all(&out).map_err(|e| e.to_string())?;
    f.set_len(pos + out.len() as u64).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_avcc_headers() {
        // Version 1, Main (77), level 3.1, 4-byte lengths, 1 SPS, 1 PPS.
        let ok = [1, 77, 0, 31, 0xff, 0xe1, 0, 2, 0x67, 0x4d, 1, 0, 2, 0x68, 0xee];
        let mut i = Mp4Info::default();
        parse_avcc(&ok, &mut i);
        assert_eq!((i.profile, i.level, i.nal_length_size, i.sps, i.pps), (Some(77), Some(31), Some(4), 1, 1));
        assert_eq!((i.avcc_sps[0].as_slice(), i.avcc_pps[0].as_slice()), (&[0x67, 0x4d][..], &[0x68, 0xee][..]));
        // An avcC with no parameter sets: nothing can be decoded.
        let empty = [1, 77, 0, 31, 0xff, 0xe0, 0];
        let mut i = Mp4Info::default();
        parse_avcc(&empty, &mut i);
        assert_eq!((i.sps, i.pps), (0, 0));
    }

    #[test]
    fn splits_nal_units() {
        // SPS (2 bytes), PPS (1 byte), IDR (3 bytes) with 4-byte lengths.
        let f = [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 1, 0x68, 0, 0, 0, 3, 0x65, 9, 9];
        assert_eq!(nal_types(&f, 4), vec![7, 8, 5]);
        // Annex B read as lengths: "00 00 00 01" is a 1-byte unit, then junk.
        let annexb = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x1f];
        assert_eq!(nal_types(&annexb, 4).len(), 1);
        // Annex B split on 4- and 3-byte start codes.
        let ab = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x06, 4];
        assert_eq!(annexb_units(&ab), vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x06, 4][..]]);
    }

    #[test]
    fn exp_golomb_and_emulation_prevention() {
        // 1 | 010 | 011 | 00100 | 00101 = ue 0, 1, 2, 3, 4
        let b = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut r = Bits::new(&b);
        assert_eq!((r.ue(), r.ue(), r.ue(), r.ue(), r.ue()), (Ok(0), Ok(1), Ok(2), Ok(3), Ok(4)));
        // se: codes 1, 2, 3, 4 → +1, -1, +2, -2
        let b = [0b0100_1100, 0b1000_0101, 0b0000_0000];
        let mut r = Bits::new(&b);
        assert_eq!((r.se(), r.se(), r.se(), r.se()), (Ok(1), Ok(-1), Ok(2), Ok(-2)));
        assert_eq!(rbsp(&[0x67, 0, 0, 3, 1, 0, 0, 3, 0, 0, 3]), vec![0x67, 0, 0, 1, 0, 0, 0, 0]);
        // A 03 not after two zeros stays.
        assert_eq!(rbsp(&[0, 3, 0, 1, 3]), vec![0, 3, 0, 1, 3]);
        let r = Bits::new(&[0b1000_0000]);
        assert!(r.at_stop_bit() && !r.more_data());
        assert!(Bits::new(&[0]).ue().is_err());
    }

    fn unhex(h: &str) -> Vec<u8> {
        (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
    }

    /// Parameter sets from real encoders: NVIDIA's hardware MFT (Main,
    /// 1280x720 @30) and Microsoft's software one (Baseline, 320x240 @30,
    /// with emulation-prevention bytes).
    #[test]
    fn parses_real_sps_and_pps() {
        let s = parse_sps(&unhex("674d401f95a014016ec04400000fa00003a9803c70aa80")).unwrap();
        assert_eq!((s.profile_idc, s.constraints, s.level_idc, s.id, s.width, s.height), (77, 0x40, 31, 0, 1280, 720), "{}", s.summary());
        assert_eq!((s.log2_max_frame_num, s.poc_type, s.num_ref_frames, s.frame_mbs_only, s.direct_8x8), (8, 2, 1, true, true), "{}", s.summary());
        assert_eq!((s.timing, s.max_num_reorder, s.max_dec_frame_buffering, s.clean), (Some((1000, 60000)), Some(0), Some(1), true), "{}", s.summary());
        let p = parse_pps(&unhex("68ee3c80"), &[s.clone()]).unwrap();
        assert_eq!((p.id, p.sps_id, p.cabac, p.init_qp, p.ref_idx_l0, p.deblocking_control, p.transform_8x8, p.clean), (0, 0, true, 26, 1, true, false, true), "{}", p.summary());

        let raw = unhex("6742c01495b0507ec044000003000400000300f03682211b80");
        assert!(rbsp(&raw).len() < raw.len());
        let s = parse_sps(&raw).unwrap();
        assert_eq!((s.profile_idc, s.constraints, s.level_idc, s.width, s.height), (66, 0xc0, 20, 320, 240), "{}", s.summary());
        assert_eq!((s.num_ref_frames, s.timing, s.max_dec_frame_buffering, s.clean), (2, Some((1, 60)), Some(2), true), "{}", s.summary());
        let p = parse_pps(&unhex("68ca8f20"), &[s]).unwrap();
        assert_eq!((p.cabac, p.ref_idx_l0, p.clean), (false, 2, true), "{}", p.summary());

        assert!(parse_sps(&unhex("68ee3c80")).is_err());
        // Cut short: an error, not a panic.
        assert!(parse_sps(&raw[..8]).is_err());
    }

    /// Writes bits for test bitstreams.
    struct W(Vec<u8>, u32);
    impl W {
        fn new(header: u8) -> Self {
            W(vec![header], 8)
        }
        fn u(&mut self, n: u32, v: u32) -> &mut Self {
            for i in (0..n).rev() {
                if self.1 == 8 {
                    self.0.push(0);
                    self.1 = 0;
                }
                let last = self.0.last_mut().unwrap();
                *last |= (((v >> i) & 1) as u8) << (7 - self.1);
                self.1 += 1;
            }
            self
        }
        fn ue(&mut self, v: u32) -> &mut Self {
            let x = v + 1;
            let n = 32 - x.leading_zeros();
            self.u(n - 1, 0).u(n, x)
        }
        fn se(&mut self, v: i32) -> &mut Self {
            self.ue(if v > 0 { 2 * v as u32 - 1 } else { (-2 * v) as u32 })
        }
        /// Stop bit, then emulation prevention as an encoder would add it.
        fn done(&mut self) -> Vec<u8> {
            self.u(1, 1);
            let mut out = Vec::new();
            let mut zeros = 0;
            for &b in &self.0 {
                if zeros >= 2 && b <= 3 {
                    out.push(3);
                    zeros = 0;
                }
                zeros = if b == 0 { zeros + 1 } else { 0 };
                out.push(b);
            }
            out
        }
    }

    /// A Main profile SPS: 1280x720, POC type `poc`, frame_num `fn_bits` bits.
    fn sps(id: u32, fn_bits: u32, poc: u32) -> Vec<u8> {
        let mut w = W::new(0x67);
        w.u(8, 77).u(8, 0x40).u(8, 31).ue(id).ue(fn_bits - 4).ue(poc);
        if poc == 0 {
            w.ue(4); // 8-bit lsb
        }
        w.ue(1).u(1, 0).ue(79).ue(44).u(1, 1).u(1, 1).u(1, 0).u(1, 0);
        w.done()
    }

    fn pps(id: u32, sps_id: u32, cabac: bool) -> Vec<u8> {
        let mut w = W::new(0x68);
        w.ue(id).ue(sps_id).u(1, cabac as u32).u(1, 0).ue(0).ue(0).ue(0).u(1, 0).u(2, 0).se(0).se(0).se(0).u(1, 1).u(1, 0).u(1, 0);
        w.done()
    }

    /// A slice header (and a few bytes of slice data) as written for SPS `fn_bits`/`poc`.
    fn slice(idr: bool, pps_id: u32, frame_num: u32, fn_bits: u32, poc: Option<u32>, cabac: bool, qp_delta: i32) -> Vec<u8> {
        let mut w = W::new(if idr { 0x65 } else { 0x41 });
        w.ue(0).ue(if idr { 7 } else { 5 }).ue(pps_id).u(fn_bits, frame_num);
        if idr {
            w.ue(0);
        }
        if let Some(p) = poc {
            w.u(8, p);
        }
        if !idr {
            w.u(1, 0).u(1, 0); // no ref idx override, no list modification
        }
        if idr {
            w.u(2, 0);
        } else {
            w.u(1, 0);
        }
        if cabac && !idr {
            w.ue(0);
        }
        w.se(qp_delta).ue(0).se(0).se(0);
        while cabac && w.1 % 8 != 0 {
            w.u(1, 1);
        }
        w.u(16, 0xa5a5).u(16, 0x5a5a);
        w.done()
    }

    #[test]
    fn reads_slice_headers() {
        let s = parse_sps(&sps(0, 8, 0)).unwrap();
        assert_eq!((s.width, s.height, s.log2_max_frame_num, s.poc_type), (1280, 720, 8, 0));
        assert!(s.clean);
        let p = parse_pps(&pps(0, 0, true), &[s.clone()]).unwrap();
        assert!(p.clean && p.cabac);
        let h = parse_slice(&slice(true, 0, 0, 8, Some(0), true, 2), &[s.clone()], &[p.clone()]).unwrap();
        assert_eq!((h.nal_type, h.slice_type, h.pps_id, h.frame_num, h.idr_pic_id, h.poc_lsb, h.qp), (5, 7, 0, 0, Some(0), Some(0), 28));
        let h = parse_slice(&slice(false, 0, 1, 8, Some(4), true, -3), &[s.clone()], &[p.clone()]).unwrap();
        assert_eq!((h.slice_type, h.frame_num, h.poc_lsb, h.qp), (5, 1, Some(4), 23));
        // A slice naming a PPS that isn't there.
        assert!(parse_slice(&slice(true, 1, 0, 8, Some(0), true, 0), &[s], &[p]).unwrap_err().contains("PPS 1"));
    }

    fn avcc_frames(frames: &[Vec<Vec<u8>>], sps: Vec<u8>, pps: Vec<u8>) -> Mp4Info {
        let mut i = Mp4Info { profile: Some(77), level: Some(31), width: 1280, height: 720, ..Default::default() };
        i.avcc_sps = vec![sps];
        i.avcc_pps = vec![pps];
        i.frames = frames.to_vec();
        i
    }

    /// Frames as an encoder writes them with SPS `fn_bits`/`poc`: IDR then P.
    fn stream(fn_bits: u32, poc: u32, cabac: bool, inband: bool) -> Vec<Vec<Vec<u8>>> {
        let l = |n: u32| if poc == 0 { Some(n * 2) } else { None };
        let mut idr = vec![vec![0x09, 0x10]];
        if inband {
            idr.push(sps(0, fn_bits, poc));
            idr.push(pps(0, 0, cabac));
        }
        idr.push(slice(true, 0, 0, fn_bits, l(0), cabac, 1));
        idr.push(vec![0x0c, 0xff, 0xff, 0x80]);
        let mut out = vec![idr];
        for k in 1..4 {
            out.push(vec![vec![0x09, 0x30], slice(false, 0, k, fn_bits, l(k), cabac, -2)]);
        }
        out
    }

    #[test]
    fn consistent_stream_passes() {
        let i = avcc_frames(&stream(8, 0, true, false), sps(0, 8, 0), pps(0, 0, true));
        let r = check_params(&i, &[], &[]);
        assert!(r.problems.is_empty(), "{:#?}", r);
        assert!(r.fix.is_none());
        assert_eq!(r.lines.iter().filter(|l| l.contains("slice:")).count(), 4);
        // The encoder reporting the same header (Annex B) is fine too.
        let mut blob = vec![0, 0, 0, 1];
        blob.extend(sps(0, 8, 0));
        blob.extend([0, 0, 0, 1]);
        blob.extend(pps(0, 0, true));
        let r = check_params(&i, &[("at start", &blob)], &[]);
        assert!(r.problems.is_empty(), "{:#?}", r);
        assert!(r.lines.iter().any(|l| l.contains("same as avcC")));
        // Weighted prediction (whose table this reader doesn't follow) isn't a fault.
        let mut w = W::new(0x68);
        w.ue(0).ue(0).u(1, 1).u(1, 0).ue(0).ue(0).ue(0).u(1, 1).u(2, 0).se(0).se(0).se(0).u(1, 1).u(1, 0).u(1, 0);
        let i = avcc_frames(&stream(8, 0, true, false), sps(0, 8, 0), w.done());
        let r = check_params(&i, &[], &[]);
        assert!(r.problems.is_empty(), "{:#?}", r);
        assert_eq!(r.lines.iter().filter(|l| l.contains("slice:")).count(), 1);
    }

    /// The issue #2 shape: the avcC holds parameter sets the encoder didn't
    /// encode with. Each kind of mismatch is caught, and the in-band (or the
    /// encoder's later) parameter sets are picked as the fix.
    #[test]
    fn mismatched_avcc_is_caught_and_fixed() {
        // avcC: 4-bit frame_num, POC type 2; frames: 8-bit frame_num, POC type 0.
        let i = avcc_frames(&stream(8, 0, true, true), sps(0, 4, 2), pps(0, 0, true));
        let r = check_params(&i, &[], &[]);
        assert!(r.problems.iter().any(|p| p.contains("differs from the avcC")), "{:#?}", r);
        assert!(r.problems.iter().any(|p| p.starts_with("with only the avcC")), "{:#?}", r);
        let (from, s, p) = r.fix.expect("fix");
        assert!(from.contains("in-band"));
        assert_eq!((s, p), (vec![sps(0, 8, 0)], vec![pps(0, 0, true)]));

        // Entropy coding mismatch and no in-band sets: the encoder's later
        // header is what fits.
        let i = avcc_frames(&stream(8, 0, true, false), sps(0, 8, 0), pps(0, 0, false));
        let mut late = vec![0, 0, 1];
        late.extend(sps(0, 8, 0));
        late.extend([0, 0, 1]);
        late.extend(pps(0, 0, true));
        let r = check_params(&i, &[("after encoding", &late)], &[]);
        assert!(!r.problems.is_empty());
        assert!(r.fix.as_ref().is_some_and(|f| f.0.contains("after encoding")), "{:#?}", r);

        // The reverse: avcC says CABAC, the frames are CAVLC. The slice data
        // doesn't start on alignment ones.
        let i = avcc_frames(&stream(8, 0, false, false), sps(0, 8, 0), pps(0, 0, true));
        let r = check_params(&i, &[], &[]);
        assert!(r.problems.iter().any(|p| p.contains("CABAC alignment")), "{:#?}", r);

        // A PPS id the avcC doesn't have.
        let i = avcc_frames(&stream(8, 0, true, false), sps(0, 8, 0), pps(1, 0, true));
        let r = check_params(&i, &[], &[]);
        assert!(r.problems.iter().any(|p| p.contains("PPS 0, which isn't there")), "{:#?}", r);
        assert!(r.fix.is_none());

        // Wrong frame_num size alone shows up in the P frames' numbering or QP.
        let i = avcc_frames(&stream(8, 2, false, false), sps(0, 5, 2), pps(0, 0, false));
        let r = check_params(&i, &[], &[]);
        assert!(!r.problems.is_empty(), "{:#?}", r);
    }

    /// Parameter sets seen in the encoder's first keyframe (before the MP4
    /// sink dropped them) win over a differing avcC, even when the difference
    /// doesn't show in the slice headers; but not when the slices don't fit them.
    #[test]
    fn tapped_parameter_sets_win() {
        let frames = stream(8, 0, true, false);
        // Same slice syntax, different SPS bytes (level): headers can't tell.
        let mut other = sps(0, 8, 0);
        other[3] = 40;
        let i = avcc_frames(&frames, other, pps(0, 0, true));
        assert!(fit(&i.frames, &Sets::from(&i.avcc_sps, &i.avcc_pps).0, false).1.is_empty());
        let r = check_params(&i, &[], &[sps(0, 8, 0), pps(0, 0, true)]);
        assert!(r.problems.iter().any(|p| p.contains("first keyframe carries a SPS")), "{:#?}", r);
        let (from, s, p) = r.fix.expect("fix");
        assert!(from.contains("first keyframe"));
        assert_eq!((s, p), (vec![sps(0, 8, 0)], vec![pps(0, 0, true)]));
        // Identical: nothing to do.
        let i = avcc_frames(&frames, sps(0, 8, 0), pps(0, 0, true));
        let r = check_params(&i, &[], &[sps(0, 8, 0), pps(0, 0, true)]);
        assert!(r.problems.is_empty() && r.fix.is_none(), "{:#?}", r);
        // Tapped sets the slices don't fit aren't used.
        let r = check_params(&i, &[], &[sps(0, 4, 2), pps(0, 0, true)]);
        assert!(r.fix.is_none(), "{:#?}", r);
        assert!(r.problems.iter().any(|p| p.contains("don't fit")), "{:#?}", r);
    }

    #[test]
    fn builds_avcc() {
        let b = build_avcc(&[sps(0, 8, 0)], &[pps(0, 0, true)], 4).unwrap();
        let mut i = Mp4Info::default();
        parse_avcc(&b, &mut i);
        assert_eq!((i.profile, i.level, i.nal_length_size, i.avcc_sps.clone(), i.avcc_pps.clone()), (Some(77), Some(0x1f), Some(4), vec![sps(0, 8, 0)], vec![pps(0, 0, true)]));
        assert!(build_avcc(&[], &[pps(0, 0, true)], 4).is_none());
    }

    fn mkbox(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// A minimal MP4: ftyp, mdat with two frames, then moov with an audio
    /// track before the video track.
    fn mini_mp4(avcc: &[u8], frames: &[Vec<u8>]) -> Vec<u8> {
        let mut file = mkbox(b"ftyp", b"isom\0\0\0\0isom");
        let mdat_at = file.len() + 8;
        let media: Vec<u8> = frames.concat();
        file.extend(mkbox(b"mdat", &media));
        let mut entry = vec![0u8; 78];
        entry[24..26].copy_from_slice(&1280u16.to_be_bytes());
        entry[26..28].copy_from_slice(&720u16.to_be_bytes());
        entry.extend(mkbox(b"avcC", avcc));
        entry.extend(mkbox(b"pasp", &[0, 0, 0, 1, 0, 0, 0, 1]));
        let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend(mkbox(b"avc1", &entry));
        let mut stsz = vec![0, 0, 0, 0, 0, 0, 0, 0];
        stsz.extend((frames.len() as u32).to_be_bytes());
        for f in frames {
            stsz.extend((f.len() as u32).to_be_bytes());
        }
        let mut stco = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stco.extend((mdat_at as u32).to_be_bytes());
        let mut stsc = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];
        stsc.extend((frames.len() as u32).to_be_bytes());
        stsc.extend([0, 0, 0, 1]);
        let stbl = [mkbox(b"stsd", &stsd), mkbox(b"stsz", &stsz), mkbox(b"stsc", &stsc), mkbox(b"stco", &stco)].concat();
        let hdlr = |t: &[u8; 4]| mkbox(b"hdlr", &[&[0u8; 8][..], t, &[0u8; 12]].concat());
        let vtrak = mkbox(b"trak", &mkbox(b"mdia", &[hdlr(b"vide"), mkbox(b"minf", &mkbox(b"stbl", &stbl))].concat()));
        let atrak = mkbox(b"trak", &mkbox(b"mdia", &[hdlr(b"soun"), mkbox(b"minf", &[])].concat()));
        file.extend(mkbox(b"moov", &[mkbox(b"mvhd", &[0u8; 100]), atrak, vtrak].concat()));
        file
    }

    fn length_prefixed(units: &[Vec<u8>]) -> Vec<u8> {
        units.iter().flat_map(|u| [(u.len() as u32).to_be_bytes().to_vec(), u.clone()].concat()).collect()
    }

    /// End to end on a file: inspect sees the mismatch, the avcC is rewritten
    /// from the in-band parameter sets, and the result checks clean with the
    /// media and the other boxes untouched.
    #[test]
    fn rewrites_avcc_in_file() {
        let frames: Vec<Vec<u8>> = stream(8, 0, true, true).iter().map(|f| length_prefixed(f)).collect();
        let bad = build_avcc(&[sps(0, 4, 2)], &[pps(0, 0, true)], 4).unwrap();
        let dir = std::env::temp_dir().join(format!("fr-avcc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.mp4");
        let original = mini_mp4(&bad, &frames);
        std::fs::write(&path, &original).unwrap();

        let info = inspect(&path);
        assert!(info.error.is_none(), "{info:?}");
        assert_eq!((info.samples, info.frames.len(), info.first_nals.clone()), (4, 4, vec![9, 7, 8, 5, 12]));
        assert!(!info.param_problems.is_empty());
        assert!(info.summary().contains("parameter sets don't fit"));
        let (_, s, p) = check_params(&info, &[], &[]).fix.unwrap();
        rewrite_avcc(&path, &build_avcc(&s, &p, 4).unwrap()).unwrap();

        let after = inspect(&path);
        assert!(after.param_problems.is_empty(), "{:?}", after.param_problems);
        assert_eq!(after.avcc_sps, vec![sps(0, 8, 0)]);
        assert_eq!(after.frames, info.frames);
        let bytes = std::fs::read(&path).unwrap();
        let moov_at = original.len() - spans(&original).last().map(|s| s.end - s.start).unwrap();
        assert_eq!(bytes[..moov_at], original[..moov_at], "media moved");
        assert!(child(&bytes[moov_at + 8..], b"mvhd").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locates_samples_across_chunks() {
        // Chunks 1-2 hold 2 samples each, chunk 3 on holds 1.
        let sizes = [10, 20, 30, 40, 50, 60];
        let locs = sample_locations(&sizes, &[100, 200, 300, 400], &[(1, 2), (3, 1)], 6);
        assert_eq!(locs, vec![(100, 10), (110, 20), (200, 30), (230, 40), (300, 50), (400, 60)]);
        assert_eq!(sample_locations(&sizes, &[100], &[(1, 6)], 2), vec![(100, 10), (110, 20)]);
    }
}
