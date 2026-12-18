#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# package-static.sh — 将交叉编译好的静态二进制打包成可直接在 OpenWrt 上
# 解压使用的 tar.gz（同时给出 sha256 校验值）。
#
# 用法：
#   package-static.sh <binary> <version> <arch-label> [repo-root]
#
#   参数:
#     binary      交叉编译产物路径，如 target/aarch64-unknown-linux-musl/release/omniiptv-engine
#     version     版本字符串，如 0.1.0 或 0.1.0-g<sha>
#     arch-label  架构标签，如 amd64 / x86_32 / arm64 / armv7 / armv6 / armv5
#     repo-root   仓库根目录（默认取当前目录），用于读取 config.toml.example
#                与 packaging/openwrt/omniiptv-engine.init
#
# 产物：
#   当前目录下生成  omniiptv-engine-<version>-openwrt-<arch-label>.tar.gz
#   tar 内含可直接解压到 OpenWrt 根目录的路径布局：
#     usr/local/bin/omniiptv-engine
#     etc/omniiptv/config.toml
#     etc/init.d/omniiptv-engine
#     README-install.txt
#
# 也可在本机使用：交叉编译好后
#   packaging/openwrt/package-static.sh \
#     target/<triple>/release/omniiptv-engine 0.1.0 amd64 .
# ---------------------------------------------------------------------------
set -euo pipefail

BIN="${1:?usage: package-static.sh <binary> <version> <arch-label> [repo-root]}"
VER="${2:?missing version}"
ARCH="${3:?missing arch label}"
ROOT="${4:-$(pwd)}"

[ -f "$BIN" ] || { echo "error: binary not found: $BIN" >&2; exit 1; }
[ -f "$ROOT/config.toml.example" ] || { echo "error: config.toml.example not found under '$ROOT'" >&2; exit 1; }
[ -f "$ROOT/packaging/openwrt/omniiptv-engine.init" ] || { echo "error: init script not found under '$ROOT/packaging/openwrt'" >&2; exit 1; }

OUT_NAME="omniiptv-engine-${VER}-openwrt-${ARCH}.tar.gz"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
# mktemp creates 0700 directories. The archive's leading "./" entry inherits
# that mode, so extracting as root on OpenWrt would make "/" inaccessible to
# non-root users. Make the stage traversable and archive stable root ownership.
chmod 0755 "$STAGE"

install -d "$STAGE/usr/local/bin" "$STAGE/etc/omniiptv" "$STAGE/etc/init.d"

install -m 0755 "$BIN" "$STAGE/usr/local/bin/omniiptv-engine"
install -m 0644 "$ROOT/config.toml.example" "$STAGE/etc/omniiptv/config.toml"
install -m 0755 "$ROOT/packaging/openwrt/omniiptv-engine.init" "$STAGE/etc/init.d/omniiptv-engine"

cat > "$STAGE/README-install.txt" <<'EOF'
OmniIPTV Engine - static binary for OpenWrt
===========================================

This tarball contains a statically-linked (musl) binary and can be extracted
straight onto an OpenWrt root filesystem:

    tar -C / -xzf omniiptv-engine-<version>-openwrt-<arch>.tar.gz

After extraction:

    # run once manually (foreground)
    /usr/local/bin/omniiptv-engine --config /etc/omniiptv/config.toml

    # or use the procd init script (auto-start on boot)
    /etc/init.d/omniiptv-engine enable
    /etc/init.d/omniiptv-engine start

Edit /etc/omniiptv/config.toml first to match your network (it starts with
documented defaults, so the daemon will boot even without edits).

No libc / runtime dependencies are required: the binary is statically linked.
EOF
chmod 0644 "$STAGE/README-install.txt"

tar -C "$STAGE" --owner=0 --group=0 --numeric-owner -czf "$OUT_NAME" .

echo "artifact: $OUT_NAME"
sha256sum "$OUT_NAME"
