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
  # 优先用引导脚本装的 musl 1.2.x wrapper（$HOME/bin/x86_64-linux-musl-gcc）；
  # 退化顺序里**不能**先撞上系统 `musl-gcc`——Ubuntu 20.04 的是 musl 1.1.24，
  # 与 Rust 1.98 的 musl std 不兼容（编出来启动即段错误）。
  MUSL_CC=""
  for cand in "$HOME/bin/x86_64-linux-musl-gcc" "$(command -v x86_64-linux-musl-gcc || true)" "$(command -v musl-gcc || true)"; do
    [ -n "$cand" ] && [ -x "$cand" ] && { MUSL_CC="$cand"; break; }
  done
  if [ -n "$MUSL_CC" ]; then
    rustup target add "$TRIPLE" >/dev/null 2>&1 || true
    # 开工前自证 specs 生效：musl-gcc 的空 specs 会静默退回 glibc 头，
    # C 依赖（ring / SQLite）被编成 glibc 符号，链接期才炸 undefined reference
    # （open64 / __memcpy_chk / stat64 …）。这里提前挡住。
    # 必须"先取输出再匹配"：写成 `if ! cc … | grep -q` 时 grep -q 命中即退出，
    # cc1 吃 SIGPIPE 返回非 0，叠加 pipefail + `!` 会反转成**误报**（实测 exit=2）。
    cc_search="$("$MUSL_CC" -E -v - </dev/null 2>&1 || true)"
    case "$cc_search" in
      *include/x86_64-linux-musl*) : ;;
      *)
        cat >&2 <<EOF
错误：$MUSL_CC 的 specs 没生效（include 搜索路径里没有 musl 头）。
  修法：bash packaging/bootstrap-musl-x86_64.sh（重装 musl 1.2.x 并生成 specs）
EOF
        exit 1 ;;
    esac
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
    build_log="$(mktemp)"
    if ! cargo build --release --locked --target "$TRIPLE" -p omniiptv-engine --bin omniiptv-engine 2>&1 | tee "$build_log"; then
      # 链接期出现 glibc-only 符号 = target 目录里残留着坏 specs 时代编出的 C 依赖，
      # cargo 不会因为 specs 内容变了而重编它们（指纹只看 CC 路径，不看内容）。
      if grep -qE 'undefined reference to (open64|__memcpy_chk|__memset_chk|stat64|mmap64)' "$build_log"; then
        cat >&2 <<EOF

错误：链接期出现 glibc-only 符号（open64 / __*_chk / *64）——
  这是 target 里缓存的 C 依赖（ring / libsqlite3-sys）由"空 specs 的 musl-gcc"
  或系统 glibc gcc 编出来的残留。**清的是一次性缓存，不是代码问题**，执行：
    cargo clean -p libsqlite3-sys -p ring --target $TRIPLE
  然后重跑本脚本即可。
EOF
      fi
      rm -f "$build_log"
      exit 1
    fi
    rm -f "$build_log"
    BIN="target/$TRIPLE/release/omniiptv-engine"
    file "$BIN"
    # 自包含判定必须看 readelf，不能看 `file`：musl 的静态 PIE 是 ET_DYN，
    # `file` 会把它说成 "dynamically linked"（内核其实不加载任何解释器），
    # 而空 specs 编出来的 glibc 静态可执行文件倒是会被说成 "statically linked"
    # ——正好判反。真凭据是 INTERP 段 0 个 + NEEDED 项 0 个。
    # `|| true` 不能省：`grep -c` 在**计数为 0 时退出码是 1**，而 0 正是这里的
    # 期望值——少了它，本脚本的 `set -e` 会在成功路径上静默中止。
    interp=$(readelf -l "$BIN" | grep -c INTERP || true)
    needed=$(readelf -d "$BIN" 2>/dev/null | grep -c NEEDED || true)
    echo "==> 自包含检查：INTERP=$interp NEEDED=$needed"
    [ "$interp" = "0" ] && [ "$needed" = "0" ] || {
      echo "错误：二进制不是自包含的（INTERP/NEEDED 应为 0）——检查 musl specs 是否生效" >&2
      exit 1
    }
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
