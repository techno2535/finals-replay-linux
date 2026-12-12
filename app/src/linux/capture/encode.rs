//! One chunk's GStreamer pipeline: video frames and PCM audio in, a normal
//! MP4 (H.264 + AAC, `moov` at the front) out.
//!
//! The picture goes `appsrc -> vapostproc -> encoder`: `vapostproc` converts
//! the window's BGRx to NV12 and scales it to the preset size on the GPU,
//! straight from the DMA-BUF the compositor rendered into. The Hardware engine
//! encodes with `vah264enc`; the Standard engine reads the scaled picture back
//! and encodes it with OpenH264.
//!
//! Crash safety is `mp4mux`'s robust muxing: space for the index is reserved
//! up front and rewritten every couple of seconds, so a killed process leaves
//! a playable file that lost only its last seconds, and the finished file
//! needs no remux.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use parking_lot::Mutex;

use super::va;
use crate::encoder::{AUDIO_BLOCK, AUDIO_RATE, EncoderConfig};
use crate::gst as gst_util;

/// Index space reserved in each file, beyond the chunk length: a chunk is cut
/// at the first frame past its length, and a stalled cut must not overflow it.
const RESERVE_SLACK_S: u64 = 30;
/// How often the reserved index is rewritten, so a crash loses about this much.
const MOOV_UPDATE_S: u64 = 2;
/// Keyframe distance in seconds: bounds seek cost and what a crash can corrupt.
const KEYFRAME_S: u32 = 2;
/// Index bytes reserved per video frame (a sample table entry is a few bytes).
const INDEX_BYTES_PER_FRAME: u32 = 24;
const AAC_BITRATE: u32 = 160_000;
/// Encoded pictures wait here for the muxer, which holds each one until the
/// audio has reached its time (audio arrives about 60 ms behind the picture):
/// without this queue the hold backs up through the encoder and the video
/// processor and starves the capture of buffers.
const MUX_QUEUE_NS: u64 = 3_000_000_000;
/// How long `finish` waits for the muxer to write the index.
const FINISH_TIMEOUT: Duration = Duration::from_secs(30);

/// Which encoder runs the chunk, and where the picture is processed.
#[derive(Debug, Clone)]
pub enum Engine {
    /// `vah264enc` on this GPU.
    Hardware(va::Elements),
    /// OpenH264 on the CPU; the picture is still scaled on the GPU when there
    /// is one (`None`: all on the CPU).
    Standard(Option<va::Elements>),
}

impl Engine {
    pub fn is_hw(&self) -> bool {
        matches!(self, Engine::Hardware(_))
    }
}

/// Failure and completion reported by the pipeline's bus.
#[derive(Default)]
struct BusState {
    failed: AtomicBool,
    reason: Mutex<Option<String>>,
}

pub struct ChunkEncoder {
    pipeline: gst::Pipeline,
    video: gst_app::AppSrc,
    audio: Option<gst_app::AppSrc>,
    bus: Arc<BusState>,
    bus_thread: Option<std::thread::JoinHandle<()>>,
    eos: crossbeam_channel::Receiver<()>,
    pub cfg: EncoderConfig,
    pub hw: bool,
    /// How long the AAC encoder delays sound (0 without audio).
    pub audio_delay_100ns: i64,
    pub frames_sent: u64,
    audio_frames: u64,
    /// Time of the last keyframe asked for, to keep them `KEYFRAME_S` apart
    /// in time whatever the frame rate turns out to be.
    last_key_100ns: i64,
    key_count: u32,
    #[cfg(test)]
    path: std::path::PathBuf,
}

/// Every PCM block `send_audio` took, by chunk file, for tests that check
/// what reached each chunk (the AAC in the file can't be compared exactly).
#[cfg(test)]
pub(super) static AUDIO_TAP: Mutex<Vec<(std::path::PathBuf, Vec<u8>)>> = Mutex::new(Vec::new());

fn ns(t_100ns: i64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(t_100ns.max(0) as u64 * 100)
}

/// `caps` with the nominal frame rate set: the picture timestamps decide the
/// real timing, but rate control and the MP4 header want a rate.
fn with_rate(caps: &gst::Caps, fps: u32) -> gst::Caps {
    let mut c = caps.copy();
    for s in c.make_mut().iter_mut() {
        s.set("framerate", gst::Fraction::new(fps as i32, 1));
    }
    c
}

/// The AAC encoder to use and its delay in samples. AAC's priming delay
/// isn't removed by MP4 players (no edit list is written), so decoded sound
/// would lag the picture by this much; `ChunkEncoder` reports it so the
/// first samples can be dropped to cancel it.
fn aac_encoder() -> Result<(&'static str, u32)> {
    if gst_util::has_element("avenc_aac") {
        Ok(("avenc_aac", 1024))
    } else if gst_util::has_element("fdkaacenc") {
        Ok(("fdkaacenc", 2048))
    } else {
        bail!("no AAC encoder installed (avenc_aac or fdkaacenc)")
    }
}

fn describe(cfg: &EncoderConfig, engine: &Engine, chunk_s: u32) -> Result<String> {
    let (w, h) = (cfg.out_width, cfg.out_height);
    let fps = cfg.fps.max(1);
    let gop = fps * KEYFRAME_S;
    let (conv, enc) = match engine {
        Engine::Hardware(va) => (
            format!("{} ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h}", va.postproc),
            // CBR-ish VBR around the preset's rate; no B-frames (the pictures
            // are stamped in order and players seek and step cleanly).
            format!("{} rate-control=vbr bitrate={} key-int-max={gop} b-frames=0 target-usage=4 cabac=true", va.h264enc, cfg.bitrate / 1000),
        ),
        Engine::Standard(va) => {
            let conv = match va {
                Some(va) => format!("{} ! video/x-raw,format=I420,width={w},height={h}", va.postproc),
                None => format!("videoconvert ! videoscale ! video/x-raw,format=I420,width={w},height={h}"),
            };
            (conv, format!("openh264enc rate-control=bitrate bitrate={} gop-size={gop} complexity=low enable-frame-skip=false multi-thread=2", cfg.bitrate))
        }
    };
    let reserve = chunk_s as u64 + RESERVE_SLACK_S;
    let mut d = format!(
        "appsrc name=video format=time is-live=false block=false ! {conv} ! {enc} ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! queue max-size-buffers=0 max-size-bytes=0 max-size-time={MUX_QUEUE_NS} ! mux.video_0 \
         mp4mux name=mux reserved-max-duration={} reserved-moov-update-period={} reserved-bytes-per-sec={} ! filesink name=out sync=false async=false ",
        reserve * 1_000_000_000,
        MOOV_UPDATE_S * 1_000_000_000,
        // The index grows by roughly this per frame; the muxer's default
        // assumes a much lower frame rate and would run out at 120 fps.
        (fps * INDEX_BYTES_PER_FRAME).max(550)
    );
    if cfg.audio {
        let (aac, _) = aac_encoder()?;
        d += &format!("appsrc name=audio format=time is-live=false block=false ! audioconvert ! audioresample ! {aac} bitrate={AAC_BITRATE} ! aacparse ! mux.audio_0");
    }
    Ok(d)
}

impl ChunkEncoder {
    /// Builds and starts the pipeline for the chunk file `path`. `src_caps` are
    /// the frames' caps (see `Frame::caps`); every frame sent must match them.
    pub fn new(path: &Path, cfg: EncoderConfig, engine: &Engine, src_caps: &gst::Caps, chunk_seconds: u32) -> Result<Self> {
        gst_util::init()?;
        let desc = describe(&cfg, engine, chunk_seconds)?;
        let pipeline = gst::parse::launch(&desc).with_context(|| format!("build pipeline: {desc}"))?.downcast::<gst::Pipeline>().map_err(|_| anyhow!("not a pipeline"))?;
        let by_name = |n: &str| pipeline.by_name(n).ok_or_else(|| anyhow!("pipeline has no {n}"));
        if let Engine::Hardware(va) | Engine::Standard(Some(va)) = engine {
            va::share_display(&pipeline, va);
            va::serialize_processing(&pipeline);
        }
        by_name("out")?.set_property("location", path.to_string_lossy().as_ref());
        let video = by_name("video")?.downcast::<gst_app::AppSrc>().map_err(|_| anyhow!("video source type"))?;
        video.set_caps(Some(&with_rate(src_caps, cfg.fps.max(1))));
        let audio = if cfg.audio {
            let a = by_name("audio")?.downcast::<gst_app::AppSrc>().map_err(|_| anyhow!("audio source type"))?;
            a.set_caps(Some(&gst::Caps::builder("audio/x-raw").field("format", "S16LE").field("rate", AUDIO_RATE as i32).field("channels", 2i32).field("layout", "interleaved").build()));
            Some(a)
        } else {
            None
        };

        let audio_delay_100ns = if cfg.audio { aac_encoder()?.1 as i64 * 10_000_000 / AUDIO_RATE as i64 } else { 0 };
        let bus_state = Arc::new(BusState::default());
        let (eos_tx, eos_rx) = crossbeam_channel::bounded(1);
        let bus = pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?;
        let st = bus_state.clone();
        let bus_thread = std::thread::Builder::new()
            .name("chunk-bus".into())
            .spawn(move || {
                // Blocks until a message; `shutdown` posts an application message to end it.
                while let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::NONE, &[gst::MessageType::Error, gst::MessageType::Eos, gst::MessageType::Application]) {
                    match msg.view() {
                        gst::MessageView::Error(e) => {
                            *st.reason.lock() = Some(format!("{:#}", gst_util::bus_error(e)));
                            st.failed.store(true, Ordering::Relaxed);
                            let _ = eos_tx.try_send(());
                            return;
                        }
                        gst::MessageView::Eos(_) => {
                            let _ = eos_tx.try_send(());
                            return;
                        }
                        gst::MessageView::Application(_) => return,
                        _ => {}
                    }
                }
            })
            .context("spawn bus thread")?;

        pipeline.set_state(gst::State::Playing).map_err(|e| anyhow!("start pipeline: {e}"))?;
        Ok(Self { pipeline, video, audio, bus: bus_state, bus_thread: Some(bus_thread), eos: eos_rx, cfg, hw: engine.is_hw(), audio_delay_100ns, frames_sent: 0, audio_frames: 0, last_key_100ns: 0, key_count: 0, #[cfg(test)] path: path.to_path_buf() })
    }

    pub fn failed(&self) -> bool {
        self.bus.failed.load(Ordering::Relaxed)
    }

    pub fn fail_reason(&self) -> Option<String> {
        self.bus.reason.lock().clone()
    }

    /// Pictures handed over and not yet taken by the encoder.
    pub fn queued(&self) -> u64 {
        self.video.current_level_buffers()
    }

    /// Sends one picture, stamped `rel_100ns` after the chunk's first frame.
    pub fn send_frame(&mut self, mut buffer: gst::Buffer, rel_100ns: i64) -> Result<()> {
        // `key-int-max` counts frames, so a window slower than the preset's
        // rate would get keyframes too far apart: ask for them by time.
        if rel_100ns - self.last_key_100ns >= KEYFRAME_S as i64 * 10_000_000 {
            self.last_key_100ns = rel_100ns;
            self.key_count += 1;
            let t = ns(rel_100ns);
            let key = gst_video::DownstreamForceKeyUnitEvent::builder().timestamp(t).stream_time(t).running_time(t).all_headers(false).count(self.key_count).build();
            self.video.send_event(key);
        }
        {
            let b = buffer.get_mut().ok_or_else(|| anyhow!("frame buffer is shared"))?;
            b.set_pts(ns(rel_100ns));
            b.set_dts(ns(rel_100ns));
            b.set_duration(gst::ClockTime::from_nseconds(1_000_000_000 / self.cfg.fps.max(1) as u64));
        }
        self.video.push_buffer(buffer).map_err(|e| anyhow!("encoder refused a frame: {e}"))?;
        self.frames_sent += 1;
        Ok(())
    }

    /// Sends interleaved s16 stereo 48 kHz PCM; its time is the end of what
    /// was sent before (callers keep the stream gapless).
    pub fn send_audio(&mut self, pcm: Vec<u8>) -> Result<()> {
        let Some(a) = &self.audio else { return Ok(()) };
        let frames = pcm.len() as u64 / AUDIO_BLOCK as u64;
        if frames == 0 {
            return Ok(());
        }
        #[cfg(test)]
        AUDIO_TAP.lock().push((self.path.clone(), pcm.clone()));
        let mut buffer = gst::Buffer::from_mut_slice(pcm);
        {
            let b = buffer.get_mut().ok_or_else(|| anyhow!("audio buffer is shared"))?;
            b.set_pts(gst::ClockTime::from_nseconds(self.audio_frames * 1_000_000_000 / AUDIO_RATE as u64));
            b.set_duration(gst::ClockTime::from_nseconds(frames * 1_000_000_000 / AUDIO_RATE as u64));
        }
        a.push_buffer(buffer).map_err(|e| anyhow!("encoder refused audio: {e}"))?;
        self.audio_frames += frames;
        Ok(())
    }

    /// How much audio has been sent, as time since the chunk's first frame.
    pub fn audio_position_100ns(&self) -> i64 {
        (self.audio_frames * 10_000_000 / AUDIO_RATE as u64) as i64
    }

    /// Ends the streams and waits for the file to be completed.
    pub fn finish(mut self) -> Result<()> {
        let _ = self.video.end_of_stream();
        if let Some(a) = &self.audio {
            let _ = a.end_of_stream();
        }
        let waited = self.eos.recv_timeout(FINISH_TIMEOUT);
        let result = match (waited, self.fail_reason()) {
            (_, Some(why)) => Err(anyhow!(why)),
            (Err(_), None) => Err(anyhow!("the encoder didn't finish the file in {} s", FINISH_TIMEOUT.as_secs())),
            (Ok(()), None) => Ok(()),
        };
        self.shutdown();
        result
    }

    fn shutdown(&mut self) {
        if let Some(t) = self.bus_thread.take() {
            if let Some(bus) = self.pipeline.bus() {
                let _ = bus.post(gst::message::Application::new(gst::Structure::new_empty("frl-stop")));
            }
            let _ = t.join();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Drop for ChunkEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub const W: u32 = 640;
    pub const H: u32 = 360;

    pub fn caps() -> gst::Caps {
        gst::Caps::builder("video/x-raw").field("format", "BGRx").field("width", W as i32).field("height", H as i32).field("framerate", gst::Fraction::new(0, 1)).build()
    }

    /// A moving gradient, so every frame differs.
    pub fn frame(i: u32) -> gst::Buffer {
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgrx, W, H).build().unwrap();
        let mut data = vec![0u8; info.size()];
        for (n, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = ((n as u32 % W) as u8, (n as u32 / W) as u8);
            px.copy_from_slice(&[x.wrapping_add((i * 3) as u8), y, (i * 5) as u8, 255]);
        }
        gst::Buffer::from_mut_slice(data)
    }

    /// 10 ms of a 440 Hz tone, s16 stereo.
    pub fn tone(block: u32) -> Vec<u8> {
        (0..480u32)
            .flat_map(|n| {
                let t = (block * 480 + n) as f32 / AUDIO_RATE as f32;
                let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
                [s.to_le_bytes(), s.to_le_bytes()].concat()
            })
            .collect()
    }

    fn cfg(audio: bool) -> EncoderConfig {
        EncoderConfig { src_width: W, src_height: H, out_width: 320, out_height: 180, fps: 30, bitrate: 1_000_000, audio }
    }

    /// Software path end to end: a finished chunk is a normal MP4 with both
    /// tracks, the frames' timing and the audio's length.
    #[test]
    fn writes_mp4_with_audio() {
        gst_util::init().unwrap();
        let path = std::env::temp_dir().join(format!("frl-enc-{}.mp4", std::process::id()));
        let mut enc = ChunkEncoder::new(&path, cfg(true), &Engine::Standard(None), &caps(), 120).unwrap();
        for i in 0..90 {
            enc.send_frame(frame(i), i as i64 * 333_333).unwrap();
        }
        for b in 0..300 {
            enc.send_audio(tone(b)).unwrap();
        }
        assert_eq!(enc.audio_position_100ns(), 30_000_000);
        enc.finish().unwrap();
        let idx = crate::mp4index::read(&path).unwrap();
        let v = idx.video().expect("video track");
        assert_eq!(v.samples.len(), 90);
        assert_eq!((v.width, v.height), (320, 180));
        assert!(v.samples[0].key);
        let a = idx.audio().expect("audio track");
        let audio_s = a.samples.iter().map(|s| s.dur as f64).sum::<f64>() / a.timescale as f64;
        assert!((audio_s - 3.0).abs() < 0.1, "audio {audio_s}s");
        // First picture at the chunk start.
        assert_eq!(v.hns(v.samples[0].pts), 0);
        let _ = std::fs::remove_file(&path);
    }

    /// A chunk abandoned before it finished (a prepared encoder that was not
    /// needed) goes away promptly.
    #[test]
    fn dropping_an_unfinished_encoder_returns() {
        gst_util::init().unwrap();
        let path = std::env::temp_dir().join(format!("frl-enc-drop-{}.mp4", std::process::id()));
        let mut enc = ChunkEncoder::new(&path, cfg(true), &Engine::Standard(None), &caps(), 120).unwrap();
        enc.send_frame(frame(0), 0).unwrap();
        let t = std::time::Instant::now();
        drop(enc);
        assert!(t.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_file(&path);
    }
}
