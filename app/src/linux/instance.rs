//! One running copy of the app, and a way for a second launch to ask it to
//! show its window, to add a bookmark (`finals-replay --bookmark`, bound to
//! a key in the compositor), or to save a clip (`finals-replay --clip`, which
//! is told whether the app took it).
//!
//! Who is first is decided by an exclusive `flock` on `FinalsReplay.lock`: the
//! kernel drops it when the process dies, however it dies, so a crash never
//! leaves the app unable to start. The winner then owns `FinalsReplay.sock`
//! (any file left there is by definition stale and is replaced); a later
//! launch connects to it and sends `show` (or `bookmark`, or `clip`: the
//! running copy answers that one with a line, `ok` or `no <why>`).

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const LOCK_NAME: &str = "FinalsReplay.lock";
const SOCKET_NAME: &str = "FinalsReplay.sock";
const SHOW_MESSAGE: &[u8] = b"show\n";
const BOOKMARK_MESSAGE: &[u8] = b"bookmark\n";
const CLIP_MESSAGE: &[u8] = b"clip\n";
/// How long `--clip` waits for the answer, all told: a key's wrapper falls
/// back to something else when this is up, so it must be short.
const CLIP_TIMEOUT: Duration = Duration::from_millis(1400);
/// A client that connects and says nothing must not hold the listener up.
const IO_TIMEOUT: Duration = Duration::from_secs(1);

/// The held claim: the lock file stays open for the life of the process, and
/// the listener waits here until `listen_for_show` takes it.
struct Claim {
    _lock: File,
    listener: UnixListener,
}

static CLAIM: Mutex<Option<Claim>> = Mutex::new(None);

/// A folder only this user can use: `$XDG_RUNTIME_DIR`, or a private one in
/// the temp dir where there is no runtime dir.
fn runtime_dir() -> std::io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(dir);
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("FinalsReplay-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::metadata(&dir)?.uid() != uid {
                return Err(std::io::Error::other(format!("{} belongs to another user", dir.display())));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(dir)
}

/// Takes the claim in `dir`: `None` when another process holds it.
fn claim_in(dir: &Path) -> std::io::Result<Option<Claim>> {
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK_NAME))?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) };
    }
    let socket = dir.join(SOCKET_NAME);
    match std::fs::remove_file(&socket) {
        Ok(()) => log::debug!("removed a stale {}", socket.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(Some(Claim { _lock: lock, listener: UnixListener::bind(&socket)? }))
}

fn send_in(dir: &Path, message: &[u8]) -> std::io::Result<()> {
    let mut s = UnixStream::connect(dir.join(SOCKET_NAME))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    s.write_all(message)
}

fn send_show_in(dir: &Path) -> std::io::Result<()> {
    send_in(dir, SHOW_MESSAGE)
}

/// Calls `on_show` for every `show` message and `on_bookmark` for every
/// `bookmark` one, until the process exits. A `clip` message is answered with
/// what `on_clip` says: `Ok` if the clip is being made, else why not. It is
/// handled right here, so `on_clip` must be quick.
fn serve(listener: UnixListener, on_show: impl Fn(), on_bookmark: impl Fn(), on_clip: impl Fn() -> Result<(), String>) {
    for conn in listener.incoming() {
        let mut conn = match conn {
            Ok(c) => c,
            Err(e) => {
                log::warn!("show listener: {e}");
                // Don't spin if accept keeps failing (out of descriptors).
                std::thread::sleep(IO_TIMEOUT);
                continue;
            }
        };
        let _ = conn.set_read_timeout(Some(IO_TIMEOUT));
        let mut buf = [0u8; 16];
        let n = conn.read(&mut buf).unwrap_or(0);
        if buf[..n].starts_with(b"show") {
            log::info!("another launch asked to show the window");
            on_show();
        } else if buf[..n].starts_with(b"bookmark") {
            log::info!("bookmark requested");
            on_bookmark();
        } else if buf[..n].starts_with(b"clip") {
            log::info!("clip requested");
            let reply = match on_clip() {
                Ok(()) => "ok\n".to_string(),
                Err(why) => format!("no {}\n", why.replace('\n', " ")),
            };
            let _ = conn.set_write_timeout(Some(IO_TIMEOUT));
            let _ = conn.write_all(reply.as_bytes());
        }
    }
}

/// True for the first running copy of the app; holds the claim for the life of
/// the process. If the claim can't be made at all (no usable runtime folder)
/// this copy runs anyway, as the Windows side does.
pub fn single_instance() -> bool {
    let claim = runtime_dir().and_then(|dir| claim_in(&dir));
    match claim {
        Ok(Some(c)) => {
            *CLAIM.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            true
        }
        Ok(None) => false,
        Err(e) => {
            log::warn!("single instance check failed, assuming the first: {e}");
            true
        }
    }
}

/// Another launch signals the running instance to show its window: `on_show`
/// is called, on a thread of its own, each time. The thread lives until the
/// process exits (it only waits for connections). Does nothing in a copy that
/// didn't win `single_instance`.
pub fn listen_for_show(on_show: impl Fn() + Send + 'static) {
    listen(on_show, || {});
}

/// `listen_for_show`, and `on_bookmark` is called for each bookmark request.
pub fn listen(on_show: impl Fn() + Send + 'static, on_bookmark: impl Fn() + Send + 'static) {
    listen_all(on_show, on_bookmark, || Err("clips aren't handled here".into()));
}

/// `listen`, and `on_clip` answers each clip request (see `serve`).
pub fn listen_all(on_show: impl Fn() + Send + 'static, on_bookmark: impl Fn() + Send + 'static, on_clip: impl Fn() -> Result<(), String> + Send + 'static) {
    let Some(claim) = CLAIM.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let Claim { _lock: lock, listener } = claim;
    let spawned = std::thread::Builder::new().name("show-listener".into()).spawn(move || {
        let _lock = lock;
        serve(listener, on_show, on_bookmark, on_clip);
    });
    if let Err(e) = spawned {
        log::warn!("show listener: {e}");
    }
}

/// Asks the running instance (see `single_instance`) to show its window.
pub fn signal_running_instance() {
    if let Err(e) = runtime_dir().and_then(|dir| send_show_in(&dir)) {
        log::warn!("couldn't reach the running instance: {e}");
    }
}

/// Asks the running instance to add a bookmark at this moment.
pub fn signal_bookmark() -> std::io::Result<()> {
    send_in(&runtime_dir()?, BOOKMARK_MESSAGE)
}

/// What the running app said to a clip request.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipAnswer {
    /// The clip is being made.
    Accepted,
    /// The app is running but didn't take it (not recording a match, ...).
    Refused(String),
}

fn request_clip_in(dir: &Path) -> std::io::Result<ClipAnswer> {
    let deadline = std::time::Instant::now() + CLIP_TIMEOUT;
    let left = || deadline.saturating_duration_since(std::time::Instant::now()).max(Duration::from_millis(1));
    let mut s = UnixStream::connect(dir.join(SOCKET_NAME))?;
    s.set_write_timeout(Some(left()))?;
    s.write_all(CLIP_MESSAGE)?;
    // The reply is one line; read to its end, or to the end of the time.
    let mut reply = Vec::new();
    let mut buf = [0u8; 256];
    while !reply.contains(&b'\n') && reply.len() < 1024 {
        s.set_read_timeout(Some(left()))?;
        match s.read(&mut buf)? {
            0 => break,
            n => reply.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&reply);
    let line = text.lines().next().unwrap_or("").trim();
    match line {
        "ok" => Ok(ClipAnswer::Accepted),
        l if l.starts_with("no") => Ok(ClipAnswer::Refused(l[2..].trim().to_string())),
        _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no answer to the clip request")),
    }
}

/// Asks the running instance to save a clip, and waits (briefly) to hear
/// whether it took it. An error means there is no running instance or it
/// didn't answer in time.
pub fn request_clip() -> std::io::Result<ClipAnswer> {
    request_clip_in(&runtime_dir()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("frl-instance-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn second_claim_loses_until_the_first_is_dropped() {
        let dir = scratch("claim");
        let first = claim_in(&dir).expect("io").expect("first wins");
        assert!(claim_in(&dir).expect("io").is_none());
        drop(first);
        assert!(claim_in(&dir).expect("io").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_socket_file_from_a_crash_is_replaced() {
        let dir = scratch("stale");
        // A listener that is gone but whose file remains, as after a crash.
        drop(UnixListener::bind(dir.join(SOCKET_NAME)).expect("bind"));
        assert!(dir.join(SOCKET_NAME).exists());
        assert!(send_show_in(&dir).is_err());
        let claim = claim_in(&dir).expect("io").expect("claims over the stale file");
        assert!(send_show_in(&dir).is_ok());
        drop(claim);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_launch_reaches_the_first() {
        let dir = scratch("show");
        let claim = claim_in(&dir).expect("io").expect("first wins");
        let (tx, rx) = mpsc::channel();
        let listener = claim.listener.try_clone().expect("clone");
        let (btx, brx) = mpsc::channel();
        std::thread::spawn(move || serve(listener, move || {
            let _ = tx.send(());
        }, move || {
            let _ = btx.send(());
        }, || Ok(())));
        assert!(claim_in(&dir).expect("io").is_none());
        send_show_in(&dir).expect("signal");
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        // A bookmark request is its own message, not a show.
        send_in(&dir, BOOKMARK_MESSAGE).expect("signal");
        assert!(brx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        // A silent or unrelated client doesn't count as a show request.
        drop(UnixStream::connect(dir.join(SOCKET_NAME)).expect("connect"));
        let mut other = UnixStream::connect(dir.join(SOCKET_NAME)).expect("connect");
        other.write_all(b"hello\n").expect("write");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clip_request_hears_whether_the_app_took_it() {
        // No app running: an error, quickly.
        let dir = scratch("clip-none");
        let t = std::time::Instant::now();
        assert!(request_clip_in(&dir).is_err());
        assert!(t.elapsed() < Duration::from_millis(500));
        // A stale socket file with nobody behind it is the same.
        drop(UnixListener::bind(dir.join(SOCKET_NAME)).expect("bind"));
        assert!(request_clip_in(&dir).is_err());

        let dir = scratch("clip-answers");
        let claim = claim_in(&dir).expect("io").expect("first wins");
        let taking = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let t2 = taking.clone();
        let listener = claim.listener.try_clone().expect("clone");
        std::thread::spawn(move || serve(listener, || {}, || {}, move || if t2.load(std::sync::atomic::Ordering::Relaxed) { Ok(()) } else { Err("not recording a match".into()) }));
        assert_eq!(request_clip_in(&dir).expect("answer"), ClipAnswer::Accepted);
        taking.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(request_clip_in(&dir).expect("answer"), ClipAnswer::Refused("not recording a match".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clip_request_never_waits_longer_than_its_limit() {
        // An app that accepts the connection and never answers.
        let dir = scratch("clip-hang");
        let claim = claim_in(&dir).expect("io").expect("first wins");
        let listener = claim.listener.try_clone().expect("clone");
        std::thread::spawn(move || serve(listener, || {}, || {}, || {
            std::thread::sleep(Duration::from_secs(4));
            Ok(())
        }));
        let t = std::time::Instant::now();
        assert!(request_clip_in(&dir).is_err());
        assert!(t.elapsed() < Duration::from_millis(1900), "{:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
