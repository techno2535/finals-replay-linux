//! What the recorder needs from a frame source, so the compositor protocol
//! (`hypr`) can be replaced, or a portal/PipeWire source added, without
//! touching the chunk logic.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use gstreamer as gst;

/// How often a source calls `FrameSink::tick` when nothing else happened.
/// Short enough that a stop request, a paused recording or a static picture
/// (the compositor only sends frames when the window changes) is noticed
/// promptly; ten wake-ups a second cost nothing.
pub const TICK_MS: u64 = 100;

/// One captured frame of the window.
pub struct Frame {
    /// The picture, in GPU memory (`memory:DMABuf`) where the source can give
    /// it, else system memory. Unstamped: the recorder sets PTS and duration.
    pub buffer: gst::Buffer,
    /// Caps describing `buffer`, at the window's full size.
    pub caps: gst::Caps,
    pub width: u32,
    pub height: u32,
    /// When the compositor captured it, on the `clock` timeline (100 ns).
    pub ts_100ns: i64,
}

/// What a source delivers frames to; runs on the source's thread.
pub trait FrameSink {
    /// The source is set up and about to deliver frames. `gpu` is the render
    /// node the frames live on, when they are GPU buffers.
    fn started(&mut self, gpu: Option<&Path>);
    /// A new frame of the window.
    fn frame(&mut self, frame: Frame);
    /// A picture was due but every buffer was still in use downstream.
    fn dropped(&mut self);
    /// At least every `TICK_MS` while nothing arrives.
    fn tick(&mut self);
    /// The time (100 ns) the sink wants between frames; sources use it to ask
    /// the compositor for no more pictures than are needed.
    fn interval_100ns(&self) -> i64;
}

/// Why a source's `run` returned.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The stop flag was set.
    Stopped,
    /// The window went away.
    Closed,
}

pub trait FrameSource: Send {
    /// Delivers frames to `sink` until `stop` is set or the window closes.
    /// Blocks; call it on a thread of its own.
    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<End>;
}
