//! Linux side of `mic_test`: the mic check's loop. The mic is captured the way
//! the recording does (`mic::spawn`) and played back through a PipeWire
//! playback stream (`appsrc ! pipewiresink`) that PipeWire routes to the
//! default output, like any other application's.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;

use super::{MAX_QUEUED, PlayQueue, START_QUEUED, UNWATCHED};
use crate::audio_mix::{MicTimeline, gain_of, meter_level, scale};
use crate::encoder::{AUDIO_BLOCK, AUDIO_CHANNELS, AUDIO_RATE};

/// Runs the check on its own thread until `stop` is set: the mic (`device`, an
/// id or empty for the default) at `volume` percent, played back on the default
/// output, its latest level (0 to 1, as `f32` bits) kept in `level`. It ends
/// itself, setting `stop`, once `read` (when the level was last asked for) is
/// older than `UNWATCHED`.
pub(super) fn run(device: String, volume: &AtomicU32, level: &AtomicU32, stop: &Arc<AtomicBool>, read: &Mutex<Instant>) {
    let timeline = Arc::new(Mutex::new(MicTimeline::default()));
    let live = Arc::new(AtomicBool::new(false));
    let mic = crate::mic::spawn(device, timeline.clone(), live, stop.clone());
    let mut out: Option<Output> = None;
    let mut retry = Instant::now();
    let mut queue = PlayQueue::default();
    let mut warned = false;
    let mut last_audio = Instant::now();
    // The loop's cadence is the playback's: audio is handed over in 10 ms
    // steps, and the stop flag and level reads are checked at the same rate.
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if read.lock().elapsed() > UNWATCHED {
            log::info!("microphone check: no longer watched; stopping");
            stop.store(true, Ordering::Relaxed);
            break;
        }
        let gain = gain_of(volume.load(Ordering::Relaxed));
        let frames: Vec<[i16; 2]> = timeline.lock().take().into_iter().map(|f| [scale(f[0], gain), scale(f[1], gain)]).collect();
        // Nothing arriving (mic unplugged or stalled) reads as silence.
        if !frames.is_empty() || last_audio.elapsed() > Duration::from_millis(200) {
            level.store(meter_level(&frames).to_bits(), Ordering::Relaxed);
        }
        if !frames.is_empty() {
            last_audio = Instant::now();
        }
        queue.push(&frames);
        if out.is_none() && Instant::now() >= retry {
            match Output::open() {
                Ok(o) => out = Some(o),
                Err(e) => {
                    if !warned {
                        log::warn!("microphone check playback: {e:#}");
                        warned = true;
                    }
                    retry = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        if let Some(o) = &out
            && let Err(e) = o.feed(&mut queue)
        {
            log::warn!("microphone check playback: {e:#}");
            out = None;
            retry = Instant::now() + Duration::from_secs(1);
        }
    }
    drop(out);
    let _ = mic.join();
}

/// A playback stream to the default output, taking s16 stereo at `AUDIO_RATE`.
struct Output {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    failed: Arc<AtomicBool>,
}

impl Output {
    fn open() -> Result<Self> {
        crate::gst::init()?;
        let src = gst::ElementFactory::make("appsrc")
            .build()
            .context("appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow!("appsrc is not an AppSrc"))?;
        src.set_caps(Some(
            &gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("layout", "interleaved")
                .field("rate", AUDIO_RATE as i32)
                .field("channels", AUDIO_CHANNELS as i32)
                .build(),
        ));
        src.set_format(gst::Format::Time);
        src.set_is_live(true);
        // Never blocks the loop; the PlayQueue already caps what is waiting.
        src.set_block(false);
        src.set_max_bytes((MAX_QUEUED * AUDIO_BLOCK as usize) as u64);
        let sink = gst::ElementFactory::make("pipewiresink")
            .property("client-name", "Finals Replay")
            // Played as it arrives; the queue keeps it close to the mic.
            .property("sync", false)
            .build()
            .context("pipewiresink is missing (gst-plugin-pipewire)")?;
        sink.set_property(
            "stream-properties",
            gst::Structure::builder("props")
                .field("node.name", "finals-replay-mic-check")
                .field("media.name", "Microphone check")
                .field("media.role", "Communication")
                .build(),
        );
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([src.upcast_ref::<gst::Element>(), &sink])?;
        gst::Element::link_many([src.upcast_ref::<gst::Element>(), &sink])?;
        let failed = Arc::new(AtomicBool::new(false));
        let f = failed.clone();
        pipeline.bus().context("pipeline has no bus")?.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Error(e) = msg.view() {
                log::warn!("microphone check playback: {}", e.error());
                f.store(true, Ordering::Relaxed);
            }
            gst::BusSyncReply::Drop
        });
        // pipewiresink does not finish its state change until it has a buffer,
        // and this thread is the only one that feeds it: without a buffer
        // queued first, `set_state` below never returns (the capture thread
        // then stalls behind it in the shared PipeWire loop). Not a locking
        // problem between elements; no lock is needed.
        src.push_buffer(gst::Buffer::from_slice(vec![0u8; START_QUEUED * AUDIO_BLOCK as usize])).map_err(|e| anyhow!("playback: {e}"))?;
        pipeline.set_state(gst::State::Playing).context("starting the playback pipeline")?;
        Ok(Self { pipeline, src, failed })
    }

    /// Hands the stream what fits of the queue.
    fn feed(&self, queue: &mut PlayQueue) -> Result<()> {
        if self.failed.load(Ordering::Relaxed) {
            return Err(anyhow!("the playback stream failed"));
        }
        let waiting = self.src.current_level_bytes() as usize / AUDIO_BLOCK as usize;
        let frames = queue.pop(MAX_QUEUED.saturating_sub(waiting));
        if frames.is_empty() {
            return Ok(());
        }
        let bytes: Vec<u8> = frames.iter().flat_map(|f| [f[0].to_le_bytes(), f[1].to_le_bytes()]).flatten().collect();
        self.src.push_buffer(gst::Buffer::from_slice(bytes)).map_err(|e| anyhow!("playback: {e}"))?;
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::super::MicTest;
    use super::*;

    /// With PipeWire (`--ignored`), inaudibly: the default mic at volume 0, so
    /// the playback stream carries only silence. The check starts, reports a
    /// level, and ends itself when unwatched.
    #[test]
    #[ignore]
    fn runs_muted_on_the_real_pipewire() {
        let t = MicTest::start(String::new(), 0);
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(t.level(), Some(0.0));
        }
        std::thread::sleep(UNWATCHED + Duration::from_millis(300));
        assert_eq!(t.level(), None);
    }
}
