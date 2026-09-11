#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# 通用本地交叉编译入口（tools/wsl-agent.mjs 的 build 动作与人工都用它）
#
#   bash packaging/build-arch-local.sh <amd64|arm64|armv7|mipsel>
#
# mipsel（ramips/mt7621）走专用脚本：Tier-3 目标需要 nightly + `-Z build-std`，
# 且 C 侧要用 x86_64 宿主的 musl 交叉工具链（Bootlin），细节见 build-mipsel-local.sh。
#
# 其余架构 Rust 官方有预编译 std，走 zig 交叉编译即可（需本机有 zig；
# WSL1 里没装的话脚本会给出明确提示而不是静默失败）。
# ---------------------------------------------------------------------------
set -euo pipefail
cd "$(dirname "$0")/.."

ARCH="${1:-mipsel}"
case "$ARCH" in
  mipsel)
    exec bash packaging/build-mipsel-local.sh
    ;;
  amd64|x86_64)
    TRIPLE="x86_64-unknown-linux-musl" ;;
  arm64|aarch64)
    TRIPLE="aarch64-unknown-linux-musl" ;;
  armv7)
    TRIPLE="armv7-unknown-linux-musleabihf" ;;
  armv6)
    TRIPLE="arm-unknown-linux-musleabihf" ;;
  *)
    echo "用法：bash packaging/build-arch-local.sh <amd64|arm64|armv7|armv6|mipsel>" >&2
    exit 2 ;;
esac

if ! command -v zig >/dev/null 2>&1; then
  cat >&2 <<EOF
错误：本机没有 zig，无法交叉编译 $ARCH（$TRIPLE）。
  安装（Linux/WSL，无需 sudo）：见 https://ziglang.org/download/ 下载
  zig-linux-x86_64-0.14.1.tar.xz 解压后把目录加入 PATH，然后重跑本脚本。
  另需：rustup target add $TRIPLE
EOF
  exit 127
fi

rustup target add "$TRIPLE" >/dev/null 2>&1 || true
OUT_DIR="${OUT_DIR:-$PWD/dist}"
mkdir -p "$OUT_DIR"
echo "==> 编译 $ARCH（$TRIPLE，zig 交叉）"
cargo zigbuild --release --locked --target "$TRIPLE" -p omniiptv-engine --bin omniiptv-engine

BIN="target/$TRIPLE/release/omniiptv-engine"
file "$BIN"
VER=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1)
tar -czf "$OUT_DIR/omniiptv-engine-${VER:-dev}-local-$ARCH.tar.gz" -C "$(dirname "$BIN")" omniiptv-engine
echo "==> 产物：$OUT_DIR/omniiptv-engine-${VER:-dev}-local-$ARCH.tar.gz"
