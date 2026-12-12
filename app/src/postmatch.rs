//! Work done on a game's footage after it ends, never mid-game: line deaths up
//! with the death banner (see `align`), keep the map's loading-screen art
//! for the games list, and read a ranked game's results screens again when
//! the live reads missed them. Runs once per report (versioned), in the background
//! while you're in menus, or when you open a game page that hasn't had it.

use crate::align::{ALIGN_VERSION, FrameView, Reader, align_deaths};
use crate::session::{EventKind, Session};
use crate::types::Signal;
use crate::store::Store;
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;

/// Bump when the loading-screen grab changes, so older reports are re-checked.
pub const ART_VERSION: u32 = 2;
/// Loading-screen stills kept per map (different times of day and weather).
const MAX_PER_MAP: usize = 6;
/// The loading screen shows for a while before the match timer appears.
const ART_LOOK_BACK_MS: i64 = 110_000;
const ART_STEP_MS: i64 = 2_000;

/// The loading screen: a solid block of the map's colour across the top
/// third (red for Fangwai City, lilac for Nozomi Citadel...), the map name on
/// its left, and the map's promo picture below. Returns the block colour.
pub(crate) fn loading_screen_colour(f: &FrameView) -> Option<[u8; 3]> {
    // A menu: places are of the 16:9 reference, in the game's menu box.
    let g = menu_geometry(f.w, f.h);
    let row = |fy: f32, x0: f32, x1: f32| -> Vec<(f32, f32, f32)> {
        let (p, q) = (g.point([x0, fy], None), g.point([x1, fy], None));
        let y = ((f.h as f32 * p[1]) as usize).min(f.h.saturating_sub(1));
        let (a, b) = ((f.w as f32 * p[0]).max(0.0) as usize, ((f.w as f32 * q[0]) as usize).min(f.w));
        (a..b).step_by(6).filter_map(|x| f.rgb(x, y)).collect()
    };
    // Above and below the map's title (long names like LAS VEGAS STADIUM
    // run across most of the block), clear of the logo and the info line.
    let mut block = row(0.04, 0.30, 0.85);
    block.extend(row(0.315, 0.45, 0.90));
    let below = row(0.50, 0.35, 0.90);
    if block.is_empty() || below.is_empty() {
        return None;
    }
    let n = block.len() as f32;
    let mean = block.iter().fold((0.0, 0.0, 0.0), |a, p| (a.0 + p.0 / n, a.1 + p.1 / n, a.2 + p.2 / n));
    let dist = |p: &(f32, f32, f32)| ((p.0 - mean.0).powi(2) + (p.1 - mean.1).powi(2) + (p.2 - mean.2).powi(2)).sqrt();
    let uniform = block.iter().filter(|p| dist(p) < 28.0).count() as f32 / n;
    let (mx, mn) = (mean.0.max(mean.1).max(mean.2), mean.0.min(mean.1).min(mean.2));
    let saturated = mx > 90.0 && (mx - mn) / mx > 0.3;
    let differs = below.iter().filter(|p| dist(p) > 60.0).count() as f32 / below.len() as f32;
    if std::env::var("FR_ART_DEBUG").is_ok() {
        eprintln!("ART uniform={uniform:.2} differs={differs:.2} mean={:.0},{:.0},{:.0}", mean.0, mean.1, mean.2);
    }
    (uniform > 0.92 && saturated && differs > 0.7).then(|| [mean.0.clamp(0.0, 255.0) as u8, mean.1.clamp(0.0, 255.0) as u8, mean.2.clamp(0.0, 255.0) as u8])
}

fn menu_geometry(w: usize, h: usize) -> crate::layout::Geometry {
    crate::layout::Geometry::new(&crate::layout::for_frame(crate::layout::current(), w as u32, h as u32), w as u32, h as u32)
}

/// The menu box of a frame (the loading screen's art fills it), as BGRA.
fn menu_box(px: Vec<u8>, w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let r = menu_geometry(w, h).rect([0.0, 0.0, 1.0, 1.0], None);
    let x0 = ((r[0] * w as f32).round().max(0.0) as usize).min(w - 1);
    let y0 = ((r[1] * h as f32).round().max(0.0) as usize).min(h - 1);
    let x1 = (((r[0] + r[2]) * w as f32).round() as usize).clamp(x0 + 1, w);
    let y1 = (((r[1] + r[3]) * h as f32).round() as usize).clamp(y0 + 1, h);
    if (x0, y0, x1, y1) == (0, 0, w, h) {
        return (px, w, h);
    }
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for y in y0..y1 {
        out.extend_from_slice(&px[(y * w + x0) * 4..(y * w + x1) * 4]);
    }
    (out, x1 - x0, y1 - y0)
}

/// Folder name for a map ("SYS$HORIZON" keeps its $; path separators go).
pub fn map_dir_name(map: &str) -> String {
    map.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect::<String>().trim().to_string()
}

/// One loading-screen still per round with a known map: (map, BGRA, w, h,
/// block colour).
fn grab_art(s: &Session, chunk_path: &dyn Fn(&str) -> PathBuf, wanted: &dyn Fn(&str) -> bool, stop: &dyn Fn() -> bool) -> Result<Vec<(String, Vec<u8>, usize, usize, [u8; 3])>> {
    let chunks: Vec<_> = s.chunks.iter().map(|c| (c.clone(), chunk_path(&c.file))).filter(|(_, p)| p.exists()).collect();
    let mut out: Vec<(String, Vec<u8>, usize, usize, [u8; 3])> = Vec::new();
    let mut prev_end = i64::MIN;
    for m in &s.matches {
        let Some(map) = m.map.clone().or_else(|| s.map.clone()) else { continue };
        let (from, to) = ((m.started_ms - ART_LOOK_BACK_MS).max(prev_end), m.started_ms);
        prev_end = m.ended_ms.unwrap_or(m.started_ms);
        if out.iter().any(|(mm, ..)| *mm == map) || !wanted(&map) {
            continue; // one per map per game
        }
        // Sample every couple of seconds for the red block.
        let mut hits: Vec<i64> = Vec::new();
        let mut t = from;
        while t < to {
            if stop() {
                anyhow::bail!("stopped: a game started");
            }
            if let Some((c, p)) = chunks.iter().find(|(c, _)| c.start_ms <= t && c.end_ms > t) {
                if let Ok(r) = Reader::open(p) {
                    // One reader per chunk visit: walk this chunk's part of the window.
                    let mut tt = t;
                    while tt < to.min(c.end_ms) {
                        if stop() {
                            anyhow::bail!("stopped: a game started");
                        }
                        if let Some(Some(_)) = frame_at(&r, tt - c.start_ms, |f| loading_screen_colour(f)) {
                            hits.push(tt);
                        }
                        tt += ART_STEP_MS;
                    }
                    t = tt;
                    continue;
                }
            }
            t += ART_STEP_MS;
        }
        // A couple of seconds in, once it has faded in fully; if that moment
        // falls in a gap between two chunks (the engine restarting a chunk
        // leaves a fraction of a second), any other frame that matched.
        let mut grabbed = None;
        for at in art_candidates(&hits) {
            let Some((c, p)) = chunks.iter().find(|(c, _)| c.start_ms <= at && c.end_ms > at) else { continue };
            let Ok(r) = Reader::open(p) else { continue };
            if let Some(Some(g)) = frame_at(&r, at - c.start_ms, |f| loading_screen_colour(f).map(|rgb| (f.to_bgra(), f.w, f.h, rgb))) {
                grabbed = Some(g);
                break;
            }
        }
        if let Some((px, w, h, rgb)) = grabbed {
            log::info!("map art: {map} from {} (colour {rgb:?})", s.id);
            let (px, w, h) = menu_box(px, w, h);
            out.push((map, px, w, h, rgb));
        } else if !hits.is_empty() {
            log::warn!("map art: {map} in {}: the loading screen matched but no frame could be read", s.id);
        }
    }
    Ok(out)
}

/// Times to try for the still, best first: a couple of seconds after the
/// loading screen first matched (or the last match, if it was short), then
/// every other match, nearest that moment first.
fn art_candidates(hits: &[i64]) -> Vec<i64> {
    let (Some(&first), Some(&last)) = (hits.first(), hits.last()) else { return Vec::new() };
    let at = (first + 2_500).min(last);
    let mut rest: Vec<i64> = hits.to_vec();
    rest.sort_by_key(|&t| ((t - at).abs(), t));
    let mut out = vec![at];
    out.extend(rest.into_iter().filter(|&t| t != at));
    out
}

/// What `look` makes of the first frame at or after `rel_ms` in this file.
fn frame_at<R>(r: &Reader, rel_ms: i64, look: impl Fn(&FrameView) -> R) -> Option<R> {
    r.seek(rel_ms - 50).ok()?;
    for _ in 0..400 {
        match r.next_with(|f| f.w) {
            Ok(Some((ts, _))) if ts + 20 < rel_ms => continue,
            Ok(Some(_)) => break,
            _ => return None,
        }
    }
    // The frame just passed the target; read the next one with `look`.
    match r.next_with(&look) {
        Ok(Some((_, v))) => v,
        _ => None,
    }
}

fn save_art(store: &Store, session_id: &str, map: &str, bgra: &[u8], w: usize, h: usize, rgb: [u8; 3]) -> Result<PathBuf> {
    use crate::platform::JpegEncoder;
    let dir = store.maps_dir().join(map_dir_name(map));
    std::fs::create_dir_all(&dir)?;
    let enc = JpegEncoder::new()?;
    let bytes = enc.encode(bgra, w as u32, h as u32)?;
    let path = dir.join(format!("{session_id}.jpg"));
    std::fs::write(&path, bytes)?;
    // The map's own colour (the loading screen's block), for the games list.
    let _ = std::fs::write(dir.join("colour.json"), serde_json::to_vec(&rgb)?);
    // Keep the newest few.
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jpg")).collect();
    files.sort();
    while files.len() > MAX_PER_MAP {
        let _ = std::fs::remove_file(files.remove(0));
    }
    Ok(path)
}

/// Is the game's footage all on disk (the chunk after the end is written)?
fn footage_ready(store: &Store, s: &Session) -> bool {
    let end = s.ended_ms.unwrap_or(i64::MAX);
    let last_death = s.matches.iter().flat_map(|m| m.events.iter()).filter(|e| e.kind == EventKind::Death).map(|e| e.t_ms).max().unwrap_or(0);
    let footage_end = s.chunks.iter().filter(|c| store.chunk_path(&c.file).exists()).map(|c| c.end_ms).max().unwrap_or(0);
    footage_end >= last_death + 3_000 && (footage_end >= end || crate::clock::now_ms() - end > 10 * 60_000)
}

/// Does this report still need post-match work?
pub fn pending(s: &Session) -> bool {
    !s.footage_deleted && !s.chunks.is_empty() && s.ended_ms.is_some() && (s.aligned < ALIGN_VERSION || s.art < ART_VERSION || (s.results < RESULTS_VERSION && results_missing(s)))
}

/// Maps this report played that have no loading-screen still at all. A
/// report is marked done once its footage was searched, even if the search
/// found nothing, so the app looks again for these at start (the next
/// version of the picker may find it) rather than looping on them.
pub fn maps_without_art(store: &Store, s: &Session) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if s.footage_deleted || s.chunks.is_empty() || s.ended_ms.is_none() {
        return out;
    }
    for map in s.matches.iter().filter_map(|m| m.map.as_ref()).chain(s.map.as_ref()) {
        if !out.contains(map) && !has_art(store, map) {
            out.push(map.clone());
        }
    }
    out
}

fn has_art(store: &Store, map: &str) -> bool {
    std::fs::read_dir(store.maps_dir().join(map_dir_name(map))).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == "jpg"))
}

/// Does this report need work, counting a search for maps still without art?
pub fn wants_work(store: &Store, s: &Session) -> bool {
    pending(s) || !maps_without_art(store, s).is_empty()
}

/// Bump when the footage read of the results screens changes.
pub const RESULTS_VERSION: u32 = 1;
/// The results screens follow the last round's end; a frame a second.
const RESULTS_STEP_MS: i64 = 1_000;
const RESULTS_SPAN_MS: i64 = 3 * 60_000;
const RESULTS_LOOK_BACK_MS: i64 = 3 * 60_000;

/// A ranked game with no placement or RS update read: they're on the
/// results screens at the end of the footage.
fn results_missing(s: &Session) -> bool {
    s.ranked.as_ref().is_some_and(|r| r.placement_read.is_none() || (r.rs_after_read.is_none() && r.base_read.is_none()))
}

/// Read the results screens off the footage: from the last round's end to
/// the end of the footage, the full frame as the live reader does.
pub fn read_results(s: &Session, chunk_path: &dyn Fn(&str) -> PathBuf, stop: &dyn Fn() -> bool) -> Result<Vec<Signal>> {
    let chunks: Vec<_> = s.chunks.iter().map(|c| (c.clone(), chunk_path(&c.file))).filter(|(_, p)| p.exists()).collect();
    // The round's end is sometimes only caught on a later summary screen, so
    // start a while before it (never before the last round began).
    let end = s.matches.last().and_then(|m| m.ended_ms).into_iter().chain(s.ended_ms).max().unwrap_or(s.started_ms);
    let from = (end - RESULTS_LOOK_BACK_MS).max(s.matches.last().map(|m| m.started_ms).unwrap_or(s.started_ms));
    let to = chunks.iter().map(|(c, _)| c.end_ms).max().unwrap_or(from).min(end + RESULTS_SPAN_MS);
    let prof = crate::hud::HudProfile::default_profile();
    let ocr = crate::ocr::Ocr::new()?;
    let (name, def) = crate::ocr::region_order(&prof).into_iter().find(|(n, _)| n == "full").ok_or_else(|| anyhow::anyhow!("no full region"))?;
    let mut det = crate::detector::Detector::new(prof.clone(), &s.player_name);
    let mut out = Vec::new();
    let mut t = from;
    while t < to {
        let Some((c, p)) = chunks.iter().find(|(c, _)| c.start_ms <= t && c.end_ms > t) else {
            t += RESULTS_STEP_MS;
            continue;
        };
        let Ok(r) = Reader::open(p) else {
            t = c.end_ms;
            continue;
        };
        while t < to.min(c.end_ms) {
            if stop() {
                anyhow::bail!("stopped: a game started");
            }
            if let Some(Some((px, w, h))) = frame_at(&r, t - c.start_ms, |f| Some((f.to_bgra(), f.w, f.h))) {
                // Read as the live reader does: the reference 16:9 1080p frame.
                let raw = std::sync::Arc::new(crate::ocr::Image { width: w as u32, height: h as u32, bgra: px });
                let img = crate::ocr::prepare(&raw, &crate::layout::current());
                let lines = crate::ocr::recognize_region(&ocr, &prof, &name, &def, &img)?;
                let sigs = det.feed(&crate::types::Observation { t_ms: t, region: name.clone(), lines });
                out.extend(sigs.into_iter().filter(|s| matches!(s, Signal::Placement { .. } | Signal::RsUpdate { .. } | Signal::FinalStats { .. })));
            }
            t += RESULTS_STEP_MS;
        }
    }
    out.extend(det.flush(i64::MAX).into_iter().filter(|s| matches!(s, Signal::Placement { .. } | Signal::RsUpdate { .. } | Signal::FinalStats { .. })));
    Ok(out)
}

/// The TEAM PERFORMANCE tab read off a game's footage, settled over its
/// frames as the live reader does (`team::Reader`). From shortly before the
/// last round's end to a while after the report ended, a frame a second;
/// stops once the tab has been and gone. Decodes on the CPU at the lowest
/// priority, so it can run beside a game. None if the tab was never shown.
pub fn read_team(s: &Session, chunk_path: &dyn Fn(&str) -> PathBuf, stop: &dyn Fn() -> bool) -> Result<Option<Vec<crate::team::TeamCard>>> {
    #[cfg(target_os = "linux")]
    return crate::footage::with_cpu_decoder(|| read_team_frames(s, chunk_path, stop));
    #[cfg(not(target_os = "linux"))]
    read_team_frames(s, chunk_path, stop)
}

/// Before the last round's end: the summary can open as soon as it's over.
const TEAM_LOOK_BACK_MS: i64 = 10_000;
/// After the report ended (it's finalised in the menu, after the summary).
const TEAM_SPAN_MS: i64 = 2 * 60_000;
/// The tab gone this long after it was read: nothing more to read.
const TEAM_GONE_MS: i64 = 8_000;

fn read_team_frames(s: &Session, chunk_path: &dyn Fn(&str) -> PathBuf, stop: &dyn Fn() -> bool) -> Result<Option<Vec<crate::team::TeamCard>>> {
    let chunks: Vec<_> = s.chunks.iter().map(|c| (c.clone(), chunk_path(&c.file))).filter(|(_, p)| p.exists()).collect();
    let round_end = s.matches.last().and_then(|m| m.ended_ms).unwrap_or(s.started_ms);
    let from = (round_end - TEAM_LOOK_BACK_MS).max(s.matches.last().map(|m| m.started_ms).unwrap_or(s.started_ms));
    let to = chunks.iter().map(|(c, _)| c.end_ms).max().unwrap_or(from).min(s.ended_ms.unwrap_or(round_end) + TEAM_SPAN_MS);
    let prof = crate::hud::HudProfile::default_profile();
    let ocr = crate::ocr::Ocr::new()?;
    let (name, def) = crate::ocr::region_order(&prof).into_iter().find(|(n, _)| n == "full").ok_or_else(|| anyhow::anyhow!("no full region"))?;
    let mut reader = crate::team::Reader::default();
    let mut t = from;
    while t < to {
        let Some((c, p)) = chunks.iter().find(|(c, _)| c.start_ms <= t && c.end_ms > t) else {
            t += RESULTS_STEP_MS;
            continue;
        };
        let Ok(r) = Reader::open(p) else {
            t = c.end_ms;
            continue;
        };
        while t < to.min(c.end_ms) {
            if stop() {
                anyhow::bail!("stopped: a game started");
            }
            if let Some(Some((px, w, h))) = frame_at(&r, t - c.start_ms, |f| Some((f.to_bgra(), f.w, f.h))) {
                let raw = std::sync::Arc::new(crate::ocr::Image { width: w as u32, height: h as u32, bgra: px });
                let img = crate::ocr::prepare(&raw, &crate::layout::current());
                let lines = crate::ocr::recognize_region(&ocr, &prof, &name, &def, &img)?;
                reader.feed(t, &lines);
                if reader.settled().is_some() && reader.last_read_ms().is_some_and(|l| t - l > TEAM_GONE_MS) {
                    return Ok(reader.settled().map(<[_]>::to_vec));
                }
            }
            t += RESULTS_STEP_MS;
        }
    }
    Ok(reader.settled().map(<[_]>::to_vec))
}

/// What the results screens said, onto the report.
fn apply_results(s: &mut Session, sigs: &[Signal]) -> bool {
    let before = s.ranked.clone();
    for sig in sigs {
        match sig {
            Signal::Placement { place, .. } if s.ranked.as_ref().is_some_and(|r| r.placement_read.is_none()) => crate::session::apply_placement(s, *place),
            Signal::RsUpdate { .. } => {
                crate::session::apply_rs_update(s, sig);
            }
            Signal::FinalStats { .. } if !s.matches.iter().any(|m| m.scoreboards.iter().any(|x| x.final_screen)) => {
                crate::session::apply_final(s, sig);
            }
            _ => {}
        }
    }
    s.ranked != before
}

/// Reports being worked on right now (this process). The background thread
/// and a game page opened meanwhile (`align_session`) both call `run`; two
/// passes over one report read the same footage twice and race on the save.
static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static RUNNING_FREED: std::sync::Condvar = std::sync::Condvar::new();

/// Held while a report's post-match work runs; frees it on drop.
struct RunGuard(String);

impl RunGuard {
    /// Waits for another pass on `id` to finish (`None` if `stop` fires first).
    /// Once it has, the report is no longer pending and `run` has nothing left.
    fn take(id: &str, stop: &dyn Fn() -> bool) -> Option<RunGuard> {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        while running.iter().any(|r| r == id) {
            if stop() {
                return None;
            }
            running = RUNNING_FREED.wait_timeout(running, std::time::Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner()).0;
        }
        running.push(id.to_string());
        Some(RunGuard(id.to_string()))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| *r != self.0);
        RUNNING_FREED.notify_all();
    }
}

/// Do the post-match work for one report. Returns the updated report when
/// event times changed (so an open page can refresh), None otherwise.
/// One pass per report at a time: a second caller waits, then finds the
/// work done.
pub fn run(store: &Store, id: &str, stop: &dyn Fn() -> bool) -> Result<Option<Session>> {
    let Some(_guard) = RunGuard::take(id, stop) else { anyhow::bail!("stopped: a game started") };
    let s = store.load_session(id)?;
    if !wants_work(store, &s) || !footage_ready(store, &s) {
        return Ok(None);
    }
    let chunk_path = |f: &str| store.chunk_path(f);
    let mut moves: HashMap<u32, (i64, i64)> = HashMap::new();
    let mut aligned = s.aligned;
    if s.aligned < ALIGN_VERSION {
        let mut work = s.clone();
        let n = align_deaths(&mut work, &chunk_path, stop)?;
        let before: HashMap<u32, i64> = s.matches.iter().flat_map(|m| m.events.iter()).map(|e| (e.id, e.t_ms)).collect();
        for e in work.matches.iter().flat_map(|m| m.events.iter()) {
            if let Some(&t0) = before.get(&e.id) {
                if t0 != e.t_ms {
                    moves.insert(e.id, (t0, e.t_ms));
                }
            }
        }
        log::info!("post-match {id}: {n} deaths aligned");
        aligned = ALIGN_VERSION;
    }
    let mut results: Option<Vec<Signal>> = None;
    if s.results < RESULTS_VERSION && results_missing(&s) {
        let sigs = read_results(&s, &chunk_path, stop)?;
        log::info!("post-match {id}: {} results-screen reads from the footage", sigs.len());
        results = Some(sigs);
    }
    let mut art = s.art;
    // A first look at every map the game played, or, for a report already
    // searched, only the maps that never got a still from any game.
    let missing = maps_without_art(store, &s);
    if s.art < ART_VERSION || !missing.is_empty() {
        let fresh = s.art < ART_VERSION;
        for (map, px, w, h, rgb) in grab_art(&s, &chunk_path, &|m| fresh || missing.iter().any(|x| x == m), stop)? {
            if let Err(e) = save_art(store, &s.id, &map, &px, w, h, rgb) {
                log::warn!("map art: {e:#}");
            }
        }
        art = ART_VERSION;
    }
    // Apply to the report as it is now (it may have been edited meanwhile).
    let mut cur = store.load_session(id)?;
    for m in &mut cur.matches {
        for e in &mut m.events {
            if let Some(&(t0, t1)) = moves.get(&e.id) {
                if e.t_ms == t0 {
                    e.t_ms = t1;
                }
            }
        }
        m.events.sort_by_key(|e| e.t_ms);
    }
    cur.aligned = aligned;
    cur.art = art;
    let mut changed = !moves.is_empty();
    if let Some(sigs) = results {
        cur.results = RESULTS_VERSION;
        changed |= apply_results(&mut cur, &sigs);
    }
    if changed {
        cur.recompute();
    }
    store.save_session(&cur)?;
    if changed && cur.ranked.is_some() {
        store.heal_ranked();
        cur = store.load_session(id)?;
    }
    Ok(changed.then_some(cur))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn second_pass_on_a_report_waits_for_the_first() {
        let first = RunGuard::take("guard-test", &|| false).expect("free");
        // Another report isn't held up.
        drop(RunGuard::take("guard-test-other", &|| false).expect("free"));
        // A stop request gives up the wait.
        assert!(RunGuard::take("guard-test", &|| true).is_none());
        let got = std::sync::Arc::new(AtomicBool::new(false));
        let g = got.clone();
        let waiter = std::thread::spawn(move || {
            let _held = RunGuard::take("guard-test", &|| false).expect("free after the first");
            g.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(!got.load(Ordering::SeqCst), "ran while the first pass was still going");
        drop(first);
        waiter.join().expect("waiter");
        assert!(got.load(Ordering::SeqCst));
    }

    #[test]
    fn art_still_comes_from_a_matching_frame_when_the_first_pick_has_none() {
        assert!(art_candidates(&[]).is_empty());
        // Two seconds and a half after the first match is tried first...
        let c = art_candidates(&[1_000, 3_000, 5_000, 7_000]);
        assert_eq!(c[0], 3_500);
        // ...then every matching frame, nearest first, so a chunk gap at
        // the preferred moment still leaves frames to grab.
        assert_eq!(&c[1..], &[3_000, 5_000, 1_000, 7_000]);
        // A short run: no later than the last match.
        assert_eq!(art_candidates(&[1_000, 2_000]), vec![2_000, 1_000]);
    }

    #[test]
    fn maps_without_art_are_looked_for_again() {
        let root = std::env::temp_dir().join(format!("frl-art-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).expect("store");
        let mut s = Session::new(0, "p");
        s.map = Some("Monaco".into());
        s.ended_ms = Some(10);
        s.chunks = vec![crate::session::ChunkRef { file: "a.mp4".into(), start_ms: 0, end_ms: 10 }];
        s.aligned = ALIGN_VERSION;
        s.art = ART_VERSION;
        s.results = RESULTS_VERSION;
        // Searched already, but nothing was found: still wanted.
        assert!(!pending(&s));
        assert_eq!(maps_without_art(&store, &s), vec!["Monaco".to_string()]);
        assert!(wants_work(&store, &s));
        // Another game's still for the map settles it.
        let dir = store.maps_dir().join("Monaco");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("other.jpg"), b"x").expect("jpg");
        assert!(maps_without_art(&store, &s).is_empty());
        assert!(!wants_work(&store, &s));
        // No footage, nothing to look in.
        std::fs::remove_file(dir.join("other.jpg")).expect("rm");
        s.footage_deleted = true;
        assert!(!wants_work(&store, &s));
        let _ = std::fs::remove_dir_all(&root);
    }
}
