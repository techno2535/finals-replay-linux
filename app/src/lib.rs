//! Core library for Finals Replay.
//!
//! OCR is only the input. Everything it reads is a claim, and the logic layers
//! decide what actually happened; each layer can overrule what reached it.
//!
//! 1. **Where** (`detector::in_zone`): each kind of claim (a result, the death
//!    screen, an elim popup, the team-wipe bar, the match clock) only counts
//!    from the place and size it really appears at, measured from captures.
//!    The same words on a poster, in a tip or in rules text mean nothing.
//! 2. **Repeats** (`detector`): a claim must hold across reads where one frame
//!    can lie (a second identical killfeed row must show twice; self-elims
//!    must stay killer-less; the respawn countdown separates deaths).
//! 3. **Game state** (`session::SessionManager`): claims must fit the game.
//!    The match clock (`ClockTrack`) is ground truth: one countdown is one
//!    game, and a result followed by the HUD or a still-running clock was a
//!    misread, so the round reopens and play held meanwhile is replayed.
//!    Popups after a result are results screens, not a new game. Map and
//!    mode come from votes and from where they were read.
//! 4. **Cross-checks** (`calibrate`, `lobby`, `session::reconcile_with_killfeed`):
//!    every rebuild weighs the scoreboard (final say on counts), the killfeed
//!    (exact times and names) and screen reads against each other: one event
//!    read twice counts once, but only down to what the scoreboard shows.
//!    Derived marks are recomputed from raw reads every time, never stored.
//! 5. **Healing** (`store::upgrade_sessions`): at startup and after every save,
//!    reports made by older logic are rebuilt (`session::LOGIC_VERSION`), and
//!    mistakes that span reports are undone: a results-screen echo is folded
//!    back, a game split by a misread result is joined (clock first, then the
//!    scoreboard carrying on).
//!
//! Pure logic (testable without the game): `types`, `hud`, `text`, `detector`,
//! `session`, `calibrate`, `lobby`, `ranked`, `settings`, `store`,
//! `audio_mix`.
//! Windows plumbing: `clock`, `ocr`, `encoder`, `audio`, `mic`, `capture`, `game`,
//! `diagnostics`, `engine`.

pub mod align;
pub mod audio;
pub mod audio_mix;
#[cfg(target_os = "linux")]
#[path = "linux/audio_tap.rs"]
mod audio_tap;
pub mod autostart;
pub mod calibrate;
pub mod capture;
#[cfg(target_os = "linux")]
#[path = "linux/clips.rs"]
pub mod clips;
#[cfg(windows)]
pub mod clock;
#[cfg(target_os = "linux")]
#[path = "linux/clock.rs"]
pub mod clock;
pub mod detector;
pub mod diagnostics;
pub mod discord;
pub mod encoder;
pub mod encoder_hw;
pub mod health;
pub mod engine;
pub mod export;
pub mod game;
#[cfg(target_os = "linux")]
#[path = "linux/gst.rs"]
pub mod gst;
#[cfg(target_os = "linux")]
#[path = "linux/footage.rs"]
pub(crate) mod footage;
#[cfg(all(test, target_os = "linux"))]
#[path = "linux/testmedia.rs"]
pub(crate) mod testmedia;
#[cfg(target_os = "linux")]
#[path = "linux/mp4index.rs"]
pub(crate) mod mp4index;
#[cfg(target_os = "linux")]
#[path = "linux/media_http.rs"]
pub mod media_http;
#[cfg(target_os = "linux")]
#[path = "linux/hotkey.rs"]
pub mod hotkey;
pub mod hud;
pub mod layout;
pub mod lobby;
pub mod mic;
pub mod mic_test;
pub mod platform;
pub mod logging;
pub mod mp4info;
pub mod ocr;
pub mod overhead;
pub mod postmatch;
pub mod ranked;
pub mod seeds;
pub mod session;
pub mod settings;
pub mod sink_tap;
pub mod store;
pub mod team;
pub mod text;
pub mod types;
pub mod updates;
pub mod video;
