//! Linux side of `mic`: microphone capture through PipeWire (GStreamer).
//!
//! A device id is the PipeWire node name (`alsa_input.usb-...`), which stays
//! the same across replugs and reboots, unlike object ids and serials. Without
//! a chosen device the capture has no target, and PipeWire itself keeps it on
//! the default source, moving it when the default changes. A chosen device
//! that goes away ends its capture (no silent fallback inside PipeWire), and
//! the capture then restarts on the default until the device is listed again;
//! the device monitor's added/removed messages say when.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::RecvTimeoutError;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::MicDevice;
use crate::audio_mix::MicTimeline;
use crate::audio_tap::{Tap, TapEvent};

fn source_monitor() -> gst::DeviceMonitor {
    let m = gst::DeviceMonitor::new();
    m.add_filter(Some("Audio/Source"), None);
    m
}

/// Real capture devices from a monitor's devices: no sink monitors, the
/// default first.
fn devices_of(devices: impl IntoIterator<Item = gst::Device>) -> Vec<MicDevice> {
    let mut out: Vec<(bool, MicDevice)> = devices
        .into_iter()
        .filter_map(|d| {
            let p = d.properties()?;
            let id = p.get::<String>("node.name").ok()?;
            if id.ends_with(".monitor") || p.get::<String>("media.class").is_ok_and(|c| c != "Audio/Source") {
                return None;
            }
            let default = p.get::<bool>("is-default").unwrap_or(false);
            Some((default, MicDevice { id, name: d.display_name().to_string() }))
        })
        .collect();
    // Stable: the rest keep PipeWire's order. A node can be reported more than
    // once (by several providers); the first, default-flagged or not, wins.
    out.sort_by_key(|(default, _)| !*default);
    let mut seen = std::collections::HashSet::new();
    out.into_iter().map(|(_, d)| d).filter(|d| seen.insert(d.id.clone())).collect()
}

/// Active capture devices, the default first.
pub fn list() -> Vec<MicDevice> {
    if let Err(e) = crate::gst::init() {
        log::warn!("listing microphones: {e:#}");
        return Vec::new();
    }
    devices_of(source_monitor().devices())
}

/// Captures until `stop`, keeping `live` set while samples are flowing, laying
/// them (48 kHz s16 stereo, stamped on the `clock` timeline) onto `timeline`.
/// `device` is a device id, or empty for the default device.
pub fn spawn(device: String, timeline: Arc<Mutex<MicTimeline>>, live: Arc<AtomicBool>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-mic".into())
        .spawn(move || {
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
                    let until = Instant::now() + Duration::from_millis(1000);
                    while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            live.store(false, Ordering::Relaxed);
        })
        .unwrap_or_else(|e| {
            log::error!("microphone: cannot start its thread: {e}");
            std::thread::spawn(|| {})
        })
}

/// The device to open for `wanted`: it if listed, else the default (none).
fn resolve(wanted: &str, listed: &[MicDevice]) -> Option<String> {
    (!wanted.is_empty() && listed.iter().any(|d| d.id == wanted)).then(|| wanted.to_string())
}

enum Ev {
    Tap(TapEvent),
    Devices,
}

/// One capture session: ends with an error if the capture fails, with Ok when
/// the device to use changed (the caller starts it again at once), or when
/// `stop` is set.
fn run(wanted: &str, timeline: &Arc<Mutex<MicTimeline>>, live: &Arc<AtomicBool>, stop: &AtomicBool) -> Result<()> {
    crate::gst::init()?;
    let (tx, rx) = crossbeam_channel::unbounded::<Ev>();
    let monitor = source_monitor();
    let dev_tx = tx.clone();
    monitor.bus().set_sync_handler(move |_, msg| {
        if matches!(msg.view(), gst::MessageView::DeviceAdded(_) | gst::MessageView::DeviceRemoved(_)) {
            let _ = dev_tx.send(Ev::Devices);
        }
        gst::BusSyncReply::Drop
    });
    monitor.start().context("watching microphones")?;
    let result = (|| -> Result<()> {
        let listed = devices_of(monitor.devices());
        let target = resolve(wanted, &listed);
        let name = target
            .as_deref()
            .and_then(|t| listed.iter().find(|d| d.id == t))
            .or_else(|| listed.first())
            .map_or_else(|| "(none)".to_string(), |d| d.name.clone());
        if target.is_none() && !wanted.is_empty() {
            log::info!("microphone: {wanted} is not available; using the default");
        }
        // With a chosen device PipeWire must neither fall back nor follow
        // another one when it goes: that ends the capture and this loop decides.
        let pinned: &[(&str, &str)] = &[("node.dont-reconnect", "true"), ("node.dont-fallback", "true")];
        let props: Vec<(&str, &str)> = [("node.name", "finals-replay-mic"), ("node.description", "Finals Replay microphone")]
            .into_iter()
            .chain(target.is_some().then_some(pinned).into_iter().flatten().copied())
            .collect();
        let (tl, lv) = (timeline.clone(), live.clone());
        let ev_tx = tx.clone();
        let _tap = Tap::start(
            target.as_deref(),
            &props,
            move |qpc, frames| {
                tl.lock().push(qpc, frames);
                lv.store(true, Ordering::Relaxed);
            },
            move |e| {
                let _ = ev_tx.send(Ev::Tap(e));
            },
        )?;
        log::info!("microphone: recording {name}");
        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ev::Tap(TapEvent::Error(e))) => return Err(anyhow!("{e}")),
                Ok(Ev::Tap(TapEvent::Eos)) => return Err(anyhow!("capture ended")),
                Ok(Ev::Devices) => {
                    if resolve(wanted, &devices_of(monitor.devices())) != target {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    })();
    monitor.stop();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_device_is_used_only_while_listed() {
        let listed = vec![MicDevice { id: "a".into(), name: "A".into() }, MicDevice { id: "b".into(), name: "B".into() }];
        assert_eq!(resolve("b", &listed), Some("b".to_string()));
        assert_eq!(resolve("gone", &listed), None);
        assert_eq!(resolve("", &listed), None);
        assert_eq!(resolve("b", &[]), None);
    }

    /// The machine's real microphones (`--ignored`): listed with the default
    /// first, none of them a sink monitor.
    #[test]
    #[ignore]
    fn lists_real_devices() {
        let devs = list();
        eprintln!("{devs:#?}");
        assert!(devs.iter().all(|d| !d.id.ends_with(".monitor") && !d.name.is_empty()));
    }

    /// Records 3 s from the default microphone through `spawn` (`--ignored`,
    /// needs PipeWire; nothing is played): `live` comes up, frames land on the
    /// timeline continuously, stamped about now.
    #[test]
    #[ignore]
    fn records_the_default_mic_for_3_seconds() {
        let timeline = Arc::new(Mutex::new(MicTimeline::default()));
        let (live, stop) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let t = spawn(String::new(), timeline.clone(), live.clone(), stop.clone());
        std::thread::sleep(Duration::from_secs(3));
        assert!(live.load(Ordering::Relaxed), "live");
        let end = timeline.lock().end().unwrap();
        let behind_ms = (crate::clock::qpc_100ns() - end) / 10_000;
        let frames = timeline.lock().take();
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert!(!live.load(Ordering::Relaxed), "live ends with the capture");
        let rms = (frames.iter().map(|f| (f[0] as f64).powi(2)).sum::<f64>() / frames.len().max(1) as f64).sqrt();
        eprintln!("{} frames ({:.2} s), left RMS {rms:.0}, timeline end {behind_ms} ms behind now", frames.len(), frames.len() as f64 / 48_000.0);
        assert!(frames.len() > 48_000 * 2);
    }
}
