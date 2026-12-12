//! Optional tuning captures: periodic JPEG screenshots plus a JSONL log of every
//! OCR observation and detector signal. `hud-replay` re-runs detection over
//! these so the HUD profile can be tuned offline against real matches.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::ocr::Image;
use crate::platform::JpegEncoder;
use crate::types::{Observation, Signal};

pub struct Diagnostics {
    dir: PathBuf,
    layout: Option<crate::layout::HudLayout>,
    obs: Option<BufWriter<File>>,
    sig: Option<BufWriter<File>>,
    last_shot_ms: i64,
    pub shot_interval_ms: i64,
    encoder: Option<JpegEncoder>,
}

#[derive(Serialize)]
struct SigLine<'a> {
    #[serde(flatten)]
    sig: &'a Signal,
}

impl Diagnostics {
    pub fn new(root: &Path) -> Self {
        let dir = root.join(chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string());
        Self { dir, obs: None, sig: None, last_shot_ms: 0, shot_interval_ms: 2_000, encoder: None, layout: None }
    }

    fn ensure(&mut self) -> std::io::Result<()> {
        if self.obs.is_none() {
            fs::create_dir_all(self.dir.join("frames"))?;
            let open = |n: &str| OpenOptions::new().create(true).append(true).open(self.dir.join(n)).map(BufWriter::new);
            self.obs = Some(open("observations.jsonl")?);
            self.sig = Some(open("signals.jsonl")?);
        }
        Ok(())
    }

    pub fn log_observation(&mut self, o: &Observation) {
        if self.ensure().is_ok() {
            if let Some(w) = self.obs.as_mut() {
                let _ = serde_json::to_writer(&mut *w, o);
                let _ = w.write_all(b"\n");
            }
        }
    }

    pub fn log_signal(&mut self, s: &Signal) {
        if self.ensure().is_ok() {
            if let Some(w) = self.sig.as_mut() {
                let _ = serde_json::to_writer(&mut *w, &SigLine { sig: s });
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            }
        }
    }

    /// The game's screen layout, kept beside the frames (saved as captured)
    /// so they can be read again the same way.
    pub fn note_layout(&mut self, l: &crate::layout::HudLayout) {
        if self.layout.as_ref() == Some(l) || self.ensure().is_err() {
            return;
        }
        if let Ok(j) = serde_json::to_string_pretty(l) {
            let _ = fs::write(self.dir.join("layout.json"), j);
        }
        self.layout = Some(*l);
    }

    /// Save a frame if the interval elapsed, or always when `force`.
    /// `slow`: outside recording (menus, pre-game screens) shots are sparser.
    pub fn maybe_save_frame(&mut self, t_ms: i64, img: &Image, force: bool, slow: bool) {
        let every = if slow { self.shot_interval_ms * 2 } else { self.shot_interval_ms };
        if !force && t_ms - self.last_shot_ms < every {
            return;
        }
        if self.ensure().is_err() {
            return;
        }
        self.last_shot_ms = t_ms;
        if self.encoder.is_none() {
            self.encoder = JpegEncoder::new().ok();
        }
        if let Some(enc) = &self.encoder {
            if let Ok(bytes) = enc.encode(&img.bgra, img.width, img.height) {
                let _ = fs::write(self.dir.join("frames").join(format!("{t_ms}.jpg")), bytes);
            }
        }
    }

    pub fn flush(&mut self) {
        if let Some(w) = self.obs.as_mut() {
            let _ = w.flush();
        }
        if let Some(w) = self.sig.as_mut() {
            let _ = w.flush();
        }
    }
}

/// Bring the diagnostics folders under `cap_bytes`, oldest first. The newest
/// folder is never deleted: it is the current run (or tonight's data), and one
/// evening at high resolution can exceed the cap on its own. If it is still
/// over after the older folders are gone, its oldest frames are trimmed; the
/// jsonl logs are small and are what `hud-replay` needs, so they stay.
pub fn prune(root: &Path, cap_bytes: u64) {
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut dirs: Vec<(PathBuf, u64)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let p = e.path();
            let size = dir_size(&p);
            (p, size)
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0)); // names are timestamps -> oldest first
    let Some((newest, newest_size)) = dirs.pop() else { return };
    let mut total: u64 = dirs.iter().map(|d| d.1).sum::<u64>() + newest_size;
    for (p, s) in dirs {
        if total <= cap_bytes {
            return;
        }
        let _ = fs::remove_dir_all(&p);
        total = total.saturating_sub(s);
    }
    if total > cap_bytes {
        trim_frames(&newest, total - cap_bytes);
    }
}

/// Delete the oldest `frames/<t_ms>.jpg` of one folder until `excess` bytes
/// are freed (or no frames are left).
fn trim_frames(dir: &Path, excess: u64) {
    let Ok(rd) = fs::read_dir(dir.join("frames")) else { return };
    let mut frames: Vec<(i64, PathBuf, u64)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let t = p.file_stem()?.to_str()?.parse::<i64>().ok()?;
            Some((t, p, e.metadata().ok()?.len()))
        })
        .collect();
    frames.sort_by_key(|f| f.0);
    let mut freed = 0;
    for (_, p, s) in frames {
        if freed >= excess {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            freed += s;
        }
    }
}

fn dir_size(p: &Path) -> u64 {
    let mut n = 0;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                n += dir_size(&path);
            } else if let Ok(m) = e.metadata() {
                n += m.len();
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("finals_diag_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A run folder with `frames` jpgs of `frame_bytes` each (t_ms 1000, 2000, ..).
    fn run(root: &Path, name: &str, frames: u32, frame_bytes: usize) -> PathBuf {
        let d = root.join(name);
        fs::create_dir_all(d.join("frames")).unwrap();
        for i in 1..=frames {
            fs::write(d.join("frames").join(format!("{}.jpg", i * 1000)), vec![0u8; frame_bytes]).unwrap();
        }
        fs::write(d.join("observations.jsonl"), b"{}\n").unwrap();
        fs::write(d.join("signals.jsonl"), b"{}\n").unwrap();
        d
    }

    #[test]
    fn older_folders_go_first() {
        let root = tmp("older");
        let a = run(&root, "2026-01-01_10-00-00", 2, 100);
        let b = run(&root, "2026-01-02_10-00-00", 2, 100);
        let c = run(&root, "2026-01-03_10-00-00", 2, 100);
        prune(&root, 500);
        assert!(!a.exists());
        assert!(b.exists() && c.exists());
        assert!(b.join("frames/1000.jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn newest_survives_over_cap_with_oldest_frames_trimmed() {
        let root = tmp("newest");
        let old = run(&root, "2026-01-01_10-00-00", 2, 100);
        let new = run(&root, "2026-01-02_10-00-00", 10, 100);
        prune(&root, 500);
        assert!(!old.exists());
        assert!(new.exists());
        assert!(dir_size(&new) <= 500);
        // oldest frames (by t_ms, numerically: 2000 < 10000) went first
        assert!(!new.join("frames/1000.jpg").exists());
        assert!(new.join("frames/10000.jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn jsonl_kept_even_when_cap_is_tiny() {
        let root = tmp("jsonl");
        let new = run(&root, "2026-01-02_10-00-00", 5, 100);
        prune(&root, 1);
        assert!(new.join("observations.jsonl").exists());
        assert!(new.join("signals.jsonl").exists());
        assert_eq!(fs::read_dir(new.join("frames")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
