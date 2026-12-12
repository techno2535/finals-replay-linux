//! Linux side of `audio`: the game's own audio, not the default output.
//!
//! The game (Wine/Proton, through pipewire-pulse) plays through PipeWire
//! output streams of its own, usually several at once (`Stream/Output/Audio`
//! nodes whose `application.process.id` is the game process). Each one is
//! captured straight from its node: `pipewiresrc target-object=<serial>` adds
//! a capture link to that stream's output ports. The stream's existing link to
//! the speakers is untouched, so nothing the user hears changes, and no
//! other application is involved. The capture is not `stream.capture.sink`,
//! which would be the whole sink's monitor.
//!
//! Streams come and go (Wine recreates them on device changes and alt-tab), so
//! `pw-dump --monitor` is followed: it prints a node's state when it appears or
//! changes and an empty object when it goes, with no polling. A stream that
//! appears is attached, one that goes is dropped.
//!
//! Each attached stream lays its samples on a `MicTimeline` (by their
//! timestamps); the emitter cuts the output into packets at a steady lag
//! behind now, starts every packet as silence and mixes whatever the streams
//! have for its span. Silent or absent streams therefore leave silence, and
//! the packets run on without gaps.

use std::collections::{BTreeMap, HashMap};
use std::io::BufReader;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};
use parking_lot::Mutex;
use serde_json::Value;

use super::AudioPacket;
use crate::audio_mix::MicTimeline;
use crate::audio_tap::{Tap, TapEvent};
use crate::clock;
use crate::encoder::{AUDIO_BLOCK, AUDIO_RATE};

/// The media class of an application's playback stream.
const OUTPUT_STREAM: &str = "Stream/Output/Audio";
/// Packets trail the clock by this much (50 ms), so samples that reach us a
/// little late still make it into their packet. Buffers reach us 5 to 9 ms
/// after their first sample at the 256-frame quantum (measured on the mic; a
/// 1024-frame quantum adds about 16 ms), so this is a margin of several times.
const LAG_100NS: i64 = 500_000;
/// Shortest packet cut (10 ms).
const MIN_FRAMES: i64 = AUDIO_RATE as i64 / 100;
/// Longest packet cut (2 s, as upstream), when catching up after a stall.
const MAX_FRAMES: i64 = AUDIO_RATE as i64 * 2;
/// How often the emitter wakes, and so the packet cadence.
const TICK: Duration = Duration::from_millis(10);
/// Wait before attaching to a stream again after its capture failed, and
/// before restarting `pw-dump` after it ended.
const RETRY: Duration = Duration::from_secs(1);
/// `application.name` Wine gives the game's streams, besides the pid match:
/// the pid property can be a container's, not the host's.
const GAME_APP_NAMES: [&str; 3] = ["THE FINALS", "Discovery-d.exe", "Discovery.exe"];

/// A playback stream as PipeWire describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamNode {
    id: u32,
    /// `object.serial`: unique for the daemon's lifetime, unlike `id` and the
    /// game's streams' shared `node.name`.
    serial: u64,
    pid: Option<u32>,
    app_name: String,
    binary: String,
}

/// The playback streams PipeWire currently has, kept from `pw-dump --monitor`'s
/// objects.
#[derive(Debug, Default)]
struct Registry {
    streams: BTreeMap<u32, StreamNode>,
}

impl Registry {
    /// Applies one batch of dumped objects; whether the stream set changed.
    fn apply(&mut self, batch: &[Value]) -> bool {
        let mut changed = false;
        for o in batch {
            let Some(id) = o.get("id").and_then(Value::as_u64).map(|i| i as u32) else { continue };
            let is_node = o.get("type").and_then(Value::as_str) == Some("PipeWire:Interface:Node");
            let props = o.get("info").and_then(|i| i.get("props"));
            match (is_node, props) {
                // `{"id": N}` alone: the object is gone.
                _ if o.get("type").is_none_or(Value::is_null) => changed |= self.streams.remove(&id).is_some(),
                (true, Some(p)) => match stream_of(id, p) {
                    Some(n) if self.streams.get(&id) != Some(&n) => {
                        self.streams.insert(id, n);
                        changed = true;
                    }
                    Some(_) => {}
                    None => changed |= self.streams.remove(&id).is_some(),
                },
                _ => {}
            }
        }
        changed
    }
}

/// The playback stream a node's `props` describe, if it is one.
fn stream_of(id: u32, p: &Value) -> Option<StreamNode> {
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let n = |k: &str| p.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
    (p.get("media.class").and_then(Value::as_str) == Some(OUTPUT_STREAM)).then_some(())?;
    Some(StreamNode {
        id,
        serial: n("object.serial")?,
        pid: n("application.process.id").map(|p| p as u32),
        app_name: s("application.name"),
        binary: s("application.process.binary"),
    })
}

/// Whether `pid` is one of `roots` or descends from one (`parent` gives a
/// process's parent).
fn in_tree(pid: u32, roots: &[u32], parent: &dyn Fn(u32) -> Option<u32>) -> bool {
    let mut p = pid;
    for _ in 0..32 {
        if roots.contains(&p) {
            return true;
        }
        match parent(p) {
            Some(pp) if pp > 1 => p = pp,
            _ => return false,
        }
    }
    false
}

/// Whether a playback stream is the game's: its process is the game or
/// inside it, or it is a Wine process with the game's application name.
fn is_game_stream(n: &StreamNode, game_pids: &[u32], parent: &dyn Fn(u32) -> Option<u32>) -> bool {
    n.pid.is_some_and(|p| in_tree(p, game_pids, parent))
        || (n.binary.to_ascii_lowercase().starts_with("wine") && GAME_APP_NAMES.iter().any(|a| n.app_name.eq_ignore_ascii_case(a)))
}

/// Parent of `pid` from `/proc/<pid>/stat` (read-only).
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces: fields follow
    // the last `)`, as "state ppid ...".
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Cuts the output timeline into contiguous packets. Frame `k` starts at
/// `origin + k / AUDIO_RATE`, computed exactly so rounding never accumulates.
#[derive(Debug, Default)]
struct Emitter {
    origin: Option<i64>,
    frames: i64,
}

impl Emitter {
    /// The next packet's start time and frame count to cover the time up to
    /// `target`, if at least 10 ms is due.
    fn next(&mut self, target: i64) -> Option<(i64, usize)> {
        let origin = *self.origin.get_or_insert(target);
        let start = origin + self.frames * 10_000_000 / AUDIO_RATE as i64;
        let due = (target - start) * AUDIO_RATE as i64 / 10_000_000;
        if due < MIN_FRAMES {
            return None;
        }
        let n = due.min(MAX_FRAMES);
        self.frames += n;
        Some((start, n as usize))
    }
}

enum Event {
    /// The playback streams now present.
    Streams(Vec<StreamNode>),
    /// A capture's pipeline reported (by the stream's serial).
    Tap(u64, TapEvent),
    /// The attempt to start a capture of a stream (by its serial) finished.
    Started(u64, anyhow::Result<Box<dyn Send>>),
}

/// A stream being captured.
struct Attached {
    /// Keeps the capture running; stops it when dropped.
    _tap: Box<dyn Send>,
    timeline: Arc<Mutex<MicTimeline>>,
}

/// Starts a capture of `node`, laying its samples on `timeline` and reporting
/// pipeline errors and the end of the stream on `events`. Blocks until the
/// stream is connected or the attempt fails.
type StartTap = dyn Fn(&StreamNode, Arc<Mutex<MicTimeline>>, Sender<Event>) -> anyhow::Result<Box<dyn Send>> + Send + Sync;

/// What `run` keeps about the game's streams.
#[derive(Default)]
struct Captures {
    attached: HashMap<u64, Attached>,
    /// Streams whose capture is being started on a thread of its own.
    starting: HashMap<u64, Arc<Mutex<MicTimeline>>>,
    /// When to try a stream again after a failure.
    retry_at: HashMap<u64, Instant>,
    /// Consecutive failed attempts per stream.
    failures: HashMap<u64, u32>,
}

/// Follows `pw-dump --monitor` on its own thread.
struct Watcher {
    child: Arc<AtomicI32>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watcher {
    fn start(tx: Sender<Event>) -> Self {
        let child = Arc::new(AtomicI32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s) = (child.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("audio-pw-watch".into())
            .spawn(move || watch(&tx, &c, &s))
            .map_err(|e| log::warn!("game audio: watcher thread: {e}"))
            .ok();
        Self { child, stop, thread }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        kill(self.child.load(Ordering::Relaxed));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn kill(pid: i32) {
    if pid > 0 {
        // SAFETY: plain signal to our own child process.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

fn watch(tx: &Sender<Event>, child_pid: &AtomicI32, stop: &AtomicBool) {
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        match Command::new("pw-dump").args(["--monitor", "--no-colors"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
            Ok(mut child) => {
                child_pid.store(child.id() as i32, Ordering::Relaxed);
                // Stopped between the check above and the pid being visible.
                if stop.load(Ordering::Relaxed) {
                    kill(child.id() as i32);
                }
                if let Some(out) = child.stdout.take() {
                    let mut reg = Registry::default();
                    let mut first = true;
                    for batch in serde_json::Deserializer::from_reader(BufReader::new(out)).into_iter::<Vec<Value>>() {
                        let Ok(batch) = batch else { break };
                        if reg.apply(&batch) || first {
                            first = false;
                            if tx.send(Event::Streams(reg.streams.values().cloned().collect())).is_err() {
                                break;
                            }
                        }
                    }
                }
                child_pid.store(0, Ordering::Relaxed);
                let _ = child.kill();
                let _ = child.wait();
                // PipeWire is gone: nothing to capture until it is back.
                let _ = tx.send(Event::Streams(Vec::new()));
            }
            Err(e) if !warned => {
                log::warn!("game audio: cannot run pw-dump: {e}");
                warned = true;
            }
            Err(_) => {}
        }
        // Backoff before asking again, in slices so a stop isn't held up.
        let until = Instant::now() + RETRY;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Sends the game's audio as continuous PCM packets (s16 stereo 48k, stamped on
/// the `clock` timeline, silence padded in so the stream never has gaps) until
/// `stop`.
pub(super) fn spawn_loopback(tx: Sender<AudioPacket>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-loopback".into())
        .spawn(move || run(&tx, &stop, &|| crate::game::find_processes(crate::settings::DEFAULT_GAME_PROCESS)))
        .unwrap_or_else(|e| {
            log::error!("game audio: cannot start its thread: {e}");
            std::thread::spawn(|| {})
        })
}

fn run(tx: &Sender<AudioPacket>, stop: &AtomicBool, game_pids: &dyn Fn() -> Vec<u32>) {
    let (ev_tx, ev_rx) = crossbeam_channel::unbounded::<Event>();
    let _watcher = Watcher::start(ev_tx.clone());
    run_with(tx, stop, game_pids, &(Arc::new(start_tap) as Arc<StartTap>), ev_tx, ev_rx);
}

/// The capture of one of the game's streams: from its node, after the stream's
/// own volume, never the sink's monitor.
fn start_tap(n: &StreamNode, timeline: Arc<Mutex<MicTimeline>>, events: Sender<Event>) -> anyhow::Result<Box<dyn Send>> {
    let serial = n.serial;
    // A stream that disappears must not send us to the default source, and
    // the capture must not be the sink's monitor.
    let props = [
        ("node.name", "finals-replay-game-audio"),
        ("node.description", "Finals Replay game audio"),
        ("node.dont-reconnect", "true"),
        ("node.dont-fallback", "true"),
        ("stream.capture.sink", "false"),
    ];
    // Errors while connecting come back as the result of the start, not as
    // events, or the attempt would be handled twice.
    let connected = Arc::new(AtomicBool::new(false));
    let flag = connected.clone();
    let tap = Tap::start(
        Some(&serial.to_string()),
        &props,
        move |qpc, frames| timeline.lock().push(qpc, frames),
        move |e| {
            if flag.load(Ordering::Relaxed) {
                let _ = events.send(Event::Tap(serial, e));
            }
        },
    )?;
    connected.store(true, Ordering::Relaxed);
    Ok(Box::new(tap))
}

fn run_with(
    tx: &Sender<AudioPacket>,
    stop: &AtomicBool,
    game_pids: &dyn Fn() -> Vec<u32>,
    start: &Arc<StartTap>,
    ev_tx: Sender<Event>,
    ev_rx: crossbeam_channel::Receiver<Event>,
) {
    let mut streams: Vec<StreamNode> = Vec::new();
    let mut caps = Captures::default();
    let mut out = Emitter::default();
    let mut dirty = false;

    while !stop.load(Ordering::Relaxed) {
        let first = match ev_rx.recv_timeout(TICK) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        for ev in first.into_iter().chain(ev_rx.try_iter()) {
            match ev {
                Event::Streams(s) => {
                    streams = s;
                    dirty = true;
                }
                Event::Started(serial, result) => {
                    let Some(timeline) = caps.starting.remove(&serial) else { continue };
                    let present = streams.iter().any(|n| n.serial == serial);
                    match result {
                        Ok(tap) => {
                            match streams.iter().find(|n| n.serial == serial) {
                                Some(n) => log::info!("game audio: capturing stream {serial} (node {}, pid {:?}, {})", n.id, n.pid, n.app_name),
                                None => log::info!("game audio: capturing stream {serial}"),
                            }
                            caps.failures.remove(&serial);
                            caps.attached.insert(serial, Attached { _tap: tap, timeline });
                            // Dropped again below if the stream went meanwhile.
                            dirty = true;
                        }
                        // Gone while connecting (a stream that lives for a
                        // moment): nothing to capture, nothing to warn about.
                        Err(e) if !present => log::info!("game audio: stream {serial} went before its capture started ({e:#})"),
                        Err(e) => {
                            // Still there: try again, for as long as it is, so
                            // the game's audio is never silently missed.
                            let n = caps.failures.entry(serial).or_default();
                            *n += 1;
                            if *n == 1 || *n % 10 == 0 {
                                log::warn!("game audio: cannot capture stream {serial} (attempt {n}): {e:#}; retrying");
                            }
                            caps.retry_at.insert(serial, Instant::now() + RETRY);
                        }
                    }
                }
                Event::Tap(serial, TapEvent::Error(e)) => {
                    log::warn!("game audio: capture of stream {serial} failed: {e}; retrying");
                    caps.attached.remove(&serial);
                    caps.retry_at.insert(serial, Instant::now() + RETRY);
                }
                Event::Tap(serial, TapEvent::Eos) => {
                    log::info!("game audio: stream {serial} ended");
                    caps.attached.remove(&serial);
                    caps.retry_at.insert(serial, Instant::now() + RETRY);
                }
            }
        }
        let now = Instant::now();
        caps.retry_at.retain(|_, t| {
            let waiting = *t > now;
            dirty |= !waiting;
            waiting
        });
        if dirty {
            dirty = false;
            attach_game_streams(&streams, &mut caps, start, &ev_tx, game_pids);
        }
        while let Some((qpc, frames)) = out.next(clock::qpc_100ns() - LAG_100NS) {
            let mut pcm = vec![0u8; frames * AUDIO_BLOCK as usize];
            for a in caps.attached.values() {
                a.timeline.lock().mix_into(qpc, &mut pcm, 1.0);
            }
            let _ = tx.try_send(AudioPacket { qpc_100ns: qpc, pcm });
        }
    }
}

/// Brings the captures in line with the game's streams among `streams`.
/// Starting one can block for up to 30 s (a stream that went between being
/// listed and connected is waited for), so each start runs on its own thread
/// and reports back with `Event::Started`; the packets keep flowing meanwhile.
fn attach_game_streams(streams: &[StreamNode], caps: &mut Captures, start: &Arc<StartTap>, ev_tx: &Sender<Event>, game_pids: &dyn Fn() -> Vec<u32>) {
    let pids = game_pids();
    let wanted: Vec<&StreamNode> = streams.iter().filter(|n| is_game_stream(n, &pids, &parent_pid)).collect();
    let is_wanted = |serial: &u64| wanted.iter().any(|n| n.serial == *serial);
    caps.attached.retain(|serial, _| {
        let keep = is_wanted(serial);
        if !keep {
            log::info!("game audio: stream {serial} is gone");
        }
        keep
    });
    caps.failures.retain(|serial, _| is_wanted(serial));
    caps.retry_at.retain(|serial, _| is_wanted(serial));
    for n in wanted {
        if caps.attached.contains_key(&n.serial) || caps.starting.contains_key(&n.serial) || caps.retry_at.contains_key(&n.serial) {
            continue;
        }
        let timeline = Arc::new(Mutex::new(MicTimeline::default()));
        caps.starting.insert(n.serial, timeline.clone());
        let (node, start, events) = (n.clone(), start.clone(), ev_tx.clone());
        let spawned = std::thread::Builder::new().name("audio-tap-start".into()).spawn(move || {
            let result = start(&node, timeline, events.clone());
            let _ = events.send(Event::Started(node.serial, result));
        });
        if let Err(e) = spawned {
            log::warn!("game audio: cannot start a capture thread: {e}");
            caps.starting.remove(&n.serial);
            caps.retry_at.insert(n.serial, Instant::now() + RETRY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed real `pw-dump --monitor` start: Spotify, Firefox (idle), the
    /// game's three playback streams and its voice-chat capture stream
    /// (names and host details anonymised), then a later batch removing one
    /// stream and recreating it.
    const DUMP: &str = r#"[
      {"id":33,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"alsa_output.pci-0000_0a_00.6.analog-stereo","object.serial":59}}},
      {"id":115,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"Spotify","media.class":"Stream/Output/Audio","node.name":"spotify","object.serial":1047}}},
      {"id":59,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"Firefox","application.process.binary":"firefox-bin","application.process.id":764208,"media.class":"Stream/Output/Audio","node.name":"Firefox","object.serial":900}}},
      {"id":109,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"THE FINALS","application.process.binary":"wine64-preloader","application.process.id":3431363,"media.class":"Stream/Output/Audio","media.name":"audio stream #1","node.name":"THE FINALS","object.serial":1218}}},
      {"id":107,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"THE FINALS","application.process.binary":"wine64-preloader","application.process.id":3431363,"media.class":"Stream/Output/Audio","media.name":"audio stream #2","node.name":"THE FINALS","object.serial":1223}}},
      {"id":118,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"THE FINALS","application.process.binary":"wine64-preloader","application.process.id":3431363,"media.class":"Stream/Input/Audio","node.name":"THE FINALS","object.serial":1342}}},
      {"id":120,"type":"PipeWire:Interface:Port","info":{"props":{"port.name":"output_FL","object.serial":1345}}}
    ]"#;

    fn dump() -> Vec<Value> {
        serde_json::from_str(DUMP).unwrap()
    }

    fn registry() -> Registry {
        let mut r = Registry::default();
        assert!(r.apply(&dump()));
        r
    }

    #[test]
    fn registry_keeps_only_playback_streams() {
        let r = registry();
        assert_eq!(r.streams.keys().copied().collect::<Vec<_>>(), vec![59, 107, 109, 115]);
        let game = &r.streams[&107];
        assert_eq!((game.serial, game.pid), (1223, Some(3431363)));
        assert_eq!(r.streams[&115].pid, None);
    }

    #[test]
    fn registry_follows_removal_and_recreation() {
        let mut r = registry();
        // Same state again: no change.
        assert!(!r.apply(&dump()));
        // A bare id: the node is gone.
        let gone: Vec<Value> = serde_json::from_str(r#"[{"id":107}]"#).unwrap();
        assert!(r.apply(&gone));
        assert!(!r.streams.contains_key(&107));
        assert!(!r.apply(&gone));
        // Recreated with a new id and serial.
        let new: Vec<Value> = serde_json::from_str(
            r#"[{"id":150,"type":"PipeWire:Interface:Node","info":{"props":{"application.name":"THE FINALS","application.process.binary":"wine64-preloader","application.process.id":3431363,"media.class":"Stream/Output/Audio","object.serial":1500}}}]"#,
        )
        .unwrap();
        assert!(r.apply(&new));
        assert_eq!(r.streams[&150].serial, 1500);
        // A node that stops being a playback stream leaves.
        let other: Vec<Value> =
            serde_json::from_str(r#"[{"id":150,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Input/Audio","object.serial":1500}}}]"#).unwrap();
        assert!(r.apply(&other));
        assert!(!r.streams.contains_key(&150));
    }

    #[test]
    fn matches_the_games_streams_only() {
        let r = registry();
        // Wine's streams are in the game's process; /proc is not consulted.
        let parent = |_: u32| None;
        let hit: Vec<u32> = r.streams.values().filter(|n| is_game_stream(n, &[3431363], &parent)).map(|n| n.id).collect();
        assert_eq!(hit, vec![107, 109]);
        // Without the pid, the Wine application name still finds them, and still
        // not Firefox or Spotify.
        let hit: Vec<u32> = r.streams.values().filter(|n| is_game_stream(n, &[], &parent)).map(|n| n.id).collect();
        assert_eq!(hit, vec![107, 109]);
    }

    #[test]
    fn a_stream_from_inside_the_games_process_tree_matches() {
        // 500 (game) <- 600 <- 700 (the stream's process); 800 is unrelated.
        let parent = |p: u32| match p {
            700 => Some(600),
            600 => Some(500),
            500 => Some(400),
            800 => Some(1),
            _ => None,
        };
        assert!(in_tree(700, &[500], &parent));
        assert!(in_tree(500, &[500], &parent));
        assert!(!in_tree(800, &[500], &parent));
        assert!(!in_tree(700, &[], &parent));
        // The game being an ancestor of an app does not make the game a
        // descendant of it: only the stream's own ancestry is walked.
        assert!(!in_tree(400, &[500], &parent));
        let n = StreamNode { id: 1, serial: 1, pid: Some(700), app_name: "other".into(), binary: "helper".into() };
        assert!(is_game_stream(&n, &[500], &parent));
        let firefox = StreamNode { pid: Some(800), ..n };
        assert!(!is_game_stream(&firefox, &[500], &parent));
    }

    #[test]
    fn parent_pid_reads_proc() {
        assert_eq!(parent_pid(std::process::id()), Some(unsafe { libc::getppid() } as u32));
    }

    #[test]
    fn emitter_packets_are_contiguous_and_cover_the_time() {
        let mut e = Emitter::default();
        assert_eq!(e.next(1_000_000), None, "the first call only sets the origin");
        assert_eq!(e.next(1_050_000), None, "5 ms is not due yet");
        let mut end = 1_000_000;
        let mut total = 0i64;
        // Time advancing in uneven 10 to 25 ms steps.
        for (i, target) in (0..200).map(|i| 1_000_000 + (i + 1) * 130_000 + (i % 3) * 20_000).enumerate() {
            while let Some((start, n)) = e.next(target) {
                let expect = 1_000_000 + total * 10_000_000 / AUDIO_RATE as i64;
                assert_eq!(start, expect, "packet {i} starts where the last ended");
                assert!(start >= end);
                total += n as i64;
                end = start + n as i64 * 10_000_000 / AUDIO_RATE as i64;
            }
        }
        // At most one 10 ms packet's worth is left undelivered.
        let last_target = 1_000_000 + 200 * 130_000 + 20_000;
        assert!((0..100_000).contains(&(last_target - end)), "{}", last_target - end);
    }

    #[test]
    fn emitter_catches_up_in_bounded_packets() {
        let mut e = Emitter::default();
        e.next(0);
        // 5 s behind: 2 s packets, then the rest.
        let (s, n) = e.next(50_000_000).unwrap();
        assert_eq!((s, n as i64), (0, MAX_FRAMES));
        assert_eq!(e.next(50_000_000).unwrap().1 as i64, MAX_FRAMES);
        assert_eq!(e.next(50_000_000).unwrap().1 as i64, AUDIO_RATE as i64);
        assert_eq!(e.next(50_000_000), None);
    }

    #[test]
    fn silent_streams_leave_silence_and_audio_lands_in_place() {
        let tl = Mutex::new(MicTimeline::default());
        // A stream delivering 480 frames of 1000 starting 5 ms into a packet.
        tl.lock().push(50_000, &vec![[1000, -1000]; 480]);
        let mut pcm = vec![0u8; 960 * AUDIO_BLOCK as usize];
        tl.lock().mix_into(0, &mut pcm, 1.0);
        let at = |k: usize| i16::from_le_bytes([pcm[k * 4], pcm[k * 4 + 1]]);
        assert_eq!((at(239), at(240), at(719), at(720)), (0, 1000, 1000, 0));
        // An empty timeline changes nothing.
        let mut quiet = vec![0u8; 100 * AUDIO_BLOCK as usize];
        Mutex::new(MicTimeline::default()).lock().mix_into(0, &mut quiet, 1.0);
        assert!(quiet.iter().all(|b| *b == 0));
    }

    fn write_wav(path: &std::path::Path, rate: u32, samples: &[i16]) {
        let mut b = Vec::new();
        let data = (samples.len() * 2) as u32;
        b.extend(b"RIFF");
        b.extend((36 + data).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend([1, 0, 2, 0]);
        b.extend(rate.to_le_bytes());
        b.extend((rate * 4).to_le_bytes());
        b.extend([4, 0, 16, 0]);
        b.extend(b"data");
        b.extend(data.to_le_bytes());
        b.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        std::fs::write(path, b).unwrap();
    }

    /// End to end on this machine's PipeWire (`--ignored`), inaudibly: a 440 Hz
    /// tone (amplitude 16000) played by `pw-play` at stream volume 0.5 into a
    /// temporary null sink, found by process id and captured through the real
    /// loop for 8 s. Writes `game.wav` to `$FR_AUDIO_OUT` (default: the temp
    /// dir) and prints RMS per second (5657 if the capture is after the
    /// stream's volume, 11314 if before), continuity and the delivery lag.
    #[test]
    #[ignore]
    fn live_capture_of_a_stream_by_pid() {
        use std::io::Write;
        crate::logging::init(None);
        let dir = std::path::PathBuf::from(std::env::var("FR_AUDIO_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string()));
        let tone: Vec<i16> = (0..48_000 * 12)
            .flat_map(|i| {
                let s = (16000.0 * (i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin()) as i16;
                [s, s]
            })
            .collect();
        let wav = dir.join("sine.wav");
        write_wav(&wav, 48_000, &tone);
        // The null sink lives as long as this pw-cli does.
        let mut cli = Command::new("pw-cli").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        writeln!(
            cli.stdin.as_mut().unwrap(),
            "create-node adapter {{ factory.name=support.null-audio-sink node.name=frl-test-null media.class=Audio/Sink object.linger=false audio.position=[FL,FR] }}"
        )
        .unwrap();
        // Never play unless the null sink exists: a missing target would send the
        // tone to the user's speakers.
        let sink_up = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            Command::new("pw-dump").output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("\"frl-test-null\""))
        });
        if !sink_up {
            let _ = cli.kill();
            let _ = cli.wait();
            panic!("the null sink was not created; nothing was played");
        }
        // pw-play sets no process id of its own (native clients don't), so it is
        // given one, as pipewire-pulse gives Wine's: the child of this process.
        let pid = std::process::id();
        let props = format!("{{ node.dont-fallback=true node.dont-reconnect=true application.process.id={pid} }}");
        let mut play = Command::new("pw-play")
            .args(["--target", "frl-test-null", "--volume", "0.5", "-P", &props])
            .arg(&wav)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, rx) = crossbeam_channel::bounded::<AudioPacket>(2_000);
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let t = std::thread::spawn(move || run(&tx, &st, &move || vec![pid]));
        let begin = Instant::now();
        let mut pkts = Vec::new();
        while begin.elapsed() < Duration::from_secs(8) {
            if let Ok(p) = rx.recv_timeout(Duration::from_millis(50)) {
                pkts.push((clock::qpc_100ns(), p));
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let _ = play.kill();
        let _ = play.wait();
        // pw-cli spins on a closed stdin: end it by signal.
        let _ = cli.kill();
        let _ = cli.wait();

        let mut all: Vec<i16> = Vec::new();
        let (mut worst_gap, mut lag_min, mut lag_max) = (0i64, i64::MAX, 0i64);
        for w in pkts.windows(2) {
            worst_gap = worst_gap.max((w[1].1.qpc_100ns - (w[0].1.qpc_100ns + w[0].1.duration_100ns())).abs());
        }
        for (at, p) in &pkts {
            let l = at - (p.qpc_100ns + p.duration_100ns());
            lag_min = lag_min.min(l);
            lag_max = lag_max.max(l);
            all.extend(p.pcm.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
        }
        write_wav(&dir.join("game.wav"), 48_000, &all);
        let per_sec: Vec<i64> = all
            .chunks(96_000)
            .filter(|c| c.len() == 96_000)
            .map(|c| (c.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / c.len() as f64).sqrt() as i64)
            .collect();
        // 10 ms windows with no signal once the tone is up: dropouts.
        let first = all.iter().position(|s| *s != 0).unwrap_or(0);
        let dropouts = all[first..].chunks(960).filter(|c| c.len() == 960 && c.iter().all(|s| *s == 0)).count();
        eprintln!(
            "{} packets, {:.1} s, RMS per second {per_sec:?}, worst timestamp gap/overlap {} ticks (100 ns), delivery lag {}..{} ms behind packet end, silent 10 ms windows after the tone starts: {dropouts}",
            pkts.len(),
            all.len() as f64 / 96_000.0,
            worst_gap,
            lag_min / 10_000,
            lag_max / 10_000
        );
        assert!(per_sec.len() >= 5);
    }

    /// The real game, while it runs (`--ignored`): 10 s through `spawn_loopback`
    /// itself, written to `game-live.wav` in `$FR_AUDIO_OUT`, with RMS per
    /// second, timestamp continuity and the number of silent 10 ms windows.
    #[test]
    #[ignore]
    fn live_capture_of_the_game() {
        crate::logging::init(None);
        let dir = std::path::PathBuf::from(std::env::var("FR_AUDIO_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string()));
        let (tx, rx) = crossbeam_channel::bounded::<AudioPacket>(2_000);
        let stop = Arc::new(AtomicBool::new(false));
        let t = super::spawn_loopback(tx, stop.clone());
        let begin = Instant::now();
        let mut pkts = Vec::new();
        while begin.elapsed() < Duration::from_secs(10) {
            if let Ok(p) = rx.recv_timeout(Duration::from_millis(50)) {
                pkts.push((crate::clock::qpc_100ns(), p));
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let worst = pkts.windows(2).map(|w| (w[1].1.qpc_100ns - (w[0].1.qpc_100ns + w[0].1.duration_100ns())).abs()).max().unwrap_or(0);
        let lags: Vec<i64> = pkts.iter().map(|(at, p)| (at - (p.qpc_100ns + p.duration_100ns())) / 10_000).collect();
        eprintln!("receipt lag behind packet end: {}..{} ms", lags.iter().min().unwrap_or(&0), lags.iter().max().unwrap_or(&0));
        let all: Vec<i16> = pkts.iter().flat_map(|(_, p)| p.pcm.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c))).collect();
        write_wav(&dir.join("game-live.wav"), 48_000, &all);
        let per_sec: Vec<i64> =
            all.chunks(96_000).map(|c| (c.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / c.len() as f64).sqrt() as i64).collect();
        let silent = all.chunks(960).filter(|c| c.iter().all(|s| *s == 0)).count();
        eprintln!(
            "{} packets, {:.1} s, RMS per second {per_sec:?}, worst timestamp gap/overlap {worst} ticks, silent 10 ms windows {silent}/{}",
            pkts.len(),
            all.len() as f64 / 96_000.0,
            all.len() / 960
        );
    }

    /// A starter that fails `fail` times per stream, after `delay`, then works.
    fn fake_start(fail: u32, delay: Duration, calls: Arc<Mutex<HashMap<u64, u32>>>) -> Arc<StartTap> {
        Arc::new(move |n: &StreamNode, _tl, _ev| {
            let k = {
                let mut c = calls.lock();
                let k = c.entry(n.serial).or_default();
                *k += 1;
                *k
            };
            std::thread::sleep(delay);
            if k <= fail { Err(anyhow::anyhow!("defined target not found")) } else { Ok(Box::new(()) as Box<dyn Send>) }
        })
    }

    fn game_stream(serial: u64) -> StreamNode {
        StreamNode { id: serial as u32, serial, pid: Some(4242), app_name: "THE FINALS".into(), binary: "wine64-preloader".into() }
    }

    /// Runs the loop for `secs` with the game's `streams` announced at 0.1 s
    /// (`later` at `later_at` s), returning how many frames of audio came out
    /// (the packets' coverage of the clock, not their number: a loop that is
    /// late under load emits fewer, larger packets for the same time).
    fn drive(start: Arc<StartTap>, streams: Vec<StreamNode>, later: Option<(f64, Vec<StreamNode>)>, secs: f64) -> usize {
        let (tx, rx) = crossbeam_channel::bounded::<AudioPacket>(100_000);
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded::<Event>();
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let evs = ev_tx.clone();
        let t = std::thread::spawn(move || run_with(&tx, &st, &|| vec![4242], &start, evs, ev_rx));
        std::thread::sleep(Duration::from_millis(100));
        ev_tx.send(Event::Streams(streams)).unwrap();
        let begin = Instant::now();
        if let Some((at, s)) = later {
            std::thread::sleep(Duration::from_secs_f64(at).saturating_sub(begin.elapsed()));
            ev_tx.send(Event::Streams(s)).unwrap();
        }
        std::thread::sleep(Duration::from_secs_f64(secs).saturating_sub(begin.elapsed()));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        rx.try_iter().map(|p| p.pcm.len() / AUDIO_BLOCK as usize).sum()
    }

    #[test]
    fn a_slow_start_does_not_stall_the_packets() {
        // The failed start of 22:28:10 blocked the loop for 30 s. Here a start
        // takes 1.5 s, longer than the whole run; audio must keep coming at the
        // clock's pace. A stalled loop delivers nothing before the start ends,
        // so half the run's time in audio, however the packets are cut up by a
        // busy machine, is far from a stall and well within what load leaves.
        let calls = Arc::new(Mutex::new(HashMap::new()));
        let n = drive(fake_start(1, Duration::from_millis(1500), calls), vec![game_stream(7)], None, 1.2);
        let ms = n as i64 * 1000 / AUDIO_RATE as i64;
        assert!(ms >= 500, "only {ms} ms of audio in 1.2 s");
    }

    #[test]
    fn a_failed_start_of_a_stream_that_stays_is_retried() {
        let calls = Arc::new(Mutex::new(HashMap::new()));
        drive(fake_start(2, Duration::from_millis(10), calls.clone()), vec![game_stream(7)], None, 3.5);
        assert_eq!(calls.lock().get(&7), Some(&3), "two failures, one retry each after RETRY, then it holds");
    }

    #[test]
    fn a_stream_that_went_is_not_retried() {
        let calls = Arc::new(Mutex::new(HashMap::new()));
        // Fails after 0.5 s; the stream is withdrawn at 0.3 s.
        drive(fake_start(u32::MAX, Duration::from_millis(500), calls.clone()), vec![game_stream(7)], Some((0.3, vec![])), 2.5);
        assert_eq!(calls.lock().get(&7), Some(&1));
    }
}
