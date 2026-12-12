//! On-disk layout and retention.
//!
//! <recordings_dir>/
//!   chunks/<yyyy-mm-dd_hh-mm-ss>.mp4   continuous footage in short chunks
//!   chunks/index.json                  chunk registry (file, start, end)
//!   sessions/<id>.json                 one report per game
//!   diagnostics/<date>/...             optional tuning captures

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::session::{ChunkRef, Session, Stats};
use crate::types::EndKind;

pub fn write_atomic(p: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = p.with_extension("tmp");
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, p).with_context(|| format!("rename to {}", p.display()))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub mode: Option<String>,
    #[serde(default)]
    pub map: Option<String>,
    pub tournament: bool,
    /// A private match (scrim); `mode` is its ruleset.
    #[serde(default)]
    pub private: bool,
    pub result: Option<EndKind>,
    pub matches: usize,
    pub totals: Stats,
    pub footage_deleted: bool,
    #[serde(default)]
    pub footage_deleted_by_user: bool,
    pub footage_bytes: u64,
    #[serde(default)]
    pub ranked: Option<crate::ranked::Ranked>,
}

/// A map's loading-screen stills and block colour.
#[derive(Debug, Clone, Serialize)]
pub struct MapArt {
    pub images: Vec<PathBuf>,
    pub colour: Option<[u8; 3]>,
}

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn new(root: &Path) -> Result<Self> {
        let s = Self { root: root.to_path_buf() };
        fs::create_dir_all(s.chunks_dir())?;
        fs::create_dir_all(s.sessions_dir())?;
        Ok(s)
    }
    pub fn chunks_dir(&self) -> PathBuf {
        self.root.join("chunks")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn diagnostics_dir(&self) -> PathBuf {
        self.root.join("diagnostics")
    }
    pub fn chunk_path(&self, file: &str) -> PathBuf {
        self.chunks_dir().join(file)
    }
    /// Loading-screen stills, one folder per map (kept when footage goes).
    pub fn maps_dir(&self) -> PathBuf {
        self.root.join("maps")
    }
    /// Map name -> its loading-screen stills (newest last) and colour.
    pub fn map_art(&self) -> std::collections::BTreeMap<String, MapArt> {
        let mut out = std::collections::BTreeMap::new();
        let Ok(rd) = fs::read_dir(self.maps_dir()) else { return out };
        for d in rd.flatten().filter(|e| e.path().is_dir()) {
            let mut files: Vec<PathBuf> = fs::read_dir(d.path()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jpg")).collect();
            files.sort();
            let colour = fs::read_to_string(d.path().join("colour.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
            if !files.is_empty() {
                out.insert(d.file_name().to_string_lossy().to_string(), MapArt { images: files, colour });
            }
        }
        out
    }

    // ------------------------------------------------------------ chunks

    pub fn load_chunks(&self) -> Vec<ChunkRef> {
        let p = self.chunks_dir().join("index.json");
        let mut v: Vec<ChunkRef> = fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        v.retain(|c| self.chunk_path(&c.file).exists());
        v.sort_by_key(|c| c.start_ms);
        v
    }

    fn save_chunks(&self, v: &[ChunkRef]) -> Result<()> {
        write_atomic(&self.chunks_dir().join("index.json"), serde_json::to_string(v)?.as_bytes())
    }

    pub fn add_chunk(&self, c: ChunkRef) -> Result<()> {
        let mut v = self.load_chunks();
        v.retain(|x| x.file != c.file);
        v.push(c);
        v.sort_by_key(|c| c.start_ms);
        self.save_chunks(&v)
    }

    // ---------------------------------------------------------- sessions

    pub fn session_path(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(format!("{}.json", sanitize_id(id)))
    }

    pub fn save_session(&self, s: &Session) -> Result<()> {
        write_atomic(&self.session_path(&s.id), serde_json::to_string_pretty(s)?.as_bytes())
    }

    pub fn load_session(&self, id: &str) -> Result<Session> {
        let txt = fs::read_to_string(self.session_path(id))?;
        Ok(serde_json::from_str(&txt)?)
    }

    pub fn list_sessions(&self) -> Vec<Session> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.sessions_dir()) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "json").unwrap_or(false) {
                    if let Ok(s) = fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|t| Ok(serde_json::from_str::<Session>(&t)?)) {
                        out.push(s);
                    }
                }
            }
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.started_ms));
        out
    }

    pub fn summaries(&self) -> Vec<SessionSummary> {
        self.list_sessions()
            .into_iter()
            .map(|s| {
                let footage_bytes = s.chunks.iter().filter_map(|c| fs::metadata(self.chunk_path(&c.file)).ok()).map(|m| m.len()).sum();
                SessionSummary {
                    id: s.id,
                    started_ms: s.started_ms,
                    ended_ms: s.ended_ms,
                    mode: s.mode,
                    map: s.map,
                    tournament: s.tournament,
                    private: s.private,
                    result: s.result,
                    matches: s.matches.len(),
                    totals: s.totals,
                    footage_deleted: s.footage_deleted,
                    footage_deleted_by_user: s.footage_deleted_by_user,
                    footage_bytes,
                    ranked: s.ranked,
                }
            })
            .collect()
    }

    /// Attach every registered chunk overlapping the session's footage window.
    /// Returns true if anything changed.
    pub fn attach_chunks(&self, s: &mut Session) -> bool {
        if s.footage_deleted {
            return false;
        }
        let (a, b) = s.footage_window();
        let mut changed = false;
        for c in self.load_chunks() {
            if c.end_ms >= a && c.start_ms <= b && !s.chunks.iter().any(|x| x.file == c.file) {
                s.chunks.push(c);
                changed = true;
            }
        }
        s.chunks.sort_by_key(|c| c.start_ms);
        changed
    }

    /// Times the app was running, as merged [start, end] spans. Ranked healing
    /// uses it to prove no game was missed between two ranked games.
    pub fn coverage(&self) -> Vec<(i64, i64)> {
        fs::read_to_string(self.root.join("coverage.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    /// Extend the current coverage span to `now` (or start a new one).
    pub fn mark_coverage(&self, now: i64) {
        let mut v = self.coverage();
        match v.last_mut() {
            Some(last) if now - last.1 <= crate::ranked::COVERAGE_SLACK_MS && now >= last.0 => last.1 = now,
            _ => v.push((now, now)),
        }
        v.retain(|s| now - s.1 < 90 * 86_400_000);
        if let Ok(b) = serde_json::to_vec(&v) {
            let _ = write_atomic(&self.root.join("coverage.json"), &b);
        }
    }
    /// Ranked history (outlives reports and footage), refreshed from the reports.
    pub fn ranked_history(&self) -> Vec<crate::ranked::HistoryEntry> {
        let path = self.root.join("ranked_history.json");
        let saved: Vec<crate::ranked::HistoryEntry> = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let merged = crate::ranked::merge_history(saved.clone(), &self.list_sessions());
        if merged != saved && !merged.is_empty() {
            if let Ok(b) = serde_json::to_vec_pretty(&merged) {
                let _ = write_atomic(&path, &b);
            }
        }
        merged
    }

    /// Menu rank-score readings (time, RS within division).
    pub fn menu_rs(&self) -> Vec<(i64, i32)> {
        fs::read_to_string(self.root.join("menu_rs.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn add_menu_rs(&self, t: i64, within: i32) {
        let mut v = self.menu_rs();
        v.push((t, within));
        v.retain(|x| t - x.0 < 180 * 86_400_000);
        if let Ok(b) = serde_json::to_vec(&v) {
            let _ = write_atomic(&self.root.join("menu_rs.json"), &b);
        }
    }

    /// Cross-check ranked games and save any that changed.
    pub fn heal_ranked(&self) -> Vec<String> {
        let mut all = self.list_sessions();
        let before: Vec<Option<crate::ranked::Ranked>> = all.iter().map(|s| s.ranked.clone()).collect();
        crate::ranked::apply_menu_readings(&mut all, &self.menu_rs());
        let menu_changed: Vec<String> = all.iter().zip(&before).filter(|(s, b)| s.ranked != **b).map(|(s, _)| s.id.clone()).collect();
        let mut changed = crate::ranked::heal(&mut all, &self.coverage());
        changed.extend(menu_changed);
        changed.sort();
        changed.dedup();
        for s in all.iter().filter(|s| changed.contains(&s.id)) {
            let _ = self.save_session(s);
        }
        let _ = self.ranked_history();
        changed
    }

    /// Self-healing for saved reports, run at startup and after each save:
    /// * a "game" that was only the previous game's results screens is folded
    ///   back into it, and the rest of a game split off by a misread result is
    ///   joined back on (the extra file moved to backups/echoes);
    /// * reports processed by older logic are rebuilt with the current logic
    ///   (the original copied to backups/logic-v<N> first).
    /// Returns the ids of reports that changed.
    pub fn upgrade_sessions(&self) -> Vec<String> {
        use crate::session::{absorb_echo, is_continuation, is_empty_game, is_results_echo, merge_continuation, LOGIC_VERSION};
        let mut all = self.list_sessions();
        all.sort_by_key(|s| s.started_ms);
        let mut changed: Vec<String> = Vec::new();
        let mut echoes: Vec<String> = Vec::new();
        let mut last_kept: Option<usize> = None;
        for i in 0..all.len() {
            if is_empty_game(&all[i]) {
                log::info!("report {} had nothing in it: set aside", all[i].id);
                echoes.push(all[i].id.clone());
                continue;
            }
            if let Some(k) = last_kept {
                if is_results_echo(&all[k], &all[i]) {
                    let echo = all[i].clone();
                    absorb_echo(&mut all[k], &echo);
                    log::info!("report {} was the results screens of {}: folded in", echo.id, all[k].id);
                    echoes.push(echo.id);
                    changed.push(all[k].id.clone());
                    all[k].logic = 0;
                    continue;
                }
                if is_continuation(&all[k], &all[i]) {
                    let rest = all[i].clone();
                    merge_continuation(&mut all[k], &rest);
                    log::info!("report {} was the rest of {} (split by a misread result): joined", rest.id, all[k].id);
                    echoes.push(rest.id);
                    changed.push(all[k].id.clone());
                    all[k].logic = 0;
                    continue;
                }
            }
            last_kept = Some(i);
        }
        for id in &echoes {
            let dir = self.root.join("backups").join("echoes");
            if fs::create_dir_all(&dir).is_ok() && fs::rename(self.session_path(id), dir.join(format!("{}.json", sanitize_id(id)))).is_err() {
                log::warn!("couldn't move {id} to backups");
            }
        }
        for s in all.iter_mut().filter(|s| !echoes.contains(&s.id) && s.ended_ms.is_some() && s.logic < LOGIC_VERSION) {
            let dir = self.root.join("backups").join(format!("logic-v{}", s.logic));
            let backup = dir.join(format!("{}.json", sanitize_id(&s.id)));
            if !backup.exists() {
                let _ = fs::create_dir_all(&dir);
                let _ = fs::copy(self.session_path(&s.id), &backup);
            }
            s.recompute();
            s.logic = LOGIC_VERSION;
            changed.push(s.id.clone());
        }
        changed.sort();
        changed.dedup();
        for s in all.iter().filter(|s| changed.contains(&s.id)) {
            if let Err(e) = self.save_session(s) {
                log::warn!("saving rebuilt report {}: {e:#}", s.id);
            }
        }
        changed
    }

    /// Remove a report file only (footage is left to retention).
    pub fn delete_session_file(&self, id: &str) -> Result<()> {
        let p = self.session_path(id);
        if p.exists() {
            fs::remove_file(p)?;
        }
        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let _ = fs::remove_file(self.session_path(id));
        self.prune_unreferenced(i64::MAX, None, 0)?;
        Ok(())
    }

    /// Delete one game's footage but keep its report, stats and ranked
    /// history: the same state the storage limit leaves (`footage_deleted`,
    /// no chunks). Chunks another report still uses stay on disk, and so do
    /// those overlapping `protect` (the live game's window: its chunk list
    /// may not hold the one at the boundary yet).
    pub fn delete_footage(&self, id: &str, protect: Option<(i64, i64)>) -> Result<()> {
        let mut s = self.load_session(id)?;
        let shared: std::collections::HashSet<String> = self.list_sessions().iter().filter(|o| o.id != s.id).flat_map(|o| o.chunks.iter().map(|c| c.file.clone())).collect();
        let live = |c: &ChunkRef| protect.is_some_and(|(a, b)| c.end_ms >= a && c.start_ms <= b);
        let mine: Vec<String> = s.chunks.iter().filter(|c| !shared.contains(&c.file) && !live(c)).map(|c| c.file.clone()).collect();
        for f in &mine {
            let _ = fs::remove_file(self.chunk_path(f));
        }
        let mut index = self.load_chunks();
        index.retain(|c| !mine.contains(&c.file));
        self.save_chunks(&index)?;
        s.chunks.clear();
        s.footage_deleted = true;
        s.footage_deleted_by_user = true;
        self.save_session(&s)
    }

    /// Delete chunks not referenced by any session, that ended before
    /// `now - keep_ms` and don't overlap `protect` (the live session window).
    pub fn prune_unreferenced(&self, now: i64, protect: Option<(i64, i64)>, keep_ms: i64) -> Result<usize> {
        let sessions = self.list_sessions();
        let referenced: std::collections::HashSet<String> = sessions.iter().flat_map(|s| s.chunks.iter().map(|c| c.file.clone())).collect();
        let mut chunks = self.load_chunks();
        let mut removed = 0;
        chunks.retain(|c| {
            let protected = protect.map(|(a, b)| c.end_ms >= a && c.start_ms <= b).unwrap_or(false);
            let old = now == i64::MAX || c.end_ms < now - keep_ms;
            if !referenced.contains(&c.file) && !protected && old {
                if fs::remove_file(self.chunk_path(&c.file)).is_ok() || !self.chunk_path(&c.file).exists() {
                    removed += 1;
                    return false;
                }
            }
            true
        });
        self.save_chunks(&chunks)?;
        // Stray mp4s that never made it into the index (e.g. after a crash) and are old.
        if let Ok(rd) = fs::read_dir(self.chunks_dir()) {
            let known: std::collections::HashSet<String> = chunks.iter().map(|c| c.file.clone()).collect();
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".mp4") && !known.contains(&name) && !referenced.contains(&name) {
                    let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0);
                    if age > 3600 {
                        let _ = fs::remove_file(e.path());
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
    }

    /// Bytes used by all chunks.
    pub fn footage_bytes(&self) -> u64 {
        fs::read_dir(self.chunks_dir())
            .map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
            .unwrap_or(0)
    }

    /// Delete footage of the oldest sessions until under `cap_bytes`.
    /// Stats/reports are kept. Never touches `protect_id`.
    pub fn enforce_cap(&self, cap_bytes: u64, protect_id: Option<&str>) -> Result<Vec<String>> {
        let mut deleted = Vec::new();
        if self.footage_bytes() <= cap_bytes {
            return Ok(deleted);
        }
        let mut sessions = self.list_sessions();
        sessions.sort_by_key(|s| s.started_ms); // oldest first
        let keep_files: std::collections::HashSet<String> = sessions
            .iter()
            .filter(|s| Some(s.id.as_str()) == protect_id)
            .flat_map(|s| s.chunks.iter().map(|c| c.file.clone()))
            .collect();
        for mut s in sessions {
            if self.footage_bytes() <= cap_bytes {
                break;
            }
            if Some(s.id.as_str()) == protect_id || s.footage_deleted || s.chunks.is_empty() {
                continue;
            }
            for c in &s.chunks {
                if !keep_files.contains(&c.file) {
                    let _ = fs::remove_file(self.chunk_path(&c.file));
                }
            }
            s.chunks.clear();
            s.footage_deleted = true;
            self.save_session(&s)?;
            deleted.push(s.id.clone());
        }
        self.prune_unreferenced(i64::MAX, None, 0)?;
        Ok(deleted)
    }
}

pub fn sanitize_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("finals_store_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn attach_prune_and_cap() {
        let d = tmpdir("a");
        let st = Store::new(&d).unwrap();
        for (i, (a, b)) in [(0, 120_000), (120_000, 240_000), (240_000, 360_000), (1_000_000, 1_120_000)].iter().enumerate() {
            let f = format!("c{i}.mp4");
            fs::write(st.chunk_path(&f), vec![0u8; 1000]).unwrap();
            st.add_chunk(ChunkRef { file: f, start_ms: *a, end_ms: *b }).unwrap();
        }
        let mut s = Session::new(150_000, "x");
        s.ended_ms = Some(250_000);
        assert!(st.attach_chunks(&mut s));
        assert_eq!(s.chunks.len(), 3);
        st.save_session(&s).unwrap();
        // c3 is unreferenced and old -> pruned
        let removed = st.prune_unreferenced(2_000_000, None, 60_000).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(st.load_chunks().len(), 3);
        // cap below usage deletes footage but keeps the report
        let del = st.enforce_cap(10, None).unwrap();
        assert_eq!(del, vec![s.id.clone()]);
        let s2 = st.load_session(&s.id).unwrap();
        assert!(s2.footage_deleted);
        assert!(st.load_chunks().is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn footage_only_delete_keeps_report_and_shared_chunks() {
        let d = tmpdir("b");
        let st = Store::new(&d).unwrap();
        for (i, (a, b)) in [(0, 120_000), (120_000, 240_000), (240_000, 360_000)].iter().enumerate() {
            let f = format!("c{i}.mp4");
            fs::write(st.chunk_path(&f), vec![0u8; 1000]).unwrap();
            st.add_chunk(ChunkRef { file: f, start_ms: *a, end_ms: *b }).unwrap();
        }
        // Two games back to back share c1; c0 is only the first's, c2 only the second's.
        let mut one = Session::new(10_000, "one");
        one.chunks = st.load_chunks()[0..2].to_vec();
        let mut two = Session::new(130_000, "two");
        two.chunks = st.load_chunks()[1..3].to_vec();
        st.save_session(&one).unwrap();
        st.save_session(&two).unwrap();

        st.delete_footage(&one.id, None).unwrap();
        let kept = st.load_session(&one.id).unwrap();
        assert!(kept.footage_deleted && kept.chunks.is_empty());
        assert!(!st.chunk_path("c0.mp4").exists());
        assert!(st.chunk_path("c1.mp4").exists());
        assert!(st.chunk_path("c2.mp4").exists());
        let files: Vec<String> = st.load_chunks().into_iter().map(|c| c.file).collect();
        assert_eq!(files, vec!["c1.mp4", "c2.mp4"]);
        let other = st.load_session(&two.id).unwrap();
        assert!(!other.footage_deleted && other.chunks.len() == 2);
        // Once the second goes too, the shared chunk is no longer anyone's.
        // c2 overlaps the live game's window: kept for the normal prune.
        st.delete_footage(&two.id, Some((300_000, i64::MAX / 2))).unwrap();
        assert!(!st.chunk_path("c1.mp4").exists() && st.chunk_path("c2.mp4").exists());
        assert!(st.load_session(&two.id).unwrap().footage_deleted_by_user);
        assert_eq!(st.load_chunks().len(), 1);
        let _ = fs::remove_dir_all(&d);
    }
}
