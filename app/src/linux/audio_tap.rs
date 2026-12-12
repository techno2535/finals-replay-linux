//! A PipeWire audio source read as s16 stereo 48 kHz PCM, each buffer stamped
//! on the `clock` timeline. Used by the game-audio capture and the microphone.
//!
//! Pipeline: `pipewiresrc ! audioconvert ! audioresample ! appsink`. The
//! conversion to the recording's format is GStreamer's, so any device layout
//! (mono, 44.1 kHz, float) comes out as the encoder expects.
//!
//! Timestamps: the pipeline is forced onto GStreamer's system clock, which is
//! `CLOCK_MONOTONIC` itself (clock-type monotonic, read from the same clock;
//! checked at start and by a test), the one `clock::qpc_100ns` reads. A
//! buffer's PTS is a running time, so its clock time is `base_time +
//! running_time` (`base_time` is the clock reading when the pipeline went to
//! PLAYING). pipewiresrc stamps a buffer when PipeWire delivers it, which is
//! when its last sample was captured (measured: stamp is within 0.1 ms of the
//! arrival, one buffer after the first sample), so a buffer's first sample is
//! its stamp less its duration. `on_pcm` gets that start, as WASAPI's capture
//! position is on Windows.

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::encoder::{AUDIO_CHANNELS, AUDIO_RATE};

/// What the pipeline reports besides audio.
#[derive(Debug, Clone)]
pub enum TapEvent {
    /// The source failed (target gone, daemon died, ...); the tap is dead.
    Error(String),
    /// The source ended.
    Eos,
}

/// A running capture; stops when dropped.
pub struct Tap {
    pipeline: gst::Pipeline,
}

/// `CLOCK_MONOTONIC` 100 ns ticks of the first sample of a buffer of `frames`
/// stamped (at its end) `running_ns` into a pipeline that started at
/// `base_time_ns`.
pub fn to_qpc_100ns(base_time_ns: u64, running_ns: u64, frames: usize) -> i64 {
    let end = (base_time_ns as i128 + running_ns as i128) / 100;
    (end - frames as i128 * 10_000_000 / AUDIO_RATE as i128) as i64
}

/// PCM bytes (s16 stereo) as frames. A trailing partial frame is ignored.
pub fn frames_of(bytes: &[u8]) -> Vec<[i16; 2]> {
    bytes.as_chunks::<4>().0.iter().map(|c| [i16::from_le_bytes([c[0], c[1]]), i16::from_le_bytes([c[2], c[3]])]).collect()
}

impl Tap {
    /// Starts reading the PipeWire node `target` (a node name or object serial;
    /// none for the default source) with extra PipeWire stream `props`.
    /// `on_pcm` gets each buffer's first-sample time and frames, on a streaming
    /// thread; `on_event` gets errors and end of stream.
    pub fn start(
        target: Option<&str>,
        props: &[(&str, &str)],
        mut on_pcm: impl FnMut(i64, &[[i16; 2]]) + Send + 'static,
        on_event: impl Fn(TapEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        crate::gst::init()?;
        let clock = gst::SystemClock::obtain();
        // The mapping below is only right on a monotonic clock.
        if clock.property::<gst::ClockType>("clock-type") != gst::ClockType::Monotonic {
            return Err(anyhow!("GStreamer's system clock is not CLOCK_MONOTONIC"));
        }

        let src = gst::ElementFactory::make("pipewiresrc")
            .property("provide-clock", false)
            .property("client-name", "Finals Replay")
            .build()
            .context("pipewiresrc is missing (gst-plugin-pipewire)")?;
        if let Some(t) = target {
            src.set_property("target-object", t);
        }
        let mut sp = gst::Structure::builder("props");
        for (k, v) in props {
            sp = sp.field(*k, *v);
        }
        src.set_property("stream-properties", sp.build());

        let convert = gst::ElementFactory::make("audioconvert").build().context("audioconvert")?;
        let resample = gst::ElementFactory::make("audioresample").build().context("audioresample")?;
        let sink = gst::ElementFactory::make("appsink")
            .build()
            .context("appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("appsink is not an AppSink"))?;
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("layout", "interleaved")
            .field("rate", AUDIO_RATE as i32)
            .field("channels", AUDIO_CHANNELS as i32)
            .build();
        sink.set_caps(Some(&caps));
        // Frames are laid on the timeline as they come, not at their clock time.
        sink.set_property("sync", false);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let (Some(buf), Some(base)) = (sample.buffer(), s.base_time()) else { return Ok(gst::FlowSuccess::Ok) };
                    let Some(pts) = buf.pts() else { return Ok(gst::FlowSuccess::Ok) };
                    let running = sample
                        .segment()
                        .and_then(|seg| seg.downcast_ref::<gst::format::Time>())
                        .and_then(|seg| seg.to_running_time(pts))
                        .unwrap_or(pts);
                    let Ok(map) = buf.map_readable() else { return Ok(gst::FlowSuccess::Ok) };
                    let frames = frames_of(map.as_slice());
                    if !frames.is_empty() {
                        on_pcm(to_qpc_100ns(base.nseconds(), running.nseconds(), frames.len()), &frames);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        let pipeline = gst::Pipeline::new();
        pipeline.use_clock(Some(&clock));
        pipeline.add_many([&src, &convert, &resample, sink.upcast_ref()])?;
        gst::Element::link_many([&src, &convert, &resample, sink.upcast_ref()])?;
        let bus = pipeline.bus().context("pipeline has no bus")?;
        bus.set_sync_handler(move |_, msg| {
            match msg.view() {
                gst::MessageView::Error(e) => on_event(TapEvent::Error(format!("{} ({})", e.error(), e.debug().map(|d| d.to_string()).unwrap_or_default()))),
                gst::MessageView::Eos(_) => on_event(TapEvent::Eos),
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
        let tap = Self { pipeline };
        tap.pipeline.set_state(gst::State::Playing).context("starting the capture pipeline")?;
        Ok(tap)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock;


    #[test]
    fn stamps_the_first_sample_not_the_end() {
        // Pipeline started at clock 10 s; a 256-frame buffer stamped 2.5 s in
        // started 5.333 ms earlier: 12.494667 s, in 100 ns ticks.
        assert_eq!(to_qpc_100ns(10_000_000_000, 2_500_000_000, 256), 124_946_667);
        assert_eq!(to_qpc_100ns(10_000_000_000, 0, 0), 100_000_000);
    }

    /// GStreamer's system clock is `CLOCK_MONOTONIC` itself (clock-type
    /// monotonic, no offset), so no correction is needed on this system.
    #[test]
    fn system_clock_is_monotonic() {
        crate::gst::init().unwrap();
        let c = gst::SystemClock::obtain();
        assert_eq!(c.property::<gst::ClockType>("clock-type"), gst::ClockType::Monotonic);
        let before = clock::qpc_100ns() * 100;
        let theirs = c.time().nseconds() as i64;
        let after = clock::qpc_100ns() * 100;
        assert!((before..=after + 1000).contains(&theirs), "{before} <= {theirs} <= {after}");
    }

    /// Reads the default microphone for 3 s (`--ignored`, needs PipeWire) and
    /// prints how each buffer's stamp relates to the clock at its arrival:
    /// `arrival - start` is the capture-to-callback delay the output lag must cover.
    #[test]
    #[ignore]
    fn live_buffer_stamps_against_arrival() {
        let (tx, rx) = std::sync::mpsc::channel::<(i64, i64, usize)>();
        let tap = Tap::start(None, &[], move |qpc, f| {
            let _ = tx.send((qpc, clock::qpc_100ns(), f.len()));
        }, |e| eprintln!("{e:?}"))
        .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));
        drop(tap);
        let mut prev_end: Option<i64> = None;
        let (mut n, mut gaps, mut sum_end, mut sum_start, mut frames, mut worst) = (0, 0i64, 0i64, 0i64, 0usize, 0i64);
        while let Ok((qpc, arrival, len)) = rx.try_recv() {
            let dur = len as i64 * 10_000_000 / AUDIO_RATE as i64;
            if let Some(e) = prev_end {
                gaps = gaps.max((qpc - e).abs());
            }
            prev_end = Some(qpc + dur);
            sum_start += arrival - qpc;
            worst = worst.max(arrival - qpc);
            sum_end += arrival - (qpc + dur);
            frames += len;
            n += 1;
        }
        eprintln!(
            "{n} buffers, {frames} frames, avg frames/buffer {}, mean arrival-start {} us, worst {} us, mean arrival-end {} us, worst stamp discontinuity {} us",
            frames / n.max(1) as usize,
            sum_start / n.max(1) as i64 / 10,
            worst / 10,
            sum_end / n.max(1) as i64 / 10,
            gaps / 10
        );
        assert!(n > 10);
    }

    #[test]
    fn splits_frames_and_drops_a_partial_one() {
        let bytes = [1, 0, 2, 0, 0xff, 0xff, 0, 0x80, 9];
        assert_eq!(frames_of(&bytes), vec![[1, 2], [-1, i16::MIN]]);
    }
}
