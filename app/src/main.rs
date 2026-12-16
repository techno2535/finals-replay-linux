#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::Arc;

use finals_core::engine::{self, Command, EngineEvent, EngineHandle, Status};
use finals_core::session::{EventKind, EventStatus, Session};
use finals_core::settings::{Settings, config_dir};
use finals_core::store::{SessionSummary, Store};
use finals_core::types::Source;
use parking_lot::Mutex;
use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
#[cfg(windows)]
use tauri_plugin_updater::UpdaterExt;

struct AppState {
    settings: Mutex<Settings>,
    engine: EngineHandle,
    /// A game to open once the window (created on demand) has loaded.
    open_game: Mutex<Option<String>>,
    /// The game being exported to a single video, if any.
    exporting: Arc<Mutex<Option<String>>>,
    /// A newer release, once a check has found one.
    #[cfg(windows)]
    update: Mutex<Option<UpdateInfo>>,
    #[cfg(windows)]
    updating: std::sync::atomic::AtomicBool,
    /// Where the web view loads footage from (see `linux/media_http.rs`).
    #[cfg(target_os = "linux")]
    media: finals_core::media_http::MediaServer,
    /// The microphone check in Settings, while it runs.
    mic_test: Mutex<Option<finals_core::mic_test::MicTest>>,
}

impl AppState {
    fn store(&self) -> Result<Store, String> {
        Store::new(&self.settings.lock().recordings_dir).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------- media protocol
// Footage is served over a small custom protocol (`media://`, which WebView2
// sees as http://media.localhost/...) instead of Tauri's asset protocol, whose
// byte-range handling made video stutter and replay in WebView2. Every request
// answers exactly the range asked for, and only files inside the recordings
// folder are served.

// On Linux, WebKitGTK can't play from a custom scheme: see `linux/media_http.rs`.

#[cfg(windows)]
const MEDIA_MAX_CHUNK: u64 = 2 * 1024 * 1024;

#[cfg(windows)]
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse "bytes=a-b" / "bytes=a-" / "bytes=-n" into an inclusive range.
#[cfg(windows)]
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let r = h.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = r.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (len.saturating_sub(n), len.checked_sub(1)?)
    } else {
        let s: u64 = a.parse().ok()?;
        let e = if b.is_empty() { len.checked_sub(1)? } else { b.parse::<u64>().ok()?.min(len.checked_sub(1)?) };
        (s, e)
    };
    (start <= end && start < len).then_some((start, end))
}

#[cfg(windows)]
fn media_response(root: &std::path::Path, req: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    use tauri::http::{Response, StatusCode, header};
    let err = |code: StatusCode| Response::builder().status(code).body(Vec::new()).unwrap();
    let raw = percent_decode(req.uri().path().trim_start_matches('/'));
    let path = std::path::PathBuf::from(raw);
    let (Ok(p), Ok(r)) = (path.canonicalize(), root.canonicalize()) else { return err(StatusCode::NOT_FOUND) };
    if !p.starts_with(&r) {
        return err(StatusCode::FORBIDDEN);
    }
    let Ok(mut f) = std::fs::File::open(&p) else { return err(StatusCode::NOT_FOUND) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let ctype = match ext.as_str() {
        "mp4" => "video/mp4",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    };
    let range = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()).map(|h| parse_range(h, len));
    let (start, end, partial) = match range {
        Some(Some((s, e))) => (s, e.min(s + MEDIA_MAX_CHUNK - 1), true),
        Some(None) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Vec::new())
                .unwrap();
        }
        None => (0, len.saturating_sub(1), false),
    };
    let n = if len == 0 { 0 } else { end - start + 1 };
    let mut buf = vec![0u8; n as usize];
    if f.seek(SeekFrom::Start(start)).and_then(|_| f.read_exact(&mut buf)).is_err() {
        return err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut b = Response::builder()
        .header(header::CONTENT_TYPE, ctype)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, n.to_string())
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    b = if partial { b.status(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")) } else { b.status(StatusCode::OK) };
    b.body(buf).unwrap()
}

#[derive(Serialize)]
struct ChunkView {
    file: String,
    path: String,
    start_ms: i64,
    end_ms: i64,
    exists: bool,
}

#[derive(Serialize)]
struct SessionView {
    session: Session,
    chunks: Vec<ChunkView>,
    live: bool,
}

fn session_view(store: &Store, s: Session, live_id: Option<&str>) -> SessionView {
    let chunks = s
        .chunks
        .iter()
        .map(|c| {
            let p = store.chunk_path(&c.file);
            ChunkView { file: c.file.clone(), exists: p.exists(), path: p.to_string_lossy().to_string(), start_ms: c.start_ms, end_ms: c.end_ms }
        })
        .collect();
    let live = live_id == Some(s.id.as_str());
    SessionView { session: s, chunks, live }
}

fn live_id(state: &AppState) -> Option<String> {
    state.engine.status.lock().as_ref().and_then(|s| s.live.as_ref().map(|l| l.id.clone()))
}

#[tauri::command]
fn get_status(state: State<AppState>) -> Option<Status> {
    state.engine.status.lock().clone()
}

#[tauri::command]
fn get_settings(state: State<AppState>) -> Settings {
    state.settings.lock().clone()
}

/// Microphones to choose from, the default first.
#[tauri::command]
async fn list_mics() -> Vec<finals_core::mic::MicDevice> {
    finals_core::mic::list()
}

/// Starts (or restarts on another device) the microphone check.
#[tauri::command]
fn mic_test_start(state: State<AppState>, device: String, volume: u32) {
    let mut t = state.mic_test.lock();
    *t = None;
    *t = Some(finals_core::mic_test::MicTest::start(device, volume));
}

#[tauri::command]
fn mic_test_stop(state: State<AppState>) {
    state.mic_test.lock().take();
}

#[tauri::command]
fn mic_test_volume(state: State<AppState>, volume: u32) {
    if let Some(t) = state.mic_test.lock().as_ref() {
        t.set_volume(volume);
    }
}

/// The check's level, 0 to 1, or none when it isn't running.
#[tauri::command]
fn mic_test_level(state: State<AppState>) -> Option<f32> {
    state.mic_test.lock().as_ref().and_then(|t| t.level())
}

#[tauri::command]
fn save_settings(app: AppHandle, state: State<AppState>, settings: Settings) -> Result<Settings, String> {
    let s = settings.sanitized();
    if !s.discord_webhook.is_empty() {
        finals_core::discord::validate_webhook(&s.discord_webhook)?;
    }
    std::fs::create_dir_all(&s.recordings_dir).map_err(|e| format!("Recordings folder: {e}"))?;
    s.save().map_err(|e| e.to_string())?;
    if let Err(e) = finals_core::autostart::apply(s.start_with_windows) {
        log::warn!("start with Windows: {e}");
    }
    let _ = app.asset_protocol_scope().allow_directory(&s.recordings_dir, true);
    *state.settings.lock() = s.clone();
    let _ = state.engine.tx.send(Command::SettingsChanged(s.clone()));
    if s.discord_webhook.is_empty() || !s.discord_auto {
        // Nothing posts by itself any more: games still waiting are dropped.
        finals_core::discord::clear_pending();
    }
    Ok(s)
}

#[derive(Clone, Serialize)]
struct ExportEvent {
    id: String,
    progress: f32,
    path: Option<String>,
    error: Option<String>,
}

/// Merges a game's footage into one MP4 in `<recordings>\exports`, in the
/// background. Progress, then the saved path or an error, arrive as
/// "export" events.
#[tauri::command]
fn export_game(app: AppHandle, state: State<AppState>, id: String) -> Result<(), String> {
    if live_id(&state).as_deref() == Some(id.as_str()) {
        return Err("This game is still recording.".into());
    }
    {
        let mut busy = state.exporting.lock();
        if busy.is_some() {
            return Err("Another game is being exported.".into());
        }
        *busy = Some(id.clone());
    }
    let store = state.store()?;
    let busy = state.exporting.clone();
    let prep = (|| -> Result<(Vec<std::path::PathBuf>, std::path::PathBuf), String> {
        let s = store.load_session(&id).map_err(|e| e.to_string())?;
        let chunks: Vec<_> = s.chunks.iter().map(|c| store.chunk_path(&c.file)).filter(|p| p.exists()).collect();
        if chunks.is_empty() {
            return Err("This game has no footage.".into());
        }
        let dir = store.root.join("exports");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok((chunks, finals_core::export::unique_path(&dir, &finals_core::export::export_name(&s))))
    })();
    let (chunks, out) = match prep {
        Ok(v) => v,
        Err(e) => {
            *busy.lock() = None;
            return Err(e);
        }
    };
    std::thread::spawn(move || {
        let mut last = -1.0f32;
        let res = finals_core::export::merge_chunks(
            &chunks,
            &out,
            &mut |p| {
                if p - last >= 0.01 {
                    last = p;
                    let _ = app.emit("export", ExportEvent { id: id.clone(), progress: p, path: None, error: None });
                }
            },
            &|| false,
        );
        *busy.lock() = None;
        let ev = match res {
            Ok(()) => ExportEvent { id: id.clone(), progress: 1.0, path: Some(out.to_string_lossy().into_owned()), error: None },
            Err(e) => {
                log::warn!("export {id}: {e:#}");
                ExportEvent { id: id.clone(), progress: 0.0, path: None, error: Some(format!("{e:#}")) }
            }
        };
        let _ = app.emit("export", ev);
    });
    Ok(())
}

/// Save the picture of a game's report (drawn by the window) next to the
/// video exports. Only a real session's id and PNG bytes are taken; the file
/// name is made here. Returns the path, for "Show in folder".
#[tauri::command]
fn save_report_png(state: State<AppState>, request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let id = request.headers().get("x-session-id").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("No picture was sent.".into());
    };
    finals_core::export::save_report_png(&state.store()?, &id, bytes)
}

/// Posts a report picture (PNG bytes as the body; the session id and a
/// percent-encoded message in headers) to the Discord webhook. Used by the
/// "Send to Discord" button and by the automatic posts the window draws. A
/// success is recorded in the ledger. Runs off the main thread.
#[tauri::command]
async fn post_discord(state: State<'_, AppState>, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let header = |k: &str| request.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let (id, content) = (header("x-session-id"), finals_core::discord::percent_decode(&header("x-content")));
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("No picture was sent.".into());
    };
    let bytes = bytes.clone();
    {
        let store = state.store()?;
        if store.load_session(&id).is_err() {
            return Err("That game has no report.".into());
        }
    }
    let webhook = state.settings.lock().discord_webhook.clone();
    if webhook.is_empty() {
        return Err("Set a Discord webhook in Settings first.".into());
    }
    tauri::async_runtime::spawn_blocking(move || finals_core::discord::post_report(&webhook, &id, &content, &bytes)).await.map_err(|e| e.to_string())?
}

/// The settings page's test button: a short text message. Tests the address
/// as typed (`webhook`), or the saved one.
#[tauri::command]
async fn test_discord(state: State<'_, AppState>, webhook: Option<String>) -> Result<(), String> {
    let webhook = webhook.filter(|w| !w.trim().is_empty()).unwrap_or_else(|| state.settings.lock().discord_webhook.clone());
    if webhook.trim().is_empty() {
        return Err("Paste a Discord webhook address first.".into());
    }
    tauri::async_runtime::spawn_blocking(move || finals_core::discord::post_text(&webhook, "Finals Replay is connected. Ranked games will post here.")).await.map_err(|e| e.to_string())?
}

/// Games waiting to be posted automatically that the window hasn't been given
/// in this run. Empty unless a webhook is set and automatic posting is on.
#[tauri::command]
fn discord_take_pending(state: State<AppState>) -> Result<Vec<String>, String> {
    {
        let s = state.settings.lock();
        if s.discord_webhook.trim().is_empty() || !s.discord_auto {
            return Ok(Vec::new());
        }
    }
    let store = state.store()?;
    let ids = finals_core::discord::take_pending();
    let (keep, gone): (Vec<String>, Vec<String>) = ids.into_iter().partition(|id| store.load_session(id).is_ok());
    finals_core::discord::drop_pending(&gone);
    Ok(keep)
}

/// Whether each game's picture has been sent to Discord.
#[tauri::command]
fn discord_posted(ids: Vec<String>) -> Vec<String> {
    ids.into_iter().filter(|id| finals_core::discord::is_posted(id)).collect()
}

/// The game the window should open on, if it was created to show one.
#[tauri::command]
fn take_open_game(state: State<AppState>) -> Option<String> {
    state.open_game.lock().take()
}

/// The title bar's close button: hide to the tray, or quit if that setting is off.
#[tauri::command]
fn close_window(app: AppHandle, window: tauri::WebviewWindow, state: State<AppState>) {
    if state.settings.lock().close_to_tray {
        let _ = window.hide();
    } else {
        let _ = state.engine.tx.send(Command::Shutdown);
        std::thread::sleep(std::time::Duration::from_millis(2500));
        app.exit(0);
    }
}

#[tauri::command]
fn ranked_history(state: State<AppState>) -> Result<Vec<finals_core::ranked::HistoryEntry>, String> {
    Ok(state.store()?.ranked_history())
}

#[tauri::command]
fn list_sessions(state: State<AppState>) -> Result<Vec<SessionSummary>, String> {
    Ok(state.store()?.summaries())
}

#[tauri::command]
fn get_session(state: State<AppState>, id: String) -> Result<SessionView, String> {
    let store = state.store()?;
    let s = store.load_session(&id).map_err(|e| e.to_string())?;
    Ok(session_view(&store, s, live_id(&state).as_deref()))
}

/// Post-match work (deaths lined up with the footage, map art) for a report
/// that hasn't had it yet: normally done in the background after the game,
/// this catches up when a game page is opened first. Returns the updated
/// report if event times changed.
#[tauri::command]
async fn align_session(state: State<'_, AppState>, id: String) -> Result<Option<SessionView>, String> {
    let live = live_id(&state);
    if live.as_deref() == Some(id.as_str()) {
        return Ok(None);
    }
    let root = state.store()?.root.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let store = Store::new(&root).map_err(|e| e.to_string())?;
        let s = finals_core::postmatch::run(&store, &id, &|| false).map_err(|e| e.to_string())?;
        Ok::<_, String>(s.map(|s| session_view(&store, s, None)))
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(res.map(|mut v| {
        v.live = false;
        v
    }))
}

/// Loading-screen stills per map, for the games list.
#[tauri::command]
fn map_art(state: State<AppState>) -> Result<std::collections::BTreeMap<String, finals_core::store::MapArt>, String> {
    Ok(state.store()?.map_art())
}

#[tauri::command]
fn delete_session(state: State<AppState>, id: String) -> Result<(), String> {
    if live_id(&state).as_deref() == Some(id.as_str()) {
        return Err("This game is still in progress.".into());
    }
    state.store()?.delete_session(&id).map_err(|e| e.to_string())
}

/// Delete a game's footage but keep its report, stats and ranked history.
#[tauri::command]
fn delete_footage(state: State<AppState>, id: String) -> Result<(), String> {
    if live_id(&state).as_deref() == Some(id.as_str()) {
        return Err("This game is still in progress.".into());
    }
    // The live game's chunk list can lag behind: keep what overlaps its window.
    let protect = state.engine.status.lock().as_ref().and_then(|s| s.live.as_ref().map(|l| (l.started_ms - 30_000, i64::MAX / 2)));
    state.store()?.delete_footage(&id, protect).map_err(|e| e.to_string())
}

/// action: "remove" | "restore" | "confirm"
#[tauri::command]
fn update_event(state: State<AppState>, session_id: String, event_id: u32, action: String) -> Result<SessionView, String> {
    let store = state.store()?;
    let mut s = store.load_session(&session_id).map_err(|e| e.to_string())?;
    let mut found = false;
    for m in &mut s.matches {
        if let Some(e) = m.events.iter_mut().find(|e| e.id == event_id) {
            found = true;
            match action.as_str() {
                "remove" => {
                    e.status = EventStatus::Removed;
                    e.user_locked = false;
                }
                "restore" => {
                    // Restored by hand: automatic passes leave it alone.
                    e.status = EventStatus::Unverified;
                    e.user_locked = true;
                }
                "confirm" => e.user_locked = true,
                _ => return Err("unknown action".into()),
            }
        }
    }
    if !found {
        // Inferred markers are regenerated on recalibration; pin one to keep it.
        return Err("Event not found".into());
    }
    s.recompute();
    store.save_session(&s).map_err(|e| e.to_string())?;
    Ok(session_view(&store, s, live_id(&state).as_deref()))
}

/// Name the other player of an elim/death by hand (None hands it back to
/// the automatic reads).
#[tauri::command]
fn set_event_who(state: State<AppState>, session_id: String, event_id: u32, who: Option<String>) -> Result<SessionView, String> {
    let store = state.store()?;
    let mut s = store.load_session(&session_id).map_err(|e| e.to_string())?;
    let who = who.map(|w| w.trim().to_string()).filter(|w| !w.is_empty());
    let e = s
        .matches
        .iter_mut()
        .flat_map(|m| m.events.iter_mut())
        .find(|e| e.id == event_id && matches!(e.kind, EventKind::Elim | EventKind::Death))
        .ok_or("Event not found")?;
    if let Some(w) = &who {
        e.detail = Some(w.clone());
        e.user_locked = true;
    }
    e.user_who = who;
    s.recompute();
    store.save_session(&s).map_err(|e| e.to_string())?;
    Ok(session_view(&store, s, live_id(&state).as_deref()))
}

/// RS going in and after a ranked game, entered by hand (None clears one).
/// The ranked games around it are worked out again.
#[tauri::command]
fn set_ranked_rs(app: AppHandle, state: State<AppState>, session_id: String, before: Option<i32>, after: Option<i32>) -> Result<SessionView, String> {
    let store = state.store()?;
    let mut s = store.load_session(&session_id).map_err(|e| e.to_string())?;
    let ok = |v: Option<i32>| v.filter(|x| (0..=200_000).contains(x));
    let r = s.ranked.get_or_insert_with(Default::default);
    r.rs_before_manual = ok(before);
    r.rs_after_manual = ok(after);
    r.reconcile();
    store.save_session(&s).map_err(|e| e.to_string())?;
    // Healing can change the neighbouring games' RS too: tell the window.
    for id in store.heal_ranked().into_iter().filter(|id| *id != session_id) {
        let _ = app.emit("session-updated", id);
    }
    let s = store.load_session(&session_id).map_err(|e| e.to_string())?;
    Ok(session_view(&store, s, live_id(&state).as_deref()))
}

/// Add a manual elim/death/bookmark at a time (used from the replay viewer).
#[tauri::command]
fn add_event(state: State<AppState>, session_id: String, t_ms: i64, kind: String) -> Result<SessionView, String> {
    let store = state.store()?;
    let mut s = store.load_session(&session_id).map_err(|e| e.to_string())?;
    let kind = match kind.as_str() {
        "elim" => EventKind::Elim,
        "death" => EventKind::Death,
        _ => EventKind::Bookmark,
    };
    let idx = s.matches.iter().rposition(|m| m.started_ms <= t_ms).unwrap_or(0);
    if s.matches.is_empty() {
        return Err("No matches in this game".into());
    }
    let id = s.next_event_id.max(1);
    s.next_event_id = id + 1;
    s.matches[idx].events.push(finals_core::session::Event {
        id,
        t_ms,
        kind,
        detail: Some("Added manually".into()),
        raw_detail: None,
        team: None,
        source: Source::Manual,
        confidence: 1.0,
        status: EventStatus::Unverified,
        range_start_ms: None,
        user_locked: true,
        user_who: None,
    });
    s.recompute();
    store.save_session(&s).map_err(|e| e.to_string())?;
    Ok(session_view(&store, s, live_id(&state).as_deref()))
}

#[tauri::command]
fn finish_session(state: State<AppState>) {
    let _ = state.engine.tx.send(Command::FinishSession);
}

#[tauri::command]
fn add_live_bookmark(state: State<AppState>) {
    let _ = state.engine.tx.send(Command::Bookmark);
}

#[tauri::command]
fn start_overhead_test(state: State<AppState>) {
    let _ = state.engine.tx.send(Command::OverheadTest);
}

/// A clip as the Clips page shows it: its record, and where its video and
/// thumbnail are (for the web view's local server).
#[cfg(target_os = "linux")]
#[derive(Serialize)]
struct ClipView {
    #[serde(flatten)]
    clip: finals_core::clips::Clip,
    path: String,
    thumb_path: Option<String>,
}

#[cfg(target_os = "linux")]
fn clip_view(root: &std::path::Path, clip: finals_core::clips::Clip) -> ClipView {
    let (video, thumb) = finals_core::clips::paths(root, &clip);
    ClipView { clip, path: video.to_string_lossy().into_owned(), thumb_path: thumb.map(|t| t.to_string_lossy().into_owned()) }
}

/// Every clip, newest first.
#[cfg(target_os = "linux")]
#[tauri::command]
fn list_clips(state: State<AppState>) -> Result<Vec<ClipView>, String> {
    let root = state.store()?.root;
    Ok(finals_core::clips::list(&root).into_iter().map(|c| clip_view(&root, c)).collect())
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn rename_clip(state: State<AppState>, id: String, name: String) -> Result<ClipView, String> {
    let root = state.store()?.root;
    let c = finals_core::clips::rename(&root, &id, &name).map_err(|e| e.to_string())?;
    Ok(clip_view(&root, c))
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn delete_clip(state: State<AppState>, id: String) -> Result<(), String> {
    finals_core::clips::delete(&state.store()?.root, &id).map_err(|e| e.to_string())
}

/// Copies a clip to the exports folder; returns the copy's path.
#[cfg(target_os = "linux")]
#[tauri::command]
async fn export_clip(state: State<'_, AppState>, id: String) -> Result<String, String> {
    let root = state.store()?.root;
    tauri::async_runtime::spawn_blocking(move || finals_core::clips::export(&root, &id).map(|p| p.to_string_lossy().into_owned()).map_err(|e| e.to_string())).await.map_err(|e| e.to_string())?
}

// The clip key (Hyprland only), see `linux/hotkey.rs`.

#[cfg(target_os = "linux")]
#[tauri::command]
async fn hotkey_status() -> finals_core::hotkey::Status {
    let hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty());
    finals_core::hotkey::Hypr::real().status(hyprland)
}

/// A key press as a Hyprland key; `None` while only a modifier is held.
#[cfg(target_os = "linux")]
#[tauri::command]
fn hotkey_from_event(code: String, sup: bool, shift: bool, ctrl: bool, alt: bool) -> Result<Option<String>, String> {
    finals_core::hotkey::key_from_event(&code, sup, shift, ctrl, alt).map_err(|e| e.to_string())
}

/// What else is bound to this key now, if anything.
#[cfg(target_os = "linux")]
#[tauri::command]
async fn hotkey_conflict(key: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || finals_core::hotkey::Hypr::real().conflict(&key).map_err(|e| e.to_string())).await.map_err(|e| e.to_string())?
}

/// Writes the bind file (and the loader line, when `install_loader`) and
/// reloads Hyprland; nothing stays changed if it reports errors.
#[cfg(target_os = "linux")]
#[tauri::command]
async fn hotkey_apply(key: String, fallback: String, install_loader: bool) -> Result<(), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    tauri::async_runtime::spawn_blocking(move || finals_core::hotkey::Hypr::real().apply(&key, &fallback, install_loader, now).map_err(|e| e.to_string())).await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let p = std::path::PathBuf::from(&path);
    let _ = std::fs::create_dir_all(&p);
    finals_core::platform::open_path(&p).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn open_config_dir() -> Result<(), String> {
    open_path(config_dir().to_string_lossy().to_string())
}

#[tauri::command]
fn reveal_file(path: String) -> Result<(), String> {
    finals_core::platform::reveal_file(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------- updates
// The updater is Windows-only: upstream's releases are Windows installers.

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// What the window needs to know about this platform and run: the OS, so it
/// can drop the Windows-only parts, and where footage is served from (none on
/// Windows, where the `media` protocol is used).
#[derive(Serialize)]
struct AppInfo {
    os: &'static str,
    media_base: Option<String>,
}

#[tauri::command]
fn app_info(state: State<AppState>) -> AppInfo {
    #[cfg(target_os = "linux")]
    let media_base = Some(state.media.base_url().to_string());
    #[cfg(not(target_os = "linux"))]
    let media_base = {
        let _ = &state;
        None
    };
    AppInfo { os: std::env::consts::OS, media_base }
}

#[cfg(windows)]
#[derive(Clone, Serialize)]
struct UpdateInfo {
    version: String,
    current: String,
    notes: String,
}

/// Asks GitHub for the latest release; tells the window when it's newer.
#[cfg(windows)]
async fn find_update(app: &AppHandle) -> Result<Option<UpdateInfo>, String> {
    let found = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| format!("Couldn't check for updates: {e}"))?;
    let info = found.map(|u| UpdateInfo { version: u.version.clone(), current: u.current_version.clone(), notes: u.body.clone().unwrap_or_default() });
    *app.state::<AppState>().update.lock() = info.clone();
    if let Some(i) = &info {
        log::info!("update available: {} -> {}", i.current, i.version);
        let _ = app.emit("update-available", i);
    }
    Ok(info)
}

/// Looks shortly after launch, then every few hours, while the setting is on.
#[cfg(windows)]
fn watch_for_updates(app: AppHandle) {
    use finals_core::updates::{CHECK_EVERY_S, FIRST_CHECK_AFTER_S};
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(FIRST_CHECK_AFTER_S));
        loop {
            let on = app.state::<AppState>().settings.lock().check_updates;
            if on && let Err(e) = tauri::async_runtime::block_on(find_update(&app)) {
                log::warn!("{e}");
            }
            std::thread::sleep(std::time::Duration::from_secs(CHECK_EVERY_S));
        }
    });
}

#[cfg(windows)]
#[tauri::command]
fn get_update(state: State<AppState>) -> Option<UpdateInfo> {
    state.update.lock().clone()
}

#[cfg(windows)]
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    find_update(&app).await
}

/// Downloads the new installer (its signature is checked), then closes the
/// app cleanly and runs it; the new version starts when it's done.
#[cfg(windows)]
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let guard = |app: &AppHandle| finals_core::updates::can_install(app.state::<AppState>().engine.status.lock().as_ref());
    guard(&app)?;
    let st = app.state::<AppState>();
    if st.updating.swap(true, Ordering::SeqCst) {
        return Err("Already updating.".into());
    }
    let res = async {
        let tx = st.engine.tx.clone();
        let updater = app
            .updater_builder()
            .on_before_exit(move || {
                let _ = std::fs::write(finals_core::updates::marker_path(), b"");
                let _ = tx.send(Command::Shutdown);
                // Same grace as Quit: the engine finalises the running chunk.
                std::thread::sleep(std::time::Duration::from_millis(2500));
            })
            .build()
            .map_err(|e| e.to_string())?;
        let Some(update) = updater.check().await.map_err(|e| format!("Couldn't check for updates: {e}"))? else {
            return Err("Already up to date.".to_string());
        };
        let (mut got, h) = (0usize, app.clone());
        let bytes = update
            .download(
                |n, total| {
                    got += n;
                    if let Some(t) = total.filter(|t| *t > 0) {
                        let _ = h.emit("update-progress", (got as f64 / t as f64).min(1.0));
                    }
                },
                || {},
            )
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        // A game may have started during the download.
        guard(&app)?;
        log::info!("installing {}", update.version);
        update.install(bytes).map_err(|e| format!("Couldn't start the installer: {e}"))
    }
    .await;
    st.updating.store(false, Ordering::SeqCst);
    res
}

/// Opens a release's page on GitHub (only ever a version from the update check).
#[cfg(windows)]
#[tauri::command]
fn open_release_notes(version: String) -> Result<(), String> {
    let url = finals_core::updates::release_url(&version).ok_or("not a version")?;
    finals_core::platform::open_url(&url).map_err(|e| e.to_string())?;
    Ok(())
}

/// Shows the main window, creating it first if the app started in the tray
/// (the web view isn't loaded until someone opens it). Returns true if it
/// already existed.
fn show_main(app: &AppHandle) -> bool {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return true;
    }
    if let Some(cfg) = app.config().app.windows.iter().find(|w| w.label == "main") {
        match tauri::WebviewWindowBuilder::from_config(app, cfg).and_then(|b| b.build()) {
            Ok(w) => {
                let _ = w.set_focus();
            }
            Err(e) => log::error!("couldn't open the window: {e}"),
        }
    }
    false
}

/// Makes sure the main window exists so its page is loaded, without showing
/// or focusing it (the app started in the tray, and a window popping up over
/// the game would steal its focus). The page draws and posts the pending
/// Discord pictures. Runs on the main thread.
fn ensure_main_hidden(app: &AppHandle) {
    if app.get_webview_window("main").is_some() {
        return;
    }
    if let Some(cfg) = app.config().app.windows.iter().find(|w| w.label == "main") {
        if let Err(e) = tauri::WebviewWindowBuilder::from_config(app, cfg).and_then(|b| b.visible(false).focused(false).build()) {
            log::warn!("couldn't load the window for Discord posts: {e}");
        }
    }
}

/// Another launch (Start menu, shortcut) signals the running instance to
/// show its window, whether or not one exists yet.
fn listen_for_show(app: AppHandle) {
    #[cfg(target_os = "linux")]
    let app_for_bookmark = app.clone();
    let a = app.clone();
    let show = move || {
        let a = a.clone();
        let _ = app.run_on_main_thread(move || {
            show_main(&a);
        });
    };
    #[cfg(not(target_os = "linux"))]
    finals_core::platform::listen_for_show(show);
    // `finals-replay --bookmark`, bound to a key in the compositor, adds a
    // bookmark to the game being recorded without the game losing focus.
    #[cfg(target_os = "linux")]
    {
        let a = app_for_bookmark;
        let a2 = a.clone();
        finals_core::platform::listen_all(
            show,
            move || {
                let _ = a.state::<AppState>().engine.tx.send(Command::Bookmark);
            },
            move || {
                // Time of the press, taken before anything else is asked.
                let press_ms = finals_core::clock::now_ms();
                let (reply, answer) = crossbeam_channel::bounded(1);
                a2.state::<AppState>().engine.tx.send(Command::Clip { press_ms, reply }).map_err(|_| "the recorder isn't running".to_string())?;
                // The engine looks at its commands about every 100 ms.
                answer.recv_timeout(std::time::Duration::from_millis(900)).map_err(|_| "the recorder didn't answer".to_string())?
            },
        );
    }
}

fn main() {
    finals_core::logging::init(Some(&config_dir().join("logs").join("app.log")));
    std::panic::set_hook(Box::new(|info| {
        log::error!("panic: {info}");
    }));
    // A key bound to `finals-replay --bookmark` only asks the running copy.
    #[cfg(target_os = "linux")]
    if std::env::args().any(|a| a == "--bookmark") {
        if let Err(e) = finals_core::platform::signal_bookmark() {
            log::warn!("couldn't reach the running instance: {e}");
            std::process::exit(1);
        }
        return;
    }
    // A key bound to `finals-replay --clip` asks the running copy to save a clip and
    // says whether it did: 0 taken, 2 refused (not recording a match), 1 no
    // running copy or no answer. Nothing is printed: a wrapper uses the status.
    #[cfg(target_os = "linux")]
    if std::env::args().any(|a| a == "--clip") {
        std::process::exit(match finals_core::platform::request_clip() {
            Ok(finals_core::platform::ClipAnswer::Accepted) => 0,
            Ok(finals_core::platform::ClipAnswer::Refused(why)) => {
                log::info!("clip refused: {why}");
                2
            }
            Err(e) => {
                log::info!("clip: {e}");
                1
            }
        });
    }
    if !finals_core::platform::single_instance() {
        log::warn!("another instance is already running");
        if !finals_core::autostart::started_in_tray(std::env::args()) {
            finals_core::platform::signal_running_instance();
        }
        return;
    }
    log::info!("Finals Replay {} starting", env!("CARGO_PKG_VERSION"));

    let settings = Settings::load();
    if !Settings::path().exists() {
        let _ = settings.save();
    }
    // Keeps the Run entry pointing at this executable (or removes it).
    if let Err(e) = finals_core::autostart::apply(settings.start_with_windows) {
        log::warn!("start with Windows: {e}");
    }
    // From the Run entry: stay in the tray (setup still shows on a first run).
    // After an update the new version opens its window, even if the old one
    // was started from the Run entry.
    #[cfg(windows)]
    let after_update = finals_core::updates::take_marker();
    #[cfg(not(windows))]
    let after_update = false;
    let tray_start = finals_core::autostart::started_in_tray(std::env::args()) && settings.setup_done && !after_update;

    let builder = tauri::Builder::default();
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build()).register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
        let root = ctx.app_handle().try_state::<AppState>().map(|s| s.settings.lock().recordings_dir.clone());
        std::thread::spawn(move || match root {
            Some(root) => responder.respond(media_response(&root, &req)),
            None => responder.respond(tauri::http::Response::builder().status(503).body(Vec::new()).unwrap()),
        });
    });
    builder
        .setup(move |app| {
            let handle = app.handle().clone();
            let _ = std::fs::create_dir_all(&settings.recordings_dir);
            let _ = app.asset_protocol_scope().allow_directory(&settings.recordings_dir, true);

            let h2 = handle.clone();
            // The last game finished while THE FINALS was open: shown when it closes.
            let last_game: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let on_event: Arc<dyn Fn(EngineEvent) + Send + Sync> = Arc::new(move |ev| match ev {
                EngineEvent::Status(s) => {
                    let _ = h2.emit("status", s);
                }
                EngineEvent::SessionSaved(id) => {
                    *last_game.lock() = Some(id.clone());
                    let _ = h2.emit("session-saved", id);
                }
                EngineEvent::GameClosed => {
                    // Popping up while the game is open would steal focus from
                    // it, so the window comes back once THE FINALS closes, on
                    // that session's last game, if it was tucked away.
                    let Some(id) = last_game.lock().take() else { return };
                    let away = match h2.get_webview_window("main") {
                        Some(w) => !w.is_visible().unwrap_or(true) || w.is_minimized().unwrap_or(false),
                        None => true,
                    };
                    if away {
                        let h3 = h2.clone();
                        let _ = h2.run_on_main_thread(move || {
                            if show_main(&h3) {
                                let _ = h3.emit("open-game", id);
                            } else {
                                // A new window asks for it once loaded.
                                *h3.state::<AppState>().open_game.lock() = Some(id);
                            }
                        });
                    }
                }
                EngineEvent::SessionUpdated(id) => {
                    let _ = h2.emit("session-updated", id);
                }
                EngineEvent::GameDetected => {
                    let _ = h2.emit("game-detected", ());
                }
                EngineEvent::ClipsChanged => {
                    let _ = h2.emit("clips-changed", ());
                }
                EngineEvent::DiscordPending => {
                    let h3 = h2.clone();
                    let _ = h2.run_on_main_thread(move || {
                        let existed = h3.get_webview_window("main").is_some();
                        ensure_main_hidden(&h3);
                        // A page that was just created drains the ledger itself once loaded.
                        if existed {
                            let _ = h3.emit("discord-pending", ());
                        }
                    });
                }
            });
            let eng = engine::start(settings.clone(), on_event);
            // `--overhead-test`: run the overhead test as soon as the game is up.
            if std::env::args().any(|a| a == "--overhead-test") {
                let _ = eng.tx.send(Command::OverheadTest);
            }
            #[cfg(target_os = "linux")]
            let media = {
                let h = handle.clone();
                finals_core::media_http::MediaServer::start(Arc::new(move || {
                    h.try_state::<AppState>().map(|s| s.settings.lock().recordings_dir.clone()).unwrap_or_default()
                }))?
            };
            app.manage(AppState { settings: Mutex::new(settings.clone()), engine: eng, open_game: Mutex::new(None), exporting: Arc::new(Mutex::new(None)), mic_test: Mutex::new(None), #[cfg(windows)] update: Mutex::new(None), #[cfg(windows)] updating: Default::default(), #[cfg(target_os = "linux")] media });
            listen_for_show(handle.clone());
            #[cfg(windows)]
            watch_for_updates(handle.clone());
            if !tray_start {
                show_main(&handle);
            } else if settings.discord_auto && !settings.discord_webhook.is_empty() && finals_core::discord::has_pending() {
                // Games left unposted by the last run: load the page (hidden) to send them.
                ensure_main_hidden(&handle);
            }

            // Tray
            let open = MenuItem::with_id(app, "open", "Open Finals Replay", true, None::<&str>)?;
            let finish = MenuItem::with_id(app, "finish", "End current game now", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &finish, &quit])?;
            let mut tray = TrayIconBuilder::with_id("main").tooltip("Finals Replay").menu(&menu).show_menu_on_left_click(false);
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.on_menu_event(|app, e| match e.id.as_ref() {
                "open" => {
                    show_main(app);
                }
                "finish" => {
                    let st = app.state::<AppState>();
                    let _ = st.engine.tx.send(Command::FinishSession);
                }
                "quit" => {
                    let st = app.state::<AppState>();
                    let _ = st.engine.tx.send(Command::Shutdown);
                    // Give the engine a moment to finalise the running chunk/report.
                    std::thread::sleep(std::time::Duration::from_millis(2500));
                    app.exit(0);
                }
                _ => {}
            })
            .on_tray_icon_event(|tray, e| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                    show_main(tray.app_handle());
                }
            })
            .build(app)?;
            let _ = handle;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let st = window.state::<AppState>();
                if st.settings.lock().close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    let _ = st.engine.tx.send(Command::Shutdown);
                    std::thread::sleep(std::time::Duration::from_millis(2500));
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            take_open_game,
            export_game,
            save_report_png,
            post_discord,
            test_discord,
            discord_take_pending,
            discord_posted,
            get_settings,
            save_settings,
            list_mics,
            mic_test_start,
            mic_test_stop,
            mic_test_volume,
            mic_test_level,
            list_sessions,
            ranked_history,
            close_window,
            get_session,
            align_session,
            map_art,
            delete_session,
            delete_footage,
            update_event,
            set_event_who,
            add_event,
            set_ranked_rs,
            finish_session,
            add_live_bookmark,
            start_overhead_test,
            open_path,
            open_config_dir,
            reveal_file,
            #[cfg(target_os = "linux")]
            list_clips,
            #[cfg(target_os = "linux")]
            rename_clip,
            #[cfg(target_os = "linux")]
            delete_clip,
            #[cfg(target_os = "linux")]
            export_clip,
            #[cfg(target_os = "linux")]
            hotkey_status,
            #[cfg(target_os = "linux")]
            hotkey_from_event,
            #[cfg(target_os = "linux")]
            hotkey_conflict,
            #[cfg(target_os = "linux")]
            hotkey_apply,
            app_version,
            app_info,
            #[cfg(windows)]
            get_update,
            #[cfg(windows)]
            check_update,
            #[cfg(windows)]
            install_update,
            #[cfg(windows)]
            open_release_notes
        ])
        .run(tauri::generate_context!())
        .expect("error while running Finals Replay");
}

#[cfg(all(test, windows))]
mod media_tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=90-200", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn decodes_paths_and_serves_only_inside_root() {
        assert_eq!(percent_decode("C%3A%5CUsers%5Cme%20x.mp4"), r"C:\Users\me x.mp4");
        let root = std::env::temp_dir().join("fr_media_test");
        let _ = std::fs::create_dir_all(&root);
        let f = root.join("a.mp4");
        std::fs::write(&f, (0u8..=255).collect::<Vec<_>>()).unwrap();
        let enc = |p: &std::path::Path| p.to_string_lossy().bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        let req = tauri::http::Request::builder().uri(format!("http://media.localhost/{}", enc(&f))).header("Range", "bytes=16-31").body(Vec::new()).unwrap();
        let r = media_response(&root, &req);
        assert_eq!(r.status(), 206);
        assert_eq!(r.body(), &(16u8..=31).collect::<Vec<_>>());
        assert_eq!(r.headers()["content-range"], "bytes 16-31/256");
        let outside = std::env::temp_dir().join("fr_media_outside.mp4");
        std::fs::write(&outside, b"x").unwrap();
        let req = tauri::http::Request::builder().uri(format!("http://media.localhost/{}", enc(&outside))).body(Vec::new()).unwrap();
        assert_eq!(media_response(&root, &req).status(), 403);
    }
}
