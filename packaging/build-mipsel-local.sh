#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# MT7621 / ramips-mt7621 mipsel 交叉编译（**OpenWrt SDK 工具链**版）
#
# 为什么用 OpenWrt SDK 而不是 Bootlin/musl.cc：
#   · Bootlin 的 mips32el 是**硬浮点**变体，它的 crt1.o 会把整条链接拉回
#     -mhard-float → 在 MT7621（1004Kc，**无 FPU**）上 Illegal instruction；
#   · musl.cc 的 mipsel 工具链是 **32 位 x86 宿主**，WSL1 无法执行；
#   · OpenWrt SDK 自带 `mipsel_24kc` 工具链：x86_64 宿主 + **软浮点** + 与固件同源。
#
# 其它已知约束（都踩过）：
#   1. mipsel 是 Rust **Tier-3** → nightly + `-Z build-std`，用 RUSTUP_TOOLCHAIN 覆盖 pin；
#   2. `-Z build-std` 需 `link-self-contained=no` + `--sysroot=<SDK sysroot>`，否则
#      找不到 crt1.o；musl 无 libunwind → 空归档 stub + `panic=immediate-abort`；
#   3. WSL1 高并发写文件随机 ENOENT → 限制 CARGO_BUILD_JOBS（默认 4）；
#   4. 产物必须通过 **软浮点自检**（FP ABI != Hard、FPU 指令数 == 0）才允许打包。
# ---------------------------------------------------------------------------
set -euo pipefail

TARGET="mipsel-unknown-linux-musl"
OPT_DIR="${TOOLCHAIN_DIR:-$HOME/opt}"
SDK_DIR="$OPT_DIR/openwrt-sdk"
BIN_DIR="$HOME/bin"
OUT_DIR="${OUT_DIR:-$PWD/dist}"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }
cd "$(dirname "$0")/.."
REPO="$PWD"
log "仓库：$REPO"

# --- 1. Rust nightly + rust-src（Tier-3）-----------------------------------
export PATH="$HOME/.cargo/bin:$BIN_DIR:$PATH"
export RUSTUP_IO_THREADS="${RUSTUP_IO_THREADS:-8}"
export RUSTUP_UNPACK_RAM="${RUSTUP_UNPACK_RAM:-4294967296}"
if ! command -v rustup >/dev/null 2>&1; then
  log "安装 rustup（用户级）"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain nightly --component rust-src
fi
if ! ls "$HOME/.rustup/toolchains/nightly-"*/lib/rustlib/src/rust/library >/dev/null 2>&1; then
  log "安装 nightly + rust-src"
  rustup toolchain install nightly --profile minimal --component rust-src
fi
export RUSTUP_TOOLCHAIN=nightly
log "Rust：$(rustc --version)"

# --- 2. zstd（SDK 是 .tar.zst；有系统的就用，缺了尝试下载静态包，都失败则软失败）--
ensure_zstd() {
  command -v zstd >/dev/null 2>&1 && return 0
  [ -x "$BIN_DIR/zstd" ] && return 0
  mkdir -p "$BIN_DIR"
  tmp=$(mktemp -d)
  # 免 sudo 自举①：apt-get download 只下载不安装，再用 dpkg-deb 解出 zstd
  if (cd "$tmp" && apt-get download zstd >/dev/null 2>&1); then
    deb=$(ls "$tmp"/zstd_*.deb 2>/dev/null | head -n1 || true)
    if [ -n "$deb" ] && dpkg-deb -x "$deb" "$tmp/x" 2>/dev/null; then
      install -m 0755 "$tmp/x/usr/bin/zstd" "$BIN_DIR/zstd" 2>/dev/null || true
    fi
  fi
  # 免 sudo 自举②：静态二进制（多个候选 URL，命名在不同版本间变过）
  if [ ! -x "$BIN_DIR/zstd" ]; then
    for url in \
      "https://github.com/facebook/zstd/releases/download/v1.5.6/zstd-1.5.6-linux-amd64.tar.gz" \
      "https://github.com/facebook/zstd/releases/download/v1.5.5/zstd-1.5.5-linux-amd64.tar.gz"; do
      if curl -fL --retry 2 -o "$tmp/z.tgz" "$url" 2>/dev/null && tar -xzf "$tmp/z.tgz" -C "$tmp" 2>/dev/null; then
        f=$(find "$tmp" -type f -name zstd | head -n1)
        [ -n "$f" ] && install -m 0755 "$f" "$BIN_DIR/zstd" && break
      fi
    done
  fi
  rm -rf "$tmp"
  command -v zstd >/dev/null 2>&1 || [ -x "$BIN_DIR/zstd" ]
}
if ! ensure_zstd; then
  log "注意：没有 zstd —— 只影响 .tar.zst 包；若 SDK 只提供 .zst，请在 WSL 里执行一次：sudo apt update && sudo apt install -y zstd"
fi

# --- 3. OpenWrt SDK 工具链 --------------------------------------------------
TOOLCHAIN_BIN=""
find_toolchain() {
  # 兼容两种解包布局：完整 SDK（staging_dir/toolchain-*）与独立 toolchain 包（toolchain-*）
  for d in "$SDK_DIR"/staging_dir/toolchain-mipsel_24kc_*/bin "$SDK_DIR"/toolchain-mipsel_24kc_*/bin; do
    [ -x "$d/mipsel-openwrt-linux-musl-gcc" ] && { TOOLCHAIN_BIN="$d"; return 0; }
  done
  return 1
}

if ! find_toolchain; then
  mkdir -p "$SDK_DIR"
  log "解析 OpenWrt 版本与 ramips/mt7621 工具链/SDK（优先 .tar.xz：无需 zstd）"
  VERS=$(curl -fsSL https://downloads.openwrt.org/releases/ 2>/dev/null \
         | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | sort -uVr | head -n 12 || true)
  [ -n "$VERS" ] || { echo "错误：无法列出 OpenWrt 版本（网络？）" >&2; exit 1; }
  SDK=""; VER=""; DIR=""
  # 第一趟：找 .xz（免 zstd）；第二趟：才接受 .zst
  for EXT in xz zst; do
    for V in $VERS; do
      D="https://downloads.openwrt.org/releases/${V}/targets/ramips/mt7621/"
      P=$(curl -fsSL "$D" 2>/dev/null \
          | grep -oE "openwrt-(toolchain|sdk)-[^\"]*Linux-x86_64\.tar\.${EXT}" | head -n1 || true)
      [ -n "$P" ] && { SDK="$P"; VER="$V"; DIR="$D"; break 2; }
    done
  done
  [ -n "$SDK" ] || { echo "错误：未在 OpenWrt releases 里找到 ramips/mt7621 的 SDK/工具链包" >&2; exit 1; }
  case "$SDK" in
    *.zst) ensure_zstd || { echo "错误：包是 .tar.zst 且本机没有 zstd —— 请执行一次 sudo apt install -y zstd 后重跑" >&2; exit 1; } ;;
  esac
  log "下载 $SDK（OpenWrt $VER）"
  tmp=$(mktemp -d)
  curl -fL --retry 3 -o "$tmp/sdk.tar" "${DIR}${SDK}"
  case "$SDK" in
    *.zst) tar --use-compress-program="$(command -v zstd || echo "$BIN_DIR/zstd") -d" -xf "$tmp/sdk.tar" -C "$SDK_DIR" --strip-components=1 ;;
    *)     tar -xf "$tmp/sdk.tar" -C "$SDK_DIR" --strip-components=1 ;;
  esac
  rm -rf "$tmp"
fi
find_toolchain || { echo "错误：SDK 里没有 mipsel_24kc 工具链" >&2; exit 1; }

CROSS="$TOOLCHAIN_BIN/mipsel-openwrt-linux-musl"
export STAGING_DIR="$(dirname "$(dirname "$TOOLCHAIN_BIN")")"
log "C 工具链：$("$CROSS-gcc" --version | head -n1)"
log "STAGING_DIR=$STAGING_DIR"

# --- 4. 构建参数：软浮点 + build-std + 链接修正 -----------------------------
export CC_mipsel_unknown_linux_musl="$CROSS-gcc"
export AR_mipsel_unknown_linux_musl="$CROSS-ar"
export CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_MUSL_LINKER="$CROSS-gcc"
export CFLAGS_mipsel_unknown_linux_musl="-msoft-float -mabi=32"
export CXXFLAGS_mipsel_unknown_linux_musl="-msoft-float -mabi=32"

TOOLCHAIN_ROOT=$(dirname "$TOOLCHAIN_BIN")
STUB_DIR="$REPO/.link-stubs"
mkdir -p "$STUB_DIR"
[ -f "$STUB_DIR/libunwind.a" ] || "$CROSS-ar" rcs "$STUB_DIR/libunwind.a"

export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static,+soft-float -C link-self-contained=no -Zunstable-options -Cpanic=immediate-abort -C link-arg=-L$STUB_DIR -C link-arg=-B$TOOLCHAIN_ROOT/lib -C link-arg=--sysroot=$TOOLCHAIN_ROOT"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
log "JOBS=$CARGO_BUILD_JOBS · sysroot=$TOOLCHAIN_ROOT"

log "开始编译（首次从源码构建 std；软浮点 / mips32r2）"
cargo build --release --locked \
  --target "$TARGET" \
  -Z build-std=std,panic_abort \
  -p omniiptv-engine --bin omniiptv-engine

# --- 5. 校验：静态链接 + 软浮点 ABI + 无 FPU 指令 ---------------------------
BIN="target/$TARGET/release/omniiptv-engine"
log "校验：$(file -b "$BIN")"
file "$BIN" | grep -q 'statically linked' || { echo "错误：不是静态链接" >&2; exit 1; }

FP_ABI=$("$CROSS-readelf" -A "$BIN" 2>/dev/null | grep -i "FP ABI" || true)
echo "    $FP_ABI"
echo "$FP_ABI" | grep -qi "hard" && { echo "错误：硬浮点（MT7621 会 SIGILL）" >&2; exit 1; }

FPU_OPS=$("$CROSS-objdump" -d "$BIN" 2>/dev/null | grep -cE '\b(add\.s|sub\.s|mul\.s|div\.s|mtc1|mfc1|ldc1|sdc1|c\.lt\.s|c\.eq\.s)\b' || true)
echo "    FPU 指令条数：$FPU_OPS"
[ "${FPU_OPS:-0}" -gt 0 ] && { echo "错误：产物含 FPU 指令 $FPU_OPS 条" >&2; exit 1; }

# --- 6. 打包 ---------------------------------------------------------------
mkdir -p "$OUT_DIR"
BYTES=$(stat -c %s "$BIN")
VER=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1 | tr -d '\r')
VER="${VER:-0.1.4}-local-$(git rev-parse --short HEAD 2>/dev/null | tr -d '\r' || echo dev)"
PKG="$OUT_DIR/omniiptv-engine-${VER}-mipsel.tar.gz"
# 打包**只有一条主路径**：package-static.sh 产出带目录布局的 OpenWrt 包
# （usr/local/bin + etc/init.d + etc/omniiptv + README-install.txt）。
# 裸二进制 tar 仅作为"结构化打包失败"时的兜底，避免一次编译出现两个产物。
PACKED=""
if [ -f packaging/openwrt/package-static.sh ]; then
  if bash packaging/openwrt/package-static.sh "$BIN" "$VER" "mipsel" "$REPO" >/dev/null 2>&1; then
    for f in "$REPO"/omniiptv-engine-*-openwrt-mipsel.tar.gz; do
      [ -f "$f" ] || continue
      mv -f "$f" "$OUT_DIR/" && PACKED="$OUT_DIR/$(basename "$f")"
    done
  else
    echo "警告：package-static.sh 失败，回退为裸二进制包" >&2
  fi
fi
if [ -z "$PACKED" ]; then
  tar -czf "$PKG" -C "$(dirname "$BIN")" omniiptv-engine
fi
log "体积：$BYTES B（$(awk -v b="$BYTES" 'BEGIN{printf "%.2f", b/1048576}') MiB）"
ls -lh "$OUT_DIR" 2>/dev/null | tail -n +2 || true
log "完成。产物目录：$OUT_DIR"
