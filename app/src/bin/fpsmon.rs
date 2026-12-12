//! fpsmon: the game's real frame rate, from Windows event tracing.
//!
//! Counts DXGI Present calls made by THE FINALS (Microsoft-Windows-DXGI,
//! Present start), the same source PresentMon uses. Nothing touches the game
//! process. Needs admin rights for the trace session; asks for them itself.
//!
//!   fpsmon [record] [--out file.csv] [--process Discovery]
//!       Writes one line per frame: epoch_ms,frame_ms. Prints FPS every second.
//!       Press Enter (or close the game) to stop.
//!   fpsmon report <fps.csv> [stages.csv]
//!       Median FPS, 1% low and frame time, overall or per app test stage.

// Windows-only tool: everything below is its Windows implementation.
#[cfg(windows)]
mod tool {
use std::ffi::c_void;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const SESSION: &str = "FinalsReplayFpsmon";
/// Microsoft-Windows-DXGI.
const DXGI: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
const PRESENT_START: u16 = 42;
/// 100 ns ticks between 1601 and 1970.
const EPOCH_100NS: i64 = 116_444_736_000_000_000;

static TARGET_PID: AtomicU32 = AtomicU32::new(0);
static FRAMES: OnceLock<Arc<Mutex<Vec<i64>>>> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn find_pid(prefix: &str) -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let name = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0)]);
                if name.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()) {
                    found = Some(e.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

unsafe extern "system" fn on_event(rec: *mut EVENT_RECORD) {
    let r = unsafe { &*rec };
    let h = &r.EventHeader;
    if h.ProviderId != DXGI || h.EventDescriptor.Id != PRESENT_START || h.ProcessId != TARGET_PID.load(Ordering::Relaxed) {
        return;
    }
    if let Some(f) = FRAMES.get() {
        f.lock().unwrap().push(h.TimeStamp);
    }
}

/// EVENT_TRACE_PROPERTIES followed by room for the session name.
fn properties() -> Vec<u8> {
    let size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 1024;
    let mut buf = vec![0u8; size];
    let p = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*p).Wnode.BufferSize = size as u32;
        (*p).Wnode.ClientContext = 2; // system time
        (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        (*p).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    }
    buf
}

fn stop_session() {
    let mut buf = properties();
    let name = wide(SESSION);
    unsafe {
        let _ = ControlTraceW(CONTROLTRACE_HANDLE::default(), PCWSTR(name.as_ptr()), buf.as_mut_ptr() as *mut _, EVENT_TRACE_CONTROL_STOP);
    }
}

fn record(out: &std::path::Path, process: &str) -> Result<()> {
    let pid = loop {
        if let Some(p) = find_pid(process) {
            break p;
        }
        println!("Waiting for {process}*.exe ...");
        std::thread::sleep(Duration::from_secs(2));
    };
    TARGET_PID.store(pid, Ordering::Relaxed);
    let frames = FRAMES.get_or_init(|| Arc::new(Mutex::new(Vec::new()))).clone();

    stop_session();
    let name = wide(SESSION);
    let mut buf = properties();
    let mut handle = CONTROLTRACE_HANDLE::default();
    unsafe {
        let mut err = StartTraceW(&mut handle, PCWSTR(name.as_ptr()), buf.as_mut_ptr() as *mut _);
        if err == ERROR_ALREADY_EXISTS {
            stop_session();
            buf = properties();
            err = StartTraceW(&mut handle, PCWSTR(name.as_ptr()), buf.as_mut_ptr() as *mut _);
        }
        if err != ERROR_SUCCESS {
            bail!("couldn't start the trace session (error {}); run as administrator", err.0);
        }
        let err = EnableTraceEx2(handle, &DXGI, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, TRACE_LEVEL_INFORMATION as u8, u64::MAX, 0, 0, None);
        if err != ERROR_SUCCESS {
            stop_session();
            bail!("couldn't enable the DXGI provider (error {})", err.0);
        }
    }
    let consumer = std::thread::spawn(move || unsafe {
        let mut name = wide(SESSION);
        let mut log = EVENT_TRACE_LOGFILEW::default();
        log.LoggerName = PWSTR(name.as_mut_ptr());
        log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        let h = OpenTraceW(&mut log);
        let _ = ProcessTrace(&[h], None, None);
        let _ = CloseTrace(h);
    });

    // Enter stops it.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
            stop.store(true, Ordering::Relaxed);
        });
    }

    let mut file = std::io::BufWriter::new(std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?);
    writeln!(file, "epoch_ms,frame_ms")?;
    println!("Recording the frame rate of pid {pid} to {}\nPress Enter to stop.", out.display());
    let mut last: Option<i64> = None;
    let mut second: Vec<f64> = Vec::new();
    let mut tick = Instant::now();
    let mut total = 0usize;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        let batch: Vec<i64> = std::mem::take(&mut *frames.lock().unwrap());
        for ts in batch {
            if let Some(p) = last {
                let ms = (ts - p) as f64 / 10_000.0;
                if ms > 0.0 && ms < 1_000.0 {
                    writeln!(file, "{},{ms:.3}", (ts - EPOCH_100NS) / 10_000)?;
                    second.push(ms);
                    total += 1;
                }
            }
            last = Some(ts);
        }
        if tick.elapsed() >= Duration::from_secs(1) {
            tick = Instant::now();
            if !second.is_empty() {
                let avg = second.iter().sum::<f64>() / second.len() as f64;
                println!("{:6.1} FPS  ({:5.2} ms)  frames so far {total}", 1000.0 / avg, avg);
            } else if find_pid(process) != Some(pid) {
                println!("The game closed.");
                break;
            }
            second.clear();
            file.flush()?;
        }
    }
    stop_session();
    let _ = consumer.join();
    file.flush()?;
    println!("Saved {} frames to {}", total, out.display());
    Ok(())
}

/// (median FPS, 1% low FPS, mean frame ms) over frame times.
fn summary(ms: &mut [f64]) -> Option<(f64, f64, f64)> {
    if ms.len() < 10 {
        return None;
    }
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = ms[ms.len() / 2];
    // 1% low: the slowest 1% of frames (at least one), averaged.
    let n = (ms.len() / 100).max(1);
    let slowest = ms[ms.len() - n..].iter().sum::<f64>() / n as f64;
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    Some((1000.0 / med, 1000.0 / slowest, mean))
}

fn report(fps: &std::path::Path, stages: Option<&std::path::Path>) -> Result<()> {
    let frames: Vec<(i64, f64)> = std::fs::read_to_string(fps)?
        .lines()
        .skip(1)
        .filter_map(|l| {
            let (a, b) = l.split_once(',')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .collect();
    if frames.is_empty() {
        bail!("no frames in {}", fps.display());
    }
    println!("{:<34} {:>7} {:>9} {:>9} {:>10}", "segment", "frames", "FPS med", "1% low", "frame ms");
    let line = |label: &str, ms: &mut Vec<f64>| {
        let n = ms.len();
        match summary(ms) {
            Some((m, low, mean)) => println!("{label:<34} {n:>7} {m:>9.1} {low:>9.1} {mean:>10.2}"),
            None => println!("{label:<34} {n:>7}   (too few frames)"),
        }
    };
    let Some(sp) = stages else {
        line("whole recording", &mut frames.iter().map(|f| f.1).collect());
        return Ok(());
    };
    // stages.csv: epoch_ms,label ... ; "end" closes the last one.
    let marks: Vec<(i64, String)> = std::fs::read_to_string(sp)?
        .lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(',')?;
            Some((a.parse().ok()?, b.trim().to_string()))
        })
        .collect();
    let settle = 6_000;
    let first = marks.first().map(|m| m.0).unwrap_or(i64::MAX);
    line("before the test (app closed?)", &mut frames.iter().filter(|f| f.0 < first - 2_000).map(|f| f.1).collect());
    let mut labels: Vec<String> = Vec::new();
    for m in &marks {
        if m.1 != "end" && !labels.contains(&m.1) {
            labels.push(m.1.clone());
        }
    }
    for lab in &labels {
        let mut ms: Vec<f64> = Vec::new();
        for (i, m) in marks.iter().enumerate() {
            if &m.1 != lab {
                continue;
            }
            let end = marks.get(i + 1).map(|n| n.0).unwrap_or(i64::MAX);
            ms.extend(frames.iter().filter(|f| f.0 >= m.0 + settle && f.0 < end).map(|f| f.1));
        }
        line(lab, &mut ms);
    }
    if let Some(end) = marks.iter().find(|m| m.1 == "end").map(|m| m.0) {
        line("after the test (normal app)", &mut frames.iter().filter(|f| f.0 > end + settle).map(|f| f.1).collect());
    }
    Ok(())
}

fn default_dir() -> std::path::PathBuf {
    let s = finals_core::settings::Settings::load();
    s.recordings_dir
}

pub fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let flag = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    if args.get(1).map(String::as_str) == Some("report") {
        let fps = args.get(2).context("usage: fpsmon report <fps.csv> [stages.csv]")?;
        return report(std::path::Path::new(fps), args.get(3).map(std::path::Path::new));
    }
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        // Ask Windows for admin rights in a new window.
        let exe = wide(&std::env::current_exe()?.to_string_lossy());
        let params = wide(&args.iter().skip(1).map(|a| format!("\"{a}\"")).collect::<Vec<_>>().join(" "));
        let verb = wide("runas");
        unsafe {
            ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(params.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
        }
        println!("Opened fpsmon with admin rights in a new window.");
        return Ok(());
    }
    let out = flag("--out").map(std::path::PathBuf::from).unwrap_or_else(|| {
        default_dir().join(format!("fps_{}.csv", chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")))
    });
    let process = flag("--process").unwrap_or_else(|| "Discovery".into());
    let r = record(&out, &process);
    if let Err(e) = &r {
        eprintln!("{e:#}");
    }
    println!("Press Enter to close.");
    let _ = std::io::stdin().lock().lines().next();
    let _ = std::ptr::null::<c_void>();
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn summary_reads_median_and_lows() {
        let mut ms: Vec<f64> = (0..100).map(|i| if i == 99 { 50.0 } else { 10.0 }).collect();
        let (m, low, _) = summary(&mut ms).unwrap();
        assert!((m - 100.0).abs() < 0.01 && (low - 20.0).abs() < 0.01);
    }
}
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    tool::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("fpsmon is a Windows-only diagnostic tool.");
    std::process::ExitCode::FAILURE
}
