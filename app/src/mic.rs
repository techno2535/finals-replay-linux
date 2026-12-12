//! Microphone capture via WASAPI, laid onto a `MicTimeline` for `audio` to
//! mix into the system-audio stream.
//!
//! The chosen device (or the default one) is opened in the recording's own
//! format with Windows converting; a device that refuses is opened in its mix
//! format and converted here. The thread restarts on any device error, moves
//! to the default device while the chosen one is missing and back once it
//! returns, and follows the default device when it changes.

#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use anyhow::{Context, Result, anyhow};
#[cfg(windows)]
use parking_lot::Mutex;
use serde::Serialize;
#[cfg(windows)]
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole,
};
#[cfg(windows)]
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
#[cfg(windows)]
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToBSTR};
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ};
#[cfg(windows)]
use windows::core::HSTRING;

#[cfg(windows)]
use crate::audio_mix::{MicConverter, MicTimeline, SampleFormat};
#[cfg(windows)]
use crate::clock;
#[cfg(windows)]
use crate::encoder::{AUDIO_BLOCK, AUDIO_CHANNELS, AUDIO_RATE};

#[derive(Debug, Clone, Serialize)]
pub struct MicDevice {
    pub id: String,
    pub name: String,
}

#[cfg(windows)]
/// Active capture devices, the default first.
pub fn list() -> Vec<MicDevice> {
    // On its own thread: the caller's COM apartment is unknown.
    std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        list_inner().unwrap_or_else(|e| {
            log::warn!("listing microphones: {e:#}");
            Vec::new()
        })
    })
    .join()
    .unwrap_or_default()
}

#[cfg(windows)]
unsafe fn list_inner() -> Result<Vec<MicDevice>> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let default = en.GetDefaultAudioEndpoint(eCapture, eConsole).ok().and_then(|d| device_id(&d).ok());
        let all = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        let mut out = Vec::new();
        for i in 0..all.GetCount()? {
            let d = all.Item(i)?;
            let id = device_id(&d)?;
            let name = friendly_name(&d).unwrap_or_else(|_| id.clone());
            out.push(MicDevice { id, name });
        }
        out.sort_by_key(|d| Some(&d.id) != default.as_ref());
        Ok(out)
    }
}

#[cfg(windows)]
unsafe fn device_id(d: &IMMDevice) -> Result<String> {
    unsafe {
        let p = d.GetId()?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(s)
    }
}

#[cfg(windows)]
unsafe fn friendly_name(d: &IMMDevice) -> Result<String> {
    unsafe {
        let store = d.OpenPropertyStore(STGM_READ)?;
        let mut v = store.GetValue(&PKEY_Device_FriendlyName)?;
        let name = PropVariantToBSTR(&v).map(|b| b.to_string());
        let _ = PropVariantClear(&mut v);
        Ok(name?)
    }
}

#[cfg(windows)]
/// Captures until `stop`, keeping `live` set while samples are flowing.
/// `device` is a device id, or empty for the default device.
pub fn spawn(device: String, timeline: Arc<Mutex<MicTimeline>>, live: Arc<AtomicBool>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-mic".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let mut last_err = String::new();
            while !stop.load(Ordering::Relaxed) {
                let r = run(&device, &timeline, &live, &stop);
                live.store(false, Ordering::Relaxed);
                if let Err(e) = r {
                    // A missing mic fails every retry: say so once.
                    let msg = format!("{e:#}");
                    if msg != last_err {
                        log::warn!("microphone: {msg}; retrying");
                        last_err = msg;
                    }
                }
                let until = Instant::now() + Duration::from_millis(1000);
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            live.store(false, Ordering::Relaxed);
        })
        .expect("spawn mic thread")
}

#[cfg(windows)]
/// The device to use for `wanted`: it if present and active, else the default.
unsafe fn resolve(en: &IMMDeviceEnumerator, wanted: &str) -> Result<IMMDevice> {
    unsafe {
        if !wanted.is_empty() {
            if let Ok(d) = en.GetDevice(&HSTRING::from(wanted)) {
                if d.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE) {
                    return Ok(d);
                }
            }
        }
        en.GetDefaultAudioEndpoint(eCapture, eConsole).context("no microphone")
    }
}

#[cfg(windows)]
/// A mix format's sample layout, if it's one `MicConverter` reads.
unsafe fn parse_format(f: *const WAVEFORMATEX) -> Option<(SampleFormat, usize, u32)> {
    unsafe {
        let w = std::ptr::read_unaligned(f);
        let tag = w.wFormatTag as u32;
        let float = if tag == WAVE_FORMAT_EXTENSIBLE && w.cbSize >= 22 {
            let x = std::ptr::read_unaligned(f as *const WAVEFORMATEXTENSIBLE);
            let sub = x.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else if tag == WAVE_FORMAT_IEEE_FLOAT {
            true
        } else if tag == WAVE_FORMAT_PCM {
            false
        } else {
            return None;
        };
        let fmt = SampleFormat::from_wave(w.wBitsPerSample, float)?;
        Some((fmt, w.nChannels as usize, w.nSamplesPerSec))
    }
}

#[cfg(windows)]
unsafe fn open(dev: &IMMDevice) -> Result<(IAudioClient, MicConverter, usize, u32)> {
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let want = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * AUDIO_BLOCK,
            nBlockAlign: AUDIO_BLOCK as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &want, None).is_ok() {
            return Ok((client, MicConverter::new(SampleFormat::I16, 2, AUDIO_RATE), AUDIO_BLOCK as usize, AUDIO_RATE));
        }
        // Windows wouldn't convert: take the device's own format.
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let parsed = parse_format(mix);
        let block = std::ptr::read_unaligned(mix).nBlockAlign as usize;
        let r = match parsed {
            Some(_) => client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, mix, None).map_err(anyhow::Error::from),
            None => Err(anyhow!("unsupported microphone format")),
        };
        CoTaskMemFree(Some(mix as *const _));
        r?;
        let (fmt, ch, rate) = parsed.unwrap();
        log::info!("microphone: converting from {fmt:?} x{ch} at {rate} Hz");
        Ok((client, MicConverter::new(fmt, ch, rate), block, rate.max(1)))
    }
}

#[cfg(windows)]
fn run(wanted: &str, timeline: &Mutex<MicTimeline>, live: &AtomicBool, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = resolve(&en, wanted)?;
        let id = device_id(&dev)?;
        let (client, mut conv, block, rate) = open(&dev)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        log::info!("microphone: recording {}", friendly_name(&dev).unwrap_or_else(|_| id.clone()));
        live.store(true, Ordering::Relaxed);
        let mut last_device_check = Instant::now();

        let r = (|| -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                loop {
                    if cap.GetNextPacketSize()? == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    let mut qpc = 0u64;
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                    let bytes = frames as usize * block;
                    let out = if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                        conv.convert(&vec![0u8; bytes])
                    } else {
                        conv.convert(std::slice::from_raw_parts(data, bytes))
                    };
                    cap.ReleaseBuffer(frames)?;
                    // A driver without a usable position stamp: place the
                    // packet as just captured.
                    let now = clock::qpc_100ns();
                    let span = frames as i64 * 10_000_000 / rate as i64;
                    let qpc = if (now - qpc as i64).abs() > 10_000_000 { now - span } else { qpc as i64 };
                    timeline.lock().push(qpc, &out);
                }
                if last_device_check.elapsed() > Duration::from_secs(3) {
                    last_device_check = Instant::now();
                    let cur = resolve(&en, wanted).and_then(|d| device_id(&d))?;
                    if cur != id {
                        return Err(anyhow!("microphone device changed"));
                    }
                }
            }
            Ok(())
        })();
        let _ = client.Stop();
        r
    }
}

/// The platform's microphone capture: `list` and `spawn` (the Windows one is
/// WASAPI).
#[cfg(target_os = "linux")]
#[path = "linux/mic.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub use platform::*;
