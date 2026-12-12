//! Developer tool for testing and tuning detection without the full app.
//!
//!   hud-replay ocr <image.jpg|png> [--player NAME] [--profile hud_profile.json]
//!       OCR every HUD region of a screenshot and print lines + detected signals.
//!   hud-replay replay <diagnostics_dir> [--player NAME] [--profile FILE] [--reocr]
//!       Re-run the detector and session grouping over a diagnostics capture
//!       (observations.jsonl, or the saved frames with --reocr).
//!   hud-replay vod <video.mp4> --player NAME [--from T] [--to T] [--hud-scale X]
//!                [--layout layout.json] [--out <recordings dir>] [--dump-obs FILE] [--quiet]
//!       Analyse a video file (stream VOD, clip) as if it were played live.
//!   hud-replay capture-test <process.exe> <seconds> <out_dir> [--quality low|medium|high]
//!                [--engine standard|hardware] [--chunk SECS] [--no-audio] [--mic[=ID]]
//!                [--store ROOT] [--no-ocr]
//!       Record a window through the real capture/encode/audio path, printing
//!       per-chunk capture/encode cost and the process's CPU use.
//!   hud-replay health <chunks_dir|file.mp4> [--json]
//!       Footage health check: timestamps, gaps, keyframes, A/V drift.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use finals_core::capture::{CaptureEvent, OcrFrame, RecordConfig, Shared};
use finals_core::detector::Detector;
use finals_core::hud::HudProfile;
use finals_core::ocr::{Image, Ocr};
use finals_core::session::{FinalizeReason, SessionManager};
use finals_core::settings::{CaptureEngine, Quality};
use finals_core::types::{Observation, Signal};
use finals_core::{audio, game};

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter().position(|a| a == key).and_then(|i| args.get(i + 1).cloned())
}

fn load_profile(args: &[String]) -> Result<HudProfile> {
    match arg_value(args, "--profile") {
        Some(p) => HudProfile::from_json(&std::fs::read_to_string(p)?),
        None => Ok(HudProfile::default_profile()),
    }
}

fn load_image(path: &Path) -> Result<Image> {
    let (w, h, bytes) = finals_core::platform::decode_image(path)?;
    // Frames are saved as captured, with the game's layout beside them
    // (diagnostics/<run>/layout.json): read them as the live reader did.
    let layout = [path.parent(), path.parent().and_then(|p| p.parent())]
        .into_iter()
        .flatten()
        .find_map(|d| std::fs::read_to_string(d.join("layout.json")).ok())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let raw = std::sync::Arc::new(Image { width: w, height: h, bgra: bytes });
    let img = finals_core::ocr::prepare(&raw, &layout);
    Ok(std::sync::Arc::try_unwrap(img).unwrap_or_else(|a| (*a).clone()))
}

fn ocr_all_regions(ocr: &Ocr, prof: &HudProfile, img: &Image, t: i64) -> Result<Vec<Observation>> {
    let mut out = Vec::new();
    for (name, r) in finals_core::ocr::region_order(prof) {
        let lines = finals_core::ocr::recognize_region(ocr, prof, &name, &r, img)?;
        out.push(Observation { t_ms: t, region: name.clone(), lines });
    }
    Ok(out)
}

fn cmd_ocr(args: &[String]) -> Result<()> {
    let path = PathBuf::from(args.get(2).context("image path required")?);
    let prof = load_profile(args)?;
    let player = arg_value(args, "--player").unwrap_or_default();
    let ocr = Ocr::new()?;
    let img = load_image(&path)?;
    println!("image {}x{}", img.width, img.height);
    let mut det = Detector::new(prof.clone(), &player);
    let t0 = Instant::now();
    let obs = ocr_all_regions(&ocr, &prof, &img, 1_000)?;
    println!("OCR of all regions took {:.0} ms", t0.elapsed().as_secs_f32() * 1000.0);
    let mut sigs = Vec::new();
    for o in &obs {
        println!("\n== region {} ({} lines)", o.region, o.lines.len());
        for l in &o.lines {
            let (x, y, w, h) = l.bbox();
            println!("  [{x:.3},{y:.3} {w:.3}x{h:.3}] {}", l.text);
            if o.region == "sb_rows" {
                println!("      {}", l.words.iter().map(|w| format!("{}@{:.3}", w.text, w.x)).collect::<Vec<_>>().join("  "));
            }
        }
        sigs.extend(det.feed(o));
    }
    // A second identical pass confirms scoreboard reads (they need 2 agreeing reads).
    for o in &obs {
        let mut o2 = o.clone();
        o2.t_ms += 340;
        sigs.extend(det.feed(&o2));
    }
    sigs.extend(det.flush(i64::MAX));
    println!("\n== signals");
    for s in sigs {
        println!("  {}", serde_json::to_string(&s)?);
    }
    Ok(())
}

fn clock(t: i64, t_first: i64) -> String {
    let s = (t - t_first) / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// Detection and game grouping over observations in time order, as the
/// engine runs them (shared by `replay` and `vod`).
struct Analysis {
    det: Detector,
    mgr: SessionManager,
    sessions: Vec<finals_core::session::Session>,
    last_tick: i64,
    t_first: i64,
    started: bool,
    /// The menu's RS-within-division reads, kept outside any session as the engine does.
    menu_rs: Vec<(i64, i32)>,
}

impl Analysis {
    fn new(prof: HudProfile, player: &str) -> Self {
        Self { det: Detector::new(prof, player), mgr: SessionManager::new(player), sessions: Vec::new(), last_tick: 0, t_first: 0, started: false, menu_rs: Vec::new() }
    }

    fn handle(&mut self, s: Signal) {
        if let Signal::MenuRs { t, within } = &s {
            self.menu_rs.push((*t, *within));
        }
        let show_kills = std::env::args().any(|a| a == "--kills");
        let show_rosters = std::env::args().any(|a| a == "--rosters");
        let quiet = std::env::args().any(|a| a == "--quiet");
        if !quiet && (!matches!(s, Signal::InMatch { .. } | Signal::Kill { .. } | Signal::Roster { .. } | Signal::Menu { .. } | Signal::TeamSeeds { .. }) || (show_kills && matches!(s, Signal::Kill { .. })) || (show_rosters && matches!(s, Signal::Roster { .. }))) {
            println!("{}  {}", clock(s.t(), self.t_first), serde_json::to_string(&s).unwrap());
        }
        // The final result tab's team seeds after the report was saved.
        if let Signal::TeamSeeds { t, reads } = &s {
            if self.mgr.session.is_none() && reads.iter().any(|r| !r.solo && r.rs.is_some()) {
                if let Some(last) = self.sessions.last_mut() {
                    if last.ended_ms.is_some_and(|e| *t >= e && t - e < 20 * 60_000) {
                        finals_core::session::apply_seeds(last, reads);
                    }
                }
                return;
            }
        }
        // Post-match screens after the report was saved (as the engine does).
        if matches!(s, Signal::FinalStats { .. } | Signal::FinalBoard { .. } | Signal::RsUpdate { .. } | Signal::TeamCards { .. }) && self.mgr.session.is_none() {
            if let Some(last) = self.sessions.last_mut() {
                let recent = last.ended_ms.is_some_and(|e| s.t() >= e && s.t() - e < 20 * 60_000);
                if recent {
                    match s {
                        Signal::RsUpdate { .. } => finals_core::session::apply_rs_update(last, &s),
                        Signal::TeamCards { cards, .. } => finals_core::team::apply(last, &cards),
                        _ => finals_core::session::apply_final(last, &s),
                    };
                }
            }
            return;
        }
        for a in self.mgr.on_signal(&s) {
            if let finals_core::session::Action::FinalizeRequested(r) = a {
                if let Some(x) = self.mgr.finalize(s.t(), r) {
                    self.sessions.push(x);
                }
            }
        }
    }

    fn feed(&mut self, o: &Observation) {
        if !self.started {
            self.started = true;
            self.t_first = o.t_ms;
        }
        for s in self.det.feed(o) {
            self.handle(s);
        }
        if o.t_ms - self.last_tick > 1000 {
            self.last_tick = o.t_ms;
            for a in self.mgr.tick(o.t_ms) {
                if let finals_core::session::Action::FinalizeRequested(r) = a {
                    for s in self.det.flush(i64::MAX) {
                        let _ = self.mgr.on_signal(&s);
                    }
                    if let Some(x) = self.mgr.finalize(o.t_ms, r) {
                        self.sessions.push(x);
                    }
                }
            }
        }
    }

    fn finish(mut self, last_t: i64) -> Vec<finals_core::session::Session> {
        for s in self.det.flush(i64::MAX) {
            self.handle(s);
        }
        if let Some(x) = self.mgr.finalize(last_t, FinalizeReason::GameClosed) {
            self.sessions.push(x);
        }
        self.sessions
    }
}

fn print_sessions(sessions: &[finals_core::session::Session], t_first: i64) {
    let fmt = |t: i64| clock(t, t_first);
    println!("\n== {} session(s)", sessions.len());
    for s in sessions {
        println!(
            "session {}  mode={:?} map={:?} tournament={} result={:?}  elims={} deaths={} assists={} revives={} cash={:?} calibrated={}",
            s.id, s.mode, s.map, s.tournament, s.result, s.totals.elims, s.totals.deaths, s.totals.assists, s.totals.revives, s.totals.team_cash, s.totals.calibrated
        );
        for m in &s.matches {
            println!(
                "   {:<12} {} -> {}  end={:?}  E{} D{} A{} R{}  (ocr E{} D{}, {} scoreboard reads)",
                m.label,
                fmt(m.started_ms),
                m.ended_ms.map(fmt).unwrap_or_default(),
                m.end_kind,
                m.stats.elims,
                m.stats.deaths,
                m.stats.assists,
                m.stats.revives,
                m.stats.ocr_elims,
                m.stats.ocr_deaths,
                m.stats.scoreboard_reads
            );
            println!("     lobby: {} teams, {} kills seen ({} involving your team), {} roster reads", m.lobby.teams.len(), m.kills.len(), m.kills.iter().filter(|k| k.team_involved).count(), m.roster_reads.len());
            for t in &m.lobby.teams {
                println!("       {:<7} {:?} {:?} cash={:?} kills={} deaths={} wipes={}  players={:?}", t.slot, t.rgb, t.name, t.cash, t.kills, t.deaths, t.wipes, t.players);
            }
            for p in &m.lobby.players {
                println!("       player {:<18} team={:?} confirmed={} aliases={:?}", p.name, p.team, p.confirmed, p.aliases);
            }
            for e in &m.lobby.events {
                println!("       {} {:?} team={:?} player={:?} by={:?} ({})", fmt(e.t_ms), e.kind, e.team, e.player, e.by_team, e.source);
            }
            for k in m.kills.iter().filter(|k| k.team_involved) {
                println!("       {} {}{:?} {} {}{:?}", fmt(k.t_ms), k.killer.clone().unwrap_or_default(), k.killer_team, if k.revive { "revived" } else { ">" }, k.victim.clone().unwrap_or_default(), k.victim_team);
            }
            for e in m.events.iter().filter(|e| matches!(e.kind, finals_core::session::EventKind::Elim | finals_core::session::EventKind::Death)) {
                println!("       mine {} {:?} {:?} team={:?} ({:?})", fmt(e.t_ms), e.kind, e.detail, e.team, e.status);
            }
        }
    }
}

fn cmd_replay(args: &[String]) -> Result<()> {
    let dir = PathBuf::from(args.get(2).context("diagnostics dir required")?);
    let prof = load_profile(args)?;
    let player = arg_value(args, "--player").unwrap_or_default();
    let mut observations: Vec<Observation> = Vec::new();

    if args.iter().any(|a| a == "--reocr") {
        let ocr = Ocr::new()?;
        let mut frames: Vec<PathBuf> = std::fs::read_dir(dir.join("frames"))?.flatten().map(|e| e.path()).collect();
        frames.sort();
        eprintln!("re-OCR of {} frames...", frames.len());
        for f in frames {
            let t: i64 = f.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(0);
            let img = load_image(&f)?;
            observations.extend(ocr_all_regions(&ocr, &prof, &img, t)?);
        }
    } else {
        // --hybrid: the live observations, plus the scoreboard helper crops
        // (sb_*) re-read from the saved frames (they postdate the capture).
        // --ink: the killfeed of the saved frames read again from its team
        // colours (the live reads alternate; older captures had none).
        let hybrid = args.iter().any(|a| a == "--hybrid");
        let ink = args.iter().any(|a| a == "--ink");
        let (from, to) = (arg_value(args, "--from").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0), arg_value(args, "--to").and_then(|v| v.parse::<i64>().ok()).unwrap_or(i64::MAX));
        if hybrid || ink {
            let ocr = Ocr::new()?;
            let mut frames: Vec<PathBuf> = std::fs::read_dir(dir.join("frames"))?.flatten().map(|e| e.path()).collect();
            frames.sort();
            eprintln!("re-OCR of {} frames...", frames.len());
            let kf = prof.def.regions.get("killfeed").cloned();
            for f in frames {
                let t: i64 = f.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(0);
                if t < from || t > to {
                    continue;
                }
                let img = load_image(&f)?;
                if let (true, Some(r)) = (ink, &kf) {
                    let lines = finals_core::ocr::recognize_killfeed_ink(&ocr, &img, r.rect, r.scale)?;
                    observations.push(Observation { t_ms: t, region: "killfeed".into(), lines });
                }
                if !hybrid {
                    continue;
                }
                // The full read places the board (and says whether one is up).
                let mut sb = false;
                for (name, r) in finals_core::ocr::region_order(&prof).into_iter().filter(|(n, _)| n == "full" || n.starts_with("sb_")) {
                    let lines = finals_core::ocr::recognize_region(&ocr, &prof, &name, &r, &img)?;
                    if name == "full" {
                        sb = lines.iter().filter(|l| ["COMBAT", "SUPPORT", "OBJECTIVE"].iter().any(|a| l.text.to_uppercase().contains(a))).count() >= 2;
                        continue;
                    }
                    if sb {
                        observations.push(Observation { t_ms: t, region: name, lines });
                    }
                }
            }
        }
        let f = std::fs::File::open(dir.join("observations.jsonl"))?;
        for line in std::io::BufReader::new(f).lines() {
            if let Ok(o) = serde_json::from_str::<Observation>(&line?) {
                if o.t_ms >= from && o.t_ms <= to {
                    observations.push(o);
                }
            }
        }
    }
    observations.sort_by_key(|o| o.t_ms);
    let mut run = Analysis::new(prof.clone(), &player);
    for o in &observations {
        run.feed(o);
    }
    let t_first = run.t_first;
    let menu_rs = run.menu_rs.clone();
    let mut sessions = run.finish(observations.last().map(|o| o.t_ms).unwrap_or(0));
    // --ranked-json FILE [--coverage coverage.json]: the sessions as saved
    // after the store's menu-reading and ranked cross-check pass.
    if let Some(p) = arg_value(args, "--ranked-json") {
        finals_core::ranked::apply_menu_readings(&mut sessions, &menu_rs);
        let cov: Vec<(i64, i64)> = arg_value(args, "--coverage").and_then(|c| std::fs::read_to_string(c).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        finals_core::ranked::heal(&mut sessions, &cov);
        std::fs::write(p, serde_json::to_string_pretty(&sessions)?)?;
    }
    // --out <dir>: save the re-analysed reports (chunks attached from the
    // recordings folder that holds this diagnostics capture).
    if let Some(out) = arg_value(args, "--out") {
        let out = PathBuf::from(out);
        let rec_root = dir.parent().and_then(|p| p.parent()).map(|p| p.to_path_buf());
        let out_store = finals_core::store::Store::new(&out)?;
        for s in &mut sessions {
            if let Some(root) = &rec_root {
                if let Ok(src) = finals_core::store::Store::new(root) {
                    src.attach_chunks(s);
                    if !std::env::args().any(|a| a == "--no-copy") {
                        for c in &s.chunks {
                            let _ = std::fs::copy(src.chunk_path(&c.file), out_store.chunk_path(&c.file));
                        }
                    }
                }
            }
            out_store.save_session(s)?;
            eprintln!("saved {} ({} chunks) to {}", s.id, s.chunks.len(), out.display());
        }
    }
    print_sessions(&sessions, t_first);
    Ok(())
}

/// Seconds as "90", "1:30" or "1:02:03".
fn parse_secs(v: &str) -> Option<i64> {
    v.split(':').try_fold(0i64, |acc, p| p.trim().parse::<f64>().ok().map(|x| acc * 60 + (x * 1000.0) as i64 / 1000)).map(|s| s * 1000)
}

/// Analyse a video file (a stream VOD, a clip) as if it were being played
/// live: frames at the live reader's pace, each region on its own schedule,
/// faster while the scoreboard is up.
struct Segment {
    observations: Vec<Observation>,
    frames: u64,
    reads: u64,
    ocr_time: Duration,
    last_t: i64,
}

/// Reads `[from, to]` of the video as the live reader would: frames at its
/// pace, each region on its own schedule, faster while the scoreboard is up
/// (judged by a detector of its own). Segments run on their own threads.
#[allow(clippy::too_many_arguments)]
fn read_segment(file: &Path, from: i64, to: i64, base: i64, layout: &finals_core::layout::HudLayout, prof: &HudProfile, player: &str, done: &std::sync::atomic::AtomicI64, show: bool, dur: Option<i64>, started: Instant) -> Result<Segment> {
    finals_core::platform::init_thread_com();
    let mut reader = finals_core::video::VideoReader::open(file)?;
    let ocr = Ocr::new()?;
    let regions = finals_core::ocr::region_order(prof);
    let pace = regions.iter().map(|(_, r)| r.boost_ms.unwrap_or(r.every_ms).min(r.every_ms)).min().unwrap_or(340) as i64;
    let mut boost = Detector::new(prof.clone(), player);
    let mut last_run: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut seg = Segment { observations: Vec::new(), frames: 0, reads: 0, ocr_time: Duration::ZERO, last_t: base + from };
    let mut boost_until = 0i64;
    let mut gate = finals_core::ocr::DeathGate::new();
    let mut prev = from;
    let mut next_note = 60_000i64;
    reader.sample(from, to, pace, &mut |t, img| {
        let t_abs = base + t;
        seg.last_t = t_abs;
        seg.frames += 1;
        let raw = Arc::new(img);
        let frame = finals_core::ocr::prepare(&raw, layout);
        let boosted = boost_until > t_abs;
        for (name, r) in &regions {
            let every = if boosted { r.boost_ms.unwrap_or(r.every_ms) } else { r.every_ms } as i64;
            if t_abs - last_run.get(name).copied().unwrap_or(i64::MIN / 2) < every - 60 {
                continue;
            }
            if !gate.allows(name, t_abs) {
                continue;
            }
            last_run.insert(name.clone(), t_abs);
            let t0 = Instant::now();
            let lines = finals_core::ocr::recognize_region(&ocr, prof, name, r, &frame)?;
            gate.note(prof, name, t_abs, &lines);
            seg.ocr_time += t0.elapsed();
            seg.reads += 1;
            let o = Observation { t_ms: t_abs, region: name.clone(), lines };
            let _ = boost.feed(&o);
            if boost.scoreboard_active(t_abs) {
                boost_until = t_abs + 2_000;
            }
            seg.observations.push(o);
        }
        let total = done.fetch_add(t - prev, Ordering::Relaxed) + (t - prev);
        prev = t;
        if show && started.elapsed().as_millis() as i64 >= next_note {
            next_note += 60_000;
            let speed = total as f64 / 1000.0 / started.elapsed().as_secs_f64().max(0.001);
            eprintln!("  {} of {} read ({speed:.1}x real time)", clock(total, 0), dur.map(|d| clock(d, 0)).unwrap_or_default());
        }
        Ok(true)
    })?;
    Ok(seg)
}

fn cmd_vod(args: &[String]) -> Result<()> {
    let file = PathBuf::from(args.get(2).context("video file required")?);
    let prof = load_profile(args)?;
    let player = arg_value(args, "--player").unwrap_or_default();
    if player.is_empty() {
        eprintln!("warning: no --player: elims and deaths can't be told apart from everyone else's");
    }
    let from = arg_value(args, "--from").and_then(|v| parse_secs(&v)).unwrap_or(0);
    let to = arg_value(args, "--to").and_then(|v| parse_secs(&v)).unwrap_or(i64::MAX);
    // The streamer's HUD isn't known: the game's defaults unless told.
    let mut layout: finals_core::layout::HudLayout = match arg_value(args, "--layout") {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(p)?)?,
        None => Default::default(),
    };
    if let Some(s) = arg_value(args, "--hud-scale").and_then(|v| v.parse().ok()) {
        layout.hud_scale = s;
    }
    let reader = finals_core::video::VideoReader::open(&file)?;
    let (w, h) = reader.size();
    let dur = reader.duration_ms;
    eprintln!("{}: {w}x{h}, {}", file.display(), dur.map(|d| clock(d, 0)).unwrap_or_else(|| "unknown length".into()));
    // Report times: the file's own time, ending when it was last written.
    let modified = std::fs::metadata(&file).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0);
    let base = arg_value(args, "--start").and_then(|v| v.parse::<i64>().ok()).unwrap_or(modified - dur.unwrap_or(0));

    drop(reader);
    // Split into segments read side by side (each has its own reader and
    // recogniser), then run detection over all of it in order.
    let end = to.min(dur.unwrap_or(i64::MAX));
    let threads = arg_value(args, "--threads").and_then(|v| v.parse::<i64>().ok()).unwrap_or_else(|| (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) / 2).clamp(1, 6) as i64);
    let n = if end == i64::MAX { 1 } else { threads.min(((end - from) / 120_000).max(1)) };
    let span = if n == 1 { i64::MAX } else { (end - from) / n + 1 };
    let started = Instant::now();
    let done = std::sync::atomic::AtomicI64::new(0);
    let segments: Vec<Result<Segment>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..n)
            .map(|i| {
                let (a, b) = (from + i * span, if n == 1 { to } else { (from + (i + 1) * span - 1).min(end) });
                let (file, layout, prof, player, done) = (&file, &layout, &prof, player.as_str(), &done);
                sc.spawn(move || read_segment(file, a, b, base, layout, prof, player, done, i == 0, dur, started))
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("a reader thread panicked")))).collect()
    });
    let mut run = Analysis::new(prof.clone(), &player);
    let (mut frames, mut reads, mut ocr_time, mut last_t) = (0u64, 0u64, Duration::ZERO, base);
    // --dump-obs FILE: the OCR reads as observations.jsonl lines, to re-run
    // the detector over them without reading the video again.
    let mut dump = match arg_value(args, "--dump-obs") {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p)?)),
        None => None,
    };
    for seg in segments {
        let seg = seg?;
        for o in &seg.observations {
            if let Some(d) = dump.as_mut() {
                use std::io::Write;
                writeln!(d, "{}", serde_json::to_string(o)?)?;
            }
            run.feed(o);
        }
        frames += seg.frames;
        reads += seg.reads;
        ocr_time += seg.ocr_time;
        last_t = last_t.max(seg.last_t);
    }
    eprintln!("read {} with {n} reader(s)", clock(last_t - base - from, 0));
    let t_first = run.t_first;
    let mut sessions = run.finish(last_t);
    let wall = started.elapsed().as_secs_f64();
    let video_s = (last_t - base - from) as f64 / 1000.0;

    // --out <dir>: save the reports, with the video as their footage.
    if let Some(out) = arg_value(args, "--out") {
        let store = finals_core::store::Store::new(Path::new(&out))?;
        let name = format!("vod_{}", file.file_name().map(|n| n.to_string_lossy().replace(' ', "_")).unwrap_or_else(|| "video.mp4".into()));
        let dest = store.chunk_path(&name);
        if !dest.exists() && std::fs::hard_link(&file, &dest).is_err() && !args.iter().any(|a| a == "--no-copy") {
            eprintln!("copying the video into {}...", dest.display());
            std::fs::copy(&file, &dest)?;
        }
        let chunk = finals_core::session::ChunkRef { file: name, start_ms: base, end_ms: base + dur.unwrap_or(last_t - base) };
        for s in &mut sessions {
            s.chunks = vec![chunk.clone()];
            store.save_session(s)?;
            eprintln!("saved {} to {}", s.id, out);
        }
    }
    print_sessions(&sessions, t_first);
    println!(
        "\n== {:.0} s of video in {:.0} s ({:.1}x real time): {frames} frames, {reads} region reads, {:.1} ms per read",
        video_s,
        wall,
        video_s / wall.max(0.001),
        ocr_time.as_secs_f64() * 1000.0 / reads.max(1) as f64
    );
    Ok(())
}

/// team-backfill <store root> [--session ID] [--dry-run | --write]: the team
/// scorecard of games already played, read from their footage (the TEAM
/// PERFORMANCE tab over several frames, else the scoreboards' sums). Prints
/// what it finds; with --write the team block goes into the report's JSON
/// (nothing else in it changes, the original kept as `<id>.json.bak-team`).
/// Decodes on the CPU at the lowest priority and stops if the game starts.
fn cmd_team_backfill(args: &[String]) -> Result<()> {
    use finals_core::team::{TeamScore, TeamSource};
    let root = args.get(2).context("usage: team-backfill <store root> [--session ID] [--dry-run | --write]")?;
    let write = args.iter().any(|a| a == "--write");
    if write && args.iter().any(|a| a == "--dry-run") {
        anyhow::bail!("--write and --dry-run don't go together");
    }
    let game_name = finals_core::settings::Settings::default().game_process;
    let playing = move || finals_core::game::find_process(&game_name).is_some();
    if playing() {
        anyhow::bail!("the game is running: not reading footage next to it");
    }
    let store = finals_core::store::Store::new(Path::new(root))?;
    let only = arg_value(args, "--session");
    let mut sessions = store.list_sessions();
    sessions.sort_by_key(|s| s.started_ms);
    let show = |t: &TeamScore| {
        println!("    {}", match t.source { TeamSource::Summary => "from the TEAM PERFORMANCE tab", TeamSource::Scoreboard => "from scoreboard" });
        for c in &t.cards {
            let st = |k: &str| c.stats.get(k).map(|v| v.to_string()).unwrap_or_else(|| "-".into());
            let best = c.best.join(",");
            println!(
                "    {:<18}{} tag {:<6} lvl {:<4} career {}/{}/{}  {}/{}/{}/{}/{}/{}/{}/{}  best [{best}]",
                c.name,
                if c.own { " (you)" } else { "      " },
                c.tag.as_deref().unwrap_or("-"),
                c.level.map(|l| l.to_string()).unwrap_or_else(|| "-".into()),
                c.wins.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                c.career_elims.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                c.career_revives.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                st("combat"), st("objective"), st("support"), st("elims"), st("assists"), st("deaths"), st("revives"), st("objectives"),
            );
        }
    };
    for s in sessions.iter().filter(|s| only.as_deref().is_none_or(|o| o == s.id)) {
        println!("{} {} {}", s.id, s.mode.as_deref().unwrap_or("?"), s.map.as_deref().unwrap_or("?"));
        if s.footage_deleted || s.chunks.is_empty() || s.ended_ms.is_none() {
            println!("    no footage");
            continue;
        }
        if s.team.as_ref().is_some_and(|t| t.source == TeamSource::Summary) {
            println!("    already has the team card");
            continue;
        }
        let t0 = Instant::now();
        let read = finals_core::postmatch::read_team(s, &|f| store.chunk_path(f), &|| playing())?;
        let mut done = s.clone();
        done.team = None;
        if !read.as_ref().is_some_and(|cards| finals_core::team::apply(&mut done, cards)) {
            done.team = finals_core::team::from_scoreboards(s);
        }
        eprintln!("    ({:.0} s)", t0.elapsed().as_secs_f32());
        let Some(team) = done.team.as_ref() else {
            println!("    not shown (no TEAM PERFORMANCE frames, no scoreboard rows)");
            continue;
        };
        show(team);
        if write {
            let path = store.sessions_dir().join(format!("{}.json", s.id));
            let raw = std::fs::read_to_string(&path)?;
            let patched = finals_core::team::patch_json(&raw, team)?;
            let bak = path.with_extension("json.bak-team");
            anyhow::ensure!(!bak.exists(), "{} exists already", bak.display());
            std::fs::copy(&path, &bak)?;
            finals_core::store::write_atomic(&path, patched.as_bytes())?;
            println!("    written (original: {})", bak.display());
        }
    }
    Ok(())
}

fn cmd_capture_test(args: &[String]) -> Result<()> {
    let exe = args.get(2).context("process name required")?;
    let secs: u64 = args.get(3).context("seconds required")?.parse()?;
    let out = PathBuf::from(args.get(4).context("out dir required")?);
    let quality = match arg_value(args, "--quality").as_deref() {
        Some("medium") => Quality::Medium,
        Some("high") => Quality::High,
        Some("max") => Quality::Max,
        _ => Quality::Low,
    };
    let engine = match arg_value(args, "--engine").as_deref() {
        Some("hardware") | Some("hw") => CaptureEngine::Hardware,
        _ => CaptureEngine::Standard,
    };
    let chunk_seconds: u32 = arg_value(args, "--chunk").and_then(|s| s.parse().ok()).unwrap_or(30);
    let audio_on = !args.iter().any(|a| a == "--no-audio");
    // --mic mixes in the default microphone, --mic=<device id> a chosen one.
    let mic = args.iter().find_map(|a| if a == "--mic" { Some(String::new()) } else { a.strip_prefix("--mic=").map(str::to_string) }).filter(|_| audio_on);
    // --store <root> records into that store's chunks folder and prunes it.
    let store = arg_value(args, "--store").map(|r| finals_core::store::Store::new(Path::new(&r))).transpose()?;
    let out = store.as_ref().map(|s| s.chunks_dir()).unwrap_or(out);
    std::fs::create_dir_all(&out)?;
    // On Linux a Hyprland window address (`0x...`) can be given instead of a
    // process name, to capture any window (a test window on a hidden workspace).
    #[cfg(target_os = "linux")]
    let by_address = exe.strip_prefix("0x").and_then(|h| u64::from_str_radix(h, 16).ok()).map(|a| (0, game::WindowId(a)));
    #[cfg(not(target_os = "linux"))]
    let by_address = None;
    let (pid, hwnd) = by_address.or_else(|| game::find_game_window(exe)).ok_or_else(|| anyhow!("no window for {exe}"))?;
    println!("capturing {exe} pid={pid} size={:?}", game::window_size(hwnd));

    let (ocr_tx, ocr_rx) = crossbeam_channel::bounded::<OcrFrame>(1);
    let (audio_tx, audio_rx) = crossbeam_channel::bounded(2000);
    let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
    let shared = Arc::new(Shared::new(
        RecordConfig { preset: quality.preset(), audio: audio_on, chunk_seconds, chunks_dir: out.clone(), engine },
        ocr_tx,
        audio_rx,
        ev_tx,
    ));
    shared.want_record.store(true, Ordering::Relaxed);
    println!("engine requested: {engine:?}, quality {quality:?}, chunk {chunk_seconds}s, audio {audio_on}, mic {mic:?}");
    let cpu0 = process_cpu_100ns();
    let wall0 = Instant::now();
    let audio_stop = Arc::new(AtomicBool::new(false));
    // With --no-audio nothing is captured at all (not even the game's stream).
    let audio_thread = audio_on.then(|| audio::spawn(audio_tx, audio_stop.clone(), Arc::new(parking_lot::Mutex::new(mic.clone().map(|device| audio::MicSetup { device, volume: 100 })))));
    let fps = quality.preset().fps;
    let control = finals_core::capture::start(shared.clone(), hwnd, fps)?;

    // OCR a couple of grabs on the side to exercise that path too.
    // --no-ocr only counts the frames, to measure the capture path alone.
    let count_only = args.iter().any(|a| a == "--no-ocr");
    let ocr_thread = std::thread::spawn(move || -> Result<u32> {
        if count_only {
            let mut n = 0;
            while ocr_rx.recv_timeout(Duration::from_secs(3)).is_ok() {
                n += 1;
            }
            return Ok(n);
        }
        let ocr = Ocr::new()?;
        let prof = HudProfile::default_profile();
        let mut n = 0;
        let full = prof.region("full").unwrap().clone();
        while let Ok(f) = ocr_rx.recv_timeout(Duration::from_secs(3)) {
            let t = Instant::now();
            let lines = ocr.recognize(&f.image, full.rect, 1.0, f.image.width, f.image.height)?;
            if n < 2 {
                println!("OCR full frame {}x{}: {} lines in {:.0} ms; first: {:?}", f.image.width, f.image.height, lines.len(), t.elapsed().as_secs_f32() * 1000.0, lines.first().map(|l| &l.text));
            }
            n += 1;
        }
        Ok(n)
    });

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(500));
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                CaptureEvent::ChunkStarted { file, .. } => println!("chunk started {file} [{}]", shared.active_engine.lock()),
                CaptureEvent::ChunkFinished(c) => {
                    println!("chunk finished {} ({:.1}s)", c.file, (c.end_ms - c.start_ms) as f32 / 1000.0);
                    if let Some(p) = shared.last_perf.lock().clone() {
                        println!("  perf {}", p.line());
                    }
                    // --store: index the chunk and prune the rolling buffer the way the engine does.
                    if let Some(store) = &store {
                        let _ = store.add_chunk(c);
                        let removed = store.prune_unreferenced(finals_core::clock::now_ms(), None, 4 * 60_000);
                        println!("  buffer pruned: {removed:?}; {} chunks indexed, {} MB on disk", store.load_chunks().len(), store.footage_bytes() / 1_000_000);
                    }
                }
                CaptureEvent::Error(e) => println!("ERROR {e}"),
                CaptureEvent::Closed => println!("window closed"),
            }
        }
    }
    shared.want_record.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(300));
    control.stop()?;
    audio_stop.store(true, Ordering::Relaxed);
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match ev_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(CaptureEvent::ChunkFinished(c)) => {
                println!("chunk finished {} ({:.1}s)", c.file, (c.end_ms - c.start_ms) as f32 / 1000.0);
                break;
            }
            Ok(CaptureEvent::Error(e)) => println!("ERROR {e}"),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    if let Some(p) = shared.last_perf.lock().clone() {
        println!("  perf (last chunk) {}", p.line());
    }
    let cpu = (process_cpu_100ns() - cpu0) as f64 / 1e7;
    let wall = wall0.elapsed().as_secs_f64();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    println!("process CPU: {cpu:.1} s over {wall:.1} s = {:.2}% of one core ({:.2}% of {cores} cores)", cpu / wall * 100.0, cpu / wall / cores * 100.0);
    println!("frames encoded: {}, dropped: {}", shared.frames_encoded.load(Ordering::Relaxed), shared.frames_dropped.load(Ordering::Relaxed));
    drop(shared);
    match ocr_thread.join() {
        Ok(Ok(n)) => println!("ocr passes: {n}"),
        Ok(Err(e)) => println!("ocr error: {e:#}"),
        Err(_) => println!("ocr thread panicked"),
    }
    Ok(())
}

/// User + kernel CPU time of this process, in 100 ns units.
fn process_cpu_100ns() -> i64 {
    finals_core::platform::process_cpu_100ns()
}

/// A reference (16:9 1080p) frame drawn the way the game would draw it at
/// another size, aspect ratio and HUD layout: menus in the menu box, the HUD
/// regions pinned to their corners of the HUD box. `hud`: 0 a menu screen
/// (no HUD), 1 the scoreboard over play (killfeed and clock), 2 play.
fn warp(src: &Image, prof: &HudProfile, l: &finals_core::layout::HudLayout, w: u32, h: u32, hud_level: u8) -> Image {
    use finals_core::layout::Geometry;
    let g = Geometry::new(&finals_core::layout::for_frame(*l, w, h), w, h);
    let hud: Vec<([f32; 4], [f32; 2])> = ["killfeed", "top", "chat", "center"]
        .iter()
        // Over a scoreboard the reference's HUD corners hold board headers
        // too: drawn as the menu only.
        .filter(|_| hud_level >= 2)
        .filter_map(|n| Some((prof.region(n)?.rect, finals_core::ocr::hud_anchor(n)?)))
        .collect();
    let inside = |q: [f32; 2], r: &[f32; 4]| q[0] >= r[0] && q[0] < r[0] + r[2] && q[1] >= r[1] && q[1] < r[1] + r[3];
    let (sw, sh) = (src.width as f32, src.height as f32);
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let f = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
            let p = hud.iter().find_map(|(r, a)| Some(g.unpoint(f, Some(*a))).filter(|q| inside(*q, r))).or_else(|| {
                let q = g.unpoint(f, None);
                // The reference's HUD isn't at its menu place here.
                // Over a scoreboard the board shows there (the reference's
                // killfeed covered it; its copy stays).
                (hud_level < 2 || g.hud_matches_ui() || !hud.iter().any(|(r, _)| inside(q, r))).then_some(q)
            });
            let o = ((y * w + x) * 4) as usize;
            out[o + 3] = 255;
            let Some(q) = p.filter(|q| (0.0..1.0).contains(&q[0]) && (0.0..1.0).contains(&q[1])) else { continue };
            let (px, py) = (q[0] * sw - 0.5, q[1] * sh - 0.5);
            let (xa, ya) = (px.floor().max(0.0), py.floor().max(0.0));
            let (fx, fy) = ((px - xa).clamp(0.0, 1.0), (py - ya).clamp(0.0, 1.0));
            let (xa, ya) = (xa as u32, ya as u32);
            let (xb, yb) = ((xa + 1).min(src.width - 1), (ya + 1).min(src.height - 1));
            for c in 0..3 {
                let at = |x: u32, y: u32| src.bgra[((y * src.width + x) * 4) as usize + c] as f32;
                let v = (at(xa, ya) * (1.0 - fx) + at(xb, ya) * fx) * (1.0 - fy) + (at(xa, yb) * (1.0 - fx) + at(xb, yb) * fx) * fy;
                out[o + c] = v.round() as u8;
            }
        }
    }
    Image { width: w, height: h, bgra: out }
}

/// Words per region, for comparing reads.
fn region_words(obs: &[Observation]) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut m = std::collections::BTreeMap::new();
    for o in obs {
        let v: &mut Vec<String> = m.entry(o.region.clone()).or_default();
        v.extend(o.lines.iter().flat_map(|l| l.words.iter().map(|w| finals_core::text::norm_alnum(&w.text))).filter(|w| w.len() >= 2));
    }
    m
}

/// `layouts <frames_dir|diag_dir>... [--n N]`: real frames re-drawn at other
/// resolutions, aspect ratios and HUD layouts, read back, and compared with
/// the read of the frame itself (share of its words found, per region).
fn cmd_layouts(args: &[String]) -> Result<()> {
    use finals_core::layout::HudLayout;
    let prof = load_profile(args)?;
    let n: usize = arg_value(args, "--n").and_then(|v| v.parse().ok()).unwrap_or(30);
    let mut frames: Vec<PathBuf> = Vec::new();
    for d in args[2..].iter().take_while(|a| !a.starts_with("--")) {
        let d = PathBuf::from(d);
        let d = if d.join("frames").is_dir() { d.join("frames") } else { d };
        let mut v: Vec<PathBuf> = std::fs::read_dir(&d)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "jpg")).collect();
        v.sort();
        let step = (v.len() as f32 / n as f32).max(1.0);
        frames.extend((0..n).map(|i| (i as f32 * step) as usize).filter(|&i| i < v.len()).map(|i| v[i].clone()));
    }
    let r169 = 16.0 / 9.0;
    let variants: Vec<(&str, HudLayout, u32, u32)> = vec![
        ("1440p 16:9", HudLayout::default(), 2560, 1440),
        ("4K 16:9", HudLayout::default(), 3840, 2160),
        ("720p 16:9", HudLayout::default(), 1280, 720),
        ("21:9 HUD fill", HudLayout::default(), 3440, 1440),
        ("21:9 HUD 16:9", HudLayout { hud_aspect: Some(r169), ..Default::default() }, 3440, 1440),
        ("21:9 1080p fill", HudLayout::default(), 2560, 1080),
        ("32:9 HUD fill", HudLayout::default(), 5120, 1440),
        ("16:10 fill", HudLayout::default(), 1920, 1200),
        ("4:3 native", HudLayout::default(), 1440, 1080),
        ("4:3 stretched", HudLayout { render_aspect: Some(4.0 / 3.0), ..Default::default() }, 1920, 1080),
        ("HUD scale 80%", HudLayout { hud_scale: 0.8, ..Default::default() }, 1920, 1080),
        ("HUD scale 120%", HudLayout { hud_scale: 1.2, ..Default::default() }, 1920, 1080),
        ("21:9 fill 90%", HudLayout { hud_scale: 0.9, ..Default::default() }, 3440, 1440),
    ];
    let ocr = Ocr::new()?;
    let regions = ["killfeed", "top", "center", "chat", "full", "sb_rows", "sb_rs"];
    // [variant][region] = (found, total)
    let mut score = vec![vec![(0usize, 0usize); regions.len()]; variants.len()];
    let mut counts = [0usize; 3];
    for (fi, f) in frames.iter().enumerate() {
        let src = load_image(f)?;
        if (src.width, src.height) != (1920, 1080) {
            continue;
        }
        // Two reads each: the killfeed alternates between its two readings.
        let read2 = |img: Image, l: &HudLayout| -> Result<[std::collections::BTreeMap<String, Vec<String>>; 2]> {
            let raw = std::sync::Arc::new(img);
            let frame = finals_core::ocr::prepare(&raw, l);
            Ok([region_words(&ocr_all_regions(&ocr, &prof, &frame, 0)?), region_words(&ocr_all_regions(&ocr, &prof, &frame, 0)?)])
        };
        let own = read2(src.clone(), &HudLayout::default())?;
        let board = own[0].get("full").is_some_and(|w| w.iter().filter(|x| ["COMBAT", "SUPPORT", "OBJECTIVE"].contains(&x.as_str())).count() >= 2);
        // In play: the match clock shows.
        let playing = own[0].get("top").is_some_and(|w| w.iter().any(|x| (3..=4).contains(&x.len()) && x.chars().all(|c| c.is_ascii_digit())));
        let hud_level = if board { 1 } else if playing { 2 } else { 0 };
        counts[hud_level as usize] += 1;
        let mut baselines: std::collections::HashMap<u32, [std::collections::BTreeMap<String, Vec<String>>; 2]> = std::collections::HashMap::new();
        for (vi, (_, l, w, h)) in variants.iter().enumerate() {
            // Against a plain 16:9 frame of the same height (as soft as this
            // one): what's left is the layout, not the resolution. "vs 1080p"
            // rows compare with the frame itself.
            // (the height the 16:9 layout is drawn at: 16:10 and 4:3 draw it
            // smaller than the screen).
            let drawn = (*h as f32 * ((*w as f32 / *h as f32) / (16.0 / 9.0)).min(1.0)).round() as u32 / 2 * 2;
            // --hud-sized: HUD scale rows against the HUD's drawn size (their
            // HUD columns only mean anything then).
            let scaled = args.iter().any(|a| a == "--hud-sized") && variants[vi].0.contains("scale");
            let bh = if scaled { (drawn as f32 * l.hud_scale).round() as u32 / 2 * 2 } else if variants[vi].0.ends_with("16:9") || variants[vi].0.contains("stretched") || variants[vi].0.contains("scale") { 1080 } else { drawn };
            if !baselines.contains_key(&bh) {
                let b = if bh == 1080 { own.clone() } else { read2(warp(&src, &prof, &HudLayout::default(), bh * 16 / 9, bh, hud_level), &HudLayout::default())? };
                baselines.insert(bh, b);
            }
            let base = baselines[&bh].clone();
            let img = warp(&src, &prof, l, *w, *h, hud_level);
            if let Some(d) = arg_value(args, "--dump") {
                let _ = img.save_bmp(&PathBuf::from(d).join(format!("{fi}_{}.bmp", variants[vi].0.replace([' ', ':', '%'], "_"))));
            }
            let got = read2(img, l)?;
            if args.iter().any(|a| a == "--words") {
                for r in ["sb_rows"] {
                    println!("{} {r}
  want {:?}
  got  {:?}", variants[vi].0, base[0].get(r), got[0].get(r));
                }
            }
            for (ri, r) in regions.iter().enumerate().filter(|(_, r)| match **r {
                // Only where the game shows them: the scoreboard regions over a
                // board, the HUD in play.
                "full" => true,
                "killfeed" | "top" | "center" | "chat" => hud_level >= 2,
                _ => board,
            }).flat_map(|x| [(x, 0), (x, 1)]).map(|((ri, r), k)| ((ri, k), r)) {
                let (ri, k) = ri;
                let want = base[k].get(*r).cloned().unwrap_or_default();
                let mut have = got[k].get(*r).cloned().unwrap_or_default();
                let mut found = 0;
                for x in &want {
                    if let Some(i) = have.iter().position(|y| y == x) {
                        have.swap_remove(i);
                        found += 1;
                    }
                }
                if found < want.len() && arg_value(args, "--miss").is_some_and(|m| variants[vi].0 == m) {
                    println!("{fi} {} k{k} {r}: lost {}/{}: left {:?}", f.display(), want.len() - found, want.len(), have);
                }
                score[vi][ri].0 += found;
                score[vi][ri].1 += want.len();
            }
        }
        eprint!("\r{}/{} frames", fi + 1, frames.len());
    }
    eprintln!();
    println!("frames: {} menu, {} scoreboard, {} play", counts[0], counts[1], counts[2]);
    print!("{:<18}", "layout");
    for r in regions {
        print!("{r:>10}");
    }
    println!("{:>10}", "all");
    for (vi, (name, ..)) in variants.iter().enumerate() {
        print!("{name:<18}");
        for (f, t) in &score[vi] {
            if *t == 0 { print!("{:>10}", "-") } else { print!("{:>9.1}%", 100.0 * *f as f32 / *t as f32) }
        }
        let (f, t) = score[vi].iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        println!("{:>9.1}%", 100.0 * f as f32 / t.max(1) as f32);
    }
    Ok(())
}

fn cmd_health(args: &[String]) -> Result<()> {
    let target = PathBuf::from(args.get(2).context("usage: health <chunks_dir|file.mp4> [--json] [--picture]")?);
    let reports = finals_core::health::check_path(&target)?;
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        println!("{}", finals_core::health::format_table(&reports));
    }
    // --picture: decode a few frames of each file and look at them (the
    // check run on the first Hardware chunk of each run).
    if args.iter().any(|a| a == "--picture") {
        let files: Vec<PathBuf> = if target.is_dir() {
            let mut v: Vec<PathBuf> = std::fs::read_dir(&target)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4"))).collect();
            v.sort();
            v
        } else {
            vec![target.clone()]
        };
        for f in files {
            let t0 = Instant::now();
            let r = finals_core::health::check_picture(&f);
            println!("picture {:<36} {} ({} ms)", f.file_name().unwrap_or_default().to_string_lossy(), r.err().unwrap_or_else(|| "ok".into()), t0.elapsed().as_millis());
            println!("        {}", finals_core::mp4info::inspect(&f).summary());
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    finals_core::logging::init(None);
    finals_core::platform::init_thread_com();
    let args: Vec<String> = std::env::args().collect();
    fn cmd_align(args: &[String]) -> anyhow::Result<()> {
        // hud-replay align <session.json> <chunks_dir> [out.json]
        let (Some(src), Some(dir)) = (args.get(2), args.get(3)) else { anyhow::bail!("usage: align <session.json> <chunks_dir> [out.json]") };
        let mut s: finals_core::session::Session = serde_json::from_str(&std::fs::read_to_string(src)?)?;
        let before: Vec<i64> = s.matches.iter().flat_map(|m| m.events.iter().filter(|e| e.kind == finals_core::session::EventKind::Death).map(|e| e.t_ms)).collect();
        let t = std::time::Instant::now();
        let n = finals_core::align::align_deaths(&mut s, |f| std::path::Path::new(dir).join(f), &|| false)?;
        let after: Vec<i64> = s.matches.iter().flat_map(|m| m.events.iter().filter(|e| e.kind == finals_core::session::EventKind::Death).map(|e| e.t_ms)).collect();
        for (a, b) in before.iter().zip(&after) {
            println!("{:8.1} -> {:8.1}  ({:+.1}s)", (a - s.started_ms) as f64 / 1000.0, (b - s.started_ms) as f64 / 1000.0, (b - a) as f64 / 1000.0);
        }
        println!("{n} moved in {:.1}s", t.elapsed().as_secs_f32());
        if let Some(out) = args.get(4) {
            std::fs::write(out, serde_json::to_string_pretty(&s)?)?;
        }
        Ok(())
    }
    match args.get(1).map(|s| s.as_str()) {
        Some("ocr") => cmd_ocr(&args),
        Some("replay") => cmd_replay(&args),
        Some("vod") => cmd_vod(&args),
        Some("team-backfill") => cmd_team_backfill(&args),
        Some("capture-test") => cmd_capture_test(&args),
        Some("health") => cmd_health(&args),
        Some("align") => cmd_align(&args),
        Some("kfbench") => {
            // hud-replay kfbench <frames dir> [--every N]: the killfeed read as
            // the app reads it vs from its team-coloured ink, frame by frame.
            let dir = PathBuf::from(args.get(2).context("frames dir required")?);
            let every: usize = arg_value(&args, "--every").and_then(|v| v.parse().ok()).unwrap_or(1);
            let prof = load_profile(&args)?;
            let ocr = Ocr::new()?;
            let r = prof.def.regions.get("killfeed").context("no killfeed region")?.clone();
            let mut files: Vec<_> = std::fs::read_dir(&dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            files.sort();
            let (mut na, mut nb, mut nf) = (0usize, 0usize, 0usize);
            let (mut only_a, mut only_b) = (0usize, 0usize);
            let (mut ta, mut tb) = (0f32, 0f32);
            for p in files.iter().step_by(every) {
                let img = load_image(p)?;
                let t = Instant::now();
                let a = ocr.recognize(&img.crop_scaled(r.rect, r.scale), r.rect, r.scale, img.width, img.height)?;
                ta += t.elapsed().as_secs_f32();
                let t = Instant::now();
                let b = finals_core::ocr::recognize_killfeed_ink(&ocr, &img, r.rect, r.scale)?;
                tb += t.elapsed().as_secs_f32();
                let (ra, rb) = (finals_core::detector::killfeed_rows(&a), finals_core::detector::killfeed_rows(&b));
                nf += 1;
                na += ra.len();
                nb += rb.len();
                let has = |rs: &[(String, String)], r: &(String, String)| rs.iter().any(|x| finals_core::text::name_similarity(&x.0, &r.0) >= 0.6 && finals_core::text::name_similarity(&x.1, &r.1) >= 0.6);
                only_a += ra.iter().filter(|r| !has(&rb, r)).count();
                only_b += rb.iter().filter(|r| !has(&ra, r)).count();
                if args.iter().any(|a| a == "--raw") {
                    for (tag, ls) in [("app", &a), ("ink", &b)] {
                        for l in ls.iter() {
                            println!("   {tag} raw: {}", l.words.iter().map(|w| format!("{}@{:.3}{}", w.text, w.x, if w.rgb.is_some() { "c" } else { "" })).collect::<Vec<_>>().join("  "));
                        }
                    }
                }
                if ra != rb {
                    println!("{}", p.file_name().unwrap().to_string_lossy());
                    println!("   app: {:?}", ra);
                    println!("   ink: {:?}", rb);
                }
            }
            println!("only app {only_a}, only ink {only_b}");
            println!("{nf} frames: app {na} rows ({:.1} ms/frame), ink {nb} rows ({:.1} ms/frame)", ta * 1000.0 / nf as f32, tb * 1000.0 / nf as f32);
            Ok(())
        }
        Some("postmatch") => {
            // hud-replay postmatch <root> <session id>: the post-match footage
            // work (alignment, map art, results screens) on a saved report.
            let (Some(root), Some(id)) = (args.get(2), args.get(3)) else { anyhow::bail!("usage: postmatch <root> <session id>") };
            let store = finals_core::store::Store::new(std::path::Path::new(root))?;
            let t = std::time::Instant::now();
            let r = finals_core::postmatch::run(&store, id, &|| false)?;
            let s = store.load_session(id)?;
            println!("{} in {:.0}s; aligned {} art {} results {}", if r.is_some() { "changed" } else { "unchanged" }, t.elapsed().as_secs_f32(), s.aligned, s.art, s.results);
            if let Some(r) = &s.ranked {
                println!("ranked: placement {:?} base {:?} perf {:?} RS {:?} -> {:?} total {:?} check {:?}", r.placement, r.base, r.perf_bonus, r.rs_start, r.rs_after, r.total, r.check);
            }
            Ok(())
        }
        Some("rebuild") => {
            // hud-replay rebuild <session.json> [out.json]: re-run the lobby and
            // tally passes on a saved session (after detection rule changes).
            let Some(src) = args.get(2) else { anyhow::bail!("usage: rebuild <session.json> [out.json]") };
            let mut s: finals_core::session::Session = serde_json::from_str(&std::fs::read_to_string(src)?)?;
            s.recompute();
            for m in &s.matches {
                for k in m.kills.iter().filter(|k| k.revive && !k.duplicate) {
                    println!("{:7.1}  {} revived {}", (k.t_ms - m.started_ms) as f64 / 1000.0, k.killer.as_deref().unwrap_or("?"), k.victim.as_deref().unwrap_or("?"));
                }
            }
            println!("revives: {}", s.totals.revives);
            if let Some(out) = args.get(3) {
                std::fs::write(out, serde_json::to_string_pretty(&s)?)?;
            }
            Ok(())
        }
        Some("perf") => {
            // hud-replay perf <frame.jpg>...: read the game's performance
            // overlay the way the overhead test does (crop, 4x, parse).
            let prof = load_profile(&args)?;
            let ocr = Ocr::new()?;
            for p in args.iter().skip(2).filter(|a| !a.starts_with("--")) {
                let img = load_image(std::path::Path::new(p))?;
                let [x0, y0, x1, y1] = finals_core::capture::PERF_STRIP;
                let crop = img.crop_scaled([x0, y0, x1 - x0, y1 - y0], 1.0);
                let r = finals_core::hud::RegionDef { rect: [0.0, 0.0, 1.0, 1.0], scale: 4.0, every_ms: 1000, boost_ms: None };
                let lines = finals_core::ocr::recognize_region(&ocr, &prof, "perf", &r, &crop)?;
                if args.iter().any(|a| a == "--raw") {
                    let mut w: Vec<_> = lines.iter().flat_map(|l| l.words.iter()).collect();
                    w.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
                    println!("  {}", w.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" | "));
                }
                println!("{p}: {:?}", finals_core::overhead::parse_overlay(&lines));
            }
            Ok(())
        }
        Some("upgrade") => {
            // hud-replay upgrade <recordings_root>: the startup self-healing
            // pass (rebuild old reports, fold results-screen echoes).
            let Some(root) = args.get(2) else { anyhow::bail!("usage: upgrade <recordings_root>") };
            let store = finals_core::store::Store::new(std::path::Path::new(root))?;
            for id in store.upgrade_sessions() {
                println!("rebuilt {id}");
            }
            for id in store.heal_ranked() {
                println!("ranked healed {id}");
            }
            Ok(())
        }
        Some("post") => {
            // hud-replay post <recordings_root> <session_id> [--force]
            let (Some(root), Some(id)) = (args.get(2), args.get(3)) else { anyhow::bail!("usage: post <recordings_root> <session_id> [--force]") };
            let store = finals_core::store::Store::new(std::path::Path::new(root))?;
            if args.iter().any(|a| a == "--force") {
                let mut s = store.load_session(id)?;
                s.art = 0;
                store.save_session(&s)?;
            }
            let t = std::time::Instant::now();
            let r = finals_core::postmatch::run(&store, id, &|| false)?;
            println!("done in {:.1}s, times changed: {}", t.elapsed().as_secs_f32(), r.is_some());
            println!("{:#?}", store.map_art());
            Ok(())
        }
        Some("layouts") => cmd_layouts(&args),
        // results <root> <id>: the results screens read from the footage
        // (printed, not saved).
        Some("results") => {
            let (root, id) = (args.get(2).context("root")?, args.get(3).context("id")?);
            let store = finals_core::store::Store::new(std::path::Path::new(root))?;
            let s = store.load_session(id)?;
            let t = std::time::Instant::now();
            let sigs = finals_core::postmatch::read_results(&s, &|f: &str| store.chunk_path(f), &|| false)?;
            for g in sigs {
                println!("{}", serde_json::to_string(&g)?);
            }
            eprintln!("{:.1}s", t.elapsed().as_secs_f32());
            Ok(())
        }
        // export <root> <id> [out.mp4]: the game's chunks merged into one file.
        Some("export") => {
            let (root, id) = (args.get(2).context("root")?, args.get(3).context("id")?);
            let store = finals_core::store::Store::new(std::path::Path::new(root))?;
            let s = store.load_session(id)?;
            let chunks: Vec<PathBuf> = s.chunks.iter().map(|c| store.chunk_path(&c.file)).filter(|p| p.exists()).collect();
            let out = args.get(4).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(finals_core::export::export_name(&s)));
            let t = std::time::Instant::now();
            let mut last = -1i32;
            finals_core::export::merge_chunks(&chunks, &out, &mut |p| {
                let pc = (p * 100.0) as i32;
                if pc / 10 != last / 10 {
                    eprint!("{pc}% ");
                    last = pc;
                }
            }, &|| false)?;
            eprintln!();
            println!("{} chunks -> {} in {:.1}s", chunks.len(), out.display(), t.elapsed().as_secs_f32());
            Ok(())
        }
        _ => {
            eprintln!("usage: hud-replay ocr <image> [--player NAME] | replay <diag_dir> [--player NAME] [--reocr] | vod <video> --player NAME [--from T] [--to T] [--hud-scale X] [--out DIR] | capture-test <exe> <secs> <out_dir> [--engine standard|hardware] | health <chunks_dir|file> | layouts <frames_dir>... [--n N] [--hud-sized] | results <root> <id> | export <root> <id> [out.mp4]");
            Ok(())
        }
    }
}

