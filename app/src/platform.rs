//! Small operating-system services the shared code needs, one implementation per
//! platform (`windows/platform.rs`, `linux/platform.rs`): thread priority, COM
//! (Windows only), where the app keeps its files, opening files and links,
//! single-instance handling, and a few helpers of the developer tools.
//!
//! Callers use `crate::platform::...` and never test the platform themselves.

#[cfg(windows)]
#[path = "windows/platform.rs"]
mod imp;
#[cfg(target_os = "linux")]
#[path = "linux/platform.rs"]
mod imp;

pub use imp::*;

/// How far below normal a thread runs, so the game keeps the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadPriority {
    /// Windows `THREAD_PRIORITY_BELOW_NORMAL` (the OCR thread).
    BelowNormal,
    /// Windows `THREAD_PRIORITY_LOWEST` (post-match work).
    Lowest,
}
