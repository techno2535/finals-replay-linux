//! Clips: the last seconds of a game, kept as a file of their own.
//!
//! `finals-replay --clip` (a key bound in the compositor) asks the running app
//! for one. The footage is cut losslessly from the chunks (`export::cut_chunks`)
//! into `<recordings>/clips/<name>.mp4`, a thumbnail goes beside it in
//! `clips/.thumbs`, and the clip is listed in `<recordings>/clips.json`. The
//! game's report gets a `Clip` event at the key press, so the clip shows on the
//! match timeline.
//!
//! Clips live outside `chunks/`, so retention (the storage limit, "delete
//! footage", pruning of chunks no report uses) never sees them: they go only
//! when the user deletes them. A clip keeps the id of the game it came from
//! but doesn't depend on it, and stays when the game is deleted.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::export::{ClipSource, cut_chunks};
use crate::clock;
use crate::mp4index;
use crate::session::{Event, EventKind, EventStatus, Session};
use crate::store::write_atomic;
use crate::types::Source;

/// How long the cut waits for the chunk being written to show the last
/// seconds in its index (it is rewritten about every 2 s, so one update is
/// enough).
const WAIT_FOR_INDEX: Duration = Duration::from_millis(5000);
/// The index may stop this far short of the press: the muxer holds the newest
/// picture until the audio has caught up with it.
const INDEX_SLACK_MS: i64 = 200;
/// Thumbnails are this wide.
const THUMB_WIDTH: u32 = 480;
/// Chunks kept in the list of those started (the ones a clip can reach).
const KEEP_STARTED: usize = 8;

/// One clip, as listed in `clips.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Clip {
    /// Stable name for the clip (the report's event refers to it).
    pub id: String,
    /// File name inside `clips/`.
    pub file: String,
    /// What the list calls it (the file's name without `.mp4`).
    pub name: String,
    /// The game it was cut from (it may have been deleted since).
    pub session_id: Option<String>,
    pub mode: Option<String>,
    pub map: Option<String>,
    /// The round's label ("Round 2").
    pub round: Option<String>,
    /// What the clip holds, epoch ms.
    pub start_ms: i64,
    pub end_ms: i64,
    /// When the key was pressed, epoch ms.
    pub press_ms: i64,
    pub duration_ms: i64,
    pub size_bytes: u64,
    /// File name of the thumbnail inside `clips/.thumbs`.
    pub thumb: Option<String>,
}

pub fn clips_dir(root: &Path) -> PathBuf {
    root.join("clips")
}

fn thumbs_dir(root: &Path) -> PathBuf {
    clips_dir(root).join(".thumbs")
}

fn index_path(root: &Path) -> PathBuf {
    root.join("clips.json")
}

/// Writers of `clips.json` (the clip thread, the window's rename and delete)
/// take turns.
static INDEX_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn read_all(root: &Path) -> Vec<Clip> {
    std::fs::read_to_string(index_path(root)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_all(root: &Path, clips: &[Clip]) -> Result<()> {
    write_atomic(&index_path(root), serde_json::to_string_pretty(clips)?.as_bytes())
}

/// Every clip whose file still exists, newest first.
pub fn list(root: &Path) -> Vec<Clip> {
    let _g = lock();
    let mut v = read_all(root);
    v.retain(|c| clips_dir(root).join(&c.file).is_file());
    v.sort_by_key(|c| std::cmp::Reverse((c.press_ms, c.id.clone())));
    v
}

fn add(root: &Path, clip: Clip) -> Result<()> {
    let _g = lock();
    let mut v = read_all(root);
    v.retain(|c| c.id != clip.id);
    v.push(clip);
    write_all(root, &v)
}

/// A file name for the clip: what a clip is called, safe on any file system.
fn file_stem(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let s = s.trim().trim_start_matches('.').trim_end_matches('.').trim();
    s.chars().take(120).collect::<String>().trim().to_string()
}

/// `name` + `.mp4` in `dir`, or the first free `name (2).mp4`... ; `keep` is a
/// file that may be overwritten (the clip being renamed).
fn free_file(dir: &Path, stem: &str, keep: Option<&str>) -> String {
    let taken = |f: &str| dir.join(f).exists() && Some(f) != keep;
    let first = format!("{stem}.mp4");
    if !taken(&first) {
        return first;
    }
    (2..).map(|n| format!("{stem} ({n}).mp4")).find(|f| !taken(f)).unwrap_or(first)
}

/// Claims a free file name in `dir` for `stem` by creating it empty, so two
/// clips made at the same moment can't pick the same one. The cut replaces it.
fn reserve_file(dir: &Path, stem: &str) -> Result<String> {
    let _g = lock();
    for n in 1.. {
        let file = if n == 1 { format!("{stem}.mp4") } else { format!("{stem} ({n}).mp4") };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(&file)) {
            Ok(_) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(anyhow!(e).context("create the clip's file")),
        }
    }
    unreachable!("the loop only ends by returning")
}

/// Gives a clip a new name (and its file, to match). Returns the changed clip.
pub fn rename(root: &Path, id: &str, name: &str) -> Result<Clip> {
    let stem = file_stem(name);
    if stem.is_empty() {
        bail!("A clip needs a name.");
    }
    let _g = lock();
    let mut all = read_all(root);
    let c = all.iter_mut().find(|c| c.id == id).ok_or_else(|| anyhow!("That clip is gone."))?;
    let dir = clips_dir(root);
    let file = free_file(&dir, &stem, Some(&c.file));
    if file != c.file {
        std::fs::rename(dir.join(&c.file), dir.join(&file)).context("rename the clip's file")?;
    }
    c.name = file.trim_end_matches(".mp4").to_string();
    c.file = file;
    let out = c.clone();
    write_all(root, &all)?;
    Ok(out)
}

/// Removes a clip: its file, thumbnail and entry.
pub fn delete(root: &Path, id: &str) -> Result<()> {
    let _g = lock();
    let mut all = read_all(root);
    let Some(i) = all.iter().position(|c| c.id == id) else { return Ok(()) };
    let c = all.remove(i);
    match std::fs::remove_file(clips_dir(root).join(&c.file)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow!(e).context("delete the clip's file")),
    }
    if let Some(t) = &c.thumb {
        let _ = std::fs::remove_file(thumbs_dir(root).join(t));
    }
    write_all(root, &all)
}

/// Copies a clip to the exports folder (where exported games go). Returns the copy.
pub fn export(root: &Path, id: &str) -> Result<PathBuf> {
    let c = list(root).into_iter().find(|c| c.id == id).ok_or_else(|| anyhow!("That clip is gone."))?;
    let dir = root.join("exports");
    std::fs::create_dir_all(&dir)?;
    let out = crate::export::unique_path(&dir, &c.file);
    let tmp = out.with_extension("mp4.part");
    std::fs::copy(clips_dir(root).join(&c.file), &tmp).context("copy the clip")?;
    std::fs::rename(&tmp, &out).context("save the copy")?;
    Ok(out)
}

/// Leftovers of a cut the app was closed in the middle of: the `.part` file
/// and the empty file that held the clip's name.
pub fn remove_partials(root: &Path) {
    let Ok(rd) = std::fs::read_dir(clips_dir(root)) else { return };
    for e in rd.flatten() {
        let path = e.path();
        let empty = path.extension().is_some_and(|x| x == "mp4") && e.metadata().is_ok_and(|m| m.len() == 0);
        if empty || path.extension().is_some_and(|x| x == "part") {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The clip's absolute paths (video, thumbnail), for the window.
pub fn paths(root: &Path, c: &Clip) -> (PathBuf, Option<PathBuf>) {
    (clips_dir(root).join(&c.file), c.thumb.as_ref().map(|t| thumbs_dir(root).join(t)).filter(|p| p.is_file()))
}

// ---------------------------------------------------------------- the report

/// Adds the clip to the game's report as an event at the key press, in the
/// round it was pressed in. False if the report has no rounds.
pub fn add_event(s: &mut Session, clip: &Clip) -> bool {
    let Some(i) = s.matches.iter().rposition(|m| m.started_ms <= clip.press_ms).or(if s.matches.is_empty() { None } else { Some(0) }) else { return false };
    let id = s.next_event_id.max(1);
    s.next_event_id = id + 1;
    s.matches[i].events.push(Event {
        id,
        t_ms: clip.press_ms,
        kind: EventKind::Clip,
        detail: Some(clip.id.clone()),
        raw_detail: None,
        team: None,
        source: Source::Manual,
        confidence: 1.0,
        status: EventStatus::Confirmed,
        range_start_ms: Some(clip.start_ms),
        user_locked: true,
        user_who: None,
    });
    true
}

// ------------------------------------------------------------ chunk tracking

/// The chunks the recorder has started, with when each began: what a clip can
/// be cut from. A chunk joins the store's index only once it is finished, but
/// a clip needs the one still being written.
#[derive(Default)]
pub struct Started {
    list: Vec<(String, i64)>,
}

impl Started {
    pub fn push(&mut self, file: String, start_ms: i64) {
        self.list.retain(|(f, _)| *f != file);
        self.list.push((file, start_ms));
        let extra = self.list.len().saturating_sub(KEEP_STARTED);
        self.list.drain(..extra);
    }

    /// The chunks that hold footage from `from_ms` on, oldest first. A chunk
    /// runs until the next one begins; the newest is still going.
    pub fn sources(&self, dir: &Path, from_ms: i64) -> Vec<ClipSource> {
        self.list
            .iter()
            .enumerate()
            .filter(|(i, _)| self.list.get(i + 1).is_none_or(|next| next.1 > from_ms))
            .map(|(_, (f, start))| ClipSource { path: dir.join(f), start_ms: *start })
            .filter(|s| s.path.is_file())
            .collect()
    }
}

// ------------------------------------------------------------------ the job

/// Everything the clip thread needs, taken from the engine when the key is
/// pressed.
pub struct Job {
    pub root: PathBuf,
    pub sources: Vec<ClipSource>,
    pub press_ms: i64,
    pub seconds: u32,
    pub session_id: String,
    pub mode: Option<String>,
    pub map: Option<String>,
    pub round: Option<String>,
}

/// What the finished (or failed) job reports back.
pub struct Done {
    pub session_id: String,
    pub clip: Result<Clip, String>,
}

/// How far into the newest chunk's picture the container's index reaches
/// (epoch ms), if it can be read.
fn index_end_ms(s: &ClipSource) -> Option<i64> {
    let idx = mp4index::read(&s.path).ok()?;
    let v = idx.video()?;
    v.samples.iter().map(|x| s.start_ms + v.hns(x.pts + x.dur as i64) / 10_000).max()
}

/// Waits until the chunk being written has the last moments before the press
/// in its index. The muxer rewrites the index in place about every 2 s and
/// there is no event for it, so this polls (cheaply: a few reads of a small
/// header). Gives up after `WAIT_FOR_INDEX` and cuts what there is.
fn wait_for_footage(sources: &[ClipSource], press_ms: i64) {
    let Some(last) = sources.last() else { return };
    let until = Instant::now() + WAIT_FOR_INDEX;
    loop {
        if index_end_ms(last).is_some_and(|end| end >= press_ms - INDEX_SLACK_MS) {
            return;
        }
        if Instant::now() >= until {
            log::warn!("clip: the footage's index stopped before the key press; cutting what there is");
            return;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// "Mode - Map - Round 2 - 14-32-05": what a clip is called at first.
fn clip_name(job: &Job) -> String {
    let when = chrono::DateTime::from_timestamp_millis(job.press_ms).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H-%M-%S").to_string()).unwrap_or_else(|| job.press_ms.to_string());
    let mut parts: Vec<String> = [&job.mode, &job.map, &job.round].into_iter().flatten().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
    parts.push(when);
    file_stem(&parts.join(" - "))
}

/// Cuts and saves the clip. Blocks (waiting for the footage, then copying), so
/// it runs on a thread of its own.
pub fn make(job: &Job) -> Result<Clip> {
    let dir = clips_dir(&job.root);
    std::fs::create_dir_all(&dir).context("create the clips folder")?;
    wait_for_footage(&job.sources, job.press_ms);
    let from_ms = job.press_ms - job.seconds as i64 * 1000;
    let name = clip_name(job);
    let file = reserve_file(&dir, &name)?;
    let out = dir.join(&file);
    let span = match cut_chunks(&job.sources, from_ms, job.press_ms, &out) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            return Err(e);
        }
    };
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    let id = format!("c{}", job.press_ms);
    let duration_ms = span.end_ms - span.start_ms;
    let mut clip = Clip {
        id,
        name: file.trim_end_matches(".mp4").to_string(),
        file,
        session_id: Some(job.session_id.clone()),
        mode: job.mode.clone(),
        map: job.map.clone(),
        round: job.round.clone(),
        start_ms: span.start_ms,
        end_ms: span.end_ms,
        press_ms: job.press_ms,
        duration_ms,
        size_bytes: size,
        thumb: None,
    };
    // The picture is a nicety: a clip without one is still a clip.
    let thumb = format!("{}.jpg", clip.id);
    match make_thumbnail(&out, &thumbs_dir(&job.root).join(&thumb), (duration_ms - 1500).max(0)) {
        Ok(()) => clip.thumb = Some(thumb),
        Err(e) => log::warn!("clip thumbnail: {e:#}"),
    }
    add(&job.root, clip.clone())?;
    Ok(clip)
}

/// A small JPEG of the frame at `at_ms` (or the first one after it).
fn make_thumbnail(video: &Path, out: &Path, at_ms: i64) -> Result<()> {
    let mut r = crate::video::VideoReader::open(video)?;
    let mut shot = None;
    r.sample(at_ms, i64::MAX, 1, &mut |_, img| {
        shot = Some(img);
        Ok(false)
    })?;
    let img = shot.ok_or_else(|| anyhow!("no picture at {at_ms} ms"))?;
    let buf = image::RgbaImage::from_raw(img.width, img.height, img.bgra).ok_or_else(|| anyhow!("odd picture size"))?;
    let h = (THUMB_WIDTH as u64 * img.height as u64 / img.width.max(1) as u64).max(1) as u32;
    // Resizing doesn't care that the channels are B, G, R, A.
    let small = image::imageops::thumbnail(&buf, THUMB_WIDTH.min(img.width), h.min(img.height));
    let (w, h) = small.dimensions();
    let jpg = crate::platform::JpegEncoder::new()?.encode(small.as_raw(), w, h)?;
    std::fs::create_dir_all(out.parent().unwrap_or(Path::new(".")))?;
    write_atomic(out, &jpg)
}

/// Tells the user, in the desktop's notifications (no sound), as the clipper
/// the user already has does. A missing `notify-send` is not an error.
pub fn notify(ok: bool, body: &str) {
    let mut cmd = std::process::Command::new("notify-send");
    cmd.args(["-a", "Finals Replay", "-h", "boolean:suppress-sound:true"]);
    if ok {
        cmd.args(["-i", "media-record", "Clip saved"]);
    } else {
        cmd.args(["-u", "critical", "Clip not saved"]);
    }
    cmd.arg(body);
    if let Err(e) = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status() {
        log::debug!("notify-send: {e}");
    }
}

/// Runs a job to the end: the clip, a notification, and the result for the engine.
pub fn run(job: Job) -> Done {
    let t0 = Instant::now();
    let session_id = job.session_id.clone();
    let clip = make(&job).map_err(|e| format!("{e:#}"));
    match &clip {
        Ok(c) => {
            log::info!("clip {} saved: {:.1} s, {} bytes, {} ms after the key press", c.file, c.duration_ms as f64 / 1000.0, c.size_bytes, clock::now_ms() - job.press_ms);
            notify(true, &c.name);
        }
        Err(e) => {
            log::warn!("clip failed after {:?}: {e}", t0.elapsed());
            notify(false, e);
        }
    }
    Done { session_id, clip }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("frl-clips-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("mkdir");
        d
    }

    fn clip(root: &Path, id: &str, press: i64) -> Clip {
        let file = format!("{id}.mp4");
        std::fs::create_dir_all(clips_dir(root)).unwrap();
        std::fs::write(clips_dir(root).join(&file), b"x").unwrap();
        Clip { id: id.into(), name: id.into(), file, press_ms: press, ..Clip::default() }
    }

    #[test]
    fn clips_list_newest_first_and_survive_a_missing_file() {
        let root = scratch("list");
        for (id, t) in [("a", 10), ("b", 30), ("c", 20)] {
            add(&root, clip(&root, id, t)).unwrap();
        }
        assert_eq!(list(&root).iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["b", "c", "a"]);
        std::fs::remove_file(clips_dir(&root).join("c.mp4")).unwrap();
        assert_eq!(list(&root).len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_clips_file_without_the_newer_fields_loads() {
        let root = scratch("compat");
        std::fs::write(index_path(&root), r#"[{"id":"c1","file":"x.mp4","name":"x","press_ms":5}]"#).unwrap();
        std::fs::create_dir_all(clips_dir(&root)).unwrap();
        std::fs::write(clips_dir(&root).join("x.mp4"), b"x").unwrap();
        let v = list(&root);
        assert_eq!((v.len(), v[0].press_ms, v[0].session_id.clone(), v[0].thumb.clone()), (1, 5, None, None));
        // A file from a newer version with more fields still loads.
        std::fs::write(index_path(&root), r#"[{"id":"c1","file":"x.mp4","name":"x","press_ms":5,"stars":3}]"#).unwrap();
        assert_eq!(list(&root).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clips_made_together_get_different_files_and_leftovers_go() {
        let root = scratch("reserve");
        std::fs::create_dir_all(clips_dir(&root)).unwrap();
        let dir = clips_dir(&root);
        let names: Vec<String> = (0..3).map(|_| reserve_file(&dir, "Same second").unwrap()).collect();
        assert_eq!(names, ["Same second.mp4", "Same second (2).mp4", "Same second (3).mp4"]);
        std::fs::write(dir.join("kept.mp4"), b"x").unwrap();
        std::fs::write(dir.join("half.mp4.part"), b"x").unwrap();
        remove_partials(&root);
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left, ["kept.mp4"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_moves_the_file_and_never_overwrites() {
        let root = scratch("rename");
        add(&root, clip(&root, "a", 1)).unwrap();
        add(&root, clip(&root, "b", 2)).unwrap();
        let c = rename(&root, "a", "  Nice / one?  ").unwrap();
        assert_eq!((c.name.as_str(), c.file.as_str()), ("Nice _ one_", "Nice _ one_.mp4"));
        assert!(clips_dir(&root).join("Nice _ one_.mp4").is_file() && !clips_dir(&root).join("a.mp4").exists());
        // Another clip asking for a taken name gets a numbered one.
        let c = rename(&root, "b", "Nice _ one_").unwrap();
        assert_eq!(c.file, "Nice _ one_ (2).mp4");
        // The same name again is no change.
        assert_eq!(rename(&root, "b", "Nice _ one_ (2)").unwrap().file, "Nice _ one_ (2).mp4");
        assert!(rename(&root, "a", " ... ").is_err());
        assert!(rename(&root, "nope", "x").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_removes_file_thumbnail_and_entry() {
        let root = scratch("delete");
        let mut c = clip(&root, "a", 1);
        c.thumb = Some("a.jpg".into());
        std::fs::create_dir_all(thumbs_dir(&root)).unwrap();
        std::fs::write(thumbs_dir(&root).join("a.jpg"), b"j").unwrap();
        add(&root, c).unwrap();
        add(&root, clip(&root, "b", 2)).unwrap();
        delete(&root, "a").unwrap();
        assert!(!clips_dir(&root).join("a.mp4").exists() && !thumbs_dir(&root).join("a.jpg").exists());
        assert_eq!(list(&root).len(), 1);
        delete(&root, "a").unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn export_copies_into_the_exports_folder() {
        let root = scratch("export");
        add(&root, clip(&root, "a", 1)).unwrap();
        let out = export(&root, "a").unwrap();
        assert_eq!(out, root.join("exports").join("a.mp4"));
        assert_eq!(std::fs::read(&out).unwrap(), b"x");
        assert_eq!(export(&root, "a").unwrap(), root.join("exports").join("a (2).mp4"));
        assert!(clips_dir(&root).join("a.mp4").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn started_chunks_give_the_ones_a_clip_reaches() {
        let d = scratch("started");
        let mut s = Started::default();
        for (f, t) in [("a.mp4", 0), ("b.mp4", 120_000), ("c.mp4", 240_000)] {
            std::fs::write(d.join(f), b"x").unwrap();
            s.push(f.into(), t);
        }
        let names = |from: i64| s.sources(&d, from).iter().map(|c| c.path.file_name().unwrap().to_string_lossy().to_string()).collect::<Vec<_>>();
        // Reaching back to 220 s: the second chunk (it ran until 240 s) and the newest.
        assert_eq!(names(220_000), ["b.mp4", "c.mp4"]);
        // Only the last 10 s: the newest alone.
        assert_eq!(names(245_000), ["c.mp4"]);
        // Reaching back to before the first.
        assert_eq!(names(-10), ["a.mp4", "b.mp4", "c.mp4"]);
        // A chunk whose file is gone is left out.
        std::fs::remove_file(d.join("a.mp4")).unwrap();
        assert_eq!(names(-10), ["b.mp4", "c.mp4"]);
        // The list is bounded.
        for i in 0..20 {
            s.push(format!("x{i}.mp4"), 1_000_000 + i);
        }
        assert_eq!(s.list.len(), KEEP_STARTED);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_clip_event_goes_in_the_round_it_was_pressed_in() {
        let mut s = Session::new(1_000_000, "me");
        for (i, start) in [(1, 1_000_000i64), (2, 2_000_000)] {
            let m = serde_json::json!({"index": i, "label": format!("Round {i}"), "started_ms": start, "ended_ms": null, "end_kind": null, "events": [], "scoreboards": [], "stats": crate::session::Stats::default()});
            s.matches.push(serde_json::from_value(m).unwrap());
        }
        let first = s.matches[0].started_ms;
        let second = s.matches[1].started_ms;
        let c = Clip { id: "c9".into(), press_ms: second + 5000, start_ms: second - 25_000, end_ms: second + 5000, ..Clip::default() };
        assert!(add_event(&mut s, &c));
        assert!(s.matches[0].events.iter().all(|e| e.kind != EventKind::Clip));
        let e = s.matches[1].events.iter().find(|e| e.kind == EventKind::Clip).unwrap();
        assert_eq!((e.detail.as_deref(), e.t_ms, e.range_start_ms, e.user_locked), (Some("c9"), second + 5000, Some(second - 25_000), true));
        // Before the first round began: the first round.
        let early = Clip { id: "c8".into(), press_ms: first - 1000, ..Clip::default() };
        assert!(add_event(&mut s, &early));
        assert!(s.matches[0].events.iter().any(|e| e.detail.as_deref() == Some("c8")));
        // Counts are untouched by a clip.
        let before = s.totals.clone();
        s.recompute();
        assert_eq!(s.totals.elims, before.elims);
        assert!(s.matches[1].events.iter().any(|e| e.kind == EventKind::Clip), "a rebuild keeps the clip");
    }

    /// Retention only ever looks at `chunks/`: whatever it deletes (the storage
    /// limit, "delete footage", deleting a game, pruning of unused chunks), the
    /// clips, their thumbnails and the list stay, and a clip's chunks leaving
    /// doesn't change the clip's file.
    #[test]
    fn retention_never_touches_clips() {
        use crate::session::ChunkRef;
        use crate::store::Store;
        let root = scratch("retention");
        let st = Store::new(&root).unwrap();
        let mut c = clip(&root, "a", 5);
        std::fs::write(clips_dir(&root).join("a.mp4"), vec![0u8; 50_000]).unwrap();
        c.thumb = Some("a.jpg".into());
        std::fs::create_dir_all(thumbs_dir(&root)).unwrap();
        std::fs::write(thumbs_dir(&root).join("a.jpg"), b"j").unwrap();
        c.session_id = Some("game".into());
        add(&root, c).unwrap();
        // A game with footage, and an unused old chunk.
        for (i, (a, b)) in [(0, 120_000), (1_000_000, 1_120_000)].iter().enumerate() {
            let f = format!("c{i}.mp4");
            std::fs::write(st.chunk_path(&f), vec![0u8; 1000]).unwrap();
            st.add_chunk(ChunkRef { file: f, start_ms: *a, end_ms: *b }).unwrap();
        }
        let mut s = Session::new(10_000, "x");
        s.ended_ms = Some(100_000);
        st.attach_chunks(&mut s);
        st.save_session(&s).unwrap();
        let alive = |st: &Store| {
            assert!(clips_dir(&root).join("a.mp4").is_file(), "the clip file");
            assert!(thumbs_dir(&root).join("a.jpg").is_file(), "its thumbnail");
            assert_eq!(list(&root).len(), 1, "the list");
            let _ = st;
        };
        assert_eq!(st.prune_unreferenced(i64::MAX, None, 0).unwrap(), 1);
        alive(&st);
        // Clips don't count towards the storage limit, and the limit doesn't reach them.
        assert!(st.footage_bytes() < 5000, "the 50 kB clip isn't counted");
        assert_eq!(st.enforce_cap(10, None).unwrap().len(), 1);
        alive(&st);
        st.delete_footage(&s.id, None).unwrap();
        alive(&st);
        st.delete_session(&s.id).unwrap();
        alive(&st);
        assert!(st.load_session(&s.id).is_err(), "the game is gone");
        // The clip still lists, standalone: it names a game that no longer exists.
        assert_eq!(list(&root)[0].session_id.as_deref(), Some("game"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_report_with_clip_events_round_trips_and_older_ones_load() {
        // A report saved before clips existed loads, and one with a clip event keeps it.
        let mut s = Session::new(1_000_000, "me");
        let m = serde_json::json!({"index": 1, "label": "Round 1", "started_ms": 1_000_000, "ended_ms": null, "end_kind": null, "events": [], "scoreboards": [], "stats": crate::session::Stats::default()});
        s.matches.push(serde_json::from_value(m).unwrap());
        let before = serde_json::to_string(&s).unwrap();
        let loaded: Session = serde_json::from_str(&before).unwrap();
        assert!(loaded.matches[0].events.is_empty());
        add_event(&mut s, &Clip { id: "c1".into(), press_ms: 1_005_000, start_ms: 975_000, ..Clip::default() });
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains(r#""kind":"clip""#), "{text}");
        let back: Session = serde_json::from_str(&text).unwrap();
        assert_eq!(back.matches[0].events[0].kind, EventKind::Clip);
        assert_eq!(back.matches[0].events[0].range_start_ms, Some(975_000));
    }
}
