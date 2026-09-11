#!/bin/sh
# ---------------------------------------------------------------------------
# Linker / C compiler driver for the MIPSEL (ramips/mt7621) build.
#
# zig spells this target `mipsel-linux-musl` (3 parts). The Rust triple is
# `mipsel-unknown-linux-musl` — its vendor field is `unknown`, which zig rejects
# with "unable to parse target query ...: UnknownOperatingSystem".
#
# cargo-zigbuild 0.21.8 has no mapping for mipsel, so it forwards the Rust triple
# unchanged and every C compile/link fails. This wrapper pins zig's own spelling
# instead; the mipsel job therefore uses plain `cargo build -Z build-std` with
# this script as `CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_MUSL_LINKER` (and `zig cc
# -target mipsel-linux-musl` as the C compiler), so both the std built from
# rust-src and the C parts (ring, SQLite) land on the same musl target.
# ---------------------------------------------------------------------------
set -e
exec zig cc -target mipsel-linux-musl "$@"
