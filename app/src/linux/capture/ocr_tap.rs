//! Full-resolution BGRA copies of sampled frames for OCR.
//!
//! Only the frames OCR actually reads are brought back from the GPU: a small
//! pipeline (`appsrc -> vapostproc -> BGRA -> appsink`) turns the window's
//! DMA-BUF into system memory on its own thread, so the GPU-to-CPU download
//! and the row copy never hold up the capture thread.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use super::va;
use crate::capture::{OcrFrame, PERF_STRIP, Shared};
use crate::clock;
use crate::gst as gst_util;
use crate::ocr::Image;

/// A converted frame is expected well within this; a stuck GPU job must not
/// wedge the thread forever.
const PULL_TIMEOUT: Duration = Duration::from_secs(3);

/// A frame to read, and what to send of it.
pub struct Job {
    pub buffer: gst::Buffer,
    pub caps: gst::Caps,
    pub ts_100ns: i64,
    /// Send the whole frame.
    pub full: bool,
    /// Send the overlay strip (the overhead test) as a `perf` frame.
    pub perf: bool,
}

pub struct OcrTap {
    tx: Option<Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OcrTap {
    pub fn spawn(shared: Arc<Shared>, gpu: Option<&Path>) -> Result<Self> {
        let va = gpu.and_then(va::elements);
        // One job in flight: a sample that finds the thread busy is skipped,
        // like a full OCR queue.
        let (tx, rx) = bounded::<Job>(1);
        let thread = std::thread::Builder::new().name("ocr-tap".into()).spawn(move || run(shared, va, rx)).context("spawn OCR tap")?;
        Ok(Self { tx: Some(tx), thread: Some(thread) })
    }

    /// Hands a frame over; false if the tap is still busy with the last one.
    pub fn offer(&self, job: Job) -> bool {
        match &self.tx {
            Some(tx) => !matches!(tx.try_send(job), Err(TrySendError::Full(_) | TrySendError::Disconnected(_))),
            None => false,
        }
    }
}

impl Drop for OcrTap {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Converter {
    caps: gst::Caps,
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
}

impl Converter {
    fn new(caps: &gst::Caps, va: Option<&va::Elements>) -> Result<Self> {
        let conv = match va {
            Some(v) => v.postproc.as_str(),
            None => "videoconvert",
        };
        let desc = format!("appsrc name=src format=time is-live=false block=true max-buffers=1 ! {conv} ! video/x-raw,format=BGRA ! appsink name=sink sync=false max-buffers=1 drop=false");
        let pipeline = gst::parse::launch(&desc).with_context(|| desc.clone())?.downcast::<gst::Pipeline>().map_err(|_| anyhow!("not a pipeline"))?;
        let src = pipeline.by_name("src").ok_or_else(|| anyhow!("no src"))?.downcast::<gst_app::AppSrc>().map_err(|_| anyhow!("src type"))?;
        src.set_caps(Some(caps));
        let sink = pipeline.by_name("sink").ok_or_else(|| anyhow!("no sink"))?.downcast::<gst_app::AppSink>().map_err(|_| anyhow!("sink type"))?;
        if let Some(v) = va {
            va::share_display(&pipeline, v);
            va::serialize_processing(&pipeline);
        }
        pipeline.set_state(gst::State::Playing).map_err(|e| anyhow!("start OCR converter: {e}"))?;
        Ok(Self { caps: caps.clone(), pipeline, src, sink })
    }

    /// The frame as tightly packed BGRA.
    fn convert(&self, mut buffer: gst::Buffer, n: u64) -> Result<Image> {
        {
            let b = buffer.get_mut().ok_or_else(|| anyhow!("shared buffer"))?;
            b.set_pts(gst::ClockTime::from_mseconds(n * 100));
        }
        self.src.push_buffer(buffer).map_err(|e| anyhow!("OCR converter refused a frame: {e}"))?;
        let sample = self.sink.try_pull_sample(gst::ClockTime::from_nseconds(PULL_TIMEOUT.as_nanos() as u64)).ok_or_else(|| anyhow!("the OCR converter produced nothing in {} s", PULL_TIMEOUT.as_secs()))?;
        let caps = sample.caps().ok_or_else(|| anyhow!("sample without caps"))?;
        let info = gst_video::VideoInfo::from_caps(caps)?;
        let buf = sample.buffer().ok_or_else(|| anyhow!("sample without buffer"))?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info).map_err(|_| anyhow!("can't read the converted frame"))?;
        let (w, h) = (info.width() as usize, info.height() as usize);
        let stride = frame.plane_stride()[0] as usize;
        let data = frame.plane_data(0)?;
        let mut bgra = Vec::with_capacity(w * h * 4);
        if stride == w * 4 {
            bgra.extend_from_slice(&data[..w * h * 4]);
        } else {
            for row in data.chunks(stride).take(h) {
                bgra.extend_from_slice(&row[..w * 4]);
            }
        }
        Ok(Image { width: w as u32, height: h as u32, bgra })
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// The overlay strip of a full frame (the overhead test reads this crop).
fn crop_strip(img: &Image) -> Option<Image> {
    let px = |f: f32, n: u32| ((f * n as f32) as u32).min(n);
    let [x0, y0, x1, y1] = PERF_STRIP;
    let (x0, y0, x1, y1) = (px(x0, img.width), px(y0, img.height), px(x1, img.width), px(y1, img.height).max(1));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut bgra = Vec::with_capacity(w * h * 4);
    for y in y0 as usize..y1 as usize {
        let start = (y * img.width as usize + x0 as usize) * 4;
        bgra.extend_from_slice(img.bgra.get(start..start + w * 4)?);
    }
    Some(Image { width: w as u32, height: h as u32, bgra })
}

fn run(shared: Arc<Shared>, va: Option<va::Elements>, rx: Receiver<Job>) {
    if gst_util::init().is_err() {
        return;
    }
    let mut conv: Option<Converter> = None;
    let mut n = 0u64;
    // Ends when the sender is dropped.
    while let Ok(job) = rx.recv() {
        if conv.as_ref().is_none_or(|c| c.caps != job.caps) {
            conv = match Converter::new(&job.caps, va.as_ref()) {
                Ok(c) => Some(c),
                Err(e) => {
                    log::warn!("OCR frame converter: {e:#}");
                    None
                }
            };
        }
        let Some(c) = &conv else { continue };
        n += 1;
        let t_ms = clock::qpc_to_epoch_ms(job.ts_100ns);
        match c.convert(job.buffer, n) {
            Ok(image) => {
                if job.perf
                    && let Some(strip) = crop_strip(&image)
                {
                    let _ = shared.ocr_tx.try_send(OcrFrame { t_ms, image: strip, perf: true });
                }
                if job.full {
                    let _ = shared.ocr_tx.try_send(OcrFrame { t_ms, image, perf: false });
                }
            }
            Err(e) => {
                log::warn!("OCR frame: {e:#}");
                // A converter that failed once is rebuilt for the next frame.
                conv = None;
            }
        }
    }
}
