//! Orchestrator: watches for the game, runs capture/audio/OCR, feeds the
//! detector and session manager, saves reports and enforces retention.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::Mutex;
use serde::Serialize;

use crate::audio::{self, AudioPacket};
use crate::capture::{CaptureEvent, CaptureHandle, OcrFrame, RecordConfig, Shared};
use crate::clock;
use crate::detector::Detector;
use crate::diagnostics::{self, Diagnostics};
use crate::game;
use crate::hud::HudProfile;
use crate::ocr::Ocr;
use crate::session::{Action, EventKind, FinalizeReason, Phase, SessionManager, Stats};
use crate::settings::{Settings, config_dir};
use crate::store::Store;
use crate::types::{Observation, Signal, Source};

#[derive(Debug, Clone, Serialize, Default)]
pub struct LiveMatch {
    pub label: String,
    pub stats: Stats,
    pub ended: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LiveSession {
    pub id: String,
    pub started_ms: i64,
    pub mode: Option<String>,
    pub tournament: bool,
    pub matches: Vec<LiveMatch>,
    pub totals: Stats,
    pub recent: Vec<(i64, String, Option<String>)>,
    /// Your team's seed in the tournament, once read.
    pub seed: Option<u32>,
    /// Every team's seed and RS read so far.
    pub team_seeds: Vec<crate::seeds::TeamSeed>,
    /// PORT: base RS change by final placement from the pre-game screen (index
    /// 0 = 1st), before any performance bonus.
    pub rs_table: Vec<Option<i32>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub game_running: bool,
    pub capturing: bool,
    pub recording: bool,
    pub phase: Phase,
    pub live: Option<LiveSession>,
    pub errors: Vec<String>,
    pub footage_gb: f32,
    pub cap_gb: f32,
    pub frames_encoded: u64,
    pub ocr_ms: f32,
    pub ocr_ok: bool,
    pub player_name_missing: bool,
    pub diagnostics: bool,
    /// The overhead test's progress, while one runs.
    pub overhead_test: Option<String>,
    /// A game is in progress, but its mode isn't recorded (settings).
    pub skipped_mode: Option<String>,
    pub last_frame_age_ms: i64,
    pub profile_warning: Option<String>,
    /// Capture/encode cost of the current (or last) chunk.
    pub perf: Option<crate::capture::PerfSummary>,
    /// Engine chosen in settings ("standard" / "hardware").
    pub engine_setting: crate::settings::CaptureEngine,
    /// True when the Hardware engine is selected but fell back to Standard.
    pub engine_fallback: bool,
}

pub enum Command {
    SettingsChanged(Settings),
    FinishSession,
    Bookmark,
    /// Save the last seconds as a clip (`finals-replay --clip`), pressed at
    /// `press_ms`. The answer says whether the app took it: only while a match
    /// is being recorded.
    #[cfg(target_os = "linux")]
    Clip { press_ms: i64, reply: Sender<Result<(), String>> },
    /// Measure what each part of the app costs the game (~11 minutes).
    OverheadTest,
    Shutdown,
}

pub enum EngineEvent {
    Status(Status),
    SessionSaved(String),
    /// Post-match work changed a saved report (event times).
    SessionUpdated(String),
    GameDetected,
    /// THE FINALS has exited (its last game is already finalised).
    GameClosed,
    /// The list of clips changed (one was saved).
    ClipsChanged,
    /// A ranked game's report is final and waits in the Discord ledger: the
    /// window draws its picture and posts it.
    DiscordPending,
}

#[derive(Clone)]
pub struct EngineHandle {
    pub tx: Sender<Command>,
    pub status: Arc<Mutex<Option<Status>>>,
}

struct CaptureRun {
    control: Option<CaptureHandle>,
    audio_stop: Arc<AtomicBool>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
}

impl CaptureRun {
    fn stop(mut self) {
        if let Some(c) = self.control.take() {
            let _ = c.stop();
        }
        self.audio_stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
    }
}

pub fn start(settings: Settings, on_event: Arc<dyn Fn(EngineEvent) + Send + Sync>) -> EngineHandle {
    let (tx, rx) = unbounded::<Command>();
    let status = Arc::new(Mutex::new(None));
    let st2 = status.clone();
    std::thread::Builder::new()
        .name("engine".into())
        .spawn(move || {
            let mut e = Engine::new(settings, on_event, st2);
            e.run(rx);
        })
        .expect("spawn engine");
    EngineHandle { tx, status }
}

struct Engine {
    /// A running overhead test.
    overhead: Option<crate::overhead::OverheadTest>,
    /// Asked for; starts once the game is captured.
    overhead_pending: bool,
    /// Where the stage timeline goes, and the last stage written to it.
    overhead_log: Option<std::path::PathBuf>,
    overhead_last: u8,
    settings: Settings,
    on_event: Arc<dyn Fn(EngineEvent) + Send + Sync>,
    status_out: Arc<Mutex<Option<Status>>>,
    store: Store,
    detector: Detector,
    manager: SessionManager,
    shared: Arc<Shared>,
    cap_events: Receiver<CaptureEvent>,
    audio_tx: Sender<AudioPacket>,
    /// The microphone the audio thread mixes in (see `Settings::mic_choice`).
    mic: audio::MicChoice,
    obs_rx: Receiver<(Observation, f32)>,
    boost_until: Arc<AtomicI64>,
    diag: Arc<Mutex<Option<Diagnostics>>>,
    diag_enabled: Arc<AtomicBool>,
    ocr_ok: Arc<AtomicBool>,
    run: Option<CaptureRun>,
    game_running: bool,
    last_game_check: Instant,
    capture_retry_at: Instant,
    recent_saved: VecDeque<(String, i64)>,
    errors: VecDeque<String>,
    ocr_ms: f32,
    last_autosave: Instant,
    last_status: Instant,
    profile_warning: Option<String>,
    frames_total: Arc<AtomicU64>,
    /// Final-tab team seed reads made after the report was saved, and when
    /// they were last put on it.
    late_seeds: Vec<crate::seeds::SeedRead>,
    late_seeds_at: i64,
    /// Reports waiting for post-match work, done one at a time while no game
    /// is in progress.
    post_queue: VecDeque<String>,
    post_busy: Arc<AtomicBool>,
    post_stop: Arc<AtomicBool>,
    post_rx: Receiver<(String, PostOutcome)>,
    post_tx: Sender<(String, PostOutcome)>,
    last_post_check: Instant,
    post_attempts: std::collections::HashMap<String, u32>,
    /// Ranked games to post to Discord once their report is final.
    discord_wait: Vec<DiscordWait>,
    last_discord_check: Instant,
    /// Chunks started so far (a clip can reach the one still being written),
    /// and where a clip's thread reports back.
    #[cfg(target_os = "linux")]
    clips: ClipState,
}

#[cfg(target_os = "linux")]
struct ClipState {
    started: crate::clips::Started,
    tx: Sender<crate::clips::Done>,
    rx: Receiver<crate::clips::Done>,
}

/// A ranked game whose picture goes to Discord once its report stops
/// changing: after its post-match work (`done_at`), a settling pause for the
/// results screens and menu RS reading that complete the RS, and the RS being
/// known (or a limit passing).
struct DiscordWait {
    id: String,
    done_at: Option<Instant>,
}

/// Quiet time after post-match work before a game is posted.
const DISCORD_SETTLE: Duration = Duration::from_secs(5);
/// Post anyway this long after post-match work, RS read or not.
const DISCORD_GIVE_UP: Duration = Duration::from_secs(5 * 60);

enum PostOutcome {
    Updated,
    Unchanged,
    /// Interrupted (a game started) or footage not ready: try again later.
    Retry,
}

impl Engine {
    fn new(settings: Settings, on_event: Arc<dyn Fn(EngineEvent) + Send + Sync>, status_out: Arc<Mutex<Option<Status>>>) -> Self {
        let store = Store::new(&settings.recordings_dir).unwrap_or_else(|e| {
            log::error!("recordings dir unusable ({e:#}); falling back to config dir");
            Store::new(&config_dir().join("recordings")).expect("fallback store")
        });
        let (profile, profile_warning) = HudProfile::load_or_default(&config_dir());
        let detector = Detector::new(profile.clone(), &settings.player_name);
        let manager = SessionManager::new(&settings.player_name);

        let (ocr_tx, ocr_rx) = bounded::<OcrFrame>(1);
        let (audio_tx, audio_rx) = bounded::<AudioPacket>(2_000);
        let (ev_tx, ev_rx) = unbounded::<CaptureEvent>();
        let shared = Arc::new(Shared::new(
            RecordConfig {
                preset: settings.quality.preset(),
                audio: settings.record_audio,
                chunk_seconds: settings.chunk_seconds,
                chunks_dir: store.chunks_dir(),
                engine: settings.capture_engine,
            },
            ocr_tx,
            audio_rx,
            ev_tx,
        ));

        let (obs_tx, obs_rx) = unbounded::<(Observation, f32)>();
        let boost_until = Arc::new(AtomicI64::new(0));
        let diag_enabled = Arc::new(AtomicBool::new(settings.diagnostics));
        let diag = Arc::new(Mutex::new(None::<Diagnostics>));
        let ocr_ok = Arc::new(AtomicBool::new(true));
        let (post_tx, post_rx) = unbounded::<(String, PostOutcome)>();
        spawn_ocr_thread(profile, ocr_rx, obs_tx, boost_until.clone(), diag.clone(), diag_enabled.clone(), shared.clone(), ocr_ok.clone());

        let mic = Arc::new(Mutex::new(settings.mic_choice()));
        let mut e = Self {
            settings,
            on_event,
            status_out,
            store,
            detector,
            manager,
            shared,
            cap_events: ev_rx,
            audio_tx,
            mic,
            obs_rx,
            boost_until,
            diag,
            diag_enabled,
            ocr_ok,
            run: None,
            game_running: false,
            last_game_check: Instant::now() - Duration::from_secs(10),
            capture_retry_at: Instant::now(),
            recent_saved: VecDeque::new(),
            errors: VecDeque::new(),
            ocr_ms: 0.0,
            overhead: None,
            overhead_pending: false,
            overhead_log: None,
            overhead_last: 0,
            last_autosave: Instant::now(),
            last_status: Instant::now() - Duration::from_secs(10),
            profile_warning,
            frames_total: Arc::new(AtomicU64::new(0)),
            late_seeds: Vec::new(),
            late_seeds_at: i64::MIN / 2,
            post_queue: VecDeque::new(),
            post_busy: Arc::new(AtomicBool::new(false)),
            post_stop: Arc::new(AtomicBool::new(false)),
            post_rx,
            post_tx,
            last_post_check: Instant::now(),
            post_attempts: Default::default(),
            discord_wait: Vec::new(),
            last_discord_check: Instant::now(),
            #[cfg(target_os = "linux")]
            clips: {
                let (tx, rx) = unbounded();
                ClipState { started: Default::default(), tx, rx }
            },
        };
        #[cfg(target_os = "linux")]
        crate::clips::remove_partials(&e.store.root);
        // Older reports that never had it, or whose map still has no art
        // (newest first).
        let mut pending: Vec<_> = e.store.list_sessions().into_iter().filter(|s| crate::postmatch::wants_work(&e.store, s)).map(|s| (s.started_ms, s.id)).collect();
        pending.sort();
        e.post_queue.extend(pending.into_iter().rev().map(|(_, id)| id));
        e.recover_interrupted_sessions();
        #[cfg(target_os = "linux")]
        for m in crate::gst::missing_elements() {
            e.err(m);
        }
        // Rebuild reports saved by older logic, fold results-screen echoes.
        for id in e.store.upgrade_sessions() {
            log::info!("report {id} rebuilt with the current logic");
        }
        // Re-check ranked games with the current cross-checks.
        e.heal_ranked_notify();
        e
    }

    /// Re-check ranked games and tell the window about each report whose RS
    /// changed, so open reports and the ranked views redraw.
    fn heal_ranked_notify(&mut self) {
        for id in self.store.heal_ranked() {
            log::info!("ranked: healed RS for {id}");
            (self.on_event)(EngineEvent::SessionUpdated(id));
        }
    }

    fn err(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        log::warn!("{m}");
        let stamp = chrono::Local::now().format("%H:%M:%S");
        self.errors.push_front(format!("{stamp}  {m}"));
        self.errors.truncate(8);
    }

    fn recover_interrupted_sessions(&mut self) {
        for mut s in self.store.list_sessions() {
            if s.ended_ms.is_none() {
                let last = s
                    .matches
                    .iter()
                    .flat_map(|m| m.ended_ms.into_iter().chain(m.events.iter().map(|e| e.t_ms)).chain(std::iter::once(m.started_ms)))
                    .max()
                    .unwrap_or(s.started_ms);
                for m in &mut s.matches {
                    if m.ended_ms.is_none() {
                        m.ended_ms = Some(last.max(m.started_ms));
                    }
                }
                s.ended_ms = Some(last);
                s.notes.push("Recovered after the app closed unexpectedly.".into());
                s.recompute();
                self.store.attach_chunks(&mut s);
                let _ = self.store.save_session(&s);
            }
        }
    }

    fn run(&mut self, rx: Receiver<Command>) {
        loop {
            // Commands
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Command::SettingsChanged(s) => self.apply_settings(s),
                    Command::FinishSession => self.finalize(FinalizeReason::UserRequested),
                    Command::Bookmark => self.bookmark(),
                    #[cfg(target_os = "linux")]
                    Command::Clip { press_ms, reply } => {
                        let _ = reply.send(self.start_clip(press_ms));
                    }
                    Command::OverheadTest => {
                        // Starts once the game is being captured.
                        self.overhead_pending = true;
                        log::info!("overhead test requested");
                    }
                    Command::Shutdown => {
                        self.finalize(FinalizeReason::GameClosed);
                        if let Some(r) = self.run.take() {
                            r.stop();
                        }
                        self.wait_for_chunks(Duration::from_secs(5));
                        if let Some(d) = self.diag.lock().as_mut() {
                            d.flush();
                        }
                        return;
                    }
                }
            }

            if self.last_game_check.elapsed() >= Duration::from_secs(1) {
                self.last_game_check = Instant::now();
                self.watch_game();
            }

            self.drain_capture_events();
            #[cfg(target_os = "linux")]
            self.drain_clips();
            self.drain_observations();

            let now = clock::now_ms();
            for a in self.manager.tick(now) {
                self.handle_action(a);
            }
            let want = self.game_running && self.manager.want_recording(now) && self.skipped_mode().is_none();
            self.shared.want_record.store(want, Ordering::Relaxed);
            self.overhead_tick(now);

            if self.last_autosave.elapsed() >= Duration::from_secs(20) {
                self.last_autosave = Instant::now();
                self.store.mark_coverage(now);
                self.autosave();
            }
            if self.last_status.elapsed() >= Duration::from_millis(1000) {
                self.last_status = Instant::now();
                self.publish_status();
            }
            self.post_match_work();
            self.discord_tick();
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn apply_settings(&mut self, s: Settings) {
        {
            let mut c = self.shared.config.lock();
            c.preset = s.quality.preset();
            c.audio = s.record_audio;
            *self.mic.lock() = s.mic_choice();
            c.chunk_seconds = s.chunk_seconds;
            if c.engine != s.capture_engine {
                // A fresh choice gets a fresh chance after an earlier fallback.
                self.shared.hw_disabled.store(false, Ordering::Relaxed);
                self.shared.hw_checked.store(false, Ordering::Relaxed);
                crate::capture::forget_hw_bad();
            }
            c.engine = s.capture_engine;
        }
        if s.recordings_dir != self.settings.recordings_dir {
            if self.manager.session.is_none() && !self.shared.recording.load(Ordering::Relaxed) {
                match Store::new(&s.recordings_dir) {
                    Ok(st) => {
                        self.shared.config.lock().chunks_dir = st.chunks_dir();
                        self.store = st;
                    }
                    Err(e) => self.err(format!("Can't use recordings folder: {e:#}")),
                }
            } else {
                self.err("The recordings folder change applies after the current game.");
            }
        }
        self.detector.set_player_name(&s.player_name);
        self.manager.set_player(&s.player_name);
        self.diag_enabled.store(s.diagnostics, Ordering::Relaxed);
        if s.player_name != self.settings.player_name {
            if let Some(sess) = self.manager.session.as_mut() {
                sess.player_name = s.player_name.clone();
            }
        }
        // Reload the HUD profile too, so edits to hud_profile.json apply live.
        let (profile, warn) = HudProfile::load_or_default(&config_dir());
        self.profile_warning = warn;
        self.detector = Detector::new(profile, &s.player_name);
        self.settings = s;
        self.enforce_retention();
        self.publish_status();
    }

    // -------------------------------------------------------------- game

    fn watch_game(&mut self) {
        let pid = game::find_process(&self.settings.game_process);
        match pid {
            Some(_pid) => {
                if !self.game_running {
                    self.game_running = true;
                    (self.on_event)(EngineEvent::GameDetected);
                    self.diag_new_folder();
                }
                let dead = self.run.as_ref().and_then(|r| r.control.as_ref()).map(|c| c.is_finished()).unwrap_or(false);
                if dead {
                    if let Some(r) = self.run.take() {
                        r.stop();
                    }
                    self.capture_retry_at = Instant::now() + Duration::from_secs(3);
                }
                if self.run.is_none() && Instant::now() >= self.capture_retry_at {
                    if let Some((_, hwnd)) = game::find_game_window(&self.settings.game_process) {
                        match self.start_capture(hwnd) {
                            Ok(r) => self.run = Some(r),
                            Err(e) => {
                                self.err(format!("Capture failed to start: {e:#}"));
                                self.capture_retry_at = Instant::now() + Duration::from_secs(5);
                            }
                        }
                    }
                }
            }
            None => {
                if self.game_running {
                    self.game_running = false;
                    self.shared.want_record.store(false, Ordering::Relaxed);
                    if let Some(r) = self.run.take() {
                        r.stop();
                    }
                    self.finalize(FinalizeReason::GameClosed);
                    self.manager.reset_for_game_exit();
                    if let Some(d) = self.diag.lock().as_mut() {
                        d.flush();
                    }
                    (self.on_event)(EngineEvent::GameClosed);
                }
            }
        }
    }

    fn start_capture(&mut self, hwnd: game::WindowId) -> anyhow::Result<CaptureRun> {
        let fps = self.shared.config.lock().preset.fps.max(1);
        let control = crate::capture::start(self.shared.clone(), hwnd, fps)?;
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio_thread = Some(audio::spawn(self.audio_tx.clone(), audio_stop.clone(), self.mic.clone()));
        log::info!("capture started");
        Ok(CaptureRun { control: Some(control), audio_stop, audio_thread })
    }

    fn drain_capture_events(&mut self) {
        while let Ok(ev) = self.cap_events.try_recv() {
            match ev {
                #[cfg(target_os = "linux")]
                CaptureEvent::ChunkStarted { file, start_ms } => self.clips.started.push(file, start_ms),
                #[cfg(not(target_os = "linux"))]
                CaptureEvent::ChunkStarted { .. } => {}
                CaptureEvent::ChunkFinished(c) => {
                    if let Err(e) = self.store.add_chunk(c) {
                        self.err(format!("chunk index: {e:#}"));
                    }
                    self.attach_recent_chunks();
                    self.prune_buffer();
                }
                CaptureEvent::Error(m) => self.err(m),
                CaptureEvent::Closed => {
                    self.capture_retry_at = Instant::now() + Duration::from_secs(2);
                }
            }
        }
    }

    fn wait_for_chunks(&mut self, max: Duration) {
        let until = Instant::now() + max;
        while Instant::now() < until {
            self.drain_capture_events();
            if !self.shared.recording.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                self.drain_capture_events();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // ------------------------------------------------------- detection

    fn drain_observations(&mut self) {
        let mut sigs = Vec::new();
        while let Ok((obs, ms)) = self.obs_rx.try_recv() {
            if obs.region == "perf" {
                if let (Some(t), Some(r)) = (self.overhead.as_mut(), crate::overhead::parse_overlay(&obs.lines)) {
                    t.add(clock::now_ms(), r);
                }
                continue;
            }
            // The test game isn't a report: nothing is detected meanwhile.
            if self.overhead.is_some() {
                continue;
            }
            self.ocr_ms = self.ocr_ms * 0.95 + ms * 0.05;
            if self.diag_enabled.load(Ordering::Relaxed) {
                if let Some(d) = self.diag.lock().as_mut() {
                    d.log_observation(&obs);
                }
            }
            sigs.extend(self.detector.feed(&obs));
            if self.detector.scoreboard_active(obs.t_ms) {
                self.boost_until.store(obs.t_ms + 2_000, Ordering::Relaxed);
            }
        }
        for s in sigs {
            self.apply_signal(s);
        }
    }

    fn apply_signal(&mut self, s: Signal) {
        if self.diag_enabled.load(Ordering::Relaxed) {
            if let Some(d) = self.diag.lock().as_mut() {
                d.log_signal(&s);
            }
        }
        if matches!(s, Signal::Scoreboard { .. } | Signal::MatchEnd { .. } | Signal::RoundBanner { .. } | Signal::Placement { .. } | Signal::RankedTable { .. } | Signal::PlayerRs { .. } | Signal::MenuRs { .. }) {
            log::info!("signal: {s:?}");
        }
        // The menu's rank score is kept outside any session: it tells the
        // previous ranked game's RS afterwards. Heal right away.
        if let Signal::MenuRs { t, within } = &s {
            self.store.add_menu_rs(*t, *within);
            self.heal_ranked_notify();
        }
        // The final result tab opened after the report was saved: its team
        // seeds belong to that game. The (own-team only) bracket and lobby
        // labels carry on to the next game.
        if let Signal::TeamSeeds { t, reads } = &s {
            if self.manager.session.is_none() && reads.iter().any(|r| !r.solo && r.rs.is_some()) {
                if self.late_seeds.len() < 2_000 {
                    self.late_seeds.extend(reads.iter().cloned());
                }
                if t - self.late_seeds_at >= LATE_SEEDS_EVERY_MS {
                    self.late_seeds_at = *t;
                    self.apply_late_seeds(*t);
                }
                return;
            }
        }
        // Post-match screens opened after the report was saved: they still
        // belong to that game while no other has started.
        if matches!(s, Signal::FinalStats { .. } | Signal::FinalBoard { .. } | Signal::RsUpdate { .. } | Signal::TeamCards { .. }) && self.manager.session.is_none() {
            if let Some(mut last) = self.store.list_sessions().into_iter().max_by_key(|x| x.started_ms) {
                let recent = last.ended_ms.is_some_and(|e| s.t() >= e && s.t() - e < LATE_FINAL_MS);
                let applied = match s {
                    Signal::RsUpdate { .. } => crate::session::apply_rs_update(&mut last, &s),
                    Signal::TeamCards { cards, .. } => crate::team::apply(&mut last, &cards),
                    _ => crate::session::apply_final(&mut last, &s),
                };
                if recent && applied && self.store.save_session(&last).is_ok() {
                    log::info!("post-match screen added to {}", last.id);
                    (self.on_event)(EngineEvent::SessionSaved(last.id.clone()));
                }
            }
            return;
        }
        let actions = self.manager.on_signal(&s);
        for a in actions {
            self.handle_action(a);
        }
    }

    /// Put the buffered final-tab seed reads on the last report, if it ended
    /// recently. Loads the reports, so it isn't done on every frame.
    fn apply_late_seeds(&mut self, t: i64) {
        let reads = std::mem::take(&mut self.late_seeds);
        let Some(mut last) = self.store.list_sessions().into_iter().max_by_key(|x| x.started_ms) else { return };
        let recent = last.ended_ms.is_some_and(|e| t >= e && t - e < LATE_FINAL_MS);
        if recent && crate::session::apply_seeds(&mut last, &reads) && self.store.save_session(&last).is_ok() {
            log::info!("team seeds added to {}", last.id);
            (self.on_event)(EngineEvent::SessionSaved(last.id.clone()));
        }
    }

    fn handle_action(&mut self, a: Action) {
        match a {
            Action::SessionStarted => {
                log::info!("session started");
            }
            Action::MatchStarted(i) => {
                log::info!("match {i} started");
                self.detector.reset_match();
            }
            Action::MatchEnded(i) => {
                log::info!("match {i} ended");
                self.autosave();
            }
            Action::FinalizeRequested(r) => self.finalize(r),
        }
    }

    /// A key press asked for a clip: accepted while a match is being recorded.
    /// The cut waits for the footage and copies it, so it runs on its own
    /// thread; `drain_clips` files the result.
    #[cfg(target_os = "linux")]
    fn start_clip(&mut self, press_ms: i64) -> Result<(), String> {
        self.drain_capture_events();
        if !self.game_running || !self.shared.recording.load(Ordering::Relaxed) {
            return Err("not recording".into());
        }
        if !matches!(self.manager.phase, Phase::InMatch | Phase::PostMatch) {
            return Err("not in a match".into());
        }
        let Some(s) = self.manager.session.as_ref() else { return Err("no game in progress".into()) };
        let seconds = self.settings.clip_seconds.clamp(crate::settings::CLIP_SECONDS_RANGE.0, crate::settings::CLIP_SECONDS_RANGE.1);
        let sources = self.clips.started.sources(&self.store.chunks_dir(), press_ms - seconds as i64 * 1000);
        if sources.is_empty() {
            return Err("no footage yet".into());
        }
        let m = s.matches.iter().rev().find(|m| m.started_ms <= press_ms).or(s.matches.first());
        let job = crate::clips::Job {
            root: self.store.root.clone(),
            sources,
            press_ms,
            seconds,
            session_id: s.id.clone(),
            mode: s.mode.clone(),
            map: m.and_then(|m| m.map.clone()).or_else(|| s.map.clone()),
            round: m.filter(|_| s.matches.len() > 1).map(|m| m.label.clone()),
        };
        let tx = self.clips.tx.clone();
        std::thread::Builder::new()
            .name("clip".into())
            .spawn(move || {
                let _ = tx.send(crate::clips::run(job));
            })
            .map(|_| ())
            .map_err(|e| format!("can't start the clip: {e}"))
    }

    /// Clips finished since the last look: each goes on its game's report.
    #[cfg(target_os = "linux")]
    fn drain_clips(&mut self) {
        while let Ok(done) = self.clips.rx.try_recv() {
            let clip = match done.clip {
                Ok(c) => c,
                Err(e) => {
                    self.err(format!("Clip not saved: {e}"));
                    continue;
                }
            };
            let added = match self.manager.session.as_mut().filter(|s| s.id == done.session_id) {
                // The game is still going: the event joins the live report.
                Some(s) => crate::clips::add_event(s, &clip),
                // It has been saved meanwhile (or deleted: then there is nothing to add to).
                None => match self.store.load_session(&done.session_id) {
                    Ok(mut s) => crate::clips::add_event(&mut s, &clip) && self.store.save_session(&s).is_ok(),
                    Err(_) => false,
                },
            };
            if !added {
                log::info!("clip {} isn't on a report (the game is gone)", clip.id);
            }
            (self.on_event)(EngineEvent::ClipsChanged);
            if self.manager.session.is_none() {
                (self.on_event)(EngineEvent::SessionUpdated(done.session_id));
            }
        }
    }

    fn bookmark(&mut self) {
        let now = clock::now_ms();
        if let Some(s) = self.manager.session.as_mut() {
            if let Some(i) = s.matches.iter().rposition(|m| m.started_ms <= now) {
                let id = s.next_event_id;
                s.next_event_id += 1;
                s.matches[i].events.push(crate::session::Event {
                    id,
                    t_ms: now,
                    kind: EventKind::Bookmark,
                    detail: Some("Manual bookmark".into()),
                    raw_detail: None,
                    team: None,
                    source: Source::Manual,
                    confidence: 1.0,
                    status: crate::session::EventStatus::Confirmed,
                    range_start_ms: None,
                    user_locked: true,
                    user_who: None,
                });
            }
        }
    }

    // -------------------------------------------------------- sessions

    fn finalize(&mut self, reason: FinalizeReason) {
        if self.manager.session.is_none() {
            return;
        }
        for s in self.detector.flush(i64::MAX) {
            if self.diag_enabled.load(Ordering::Relaxed) {
                if let Some(d) = self.diag.lock().as_mut() {
                    d.log_signal(&s);
                }
            }
            let _ = self.manager.on_signal(&s);
        }
        let now = clock::now_ms();
        let Some(mut s) = self.manager.finalize(now, reason.clone()) else { return };
        self.detector.reset_match();
        if !self.settings.wants_mode(s.mode.as_deref(), s.private) {
            // A mode left out in settings: no report, and its footage goes
            // with the rolling buffer.
            log::info!("session {} not kept: {:?} isn't recorded", s.id, s.mode);
            let _ = self.store.delete_session_file(&s.id);
            self.shared.cut_request.store(true, Ordering::Relaxed);
            self.publish_status();
            return;
        }
        log::info!("session {} finalised ({reason:?}): {} matches", s.id, s.matches.len());
        // Close the running chunk so the end of the game is on disk promptly.
        self.shared.cut_request.store(true, Ordering::Relaxed);
        self.store.attach_chunks(&mut s);
        if let Err(e) = self.store.save_session(&s) {
            self.err(format!("saving report: {e:#}"));
        }
        self.recent_saved.push_back((s.id.clone(), now));
        self.post_queue.retain(|x| *x != s.id);
        self.post_queue.push_front(s.id.clone());
        while self.recent_saved.len() > 4 {
            self.recent_saved.pop_front();
        }
        (self.on_event)(EngineEvent::SessionSaved(s.id.clone()));
        for id in self.store.upgrade_sessions() {
            (self.on_event)(EngineEvent::SessionSaved(id));
        }
        if crate::ranked::is_ranked(&s) {
            self.store.mark_coverage(now);
            self.heal_ranked_notify();
            if self.discord_wanted() && !crate::discord::is_posted(&s.id) {
                self.discord_wait.push(DiscordWait { id: s.id.clone(), done_at: None });
            }
        }
        self.enforce_retention();
        self.publish_status();
    }

    fn discord_wanted(&self) -> bool {
        self.settings.discord_auto && !self.settings.discord_webhook.trim().is_empty()
    }

    /// A game's post-match work has ended: start the settling pause before it
    /// goes to Discord.
    fn discord_post_done(&mut self, id: &str) {
        if let Some(w) = self.discord_wait.iter_mut().find(|w| w.id == id) {
            w.done_at.get_or_insert_with(Instant::now);
        }
    }

    /// Hand settled games to the window (which draws the picture and posts
    /// it) through the ledger, which survives a restart. Never during a game.
    fn discord_tick(&mut self) {
        if self.discord_wait.is_empty() || self.manager.session.is_some() || self.last_discord_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_discord_check = Instant::now();
        if !self.discord_wanted() {
            self.discord_wait.clear();
            return;
        }
        let mut ready = false;
        let mut i = 0;
        while i < self.discord_wait.len() {
            let Some(done) = self.discord_wait[i].done_at else {
                i += 1;
                continue;
            };
            let id = self.discord_wait[i].id.clone();
            let since = done.elapsed();
            let rs_known = self.store.load_session(&id).ok().map(|s| s.ranked.as_ref().is_some_and(|r| r.total.is_some()));
            let go = match rs_known {
                // The report is gone.
                None => {
                    self.discord_wait.remove(i);
                    continue;
                }
                Some(known) => since >= DISCORD_GIVE_UP || (since >= DISCORD_SETTLE && known),
            };
            if go {
                self.discord_wait.remove(i);
                crate::discord::add_pending(&id);
                ready = true;
            } else {
                i += 1;
            }
        }
        if ready {
            (self.on_event)(EngineEvent::DiscordPending);
        }
    }

    /// Post-match work (deaths lined up with the footage, map art): one report
    /// at a time on a low-priority thread, only while no game is in progress;
    /// a game starting stops it, and it's picked up again afterwards.
    fn post_match_work(&mut self) {
        while let Ok((id, out)) = self.post_rx.try_recv() {
            match out {
                PostOutcome::Updated => {
                    self.discord_post_done(&id);
                    (self.on_event)(EngineEvent::SessionUpdated(id));
                }
                PostOutcome::Unchanged => self.discord_post_done(&id),
                PostOutcome::Retry => {
                    let n = self.post_attempts.entry(id.clone()).or_insert(0);
                    *n += 1;
                    if *n >= 300 {
                        // Giving up on it: the report is as final as it gets.
                        self.discord_post_done(&id);
                    } else if !self.post_queue.contains(&id) {
                        self.post_queue.push_back(id);
                    }
                }
            }
        }
        let in_game = self.manager.session.is_some();
        self.post_stop.store(in_game, Ordering::Relaxed);
        if in_game || self.post_busy.load(Ordering::Relaxed) || self.last_post_check.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_post_check = Instant::now();
        // Not before the game's last chunk is attached and written.
        self.attach_recent_chunks();
        let Some(id) = self.post_queue.pop_front() else { return };
        let root = self.store.root.clone();
        let (busy, stop, tx) = (self.post_busy.clone(), self.post_stop.clone(), self.post_tx.clone());
        busy.store(true, Ordering::Relaxed);
        let _ = std::thread::Builder::new().name("post-match".into()).spawn(move || {
            crate::platform::lower_thread_priority(crate::platform::ThreadPriority::Lowest);
            let out = match Store::new(&root).map_err(anyhow::Error::from).and_then(|st| {
                let s = st.load_session(&id)?;
                let ready = crate::postmatch::pending(&s);
                let r = crate::postmatch::run(&st, &id, &|| stop.load(Ordering::Relaxed))?;
                let still = st.load_session(&id).map(|s| crate::postmatch::pending(&s)).unwrap_or(false);
                Ok((ready, r.is_some(), still))
            }) {
                Ok((_, true, _)) => PostOutcome::Updated,
                // Footage not on disk yet (recent game): later.
                Ok((true, false, true)) => PostOutcome::Retry,
                Ok(_) => PostOutcome::Unchanged,
                Err(e) => {
                    log::info!("post-match {id}: {e:#}");
                    PostOutcome::Retry
                }
            };
            let _ = tx.send((id, out));
            busy.store(false, Ordering::Relaxed);
        });
    }

    /// Attach newly finished chunks to sessions that just ended.
    fn attach_recent_chunks(&mut self) {
        let now = clock::now_ms();
        self.recent_saved.retain(|(_, t)| now - t < 10 * 60_000);
        let ids: Vec<String> = self.recent_saved.iter().map(|(id, _)| id.clone()).collect();
        for id in ids {
            if let Ok(mut s) = self.store.load_session(&id) {
                if self.store.attach_chunks(&mut s) {
                    let _ = self.store.save_session(&s);
                }
            }
        }
    }

    fn autosave(&mut self) {
        if let Some(id) = self.skipped_mode().and_then(|_| self.manager.session.as_ref().map(|s| s.id.clone())) {
            let _ = self.store.delete_session_file(&id);
            return;
        }
        if let Some(s) = self.manager.session.as_mut() {
            let mut copy = s.clone();
            copy.recompute();
            self.store.attach_chunks(&mut copy);
            let _ = self.store.save_session(&copy);
        }
    }

    /// The game in progress is of a mode left out in settings.
    fn skipped_mode(&self) -> Option<String> {
        let s = self.manager.session.as_ref()?;
        let mode = if s.private { crate::session::PRIVATE_MATCH.to_string() } else { s.mode.clone()? };
        (!self.settings.wants_mode(s.mode.as_deref(), s.private)).then_some(mode)
    }

    /// Footage outside any game is only kept as a short rolling buffer.
    fn prune_buffer(&mut self) {
        let now = clock::now_ms();
        let protect = self.manager.session.as_ref().map(|s| s.footage_window());
        if let Err(e) = self.store.prune_unreferenced(now, protect, 4 * 60_000) {
            self.err(format!("prune: {e:#}"));
        }
    }

    fn enforce_retention(&mut self) {
        let cap = (self.settings.storage_cap_gb as f64 * 1e9) as u64;
        let live = self.manager.session.as_ref().map(|s| s.id.clone());
        match self.store.enforce_cap(cap, live.as_deref()) {
            Ok(d) if !d.is_empty() => log::info!("retention: removed footage of {} old games", d.len()),
            Ok(_) => {}
            Err(e) => self.err(format!("retention: {e:#}")),
        }
        diagnostics::prune(&self.store.diagnostics_dir(), (self.settings.diagnostics_cap_gb as f64 * 1e9) as u64);
    }

    fn diag_new_folder(&mut self) {
        *self.diag.lock() = Some(Diagnostics::new(&self.store.diagnostics_dir()));
    }

    // ----------------------------------------------------------- status

    /// Drive a running overhead test: switch the app's parts per stage, and
    /// at the end write the report and put everything back.
    fn overhead_tick(&mut self, now: i64) {
        if self.overhead_pending && self.run.is_some() && self.game_running {
            self.overhead_pending = false;
            self.finalize(FinalizeReason::UserRequested);
            self.overhead = Some(crate::overhead::OverheadTest::new(now));
            let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
            self.overhead_log = Some(self.store.root.join(format!("overhead_stages_{stamp}.csv")));
            self.overhead_last = 0;
            log::info!("overhead test started");
        }
        let Some(t) = &self.overhead else { return };
        let stage = t.stage_at(now);
        // Stage timeline for fpsmon: "epoch_ms,label", then "end".
        let code = stage.map(|s| s as u8).unwrap_or(255);
        if code != self.overhead_last {
            self.overhead_last = code;
            if let Some(p) = &self.overhead_log {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                    let _ = writeln!(f, "{now},{}", stage.map(|s| s.label()).unwrap_or("end"));
                }
            }
        }
        match stage {
            Some(stage) => {
                self.shared.test_stage.store(stage as u8, Ordering::Relaxed);
                self.diag_enabled.store(stage.diagnostics(), Ordering::Relaxed);
                self.shared.want_record.store(self.game_running && stage.records(), Ordering::Relaxed);
            }
            None => {
                let report = t.report();
                self.overhead = None;
                self.shared.test_stage.store(0, Ordering::Relaxed);
                self.diag_enabled.store(self.settings.diagnostics, Ordering::Relaxed);
                let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
                let path = self.store.root.join(format!("overhead_test_{stamp}.txt"));
                match std::fs::write(&path, &report) {
                    Ok(()) => log::info!("overhead test finished: {}\n{report}", path.display()),
                    Err(e) => self.err(format!("saving overhead test: {e}")),
                }
            }
        }
    }

    fn publish_status(&mut self) {
        let now = clock::now_ms();
        let live = self.manager.session.as_ref().map(|s| {
            let mut c = s.clone();
            c.recompute();
            let mut recent: Vec<(i64, String, Option<String>)> = c
                .matches
                .iter()
                .flat_map(|m| m.events.iter())
                .filter(|e| matches!(e.kind, EventKind::Elim | EventKind::Death | EventKind::Bookmark | EventKind::Clip))
                .map(|e| (e.t_ms, format!("{:?}", e.kind).to_lowercase(), e.detail.clone()))
                .collect();
            recent.sort_by_key(|r| std::cmp::Reverse(r.0));
            recent.truncate(8);
            LiveSession {
                id: c.id.clone(),
                started_ms: c.started_ms,
                mode: c.mode.clone(),
                tournament: c.tournament,
                matches: c.matches.iter().map(|m| LiveMatch { label: m.label.clone(), stats: m.stats.clone(), ended: m.ended_ms.is_some() }).collect(),
                totals: c.totals.clone(),
                recent,
                seed: c.ranked.as_ref().and_then(|r| r.seed),
                team_seeds: c.ranked.as_ref().map(|r| r.team_seeds.clone()).unwrap_or_default(),
                rs_table: c.ranked.as_ref().map(|r| r.table.clone()).unwrap_or_default(),
            }
        });
        let frames = self.shared.frames_encoded.load(Ordering::Relaxed);
        self.frames_total.store(frames, Ordering::Relaxed);
        let st = Status {
            game_running: self.game_running,
            capturing: self.run.is_some(),
            recording: self.shared.recording.load(Ordering::Relaxed),
            phase: self.manager.phase,
            live,
            errors: self.errors.iter().cloned().collect(),
            footage_gb: self.store.footage_bytes() as f32 / 1e9,
            cap_gb: self.settings.storage_cap_gb,
            frames_encoded: frames,
            ocr_ms: self.ocr_ms,
            ocr_ok: self.ocr_ok.load(Ordering::Relaxed),
            player_name_missing: self.settings.player_name.trim().is_empty(),
            diagnostics: self.settings.diagnostics,
            skipped_mode: self.skipped_mode(),
            overhead_test: self.overhead.as_ref().and_then(|t| {
                let s = t.stage_at(now)?;
                let left = (t.started_ms + crate::overhead::OverheadTest::total_ms() - now).max(0) / 1000;
                Some(format!("Measuring overhead: {} ({}:{:02} left)", s.label(), left / 60, left % 60))
            }),
            last_frame_age_ms: now - self.shared.last_frame_ms.load(Ordering::Relaxed),
            profile_warning: self.profile_warning.clone(),
            perf: self.shared.perf(),
            engine_setting: self.settings.capture_engine,
            engine_fallback: self.settings.capture_engine == crate::settings::CaptureEngine::Hardware && self.shared.hw_disabled.load(Ordering::Relaxed),
        };
        *self.status_out.lock() = Some(st.clone());
        (self.on_event)(EngineEvent::Status(st));
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_ocr_thread(
    profile: HudProfile,
    rx: Receiver<OcrFrame>,
    tx: Sender<(Observation, f32)>,
    boost_until: Arc<AtomicI64>,
    diag: Arc<Mutex<Option<Diagnostics>>>,
    diag_enabled: Arc<AtomicBool>,
    shared: Arc<Shared>,
    ocr_ok: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("ocr".into())
        .spawn(move || {
            crate::platform::init_thread_com();
            let ocr = match Ocr::new() {
                Ok(o) => o,
                Err(e) => {
                    log::error!("{e:#}");
                    ocr_ok.store(false, Ordering::Relaxed);
                    return;
                }
            };
            // Lower priority than the game.
            crate::platform::lower_thread_priority(crate::platform::ThreadPriority::BelowNormal);
            let mut last_run: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
            let anchors: Vec<String> = profile.def.rules.scoreboard_anchors.iter().map(|a| a.to_uppercase()).collect();
            let regions = crate::ocr::region_order(&profile);
            let mut gate = crate::ocr::DeathGate::new();
            while let Ok(f) = rx.recv() {
                let t = f.t_ms;
                if f.perf {
                    // The overlay crop, enlarged 4x (its text is ~7 px tall).
                    let r = crate::hud::RegionDef { rect: [0.0, 0.0, 1.0, 1.0], scale: 4.0, every_ms: 1000, boost_ms: None };
                    let started = Instant::now();
                    crate::ocr::clear_prepared();
                    if let Ok(lines) = crate::ocr::recognize_region(&ocr, &profile, "perf", &r, &f.image) {
                        let _ = tx.send((Observation { t_ms: t, region: "perf".into(), lines }, started.elapsed().as_secs_f32() * 1000.0));
                    }
                    continue;
                }
                let boosted = boost_until.load(Ordering::Relaxed) > t;
                // Any resolution, aspect ratio and HUD scale: read as the
                // 16:9 1080p frame the reading is tuned on.
                let layout = crate::layout::current();
                let raw = std::sync::Arc::new(f.image);
                let frame = crate::ocr::prepare(&raw, &layout);
                for (name, r) in &regions {
                    let every = if boosted { r.boost_ms.unwrap_or(r.every_ms) } else { r.every_ms } as i64;
                    let last = last_run.get(name).copied().unwrap_or(0);
                    if t - last < every - 60 {
                        continue;
                    }
                    if !gate.allows(name, t) {
                        continue;
                    }
                    last_run.insert(name.clone(), t);
                    let started = Instant::now();
                    let _ = &anchors;
                    let res = crate::ocr::recognize_region(&ocr, &profile, name, r, &frame);
                    match res {
                        Ok(lines) => {
                            let ms = started.elapsed().as_secs_f32() * 1000.0;
                            gate.note(&profile, name, t, &lines);
                            let _ = tx.send((Observation { t_ms: t, region: name.clone(), lines }, ms));
                        }
                        Err(e) => log::warn!("ocr {name}: {e:#}"),
                    }
                }
                // Diagnostics keep sampling outside recording too, so pre-game
                // screens (ranked RS table) are captured for tuning.
                if diag_enabled.load(Ordering::Relaxed) {
                    let slow = !shared.want_record.load(Ordering::Relaxed);
                    if let Some(d) = diag.lock().as_mut() {
                        d.note_layout(&layout);
                        d.maybe_save_frame(t, &raw, boosted && !slow, slow);
                    }
                }
            }
        })
        .expect("spawn ocr");
}

/// How long after a game its post-match screens can still be opened.
const LATE_FINAL_MS: i64 = 20 * 60_000;
/// How often final-tab team seeds are put on a saved report.
const LATE_SEEDS_EVERY_MS: i64 = 5_000;
