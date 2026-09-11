#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# zig driver for the MIPSEL (ramips/mt7621) build — used as BOTH the C compiler
# (`CC_mipsel_unknown_linux_musl`) and the linker
# (`CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_MUSL_LINKER`).
#
# Why a wrapper is needed:
#   * zig spells this target `mipsel-linux-musl` (three parts);
#   * the Rust triple is `mipsel-unknown-linux-musl`, whose vendor field is
#     `unknown` — zig rejects it ("unable to parse target query ...
#     UnknownOperatingSystem");
#   * cc-rs (ring, libsqlite3-sys) and cargo-zigbuild both inject that Rust
#     spelling themselves, so setting `-target` in the environment is not enough:
#     the invalid flag still lands on the command line next to the valid one.
#
# This wrapper drops every Rust-triple spelling of the target and pins zig's own.
# ---------------------------------------------------------------------------
set -euo pipefail

ZIG_TARGET="mipsel-linux-musl"
RUST_TRIPLE="mipsel-unknown-linux-musl"

args=()
skip_next=0
for arg in "$@"; do
  if [ "$skip_next" = "1" ]; then
    skip_next=0
    # `--target <triple>` form: drop the value too, but only for our triple.
    if [ "$arg" = "$RUST_TRIPLE" ]; then
      continue
    fi
  fi
  case "$arg" in
    "--target=$RUST_TRIPLE"|"-target=$RUST_TRIPLE") continue ;;
    "--target"|"-target") skip_next=1 ;;
  esac
  args+=("$arg")
done

exec zig cc -target "$ZIG_TARGET" "${args[@]}"
