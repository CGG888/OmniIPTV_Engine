#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# 本机（WSL2/WSL1 Ubuntu 或任意 Linux）交叉编译 MT7621 (ramips/mt7621) 的
# mipsel 二进制 —— 不依赖 GitHub Actions、不需要 Docker、不需要 sudo。
#
# 目标三元组：mipsel-unknown-linux-musl（小端、软浮点，对应 OpenWrt 的
#   mipsel_24kc；硬浮点会写作 mipsel_24kc_24kf，与路由器不符）。
#
# 为什么用 musl.cc 的预编译交叉工具链而不是 OpenWrt SDK：
#   · musl.cc 的 mipsel-linux-musl-cross 是**独立交叉工具链**，纯 tar.gz、
#     自带 sysroot 与 crt*/libc，无需 zstd（Ubuntu 20.04 默认没有）、无需
#     STAGING_DIR / -B / --sysroot 那套仪式；
#   · OpenWrt SDK 是给 buildroot 用的，搬出来单独用要手动补 crt1.o/sysroot。
#
# 用法：
#   bash packaging/build-mipsel-local.sh            # 在仓库根目录执行
#   OUT=~/out bash packaging/build-mipsel-local.sh  # 自定义产物目录
# ---------------------------------------------------------------------------
set -euo pipefail

TARGET="mipsel-unknown-linux-musl"
TOOLCHAIN_DIR="${TOOLCHAIN_DIR:-$HOME/opt}"
CROSS_DIR="$TOOLCHAIN_DIR/mipsel-linux-musl-cross"
CROSS="$CROSS_DIR/bin/mipsel-linux-musl"
OUT_DIR="${OUT_DIR:-$PWD/dist}"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }

# 仓库根目录（脚本在 packaging/ 下）
cd "$(dirname "$0")/.."
REPO="$PWD"
log "仓库：$REPO"

# --- 1. Rust nightly + rust-src（Tier-3 目标需要从源码构建 std）-------------
export PATH="$HOME/.cargo/bin:$PATH"
# WSL1 下 rustup 的 sysinfo 内存探测会失败 → 误判为"低内存"并退回**单线程解包**
# （实测会卡十几分钟）。这里强制多线程并给足解包预算。
export RUSTUP_IO_THREADS="${RUSTUP_IO_THREADS:-8}"
export RUSTUP_UNPACK_RAM="${RUSTUP_UNPACK_RAM:-4294967296}"
if ! command -v rustup >/dev/null 2>&1; then
  log "安装 rustup（用户级，无 sudo）"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain nightly --component rust-src
fi
log "rustup：$(rustup --version 2>/dev/null | head -n1)"
# rust-toolchain.toml 把仓库钉在 stable，这里显式用 nightly 覆盖。
# nightly + rust-src 已就绪就**不再重复安装**（重复安装会在 WSL1 上卡住）。
if ls "$HOME/.rustup/toolchains/nightly-"*/lib/rustlib/src/rust/library >/dev/null 2>&1; then
  log "nightly + rust-src 已就绪，跳过安装"
else
  log "安装 nightly + rust-src（首次，约 1–2 分钟）"
  rustup toolchain install nightly --profile minimal --component rust-src
fi
export RUSTUP_TOOLCHAIN=nightly
log "工具链：$(rustc --version) / $(cargo --version)"

# --- 2. C 交叉工具链（**必须是 x86_64 宿主**：WSL1 无法执行 32 位 ELF）------
# 实测：musl.cc 的 mipsel-linux-musl-cross 里 gcc/ld 是 **32 位 x86** 宿主
# 程序 → WSL1 报 `Exec format error`。所以首选 Bootlin 的 mips32el musl
# （x86_64 宿主、tar.bz2、无需 sudo/zstd），musl.cc 仅作最后兜底（WSL2 可用）。
pick_cross() {
  for gcc in \
    "$TOOLCHAIN_DIR"/mips32el--musl--stable-*/bin/*-gcc \
    "$TOOLCHAIN_DIR"/mipsel-linux-musl-cross/bin/mipsel-linux-musl-gcc; do
    [ -x "$gcc" ] || continue
    # 直接试跑：能执行才算可用（顺带排除 32 位宿主）
    if "$gcc" --version >/dev/null 2>&1; then
      CROSS="${gcc%-gcc}"
      return 0
    fi
  done
  return 1
}

if ! pick_cross; then
  mkdir -p "$TOOLCHAIN_DIR"
  tmp=$(mktemp -d)
  log "下载 Bootlin mips32el musl 工具链（x86_64 宿主）"
  base="https://toolchains.bootlin.com/downloads/releases/toolchains/mips32el/tarballs/"
  file=$(curl -fsSL "$base" 2>/dev/null \
    | grep -oE 'mips32el--musl--stable-[0-9.]+-[0-9]+\.tar\.bz2' | sort -V | tail -n1)
  if [ -n "$file" ]; then
    log "Bootlin 包：$file"
    curl -fL --retry 3 -o "$tmp/toolchain.tar.bz2" "$base$file" \
      && tar -xjf "$tmp/toolchain.tar.bz2" -C "$TOOLCHAIN_DIR"
  fi
  rm -rf "$tmp"
fi
if ! pick_cross; then
  log "Bootlin 不可用，回退 musl.cc（32 位宿主：仅 WSL2 能跑）"
  tmp=$(mktemp -d)
  curl -fL --retry 3 -o "$tmp/toolchain.tgz" https://musl.cc/mipsel-linux-musl-cross.tgz \
    && tar -xzf "$tmp/toolchain.tgz" -C "$TOOLCHAIN_DIR"
  rm -rf "$tmp"
  pick_cross || true
fi
pick_cross || { echo "错误：未找到可在本机执行的 mipsel C 交叉工具链（需 x86_64 宿主）" >&2; exit 1; }
log "C 交叉工具链：$("$CROSS-gcc" --version | head -n1)"

# --- 3. 构建 ---------------------------------------------------------------
export CC_mipsel_unknown_linux_musl="$CROSS-gcc"
export AR_mipsel_unknown_linux_musl="$CROSS-ar"
export CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_MUSL_LINKER="$CROSS-gcc"
# `-Z build-std` 下 rustc 默认去**自带 sysroot** 找 crt1.o/crti.o/crtn.o/-lunwind，
# 而自建 std 的 sysroot 里没有这些 → 链接必然失败（"cannot find crt1.o"）。
# `link-self-contained=no` 让它交给外部 GCC/Bootlin 工具链，并显式给出其 sysroot。
CROSS_SYSROOT=$(find "$(dirname "$CROSS")/.." -maxdepth 3 -type d -name sysroot 2>/dev/null | head -n1)
# `-Z build-std` + `link-self-contained=no` 时 rustc 不再自带 musl 的
# `libunwind.a`，而 musl 交叉工具链也不提供它 → 链接报 `cannot find -lunwind`。
# panic=abort 下不会真正使用 unwinding 符号，补一个空归档即可。
STUB_DIR="$PWD/.link-stubs"
mkdir -p "$STUB_DIR"
if [ ! -f "$STUB_DIR/libunwind.a" ]; then
  "$CROSS-ar" rcs "$STUB_DIR/libunwind.a"
fi
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static -C link-self-contained=no -Zunstable-options -Cpanic=immediate-abort -C link-arg=-L$STUB_DIR"
[ -n "$CROSS_SYSROOT" ] && export RUSTFLAGS="$RUSTFLAGS -C link-arg=--sysroot=$CROSS_SYSROOT"
log "sysroot：${CROSS_SYSROOT:-（未找到，交给 GCC 默认搜索路径）}"
# panic=abort：musl 交叉工具链没有 libunwind（`-lunwind` 会链接失败），且能省体积；
# 与 `-Z build-std=std,panic_abort` 配套使用。

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"   # WSL1 高并发写文件会随机 ENOENT，限并发
log "开始编译（首次会从源码构建 std，之后有缓存会快很多；JOBS=$CARGO_BUILD_JOBS）"
cargo +nightly build --release --locked \
  --target "$TARGET" \
  -Z build-std=std,panic_abort \
  -p omniiptv-engine --bin omniiptv-engine

BIN="target/$TARGET/release/omniiptv-engine"
log "校验：$(file -b "$BIN")"
if ! file "$BIN" | grep -q 'statically linked'; then
  echo "错误：产物不是静态链接，路由器上跑不起来" >&2
  exit 1
fi
BYTES=$(stat -c %s "$BIN")
log "体积：$BYTES 字节（$(awk -v b="$BYTES" 'BEGIN{printf "%.2f", b/1048576}') MiB）"

# --- 4. 打包（复用 CI 用的脚本：config + init + 二进制）--------------------
mkdir -p "$OUT_DIR"
VER=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1 | tr -d '\r')
VER="${VER:-0.1.4}-local-$(git rev-parse --short HEAD 2>/dev/null | tr -d '\r' || echo dev)"
log "打包到 $OUT_DIR（版本标签 $VER）"
if ! bash packaging/openwrt/package-static.sh "$BIN" "$VER" "mipsel" "$REPO" 2>/dev/null; then
  log "package-static.sh 不适用，直接打 tar.gz"
  tar -czf "$OUT_DIR/omniiptv-engine-$VER-mipsel.tar.gz" -C "$(dirname "$BIN")" omniiptv-engine
fi
# 把站内生成的包统一挪到 OUT_DIR
find "$REPO" -maxdepth 1 -name 'omniiptv-engine-*.tar.gz' -newermt '-10 minutes' \
  -exec mv -f {} "$OUT_DIR/" \; 2>/dev/null || true
ls -lh "$OUT_DIR"

cat <<EOF

完成。产物：$OUT_DIR
部署到路由器（在 Windows 侧执行，IP 换成你的）：
  scp "$(ls "$OUT_DIR"/omniiptv-engine-*.tar.gz | head -n1)" root@192.168.1.1:/tmp/
  ssh root@192.168.1.1 'cd /tmp && tar -xzf omniiptv-engine-*.tar.gz && \\
    cp -f omniiptv-engine /usr/local/bin/omniiptv-engine && chmod +x /usr/local/bin/omniiptv-engine && \\
    /etc/init.d/omniiptv-engine restart && sleep 1 && omniiptv-engine --version'
EOF
