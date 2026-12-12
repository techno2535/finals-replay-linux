//! Experimental "Hardware" capture engine: an `IMFSinkWriter` writing H.264 +
//! AAC to MP4, sharing the capture's D3D11 device through an
//! `IMFDXGIDeviceManager`.
//!
//! Frames stay on the GPU end to end: capture copies each frame into one of
//! its ring textures and this encoder wraps that texture in a DXGI surface
//! buffer (`MFCreateDXGISurfaceBuffer`). The sink writer's video processor
//! converts BGRA→NV12 and scales on the GPU before the hardware encoder. All
//! of that runs on the same D3D11 immediate context as the capture copy, so
//! the GPU executes the copy before the conversion reads it and capture does
//! not need to block on an event query (the Standard engine has to, because
//! the transcoder reads the texture on its own device schedule).
//!
//! Ring slots are released through `IMFTrackedSample`: when Media Foundation
//! drops its last reference to a sample, its allocator callback marks the slot
//! free. Nothing relies on a timed grace period.
//!
//! Anything that fails here makes capture fall back to the Standard engine.

#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(windows)]
use std::thread::JoinHandle;

#[cfg(windows)]
use anyhow::{Context, Result, anyhow};
#[cfg(windows)]
use crossbeam_channel::{Receiver, Sender, unbounded};
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Multithread, ID3D11Texture2D};
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::Win32::System::Variant::VARIANT;
#[cfg(windows)]
use windows::core::{GUID, HSTRING, Interface, implement};

#[cfg(windows)]
use crate::encoder::{AUDIO_BLOCK, AUDIO_CHANNELS, AUDIO_RATE, EncoderConfig, SlotFlag};

#[cfg(windows)]
/// D3D11 objects handed between threads. The device is created by
/// windows-capture and made multithread-protected before use here.
pub struct SendDevice(pub ID3D11Device);
#[cfg(windows)]
unsafe impl Send for SendDevice {}
#[cfg(windows)]
unsafe impl Sync for SendDevice {}

#[cfg(windows)]
struct SendTex(ID3D11Texture2D);
#[cfg(windows)]
unsafe impl Send for SendTex {}

#[cfg(windows)]
enum Msg {
    Video(SendTex, i64, i64, SlotFlag),
    Audio(Vec<u8>, i64, i64),
}

#[cfg(windows)]
struct Writer {
    w: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    _mgr: IMFDXGIDeviceManager,
    path: PathBuf,
    /// The encoder's sequence header (Annex B SPS/PPS) at BeginWriting,
    /// which the MP4 sink writes into avcC.
    header: Option<Vec<u8>>,
    tapped: Option<Arc<parking_lot::Mutex<crate::sink_tap::Tapped>>>,
}
#[cfg(windows)]
unsafe impl Send for Writer {}

#[cfg(windows)]
pub struct HwEncoder {
    tx: Option<Sender<Msg>>,
    thread: Option<JoinHandle<Result<()>>>,
    failed: Arc<AtomicBool>,
    fail_reason: Arc<parking_lot::Mutex<Option<String>>>,
    consumed: Arc<AtomicU64>,
    pub cfg: EncoderConfig,
    audio_samples_sent: u64,
    pub frames_sent: u64,
    frame_dur: i64,
}

#[cfg(windows)]
/// Allocator callback of an `IMFTrackedSample`: MF has released the sample,
/// so the ring texture inside it may be overwritten.
#[implement(IMFAsyncCallback)]
struct Release(SlotFlag);

#[cfg(windows)]
impl IMFAsyncCallback_Impl for Release_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn Invoke(&self, _r: windows::core::Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        self.0.store(0, Ordering::Release);
        Ok(())
    }
}

#[cfg(windows)]
fn mf_start() -> Result<()> {
    use std::sync::OnceLock;
    static STARTED: OnceLock<bool> = OnceLock::new();
    let ok = *STARTED.get_or_init(|| unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok()
    });
    if ok { Ok(()) } else { Err(anyhow!("Media Foundation unavailable")) }
}

#[cfg(windows)]
fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

pub const VENDOR_AMD: u32 = 0x1002;

/// Encoder settings that depend on the graphics card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwTuning {
    /// MF_LOW_LATENCY and CODECAPI_AVEncCommonLowLatency.
    pub low_latency: bool,
    /// Constrained Baseline instead of Main.
    pub baseline: bool,
    /// Watch the encoder's output on its way to the MP4 sink (`sink_tap`), so
    /// the avcC can be checked against, and if need be rewritten with, the
    /// SPS/PPS the encoder sends with its first keyframe. The MP4 sink itself
    /// always drops those and writes the encoder's reported header instead.
    pub tap: bool,
}

impl HwTuning {
    /// AMD's encoder wrote footage nothing could decode with low latency on
    /// and Main profile (issue #2), while the Standard engine (Constrained
    /// Baseline, no low latency) plays on the same card: AMD gets the
    /// Standard engine's settings, and its output is watched.
    pub fn for_vendor(vendor: u32) -> Self {
        if vendor == VENDOR_AMD {
            Self { low_latency: false, baseline: true, tap: true }
        } else {
            Self { low_latency: true, baseline: false, tap: false }
        }
    }

    /// Applies a comma-separated override list (the FR_HW_TUNING test hook):
    /// `amd` starts from AMD's settings, then `low-latency` / `no-low-latency`,
    /// `baseline` / `main`, `tap` / `no-tap` set single values.
    pub fn with_overrides(vendor: u32, spec: &str) -> Self {
        let words: Vec<&str> = spec.split(',').map(str::trim).filter(|w| !w.is_empty()).collect();
        let mut t = Self::for_vendor(if words.contains(&"amd") { VENDOR_AMD } else { vendor });
        for w in words {
            match w {
                "low-latency" => t.low_latency = true,
                "no-low-latency" => t.low_latency = false,
                "baseline" => t.baseline = true,
                "main" => t.baseline = false,
                "tap" => t.tap = true,
                "no-tap" => t.tap = false,
                _ => {}
            }
        }
        t
    }

    pub fn describe(&self) -> String {
        format!(
            "low latency {}, {}{}",
            if self.low_latency { "on" } else { "off" },
            if self.baseline { "Constrained Baseline" } else { "Main" },
            if self.tap { ", output watched" } else { "" }
        )
    }
}

#[cfg(windows)]
/// PCI vendor id of the device's graphics card.
fn vendor_of(device: &ID3D11Device) -> u32 {
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    unsafe { device.cast::<IDXGIDevice>().and_then(|d| d.GetAdapter()).and_then(|a| a.GetDesc()).map(|d| d.VendorId).unwrap_or(0) }
}

#[cfg(windows)]
unsafe fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        Ok(t)
    }
}

#[cfg(windows)]
/// The transforms the sink writer put in front of the file for `stream`:
/// each one's role and name, and the encoder's output headers.
unsafe fn describe_chain(w: &IMFSinkWriter, stream: u32, header: Option<&[u8]>) -> String {
    unsafe {
        let Ok(ex) = w.cast::<IMFSinkWriterEx>() else { return "transforms unknown".into() };
        let mut parts = Vec::new();
        for i in 0..8u32 {
            let mut cat = GUID::zeroed();
            let mut t: Option<IMFTransform> = None;
            if ex.GetTransformForStream(stream, i, Some(&mut cat), &mut t).is_err() {
                break;
            }
            let Some(t) = t else { break };
            let role = if cat == MFT_CATEGORY_VIDEO_ENCODER {
                "encoder"
            } else if cat == MFT_CATEGORY_VIDEO_PROCESSOR {
                "processor"
            } else {
                "transform"
            };
            let attrs = t.GetAttributes().ok();
            let name = attrs.as_ref().and_then(|a| attr_string(a, &MFT_FRIENDLY_NAME_Attribute)).unwrap_or_else(|| "unnamed".into());
            let hw = attrs.as_ref().is_some_and(|a| a.GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute).is_ok());
            let mut d = format!("{role} \"{name}\"{}", if hw { " (hardware)" } else { "" });
            if role == "encoder" {
                match t.GetOutputCurrentType(0) {
                    Ok(o) => {
                        let prof = o.GetUINT32(&MF_MT_MPEG2_PROFILE).map(|v| v.to_string()).unwrap_or("?".into());
                        let lvl = o.GetUINT32(&MF_MT_MPEG2_LEVEL).map(|v| v.to_string()).unwrap_or("?".into());
                        let seq = header.map(|h| format!("{} bytes {}", h.len(), crate::mp4info::hex(h))).unwrap_or("missing".into());
                        d += &format!(", output profile {prof} level {lvl}, sequence header {seq}");
                    }
                    Err(e) => d += &format!(", output type unavailable ({e})"),
                }
            }
            parts.push(d);
        }
        if parts.is_empty() { "no transforms reported".into() } else { parts.join(" -> ") }
    }
}

#[cfg(windows)]
/// The H.264 encoder the sink writer put in front of `stream`.
unsafe fn encoder_of(w: &IMFSinkWriter, stream: u32) -> Option<IMFTransform> {
    unsafe {
        let ex = w.cast::<IMFSinkWriterEx>().ok()?;
        for i in 0..8u32 {
            let mut cat = GUID::zeroed();
            let mut t: Option<IMFTransform> = None;
            ex.GetTransformForStream(stream, i, Some(&mut cat), &mut t).ok()?;
            if cat == MFT_CATEGORY_VIDEO_ENCODER {
                return t;
            }
        }
        None
    }
}

#[cfg(windows)]
/// The encoder's current sequence header (`MF_MT_MPEG_SEQUENCE_HEADER`).
unsafe fn encoder_header(w: &IMFSinkWriter, stream: u32) -> Option<Vec<u8>> {
    unsafe {
        let o = encoder_of(w, stream)?.GetOutputCurrentType(0).ok()?;
        let n = o.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? as usize;
        let mut b = vec![0u8; n];
        o.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).ok()?;
        Some(b)
    }
}

#[cfg(windows)]
unsafe fn attr_string(a: &IMFAttributes, key: &GUID) -> Option<String> {
    unsafe {
        let n = a.GetStringLength(key).ok()? as usize;
        let mut buf = vec![0u16; n + 1];
        a.GetString(key, &mut buf, None).ok()?;
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

#[cfg(windows)]
unsafe fn audio_type(subtype: &GUID, bytes_per_sec: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
        Ok(t)
    }
}

#[cfg(windows)]
impl HwEncoder {
    pub fn new(path: &Path, cfg: EncoderConfig, device: &ID3D11Device) -> Result<Self> {
        mf_start()?;
        // Test hook for the fallback path: FR_HW_FORCE_FAIL=create|write.
        let force = std::env::var("FR_HW_FORCE_FAIL").unwrap_or_default();
        if force == "create" {
            return Err(anyhow!("forced failure (FR_HW_FORCE_FAIL=create)"));
        }
        let fail_after = if force == "write" { Some(90u64) } else { None };
        let gop = (cfg.fps * 2).max(1);
        let tuning = HwTuning::with_overrides(vendor_of(device), &std::env::var("FR_HW_TUNING").unwrap_or_default());
        let writer = unsafe {
            // MF's workers use the device's immediate context alongside capture.
            if let Ok(mt) = device.GetImmediateContext().and_then(|c| c.cast::<ID3D11Multithread>()) {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).context("MFCreateDXGIDeviceManager")?;
            let mgr = mgr.ok_or_else(|| anyhow!("no device manager"))?;
            mgr.ResetDevice(device, token).context("device manager ResetDevice (device lacks video support?)")?;

            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 6)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &mgr)?;
            if tuning.low_latency {
                attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
            }
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;

            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let abs = std::path::absolute(path)?;
            let out = video_type(&MFVideoFormat_H264, cfg.out_width, cfg.out_height, cfg.fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
            let profile = if tuning.baseline { eAVEncH264VProfile_Base } else { eAVEncH264VProfile_Main };
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
            out.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, gop)?;
            let aout = if cfg.audio {
                let a = audio_type(&MFAudioFormat_AAC, 20_000)?;
                a.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                Some(a)
            } else {
                None
            };
            // Watched output: the MP4 sink is made here (video stream 0, audio
            // 1) and the encoder's frames pass through `sink_tap` on the way.
            let (w, tapped) = if tuning.tap {
                let bs = MFCreateFile(MF_ACCESSMODE_READWRITE, MF_OPENMODE_DELETE_IF_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(abs.as_os_str())).context("MFCreateFile")?;
                let mp4 = MFCreateMPEG4MediaSink(&bs, &out, aout.as_ref()).context("MFCreateMPEG4MediaSink")?;
                let (sink, seen) = crate::sink_tap::tap(mp4).context("sink tap")?;
                (MFCreateSinkWriterFromMediaSink(&sink, &attrs).context("MFCreateSinkWriterFromMediaSink")?, Some(seen))
            } else {
                (MFCreateSinkWriterFromURL(&HSTRING::from(abs.as_os_str()), None, &attrs).context("MFCreateSinkWriterFromURL")?, None)
            };
            let video = if tuning.tap { 0 } else { w.AddStream(&out).context("AddStream(h264)")? };
            let vin = video_type(&MFVideoFormat_ARGB32, cfg.src_width, cfg.src_height, cfg.fps)?;
            // Hand the encoder its settings before the input type locks it in.
            let enc_attrs = {
                let mut a = None;
                MFCreateAttributes(&mut a, 4)?;
                let a = a.unwrap();
                a.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32)?;
                a.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop)?;
                a.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
                if tuning.low_latency {
                    a.SetUINT32(&CODECAPI_AVEncCommonLowLatency, 1)?;
                }
                a
            };
            w.SetInputMediaType(video, &vin, &enc_attrs).context("SetInputMediaType(video BGRA)")?;
            // Belt and braces: B-frames caused WebView2 playback jitter.
            let mut codec: Option<ICodecAPI> = None;
            if w.GetServiceForStream(video, &GUID::zeroed(), &ICodecAPI::IID, &mut codec as *mut _ as *mut *mut core::ffi::c_void).is_ok() {
                if let Some(c) = codec {
                    let _ = c.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                    let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop));
                    let _ = c.SetValue(&CODECAPI_AVEncCommonRateControlMode, &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
                    if tuning.low_latency {
                        let _ = c.SetValue(&CODECAPI_AVEncCommonLowLatency, &VARIANT::from(true));
                    }
                }
            }

            let audio = if let Some(aout) = &aout {
                let s = if tuning.tap { 1 } else { w.AddStream(aout).context("AddStream(aac)")? };
                let ain = audio_type(&MFAudioFormat_PCM, AUDIO_RATE * AUDIO_BLOCK)?;
                ain.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_BLOCK)?;
                w.SetInputMediaType(s, &ain, None).context("SetInputMediaType(pcm)")?;
                Some(s)
            } else {
                None
            };
            w.BeginWriting().context("BeginWriting")?;
            let header = encoder_header(&w, video);
            // Once per run: what Windows built, for diagnosing footage that
            // doesn't play on some graphics cards (issues #1, #2).
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log::info!(
                    "hardware encoder: {}x{} -> {}x{} @{} fps, {} bps, {}; {}",
                    cfg.src_width,
                    cfg.src_height,
                    cfg.out_width,
                    cfg.out_height,
                    cfg.fps,
                    cfg.bitrate,
                    tuning.describe(),
                    describe_chain(&w, video, header.as_deref())
                );
            }
            Writer { w, video, audio, _mgr: mgr, path: abs, header, tapped }
        };

        let (tx, rx) = unbounded::<Msg>();
        let failed = Arc::new(AtomicBool::new(false));
        let fail_reason = Arc::new(parking_lot::Mutex::new(None));
        let consumed = Arc::new(AtomicU64::new(0));
        let (f2, r2, c2) = (failed.clone(), fail_reason.clone(), consumed.clone());
        let thread = std::thread::Builder::new().name("hw-encode".into()).spawn(move || -> Result<()> {
            let r = run_writer(writer, rx, &c2, fail_after, &f2, &r2);
            if let Err(e) = &r {
                f2.store(true, Ordering::Relaxed);
                *r2.lock() = Some(format!("{e:#}"));
                log::error!("hardware encoder failed: {e:#}");
            }
            r
        })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            failed,
            fail_reason,
            consumed,
            cfg,
            audio_samples_sent: 0,
            frames_sent: 0,
            frame_dur: 10_000_000 / cfg.fps.max(1) as i64,
        })
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn fail_reason(&self) -> Option<String> {
        self.fail_reason.lock().clone()
    }

    /// Frames handed over but not yet written.
    pub fn queued(&self) -> u64 {
        self.frames_sent.saturating_sub(self.consumed.load(Ordering::Relaxed))
    }

    /// `ts_100ns` is relative to the chunk start. `slot` must be > 0 (queued);
    /// it's cleared once Media Foundation lets go of the texture.
    pub fn send_frame(&mut self, tex: &ID3D11Texture2D, ts_100ns: i64, slot: SlotFlag) -> Result<()> {
        if self.failed() {
            return Err(anyhow!("hardware encoder failed"));
        }
        let tx = self.tx.as_ref().ok_or_else(|| anyhow!("encoder closed"))?;
        tx.send(Msg::Video(SendTex(tex.clone()), ts_100ns.max(0), self.frame_dur, slot)).map_err(|_| anyhow!("encoder closed"))?;
        self.frames_sent += 1;
        Ok(())
    }

    pub fn send_audio(&mut self, pcm: Vec<u8>) -> Result<()> {
        if !self.cfg.audio || pcm.is_empty() {
            return Ok(());
        }
        let ts = self.audio_position_100ns();
        let n = (pcm.len() / AUDIO_BLOCK as usize) as u64;
        self.audio_samples_sent += n;
        let dur = (n as i128 * 10_000_000 / AUDIO_RATE as i128) as i64;
        let tx = self.tx.as_ref().ok_or_else(|| anyhow!("encoder closed"))?;
        tx.send(Msg::Audio(pcm, ts, dur)).map_err(|_| anyhow!("encoder closed"))?;
        Ok(())
    }

    pub fn audio_position_100ns(&self) -> i64 {
        (self.audio_samples_sent as i128 * 10_000_000 / AUDIO_RATE as i128) as i64
    }

    pub fn finish(mut self) -> Result<()> {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            t.join().map_err(|_| anyhow!("hw-encode thread panicked"))??;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for HwEncoder {
    fn drop(&mut self) {
        drop(self.tx.take());
    }
}

#[cfg(windows)]
fn run_writer(
    wr: Writer,
    rx: Receiver<Msg>,
    consumed: &AtomicU64,
    fail_after: Option<u64>,
    failed: &AtomicBool,
    reason: &parking_lot::Mutex<Option<String>>,
) -> Result<()> {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut err = None;
    while let Ok(m) = rx.recv() {
        if err.is_some() {
            // Keep draining so capture never blocks; free slots straight away.
            if let Msg::Video(_, _, _, slot) = m {
                slot.store(0, Ordering::Release);
                consumed.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        let r = match m {
            Msg::Video(tex, ts, dur, slot) => {
                let r = if fail_after.is_some_and(|n| consumed.load(Ordering::Relaxed) >= n) {
                    Err(anyhow!("forced failure (FR_HW_FORCE_FAIL=write)"))
                } else {
                    unsafe { write_video(&wr, &tex.0, ts, dur, &slot) }
                };
                if r.is_err() {
                    slot.store(0, Ordering::Release);
                }
                consumed.fetch_add(1, Ordering::Relaxed);
                r
            }
            Msg::Audio(pcm, ts, dur) => match wr.audio {
                Some(s) => unsafe { write_audio(&wr.w, s, &pcm, ts, dur) },
                None => Ok(()),
            },
        };
        if let Err(e) = r {
            // Tell capture straight away so it cuts the chunk and falls back.
            *reason.lock() = Some(format!("{e:#}"));
            failed.store(true, Ordering::Relaxed);
            log::error!("hardware encoder failed mid-chunk: {e:#}");
            err = Some(e);
        }
    }
    if let Some(e) = err {
        unsafe {
            let _ = wr.w.Finalize();
        }
        return Err(e);
    }
    // The encoder's header now it has encoded: it may differ from the one the
    // MP4 sink took at BeginWriting.
    let late = unsafe { encoder_header(&wr.w, wr.video) };
    unsafe { wr.w.Finalize().context("Finalize")? };
    let tapped = wr.tapped.as_ref().map(|t| t.lock().clone());
    let mut headers: Vec<(&str, &[u8])> = Vec::new();
    if let Some(h) = &wr.header {
        headers.push(("at start", h));
    }
    if let Some(h) = late.as_deref().filter(|l| Some(*l) != wr.header.as_deref()) {
        headers.push(("after encoding", h));
    }
    static REPORTED: AtomicBool = AtomicBool::new(false);
    check_and_repair(&wr.path, &headers, tapped.as_ref(), !REPORTED.swap(true, Ordering::Relaxed));
    Ok(())
}

#[cfg(windows)]
/// Checks a finished chunk's parameter sets against its first frames and
/// what the encoder sent (`tapped`) or reported (`headers`), and rewrites the
/// avcC when it's wrong and the right parameter sets are known (see
/// `mp4info::check_params`). Logs the full parameter report when `verbose`,
/// or when anything doesn't fit.
pub fn check_and_repair(path: &Path, headers: &[(&str, &[u8])], tapped: Option<&crate::sink_tap::Tapped>, verbose: bool) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let info = crate::mp4info::inspect(path);
    if let Some(e) = &info.error {
        log::warn!("hardware chunk {name}: {e}");
        return;
    }
    let rep = crate::mp4info::check_params(&info, headers, tapped.map(|t| t.params.as_slice()).unwrap_or(&[]));
    if verbose || !rep.problems.is_empty() {
        let enc = tapped.map(|t| format!(", encoder's first frames' NALs {:?}", t.nals)).unwrap_or_default();
        log::info!("hardware stream parameters in {name}: first frame NALs {:?}{enc}\n  {}", info.first_nals, rep.lines.join("\n  "));
    }
    if !rep.problems.is_empty() {
        log::warn!("hardware stream parameters in {name} don't fit the frames: {}", rep.problems.join("; "));
    }
    let Some((from, sps, pps)) = rep.fix else { return };
    let r = crate::mp4info::build_avcc(&sps, &pps, info.nal_length_size.unwrap_or(4))
        .ok_or_else(|| "parameter sets too large".to_string())
        .and_then(|b| crate::mp4info::rewrite_avcc(path, &b));
    match r {
        Ok(()) => log::warn!("hardware chunk {name}: avcC rewritten with {from}"),
        Err(e) => log::error!("hardware chunk {name}: avcC couldn't be rewritten ({e})"),
    }
}

#[cfg(windows)]
unsafe fn write_video(wr: &Writer, tex: &ID3D11Texture2D, ts: i64, dur: i64, slot: &SlotFlag) -> Result<()> {
    unsafe {
        let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false).context("MFCreateDXGISurfaceBuffer")?;
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            let len = b2.GetContiguousLength()?;
            buf.SetCurrentLength(len)?;
        }
        let tracked = MFCreateTrackedSample().context("MFCreateTrackedSample")?;
        let cb: IMFAsyncCallback = Release(slot.clone()).into();
        tracked.SetAllocator(&cb, None)?;
        let sample: IMFSample = tracked.cast()?;
        drop(tracked);
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(ts)?;
        sample.SetSampleDuration(dur)?;
        wr.w.WriteSample(wr.video, &sample).context("WriteSample(video)")?;
        Ok(())
        // `sample` drops here; MF's own references keep it until it's done,
        // then the allocator callback frees the ring slot.
    }
}

#[cfg(windows)]
unsafe fn write_audio(w: &IMFSinkWriter, stream: u32, pcm: &[u8], ts: i64, dur: i64) -> Result<()> {
    unsafe {
        let buf = MFCreateMemoryBuffer(pcm.len() as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(pcm.as_ptr(), p, pcm.len());
        buf.Unlock()?;
        buf.SetCurrentLength(pcm.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(ts)?;
        s.SetSampleDuration(dur)?;
        w.WriteSample(stream, &s).context("WriteSample(audio)")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AMD gets the Standard engine's settings and its output watched;
    /// every other vendor keeps what it had.
    #[test]
    fn tuning_per_vendor() {
        let amd = HwTuning::for_vendor(VENDOR_AMD);
        assert_eq!(amd, HwTuning { low_latency: false, baseline: true, tap: true });
        for v in [0x10de, 0x8086, 0] {
            assert_eq!(HwTuning::for_vendor(v), HwTuning { low_latency: true, baseline: false, tap: false }, "{v:x}");
        }
        assert_eq!(HwTuning::with_overrides(0x10de, ""), HwTuning::for_vendor(0x10de));
        assert_eq!(HwTuning::with_overrides(0x10de, "amd"), amd);
        assert_eq!(HwTuning::with_overrides(0x10de, "tap, no-low-latency"), HwTuning { low_latency: false, baseline: false, tap: true });
        assert_eq!(HwTuning::with_overrides(VENDOR_AMD, "main,low-latency"), HwTuning { low_latency: true, baseline: false, tap: true });
        assert_eq!(amd.describe(), "low latency off, Constrained Baseline, output watched");
    }
}

#[cfg(windows)]
#[cfg(test)]
mod sink_tests {
    use super::*;
    use crate::mp4info::{annexb_units, inspect, nal_units, raw_frames};

    /// Writes 2 s of a moving pattern at 320x240 with Microsoft's software
    /// H.264 encoder in `profile`.
    fn write_sw_mp4(path: &Path, profile: eAVEncH264VProfile) {
        let (w, h, fps) = (320u32, 240u32, 30u32);
        mf_start().unwrap();
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1).unwrap();
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0).unwrap();
            let wr = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs).unwrap();
            let out = video_type(&MFVideoFormat_H264, w, h, fps).unwrap();
            out.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32).unwrap();
            out.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, fps).unwrap();
            let s = wr.AddStream(&out).unwrap();
            wr.SetInputMediaType(s, &video_type(&MFVideoFormat_NV12, w, h, fps).unwrap(), None).unwrap();
            wr.BeginWriting().unwrap();
            let size = (w * h * 3 / 2) as usize;
            for i in 0..(fps * 2) as i64 {
                let buf = MFCreateMemoryBuffer(size as u32).unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                for k in 0..size {
                    *p.add(k) = ((k as i64 * 7 + i * 13) % 200) as u8 + 20;
                }
                buf.Unlock().unwrap();
                buf.SetCurrentLength(size as u32).unwrap();
                let smp = MFCreateSample().unwrap();
                smp.AddBuffer(&buf).unwrap();
                smp.SetSampleTime(i * 10_000_000 / fps as i64).unwrap();
                smp.SetSampleDuration(10_000_000 / fps as i64).unwrap();
                wr.WriteSample(s, &smp).unwrap();
            }
            wr.Finalize().unwrap();
        }
    }

    fn annexb(units: &[&[u8]]) -> Vec<u8> {
        units.iter().flat_map(|u| [&[0u8, 0, 0, 1][..], u].concat()).collect()
    }

    /// Writes already-encoded frames (Annex B, as an encoder hands them over)
    /// through a sink writer into an MP4 sink whose media type carries
    /// `header`, the way the sink writer passes on an encoder's reported
    /// header. With `tap` the frames go through `sink_tap` and what it saw is returned.
    fn write_encoded(path: &Path, frames: &[Vec<u8>], header: &[u8], tap: bool) -> Option<crate::sink_tap::Tapped> {
        mf_start().unwrap();
        unsafe {
            let t = video_type(&MFVideoFormat_H264, 320, 240, 30).unwrap();
            t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, header).unwrap();
            let bs = MFCreateFile(MF_ACCESSMODE_READWRITE, MF_OPENMODE_DELETE_IF_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(path.as_os_str())).unwrap();
            let mp4 = MFCreateMPEG4MediaSink(&bs, &t, None).unwrap();
            let (sink, seen) = if tap {
                let (s, seen) = crate::sink_tap::tap(mp4).unwrap();
                (s, Some(seen))
            } else {
                (mp4, None)
            };
            let wr = MFCreateSinkWriterFromMediaSink(&sink, None).unwrap();
            wr.SetInputMediaType(0, &t, None).unwrap();
            wr.BeginWriting().unwrap();
            for (i, b) in frames.iter().enumerate() {
                let buf = MFCreateMemoryBuffer(b.len() as u32).unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len());
                buf.Unlock().unwrap();
                buf.SetCurrentLength(b.len() as u32).unwrap();
                let smp = MFCreateSample().unwrap();
                smp.AddBuffer(&buf).unwrap();
                smp.SetSampleTime(i as i64 * 333_333).unwrap();
                smp.SetSampleDuration(333_333).unwrap();
                let key = annexb_units(b).iter().any(|u| u[0] & 0x1f == 5);
                smp.SetUINT32(&MFSampleExtension_CleanPoint, key as u32).unwrap();
                wr.WriteSample(0, &smp).unwrap();
            }
            wr.Finalize().unwrap();
            let _ = bs.Close(); // the MP4 sink closes it at Finalize
            seen.map(|s| s.lock().clone())
        }
    }

    /// Issue #2 end to end, without an AMD card: an encoder reports one
    /// sequence header and encodes with other parameter sets, sent in-band
    /// with its keyframes. Media Foundation's MP4 sink writes the reported
    /// header into avcC and drops the in-band ones, so nothing decodes. The
    /// tap sees the in-band ones and the avcC is rewritten with them.
    #[test]
    fn wrong_reported_header_is_repaired() {
        let dir = std::env::temp_dir().join(format!("fr-header-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The real stream: Constrained Baseline (CAVLC). The wrong header:
        // the same encoder's in Main profile (CABAC), same size.
        let (real, other) = (dir.join("real.mp4"), dir.join("main.mp4"));
        write_sw_mp4(&real, eAVEncH264VProfile_Base);
        write_sw_mp4(&other, eAVEncH264VProfile_Main);
        let (ri, oi) = (inspect(&real), inspect(&other));
        assert_ne!(ri.avcc_pps, oi.avcc_pps);
        let wrong = annexb(&[&oi.avcc_sps[0], &oi.avcc_pps[0]]);
        // Frames as the encoder would hand them over: SPS/PPS before each IDR.
        let frames: Vec<Vec<u8>> = raw_frames(&real)
            .iter()
            .map(|f| {
                let mut units: Vec<&[u8]> = nal_units(f, 4);
                if let Some(at) = units.iter().position(|u| u[0] & 0x1f == 5) {
                    units.splice(at..at, [ri.avcc_sps[0].as_slice(), ri.avcc_pps[0].as_slice()]);
                }
                annexb(&units)
            })
            .collect();

        // What Windows does with that: the reported header wins, in-band dropped.
        let plain = dir.join("plain.mp4");
        write_encoded(&plain, &frames, &wrong, false);
        let pi = inspect(&plain);
        assert_eq!((pi.avcc_sps.clone(), pi.avcc_pps.clone()), (oi.avcc_sps.clone(), oi.avcc_pps.clone()));
        assert!(!pi.first_nals.contains(&7) && !pi.first_nals.contains(&8), "{:?}", pi.first_nals);
        // The symptom in the issue #2 log.
        assert_eq!(crate::health::check_picture(&plain), Err("no frame could be decoded".to_string()));

        // Through the tap: the same broken file, then repaired.
        let tapped = dir.join("tapped.mp4");
        let seen = write_encoded(&tapped, &frames, &wrong, true).unwrap();
        assert_eq!(seen.params, vec![ri.avcc_sps[0].clone(), ri.avcc_pps[0].clone()]);
        assert_eq!(seen.frames, frames.len());
        assert!(crate::health::check_picture(&tapped).is_err());
        check_and_repair(&tapped, &[("at start", &wrong)], Some(&seen), false);
        let after = inspect(&tapped);
        assert_eq!((after.avcc_sps.clone(), after.avcc_pps.clone()), (ri.avcc_sps.clone(), ri.avcc_pps.clone()));
        assert!(after.param_problems.is_empty(), "{:?}", after.param_problems);
        assert_eq!(after.samples, frames.len());
        assert_eq!(crate::health::check_picture(&tapped), Ok(()));
        // A correct file is left alone.
        let before = std::fs::read(&tapped).unwrap();
        check_and_repair(&tapped, &[], Some(&seen), false);
        assert_eq!(std::fs::read(&tapped).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
