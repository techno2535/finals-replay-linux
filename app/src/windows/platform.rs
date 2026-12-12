//! Windows side of `platform`.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::ThreadPriority;

/// Lowers the calling thread's priority.
pub fn lower_thread_priority(level: ThreadPriority) {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_LOWEST};
    let p = match level {
        ThreadPriority::BelowNormal => THREAD_PRIORITY_BELOW_NORMAL,
        ThreadPriority::Lowest => THREAD_PRIORITY_LOWEST,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), p);
    }
}

/// Joins the calling thread to the multithreaded COM apartment (Media
/// Foundation, WASAPI and WinRT need it).
pub fn init_thread_com() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
}

/// Where settings, reports, the log and diagnostics live (`%APPDATA%\FinalsReplay`).
pub fn config_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("FinalsReplay")
}

/// The user's Videos folder (recordings go in a `Finals Replay` folder in it).
pub fn videos_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Videos"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The per-user local data folder the game keeps its `Discovery\Saved` in.
pub fn game_local_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

/// Opens a file or folder with its default app.
pub fn open_path(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("explorer").arg(path).spawn().map(|_| ())
}

/// Opens a link in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    std::process::Command::new("explorer").arg(url).spawn().map(|_| ())
}

/// Shows a file in its folder, selected.
pub fn reveal_file(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn().map(|_| ())
}

/// True for the first running copy of the app; holds the claim for the life of
/// the process.
pub fn single_instance() -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;
    unsafe {
        let h = CreateMutexW(None, true, w!("Local\\FinalsReplaySingleInstance"));
        if h.is_err() {
            return true;
        }
        // Leak the handle: held for the life of the process.
        std::mem::forget(h);
        GetLastError() != ERROR_ALREADY_EXISTS
    }
}

const SHOW_EVENT: windows::core::PCWSTR = windows::core::w!("Local\\FinalsReplayShow");

/// Another launch (Start menu, shortcut) signals the running instance to show
/// its window: `on_show` is called, on a thread of its own, each time.
pub fn listen_for_show(on_show: impl Fn() + Send + 'static) {
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    let Ok(ev) = (unsafe { CreateEventW(None, false, false, SHOW_EVENT) }) else { return };
    let ev = ev.0 as usize;
    std::thread::spawn(move || {
        loop {
            let h = windows::Win32::Foundation::HANDLE(ev as *mut _);
            unsafe { WaitForSingleObject(h, INFINITE) };
            on_show();
        }
    });
}

/// Asks the running instance (see `single_instance`) to show its window.
pub fn signal_running_instance() {
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    unsafe {
        if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, SHOW_EVENT) {
            let _ = SetEvent(h);
        }
    }
}

/// User + kernel CPU time of this process, in 100 ns units.
pub fn process_cpu_100ns() -> i64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_err() {
            return 0;
        }
    }
    let f = |t: FILETIME| ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64;
    f(k) + f(u)
}

/// Decodes an image file (JPEG, PNG, ...) to BGRA with premultiplied alpha:
/// (width, height, pixels).
pub fn decode_image(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode, ExifOrientationMode};
    use windows::Storage::{FileAccessMode, StorageFile};
    use windows::core::HSTRING;
    let abs = std::path::absolute(path)?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(abs.as_os_str()))?.join()?;
    let stream = file.OpenAsync(FileAccessMode::Read)?.join()?;
    let dec = BitmapDecoder::CreateAsync(&stream)?.join()?;
    let (w, h) = (dec.PixelWidth()?, dec.PixelHeight()?);
    let pd = dec
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &BitmapTransform::new()?,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?;
    Ok((w, h, pd.DetachPixelData()?.to_vec()))
}

/// Encodes BGRA frames as JPEG (screenshots in diagnostics and map art).
pub struct JpegEncoder(windows_capture::encoder::ImageEncoder);

impl JpegEncoder {
    pub fn new() -> Result<Self> {
        use windows_capture::encoder::{ImageEncoder, ImageEncoderPixelFormat, ImageFormat};
        Ok(Self(ImageEncoder::new(ImageFormat::Jpeg, ImageEncoderPixelFormat::Bgra8).map_err(|e| anyhow::anyhow!("{e}"))?))
    }

    /// `bgra` is `width * height` pixels, 4 bytes each.
    pub fn encode(&self, bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
        self.0.encode(bgra, width, height).map_err(|e| anyhow::anyhow!("{e}"))
    }
}
