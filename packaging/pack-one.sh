#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# pack-one.sh — **唯一**打包入口：一次编译只允许产出一个交付物。
#
# 用法：
#   bash packaging/pack-one.sh <binary> <arch-label>
#
#   参数:
#     binary      相对仓库根的二进制路径，如
#                 target/mipsel-unknown-linux-musl/release/omniiptv-engine
#     arch-label  架构标签：amd64 / arm64 / armv7 / armv6 / mipsel
#
# 产物（落在 $OUT_DIR，默认 <仓库根>/dist）：
#   omniiptv-engine-<version>-local-<sha>-openwrt-<arch-label>.tar.gz
#   tar 内为可直接解压到根目录的布局：usr/local/bin + etc/init.d + etc/omniiptv
#
# 版本与 commit：
#   version 取根 Cargo.toml [workspace.package] version；
#   sha 优先取环境变量 OMNI_BUILD_COMMIT（WSL 构建副本里没有 .git，
#   由 tools/wsl-agent.mjs 注入），否则 `git rev-parse --short HEAD`，都没有则 `dev`。
#   —— 名字里带 sha 才不会被下一次同版本编译静默覆盖。
#
# 单产物红线（见 tasks/docs/经验与教训.md 2026-09-12）：
#   结构化 OpenWrt 包是**唯一主产物**；裸二进制 tar 仅在 package-static.sh
#   真的失败时兜底产出，并明确告警。历史上这里守卫条件写成了另一个文件名
#   （`…-<ver>-mipsel.tar.gz` vs `…-<ver>-openwrt-mipsel.tar.gz`），导致兜底
#   恒真、每次编译都多出一个语义不同的裸包。
#   打包成功后再清掉**同架构**的旧包，使 $OUT_DIR 恒等于"本次构建产物"
#   （产物名带 commit 后，多次构建否则会按 commit 累积）。
# ---------------------------------------------------------------------------
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

BIN="${1:?usage: pack-one.sh <binary> <arch-label>}"
ARCH="${2:?usage: pack-one.sh <binary> <arch-label>}"
[ -f "$BIN" ] || { echo "错误：找不到二进制 $BIN" >&2; exit 1; }

OUT_DIR="${OUT_DIR:-$ROOT/dist}"
export OUT_DIR
mkdir -p "$OUT_DIR"

VER=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1 | tr -d '\r')
SHA="${OMNI_BUILD_COMMIT:-}"
if [ -z "$SHA" ]; then
  SHA=$(git rev-parse --short HEAD 2>/dev/null | tr -d '\r' || true)
fi
VER="${VER:-0.1.5}-local-${SHA:-dev}"

PACKED=""
if [ -f "$ROOT/packaging/openwrt/package-static.sh" ]; then
  # package-static.sh 把 tar 写在**当前目录**，所以必须进 $ROOT 再调用。
  if ( cd "$ROOT" && bash packaging/openwrt/package-static.sh "$BIN" "$VER" "$ARCH" "$ROOT" >/dev/null 2>&1 ); then
    for f in "$ROOT"/omniiptv-engine-*-openwrt-"$ARCH".tar.gz; do
      [ -f "$f" ] || continue
      mv -f "$f" "$OUT_DIR/" && PACKED="$OUT_DIR/$(basename "$f")"
    done
  fi
fi

if [ -z "$PACKED" ]; then
  echo "警告：结构化 OpenWrt 打包失败，回退为裸二进制包（不含 init/config 布局）" >&2
  PACKED="$OUT_DIR/omniiptv-engine-${VER}-${ARCH}.tar.gz"
  tar -czf "$PACKED" -C "$(dirname "$BIN")" omniiptv-engine
fi

# dist/ 的语义 = "**本次**构建产物"。产物名带 commit 后，多次构建会按 commit 累积，
# 目录/面板看起来又像"一次编译出多个产物"；这里在打包成功后清掉**同架构的旧包**
# （含历史 commit 与旧版裸包）。放在成功后清，失败时至少保留上一份可用产物。
for old in "$OUT_DIR"/omniiptv-engine-*-openwrt-"$ARCH".tar.gz "$OUT_DIR"/omniiptv-engine-*-"$ARCH".tar.gz; do
  [ -f "$old" ] || continue
  if [ "$old" != "$PACKED" ]; then
    rm -f "$old"
    echo "已清理同架构旧产物：$(basename "$old")" >&2
  fi
done

echo "$PACKED"
