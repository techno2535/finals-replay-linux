# Finals Replay for Linux

An auto-recorder and match reporter for THE FINALS on Linux. Every game you play
is recorded and read as it happens. Each one becomes a report with:

- the full footage;
- your elims, deaths, assists and revives on a timeline;
- the whole lobby's scoreboard and your team's tournament scorecard;
- your ranked progress.

It sits in the tray and needs nothing from you during a game.

This is a Linux port of [Finals Replay](https://github.com/QuentinSoftpaw/finals-replay)
by **QuentinSoftpaw**. The detection, the reports and the interface are their
work. This port replaces everything that was Windows-only:

- screen capture;
- video encoding;
- audio;
- text recognition;
- tray, autostart and hotkeys.

It also adds a few things of its own. The original's history is kept in this
repository below the port's commit. The project is not affiliated with or
endorsed by QuentinSoftpaw or Embark Studios.

## Requirements

- **Arch Linux** or an Arch-based distribution (such as Omarchy, EndeavourOS or
  CachyOS). The package is built for pacman.
- **Hyprland.** Capture uses Hyprland's `ext-image-copy-capture` window source.
  GNOME, KDE and X11 are not supported.
- **PipeWire** for audio.
- A **GPU with VA-API H.264 encoding** and Mesa drivers.
- THE FINALS running through **Steam with Proton**.

It has been tested on one machine: an AMD RX 9070 with Mesa, at 3440x1440. NVIDIA
and Intel GPUs are untested. Reports from other setups are very welcome.

## Install

Paste this into a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/techno2535/finals-replay-linux/main/install.sh | bash
```

The script:

1. downloads the newest release package;
2. checks its SHA-256 checksum;
3. installs it with pacman, which asks for your password and pulls in the
   dependencies.

Run the same command again to update. [install.sh](install.sh) is short, so you
can read it first.

**Other ways to install:**

- **By hand:** download the `.pkg.tar.zst` from [Releases](../../releases) and
  run `sudo pacman -U finals-replay-*.pkg.tar.zst`.
- **From source:** run `cd packaging/arch && makepkg -si` in a checkout, or add
  `-s -- --source` after `bash` in the command above.
  - The build takes a few minutes.
  - It downloads the three OCR model files, which are SHA-256 pinned and about
    12 MB in total.
  - See [packaging/arch/README.md](packaging/arch/README.md).

**Getting started:**

1. Start **Finals Replay** from your app launcher.
2. Enter your in-game name in the first-run setup. This is how the app tells your
   elims and deaths apart from everyone else's.
3. Play.

The app waits in the tray, and reports show up under **Games** when each game
ends. With **Start on login** on, it starts hidden in the tray when you log in.
This uses an XDG autostart entry, `~/.config/autostart/finals-replay.desktop`.

To uninstall, run `sudo pacman -R finals-replay`. Your recordings and settings
stay until you delete them.

## What it does

- **Records automatically.**
  - Recording starts when you leave the main menu and pauses in menus.
  - Footage is grouped into one report per game, with all rounds of a tournament
    together.
- **Replay.**
  - Use one timeline per round or one for the whole game.
  - Click any event to jump to just before it.
  - Switch between "You" and "Team" views.
  - It has a live feed, bookmarks, fullscreen with an overlay timeline, and
    keyboard controls.
  - You can export a game as a single video.
- **Stats.**
  - Your numbers per round, and your combat, support and objective scores.
  - The full lobby: every player with their elims, assists, deaths, revives and
    scores, including leavers and backfills.
- **Team scorecard.** The team's tournament stats as the game shows them on its
  **TEAM PERFORMANCE** tab:
  - combat, objective and support score;
  - elims, assists, deaths, revives and objectives.

  Each stat's best value is highlighted, and the team's total is shown. If you
  never opened that tab, the scorecard is summed from the scoreboards instead.
  **Copy summary** and **Save image** include it.
- **Ranked.** The app tracks:
  - your placement;
  - your RS change, split into base change and performance bonus;
  - your rank score over time.

  It reconciles these from the pre-game screen, the scoreboard, the results
  screen and your next game's starting RS. From Diamond 1 up, it also shows where
  you sit on the public leaderboard.
- **Accuracy checks.**
  - The killfeed, popups and the death screen are read separately and then
    merged.
  - Every time you open the scoreboard, the app checks its own counts against it.
  - Anything can be corrected by hand.
- **Clips.** A hotkey saves the last 10 to 120 seconds (30 by default) as its own
  MP4. It also marks the moment on the game's timeline and lists it on the Clips
  page.
- **Storage limit.** When footage goes over the limit (40 GB by default), the
  oldest games lose their video first. Their reports and stats are kept. Clips
  are never removed.

## How it works on Linux

```
Hyprland (ext-image-copy-capture of the game window only)
   │  DMA-BUF frames
   ├──► VA-API H.264 (GStreamer vah264enc) ──► crash-safe 2-minute MP4 chunks
   │                                               ▲
   │    the game's own PipeWire audio stream ──────┘   (+ optional microphone)
   │
   └──► a few frames a second ──► PaddleOCR (ONNX Runtime) ──► detector ──► report
```

| Piece | How |
|---|---|
| Finding the game | Watches for the Proton game process and its Hyprland window. It only reads; nothing touches the game. |
| Capture | Hyprland's foreign-toplevel image capture of the game window: no portal dialog, no cursor, any workspace or monitor. |
| Encoding | GStreamer with VA-API on the GPU, in MP4 chunks that stay playable if the app or the PC crashes. |
| Audio | Only the game's PipeWire stream, so Discord and music stay out of the footage. A microphone can be mixed in. |
| Reading the HUD | PaddleOCR detection and recognition models, run with ONNX Runtime (statically linked) on the CPU at low priority. |
| Layout | Reads the game's display and HUD settings from its Proton prefix and maps every frame onto a 1920×1080 reference. |
| Interface | Tauri 2 (WebKitGTK) with a tray icon. |

The app is built to leave the game alone:

- recognition runs at low CPU priority;
- encoding happens on the GPU.

[PORTING.md](PORTING.md) has the design rules for the port and the details.

## Hotkeys

The app does not grab keys itself. Its keys are Hyprland binds that talk to the
running app.

- **Clip key:** choose a key under **Settings → Clip key**. The app then:
  1. writes `~/.config/hypr/finals-replay.lua`;
  2. asks before adding one guarded line to your `hyprland.lua` that loads it;
  3. reloads Hyprland, and puts the old files back if the reload reports config
     errors.

  When no match is being recorded, the key can run a fallback command instead,
  such as your own replay-buffer clipper. Set that command in Settings or with
  `$FINALS_CLIP_FALLBACK`.
- **Bookmark key:** bind any key to `finals-replay --bookmark` yourself, for
  example:
  - in plain Hyprland: `bind = , F9, exec, finals-replay --bookmark`;
  - in Omarchy's `bindings.lua`:
    `o.bind("F9", "Finals Replay bookmark", "finals-replay --bookmark")`.

## Settings

| Setting | Default | Options and notes |
|---|---|---|
| Recording quality | Low | Low is 720p30, Medium 900p30, High 1080p60, Max up to 1440p120. |
| Games to record | All | All, ranked only, or a chosen set of modes. |
| Storage limit | 40 GB | Footage over the limit is removed oldest first; reports are kept. |
| Recordings folder | `~/Videos/Finals Replay` | Uses your XDG Videos folder. |
| Game audio | On | Microphone is off by default; it has its own volume and a test. |
| Diagnostics captures | On, 3 GB cap | Saves frames and OCR results for each game, so detection can be re-run later. |
| Start on login | On | |

## Files

- **Settings and logs:** `~/.config/FinalsReplay/` (`settings.json`,
  `logs/app.log`).
- **Recordings:** `~/Videos/Finals Replay/`, with these folders and files:
  - `chunks/`
  - `sessions/` (one JSON report per game)
  - `clips/`
  - `diagnostics/`
  - `ranked_history.json`

## Known limitations

- It is Hyprland only, and has been tested on one machine with one GPU.
- Detection was tuned on 3440x1440 (21:9) footage. Other resolutions and aspect
  ratios use the original's layout logic but have had less testing on Linux.
- There is no auto-update. Re-run the install command to update.
- Most of the original's OCR test fixtures were removed from this repository
  because they show other players' names.

## Building and developing

```sh
cd app
cargo build --release      # target/release/finals-replay and the hud-replay tool
cargo test --lib
```

All HUD regions and text patterns are in
[`app/assets/hud_profile.json`](app/assets/hud_profile.json). A copy at
`~/.config/FinalsReplay/hud_profile.json` overrides it without a rebuild.

`hud-replay` re-runs detection offline:

```
hud-replay replay <diagnostics folder> --player NAME [--reocr]   re-run detection over a saved game
hud-replay ocr <screenshot> --player NAME                         dump every region's text and signals
hud-replay vod <video.mp4> --player NAME                          run detection over any recording
hud-replay rebuild <session.json> [out.json]                      re-process a saved report
hud-replay team-backfill <recordings> [--session ID] [--write]    add team scorecards to games recorded before it existed
hud-replay health <chunks folder | file.mp4>                      check recorded footage
```

`team-backfill` only prints what it found unless you pass `--write`. With
`--write`, it first saves each report it changes as `<id>.json.bak-team`. It
refuses to run while the game is running.

## Reporting issues

Open an issue with:

- your GPU and driver;
- your Hyprland version;
- what you did;
- `~/.config/FinalsReplay/logs/app.log`.

Please don't attach screenshots that show other players' names.

## License

Finals Replay is copyright © 2026 QuentinSoftpaw. The Linux port is copyright ©
2026 techno2535. Both are free software under the **GNU General Public License
v3.0 or later**; see [LICENSE](LICENSE).

These are not covered by that license:

- **The Saira fonts** in `ui/fonts` are under the SIL Open Font License; see
  `ui/fonts/OFL.txt`.
- **The rank icons and other THE FINALS artwork** belong to Embark Studios. They
  are included only to match the game's look.

THE FINALS is a trademark of Embark Studios AB. This is a fan project and isn't
affiliated with or endorsed by Embark Studios.
