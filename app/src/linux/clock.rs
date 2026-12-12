//! One clock for everything. Capture frames and audio packets are stamped on
//! `CLOCK_MONOTONIC` (what PipeWire's buffer timestamps and `pw_stream` times
//! use) in 100 ns units, the same units as upstream's QPC clock; this converts
//! them to unix-epoch milliseconds consistently.
//!
//! The function names keep upstream's (`qpc_*`) so callers are the same on both
//! platforms.
//!
//! Unlike QPC, `CLOCK_MONOTONIC` stops while the system is suspended, and an NTP
//! step moves the wall clock against it. So the epoch offset is not fixed: every
//! `now_ms` compares the wall clock with monotonic + offset and, past
//! `RECALIBRATE_100NS`, takes the new offset (and logs the jump). `now_ms` is
//! called many times a second by the engine, so this is the only place that
//! checks; `qpc_to_epoch_ms` just uses the current offset and costs no syscall.
//! A stamp converted after a jump therefore gets the new offset, which is
//! right for the stamps that matter: they are converted promptly, within
//! moments of being taken.

use std::sync::atomic::{AtomicI64, Ordering};

/// Not calibrated yet.
const UNSET: i64 = i64::MIN;
/// A wall-clock/monotonic disagreement above this (50 ms, well over the
/// scheduling jitter between reading the two clocks) is a real jump.
const RECALIBRATE_100NS: i64 = 500_000;

/// `epoch_100ns - monotonic_100ns`.
static OFFSET_100NS: AtomicI64 = AtomicI64::new(UNSET);

/// The new offset if the wall clock has moved against `mono_100ns + offset`
/// by more than the threshold, else None.
fn needs_recalibration(realtime_100ns: i64, mono_100ns: i64, offset: i64) -> Option<i64> {
    let fresh = realtime_100ns - mono_100ns;
    ((fresh - offset).abs() > RECALIBRATE_100NS).then_some(fresh)
}

/// (wall clock, monotonic) in 100 ns, the monotonic read at the midpoint of
/// two reads around the wall-clock one.
fn sample_clocks() -> (i64, i64) {
    let m1 = monotonic_100ns();
    let real = chrono::Utc::now().timestamp_micros() * 10;
    let m2 = monotonic_100ns();
    (real, m1 + (m2 - m1) / 2)
}

fn offset() -> i64 {
    let o = OFFSET_100NS.load(Ordering::Relaxed);
    if o != UNSET {
        return o;
    }
    let (real, mono) = sample_clocks();
    let _ = OFFSET_100NS.compare_exchange(UNSET, real - mono, Ordering::Relaxed, Ordering::Relaxed);
    OFFSET_100NS.load(Ordering::Relaxed)
}

// The casts only matter where time_t / c_long are narrower than i64.
#[allow(clippy::unnecessary_cast)]
fn monotonic_100ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    ts.tv_sec as i64 * 10_000_000 + ts.tv_nsec as i64 / 100
}

/// Current monotonic time in 100ns units (the base capture timestamps use).
pub fn qpc_100ns() -> i64 {
    monotonic_100ns()
}

/// Convert a monotonic 100ns timestamp to unix epoch milliseconds.
pub fn qpc_to_epoch_ms(t100ns: i64) -> i64 {
    (t100ns + offset()) / 10_000
}

pub fn now_ms() -> i64 {
    let current = offset();
    let (real, mono) = sample_clocks();
    if let Some(fresh) = needs_recalibration(real, mono, current) {
        log::info!("clock jumped by {} ms (suspend or time sync); recalibrated", (fresh - current) / 10_000);
        OFFSET_100NS.store(fresh, Ordering::Relaxed);
        return (mono + fresh) / 10_000;
    }
    (mono + current) / 10_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_matches_the_wall_clock() {
        let a = qpc_100ns();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = qpc_100ns();
        assert!(b - a >= 150_000, "20 ms is at least 150000 ticks, got {}", b - a);
        let wall = chrono::Utc::now().timestamp_millis();
        assert!((now_ms() - wall).abs() < 1_000, "{} vs {wall}", now_ms());
    }

    #[test]
    fn recalibrates_only_past_the_threshold() {
        let (mono, offset) = (1_000_000_000i64, 5_000_000_000_000i64);
        let real = |d: i64| mono + offset + d;
        assert_eq!(needs_recalibration(real(0), mono, offset), None);
        assert_eq!(needs_recalibration(real(RECALIBRATE_100NS), mono, offset), None);
        assert_eq!(needs_recalibration(real(-RECALIBRATE_100NS), mono, offset), None);
        assert_eq!(needs_recalibration(real(RECALIBRATE_100NS + 1), mono, offset), Some(offset + RECALIBRATE_100NS + 1));
        assert_eq!(needs_recalibration(real(-RECALIBRATE_100NS - 1), mono, offset), Some(offset - RECALIBRATE_100NS - 1));
        // A suspend: 10 minutes of wall time the monotonic clock never saw.
        let slept = 6_000_000_000;
        assert_eq!(needs_recalibration(real(slept), mono, offset), Some(offset + slept));
    }

    #[test]
    fn converts_ticks_to_milliseconds() {
        let t = qpc_100ns();
        assert_eq!(qpc_to_epoch_ms(t + 10_000) - qpc_to_epoch_ms(t), 1);
        assert_eq!(qpc_to_epoch_ms(t + 10_000_000) - qpc_to_epoch_ms(t), 1_000);
    }
}
