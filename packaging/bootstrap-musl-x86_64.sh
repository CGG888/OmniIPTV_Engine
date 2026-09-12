#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# 引导 x86_64 宿主上的 musl 工具链（**无需 root**），供 amd64 本地编译使用。
#
# 为什么不用系统自带的 musl-gcc / musl.cc / zig：
#   1. Ubuntu 20.04 的 musl 是 **1.1.24**（2019），与 Rust 1.98 的 musl std 不兼容：
#      纯 C 能跑，任何 Rust 程序**启动即段错误**（TLS/static-pie 自举对不上）。
#   2. musl.cc 的 `x86_64-linux-musl-cross` 是 **32 位 x86 宿主**二进制，
#      WSL1 无法执行（Exec format error）。
#   3. zig 0.14.1 的缓存在 WSL1 文件系统上必然 `CacheCheckFailed`（换缓存目录无效）。
#
# 做法：从 Ubuntu 仓库取 **musl 1.2.x** 的 deb（x86_64 宿主），本地解包，把
# musl-gcc.specs 里的绝对路径改写到解包目录，再生成一个只带 `-specs=` 的 wrapper
# （与上游 musl-gcc 等价；**不要**再手工加 -nostdinc/-isystem，否则 gcc 自带的
# include 目录被挤掉，ring 会因为缺 immintrin.h 编不过）。
#
# 结果：$HOME/bin/x86_64-linux-musl-gcc → 该 wrapper；build-arch-local.sh 的
# amd64 分支会自动用它（宿主 musl 直连，不需要 zig）。
# ---------------------------------------------------------------------------
set -euo pipefail

D="$HOME/opt/musl12"
VER="${MUSL_VER:-1.2.6-1}"
POOL="http://archive.ubuntu.com/ubuntu/pool/universe/m/musl"

mkdir -p "$D" "$HOME/bin"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

echo "==> 下载 musl ${VER}（musl / musl-dev / musl-tools）"
for pkg in musl musl-dev musl-tools; do
  curl -fsSL -O "${POOL}/${pkg}_${VER}_amd64.deb"
  dpkg-deb -x "${pkg}_${VER}_amd64.deb" "$D"
  echo "    ok ${pkg}"
done

# 注意：`find | head -n1` 有可能撞上**空文件**（或者 sed 写出空文件），此时
# `gcc -specs=<空>` 会静默退回 gcc 自带 specs（= 用 glibc 头/库），产出的 .o 带
# `open64` / `__memcpy_chk` 这类 glibc 符号，后面链 musl 时才报 undefined reference
# ——**错误点离原因很远**，所以这里必须硬校验非空。
spec_in="$(find "$D" -name musl-gcc.specs -size +0c | head -n1)"
[ -n "$spec_in" ] || { echo "错误：没找到非空的 musl-gcc.specs" >&2; exit 1; }
spec="$D/musl-gcc-local.specs"
sed "s#/usr/lib/x86_64-linux-musl#$D/usr/lib/x86_64-linux-musl#g;
     s#/usr/include/x86_64-linux-musl#$D/usr/include/x86_64-linux-musl#g" "$spec_in" > "$spec"
[ -s "$spec" ] || { echo "错误：生成的 specs 为空（$spec）" >&2; exit 1; }
echo "    specs: $spec ($(stat -c%s "$spec") B, 源 $spec_in)"

cat > "$HOME/bin/musl-gcc-1.2" <<EOF
#!/bin/sh
exec gcc -specs=$spec "\$@"
EOF
chmod +x "$HOME/bin/musl-gcc-1.2"
ln -sf "$HOME/bin/musl-gcc-1.2" "$HOME/bin/x86_64-linux-musl-gcc"

echo "==> 自检（specs 生效 + 纯 C 静态 + 一个 Rust hello 必须都能跑起来）"
"$HOME/bin/musl-gcc-1.2" --version | head -n1
# 直接问 gcc 要 include 搜索路径：specs 生效时必然出现本地 musl 头目录，
# 空 specs / 没带 -specs 时这里只会是 glibc 的 /usr/include。
# 注意用"先取输出再匹配"，不要写成 `if ! gcc … | grep -q`：grep -q 命中即退出，
# gcc/cc1 会吃到 SIGPIPE 而返回非 0，本脚本又开了 pipefail —— 管道整体非 0 被
# `!` 反转，就变成"specs 没生效"的**误报**（实测管道 exit=2）。
cc_search="$("$HOME/bin/musl-gcc-1.2" -E -v - </dev/null 2>&1 || true)"
case "$cc_search" in
  *"$D/usr/include/x86_64-linux-musl"*)
    echo "    specs ok（include 搜索路径指向 $D）" ;;
  *)
    echo "错误：specs 未生效——include 搜索路径里没有 $D/usr/include/x86_64-linux-musl" >&2
    exit 1 ;;
esac
printf 'int main(void){return 0;}\n' > "$work/t.c"
"$HOME/bin/musl-gcc-1.2" -static "$work/t.c" -o "$work/t" && "$work/t" && echo "    C ok"
# 纯 C 静态也要自包含（INTERP 段 0 个）；`|| true` 必备：grep -c 计数 0 时退出码为 1
[ "$(readelf -l "$work/t" | grep -c INTERP || true)" = "0" ] || {
  echo "错误：C 自检产物不是自包含的" >&2; exit 1; }

tmp_rs="$work/hello"
cargo new --bin "$tmp_rs" -q
( cd "$tmp_rs" && \
  CC_x86_64_unknown_linux_musl="$HOME/bin/musl-gcc-1.2" \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$HOME/bin/musl-gcc-1.2" \
  RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build --release -q --target x86_64-unknown-linux-musl )
hello="$tmp_rs/target/x86_64-unknown-linux-musl/release/hello"
"$hello" >/dev/null || { echo "错误：Rust hello 跑不起来（musl 版本或链接参数不对）" >&2; exit 1; }
echo "    Rust ok  ($(file -b "$hello" | cut -c1-40))"
echo "==> 完成：$HOME/bin/x86_64-linux-musl-gcc"
