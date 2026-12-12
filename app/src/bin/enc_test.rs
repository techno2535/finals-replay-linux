//! Offline encoder check: pushes numbered solid-colour frames through
//! `ChunkEncoder` faster than real time using the same ring-slot handshake as
//! capture, and reports how many slots the encoder released (Processed fired)
//! and how many frames had to be dropped. Inspect the output to confirm each
//! timestamp shows its own frame's colour.
//!
//! With `--hw` the frames go through the Hardware engine (`HwEncoder`)
//! instead; FR_HW_TUNING picks its settings (see `HwTuning::with_overrides`).
//! Afterwards the file's parameter sets are checked against its frames.
//!
//! `--audio` adds a 440 Hz tone (Hardware engine only).
//!
//! usage: enc-test <out.mp4> [frames] [ring] [--no-gate] [--hw] [--audio]

// Windows-only tool: everything below is its Windows implementation.
#[cfg(windows)]
mod tool {
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use finals_core::encoder::{ChunkEncoder, EncoderConfig};
use finals_core::encoder_hw::HwEncoder;
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::Interface;

/// Colour for frame i: red ramps per frame within a second, green = second.
fn colour(i: usize) -> [f32; 4] {
    [(i % 30) as f32 / 29.0, ((i / 30) % 10) as f32 / 9.0, 0.5, 1.0]
}

pub fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let out = std::path::PathBuf::from(args.get(1).map(String::as_str).unwrap_or("enc_test.mp4"));
    let frames: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(300);
    let ring_n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(16);
    let gate = !args.iter().any(|a| a == "--no-gate");
    let hw = args.iter().any(|a| a == "--hw");
    let audio = hw && args.iter().any(|a| a == "--audio");
    finals_core::logging::init(None);
    let (w, h) = (1920u32, 1080u32);

    // The same device capture records from.
    let (device, context) = windows_capture::d3d11::create_d3d_device()?;
    println!("video support: {}", finals_core::capture::video_support(&device));

    let mut ring = Vec::new();
    for _ in 0..ring_n {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, CPUAccessFlags: 0, MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        let tex: ID3D11Texture2D = tex.unwrap();
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&tex, None, Some(&mut rtv))? };
        let dxgi: IDXGISurface = tex.cast()?;
        let surf: IDirect3DSurface = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi)? }.cast()?;
        ring.push((rtv.unwrap(), surf, Arc::new(AtomicI64::new(0)), tex));
    }

    let cfg = EncoderConfig { src_width: w, src_height: h, out_width: 1280, out_height: 720, fps: 30, bitrate: 2_500_000, audio };
    enum Enc {
        Std(ChunkEncoder),
        Hw(HwEncoder),
    }
    let mut enc = if hw { Enc::Hw(HwEncoder::new(&out, cfg, &device)?) } else { Enc::Std(ChunkEncoder::new(&out, cfg)?) };
    let t0 = Instant::now();
    let (mut sent, mut dropped, mut idx) = (0usize, 0usize, 0usize);
    for i in 0..frames {
        let now = finals_core::clock::qpc_100ns();
        let free = (0..ring_n).map(|k| (idx + k) % ring_n).find(|&s| !gate || finals_core::encoder::slot_free(ring[s].2.load(Ordering::Acquire), now));
        let Some(s) = free else {
            dropped += 1;
            std::thread::sleep(std::time::Duration::from_millis(4));
            continue;
        };
        idx = s + 1;
        ring[s].2.store(now.max(1), Ordering::Release);
        unsafe {
            context.ClearRenderTargetView(&ring[s].0, &colour(i));
            context.Flush();
        }
        let ts = i as i64 * 10_000_000 / 30;
        match &mut enc {
            Enc::Std(e) => e.send_frame(ring[s].1.clone(), ts, ring[s].2.clone())?,
            Enc::Hw(e) => {
                e.send_frame(&ring[s].3, ts, ring[s].2.clone())?;
                if audio {
                    // One frame's worth of a 440 Hz tone, 16-bit stereo.
                    let n = finals_core::encoder::AUDIO_RATE as usize / 30;
                    let pcm = (0..n)
                        .flat_map(|k| {
                            let t = (i * n + k) as f32 / finals_core::encoder::AUDIO_RATE as f32;
                            let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
                            [v.to_le_bytes(), v.to_le_bytes()].concat()
                        })
                        .collect();
                    e.send_audio(pcm)?;
                }
            }
        }
        sent += 1;
        // Faster than real time (about 3x), to provoke a backlog.
        std::thread::sleep(std::time::Duration::from_millis(11));
    }
    let busy_before = ring.iter().filter(|r| r.2.load(Ordering::Acquire) != 0).count();
    match enc {
        Enc::Std(e) => e.finish()?,
        Enc::Hw(e) => e.finish()?,
    }
    let busy_after = ring.iter().filter(|r| r.2.load(Ordering::Acquire) != 0).count();
    println!("sent {sent}, dropped {dropped}, slots busy at end {busy_before} -> after finish {busy_after}, {:.1}s", t0.elapsed().as_secs_f32());
    let info = finals_core::mp4info::inspect(&out);
    println!("{}", info.summary());
    let rep = finals_core::mp4info::check_params(&info, &[], &[]);
    for l in &rep.lines {
        println!("  {l}");
    }
    for p in &rep.problems {
        println!("  problem: {p}");
    }
    Ok(())
}
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    tool::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("enc-test is a Windows-only diagnostic tool.");
    std::process::ExitCode::FAILURE
}
