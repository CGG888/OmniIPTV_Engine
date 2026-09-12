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
#
# **amd64 例外**：宿主就是 x86_64 时不需要交叉编译器——cargo + musl C 工具链
# 直接静态链接即可（`musl-gcc` / `x86_64-linux-musl-gcc` 在 PATH 上就用这条路）。
# 它同时是 WSL1 下唯一可行的路：zig 0.14.1 的缓存在 WSL1 文件系统上必然
# `CacheCheckFailed`（换 ZIG_GLOBAL_CACHE_DIR 也一样）。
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

# --- amd64 在 x86_64 宿主上：宿主 musl 直连（不需要 zig）---------------------
if [ "$TRIPLE" = "x86_64-unknown-linux-musl" ] && [ "$(uname -m)" = "x86_64" ]; then
  MUSL_CC="$(command -v x86_64-linux-musl-gcc || command -v musl-gcc || true)"
  if [ -n "$MUSL_CC" ]; then
    rustup target add "$TRIPLE" >/dev/null 2>&1 || true
    # ring / SQLite 的 C 侧与最终链接都用 musl-gcc；ring 的构建脚本按
    # `x86_64-linux-musl-gcc` 这个名字找编译器，所以两个名字都指向它（见引导脚本）。
    export CC_x86_64_unknown_linux_musl="$MUSL_CC"
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$MUSL_CC"
    # **只加 crt-static**：rustc 对 musl 目标默认 `-static-pie`，配合自带 crt 产出
    # 自包含二进制（INTERP/NEEDED 都是 0）。实测**不能**再加 `-static` 或
    # `-no-pie`（编出来启动即段错误），也不能用 Ubuntu 20.04 自带的 musl 1.1.24
    # （与 Rust 1.98 的 musl std 不兼容，同样段错误）——见
    # `packaging/bootstrap-musl-x86_64.sh`。
    export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static"
    OUT_DIR="${OUT_DIR:-$PWD/dist}"
    export OUT_DIR
    echo "==> 编译 $ARCH（$TRIPLE，宿主 musl 直连：$MUSL_CC）"
    cargo build --release --locked --target "$TRIPLE" -p omniiptv-engine --bin omniiptv-engine
    BIN="target/$TRIPLE/release/omniiptv-engine"
    file "$BIN"
    file "$BIN" | grep -q 'statically linked' || { echo "错误：不是静态链接" >&2; exit 1; }
    PACKED=$(bash packaging/pack-one.sh "$BIN" "$LABEL")
    echo "==> 体积：$(stat -c %s "$BIN") B"
    echo "==> 产物：$PACKED"
    exit 0
  fi
  echo "提示：没有找到 musl-gcc / x86_64-linux-musl-gcc，回退 zig 路径（WSL1 下会失败）。" >&2
fi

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
