//! System audio via WASAPI loopback on the default output device.
//!
//! Loopback delivers nothing while nothing is playing, so this thread pads the
//! stream with silence to keep it continuous and in step with the QPC clock.
//! It reinitialises automatically if the default device changes.
//!
//! With a microphone chosen, each packet waits briefly for the mic samples of
//! the same span (`mic`, `audio_mix`) and goes out with them mixed in. With
//! none, packets pass through untouched.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(windows)]
use anyhow::{Result, anyhow};
use crossbeam_channel::{RecvTimeoutError, Sender};
use parking_lot::Mutex;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
};
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

use crate::audio_mix::{MicTimeline, gain_of, packet_ready};
use crate::clock;
use crate::encoder::{AUDIO_BLOCK, AUDIO_RATE};
#[cfg(windows)]
use crate::encoder::AUDIO_CHANNELS;

/// Continuous PCM (s16 stereo 48k) starting at `qpc_100ns`.
pub struct AudioPacket {
    pub qpc_100ns: i64,
    pub pcm: Vec<u8>,
}

impl AudioPacket {
    pub fn frames(&self) -> i64 {
        self.pcm.len() as i64 / AUDIO_BLOCK as i64
    }
    pub fn duration_100ns(&self) -> i64 {
        self.frames() * 10_000_000 / AUDIO_RATE as i64
    }
}

/// A microphone to mix in: a device id (empty for the default device) and its
/// volume in percent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicSetup {
    pub device: String,
    pub volume: u32,
}

/// The microphone to mix in, or none. Read live, so a change applies at once.
pub type MicChoice = Arc<Mutex<Option<MicSetup>>>;

/// Runs system-audio capture (and the chosen microphone) until `stop`.
pub fn spawn(tx: Sender<AudioPacket>, stop: Arc<AtomicBool>, mic: MicChoice) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-mix".into())
        .spawn(move || {
            let (raw_tx, raw_rx) = crossbeam_channel::bounded::<AudioPacket>(2_000);
            let loopback = spawn_loopback(raw_tx, stop.clone());
            let mut m = Mixer::default();
            while !stop.load(Ordering::Relaxed) {
                m.follow(mic.lock().clone());
                match raw_rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(p) => m.pending.push_back(p),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Ok(p) = raw_rx.try_recv() {
                    m.pending.push_back(p);
                }
                m.flush(&tx, false);
            }
            let _ = loopback.join();
            while let Ok(p) = raw_rx.try_recv() {
                m.pending.push_back(p);
            }
            m.flush(&tx, true);
            m.follow(None);
        })
        .expect("spawn audio mix thread")
}

/// Holds system-audio packets until the mic has caught up with them.
#[derive(Default)]
struct Mixer {
    pending: std::collections::VecDeque<AudioPacket>,
    mic: Option<MicRun>,
}

struct MicRun {
    device: String,
    gain: f32,
    timeline: Arc<Mutex<MicTimeline>>,
    live: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Mixer {
    /// Starts, stops or switches the mic thread to match `choice`.
    fn follow(&mut self, choice: Option<MicSetup>) {
        if let (Some(m), Some(c)) = (&mut self.mic, &choice) {
            if m.device == c.device {
                m.gain = gain_of(c.volume);
                return;
            }
        } else if self.mic.is_none() && choice.is_none() {
            return;
        }
        if let Some(m) = self.mic.take() {
            m.stop.store(true, Ordering::Relaxed);
            let _ = m.thread.join();
        }
        if let Some(MicSetup { device, volume }) = choice {
            let timeline = Arc::new(Mutex::new(MicTimeline::default()));
            let live = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let thread = crate::mic::spawn(device.clone(), timeline.clone(), live.clone(), stop.clone());
            self.mic = Some(MicRun { device, gain: gain_of(volume), timeline, live, stop, thread });
        }
    }

    /// Sends on every packet that's ready (all of them with `all`).
    fn flush(&mut self, tx: &Sender<AudioPacket>, all: bool) {
        let now = clock::qpc_100ns();
        while let Some(p) = self.pending.front() {
            let Some(m) = &self.mic else {
                let _ = tx.try_send(self.pending.pop_front().unwrap());
                continue;
            };
            let end = p.qpc_100ns + p.duration_100ns();
            let mut tl = m.timeline.lock();
            if !all && !packet_ready(end, tl.end(), m.live.load(Ordering::Relaxed), now) {
                break;
            }
            let mut p = self.pending.pop_front().unwrap();
            tl.mix_into(p.qpc_100ns, &mut p.pcm, m.gain);
            drop(tl);
            let _ = tx.try_send(p);
        }
    }
}

#[cfg(windows)]
fn spawn_loopback(tx: Sender<AudioPacket>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-loopback".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let mut cursor: Option<i64> = None;
            while !stop.load(Ordering::Relaxed) {
                if let Err(e) = run(&tx, &stop, &mut cursor) {
                    log::warn!("audio loopback: {e:#}; retrying");
                }
                // While the device is unavailable keep emitting silence.
                let until = std::time::Instant::now() + Duration::from_millis(1000);
                while std::time::Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    pad_silence_to(&tx, &mut cursor, clock::qpc_100ns() - 300_000);
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        })
        .expect("spawn audio thread")
}

#[cfg(windows)]
fn samples_for(d100ns: i64) -> i64 {
    d100ns * AUDIO_RATE as i64 / 10_000_000
}

#[cfg(windows)]
fn pad_silence_to(tx: &Sender<AudioPacket>, cursor: &mut Option<i64>, target: i64) {
    let Some(c) = *cursor else {
        *cursor = Some(target);
        return;
    };
    let n = samples_for(target - c);
    if n >= (AUDIO_RATE as i64 / 100) {
        let n = n.min(AUDIO_RATE as i64 * 2);
        let pkt = AudioPacket { qpc_100ns: c, pcm: vec![0u8; (n * AUDIO_BLOCK as i64) as usize] };
        *cursor = Some(c + pkt.duration_100ns());
        let _ = tx.try_send(pkt);
    }
}

#[cfg(windows)]
fn run(tx: &Sender<AudioPacket>, stop: &AtomicBool, cursor: &mut Option<i64>) -> Result<()> {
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
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000, // 200 ms
            0,
            &fmt,
            None,
        )?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let default_id = dev.GetId()?.to_string().unwrap_or_default();
        let mut last_device_check = std::time::Instant::now();

        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let mut got_any = false;
            loop {
                let n = cap.GetNextPacketSize()?;
                if n == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let bytes = frames as usize * AUDIO_BLOCK as usize;
                let pcm = if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    vec![0u8; bytes]
                } else {
                    std::slice::from_raw_parts(data, bytes).to_vec()
                };
                cap.ReleaseBuffer(frames)?;
                got_any = true;
                push(tx, cursor, qpc as i64, pcm);
            }
            if !got_any {
                // Nothing playing: keep the stream continuous, lagging real time a
                // little so late real packets are rarely trimmed.
                pad_silence_to(tx, cursor, clock::qpc_100ns() - 300_000);
            }
            if last_device_check.elapsed() > Duration::from_secs(3) {
                last_device_check = std::time::Instant::now();
                let cur = en.GetDefaultAudioEndpoint(eRender, eConsole)?.GetId()?.to_string().unwrap_or_default();
                if cur != default_id {
                    let _ = client.Stop();
                    return Err(anyhow!("default output device changed"));
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

#[cfg(windows)]
/// Emit a real packet, trimming overlap or padding a gap against the cursor.
fn push(tx: &Sender<AudioPacket>, cursor: &mut Option<i64>, qpc: i64, mut pcm: Vec<u8>) {
    let c = cursor.unwrap_or(qpc);
    let gap = qpc - c;
    if gap > 150_000 {
        pad_silence_to(tx, cursor, qpc);
    } else if gap < 0 {
        let drop_frames = samples_for(-gap) as usize;
        let drop_bytes = (drop_frames * AUDIO_BLOCK as usize).min(pcm.len());
        pcm.drain(..drop_bytes);
    }
    if pcm.is_empty() {
        return;
    }
    let start = cursor.unwrap_or(qpc);
    let pkt = AudioPacket { qpc_100ns: start, pcm };
    *cursor = Some(start + pkt.duration_100ns());
    let _ = tx.try_send(pkt);
}

/// The platform's system-audio source: `spawn_loopback` feeds `tx` with
/// continuous packets until `stop` (the Windows one is WASAPI loopback).
#[cfg(target_os = "linux")]
#[path = "linux/audio.rs"]
mod platform;
#[cfg(target_os = "linux")]
use platform::spawn_loopback;
