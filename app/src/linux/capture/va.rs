//! The VA-API elements for one GPU. GStreamer names the first VA device's
//! elements plainly (`vah264enc`) and every other device's with its render
//! node (`varenderD129h264enc`); frames must be encoded on the GPU that
//! renders them, so the names follow the compositor's GPU.

use std::path::Path;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use crate::gst as gst_util;

/// The element names for the VA device behind `node`, if any exist.
#[derive(Debug, Clone)]
pub struct Elements {
    pub postproc: String,
    pub h264enc: String,
}

/// The element for `node`: its own `varender...` one, or else the plain one,
/// which belongs to the first VA device (the only one without its own name).
fn name_for(node: &Path, plain: &str, infix: &str) -> Option<String> {
    let base = node.file_name()?.to_string_lossy().strip_prefix("render")?.to_string();
    let specific = format!("varender{base}{infix}");
    if gst_util::has_element(&specific) {
        Some(specific)
    } else if gst_util::has_element(plain) {
        Some(plain.to_string())
    } else {
        None
    }
}

pub fn elements(node: &Path) -> Option<Elements> {
    Some(Elements { postproc: name_for(node, "vapostproc", "postproc")?, h264enc: name_for(node, "vah264enc", "h264enc")? })
}

/// The DRM modifiers the video processor imports for XRGB8888 buffers; None
/// if the element can't say (any modifier is then tried).
pub fn import_modifiers(node: &Path) -> Option<Vec<u64>> {
    let name = elements(node)?.postproc;
    let factory = gst::ElementFactory::find(&name)?;
    for t in factory.static_pad_templates() {
        if t.direction() != gst::PadDirection::Sink {
            continue;
        }
        let caps = t.caps();
        for (s, features) in caps.iter_with_features() {
            if !features.contains("memory:DMABuf") {
                continue;
            }
            let list = s.value("drm-format").ok()?;
            let items: Vec<String> = match list.get::<gst::List>() {
                Ok(l) => l.iter().filter_map(|v| v.get::<String>().ok()).collect(),
                Err(_) => list.get::<String>().ok().into_iter().collect(),
            };
            let mods: Vec<u64> = items
                .iter()
                .filter_map(|i| {
                    let (fourcc, m) = i.split_once(':').map_or((i.as_str(), "0x0"), |(a, b)| (a, b));
                    (fourcc == "XR24").then(|| u64::from_str_radix(m.trim_start_matches("0x"), 16).ok()).flatten()
                })
                .collect();
            return Some(mods);
        }
    }
    None
}

/// The `GstContext` type that carries a VA display between elements.
const DISPLAY_CONTEXT: &str = "gst.va.display.handle";

/// One VA display per GPU for the whole process, kept for its lifetime.
///
/// Every pipeline would otherwise open a VA display of its own, and the
/// window buffers are the same `GstMemory` objects in all of them: GstVa
/// caches the VA surface it imports from a dma-buf on that memory, and a
/// surface cached by a pipeline's display is not a surface of the next
/// pipeline's display (each chunk's encoder, and each rebuilt OCR converter,
/// is a new pipeline). The next pipeline then renders from a surface id that
/// is invalid in its display (`vaRenderPicture: invalid VASurfaceID`, the
/// picture is dropped) or names something else or freed (a segfault in
/// `vaEndPicture`). With one display shared by all of them, a cached surface
/// is valid in every pipeline.
static DISPLAYS: Mutex<Vec<(String, gst::Context)>> = Mutex::new(Vec::new());

/// The shared display's context for the GPU `va` belongs to, opening the
/// display the first time.
fn display_context(va: &Elements) -> Option<gst::Context> {
    let mut all = DISPLAYS.lock();
    if let Some((_, c)) = all.iter().find(|(n, _)| *n == va.postproc) {
        return Some(c.clone());
    }
    // An element opens the display when it goes to READY and announces it
    // with a have-context message; the context holds the display after the
    // element is gone.
    let pipeline = gst::Pipeline::new();
    let probe = gst::ElementFactory::make(&va.postproc).build().ok()?;
    pipeline.add(&probe).ok()?;
    let bus = pipeline.bus()?;
    pipeline.set_state(gst::State::Ready).ok()?;
    let found = bus.timed_pop_filtered(gst::ClockTime::from_seconds(2), &[gst::MessageType::HaveContext]).and_then(|m| match m.view() {
        gst::MessageView::HaveContext(c) => Some(c.context()),
        _ => None,
    });
    let _ = pipeline.set_state(gst::State::Null);
    let ctx = found.filter(|c| c.context_type() == DISPLAY_CONTEXT)?;
    all.push((va.postproc.clone(), ctx.clone()));
    Some(ctx)
}

/// Makes the VA elements of `pipeline` that belong to `va`'s GPU use the
/// process-wide display. Call before the pipeline leaves NULL.
pub fn share_display(pipeline: &gst::Pipeline, va: &Elements) {
    let Some(ctx) = display_context(va) else {
        log::warn!("VA display can't be shared; each pipeline opens its own");
        return;
    };
    // The first VA device's elements are named plainly, the others' with the
    // render node (see `name_for`).
    let prefix = va.postproc.strip_suffix("postproc").filter(|p| p.starts_with("varender"));
    for e in pipeline.iterate_recurse().into_iter().flatten() {
        let Some(name) = e.factory().map(|f| f.name().to_string()) else { continue };
        let ours = match prefix {
            Some(p) => name.starts_with(p),
            None => name.starts_with("va") && !name.starts_with("varender"),
        };
        if ours {
            e.set_context(&ctx);
        }
    }
}

/// Lets one video processor at a time run a picture.
///
/// radeonsi's VA video processing is not safe for two contexts working at
/// once: the encoder's `vapostproc` and the OCR converter's (separate
/// pipelines, so separate streaming threads) run `vaBeginPicture` ..
/// `vaEndPicture` together on the same GPU, and that ended in a segfault
/// inside `vaEndPicture` within minutes. A probe on the element's sink pad
/// takes the gate before a picture is processed and one on its source pad
/// gives it back once the processed picture comes out.
pub fn serialize_processing(pipeline: &gst::Pipeline) {
    for e in pipeline.iterate_recurse().into_iter().flatten() {
        if e.factory().is_none_or(|f| !f.name().ends_with("postproc")) {
            continue;
        }
        let id = e.as_ptr() as usize;
        if let Some(sink) = e.static_pad("sink") {
            sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                GATE.enter(id);
                gst::PadProbeReturn::Ok
            });
        }
        if let Some(src) = e.static_pad("src") {
            src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                GATE.leave(id);
                gst::PadProbeReturn::Ok
            });
        }
    }
}

/// Longest a processor waits for the gate: a picture that was dropped never
/// reaches the source pad, so the holder's release can be missing.
const GATE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

static GATE: Gate = Gate { holder: Mutex::new(None), freed: parking_lot::Condvar::new() };

struct Gate {
    /// The element (by address) that is processing a picture.
    holder: Mutex<Option<usize>>,
    freed: parking_lot::Condvar,
}

impl Gate {
    fn enter(&self, id: usize) {
        let mut h = self.holder.lock();
        let deadline = std::time::Instant::now() + GATE_WAIT;
        // The holder asking again means its last picture was dropped.
        while h.is_some_and(|o| o != id) {
            if self.freed.wait_until(&mut h, deadline).timed_out() {
                break;
            }
        }
        *h = Some(id);
    }

    fn leave(&self, id: usize) {
        let mut h = self.holder.lock();
        if *h == Some(id) {
            *h = None;
            self.freed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_admits_one_holder_and_survives_a_missing_release() {
        let g = Gate { holder: Mutex::new(None), freed: parking_lot::Condvar::new() };
        g.enter(1);
        // A second processor waits for the first to leave.
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                g.enter(2);
                *g.holder.lock()
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(*g.holder.lock(), Some(1));
            g.leave(1);
            assert_eq!(h.join().unwrap(), Some(2));
        });
        // Leaving as a non-holder changes nothing; a holder that never left
        // (its picture was dropped) is overruled after the wait.
        g.leave(1);
        assert_eq!(*g.holder.lock(), Some(2));
        let t = std::time::Instant::now();
        g.enter(3);
        assert!(t.elapsed() >= GATE_WAIT && *g.holder.lock() == Some(3));
    }
}
