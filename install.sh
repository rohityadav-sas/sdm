#!/bin/sh
# Smart Download Manager (SDM) installer for Linux and macOS
#   curl -fsSL https://raw.githubusercontent.com/rohityadav-sas/sdm/main/install.sh | sh
set -eu

repo="rohityadav-sas/sdm"
dir="$HOME/.local/bin"
die() { printf 'sdm: error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

case "$(uname -s)" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  *) die "unsupported OS (on Windows use install.ps1)" ;;
esac
case "$(uname -m)" in
  x86_64|amd64)  arch=x86_64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

if have curl; then fetch() { curl -fsSL "$1" -o "$2"; }
elif have wget; then fetch() { wget -qO "$2" "$1"; }
else die "curl or wget is required"; fi
if have sha256sum; then check() { sha256sum -c -; }
else check() { shasum -a 256 -c -; }; fi

# The same assets the in-app updater uses: one raw binary per platform + SHA256SUMS.
asset="sdm-$os-$arch"
base="https://github.com/$repo/releases/latest/download"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if fetch "$base/$asset" "$tmp/$asset"; then
  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "the release has no SHA256SUMS"
  (cd "$tmp" && grep " $asset\$" SHA256SUMS | check) >/dev/null || die "checksum mismatch"
  mkdir -p "$dir"
  install -m 755 "$tmp/$asset" "$dir/sdm"
elif have cargo; then
  echo "sdm: no prebuilt $asset, building from source..."
  cargo install --locked --git "https://github.com/$repo" --root "$HOME/.local" sdm-app
else
  die "no prebuilt $asset and cargo is not installed"
fi

# App menu entry, browser registration and extension files.
"$dir/sdm" --install

case ":$PATH:" in
  *":$dir:"*) echo "sdm: installed. Run: sdm" ;;
  *) echo "sdm: installed to $dir/sdm. Add $dir to your PATH." ;;
esac
