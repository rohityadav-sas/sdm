#!/bin/sh
# Smart Download Manager (SDM) installer for Linux and macOS
#   curl -fsSL https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.sh | sh
#
# Environment:
#   NO_COLOR=1   disable colored output
set -eu

repo="rohityadav-sas/sdm"
dir="$HOME/.local/bin"

# ---------------------------------------------------------------------------
# Output styling (colors only on a real terminal, Unicode only on UTF-8 locales)
# ---------------------------------------------------------------------------
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != "dumb" ]; then
  esc=$(printf '\033')
  bold="${esc}[1m"; dim="${esc}[2m"; reset="${esc}[0m"
  red="${esc}[31m"; green="${esc}[32m"; yellow="${esc}[33m"; cyan="${esc}[36m"
else
  bold=""; dim=""; reset=""; red=""; green=""; yellow=""; cyan=""
fi

case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
  *UTF-8*|*utf-8*|*UTF8*|*utf8*)
    sym_step="▸"; sym_ok="✓"; sym_err="✗"; sym_warn="!"; sym_dot="·"; utf8=1 ;;
  *)
    sym_step=">"; sym_ok="+"; sym_err="x"; sym_warn="!"; sym_dot="-"; utf8=0 ;;
esac

banner() {
  printf '\n'
  if [ "$utf8" = 1 ]; then
    printf '  %s┏━┓╺┳┓┏┳┓%s\n' "$cyan$bold" "$reset"
    printf '  %s┗━┓ ┃┃┃┃┃%s  %sSmart Download Manager%s\n' "$cyan$bold" "$reset" "$bold" "$reset"
    printf '  %s┗━┛╺┻┛╹ ╹%s  %sinstaller for Linux & macOS%s\n' "$cyan$bold" "$reset" "$dim" "$reset"
  else
    printf '  %sSDM%s  %sSmart Download Manager installer%s\n' "$cyan$bold" "$reset" "$bold" "$reset"
  fi
}

step() { printf '\n%s%s %s%s\n' "$cyan$bold" "$sym_step" "$*" "$reset"; }
info() { printf '  %s%s%s %s\n' "$dim" "$sym_dot" "$reset" "$*"; }
kv()   { printf '  %s%-10s%s %s\n' "$dim" "$1" "$reset" "$2"; }
ok()   { printf '  %s%s%s %s\n' "$green" "$sym_ok" "$reset" "$*"; }
warn() { printf '  %s%s%s %s\n' "$yellow" "$sym_warn" "$reset" "$*" >&2; }
die()  {
  printf '\n%s%s sdm: error:%s %s\n' "$red$bold" "$sym_err" "$reset" "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

banner

# ---------------------------------------------------------------------------
# Platform detection
# ---------------------------------------------------------------------------
step "Detecting your system"

case "$(uname -s)" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  *) die "unsupported OS (on Windows use scripts/install.ps1)" ;;
esac
case "$(uname -m)" in
  x86_64|amd64)  arch=x86_64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

kv "OS"       "$os"
kv "Arch"     "$arch"
kv "Target"   "$dir/sdm"
if [ -e "$dir/sdm" ]; then
  info "an existing install was found and will be replaced"
fi

# ---------------------------------------------------------------------------
# Download helpers (curl preferred, wget as a fallback, 3 retries)
# ---------------------------------------------------------------------------
if have curl; then
  fetch_once() {
    if [ "${3:-}" = "1" ] && [ -t 2 ]; then
      curl -fSL -# --connect-timeout 15 "$1" -o "$2"
    else
      curl -fsSL --connect-timeout 15 "$1" -o "$2"
    fi
  }
elif have wget; then
  fetch_once() { wget -q --timeout=15 -O "$2" "$1"; }
else
  die "curl or wget is required"
fi

fetch() {
  attempt=0
  while [ "$attempt" -lt 4 ]; do
    fetch_once "$1" "$2" "${3:-}" && return 0
    attempt=$((attempt + 1))
    if [ "$attempt" -lt 4 ]; then
      warn "download failed, retrying ($attempt/3) in 2s..."
      sleep 2
    fi
  done
  return 1
}

if have sha256sum; then check() { sha256sum -c -; }
else check() { shasum -a 256 -c -; }; fi

# The same assets the in-app updater uses: one raw binary per platform + SHA256SUMS.
asset="sdm-$os-$arch"
base="https://github.com/$repo/releases/latest/download"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
method="prebuilt binary"

# ---------------------------------------------------------------------------
# Download, verify, install
# ---------------------------------------------------------------------------
has_prebuilt=0
case "$os-$arch" in
  linux-x86_64|macos-arm64) has_prebuilt=1 ;;
esac

if [ "$has_prebuilt" = 1 ]; then
  step "Downloading $asset"
fi

if [ "$has_prebuilt" = 1 ] && fetch "$base/$asset" "$tmp/$asset" 1; then
  step "Verifying integrity"
  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "the release has no SHA256SUMS"
  line=$(grep " $asset\$" "$tmp/SHA256SUMS" || true)
  [ -n "$line" ] || die "SHA256SUMS has no entry for $asset"
  (cd "$tmp" && printf '%s\n' "$line" | check) >/dev/null 2>&1 \
    || die "checksum mismatch, refusing to install a corrupted download"
  ok "SHA-256 verified ($(printf '%s' "$line" | cut -c1-12)...)"

  mkdir -p "$dir"
  chmod 755 "$tmp/$asset"
  mv -f "$tmp/$asset" "$dir/sdm"
elif have cargo; then
  method="built from source"
  if [ "$has_prebuilt" = 1 ]; then
    warn "could not fetch prebuilt $asset"
  else
    info "no prebuilt release binary for $os-$arch"
  fi
  step "Building from source with cargo"
  info "this can take a few minutes"
  cargo install --locked --git "https://github.com/$repo" --root "$HOME/.local" sdm-app
else
  die "no prebuilt $asset and cargo is not installed"
fi

# ---------------------------------------------------------------------------
# Desktop integration
# ---------------------------------------------------------------------------
step "Setting up desktop integration"
if out=$("$dir/sdm" --install 2>&1); then
  ok "app menu entry, browser registration and extension files"
else
  printf '%s\n' "$out" >&2
  die "desktop integration failed"
fi

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
printf '\n%s%s SDM is installed%s\n' "$green$bold" "$sym_ok" "$reset"
kv "Location" "$dir/sdm"
kv "Method"   "$method"

case ":$PATH:" in
  *":$dir:"*)
    kv "Run" "${bold}sdm${reset}"
    ;;
  *)
    printf '\n'
    warn "$dir is not on your PATH yet"
    case "$(basename "${SHELL:-sh}")" in
      fish) hint="fish_add_path $dir" ;;
      zsh)  hint="echo 'export PATH=\"$dir:\$PATH\"' >> ~/.zshrc && . ~/.zshrc" ;;
      bash) hint="echo 'export PATH=\"$dir:\$PATH\"' >> ~/.bashrc && . ~/.bashrc" ;;
      *)    hint="export PATH=\"$dir:\$PATH\"" ;;
    esac
    kv "Fix" "$hint"
    kv "Then" "${bold}sdm${reset}"
    ;;
esac
printf '\n'