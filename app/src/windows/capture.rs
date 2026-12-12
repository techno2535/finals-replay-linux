//! Windows side of `capture::start`: Windows Graphics Capture driving `Capture`.

use std::sync::Arc;
use std::time::Duration;

use windows_capture::capture::{CaptureControl, GraphicsCaptureApiHandler};
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings as CapSettings,
};
use windows_capture::window::Window;

use super::{Capture, Shared};
use crate::game::WindowId;

/// A running window capture.
pub struct CaptureHandle(CaptureControl<Capture, anyhow::Error>);

impl CaptureHandle {
    /// The capture has ended on its own (the window closed).
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    /// Ends the capture (the chunk being written is finished).
    pub fn stop(self) -> anyhow::Result<()> {
        self.0.stop().map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Starts capturing `window` at up to `fps` frames a second into `shared`:
/// frames are encoded into chunks while `shared.want_record` is set, and
/// sampled for OCR. Returns once capture is running; the work is on its own
/// threads.
pub fn start(shared: Arc<Shared>, window: WindowId, fps: u32) -> anyhow::Result<CaptureHandle> {
    let interval = Duration::from_micros((1_000_000 / fps.max(1) as u64) * 9 / 10);
    let cs = CapSettings::new(
        Window::from_raw_hwnd(window.0),
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(interval),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        shared,
    );
    let control = Capture::start_free_threaded(cs).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(CaptureHandle(control))
}
