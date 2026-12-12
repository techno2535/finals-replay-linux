//! Test footage made with GStreamer, so tests of the readers don't need
//! media in the repository: small H.264 + AAC MP4s, plain or fragmented the
//! way the recorder writes them.

use std::path::Path;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::gst as common;

pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames: u32,
    pub audio: bool,
    /// `mp4mux fragment-duration` in ms.
    pub fragment_ms: Option<u32>,
    pub key_int: u32,
    /// Luma and chroma of frame `i`'s every pixel, as NV12 bytes.
    pub fill: Box<dyn Fn(u32) -> (u8, u8)>,
}

impl Default for Spec {
    fn default() -> Self {
        Self { width: 320, height: 240, fps: 30, frames: 150, audio: true, fragment_ms: None, key_int: 30, fill: Box::new(|i| ((20 + (i * 3) % 200) as u8, 128)) }
    }
}

/// The first H.264 encoder this machine has, with the properties that make
/// keyframes regular and drop B-frames.
fn encoder(key_int: u32) -> Option<String> {
    ["x264enc", "vah264enc", "openh264enc"].into_iter().find(|e| common::has_element(e)).map(|e| match e {
        "x264enc" => format!("x264enc key-int-max={key_int} bframes=0 speed-preset=ultrafast"),
        "vah264enc" => format!("vah264enc key-int-max={key_int} b-frames=0"),
        _ => format!("openh264enc gop-size={key_int}"),
    })
}

/// Can test footage be made here (an H.264 and an AAC encoder exist)?
pub fn available() -> bool {
    common::init().is_ok() && encoder(30).is_some() && common::has_element("avenc_aac") && common::has_element("mp4mux")
}

/// Writes `spec`'s footage to `path`.
pub fn write(path: &Path, spec: &Spec) -> anyhow::Result<()> {
    common::init()?;
    let enc = encoder(spec.key_int).ok_or_else(|| anyhow::anyhow!("no H.264 encoder"))?;
    let frag = spec.fragment_ms.map(|ms| format!("fragment-duration={ms}")).unwrap_or_default();
    let audio = if spec.audio {
        let n = (spec.frames as u64 * 48_000 / spec.fps as u64).div_ceil(1024);
        format!("audiotestsrc num-buffers={n} samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux.")
    } else {
        String::new()
    };
    let launch = format!(
        "appsrc name=vsrc format=time caps=video/x-raw,format=NV12,width={w},height={h},framerate={f}/1 ! videoconvert ! {enc} ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! mux. {audio} mp4mux name=mux {frag} ! filesink name=out",
        w = spec.width,
        h = spec.height,
        f = spec.fps
    );
    let pipeline = gst::parse::launch(&launch)?.downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("not a pipeline"))?;
    pipeline.by_name("out").ok_or_else(|| anyhow::anyhow!("no filesink"))?.set_property("location", path.to_str().ok_or_else(|| anyhow::anyhow!("path"))?);
    let src = pipeline.by_name("vsrc").and_then(|e| e.downcast::<gst_app::AppSrc>().ok()).ok_or_else(|| anyhow::anyhow!("no appsrc"))?;
    pipeline.set_state(gst::State::Playing)?;
    let (w, h) = (spec.width as usize, spec.height as usize);
    for i in 0..spec.frames {
        let (y, uv) = (spec.fill)(i);
        let mut buf = gst::Buffer::with_size(w * h * 3 / 2)?;
        {
            let b = buf.get_mut().ok_or_else(|| anyhow::anyhow!("buffer"))?;
            b.set_pts(gst::ClockTime::from_nseconds(i as u64 * 1_000_000_000 / spec.fps as u64));
            b.set_duration(gst::ClockTime::from_nseconds(1_000_000_000 / spec.fps as u64));
            let mut m = b.map_writable()?;
            m[..w * h].fill(y);
            m[w * h..].fill(uv);
        }
        src.push_buffer(buf).map_err(|e| anyhow::anyhow!("push: {e:?}"))?;
    }
    src.end_of_stream().map_err(|e| anyhow::anyhow!("eos: {e:?}"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow::anyhow!("no bus"))?;
    let msg = bus.timed_pop_filtered(gst::ClockTime::from_seconds(60), &[gst::MessageType::Eos, gst::MessageType::Error]);
    let res = match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(()),
        Some(gst::MessageView::Error(e)) => Err(common::bus_error(e)),
        _ => Err(anyhow::anyhow!("test footage took too long")),
    };
    let _ = pipeline.set_state(gst::State::Null);
    res
}

/// A scratch directory for one test.
pub fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("fr-media-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::create_dir_all(&d);
    d
}
