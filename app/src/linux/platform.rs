//! Linux side of `platform`.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use super::ThreadPriority;

mod instance;
mod steam;

/// Raises the calling thread's niceness (threads have their own on Linux), so
/// the game keeps the CPU. Only ever raises it: lowering needs privilege and is
/// the wrong direction. Failing is harmless.
pub fn lower_thread_priority(level: ThreadPriority) {
    let target = match level {
        ThreadPriority::BelowNormal => 5,
        ThreadPriority::Lowest => 15,
    };
    // SAFETY: plain syscalls with integer arguments. getpriority can return -1
    // legitimately, so errno is cleared first and checked.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        *libc::__errno_location() = 0;
        let current = libc::getpriority(libc::PRIO_PROCESS, tid);
        if current == -1 && *libc::__errno_location() != 0 {
            return;
        }
        libc::setpriority(libc::PRIO_PROCESS, tid, current.max(target));
    }
}

/// COM doesn't exist here.
pub fn init_thread_com() {}

/// Where settings, reports, the log and diagnostics live:
/// `$XDG_CONFIG_HOME/FinalsReplay` (`~/.config/FinalsReplay`).
pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("FinalsReplay")
}

/// The user's Videos folder (recordings go in a `Finals Replay` folder in it):
/// `$XDG_VIDEOS_DIR` if set, else the one in `user-dirs.dirs`, else `~/Videos`.
pub fn videos_dir() -> PathBuf {
    std::env::var_os("XDG_VIDEOS_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(dirs::video_dir)
        .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The folder the game keeps its `Discovery/Saved` in: `AppData/Local` inside
/// its Proton prefix, in whichever Steam library has it (`None` if the game
/// was never run through Steam here).
pub fn game_local_data_dir() -> Option<PathBuf> {
    steam::game_local_data_dir()
}

/// Runs `xdg-open` and reaps it in the background.
fn xdg_open(target: &std::ffi::OsStr) -> std::io::Result<()> {
    let mut child = std::process::Command::new("xdg-open")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let _ = std::thread::Builder::new().name("xdg-open".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Opens a file or folder with its default app.
pub fn open_path(path: &Path) -> std::io::Result<()> {
    xdg_open(path.as_os_str())
}

/// Opens a link in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    xdg_open(url.as_ref())
}

/// Shows a file in its folder: opens the containing folder (file managers have
/// no common way to select a file).
pub fn reveal_file(path: &Path) -> std::io::Result<()> {
    xdg_open(path.parent().unwrap_or(path).as_os_str())
}

pub use instance::{ClipAnswer, listen, listen_all, listen_for_show, request_clip, signal_bookmark, signal_running_instance, single_instance};

/// CPU time this process has used (all threads), in 100 ns units.
// The casts only matter where time_t / c_long are narrower than i64.
#[allow(clippy::unnecessary_cast)]
pub fn process_cpu_100ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return 0;
    }
    ts.tv_sec as i64 * 10_000_000 + ts.tv_nsec as i64 / 100
}

/// Decodes an image file (JPEG, PNG, ...) to BGRA with premultiplied alpha:
/// (width, height, pixels).
pub fn decode_image(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let img = image::open(path).map_err(|e| anyhow!("decoding {}: {e}", path.display()))?.into_rgba8();
    let (w, h) = img.dimensions();
    let mut px = img.into_raw();
    for p in px.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
        p.swap(0, 2);
    }
    Ok((w, h, px))
}

/// Encodes BGRA frames as JPEG (screenshots in diagnostics and map art).
pub struct JpegEncoder {
    quality: u8,
}

impl JpegEncoder {
    /// Quality 90, about what Windows' own JPEG encoder defaults to.
    pub fn new() -> Result<Self> {
        Ok(Self { quality: 90 })
    }

    /// `bgra` is `width * height` pixels, 4 bytes each.
    pub fn encode(&self, bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
        let n = width as usize * height as usize;
        if width == 0 || height == 0 || bgra.len() < n * 4 {
            return Err(anyhow!("JPEG encoding: {} bytes is not a {width}x{height} BGRA image", bgra.len()));
        }
        // Frames are opaque; JPEG has no alpha.
        let mut rgb = Vec::with_capacity(n * 3);
        for p in bgra[..n * 4].chunks_exact(4) {
            rgb.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, self.quality)
            .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .map_err(|e| anyhow!("JPEG encoding: {e}"))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_is_the_xdg_one() {
        assert!(config_dir().ends_with("FinalsReplay"));
    }

    /// Needs the game installed: `cargo test live_layout -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_layout() {
        println!("game_local_data_dir = {:?}", game_local_data_dir());
        println!("layout = {:?}", crate::layout::current());
    }

    #[test]
    fn cpu_time_advances() {
        let a = process_cpu_100ns();
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_add(std::hint::black_box(i));
        }
        std::hint::black_box(x);
        assert!(process_cpu_100ns() > a);
    }

    #[test]
    fn lowering_priority_only_touches_the_calling_thread() {
        fn own(tid: libc::id_t) -> i32 {
            unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) }
        }
        let main_tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
        let before = own(main_tid);
        let niceness = std::thread::spawn(|| {
            lower_thread_priority(ThreadPriority::BelowNormal);
            own(unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t)
        })
        .join();
        assert_eq!(niceness.ok(), Some(before.max(5)));
        assert_eq!(own(main_tid), before);
    }

    #[test]
    fn priority_is_never_lowered_again() {
        let nice = std::thread::spawn(|| {
            lower_thread_priority(ThreadPriority::Lowest);
            lower_thread_priority(ThreadPriority::BelowNormal);
            unsafe { libc::getpriority(libc::PRIO_PROCESS, libc::syscall(libc::SYS_gettid) as libc::id_t) }
        })
        .join();
        assert!(nice.is_ok_and(|n| n >= 15));
    }

    #[test]
    fn jpeg_and_png_round_trip_to_bgra() {
        let dir = std::env::temp_dir().join(format!("frl-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A flat colour survives JPEG closely; BGRA order and opaque alpha.
        let (w, h) = (32u32, 16u32);
        let bgra: Vec<u8> = (0..w * h).flat_map(|_| [200u8, 100, 50, 255]).collect();
        let jpg = JpegEncoder::new().unwrap().encode(&bgra, w, h).unwrap();
        std::fs::write(dir.join("a.jpg"), &jpg).unwrap();
        let (dw, dh, px) = decode_image(&dir.join("a.jpg")).unwrap();
        assert_eq!((dw, dh), (w, h));
        for (got, want) in px[..4].iter().zip([200i32, 100, 50, 255]) {
            assert!((*got as i32 - want).abs() <= 3, "{px:?}");
        }
        // A half-transparent PNG pixel comes back premultiplied.
        let mut png = image::RgbaImage::new(1, 1);
        png.put_pixel(0, 0, image::Rgba([200, 100, 50, 128]));
        png.save(dir.join("b.png")).unwrap();
        let (_, _, px) = decode_image(&dir.join("b.png")).unwrap();
        assert_eq!(px, [25, 50, 100, 128]);
        assert!(decode_image(&dir.join("missing.png")).is_err());
        assert!(JpegEncoder::new().unwrap().encode(&[0; 4], 4, 4).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
