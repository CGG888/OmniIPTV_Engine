#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# 通用本地交叉编译入口（tools/wsl-agent.mjs 的 build 动作与人工都用它）
#
#   bash packaging/build-arch-local.sh <amd64|arm64|armv7|mipsel>
#
# mipsel（ramips/mt7621）走专用脚本：Tier-3 目标需要 nightly + `-Z build-std`，
# 且 C 侧要用 **OpenWrt SDK 的 x86_64 宿主软浮点工具链**（软浮点！），细节见
# build-mipsel-local.sh。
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
    TRIPLE="x86_64-unknown-linux-musl"; LABEL="amd64" ;;
  arm64|aarch64)
    TRIPLE="aarch64-unknown-linux-musl"; LABEL="arm64" ;;
  armv7)
    TRIPLE="armv7-unknown-linux-musleabihf"; LABEL="armv7" ;;
  armv6)
    TRIPLE="arm-unknown-linux-musleabihf"; LABEL="armv6" ;;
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
export OUT_DIR
echo "==> 编译 $ARCH（$TRIPLE，zig 交叉）"
cargo zigbuild --release --locked --target "$TRIPLE" -p omniiptv-engine --bin omniiptv-engine

BIN="target/$TRIPLE/release/omniiptv-engine"
file "$BIN"
# 与 mipsel 走同一个打包入口：结构化 OpenWrt 包 + 版本名带 commit（见 pack-one.sh）
PACKED=$(bash packaging/pack-one.sh "$BIN" "$LABEL")
echo "==> 体积：$(stat -c %s "$BIN") B"
echo "==> 产物：$PACKED"
