//! The microphone check in Settings: the chosen mic at the chosen volume,
//! played straight back on the default output device, with its level.
//!
//! Capture is the recording's own (`mic::spawn`). Playback keeps only a few
//! tens of milliseconds queued, dropping the oldest audio past that, so what
//! you hear stays close to what you say.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use anyhow::Result;
use parking_lot::Mutex;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
};
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

#[cfg(windows)]
use crate::audio_mix::{MicTimeline, gain_of, meter_level, scale};
use crate::encoder::AUDIO_RATE;
#[cfg(windows)]
use crate::encoder::{AUDIO_BLOCK, AUDIO_CHANNELS};

#[cfg_attr(not(windows), allow(dead_code))]
/// Most audio queued for playback (80 ms); older audio is dropped.
const MAX_QUEUED: usize = AUDIO_RATE as usize * 80 / 1000;
#[cfg_attr(not(windows), allow(dead_code))]
/// Playback starts once this much is queued (20 ms), to ride out jitter.
const START_QUEUED: usize = AUDIO_RATE as usize * 20 / 1000;
#[cfg_attr(not(windows), allow(dead_code))]
/// The check ends itself when its level goes unread this long (the Settings
/// page closed without stopping it).
const UNWATCHED: Duration = Duration::from_secs(2);

/// A running mic check; stops when dropped or no longer watched.
pub struct MicTest {
    volume: Arc<AtomicU32>,
    read: Arc<Mutex<Instant>>,
    level: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MicTest {
    /// Starts checking `device` (a device id, empty for the default) at
    /// `volume` percent.
    pub fn start(device: String, volume: u32) -> Self {
        let volume = Arc::new(AtomicU32::new(volume));
        let level = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let read = Arc::new(Mutex::new(Instant::now()));
        let (v, l, s, rd) = (volume.clone(), level.clone(), stop.clone(), read.clone());
        let thread = std::thread::Builder::new()
            .name("mic-test".into())
            .spawn(move || run(device, &v, &l, &s, &rd))
            .expect("spawn mic test thread");
        Self { volume, read, level, stop, thread: Some(thread) }
    }

    pub fn set_volume(&self, volume: u32) {
        self.volume.store(volume, Ordering::Relaxed);
    }

    /// The latest level, 0 to 1 (see `meter_level`), or none once the
    /// check has ended itself.
    pub fn level(&self) -> Option<f32> {
        if self.stop.load(Ordering::Relaxed) {
            return None;
        }
        *self.read.lock() = Instant::now();
        Some(f32::from_bits(self.level.load(Ordering::Relaxed)))
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
/// Audio waiting to be played: capped at `MAX_QUEUED`, oldest dropped, and
/// held back until `START_QUEUED` has built up after running dry.
#[derive(Debug, Default)]
struct PlayQueue {
    frames: VecDeque<[i16; 2]>,
    playing: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl PlayQueue {
    fn push(&mut self, frames: &[[i16; 2]]) {
        self.frames.extend(frames.iter().copied());
        if self.frames.len() > MAX_QUEUED {
            let extra = self.frames.len() - MAX_QUEUED;
            self.frames.drain(..extra);
        }
    }

    /// Up to `room` frames to play now.
    fn pop(&mut self, room: usize) -> Vec<[i16; 2]> {
        if !self.playing && self.frames.len() < START_QUEUED {
            return Vec::new();
        }
        let n = room.min(self.frames.len());
        let out: Vec<_> = self.frames.drain(..n).collect();
        self.playing = !self.frames.is_empty();
        out
    }
}

#[cfg(windows)]
fn run(device: String, volume: &AtomicU32, level: &AtomicU32, stop: &Arc<AtomicBool>, read: &Mutex<Instant>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let timeline = Arc::new(Mutex::new(MicTimeline::default()));
    let live = Arc::new(AtomicBool::new(false));
    let mic = crate::mic::spawn(device, timeline.clone(), live, stop.clone());
    let mut out: Option<Output> = None;
    let mut retry = Instant::now();
    let mut queue = PlayQueue::default();
    let mut warned = false;
    let mut last_audio = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if read.lock().elapsed() > UNWATCHED {
            log::info!("microphone check: no longer watched; stopping");
            stop.store(true, Ordering::Relaxed);
            break;
        }
        let gain = gain_of(volume.load(Ordering::Relaxed));
        let frames: Vec<[i16; 2]> = timeline.lock().take().into_iter().map(|f| [scale(f[0], gain), scale(f[1], gain)]).collect();
        // Nothing arriving (mic unplugged or stalled) reads as silence.
        if !frames.is_empty() || last_audio.elapsed() > Duration::from_millis(200) {
            level.store(meter_level(&frames).to_bits(), Ordering::Relaxed);
        }
        if !frames.is_empty() {
            last_audio = Instant::now();
        }
        queue.push(&frames);
        if out.is_none() && Instant::now() >= retry {
            match unsafe { Output::open() } {
                Ok(o) => out = Some(o),
                Err(e) => {
                    if !warned {
                        log::warn!("microphone check playback: {e:#}");
                        warned = true;
                    }
                    retry = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        if let Some(o) = &out {
            if let Err(e) = unsafe { o.feed(&mut queue) } {
                log::warn!("microphone check playback: {e:#}");
                out = None;
                retry = Instant::now() + Duration::from_secs(1);
            }
        }
    }
    if let Some(o) = out {
        unsafe {
            let _ = o.client.Stop();
        }
    }
    let _ = mic.join();
}

#[cfg(windows)]
/// The default output device, playing s16 stereo at `AUDIO_RATE`.
struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    size: u32,
}

#[cfg(windows)]
impl Output {
    unsafe fn open() -> Result<Self> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: AUDIO_CHANNELS as u16,
                nSamplesPerSec: AUDIO_RATE,
                nAvgBytesPerSec: AUDIO_RATE * AUDIO_BLOCK,
                nBlockAlign: AUDIO_BLOCK as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 500_000, 0, &fmt, None)?;
            let size = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, render, size })
        }
    }

    /// Hands the device what fits of the queue.
    unsafe fn feed(&self, queue: &mut PlayQueue) -> Result<()> {
        unsafe {
            let room = self.size.saturating_sub(self.client.GetCurrentPadding()?) as usize;
            let frames = queue.pop(room);
            if frames.is_empty() {
                return Ok(());
            }
            let n = frames.len() as u32;
            let p = self.render.GetBuffer(n)?;
            let bytes: Vec<u8> = frames.iter().flat_map(|f| [f[0].to_le_bytes(), f[1].to_le_bytes()]).flatten().collect();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            self.render.ReleaseBuffer(n, 0)?;
            Ok(())
        }
    }
}

/// The platform's capture-and-playback loop, `run`, which the check's thread
/// runs (the Windows one plays through WASAPI).
#[cfg(target_os = "linux")]
#[path = "linux/mic_test.rs"]
mod platform;
#[cfg(target_os = "linux")]
use platform::run;

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs on this machine's real mic and speakers (`--ignored`): the check
    /// starts, reads a level, follows the volume, and ends itself unwatched.
    #[test]
    #[ignore]
    fn runs_on_real_devices() {
        crate::logging::init(None);
        // FR_MIC picks a mic by part of its name; else the default.
        let want = std::env::var("FR_MIC").unwrap_or_default().to_lowercase();
        let dev = crate::mic::list().into_iter().find(|d| !want.is_empty() && d.name.to_lowercase().contains(&want));
        eprintln!("mic: {}", dev.as_ref().map_or("default", |d| d.name.as_str()));
        let t = MicTest::start(dev.map(|d| d.id).unwrap_or_default(), 100);
        let mut peak = 0f32;
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(100));
            peak = peak.max(t.level().expect("running"));
        }
        t.set_volume(0);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(t.level(), Some(0.0), "muted");
        eprintln!("peak level at 100%: {peak}");
        std::thread::sleep(UNWATCHED + Duration::from_millis(300));
        assert_eq!(t.level(), None, "ended unwatched");
    }

    #[test]
    fn play_queue_stays_short() {
        let mut q = PlayQueue::default();
        // Waits for a little to build up before playing.
        q.push(&vec![[1, 1]; START_QUEUED - 1]);
        assert!(q.pop(10_000).is_empty());
        q.push(&[[2, 2]]);
        assert_eq!(q.pop(10).len(), 10);
        // Once playing, plays whatever is there, down to empty.
        assert_eq!(q.pop(10_000).len(), START_QUEUED - 10);
        q.push(&[[3, 3]]);
        assert!(q.pop(10).is_empty(), "ran dry: builds up again first");
        // A backlog is cut to the newest audio.
        q.push(&vec![[4, 4]; MAX_QUEUED * 3]);
        q.push(&[[5, 5]]);
        let all = q.pop(usize::MAX);
        assert_eq!(all.len(), MAX_QUEUED);
        assert_eq!(all.last(), Some(&[5, 5]));
    }
}
