#!/usr/bin/env bash
# Finals Replay for Linux: one-command installer for Arch Linux.
#
#   curl -fsSL https://raw.githubusercontent.com/techno2535/finals-replay-linux/main/install.sh | bash
#
# Downloads the newest release package, checks it against the release's
# SHA256SUMS, and installs it with pacman (asks for your sudo password once).
# Pass --source to build the current main branch with makepkg instead:
#
#   curl -fsSL .../install.sh | bash -s -- --source

set -euo pipefail

# Everything runs from main() at the bottom, so bash has read the whole script
# before anything executes (safe with curl | bash), and the interactive steps
# read from the terminal, not from the pipe.
main() {

REPO="techno2535/finals-replay-linux"
API="https://api.github.com/repos/$REPO/releases/latest"

say()  { printf '\033[1;36m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

mode=release
for arg in "$@"; do
  case "$arg" in
    --source) mode=source ;;
    -h|--help) echo "usage: install.sh [--source]"; exit 0 ;;
    *) die "unknown option: $arg (use --source or nothing)" ;;
  esac
done

# --- checks ---------------------------------------------------------------
[ "$(id -u)" -ne 0 ] || die "run this as your normal user, not root (it uses sudo itself)"
command -v pacman >/dev/null || die "this installer is for Arch Linux (pacman not found)"
[ "$(uname -m)" = x86_64 ] || die "only x86_64 is supported"
command -v sudo >/dev/null || die "sudo is required"
command -v curl >/dev/null || die "curl is required (sudo pacman -S curl)"
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
  warn "Hyprland doesn't seem to be running. Finals Replay only supports Hyprland;"
  warn "it will install, but capture won't work on GNOME, KDE or X11."
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

was_running=0
if pgrep -x finals-replay >/dev/null; then was_running=1; fi

# --- install ----------------------------------------------------------------
if [ "$mode" = release ]; then
  say "Looking up the latest release"
  json=$(curl -fsSL -H 'Accept: application/vnd.github+json' "$API") \
    || die "couldn't reach GitHub (is the repository public, and are you online?)"
  tag=$(printf '%s' "$json" | grep -o '"tag_name": *"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/')
  pkg_url=$(printf '%s' "$json" | grep -o '"browser_download_url": *"[^"]*\.pkg\.tar\.zst"' | head -1 | sed 's/.*"\(https[^"]*\)"$/\1/')
  sums_url=$(printf '%s' "$json" | grep -o '"browser_download_url": *"[^"]*SHA256SUMS"' | head -1 | sed 's/.*"\(https[^"]*\)"$/\1/')
  [ -n "$pkg_url" ] || die "the latest release has no package attached"
  pkg="$tmp/${pkg_url##*/}"

  say "Downloading ${pkg_url##*/} ($tag)"
  curl -fL --progress-bar -o "$pkg" "$pkg_url"

  if [ -n "$sums_url" ]; then
    curl -fsSL -o "$tmp/SHA256SUMS" "$sums_url"
    (cd "$tmp" && grep -F " ${pkg_url##*/}" SHA256SUMS | sha256sum -c --quiet -) \
      || die "checksum mismatch: the download is corrupt, try again"
    say "Checksum OK"
  else
    warn "release has no SHA256SUMS, skipping the checksum"
  fi

  say "Installing (pacman will ask for your password and pull in dependencies)"
  sudo pacman -U --needed "$pkg" </dev/tty
else
  command -v git >/dev/null || die "git is required for --source (sudo pacman -S git)"
  say "Installing build tools"
  sudo pacman -S --needed base-devel git cargo imagemagick </dev/tty
  say "Cloning $REPO"
  git clone --depth 1 "https://github.com/$REPO.git" "$tmp/src"
  say "Building (a few minutes)"
  (cd "$tmp/src/packaging/arch" && makepkg -si --needed </dev/tty)
fi

# --- done -------------------------------------------------------------------
echo
say "Finals Replay is installed."
if [ "$was_running" = 1 ]; then
  say "It was already running: quit it from the tray and start it again to use the new version."
else
  echo "    Start it from your app launcher (Finals Replay), enter your in-game name"
  echo "    once, then just play. It waits in the tray and records matches by itself."
fi
echo "    Clip key: pick one under Settings, Clip key (it sets up the Hyprland bind)."
}

main "$@"
