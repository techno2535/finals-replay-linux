# Linux port: working rules

This repository ports Finals Replay to Linux (Arch / Omarchy, Hyprland,
PipeWire, AMD RX 9070 with VA-API). The original Windows project is
[QuentinSoftpaw/finals-replay](https://github.com/QuentinSoftpaw/finals-replay).
These are the working rules for changes to the port.

## Goals

- Behave as close to 1:1 with the Windows app as the platform allows: same
  features, same UI, same reports, same detection results on the same frames.
- Stay mergeable with upstream. Detection logic will keep improving upstream;
  merging the original's `master` must stay cheap.

## Approved product decisions

- **Capture**: only the game's own window, on whatever workspace/monitor it is
  on, captured straight from Hyprland (ext-image-copy-capture of that
  toplevel; see "Capture source" below): no dialog, no cursor, no border.
  Never the whole monitor.
- **Audio**: only the game's own audio (its PipeWire stream), not the default
  output device, so Discord/music never land in footage. Optional microphone
  as upstream.
- **Chunks are crash-safe**: fragmented MP4, so a crash loses about a second,
  not a whole chunk. Chunk length and naming stay as upstream.
- **Global bookmark hotkey**: upstream has only the "Bookmark now" button, so
  this is new on Linux. The user binds a key in Hyprland to
  `finals-replay --bookmark`, which tells the running instance (over
  `linux/instance.rs`'s socket) to add a bookmark; nothing is grabbed by the
  app and only the bound key is consumed:
  `bind = , F9, exec, finals-replay --bookmark` (any key; use the binary's
  full path if it isn't on `PATH`). Chosen over the
  `hyprland_global_shortcuts_v1` protocol because it needs no Wayland
  protocol code and works the same under any compositor with key binds.
- **No auto-updater** (upstream's points at Windows releases). Remove its UI
  cleanly.
- **Clips** (approved later): `finals-replay --clip` saves the last
  `clip_seconds` of the match being recorded as its own MP4 in
  `<recordings>/clips/`, cut losslessly from the chunks (`export::cut_chunks`),
  with a marker on the game's timeline and a Clips page. Its exit status tells
  a wrapper (`finals-replay-clip`) whether the app took it, so the user's own
  replay-buffer clipper (F8) stays the fallback for menus and other games.
  Clips are never touched by retention. Not wanted: exporting whole games from
  a different tool, replacing the user's clipper.

## Code layout rules

1. **Pure-logic modules are upstream's files and stay byte-identical** unless a
   change is unavoidable; if so, keep it to a `#[cfg]` line or two. Pure
   modules: `types hud text detector session calibrate lobby ranked settings
   store audio_mix layout postmatch overhead align(logic part) mp4info`.
2. **Platform modules** keep upstream's Windows file untouched behind
   `#[cfg(windows)]`, and get a Linux implementation in `app/src/linux/` with
   the **same module path and the same public API** (names, signatures,
   semantics, units), so callers don't change. Select in `lib.rs`, e.g.
   `#[cfg(windows)] pub mod clock;` /
   `#[cfg(target_os = "linux")] #[path = "linux/clock.rs"] pub mod clock;`.
   Where a file mixes pure code and Windows calls (e.g. `ocr.rs`: image
   preprocessing is pure, only `Ocr` is Windows), gate only the Windows items
   in place and re-export the Linux item, rather than copying the pure code.
3. Platform types leaking into shared signatures (e.g. `HWND`) become a small
   platform alias/newtype in one place, not `#[cfg]` sprinkled through callers.
4. Windows dependencies go under `[target.'cfg(windows)'.dependencies]`, Linux
   ones under `[target.'cfg(target_os = "linux")'.dependencies]`.
5. Both must stay green:
   - `cargo test --lib` and `cargo build` on Linux (from `app/`)
   - `cargo check --target x86_64-pc-windows-msvc --lib` (keeps upstream's
     Windows build intact for merges)
   - `cargo clippy --all-targets` with no new warnings in files you touched.

## Code standards

- Match upstream's style: its comment voice (plain, explains *why*, doc
  comments on modules and non-obvious items), naming, error handling with
  `anyhow`, `log` macros. No comments that narrate the obvious.
- No `unwrap()`/`expect()` on anything that can fail at runtime (I/O, IPC,
  media, parsing of external data). No `todo!()`/`unimplemented!()` in merged
  code; a not-yet-ported path returns a clear `Err`.
- No busy loops or polling where an event source exists (Hyprland socket2
  events, PipeWire/GStreamer bus messages). Where polling is unavoidable, say
  why and keep it cheap.
- Threads are named; every thread stops when its stop flag is set; nothing
  blocks shutdown.
- Never touch the game process (no ptrace, no /proc/<pid>/mem, nothing
  injected). Reading `/proc/<pid>/comm|cmdline|stat` and Hyprland/PipeWire
  metadata is fine.
- Timestamps: one monotonic clock (`clock.rs`) for frames, audio and events;
  same units as upstream (100 ns ticks, epoch ms conversion).
- Tests for logic you add (parsers, mappings, timestamp math). Don't weaken or
  delete upstream tests; if one can't run on Linux, gate it and say why.

## Decisions from spikes

- **Replay video transport** (spike/playback): WebKitGTK only hands `<video>`
  URLs with schemes it knows to GStreamer, so upstream's `media://` protocol
  and Tauri's asset protocol both fail (MEDIA_ERR_SRC_NOT_SUPPORTED). Serve
  footage from a 127.0.0.1 HTTP server on a random port with a random token in
  the URL, reusing `media_response`'s checks (canonical path inside the
  recordings folder, exact byte ranges). The spike's `serve_http` is a
  reference. Hardware decode (`vah264dec`) is picked automatically.
- **Chunk container**: WebKitGTK can't seek or get the duration of fragmented
  MP4 reliably. For crash safety, use `mp4mux` "robust muxing"
  (`reserved-max-duration` + `reserved-moov-update-period`): a normal MP4 with
  the moov at the front, rewritten every few seconds, so a crash loses only the
  last seconds and the file still seeks well. Verify it plays and seeks in the
  app before relying on it; fall back to remuxing each closed fragmented chunk
  to faststart. Keyframe interval about 2 s.
- **Capture source** (port/capture): Hyprland 0.57 advertises
  `ext_image_copy_capture_manager_v1` +
  `ext_foreign_toplevel_image_capture_source_manager_v1` and
  `hyprland_toplevel_mapping_manager_v1` (foreign toplevel -> window address),
  so the game's window is captured straight from the compositor: no portal, no
  picker, no dialog on any launch, works for XWayland windows and for windows on
  a workspace that isn't shown, no cursor, no border. Frames are DMA-BUFs (GBM)
  that go to `vapostproc` + `vah264enc` without leaving the GPU. This replaces
  the portal ScreenCast approach in "Approved product decisions" (the portal
  would need a one-time picker, and its restore token can't be relied on to
  find a window that is new each launch); `linux/capture/source.rs` is the seam
  for adding it as a fallback.
