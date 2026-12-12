//! GPU load generator for measuring capture overhead.
//!
//! Opens a window and renders a heavy full-screen pixel shader at an uncapped
//! frame rate (present interval 0, flip-discard with tearing when available).
//! `--load` scales the ALU work per pixel; 100 makes most GPUs the bottleneck.
//! Frame times are logged to a CSV and summarised (avg FPS, 1% low, p99) on
//! exit, so runs with and without a recorder can be compared.
//!
//! usage: gpu-stress [--load 0-100] [--seconds N] [--csv out.csv]
//!                   [--width W --height H] [--warmup S] [--cap FPS]

// Windows-only tool: everything below is its Windows implementation.
#[cfg(windows)]
mod tool {
use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCSTR, w};

const SHADER: &str = r#"
cbuffer C : register(b0) { float time; float iters; float2 res; };
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy / res;
    float3 c = float3(uv, 0.5);
    float n = iters;
    [loop] for (float i = 0; i < n; i += 1) {
        c = frac(sin(c.yzx * 12.9898 + c.zxy * 78.233 + time) * 43758.5453);
        c = c * c * (3.0 - 2.0 * c);
    }
    // Moving bars so the encoder sees motion.
    float bars = step(0.5, frac(uv.x * 8 + time * 0.5));
    return float4(lerp(c, c.zyx, bars), 1);
}
"#;

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if m == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(h, m, w, l)
    }
}

fn arg<T: std::str::FromStr>(args: &[String], k: &str, d: T) -> T {
    args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(d)
}

fn compile(src: &str, entry: &[u8], target: &[u8]) -> Result<ID3DBlob> {
    let mut code = None;
    let mut err = None;
    let r = unsafe {
        D3DCompile(src.as_ptr() as _, src.len(), None, None, None, PCSTR(entry.as_ptr()), PCSTR(target.as_ptr()), 0, 0, &mut code, Some(&mut err))
    };
    if r.is_err() {
        let msg = err.map(|e| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize())).into_owned() }).unwrap_or_default();
        return Err(anyhow!("shader compile: {msg}"));
    }
    code.ok_or_else(|| anyhow!("no shader code"))
}

fn blob(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

#[repr(C)]
struct Consts {
    time: f32,
    iters: f32,
    res: [f32; 2],
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

pub fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let load: f32 = arg(&args, "--load", 60.0f32).clamp(0.0, 100.0);
    let seconds: f64 = arg(&args, "--seconds", 60.0);
    let warmup: f64 = arg(&args, "--warmup", 5.0);
    let width: u32 = arg(&args, "--width", 1920);
    let height: u32 = arg(&args, "--height", 1080);
    let csv: String = arg(&args, "--csv", String::from("gpu_stress.csv"));
    // Optional frame cap (a game with headroom): busy-waits to the target.
    let cap: f64 = arg(&args, "--cap", 0.0);
    // ALU iterations per pixel; 100% ~ 400 iterations at 1080p.
    let iters = (load / 100.0 * 400.0).round();

    unsafe {
        let inst = GetModuleHandleW(None)?;
        let cls = w!("FinalsGpuStress");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: cls, hCursor: LoadCursorW(None, IDC_ARROW)?, ..Default::default() });
        let mut r = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        let _ = AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, false);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(), cls, w!("GPU Stress"), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            20, 20, r.right - r.left, r.bottom - r.top, None, None, Some(inst.into()), None,
        )?;

        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
        let (device, ctx): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), ctx.unwrap());
        let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
        let tearing = factory.cast::<IDXGIFactory5>().ok().is_some_and(|f| {
            let mut allow = windows::core::BOOL(0);
            f.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, &mut allow as *mut _ as _, 4).is_ok() && allow.as_bool()
        });
        let flags = if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 } else { 0 };
        let sc = factory.CreateSwapChainForHwnd(
            &device, hwnd,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: width, Height: height, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 3, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, Flags: flags, ..Default::default()
            },
            None, None,
        )?;
        let back: ID3D11Texture2D = sc.GetBuffer(0)?;
        let mut rtv = None;
        device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
        let rtv = rtv.unwrap();
        drop(back);

        let vsb = compile(SHADER, b"vs\0", b"vs_5_0\0")?;
        let psb = compile(SHADER, b"ps\0", b"ps_5_0\0")?;
        let mut vs = None;
        let mut ps = None;
        device.CreateVertexShader(blob(&vsb), None, Some(&mut vs))?;
        device.CreatePixelShader(blob(&psb), None, Some(&mut ps))?;
        let mut cb = None;
        device.CreateBuffer(&D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() }, None, Some(&mut cb))?;
        let cb = cb.unwrap();

        ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: width as f32, Height: height as f32, MaxDepth: 1.0, ..Default::default() }]));
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(vs.as_ref(), None);
        ctx.PSSetShader(ps.as_ref(), None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));

        // Bound the CPU running ahead so frame times reflect the GPU.
        if let Ok(d) = device.cast::<IDXGIDevice1>() {
            let _ = d.SetMaximumFrameLatency(1);
        }

        println!("gpu-stress: load {load}% ({iters} iters/pixel), cap {cap}, {width}x{height}, tearing {tearing}, {seconds}s (+{warmup}s warm-up) -> {csv}");
        let start = Instant::now();
        let mut last = Instant::now();
        let mut times: Vec<f64> = Vec::with_capacity(200_000);
        let mut f = std::io::BufWriter::new(std::fs::File::create(&csv).with_context(|| csv.clone())?);
        writeln!(f, "t_s,frame_ms")?;
        let mut msg = MSG::default();
        'outer: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let t = start.elapsed().as_secs_f64();
            if t > warmup + seconds {
                break;
            }
            let c = Consts { time: t as f32, iters, res: [width as f32, height as f32] };
            ctx.UpdateSubresource(&cb, 0, None, &c as *const _ as _, 0, 0);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.Draw(3, 0);
            let pf = if tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
            let _ = sc.Present(0, pf);
            if cap > 0.0 {
                let target = Duration::from_secs_f64(1.0 / cap);
                while last.elapsed() < target {
                    if target.saturating_sub(last.elapsed()) > Duration::from_millis(2) {
                        std::thread::sleep(Duration::from_millis(1));
                    } else {
                        std::hint::spin_loop();
                    }
                }
            }
            let now = Instant::now();
            let ms = (now - last).as_secs_f64() * 1000.0;
            last = now;
            if t >= warmup {
                times.push(ms);
                writeln!(f, "{:.4},{:.4}", t - warmup, ms)?;
            }
        }
        f.flush()?;
        let _ = DestroyWindow(hwnd);

        let n = times.len();
        let total: f64 = times.iter().sum();
        let mut sorted = times.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        // 1% low: average FPS of the slowest 1% of frames.
        let worst = &sorted[n - (n / 100).max(1)..];
        let low1 = 1000.0 / (worst.iter().sum::<f64>() / worst.len() as f64);
        let summary = format!(
            "frames={n} avg_fps={:.1} avg_ms={:.3} p50_ms={:.3} p99_ms={:.3} p999_ms={:.3} max_ms={:.2} low1_fps={:.1}",
            n as f64 / (total / 1000.0), total / n as f64, pct(&sorted, 0.5), pct(&sorted, 0.99), pct(&sorted, 0.999), sorted.last().copied().unwrap_or(0.0), low1
        );
        println!("{summary}");
        let _ = std::fs::write(format!("{csv}.summary.txt"), summary + "\n");
        let _ = Duration::ZERO;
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
    eprintln!("gpu-stress is a Windows-only diagnostic tool.");
    std::process::ExitCode::FAILURE
}
