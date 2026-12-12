//! Linux side of `capture::start`: the game's window, captured by the
//! compositor itself, encoded on the GPU into 2-minute MP4 chunks.
//!
//! # Frame source: decided by probing Hyprland 0.57
//!
//! Hyprland advertises the standard window capture protocol
//! (`ext_image_copy_capture_manager_v1` with
//! `ext_foreign_toplevel_image_capture_source_manager_v1`) and
//! `hyprland_toplevel_mapping_manager_v1`, which maps a foreign-toplevel
//! handle to the window address `game::WindowId` already is. That makes the
//! compositor protocol (`hypr`) the source: no portal, no picker, no
//! permission dialog on any launch, and it keeps delivering for a window on a
//! workspace that isn't shown. Frames arrive as DMA-BUFs that go straight into
//! `vapostproc` (BGRx to NV12 and scaling on the GPU) and `vah264enc`.
//! xdg-desktop-portal's ScreenCast would need a one-time picker whose restore
//! token can't be relied on to find a window that is new at every launch, so
//! it is not used; `source::FrameSource` is the seam where it could be added.
//!
//! # Pieces
//!
//! * `hypr`: the frame source (Wayland protocol, GBM buffers).
//! * `encode`: one chunk's GStreamer pipeline (robust-muxed MP4, AAC audio).
//! * `ocr_tap`: converts only the sampled frames to CPU BGRA, off-thread.
//! * `Recorder` (here): upstream's chunk logic - rotation, pausing, audio
//!   interleaving, stats and events - driven by the source's frames.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, bounded};
use gstreamer as gst;

use super::{CaptureEvent, OCR_GRAB_INTERVAL_100NS, RecordConfig, Shared, chunk_name, disable_hw, hw_known_bad_in, hw_marker_path, out_size, wants_hw};
use crate::clock;
use crate::encoder::{AUDIO_BLOCK, AUDIO_RATE, EncoderConfig};
use crate::game::WindowId;
use crate::session::ChunkRef;
use crate::settings::{EncodePreset, Quality};

#[path = "capture/encode.rs"]
mod encode;
#[path = "capture/hypr.rs"]
mod hypr;
#[path = "capture/ocr_tap.rs"]
mod ocr_tap;
#[path = "capture/source.rs"]
mod source;
#[path = "capture/va.rs"]
mod va;

use encode::{ChunkEncoder, Engine};
use source::{End, Frame, FrameSink, FrameSource};

/// A repeated picture is sent when the window has delivered nothing for this
/// long, so the muxer keeps getting data (the index stays current and audio
/// isn't held back) while the picture is still.
const HEARTBEAT_100NS: i64 = 5_000_000;
/// How long `start` waits for the source to set up.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// The next chunk's encoder is prepared this long before the current one ends.
const PREPARE_AHEAD_100NS: i64 = 60_000_000;
/// How long a finished chunk waits for the audio up to its end before it is
/// closed anyway (the audio stopped coming).
const CLOSING_GRACE_100NS: i64 = 5_000_000;

/// The most the Standard (OpenH264, CPU) engine is asked to do: High, 1080p60.
/// Software encoding can't keep up with more in real time next to the game,
/// so Max is recorded as High when the GPU encoder isn't in use.
fn software_preset(p: EncodePreset) -> EncodePreset {
    let cap = Quality::High.preset();
    if p.height > cap.height || p.fps > cap.fps { cap } else { p }
}

/// A running window capture.
pub struct CaptureHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CaptureHandle {
    /// The capture has ended on its own (the window closed).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Ends the capture (the chunk being written is finished).
    pub fn stop(mut self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.join().map_err(|_| anyhow!("capture thread panicked"))?;
        }
        Ok(())
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts capturing `window` at up to `fps` frames a second into `shared`:
/// frames are encoded into chunks while `shared.want_record` is set, and
/// sampled for OCR. Returns once capture is running; the work is on its own
/// threads.
pub fn start(shared: Arc<Shared>, window: WindowId, _fps: u32) -> Result<CaptureHandle> {
    // The recording frame rate is read from `shared.config` per frame, so a
    // quality change applies at the next chunk; `fps` is not needed here.
    start_with(shared, Box::new(hypr::HyprSource::new(window)))
}

fn start_with(shared: Arc<Shared>, mut source: Box<dyn FrameSource>) -> Result<CaptureHandle> {
    crate::gst::init()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = bounded::<Result<(), String>>(1);
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            let mut rec = Recorder::new(shared.clone(), Some(ready_tx.clone()));
            let result = source.run(&stop2, &mut rec);
            // A failure before the source reported ready is `start`'s error.
            if let Err(e) = &result {
                let _ = ready_tx.try_send(Err(format!("{e:#}")));
            }
            rec.finish_active();
            rec.discard_prepared();
            drop(rec);
            match result {
                Ok(End::Stopped) => {}
                Ok(End::Closed) => {
                    let _ = shared.events.send(CaptureEvent::Closed);
                }
                Err(e) => {
                    log::error!("window capture ended: {e:#}");
                    let _ = shared.events.send(CaptureEvent::Error(format!("window capture: {e:#}")));
                    let _ = shared.events.send(CaptureEvent::Closed);
                }
            }
        })
        .context("spawn capture thread")?;
    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => Ok(CaptureHandle { stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(anyhow!(e))
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
            Err(anyhow!("window capture did not start in {} s", START_TIMEOUT.as_secs()))
        }
    }
}

/// The chunk being written.
struct Active {
    enc: ChunkEncoder,
    file: String,
    /// The first frame's time: the chunk's zero.
    t0: i64,
    /// The last frame's time (a repeat counts), for the chunk's end.
    last_ts: i64,
    /// The next PCM sample's time on the `clock` timeline.
    audio_cursor: i64,
}

impl Active {
    /// Where the audio sent so far ends on the `clock` timeline. The audio
    /// starts one AAC delay after the first picture: the decoder's delay then
    /// puts each sound at its picture.
    fn audio_end(&self) -> i64 {
        self.t0 + self.enc.audio_delay_100ns + self.enc.audio_position_100ns()
    }

    /// Sends one packet of the game's audio, keeping the chunk's audio
    /// gapless: what is already covered is cut off, a hole is filled with
    /// silence.
    fn take_audio(&mut self, mut p: crate::audio::AudioPacket) {
        if !self.enc.cfg.audio {
            return;
        }
        let dur = p.duration_100ns();
        if p.qpc_100ns + dur <= self.audio_cursor {
            return; // entirely before the chunk / already covered
        }
        if p.qpc_100ns < self.audio_cursor {
            let skip = ((self.audio_cursor - p.qpc_100ns) * AUDIO_RATE as i64 / 10_000_000) as usize * AUDIO_BLOCK as usize;
            p.pcm.drain(..skip.min(p.pcm.len()));
        } else if p.qpc_100ns > self.audio_cursor + 200_000 {
            let gap = ((p.qpc_100ns - self.audio_cursor) * AUDIO_RATE as i64 / 10_000_000) as usize;
            let _ = self.enc.send_audio(vec![0u8; gap * AUDIO_BLOCK as usize]);
        }
        let _ = self.enc.send_audio(p.pcm);
        self.audio_cursor = self.audio_end();
    }
}

/// A chunk whose pictures are done but which still takes audio. The game's
/// audio reaches us about 60 ms after its time, so at a rollover the old
/// chunk's last sounds are still on their way; they belong to it, and are
/// split off from the new chunk's at `until`.
struct Closing {
    a: Active,
    /// When the chunk was retired.
    since: i64,
    /// Where the chunk's audio ends on the `clock` timeline: the next chunk's
    /// first picture. The AAC delay then makes the decoded sound as long as
    /// the pictures, and the next chunk's own delay (its sound begins that
    /// long after its first picture) covers the rest of the join. None until
    /// that picture comes (a rotation that no picture caused).
    until: Option<i64>,
}

/// What a prepared encoder was built for.
type Prepared = Result<(ChunkEncoder, String)>;

/// The last picture sent, kept to repeat it. Holding it keeps its GPU buffer
/// out of the pool, which is sized for that.
struct Last {
    buffer: gst::Buffer,
}

struct Recorder {
    shared: Arc<Shared>,
    ready: Option<crossbeam_channel::Sender<Result<(), String>>>,
    gpu: Option<va::Elements>,
    ocr: Option<ocr_tap::OcrTap>,
    active: Option<Active>,
    /// The previous chunk, until its last audio has arrived.
    closing: Option<Closing>,
    prepared: Option<Receiver<Prepared>>,
    /// Size and caps of the frames the encoder was built for.
    src: Option<(u32, u32, gst::Caps)>,
    last: Option<Last>,
    /// Time of the last real picture handed to the encoder.
    last_push: i64,
    /// Time of the last picture taken for recording.
    last_kept: i64,
    last_ocr: i64,
    last_perf: i64,
    fail_backoff_until: i64,
    /// The preset was reduced for the Standard engine and the user was told.
    cap_warned: bool,
}

fn chunk_age(a: &Active, now: i64) -> i64 {
    now - a.t0
}

impl Recorder {
    fn new(shared: Arc<Shared>, ready: Option<crossbeam_channel::Sender<Result<(), String>>>) -> Self {
        Self { shared, ready, gpu: None, ocr: None, active: None, closing: None, prepared: None, src: None, last: None, last_push: 0, last_kept: 0, last_ocr: 0, last_perf: 0, fail_backoff_until: 0, cap_warned: false }
    }

    /// The engine for a new chunk: Hardware where wanted and possible.
    fn engine(&self, cfg: &RecordConfig) -> Engine {
        match (&self.gpu, wants_hw(&self.shared, cfg)) {
            (Some(va), true) => Engine::Hardware(va.clone()),
            (va, _) => Engine::Standard(va.clone()),
        }
    }

    /// The settings in force: the preset is held to `software_preset` while
    /// the Standard engine is the one in use (the Hardware engine unavailable
    /// or failed, or Standard chosen), and the user is told once, the way an
    /// engine fallback is reported.
    fn effective(&mut self, mut cfg: RecordConfig) -> RecordConfig {
        if wants_hw(&self.shared, &cfg) && self.gpu.is_some() {
            self.cap_warned = false;
            return cfg;
        }
        let capped = software_preset(cfg.preset);
        if capped.height != cfg.preset.height || capped.fps != cfg.preset.fps {
            if !self.cap_warned {
                self.cap_warned = true;
                let why = format!("The Standard capture engine can't record {}p{} in real time: recording at {}p{} instead", cfg.preset.height, cfg.preset.fps, capped.height, capped.fps);
                log::warn!("{why}");
                let _ = self.shared.events.send(CaptureEvent::Error(why));
            }
            cfg.preset = capped;
        }
        cfg
    }

    fn hw_key(&self) -> String {
        self.gpu.as_ref().and_then(|va| gst::ElementFactory::find(&va.h264enc)).and_then(|f| f.metadata("long-name").map(str::to_string)).unwrap_or_else(|| "no video encoder".into())
    }

    /// Ends the chunk being written, and the previous one still waiting for
    /// its audio.
    fn finish_active(&mut self) {
        self.close_closing();
        let Some(a) = self.active.take() else { return };
        self.report_chunk(&a);
        self.finish_chunk(a);
    }

    /// Ends the chunk being written at a rollover, where the next one begins
    /// (at `ts`, if a picture caused it): it stays open for the audio up to
    /// there, which arrives late.
    fn retire_active(&mut self, ts: Option<i64>) {
        self.close_closing();
        let Some(a) = self.active.take() else { return };
        if !a.enc.cfg.audio || a.enc.failed() {
            self.report_chunk(&a);
            self.finish_chunk(a);
            return;
        }
        self.report_chunk(&a);
        let until = ts;
        self.closing = Some(Closing { a, since: clock::qpc_100ns(), until });
    }

    fn close_closing(&mut self) {
        if let Some(c) = self.closing.take() {
            self.finish_chunk(c.a);
        }
    }

    /// Logs the chunk's numbers and marks recording as stopped (the next
    /// chunk's start sets it again).
    fn report_chunk(&mut self, a: &Active) {
        let frames = a.enc.frames_sent;
        let engine = if a.enc.hw { "hardware" } else { "standard" };
        let perf = self.shared.stats.summary(engine);
        self.shared.stats.reset();
        log::info!("chunk {}: {} frames encoded, {} dropped so far this run; perf {}", a.file, frames, self.shared.frames_dropped.load(Ordering::Relaxed), perf.line());
        *self.shared.last_perf.lock() = Some(perf);
        self.shared.recording.store(false, Ordering::Relaxed);
    }

    /// Completes the chunk's file off the capture thread and reports it.
    fn finish_chunk(&mut self, a: Active) {
        let events = self.shared.events.clone();
        let start_ms = clock::qpc_to_epoch_ms(a.t0);
        let end_ms = clock::qpc_to_epoch_ms(a.last_ts);
        let path = self.shared.config.lock().chunks_dir.join(&a.file);
        let frames = a.enc.frames_sent;
        let was_hw = a.enc.hw;
        let shared = self.shared.clone();
        // Finishing waits for the muxer; the capture thread must not.
        let spawned = std::thread::Builder::new().name("chunk-finish".into()).spawn(move || {
            let r = a.enc.finish();
            if was_hw && let Err(e) = &r {
                disable_hw(&shared, &format!("finalising chunk: {e:#}"));
            }
            if was_hw && r.is_ok() && frames > 1 {
                // On the CPU: a GPU decode next to the encoder made it drop pictures.
                let (t, cpu0) = (std::time::Instant::now(), crate::platform::process_cpu_100ns());
                crate::footage::with_cpu_decoder(|| super::check_hw_chunk(&shared, &path));
                if t.elapsed() > Duration::from_millis(50) {
                    log::info!("hardware footage check of {} took {} ms ({} ms process CPU meanwhile)", a.file, t.elapsed().as_millis(), (crate::platform::process_cpu_100ns() - cpu0) / 10_000);
                }
            }
            match r {
                Ok(()) if frames > 1 => {
                    let _ = events.send(CaptureEvent::ChunkFinished(ChunkRef { file: a.file, start_ms, end_ms }));
                }
                Ok(()) => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => {
                    let _ = events.send(CaptureEvent::Error(format!("finalising {}: {e:#}", a.file)));
                    // Keep partial files only if they have content.
                    if std::fs::metadata(&path).map(|m| m.len() < 4096).unwrap_or(true) {
                        let _ = std::fs::remove_file(&path);
                    } else {
                        let _ = events.send(CaptureEvent::ChunkFinished(ChunkRef { file: a.file, start_ms, end_ms }));
                    }
                }
            }
        });
        if let Err(e) = spawned {
            log::error!("could not start the chunk finisher: {e}");
        }
    }

    /// Builds the encoder for a new chunk and names its file.
    fn make_encoder(shared: &Shared, engine: Engine, cfg: &RecordConfig, w: u32, h: u32, caps: &gst::Caps) -> Prepared {
        let (ow, oh) = out_size(w, h, cfg.preset.height);
        let ecfg = EncoderConfig { src_width: w, src_height: h, out_width: ow, out_height: oh, fps: cfg.preset.fps, bitrate: cfg.preset.bitrate, audio: cfg.audio };
        if engine.is_hw() {
            let name = chunk_name();
            let path = cfg.chunks_dir.join(&name);
            match ChunkEncoder::new(&path, ecfg, &engine, caps, cfg.chunk_seconds) {
                Ok(enc) => return Ok((enc, name)),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    disable_hw(shared, &format!("{e:#}"));
                }
            }
        }
        // The Hardware engine failed just now: the software one gets the
        // reduced preset, as `effective` will hold it from here on.
        let preset = software_preset(cfg.preset);
        let (ow, oh) = out_size(w, h, preset.height);
        let ecfg = EncoderConfig { out_width: ow, out_height: oh, fps: preset.fps, bitrate: preset.bitrate, ..ecfg };
        let va = match engine {
            Engine::Hardware(va) => Some(va),
            Engine::Standard(va) => va,
        };
        let name = chunk_name();
        let enc = ChunkEncoder::new(&cfg.chunks_dir.join(&name), ecfg, &Engine::Standard(va), caps, cfg.chunk_seconds)?;
        Ok((enc, name))
    }

    /// Sends the audio the engine has produced into the chunks, keeping each
    /// gapless and lined up with its first frame. Every sample goes to one
    /// chunk: the one whose time it falls in, the previous chunk taking what
    /// comes before the next one's start.
    fn feed_audio(&mut self, frame_rel_ts: i64) {
        while let Ok(p) = self.shared.audio_rx.try_recv() {
            self.route_audio(p);
        }
        if let Some(c) = &self.closing
            && (c.until.is_some_and(|u| c.a.audio_end() >= u - 1000) || clock::qpc_100ns() > c.until.unwrap_or(c.since).max(c.since) + CLOSING_GRACE_100NS)
        {
            self.close_closing();
        }
        let Some(a) = self.active.as_mut() else { return };
        if !a.enc.cfg.audio {
            return;
        }
        // Starvation guard: never let audio fall far behind video, or the muxer stalls.
        let behind = frame_rel_ts - (a.audio_end() - a.t0);
        if behind > 5_000_000 {
            let n = ((behind - 1_000_000) * AUDIO_RATE as i64 / 10_000_000) as usize;
            let _ = a.enc.send_audio(vec![0u8; n * AUDIO_BLOCK as usize]);
            a.audio_cursor = a.audio_end();
        }
    }

    /// Hands a packet to the chunk it belongs to, splitting it where the
    /// previous chunk's audio ends.
    fn route_audio(&mut self, mut p: crate::audio::AudioPacket) {
        if let Some(c) = self.closing.as_mut() {
            let Some(until) = c.until else {
                c.a.take_audio(p);
                return;
            };
            if p.qpc_100ns + p.duration_100ns() <= until {
                c.a.take_audio(p);
                return;
            }
            let head = ((until - p.qpc_100ns).max(0) * AUDIO_RATE as i64 / 10_000_000) as usize;
            let cut = (head * AUDIO_BLOCK as usize).min(p.pcm.len());
            let rest = p.pcm.split_off(cut);
            let rest_at = p.qpc_100ns + (cut as i64 / AUDIO_BLOCK as i64) * 10_000_000 / AUDIO_RATE as i64;
            if !p.pcm.is_empty() {
                c.a.take_audio(p);
            }
            self.close_closing();
            p = crate::audio::AudioPacket { qpc_100ns: rest_at, pcm: rest };
        }
        if let Some(a) = self.active.as_mut() {
            a.take_audio(p);
        }
    }

    /// Recording is off: close the chunk and discard what's pending.
    fn pause(&mut self) {
        self.finish_active();
        self.discard_prepared();
        self.last = None;
        while self.shared.audio_rx.try_recv().is_ok() {}
    }

    /// Drops an encoder prepared for a chunk that won't start, and its file.
    fn discard_prepared(&mut self) {
        let Some(rx) = self.prepared.take() else { return };
        let dir = self.shared.config.lock().chunks_dir.clone();
        // It may still be being built; wait for it off the capture thread.
        let _ = std::thread::Builder::new().name("chunk-discard".into()).spawn(move || {
            if let Ok(Ok((enc, file))) = rx.recv() {
                drop(enc);
                let _ = std::fs::remove_file(dir.join(file));
            }
        });
    }

    /// The OCR samples of a frame (independent of recording).
    fn sample_ocr(&mut self, f: &Frame) {
        let ts = f.ts_100ns;
        let stage = crate::overhead::Stage::from_u8(self.shared.test_stage.load(Ordering::Relaxed));
        let perf = stage.is_some() && ts - self.last_perf >= 10_000_000;
        let grab = stage.is_none_or(|s| s.grabs_frames()) && ts - self.last_ocr >= OCR_GRAB_INTERVAL_100NS;
        if !(perf || grab) || self.shared.ocr_tx.is_full() {
            return;
        }
        let Some(tap) = &self.ocr else { return };
        // The overhead test's "copies" stage pays for the download and drops the picture.
        let full = grab && stage.is_none_or(|s| s.reads_screen());
        if tap.offer(ocr_tap::Job { buffer: f.buffer.copy(), caps: f.caps.clone(), ts_100ns: ts, full, perf }) {
            if perf {
                self.last_perf = ts;
            }
            if grab {
                self.last_ocr = ts;
            }
        }
    }

    /// The recording path of a frame. True if the frame was handled by an
    /// active chunk, for the stats.
    fn record(&mut self, f: &Frame) -> bool {
        if !self.shared.want_record.load(Ordering::Relaxed) {
            self.pause();
            return false;
        }
        let (ts, w, h) = (f.ts_100ns, f.width, f.height);
        let wanted = self.shared.config.lock().clone();
        let cfg = self.effective(wanted);
        let interval = 10_000_000 / cfg.preset.fps.max(1) as i64;
        // The source paces its requests to about one picture per frame; one
        // that comes much sooner than that (the window made two quickly) is
        // left out so the recording keeps its rate.
        if ts < self.last_kept + interval / 2 {
            self.feed_audio(self.active.as_ref().map(|a| ts - a.t0).unwrap_or(0));
            return false;
        }
        self.last_kept = ts;

        // Rotate / restart conditions
        let cut = self.shared.cut_request.swap(false, Ordering::Relaxed);
        if let Some(a) = &self.active {
            let too_long = chunk_age(a, ts) >= cfg.chunk_seconds as i64 * 10_000_000;
            let ec = &a.enc.cfg;
            let resized = ec.src_width != w || ec.src_height != h;
            let settings_changed = ec.fps != cfg.preset.fps || ec.bitrate != cfg.preset.bitrate || ec.audio != cfg.audio;
            if too_long || resized || cut || settings_changed || a.enc.failed() {
                if a.enc.failed() {
                    if a.enc.hw {
                        disable_hw(&self.shared, &format!("failed mid-chunk: {}", a.enc.fail_reason().unwrap_or_default()));
                    }
                    let _ = self.shared.events.send(CaptureEvent::Error("encoder failed; restarting chunk".into()));
                    self.discard_prepared();
                }
                if resized || settings_changed {
                    self.discard_prepared();
                }
                self.retire_active(Some(ts));
            } else {
                self.prepare_next(&cfg, ts, w, h, &f.caps);
            }
        }

        if self.active.is_none() && !self.start_chunk(&cfg, f) {
            return false;
        }

        // The picture's buffer is shared with the OCR copy and the pool: send
        // a shallow copy, which owns its own timestamps.
        let Some(a) = self.active.as_mut() else { return false };
        // A picture taken before a repeat that has already gone out (the
        // compositor was slow to deliver it) would run time backwards.
        if ts <= a.last_ts && a.enc.frames_sent > 0 {
            self.feed_audio(ts - self.active.as_ref().map_or(ts, |a| a.t0));
            return false;
        }
        let rel = ts - a.t0;
        a.last_ts = ts;
        if let Err(e) = a.enc.send_frame(f.buffer.copy(), rel) {
            let _ = self.shared.events.send(CaptureEvent::Error(format!("send frame: {e:#}")));
            self.finish_active();
            return false;
        }
        self.last_push = ts;
        self.last = Some(Last { buffer: f.buffer.clone() });
        self.shared.frames_encoded.fetch_add(1, Ordering::Relaxed);
        self.feed_audio(rel);
        true
    }

    /// Prepares the next chunk's encoder off-thread near the end of this one,
    /// so the rotation doesn't stall the capture thread.
    fn prepare_next(&mut self, cfg: &RecordConfig, ts: i64, w: u32, h: u32, caps: &gst::Caps) {
        let Some(a) = &self.active else { return };
        if self.prepared.is_some() || chunk_age(a, ts) < cfg.chunk_seconds as i64 * 10_000_000 - PREPARE_AHEAD_100NS {
            return;
        }
        self.spawn_prepare(cfg, w, h, caps);
    }

    /// Builds the next chunk's encoder on its own thread. The file is named
    /// now, as upstream does when it prepares the next encoder a few seconds
    /// ahead; the chunk's recorded start and end are its first and last
    /// picture's times, not this name's.
    fn spawn_prepare(&mut self, cfg: &RecordConfig, w: u32, h: u32, caps: &gst::Caps) {
        let (tx, rx) = bounded(1);
        let (c2, sh, caps, engine) = (cfg.clone(), self.shared.clone(), caps.clone(), self.engine(cfg));
        let spawned = std::thread::Builder::new().name("chunk-prepare".into()).spawn(move || {
            let _ = tx.send(Self::make_encoder(&sh, engine, &c2, w, h, &caps));
        });
        if spawned.is_ok() {
            self.prepared = Some(rx);
        }
    }

    /// Starts a chunk at frame `f`. False if the encoder couldn't be made.
    fn start_chunk(&mut self, cfg: &RecordConfig, f: &Frame) -> bool {
        let now = clock::qpc_100ns();
        if now < self.fail_backoff_until {
            return false;
        }
        let want_hw = wants_hw(&self.shared, cfg) && self.gpu.is_some();
        // Building an encoder takes a few hundred milliseconds, which would
        // hold the source up and leave a hole at the start of the footage. So
        // when none is ready (the first chunk, or after a pause) it is built
        // off-thread while frames are skipped, and the chunk starts at the
        // first frame after it is ready.
        let made = match self.prepared.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(r)) => {
                self.prepared = None;
                r
            }
            Some(Err(crossbeam_channel::TryRecvError::Empty)) => return false,
            Some(Err(crossbeam_channel::TryRecvError::Disconnected)) | None => {
                self.prepared = None;
                self.spawn_prepare(cfg, f.width, f.height, &f.caps);
                return false;
            }
        };
        // A prepared encoder of the wrong engine (setting changed, or the
        // Hardware engine was disabled meanwhile) or size is discarded.
        let made = match made {
            Ok((enc, file)) if enc.hw != want_hw || enc.cfg.src_width != f.width || enc.cfg.src_height != f.height => {
                let path = cfg.chunks_dir.join(&file);
                drop(enc);
                let _ = std::fs::remove_file(path);
                self.spawn_prepare(cfg, f.width, f.height, &f.caps);
                return false;
            }
            r => r,
        };
        match made {
            Ok((enc, file)) => {
                let name = if enc.hw { "hardware" } else { "standard" };
                log::info!("chunk {file}: {name} engine");
                *self.shared.active_engine.lock() = name.to_string();
                self.shared.stats.reset();
                let ts = f.ts_100ns;
                let _ = self.shared.events.send(CaptureEvent::ChunkStarted { file: file.clone(), start_ms: clock::qpc_to_epoch_ms(ts) });
                self.src = Some((f.width, f.height, f.caps.clone()));
                let delay = enc.audio_delay_100ns;
                if let Some(c) = self.closing.as_mut() {
                    c.until.get_or_insert(ts);
                }
                self.active = Some(Active { enc, file, t0: ts, last_ts: ts, audio_cursor: ts + delay });
                self.shared.recording.store(true, Ordering::Relaxed);
                true
            }
            Err(e) => {
                self.fail_backoff_until = now + 50_000_000;
                let _ = self.shared.events.send(CaptureEvent::Error(format!("could not start encoder: {e:#}")));
                false
            }
        }
    }
}

impl FrameSink for Recorder {
    fn started(&mut self, gpu: Option<&Path>) {
        self.gpu = gpu.and_then(va::elements);
        let key = self.hw_key();
        *self.shared.hw_key.lock() = Some(key.clone());
        if hw_known_bad_in(&hw_marker_path(), &key) && wants_hw(&self.shared, &self.shared.config.lock()) {
            log::warn!("hardware capture engine skipped: its footage didn't play back on {key}");
            self.shared.hw_disabled.store(true, Ordering::Relaxed);
        }
        match ocr_tap::OcrTap::spawn(self.shared.clone(), gpu) {
            Ok(t) => self.ocr = Some(t),
            Err(e) => log::error!("OCR frames unavailable: {e:#}"),
        }
        if let Some(tx) = self.ready.take() {
            let _ = tx.try_send(Ok(()));
        }
    }

    fn frame(&mut self, f: Frame) {
        self.shared.last_frame_ms.store(clock::qpc_to_epoch_ms(f.ts_100ns), Ordering::Relaxed);
        self.sample_ocr(&f);
        let t_cb = std::time::Instant::now();
        if self.record(&f) {
            // Queue depth excluding the frame just handed over.
            let q = self.active.as_ref().map(|a| a.enc.queued().saturating_sub(1)).unwrap_or(0);
            self.shared.stats.frame(t_cb.elapsed().as_micros() as u64, 0, q);
        }
    }

    fn dropped(&mut self) {
        self.shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
        self.shared.stats.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Work that doesn't depend on a new picture: closing a chunk when
    /// recording stops, rotating a long one, and repeating the last picture
    /// while the window is still so the muxer keeps being fed.
    fn tick(&mut self) {
        if !self.shared.want_record.load(Ordering::Relaxed) {
            self.pause();
            return;
        }
        let now = clock::qpc_100ns();
        let chunk_len = self.shared.config.lock().chunk_seconds as i64 * 10_000_000;
        let Some(a) = &self.active else {
            if self.closing.is_some() {
                self.feed_audio(0);
            }
            return;
        };
        if chunk_age(a, now) >= chunk_len || a.enc.failed() {
            // The next real picture starts the new chunk.
            self.retire_active(None);
            return;
        }
        let rel = now - a.t0;
        if now - self.last_push >= HEARTBEAT_100NS
            && let Some(last) = &self.last
        {
            let buffer = last.buffer.copy();
            if let Some(a) = self.active.as_mut()
                && a.enc.send_frame(buffer, rel).is_ok()
            {
                a.last_ts = now;
                self.last_push = now;
                self.shared.stats.duplicated.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.feed_audio(rel);
    }

    fn interval_100ns(&self) -> i64 {
        // The frame time (the source asks the compositor a little earlier,
        // as upstream's minimum update interval, so a frame is never late for
        // its slot); while paused only the OCR rate is needed.
        if self.shared.want_record.load(Ordering::Relaxed) {
            let cfg = self.shared.config.lock();
            let preset = if wants_hw(&self.shared, &cfg) && self.gpu.is_some() { cfg.preset } else { software_preset(cfg.preset) };
            10_000_000 / preset.fps.max(1) as i64
        } else {
            OCR_GRAB_INTERVAL_100NS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioPacket;
    use crate::settings::{CaptureEngine, Quality};
    use parking_lot::Mutex;

    /// Frames from memory at a steady rate, with the pictures of
    /// `encode::tests`, for as long as `frames` lasts.
    struct Synthetic {
        frames: u32,
        fps: u32,
        /// Pictures sent so far.
        sent: Arc<std::sync::atomic::AtomicU32>,
    }

    impl FrameSource for Synthetic {
        fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<End> {
            sink.started(None);
            let period = Duration::from_micros(1_000_000 / self.fps as u64);
            let start = std::time::Instant::now();
            for i in 0..self.frames {
                if stop.load(Ordering::Relaxed) {
                    return Ok(End::Stopped);
                }
                let due = start + period * i;
                std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
                sink.frame(Frame { buffer: encode::tests::frame(i), caps: encode::tests::caps(), width: encode::tests::W, height: encode::tests::H, ts_100ns: clock::qpc_100ns() });
                self.sent.store(i + 1, Ordering::Relaxed);
                sink.tick();
            }
            Ok(End::Closed)
        }
    }

    fn shared(dir: &Path, chunk_seconds: u32) -> (Arc<Shared>, Receiver<CaptureEvent>, crossbeam_channel::Sender<AudioPacket>, Receiver<crate::capture::OcrFrame>) {
        let (ocr_tx, ocr_rx) = bounded(1);
        let (audio_tx, audio_rx) = bounded(2000);
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
        let mut preset = Quality::Low.preset();
        preset.height = 180;
        preset.bitrate = 1_000_000;
        let cfg = RecordConfig { preset, audio: true, chunk_seconds, chunks_dir: dir.to_path_buf(), engine: CaptureEngine::Standard };
        let s = Arc::new(Shared::new(cfg, ocr_tx, audio_rx, ev_tx));
        s.want_record.store(true, Ordering::Relaxed);
        (s, ev_rx, audio_tx, ocr_rx)
    }

    #[test]
    fn software_engine_is_held_to_high() {
        let max = Quality::Max.preset();
        let got = software_preset(max);
        assert_eq!((got.height, got.fps), (1080, 60));
        for q in [Quality::Low, Quality::Medium, Quality::High] {
            let p = q.preset();
            let got = software_preset(p);
            assert_eq!((got.height, got.fps, got.bitrate), (p.height, p.fps, p.bitrate), "{q:?} is left as it is");
        }
    }

    /// With no GPU encoder (Standard chosen, or Hardware failed) a Max
    /// setting is recorded as High and the user is told once through the
    /// event the Hardware fallback uses; the Hardware engine keeps Max.
    #[test]
    fn max_is_reduced_and_reported_when_software_encodes() {
        let dir = std::env::temp_dir().join("frl-cap-unused");
        let (shared, events, _audio_tx, _ocr_rx) = shared(&dir, 3);
        shared.config.lock().preset = Quality::Max.preset();
        let mut rec = Recorder::new(shared.clone(), None);
        let cfg = rec.effective(shared.config.lock().clone());
        assert_eq!((cfg.preset.height, cfg.preset.fps), (1080, 60));
        let _ = rec.effective(shared.config.lock().clone());
        let told: Vec<String> = events.try_iter().filter_map(|e| if let CaptureEvent::Error(m) = e { Some(m) } else { None }).collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("1440p120") && told[0].contains("1080p60"), "{}", told[0]);
        // The frame interval the source is told follows the reduced rate.
        assert_eq!(rec.interval_100ns(), 10_000_000 / 60);
        // Hardware chosen but unavailable (here: no GPU): the same.
        shared.config.lock().engine = CaptureEngine::Hardware;
        assert_eq!(rec.effective(shared.config.lock().clone()).preset.fps, 60);
    }

    /// The whole chain on a synthetic window: chunks rotate at the set length,
    /// each is a playable MP4 with video and audio, events and ChunkRefs match
    /// the files, and OCR frames arrive at about 3 a second.
    #[test]
    fn records_chunks_with_audio_and_ocr_frames() {
        let dir = std::env::temp_dir().join(format!("frl-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (shared, events, audio_tx, ocr_rx) = shared(&dir, 3);
        // Audio from the same clock, 10 ms packets.
        let stop_audio = Arc::new(AtomicBool::new(false));
        let sa = stop_audio.clone();
        // Silence with a 5 ms click at a known time, to check the sound lines up
        // with the picture (`FRL_KEEP_CHUNKS`, then look at the click's position).
        let click_at = clock::qpc_100ns() + 15_000_000;
        let audio = std::thread::spawn(move || {
            let mut t = clock::qpc_100ns();
            while !sa.load(Ordering::Relaxed) {
                let pcm: Vec<u8> = (0..480i64)
                    .flat_map(|n| {
                        let at = t + n * 10_000_000 / AUDIO_RATE as i64;
                        let v = if (click_at..click_at + 50_000).contains(&at) { (((at - click_at) as f32 / 1e7 * 1000.0 * std::f32::consts::TAU).sin() * 20000.0) as i16 } else { 0 };
                        [v.to_le_bytes(), v.to_le_bytes()].concat()
                    })
                    .collect();
                let _ = audio_tx.try_send(AudioPacket { qpc_100ns: t, pcm });
                t += 100_000;
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let h = start_with(shared.clone(), Box::new(Synthetic { frames: 150, fps: 30, sent: Default::default() })).unwrap();
        let mut ocr = 0;
        let mut chunks: Vec<ChunkRef> = Vec::new();
        let mut started = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut closed = false;
        while !closed && std::time::Instant::now() < deadline {
            while ocr_rx.try_recv().is_ok() {
                ocr += 1;
            }
            match events.recv_timeout(Duration::from_millis(100)) {
                Ok(CaptureEvent::ChunkStarted { file, start_ms }) => {
                    if started.is_empty() {
                        println!("click expected {} ms into the first chunk", clock::qpc_to_epoch_ms(click_at) - start_ms);
                    }
                    started.push(file)
                }
                Ok(CaptureEvent::ChunkFinished(c)) => chunks.push(c),
                Ok(CaptureEvent::Error(e)) => panic!("capture error: {e}"),
                Ok(CaptureEvent::Closed) => closed = true,
                Err(_) => {}
            }
        }
        assert!(closed, "the source ended, so Closed is reported");
        h.stop().unwrap();
        stop_audio.store(true, Ordering::Relaxed);
        audio.join().unwrap();
        while let Ok(ev) = events.recv_timeout(Duration::from_secs(5)) {
            if let CaptureEvent::ChunkFinished(c) = ev {
                chunks.push(c);
            }
            if chunks.len() >= started.len() {
                break;
            }
        }
        assert!(started.len() >= 2, "5 s at 3 s chunks rotates: {started:?}");
        assert_eq!(chunks.len(), started.len(), "every started chunk finishes");
        for c in &chunks {
            let idx = crate::mp4index::read(&dir.join(&c.file)).unwrap();
            let v = idx.video().expect("video");
            assert!(!idx.truncated);
            assert!(v.samples[0].key);
            let a = idx.audio().expect("audio");
            let span_ms = (c.end_ms - c.start_ms) as f64;
            let video_ms = v.hns(v.samples.last().unwrap().pts) as f64 / 10_000.0;
            assert!((video_ms - span_ms).abs() < 100.0, "ChunkRef spans {span_ms} ms, video {video_ms} ms");
            // The first sound is at the chunk's first picture (AAC's priming delay is cut by the edit list).
            let first_audio_ms = a.hns(a.samples[0].pts) as f64 / 10_000.0;
            println!("{}: first audio sample at {first_audio_ms:.1} ms, video span {video_ms:.0} ms", c.file);
            assert!(first_audio_ms.abs() < 40.0, "audio starts {first_audio_ms} ms from the first picture");
            let audio_ms = a.samples.iter().map(|s| s.dur as f64).sum::<f64>() * 1000.0 / a.timescale as f64;
            assert!((audio_ms - video_ms).abs() < 150.0, "audio {audio_ms} ms vs video {video_ms} ms");
        }
        // Chunks follow each other on the timeline.
        for w in chunks.windows(2) {
            assert!(w[1].start_ms >= w[0].end_ms && w[1].start_ms - w[0].end_ms < 200);
        }
        assert!(ocr >= 1, "OCR frames arrive");
        // `FRL_KEEP_CHUNKS=<dir>` keeps the files for looking at with ffprobe.
        if let Some(keep) = std::env::var_os("FRL_KEEP_CHUNKS") {
            let _ = std::fs::create_dir_all(&keep);
            for c in &chunks {
                let _ = std::fs::copy(dir.join(&c.file), std::path::Path::new(&keep).join(&c.file));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sound of a counter: sample `n` is `4000 + n % 20000` on both
    /// channels, never near zero, so a lost sample shows as a jump in what
    /// reached a chunk and silence shows in what is decoded from it.
    fn counter(n: i64) -> i16 {
        (4000 + n % 20000) as i16
    }

    /// Audio that is the same counter all the way through, delivered about
    /// 60 ms after its time as the game's audio is, across a rollover: every
    /// sample reaches exactly one chunk (what each encoder was fed is
    /// recorded) and, decoded and joined, the sound has no gap or overlap
    /// beyond an AAC frame at a join. The synthetic source stands in for the
    /// window and the counter for the game's sound: nothing is played.
    #[test]
    fn audio_is_continuous_across_a_rollover() {
        let dir = std::env::temp_dir().join(format!("frl-cap-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (shared, events, audio_tx, _ocr_rx) = shared(&dir, 3);
        let stop_audio = Arc::new(AtomicBool::new(false));
        let sa = stop_audio.clone();
        let base = clock::qpc_100ns();
        let audio = std::thread::spawn(move || {
            let begun = std::time::Instant::now();
            let mut n = 0i64;
            while !sa.load(Ordering::Relaxed) {
                // A 10 ms packet reaches us 60 ms after it ended.
                std::thread::sleep((begun + Duration::from_millis(70 + n as u64 * 10)).saturating_duration_since(std::time::Instant::now()));
                let pcm: Vec<u8> = (0..480).flat_map(|i| [counter(n * 480 + i).to_le_bytes(), counter(n * 480 + i).to_le_bytes()].concat()).collect();
                let _ = audio_tx.try_send(AudioPacket { qpc_100ns: base + n * 100_000, pcm });
                n += 1;
            }
        });
        let h = start_with(shared.clone(), Box::new(Synthetic { frames: 240, fps: 30, sent: Default::default() })).unwrap();
        let mut started = Vec::new();
        let mut finished = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        let mut closed = false;
        while (!closed || finished < started.len()) && std::time::Instant::now() < deadline {
            match events.recv_timeout(Duration::from_millis(100)) {
                Ok(CaptureEvent::ChunkStarted { file, .. }) => started.push(file),
                Ok(CaptureEvent::ChunkFinished(_)) => finished += 1,
                Ok(CaptureEvent::Error(e)) => panic!("capture error: {e}"),
                Ok(CaptureEvent::Closed) => closed = true,
                _ => {}
            }
        }
        h.stop().unwrap();
        stop_audio.store(true, Ordering::Relaxed);
        audio.join().unwrap();
        assert!(started.len() >= 3 && finished == started.len(), "8 s at 3 s chunks: {started:?}, {finished} finished");

        // No sample goes to two chunks or is lost to the audio's late arrival:
        // what the encoders were fed runs on from one chunk to the next, bar
        // the AAC delay, and no silence is made up.
        let tap = encode::AUDIO_TAP.lock().clone();
        let mut missing = 0i64;
        let mut prev: Option<i16> = None;
        for (ci, file) in started.iter().enumerate() {
            let fed: Vec<i16> = tap.iter().filter(|(p, _)| p == &dir.join(file)).flat_map(|(_, pcm)| pcm.as_chunks::<4>().0.iter().map(|f| i16::from_le_bytes([f[0], f[1]]))).collect();
            assert!(!fed.is_empty(), "chunk {ci} got no audio");
            assert!(fed.iter().all(|s| *s != 0), "chunk {ci} was fed made-up silence");
            let first_gap = |prev: i16, s: i16| (s as i64 - prev as i64 - 1).rem_euclid(20000);
            let mut inside = 0;
            for w in fed.windows(2) {
                inside += first_gap(w[0], w[1]);
            }
            assert_eq!(inside, 0, "chunk {ci} lost samples inside it");
            if let Some(p) = prev {
                let gap = first_gap(p, fed[0]);
                println!("  join into chunk {ci}: {gap} samples not in either chunk");
                // The new chunk's sound begins one AAC delay after its first
                // picture (see `Active::audio_end`): that is all that falls
                // between, and nothing is repeated.
                assert!((0..=1024 + 48).contains(&gap), "{gap} samples between chunk {} and {ci}", ci - 1);
                missing += gap;
            }
            println!("chunk {ci}: {} samples fed ({:.1} ms)", fed.len(), fed.len() as f64 / 48.0);
            prev = fed.last().copied();
        }
        println!("samples between the chunks: {missing} ({:.1} ms)", missing as f64 / 48.0);

        // Each chunk's sound is as long as its pictures, to an AAC frame, so
        // a join has no hole (the last chunk is left out: it ends where the
        // recording stopped, when the last 60 ms had not arrived).
        let aac_frame_ms = 1024.0 / 48.0;
        for file in &started[..started.len() - 1] {
            let idx = crate::mp4index::read(&dir.join(file)).unwrap();
            let (v, a) = (idx.video().unwrap(), idx.audio().unwrap());
            let last = v.samples.last().unwrap();
            let video_ms = (v.hns(last.pts) + v.hns(last.dur as i64)) as f64 / 10_000.0;
            let audio_ms = a.samples.iter().map(|s| s.dur as f64).sum::<f64>() * 1000.0 / a.timescale as f64;
            println!("{file}: pictures {video_ms:.1} ms, sound {audio_ms:.1} ms");
            assert!((video_ms - audio_ms).abs() < aac_frame_ms, "sound is {audio_ms} ms for {video_ms} ms of pictures");
        }
        // And exported, no sound sample is held past its end by a gap.
        let files: Vec<std::path::PathBuf> = started.iter().map(|f| dir.join(f)).collect();
        let merged = dir.join("merged.mp4");
        crate::export::merge_chunks(&files, &merged, &mut |_| {}, &|| false).unwrap();
        let a = crate::mp4index::read(&merged).unwrap().audio().unwrap().clone();
        let longest = a.samples.iter().map(|s| s.dur).max().unwrap_or(0);
        println!("merged: longest sound sample {longest} ticks ({:.1} ms)", longest as f64 * 1000.0 / a.timescale as f64);
        assert!(longest <= 2 * 1024, "a join leaves {longest} ticks in one sound sample");
        if let Some(keep) = std::env::var_os("FRL_KEEP_CHUNKS") {
            let _ = std::fs::create_dir_all(&keep);
            for f in &started {
                let _ = std::fs::copy(dir.join(f), std::path::Path::new(&keep).join(f));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clip cut while the recording goes on: the chunk being written has its
    /// index rewritten every couple of seconds, and the clip must still end at
    /// the key press, with sound, across a chunk boundary. A reader polls the
    /// live file all along, to see whether a half-rewritten index ever shows.
    /// `FRL_KEEP_CLIP=<dir>` keeps the clip for ffprobe.
    #[test]
    fn a_clip_ends_at_the_press_while_recording_goes_on() {
        let dir = std::env::temp_dir().join(format!("frl-cap-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (shared, events, audio_tx, _ocr_rx) = shared(&dir, 6);
        let stop_audio = Arc::new(AtomicBool::new(false));
        let sa = stop_audio.clone();
        let audio = std::thread::spawn(move || {
            let mut t = clock::qpc_100ns();
            while !sa.load(Ordering::Relaxed) {
                let _ = audio_tx.try_send(AudioPacket { qpc_100ns: t, pcm: vec![0u8; 480 * AUDIO_BLOCK as usize] });
                t += 100_000;
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let h = start_with(shared.clone(), Box::new(Synthetic { frames: 30 * 14, fps: 30, sent: sent.clone() })).unwrap();
        let mut started = crate::clips::Started::default();
        let mut live: Option<std::path::PathBuf> = None;
        let (mut reads, mut bad, mut backwards) = (0u32, 0u32, 0u32);
        let mut last_end = (String::new(), 0i64);
        let t0 = std::time::Instant::now();
        let press_at = Duration::from_millis(8300);
        while t0.elapsed() < press_at {
            while let Ok(ev) = events.try_recv() {
                match ev {
                    CaptureEvent::ChunkStarted { file, start_ms } => {
                        live = Some(dir.join(&file));
                        started.push(file, start_ms);
                    }
                    CaptureEvent::Error(e) => panic!("capture error: {e}"),
                    _ => {}
                }
            }
            if let Some(p) = &live {
                reads += 1;
                // A read can land mid-rewrite of the index; what matters is that
                // it settles (the clip cut relies on the same).
                let r = crate::mp4index::read_live(p);
                if let Err(e) = &r {
                    println!("read failed ({}): {e:#}", if last_end.0 == p.file_name().unwrap().to_string_lossy() { "after a good read" } else { "before the first" });
                }
                match r.ok().filter(|i| !i.truncated) {
                    Some(i) => {
                        let end = i.video().and_then(|v| v.samples.iter().map(|s| v.hns(s.pts + s.dur as i64)).max()).unwrap_or(0);
                        let name = p.file_name().unwrap().to_string_lossy().to_string();
                        if last_end.0 == name && end < last_end.1 {
                            backwards += 1;
                        }
                        last_end = (name, end);
                    }
                    None => bad += (last_end.0 == p.file_name().unwrap().to_string_lossy()) as u32,
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let press_ms = clock::now_ms();
        // The picture sent last before the press (its red level says which it is).
        let pressed_on = sent.load(Ordering::Relaxed) - 1;
        let job = crate::clips::Job {
            root: dir.clone(),
            sources: started.sources(&dir, press_ms - 5000),
            press_ms,
            seconds: 5,
            session_id: "s".into(),
            mode: Some("Test".into()),
            map: None,
            round: None,
        };
        assert_eq!(job.sources.len(), 2, "the clip reaches back over a chunk boundary");
        let made = std::time::Instant::now();
        let clip = crate::clips::make(&job).expect("clip");
        let took = made.elapsed();
        let latency = clock::now_ms() - press_ms;
        h.stop().unwrap();
        stop_audio.store(true, Ordering::Relaxed);
        audio.join().unwrap();
        println!("clip made in {took:?} ({latency} ms after the press); live index read {reads} times, {bad} failed after a good read, {backwards} went backwards");
        let path = crate::clips::clips_dir(&dir).join(&clip.file);
        let idx = crate::mp4index::read(&path).unwrap();
        let (v, a) = (idx.video().expect("video"), idx.audio().expect("audio"));
        assert!(v.samples[0].key);
        // 5 s wanted; it starts at a keyframe (every 2 s) at or before that.
        let dur = idx.duration_ms().unwrap();
        println!("clip: {} ms, {} pictures, {} audio samples, span {}..{} (press {press_ms})", dur, v.samples.len(), a.samples.len(), clip.start_ms, clip.end_ms);
        assert!((5000..=7100).contains(&dur), "{dur} ms");
        assert!(clip.start_ms <= press_ms - 5000 && clip.start_ms > press_ms - 5000 - 2100, "starts {} ms before the wanted start", press_ms - 5000 - clip.start_ms);
        // It ends at the press: the newest picture is the one just before it.
        let gap = press_ms - clip.end_ms;
        println!("the clip ends {gap} ms before the press");
        // Under load the encoder trails the source by a queue's worth of pictures,
        // so allow for that; a stale index or a chunk's keyframe interval would
        // put the end seconds back, not a few hundred milliseconds.
        assert!((-40..=600).contains(&gap), "ends {gap} ms before the press");
        // The sound runs to the end too.
        let a_end = a.hns(a.samples.last().unwrap().pts + a.samples.last().unwrap().dur as i64) / 10_000;
        assert!((a_end - dur).abs() < 150, "sound ends at {a_end} ms, picture at {dur} ms");
        // And it decodes, first to last picture.
        let mut r = crate::video::VideoReader::open(&path).unwrap();
        let mut frames = 0;
        let mut last = None;
        r.sample(0, i64::MAX, 1, &mut |_, img| {
            frames += 1;
            last = Some(img);
            Ok(true)
        })
        .unwrap();
        assert_eq!(frames, v.samples.len());
        // The last picture is the one sent just before the press, less the pictures
        // the clip ends short of it (the `gap` above, which the encoder's lag under
        // load makes vary): its red level is `picture * 5` (mod 256); a second's
        // worth less would be 150 away.
        let pressed_on = pressed_on.saturating_sub((gap.max(0) * 30 / 1000) as u32);
        let img = last.unwrap();
        let red = img.bgra.iter().skip(2).step_by(4).map(|&r| r as u32).sum::<u32>() as f64 / (img.bgra.len() / 4) as f64;
        let want = (pressed_on * 5 % 256) as f64;
        let off = (red - want).abs().min(256.0 - (red - want).abs());
        println!("last picture's red {red:.0}, picture {pressed_on} expected {want:.0} (off by {off:.0}, about {:.1} pictures)", off / 5.0);
        assert!(off < 30.0, "last picture isn't the one at the press: red {red}, expected {want}");
        assert!(clip.thumb.is_some(), "a thumbnail was made");
        assert_eq!(bad, 0, "an index read while it was being rewritten failed");
        assert_eq!(backwards, 0);
        if let Some(keep) = std::env::var_os("FRL_KEEP_CLIP") {
            let _ = std::fs::create_dir_all(&keep);
            let _ = std::fs::copy(&path, std::path::Path::new(&keep).join("clip.mp4"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GPU buffers like the compositor's, delivered at a steady rate (their
    /// pictures are whatever the allocator left): everything after the
    /// compositor, for measuring the cost of the recording path at full size.
    struct GpuSynthetic {
        size: (u32, u32),
        fps: u32,
        secs: u64,
    }

    impl FrameSource for GpuSynthetic {
        fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<End> {
            let node = std::path::PathBuf::from("/dev/dri/renderD128");
            let mods = va::import_modifiers(&node).ok_or_else(|| anyhow!("no VA postproc for {}", node.display()))?;
            let cons = hypr::Constraints { size: self.size, formats: vec![(hypr::FOURCC_XR24, mods)], ..Default::default() };
            let mut pool = hypr::Pool::new(&cons, &node, None)?;
            sink.started(Some(&node));
            let period = Duration::from_micros(1_000_000 / self.fps as u64);
            let start = std::time::Instant::now();
            let mut i = 0u32;
            while start.elapsed() < Duration::from_secs(self.secs) && !stop.load(Ordering::Relaxed) {
                std::thread::sleep((start + period * i).saturating_duration_since(std::time::Instant::now()));
                i += 1;
                match pool.take() {
                    Some(slot) => sink.frame(pool.frame(slot, clock::qpc_100ns())?),
                    None => sink.dropped(),
                }
                sink.tick();
            }
            Ok(End::Stopped)
        }
    }

    /// `cargo test --lib recording_cost -- --ignored --nocapture` (60 s each).
    /// Process CPU of the recording path (no compositor, no OCR consumer) with
    /// the Hardware engine on 3440x1440 GPU frames.
    #[test]
    #[ignore]
    fn recording_cost_hardware_3440x1440() {
        crate::gst::init().unwrap();
        for (quality, fps) in [(Quality::High, 60u32), (Quality::Max, 120)] {
            let dir = std::env::temp_dir().join(format!("frl-cap-perf-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (shared, events, _audio_tx, ocr_rx) = shared(&dir, 120);
            {
                let mut c = shared.config.lock();
                c.preset = quality.preset();
                c.audio = false;
                // FRL_PERF_STANDARD=1 measures the OpenH264 fallback instead.
                c.engine = if std::env::var_os("FRL_PERF_STANDARD").is_some() { CaptureEngine::Standard } else { CaptureEngine::Hardware };
            }
            let secs = 60;
            let cpu0 = crate::platform::process_cpu_100ns();
            let t0 = std::time::Instant::now();
            let h = start_with(shared.clone(), Box::new(GpuSynthetic { size: (3440, 1440), fps, secs })).unwrap();
            let mut ocr = 0;
            while !h.is_finished() {
                while ocr_rx.try_recv().is_ok() {
                    ocr += 1;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            h.stop().unwrap();
            let cpu = (crate::platform::process_cpu_100ns() - cpu0) as f64 / 1e7;
            let wall = t0.elapsed().as_secs_f64();
            let encoded = shared.frames_encoded.load(Ordering::Relaxed);
            println!("{quality:?} {fps} fps: CPU {cpu:.2} s over {wall:.1} s = {:.2}% of a core, {:.0} us per frame ({encoded} frames, {} dropped, {} duplicated, {ocr} OCR frames)", cpu / wall * 100.0, cpu * 1e6 / encoded.max(1) as f64, shared.frames_dropped.load(Ordering::Relaxed), shared.stats.summary("").duplicated);
            while let Ok(ev) = events.recv_timeout(Duration::from_secs(10)) {
                match ev {
                    CaptureEvent::ChunkFinished(c) => {
                        let m = std::fs::metadata(dir.join(&c.file)).unwrap().len();
                        println!("  chunk {} {:.1} s, {:.1} MB", c.file, (c.end_ms - c.start_ms) as f64 / 1000.0, m as f64 / 1e6);
                        break;
                    }
                    CaptureEvent::Error(e) => println!("  error: {e}"),
                    _ => {}
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// `GpuSynthetic` with noise in every buffer (so each picture is as hard
    /// to encode as it gets) and the time each picture took to hand over.
    struct NoisySynthetic {
        inner: GpuSynthetic,
        /// (wall time since start in ms, time `sink.frame` took in us) of each picture.
        costs: Arc<Mutex<Vec<(u64, u64)>>>,
        noise: bool,
    }

    impl FrameSource for NoisySynthetic {
        fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<End> {
            let GpuSynthetic { size, fps, secs } = self.inner;
            let node = std::path::PathBuf::from("/dev/dri/renderD128");
            let mods = va::import_modifiers(&node).ok_or_else(|| anyhow!("no VA postproc for {}", node.display()))?;
            let cons = hypr::Constraints { size, formats: vec![(hypr::FOURCC_XR24, mods)], ..Default::default() };
            let mut pool = hypr::Pool::new(&cons, &node, None)?;
            sink.started(Some(&node));
            let mut filled = [false; 64];
            let period = Duration::from_micros(1_000_000 / fps as u64);
            let start = std::time::Instant::now();
            let mut i = 0u32;
            while start.elapsed() < Duration::from_secs(secs) && !stop.load(Ordering::Relaxed) {
                std::thread::sleep((start + period * i).saturating_duration_since(std::time::Instant::now()));
                i += 1;
                match pool.take() {
                    Some(slot) => {
                        let f = pool.frame(slot, clock::qpc_100ns())?;
                        if self.noise && !filled[slot] {
                            filled[slot] = true;
                            // Each buffer is filled once, with its own noise: cheap, and
                            // successive pictures still differ everywhere.
                            pool.fill_noise(slot, slot as u64)?;
                        }
                        let t = std::time::Instant::now();
                        sink.frame(f);
                        self.costs.lock().push((start.elapsed().as_millis() as u64, t.elapsed().as_micros() as u64));
                    }
                    None => sink.dropped(),
                }
                sink.tick();
            }
            Ok(End::Stopped)
        }
    }

    /// Chunk rollovers at full size, for hunting stutter around them:
    /// `FRL_SOAK_Q=max|high FRL_SOAK_CHUNK=20 FRL_SOAK_SECS=130 cargo test --release --lib rollover_stutter -- --ignored --nocapture`.
    /// Per chunk: pictures, the longest gap between them in the file, and the
    /// slowest hand-over (the capture thread's cost) in its first 5 seconds
    /// and after.
    #[test]
    #[ignore]
    fn rollover_stutter() {
        crate::logging::init(None);
        crate::gst::init().unwrap();
        let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let quality = if std::env::var("FRL_SOAK_Q").is_ok_and(|q| q == "high") { Quality::High } else { Quality::Max };
        let (chunk, secs) = (env("FRL_SOAK_CHUNK", 20) as u32, env("FRL_SOAK_SECS", 130));
        let dir = std::env::temp_dir().join(format!("frl-rollover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (shared, events, audio_tx, ocr_rx) = shared(&dir, chunk);
        // FRL_SOAK_AUDIO=1 records a synthetic 60 ms-late counter as sound too.
        let with_audio = env("FRL_SOAK_AUDIO", 0) == 1;
        {
            let mut c = shared.config.lock();
            c.preset = quality.preset();
            c.audio = with_audio;
            c.engine = CaptureEngine::Hardware;
        }
        let stop_audio = Arc::new(AtomicBool::new(false));
        let feeder = with_audio.then(|| {
            let (sa, base) = (stop_audio.clone(), clock::qpc_100ns());
            std::thread::spawn(move || {
                let begun = std::time::Instant::now();
                let mut n = 0i64;
                while !sa.load(Ordering::Relaxed) {
                    std::thread::sleep((begun + Duration::from_millis(70 + n as u64 * 10)).saturating_duration_since(std::time::Instant::now()));
                    let pcm: Vec<u8> = (0..480).flat_map(|i| [counter(n * 480 + i).to_le_bytes(), counter(n * 480 + i).to_le_bytes()].concat()).collect();
                    let _ = audio_tx.try_send(AudioPacket { qpc_100ns: base + n * 100_000, pcm });
                    n += 1;
                }
            })
        });
        let costs = Arc::new(Mutex::new(Vec::new()));
        let src = NoisySynthetic { inner: GpuSynthetic { size: (3440, 1440), fps: quality.preset().fps, secs }, costs: costs.clone(), noise: env("FRL_SOAK_NOISE", 1) == 1 };
        let t0_ms = clock::now_ms();
        let h = start_with(shared.clone(), Box::new(src)).unwrap();
        while !h.is_finished() {
            while ocr_rx.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(100));
        }
        h.stop().unwrap();
        stop_audio.store(true, Ordering::Relaxed);
        if let Some(f) = feeder {
            let _ = f.join();
        }
        println!("{quality:?}: {} encoded, {} dropped", shared.frames_encoded.load(Ordering::Relaxed), shared.frames_dropped.load(Ordering::Relaxed));
        let costs = costs.lock().clone();
        let mut n = 0;
        while let Ok(ev) = events.recv_timeout(Duration::from_secs(10)) {
            match ev {
                CaptureEvent::ChunkFinished(c) => {
                    let idx = crate::mp4index::read(&dir.join(&c.file)).unwrap();
                    let v = idx.video().unwrap();
                    let ts: Vec<i64> = v.samples.iter().map(|s| v.hns(s.pts)).collect();
                    let mut sorted = ts.clone();
                    sorted.sort();
                    let gaps: Vec<i64> = sorted.windows(2).map(|w| (w[1] - w[0]) / 10_000).collect();
                    let frame_ms = 1000 / quality.preset().fps as i64;
                    let late = gaps.iter().filter(|&&g| g > frame_ms * 3 / 2).count();
                    let size = std::fs::metadata(dir.join(&c.file)).unwrap().len();
                    if let Some(a) = idx.audio() {
                        let last = v.samples.last().unwrap();
                        let (video_ms, sound_ms) = ((v.hns(last.pts) + v.hns(last.dur as i64)) / 10_000, (a.samples.iter().map(|s| s.dur as f64).sum::<f64>() * 1000.0 / a.timescale as f64) as i64);
                        println!("  sound {sound_ms} ms for {video_ms} ms of pictures");
                    }
                    // Hand-over cost during this chunk, by its first 5 s and the rest.
                    let from = (c.start_ms - t0_ms).max(0) as u64;
                    let slow = |a: u64, b: u64| costs.iter().filter(|(t, _)| *t >= from + a && *t < from + b).map(|(_, us)| *us).max().unwrap_or(0);
                    n += 1;
                    println!(
                        "chunk {n}: {} pictures over {:.1} s, {:.1} MB ({:.1} Mbit/s), longest gap {} ms, {late} gaps over 1.5 frames; slowest hand-over {} us in its first 5 s, {} us after",
                        ts.len(),
                        (c.end_ms - c.start_ms) as f64 / 1000.0,
                        size as f64 / 1e6,
                        size as f64 * 8.0 / 1e6 / ((c.end_ms - c.start_ms) as f64 / 1000.0),
                        gaps.iter().max().copied().unwrap_or(0),
                        slow(0, 5000),
                        slow(5000, 1_000_000),
                    );
                }
                CaptureEvent::Error(e) => println!("  error: {e}"),
                _ => {}
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
