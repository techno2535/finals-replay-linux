//! GStreamer startup and error plumbing shared by all Linux media code
//! (footage reading, capture, audio).

use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;

/// Initialises GStreamer once per process; later calls return the first
/// outcome. Call it before creating any element or pipeline.
pub fn init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|e| format!("GStreamer failed to start: {e}"))).clone().map_err(|e| anyhow!(e))
}

/// Is the element factory installed (a plugin may be missing on a machine)?
pub fn has_element(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

/// A bus error as an `anyhow` error naming the element that raised it.
pub fn bus_error(e: &gst::message::Error) -> anyhow::Error {
    let who = e.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "?".into());
    match e.debug() {
        Some(d) => anyhow!("{who}: {} ({d})", e.error()),
        None => anyhow!("{who}: {}", e.error()),
    }
}

/// GStreamer elements the app needs, with the Arch package that has each and
/// what is lost without it.
const NEEDED: &[(&str, &str, &str)] = &[
    ("vah264enc", "gst-plugin-va", "hardware video encoding"),
    ("vapostproc", "gst-plugin-va", "GPU frame conversion"),
    ("pipewiresrc", "gst-plugin-pipewire", "game audio capture"),
    ("avenc_aac", "gst-libav", "audio in recordings"),
    ("mp4mux", "gst-plugins-good", "writing recordings"),
    ("qtdemux", "gst-plugins-good", "reading recordings"),
    ("h264parse", "gst-plugins-bad-libs", "writing recordings"),
    ("aacparse", "gst-plugins-good", "audio in recordings"),
    ("avdec_h264", "gst-libav", "playing recordings without the GPU"),
    ("audioconvert", "gst-plugins-base", "audio in recordings"),
];

/// One line per missing element in `NEEDED`, naming the package to install.
pub fn missing_elements() -> Vec<String> {
    if init().is_err() {
        return vec!["GStreamer failed to start; install gstreamer and its plugin packages".into()];
    }
    NEEDED.iter().filter(|(name, _, _)| !has_element(name)).map(|(name, pkg, what)| format!("GStreamer element {name} is missing ({what}); install {pkg}")).collect()
}
