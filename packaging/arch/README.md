# Arch package

Builds the checkout this folder is in (no tarball, no AUR).

## Install or upgrade

```sh
cd packaging/arch
makepkg -si
```

`makepkg` downloads the three OCR model files (SHA-256 pinned in the
PKGBUILD, about 12 MB), builds the release binary (a few minutes, needs
network once for crates and the static ONNX Runtime the `ort` crate fetches)
and installs:

- `/usr/bin/finals-replay`
- `/usr/bin/finals-replay-clip` (the clip key's wrapper, see below)
- `/usr/share/finals-replay/ocr-models/{det.onnx,rec.onnx,dict.txt}`: found
  automatically (after `$FINALS_OCR_MODELS`, before `~/.cache/FinalsReplay/ocr-models`)
- the launcher entry and `hicolor` icons (32 to 512 px)

Re-run it after pulling new commits. A running copy keeps going until you
quit it; the start-at-login entry always points at `/usr/bin/finals-replay --tray`.

## Bookmark key (Hyprland)

The app grabs no keys; bind one to the running instance in
`~/.config/hypr/bindings.lua` (Omarchy syntax):

```lua
o.bind("F9", "Finals Replay bookmark", "finals-replay --bookmark")
```

(the same thing in `hyprland.conf` syntax: `bind = , F9, exec, finals-replay --bookmark`)

## Clip key (Hyprland)

`finals-replay --clip` saves the last 30 seconds (Settings, 10 to 120) of the
match being recorded as a clip, found on the Clips page and as a marker on the
game's timeline. Its exit status says whether the app took it: 0 yes, 2 the app
is running but isn't recording a match, 1 no app or no answer within 1.4 s.
`finals-replay-clip` runs it and, when it isn't taken, runs a fallback (its
arguments, else `$FINALS_CLIP_FALLBACK`), so one key can serve both:

```lua
o.bind("F8", "Clip", "finals-replay-clip ~/.local/bin/clip-save")
```

The clip appears (and a notification says so) about 2 seconds after the press:
the recording's index is only rewritten that often, and the clip waits for it
so that it holds the very last moment.

## Window

The window has its own title bar and its class is `finals-replay` (GTK
takes the Wayland app id from the executable's name, so it stays that as long
as the binary is called `finals-replay`; `hyprctl clients` shows it), so it
tiles like any other window; no window rule is needed. If you want it
floating, match `class = "^finals-replay$"`.

## Missing GStreamer plugins

At startup the app checks for the GStreamer elements it uses and lists any
missing one, with the package to install, under the dashboard's warnings.
