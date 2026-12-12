//! `finals-replay --clip`'s exit status, with a stand-in for the running app
//! on the instance socket: 0 only when the app says it took the clip.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("frl-clipcli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

/// Runs `finals-replay --clip` against `runtime` (the app's socket folder).
fn run_clip(runtime: &std::path::Path) -> (Option<i32>, Duration) {
    let cfg = scratch("cfg");
    let t = Instant::now();
    let status = Command::new(env!("CARGO_BIN_EXE_finals-replay"))
        .arg("--clip")
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", &cfg)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .status()
        .expect("run finals-replay");
    (status.code(), t.elapsed())
}

/// An app that answers each connection with `reply` (nothing if empty) after `wait`.
fn fake_app(runtime: &std::path::Path, reply: &'static str, wait: Duration) {
    let l = UnixListener::bind(runtime.join("FinalsReplay.sock")).expect("bind");
    std::thread::spawn(move || {
        for conn in l.incoming().flatten() {
            let mut conn = conn;
            let mut b = [0u8; 16];
            let n = conn.read(&mut b).unwrap_or(0);
            assert!(b[..n].starts_with(b"clip"));
            std::thread::sleep(wait);
            if !reply.is_empty() {
                let _ = conn.write_all(reply.as_bytes());
            }
        }
    });
}

#[test]
fn no_running_app_is_a_failure_status() {
    let rt = scratch("none");
    let (code, took) = run_clip(&rt);
    assert_eq!(code, Some(1));
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

#[test]
fn zero_only_when_the_app_took_the_clip() {
    let rt = scratch("ok");
    fake_app(&rt, "ok\n", Duration::ZERO);
    assert_eq!(run_clip(&rt).0, Some(0));

    let rt = scratch("refused");
    fake_app(&rt, "no not in a match\n", Duration::ZERO);
    assert_eq!(run_clip(&rt).0, Some(2));

    // An app that doesn't understand, or says something else: not a success.
    let rt = scratch("odd");
    fake_app(&rt, "hello\n", Duration::ZERO);
    assert_eq!(run_clip(&rt).0, Some(1));
}

#[test]
fn an_app_that_never_answers_cannot_hold_the_key_up() {
    let rt = scratch("hang");
    fake_app(&rt, "ok\n", Duration::from_secs(5));
    let (code, took) = run_clip(&rt);
    assert_eq!(code, Some(1));
    assert!(took < Duration::from_millis(2200), "{took:?}");
}
