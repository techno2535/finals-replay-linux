//! Decoding H.264 footage to NV12 frames, for `video::VideoReader` and
//! `align::Reader`.
//!
//! `filesrc ! qtdemux ! h264parse ! <decoder> ! appsink`, where the decoder is
//! the GPU's (`vah264dec`, VA-API) when it works and `avdec_h264` (CPU)
//! otherwise. The VA decoder hands out frames in GPU memory, so a frame is
//! only copied to the CPU when somebody maps it: a reader that samples one
//! frame in twenty pays for one in twenty. The CPU path decodes to I420 and
//! `videoconvert` makes the NV12 (about 7% of the decode time); the appsink
//! only accepts NV12 so both paths give the same bytes layout.
//!
//! Timestamps are the buffers' presentation times (the container's, with its
//! edit list applied by `qtdemux`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use parking_lot::Mutex;

use super::gst as common;

/// A decoded NV12 picture: luma and interleaved chroma planes sharing one stride.
pub(crate) struct Nv12<'a> {
    pub y: &'a [u8],
    pub uv: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// A pipeline that makes no frame (or end of stream) for this long is stuck:
/// the read fails instead of freezing whoever is reading. Waits on an event,
/// not polling; a seek in a long GOP is far below it.
const STALL: gst::ClockTime = gst::ClockTime::from_seconds(30);

pub(crate) struct Decoder {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    /// The first error the pipeline reported.
    error: Arc<Mutex<Option<String>>>,
    /// The first frame, pulled while opening to learn the picture's size.
    pending: Mutex<Option<gst::Sample>>,
    /// Decoding on the GPU (for logs and tests).
    #[allow(dead_code)]
    pub hardware: bool,
    pub width: u32,
    pub height: u32,
}

thread_local! {
    static CPU_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with decoders opened on this thread restricted to the CPU one.
/// For work done while the GPU is encoding: a VA-API decode of a high-rate
/// chunk running next to `vah264enc` held the encoder up for seconds (the
/// recording lost frames), while the same decode on the CPU did not.
///
/// It is also as gentle as it can be next to a running game: one decoder
/// thread, and the calling thread (whose children, the pipeline's streaming
/// threads, inherit it) runs at SCHED_IDLE and nice 19 until `f` returns.
pub(crate) fn with_cpu_decoder<R>(f: impl FnOnce() -> R) -> R {
    let before = CPU_ONLY.with(|c| c.replace(true));
    let _low = LowPriority::enter();
    let r = f();
    CPU_ONLY.with(|c| c.set(before));
    r
}

/// The calling thread at the lowest CPU priority, restored on drop.
struct LowPriority {
    nice: libc::c_int,
    policy: libc::c_int,
    param: libc::sched_param,
}

impl LowPriority {
    fn enter() -> Self {
        // SAFETY: plain syscalls on the calling thread (tid 0 = itself) with
        // valid arguments; failures leave the priority as it was.
        unsafe {
            let tid = libc::gettid() as libc::id_t;
            let nice = libc::getpriority(libc::PRIO_PROCESS, tid);
            let policy = libc::sched_getscheduler(0);
            let mut param = libc::sched_param { sched_priority: 0 };
            libc::sched_getparam(0, &mut param);
            libc::setpriority(libc::PRIO_PROCESS, tid, 19);
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &libc::sched_param { sched_priority: 0 });
            Self { nice, policy, param }
        }
    }
}

impl Drop for LowPriority {
    fn drop(&mut self) {
        // SAFETY: as in `enter`. Lowering is always allowed, but raising nice
        // back needs RLIMIT_NICE, so a refusal is ignored (the thread is one
        // that ends right after).
        unsafe {
            libc::sched_setscheduler(0, self.policy, &self.param);
            libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, self.nice);
        }
    }
}

/// Which decoders to try, best first. `FR_DECODER=sw|va` forces one (for
/// measuring and for working around a broken driver).
fn candidates() -> Vec<bool> {
    match std::env::var("FR_DECODER").as_deref() {
        Ok("sw") => vec![false],
        Ok("va") => vec![true],
        _ if CPU_ONLY.with(|c| c.get()) => vec![false],
        _ if common::has_element("vah264dec") => vec![true, false],
        _ => vec![false],
    }
}

impl Decoder {
    /// Opens `path` and decodes its first frame. A GPU decoder that fails
    /// before producing it is replaced by the CPU one.
    pub fn open(path: &Path) -> Result<Self> {
        common::init()?;
        let mut last = None;
        for hw in candidates() {
            match Self::start(path, hw) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    log::warn!("footage: {} decoder failed on {}: {e:#}", if hw { "VA-API" } else { "software" }, path.display());
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("no decoder"))).with_context(|| format!("open {}", path.display()))
    }

    pub(crate) fn start(path: &Path, hw: bool) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let make = |name: &str| gst::ElementFactory::make(name).build().with_context(|| format!("GStreamer element {name} is missing"));
        let src = make("filesrc")?;
        src.set_property("location", path.to_str().ok_or_else(|| anyhow!("path isn't UTF-8"))?);
        let demux = make("qtdemux")?;
        let parse = make("h264parse")?;
        let parse2 = parse.clone();
        let dec = make(if hw { "vah264dec" } else { "avdec_h264" })?;
        let caps = if hw {
            gst::Caps::builder("video/x-raw").features(["memory:VAMemory"]).field("format", "NV12").build()
        } else {
            // The CPU decoder runs on a few cores only: this is background work.
            dec.set_property("max-threads", if CPU_ONLY.with(|c| c.get()) { 1i32 } else { 4i32 });
            gst::Caps::builder("video/x-raw").field("format", "NV12").build()
        };
        let sink = gst_app::AppSink::builder().caps(&caps).sync(false).max_buffers(4).drop(false).build();
        let mut chain = vec![src.clone(), demux.clone(), parse.clone(), dec];
        if !hw {
            chain.push(make("videoconvert")?);
        }
        chain.push(sink.clone().upcast());
        pipeline.add_many(&chain)?;
        src.link(&demux)?;
        gst::Element::link_many(&chain[2..])?;
        // The video pad shows up once the file's header is read.
        demux.connect_pad_added(move |_, pad| {
            if pad.name().starts_with("video_")
                && let Some(sinkpad) = parse.static_pad("sink")
                && !sinkpad.is_linked()
                && let Err(e) = pad.link(&sinkpad)
            {
                log::warn!("footage: can't link the video stream: {e}");
            }
        });

        let error = Arc::new(Mutex::new(None::<String>));
        let starting = Arc::new(AtomicBool::new(true));
        let weak_sink = sink.downgrade();
        // Records the first error and ends the appsink's stream so a pull
        // that is waiting returns at once.
        let fail = {
            let (err, weak, starting) = (error.clone(), weak_sink.clone(), starting.clone());
            move |what: String| {
                err.lock().get_or_insert(what);
                // While `set_state` runs, an error is posted from the thread
                // that is inside it, and an event sent to the sink from there
                // deadlocks. `start` checks for the error when it returns.
                if starting.load(Ordering::Acquire) {
                    return;
                }
                if let Some(pad) = weak.upgrade().and_then(|s| s.static_pad("sink")) {
                    pad.send_event(gst::event::Eos::new());
                }
            }
        };
        let (fail_demux, fail_bus) = (fail.clone(), fail);
        let parse_check = parse2;
        demux.connect_no_more_pads(move |_| {
            if parse_check.static_pad("sink").is_some_and(|p| !p.is_linked()) {
                fail_demux("the file has no video stream".into());
            }
        });
        // Runs on the streaming thread.
        pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Error(e) = msg.view() {
                fail_bus(format!("{:#}", common::bus_error(e)));
            }
            gst::BusSyncReply::Drop
        });

        let mut d = Self { pipeline, sink, error, pending: Mutex::new(None), hardware: hw, width: 0, height: 0 };
        let started = d.pipeline.set_state(gst::State::Playing);
        starting.store(false, Ordering::Release);
        started.map_err(|_| d.failure("won't start"))?;
        if let Some(e) = d.error.lock().clone() {
            return Err(anyhow!(e));
        }
        let first = d.pull()?.ok_or_else(|| anyhow!("the file has no video frames"))?;
        let info = Self::info(&first)?;
        d.width = info.width();
        d.height = info.height();
        *d.pending.lock() = Some(first);
        Ok(d)
    }

    /// The pipeline's own error if it reported one, else `what`.
    fn failure(&self, what: &str) -> anyhow::Error {
        match self.error.lock().clone() {
            Some(e) => anyhow!(e),
            None => anyhow!("{what}"),
        }
    }

    fn info(sample: &gst::Sample) -> Result<gst_video::VideoInfo> {
        let caps = sample.caps().ok_or_else(|| anyhow!("frame without caps"))?;
        Ok(gst_video::VideoInfo::from_caps(caps)?)
    }

    fn pull(&self) -> Result<Option<gst::Sample>> {
        if let Some(s) = self.sink.try_pull_sample(STALL) {
            return Ok(Some(s));
        }
        match self.error.lock().clone() {
            Some(e) => Err(anyhow!(e)),
            None if self.sink.is_eos() => Ok(None),
            None => Err(anyhow!("the decoder stalled for {STALL}")),
        }
    }

    /// The next frame, or None at the end of the file.
    pub fn next(&self) -> Result<Option<gst::Sample>> {
        if let Some(s) = self.pending.lock().take() {
            return Ok(Some(s));
        }
        self.pull()
    }

    /// Moves to the frame at `ms` exactly: decoding restarts at the keyframe
    /// before it and the frames before `ms` are dropped, so the next frame
    /// is the first one at or after `ms`.
    pub fn seek(&self, ms: i64) -> Result<()> {
        *self.pending.lock() = None;
        let to = gst::ClockTime::from_mseconds(ms.max(0) as u64);
        self.pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, to).map_err(|_| self.failure(&format!("can't seek to {ms} ms")))
    }

    /// The frame's presentation time in ms from the start of the video: the
    /// stream time, so a file whose first frames are hidden by an edit list
    /// (a stream copied from the middle of a longer one) starts at 0 as it
    /// does in every player, and `seek` takes the same times.
    pub fn ms(sample: &gst::Sample) -> Option<i64> {
        let b = sample.buffer()?;
        let pts = b.pts().or(b.dts())?;
        let t = sample.segment().and_then(|s| s.downcast_ref::<gst::ClockTime>()).and_then(|s| s.to_stream_time(pts)).unwrap_or(pts);
        Some((t.nseconds() / 1_000_000) as i64)
    }

    /// Runs `f` on the frame's pixels (copied to the CPU if they are on the GPU).
    pub fn with_nv12<R>(sample: &gst::Sample, f: impl FnOnce(&Nv12) -> R) -> Result<R> {
        let info = Self::info(sample)?;
        let buf = sample.buffer().ok_or_else(|| anyhow!("frame without data"))?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info).map_err(|_| anyhow!("can't read the frame's memory"))?;
        let stride = frame.plane_stride()[0] as usize;
        let (y, uv) = (frame.plane_data(0)?, frame.plane_data(1)?);
        Ok(f(&Nv12 { y, uv, stride, width: info.width() as usize, height: info.height() as usize }))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inside `with_cpu_decoder` only the CPU decoder is tried, on that
    /// thread alone, and the choice is back afterwards (nested too).
    #[test]
    fn cpu_decoder_scope_restricts_the_candidates() {
        if std::env::var_os("FR_DECODER").is_some() {
            return; // forced from outside: the scope doesn't matter
        }
        common::init().unwrap();
        let before = candidates();
        with_cpu_decoder(|| {
            assert_eq!(candidates(), vec![false]);
            with_cpu_decoder(|| assert_eq!(candidates(), vec![false]));
            assert_eq!(candidates(), vec![false], "the outer scope is still in force");
            assert_eq!(std::thread::spawn(candidates).join().unwrap(), before, "other threads are not affected");
        });
        assert_eq!(candidates(), before);
    }
}
