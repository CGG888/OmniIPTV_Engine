#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# provision-selfhosted-runner.sh — one-shot provisioning for an OmniIPTV
# GitHub Actions **self-hosted** runner host (Debian/Ubuntu).
#
# Why this exists
#   The repo has two self-hosted runners that carry the same labels
#   (`self-hosted, linux, x64, omni-170`), so GitHub schedules each job on
#   whichever one is free. One of them (`debian-170b`) was never provisioned the
#   way `debian-170` was: it had no rustup at all, no musl cross toolchain, no
#   tool cache, and a slower/less reliable path to static.rust-lang.org and
#   github.com. Every job that landed on it therefore failed at "Install Rust",
#   at the LAN-mirror checkout, or at the OpenWrt SDK download — which reads like
#   a *workflow* bug and is not one.
#
#   The workflows are already defensive (mirror-based rustup, idempotent
#   toolchain step, API-tarball checkout fallback, SDK mirror list). This script
#   removes the remaining reason for a job to fail on this host at all: run it
#   once, as root, on `debian-170b` (or any new runner host) and the workflow
#   steps become no-ops / cache hits.
#
# What it installs (all idempotent — safe to re-run)
#   1. apt: curl git ca-certificates build-essential pkg-config musl-tools jq
#           python3 tar xz-utils zstd file
#      (`zstd` is required: the mipsel job extracts the OpenWrt SDK with
#       `tar --zstd`.)
#   2. The runner **user's** rustup + Rust 1.98.1 (the version pinned by
#      rust-toolchain.toml) + the musl targets release.yml builds, plus the
#      `nightly` toolchain with `rust-src` (the mipsel job builds std from source
#      because stable ships no MIPS std).
#   3. `~/.cargo/config.toml` for the runner user: rsproxy.cn sparse index
#      (so `cargo install` here and every job's crate download use the domestic
#      mirror instead of crates.io).
#   4. zig 0.14.1, `cargo-zigbuild 0.21.8`, `cargo-bloat` (the versions
#      release.yml pins), and the `x86_64-linux-musl-gcc` shim that cargo-bloat's
#      `cargo build` needs.
#   5. The OpenWrt SDK for ramips/mt7621 pre-fetched into the runner's tool cache
#      (`<runner-root>/_work/_tool/openwrt-sdk/<tarball>/`), which is exactly
#      where release.yml looks first — so the mipsel job starts from a cache hit
#      instead of downloading ~450 MB (USTC mirror first, then SJTU, then
#      upstream).
#
# Usage (on the runner host, as root):
#   ./provision-selfhosted-runner.sh                       # autodetect user/root
#   ./provision-selfhosted-runner.sh --user ghrunner2      # explicit runner user
#   ./provision-selfhosted-runner.sh --runner-root /srv/gh-runner2
#   ./provision-selfhosted-runner.sh --skip-sdk --skip-nightly
#
# Not covered on purpose: registering the runner itself (`config.sh` /
# `svc.sh install`), and the Gitea-side runner. Those are host decisions.
# ---------------------------------------------------------------------------
set -euo pipefail

RUNNER_USER=""
RUNNER_ROOT=""
SKIP_SDK=0
SKIP_NIGHTLY=0

# Rust release pinned by the repo's rust-toolchain.toml.
RUST_VERSION="1.98.1"
# Targets release.yml builds/reports for. mipsel is NOT here: stable rustup ships
# no std for it — the mipsel job uses nightly + build-std instead.
RUST_TARGETS=(
  x86_64-unknown-linux-musl
  i686-unknown-linux-musl
  aarch64-unknown-linux-musl
  armv7-unknown-linux-musleabihf
  arm-unknown-linux-musleabihf
  armv5te-unknown-linux-musleabi
)
ZIG_VERSION="0.14.1"
CARGO_ZIGBUILD_VERSION="0.21.8"
# Same mirror order the workflow uses for the OpenWrt SDK.
SDK_BASES="https://mirrors.ustc.edu.cn/openwrt https://mirror.sjtu.edu.cn/openwrt https://downloads.openwrt.org"
SDK_TARGET_PATH="releases/%VER%/targets/ramips/mt7621"

log()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[!]\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31m[x]\033[0m %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --user)        RUNNER_USER="${2:?}"; shift 2 ;;
    --runner-root) RUNNER_ROOT="${2:?}"; shift 2 ;;
    --skip-sdk)    SKIP_SDK=1; shift ;;
    --skip-nightly) SKIP_NIGHTLY=1; shift ;;
    -h|--help)     sed -n '2,60p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[ "$(id -u)" -eq 0 ] || die "run me as root (needed for apt, /usr/local/bin and the runner user's HOME)"

# --- figure out which user/root the runner actually uses --------------------
if [ -z "$RUNNER_ROOT" ]; then
  for d in /srv/gh-runner* /opt/actions-runner* /home/*/actions-runner*; do
    [ -f "$d/.runner" ] && { RUNNER_ROOT="$d"; break; }
  done
fi
[ -n "$RUNNER_ROOT" ] && [ -d "$RUNNER_ROOT" ] || die "could not find a runner install; pass --runner-root <path>"
RUNNER_ROOT="$(readlink -f "$RUNNER_ROOT")"

if [ -z "$RUNNER_USER" ]; then
  RUNNER_USER="$(stat -c '%U' "$RUNNER_ROOT")"
  # The install dir is often root-owned while the service runs as another user;
  # prefer the owner of _work/_tool (targets provisioning happens as that user).
  for d in "$RUNNER_ROOT"/_work/_tool; do
    [ -d "$d" ] && RUNNER_USER="$(stat -c '%U' "$d")"
  done
fi
id "$RUNNER_USER" >/dev/null 2>&1 || die "no such user: $RUNNER_USER"
RUNNER_HOME="$(getent passwd "$RUNNER_USER" | cut -d: -f6)"
TOOL_CACHE="$RUNNER_ROOT/_work/_tool"

log "runner root : $RUNNER_ROOT"
log "runner user : $RUNNER_USER (home $RUNNER_HOME)"
log "tool cache  : $TOOL_CACHE"

as_runner() { su -s /bin/bash -l "$RUNNER_USER" -c "$1"; }

# --- 1. base packages -------------------------------------------------------
log "apt: base packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  curl git ca-certificates build-essential pkg-config \
  musl-tools jq python3 tar xz-utils zstd file
command -v zstd >/dev/null || warn "zstd missing: the mipsel SDK step uses 'tar --zstd'"

# --- 2. rustup + the pinned toolchain (as the runner user) ------------------
log "rustup + Rust $RUST_VERSION (mirrors: rsproxy.cn)"
as_runner 'set -e
  # PATH first: rustup may already be installed under ~/.cargo/bin without being
  # on a login shell'"'"'s PATH (we install with --no-modify-path).
  export PATH="$HOME/.cargo/bin:$PATH"
  export RUSTUP_DIST_SERVER=https://rsproxy.cn
  export RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
  if ! command -v rustup >/dev/null 2>&1; then
    curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --default-toolchain none --profile minimal --no-modify-path
  fi

  # crates: domestic sparse mirror (job-time downloads too — the runner keeps
  # this file, so ci.yml/release.yml never touch crates.io from this host).
  mkdir -p "$HOME/.cargo"
  if ! grep -q rsproxy "$HOME/.cargo/config.toml" 2>/dev/null; then
    cat >> "$HOME/.cargo/config.toml" <<'"'"'EOF'"'"'
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[net]
git-fetch-with-cli = true
EOF
  fi

  rustup toolchain install '"$RUST_VERSION"' --profile minimal --no-self-update
  rustup default '"$RUST_VERSION"'
  for t in '"${RUST_TARGETS[*]}"'; do
    rustup target add --toolchain '"$RUST_VERSION"' "$t" || \
      echo "[!] target $t unavailable for '"$RUST_VERSION"' (kept going)"
  done
'

if [ "$SKIP_NIGHTLY" -eq 0 ]; then
  log "nightly + rust-src (mipsel builds std from source)"
  as_runner 'set -e
    export PATH="$HOME/.cargo/bin:$PATH"
    export RUSTUP_DIST_SERVER=https://rsproxy.cn
    export RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
    rustup toolchain install nightly --profile minimal --no-self-update
    rustup component add rust-src --toolchain nightly
  '
fi

# --- 3. zig / cargo-zigbuild / cargo-bloat / musl shim ----------------------
log "zig $ZIG_VERSION"
if ! command -v zig >/dev/null 2>&1; then
  ztmp="$(mktemp -d)"
  curl -fsSL --retry 3 --max-time 600 \
    "https://ziglang.org/download/$ZIG_VERSION/zig-linux-x86_64-$ZIG_VERSION.tar.xz" \
    -o "$ztmp/zig.tar.xz"
  tar -xJf "$ztmp/zig.tar.xz" -C "$ztmp"
  install -m 0755 "$ztmp/zig-linux-x86_64-$ZIG_VERSION/zig" /usr/local/bin/zig
  rm -rf "$ztmp"
fi
zig version

log "cargo-zigbuild $CARGO_ZIGBUILD_VERSION + cargo-bloat (as $RUNNER_USER)"
as_runner 'set -e
  export PATH="$HOME/.cargo/bin:$PATH"
  rustup run '"$RUST_VERSION"' cargo install --locked cargo-zigbuild --version '"$CARGO_ZIGBUILD_VERSION"'
  rustup run '"$RUST_VERSION"' cargo install --locked cargo-bloat
'

# cargo-bloat drives `cargo build` (not `cargo zigbuild`) for the musl target, so
# it needs a compiler literally named x86_64-linux-musl-gcc.
log "musl cross shim: /usr/local/bin/x86_64-linux-musl-gcc -> musl-gcc"
if ! command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
  ln -sf "$(command -v musl-gcc)" /usr/local/bin/x86_64-linux-musl-gcc
fi
x86_64-linux-musl-gcc --version | head -n1

# --- 4. OpenWrt SDK prefetch (ramips/mt7621) --------------------------------
if [ "$SKIP_SDK" -eq 0 ]; then
  log "OpenWrt SDK for ramips/mt7621 -> $TOOL_CACHE/openwrt-sdk/"
  VER=""
  for b in $SDK_BASES; do
    VER="$(curl -fsSL --max-time 60 "$b/releases/" 2>/dev/null \
      | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | sort -uV | tail -n1 || true)"
    [ -n "$VER" ] && { log "OpenWrt release $VER (from $b)"; break; }
  done
  [ -n "$VER" ] || die "could not determine an OpenWrt release from any mirror"
  REL="releases/$VER/targets/ramips/mt7621"

  SDK=""
  for b in $SDK_BASES; do
    SDK="$(curl -fsSL --max-time 60 "$b/$REL/" 2>/dev/null \
      | grep -o 'openwrt-sdk-[^"]*Linux-x86_64\.tar\.zst' | head -n1 || true)"
    [ -n "$SDK" ] && { log "SDK tarball $SDK"; break; }
  done
  [ -n "$SDK" ] || die "no SDK found under $REL"

  S="$TOOL_CACHE/openwrt-sdk/$SDK"
  if compgen -G "$S/staging_dir/toolchain-mipsel_24kc_*/bin/mipsel-openwrt-linux-musl-gcc" >/dev/null; then
    log "SDK cache hit: $S"
  else
    mkdir -p "$S"
    ok=0
    for b in $SDK_BASES; do
      log "downloading from $b ..."
      if curl -fSL --retry 5 --retry-delay 3 --retry-all-errors \
           --connect-timeout 20 --max-time 1800 -o "$S/sdk.tar.zst" "$b/$REL/$SDK"; then
        tar --zstd -xf "$S/sdk.tar.zst" -C "$S" --strip-components=1
        rm -f "$S/sdk.tar.zst"
        ok=1; break
      fi
      warn "download failed from $b"
    done
    [ "$ok" -eq 1 ] || die "could not download the OpenWrt SDK from any mirror"
    log "SDK extracted: $(du -sh "$S" | cut -f1)"
  fi
  chown -R "$RUNNER_USER":"$RUNNER_USER" "$TOOL_CACHE/openwrt-sdk" 2>/dev/null || true
  "$(echo "$S"/staging_dir/toolchain-mipsel_24kc_*/bin/mipsel-openwrt-linux-musl-gcc)" --version | head -n1
fi

# --- 5. verify --------------------------------------------------------------
log "provisioned versions (as $RUNNER_USER)"
as_runner 'export PATH="$HOME/.cargo/bin:$PATH"
  rustc --version; cargo --version
  rustup toolchain list
  rustup target list --installed --toolchain '"$RUST_VERSION"' | sed "s/^/  target: /"
  cargo zigbuild --version 2>/dev/null || echo "[!] cargo-zigbuild missing"
  cargo bloat --version 2>/dev/null || echo "[!] cargo-bloat missing"
'
zig version
printf '\033[1;32m==>\033[0m done. Re-run any failing GitHub run; jobs landing on this host should now hit no-ops and caches.\n'
printf '    Optional last step (warms the crate cache, ~2-5 min):\n'
printf '      su - %s -c "git clone --depth 1 https://github.com/CGG888/OmniIPTV_Engine.git /tmp/omni-warm && cd /tmp/omni-warm && cargo fetch --locked"\n' "$RUNNER_USER"
