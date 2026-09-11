#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# MT7621 (ramips/mt7621) mipsel 本地交叉编译 —— 与 tools/wsl-agent.mjs 配套
#
# 目标：mipsel-unknown-linux-musl（小端 / **软浮点**，对应 OpenWrt mipsel_24kc）
#
# 关键约束（都是真机踩出来的）：
#   1. Rust 把 mipsel 列为 **Tier-3**（rustup 无预编译 std）→ nightly + `-Z build-std`；
#      仓库 rust-toolchain.toml 钉了 stable，须用 RUSTUP_TOOLCHAIN=nightly 覆盖。
#   2. **MT7621 没有 FPU**：C 侧必须 `-msoft-float`，Rust 侧必须 `+soft-float`，
#      否则二进制在路由器上跑几条指令就 **Illegal instruction (SIGILL)**。
#      工具链优先 Bootlin 的 `mips32el-nf`（nf = no FPU），不是 `mips32el`。
#   3. `-Z build-std` 时 rustc 默认去自建 std 的 sysroot 找 crt1.o/libunwind →
#      必须 `link-self-contained=no` + `--sysroot=<工具链 sysroot>`；musl 工具链
#      没有 libunwind，用空归档 stub 顶上（配合 panic=immediate-abort）。
#   4. WSL1 高并发写文件会随机 ENOENT → 限制 CARGO_BUILD_JOBS（默认 4）。
# ---------------------------------------------------------------------------
set -euo pipefail

TARGET="mipsel-unknown-linux-musl"
TOOLCHAIN_DIR="${TOOLCHAIN_DIR:-$HOME/opt}"
OUT_DIR="${OUT_DIR:-$PWD/dist}"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }

cd "$(dirname "$0")/.."
REPO="$PWD"
log "仓库：$REPO"

# --- 1. Rust nightly + rust-src（Tier-3 需要从源码构建 std）------------------
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTUP_IO_THREADS="${RUSTUP_IO_THREADS:-8}"
export RUSTUP_UNPACK_RAM="${RUSTUP_UNPACK_RAM:-4294967296}"
if ! command -v rustup >/dev/null 2>&1; then
  log "安装 rustup（用户级，无 sudo）"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain nightly --component rust-src
fi
if ls "$HOME/.rustup/toolchains/nightly-"*/lib/rustlib/src/rust/library >/dev/null 2>&1; then
  log "nightly + rust-src 已就绪"
else
  log "安装 nightly + rust-src"
  rustup toolchain install nightly --profile minimal --component rust-src
fi
export RUSTUP_TOOLCHAIN=nightly
log "工具链：$(rustc --version) / $(cargo --version)"

# --- 2. C 交叉工具链：**优先 no-FPU 的 mips32el-nf** ------------------------
CROSS=""
pick_cross() {
  for gcc in \
    "$TOOLCHAIN_DIR"/mips32el-nf--musl--stable-*/bin/*-gcc \
    "$TOOLCHAIN_DIR"/mips32el--musl--stable-*/bin/*-gcc; do
    [ -x "$gcc" ] || continue
    if "$gcc" --version >/dev/null 2>&1; then   # 能执行才算可用（排除 32 位宿主）
      CROSS="${gcc%-gcc}"
      return 0
    fi
  done
  return 1
}

# 必须拿到 **no-FPU** 变体：硬浮点变体的 crt1.o 会把整个链接拉回 -mhard-float
# （表现为 `FP ABI: Hard float` → MT7621 SIGILL）。所以只要没有 nf 工具链就下载，
# 不能因为"已有一个可用工具链"就跳过（旧逻辑的顺序问题）。
if ! ls "$TOOLCHAIN_DIR"/mips32el-nf--musl--stable-*/bin/*-gcc >/dev/null 2>&1; then
  mkdir -p "$TOOLCHAIN_DIR"
  tmp=$(mktemp -d)
  # nf 在前（无 FPU）；只有带 FPU 的变体时，后面用 -msoft-float 兜底
  for ARCHV in mips32el-nf mips32el; do
    base="https://toolchains.bootlin.com/downloads/releases/toolchains/${ARCHV}/tarballs/"
    file=$(curl -fsSL "$base" 2>/dev/null \
      | grep -oE "${ARCHV}--musl--stable-[0-9.]+-[0-9]+\.tar\.bz2" | sort -V | tail -n1)
    [ -n "$file" ] || continue
    log "下载 Bootlin $ARCHV：$file"
    curl -fL --retry 3 -o "$tmp/toolchain.tar.bz2" "$base$file" \
      && tar -xjf "$tmp/toolchain.tar.bz2" -C "$TOOLCHAIN_DIR"
    pick_cross && break
  done
  rm -rf "$tmp"
fi
pick_cross || { echo "错误：未找到可在本机执行的 mipsel C 交叉工具链" >&2; exit 1; }
log "C 交叉工具链：$("$CROSS-gcc" --version | head -n1)"
case "$CROSS" in
  *mips32el-nf-*) log "使用 no-FPU(软浮点) 变体 ✅" ;;
  *) log "注意：用的是带 FPU 的变体，将强制 -msoft-float" ;;
esac

# --- 3. 构建参数：软浮点 + build-std + 链接修正 -----------------------------
export CC_mipsel_unknown_linux_musl="$CROSS-gcc"
export AR_mipsel_unknown_linux_musl="$CROSS-ar"
export CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_MUSL_LINKER="$CROSS-gcc"
export CFLAGS_mipsel_unknown_linux_musl="-msoft-float -mabi=32"
export CXXFLAGS_mipsel_unknown_linux_musl="-msoft-float -mabi=32"

CROSS_SYSROOT=$(find "$(dirname "$CROSS")/.." -maxdepth 3 -type d -name sysroot 2>/dev/null | head -n1)
STUB_DIR="$REPO/.link-stubs"
mkdir -p "$STUB_DIR"
[ -f "$STUB_DIR/libunwind.a" ] || "$CROSS-ar" rcs "$STUB_DIR/libunwind.a"

export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static,+soft-float -C link-self-contained=no -Zunstable-options -Cpanic=immediate-abort -C link-arg=-L$STUB_DIR"
[ -n "$CROSS_SYSROOT" ] && export RUSTFLAGS="$RUSTFLAGS -C link-arg=--sysroot=$CROSS_SYSROOT"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
log "sysroot：${CROSS_SYSROOT:-（交给 GCC 默认搜索）} · JOBS=$CARGO_BUILD_JOBS"

log "开始编译（首次从源码构建 std；软浮点）"
cargo build --release --locked \
  --target "$TARGET" \
  -Z build-std=std,panic_abort \
  -p omniiptv-engine --bin omniiptv-engine

# --- 4. 校验：静态链接 + **软浮点 ABI** + 无 FPU 指令 -----------------------
BIN="target/$TARGET/release/omniiptv-engine"
READELF="$CROSS-readelf"
OBJDUMP="$CROSS-objdump"
log "校验：$(file -b "$BIN")"
file "$BIN" | grep -q 'statically linked' || { echo "错误：不是静态链接" >&2; exit 1; }

if [ -x "$READELF" ]; then
  FP_ABI=$("$READELF" -A "$BIN" 2>/dev/null | grep -i "FP ABI" || true)
  echo "    $FP_ABI"
  if echo "$FP_ABI" | grep -qi "hard"; then
    echo "错误：产物是硬浮点（FP ABI: Hard float）→ MT7621 会 Illegal instruction" >&2
    exit 1
  fi
fi
if [ -x "$OBJDUMP" ]; then
  FPU_OPS=$("$OBJDUMP" -d "$BIN" 2>/dev/null | grep -cE '\b(add\.s|sub\.s|mul\.s|div\.s|mtc1|mfc1|ldc1|sdc1|c\.lt\.s|c\.eq\.s)\b' || true)
  echo "    FPU 指令条数：$FPU_OPS"
  if [ "${FPU_OPS:-0}" -gt 0 ]; then
    echo "错误：产物含 FPU 指令 $FPU_OPS 条 → MT7621 无 FPU，会在路由器上 SIGILL" >&2
    exit 1
  fi
fi

# --- 5. 打包（保留 dist）----------------------------------------------------
mkdir -p "$OUT_DIR"
BYTES=$(stat -c %s "$BIN")
VER=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1 | tr -d '\r')
VER="${VER:-0.1.4}-local-$(git rev-parse --short HEAD 2>/dev/null | tr -d '\r' || echo dev)"
PKG="$OUT_DIR/omniiptv-engine-${VER}-mipsel.tar.gz"
if [ -f packaging/openwrt/package-static.sh ]; then
  bash packaging/openwrt/package-static.sh "$BIN" "$VER" "mipsel" "$REPO" >/dev/null 2>&1 || true
  for f in "$REPO"/omniiptv-engine-*.tar.gz; do
    [ -f "$f" ] && mv -f "$f" "$OUT_DIR/" 2>/dev/null || true
  done
fi
[ -f "$PKG" ] || tar -czf "$PKG" -C "$(dirname "$BIN")" omniiptv-engine
log "体积：$BYTES 字节（$(awk -v b="$BYTES" 'BEGIN{printf "%.2f", b/1048576}') MiB）"
ls -lh "$OUT_DIR" 2>/dev/null | tail -n +2 || true
log "完成。产物目录：$OUT_DIR"
