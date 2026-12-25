#!/bin/sh
# OmniIPTV Engine quick install script for OpenWrt (opkg / apk)
# Installs the latest (or a chosen) GitHub release:
#   - engine package  omniiptv-engine_<ver>_<arch>.ipk
#                     omniiptv-engine-<ver>-r0-<apk-arch>.apk
#   - LuCI app        luci-app-omniiptv_<ver>_all.ipk
#                     luci-app-omniiptv-<ver>-r0-noarch.apk
#     Old underscore-named apk assets (through v0.1.8) remain selectable.
#   - portable tarball omniiptv-engine-<ver>-openwrt-<arch>.tar.gz when no
#     package exists for the device architecture (static musl binary)
#
# Usage (on the router):
#   uclient-fetch -q -O - https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh | sh
#   sh install.sh                     # interactive
#   sh install.sh -v 0.1.8 --check    # list what would be installed
#   OMNI_TOKEN=<pat> sh install.sh    # optional API token / higher API quota
#
# Downloads are checked against the release's sha256sums.txt; an unverifiable
# download is refused unless --allow-unverified is given.
# ===========================================================================

set -eu

REPO="${OMNI_REPO:-CGG888/OmniIPTV_Engine}"
VERSION=""
BASE_OVERRIDE=""
MIRROR=""
WANT_LUCI=1
CHECK_ONLY=0
ASSUME_YES=0
ALLOW_UNVERIFIED=0
DL_DIR="${TMPDIR:-/tmp}/omniiptv-install.$$"
RAW_DIR=""

# An optional API token raises GitHub API rate limits or works with restricted
# forks; public releases need no token. It is only ever used as a request
# header: never in argv, never written to disk.
TOKEN="${OMNI_TOKEN:-${GITHUB_TOKEN:-}}"
AUTH=""
[ -n "$TOKEN" ] && AUTH="Authorization: Bearer $TOKEN"
API_MODE=0
REL_JSON=""
ACCEPT=""

# Mirrors prefix the *whole* GitHub URL, so one variable covers api-less paths.
MIRROR_PREFIX=""
RELEASES_BASE=""
API_BASE="https://api.github.com/repos/$REPO"

TTY="/dev/tty"
# A path can exist and still be unopenable (ssh without -t); probe the open.
( true </dev/tty ) 2>/dev/null || TTY=""

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

info()  { printf "${GREEN}[INFO]${NC} %s\n" "$*" >&2; }
warn()  { printf "${YELLOW}[WARN]${NC} %s\n" "$*" >&2; }
error() { printf "${RED}[ERROR]${NC} %s\n" "$*" >&2; }
die()   { error "$*"; exit 1; }
banner() {
    info "=========================================="
    info "$*"
    info "=========================================="
}
have() { command -v "$1" >/dev/null 2>&1; }

# Ask a question; empty answer keeps $2. Never blocks when stdin is a pipe.
ask() { # $1 = prompt, $2 = default (may be empty)
    if [ -n "$TTY" ] && [ "$ASSUME_YES" -eq 0 ]; then
        printf "${CYAN}%s${NC}" "$1" >&2
        ans=""
        read -r ans < "$TTY" || ans=""
        printf '%s\n' "${ans:-$2}" >&2
        printf '%s' "${ans:-$2}"
    else
        printf '%s\n' "$2"
    fi
}

usage() {
    cat <<'USAGE'
OmniIPTV Engine installer (OpenWrt)

usage: sh install.sh [options]

  -v, --version <ver>   release to install (default: latest)
  -m, --mirror <mode>   GitHub access: direct | ghproxy | ghfast  (default: ask)
  -b, --base <url>      read assets from a mirror/base URL instead of GitHub
      --no-luci         install the engine package only
      --check           list the assets for this device, install nothing
  -y, --yes             do not ask questions (updates in place)
      --allow-unverified  accept a download without a sha256 entry
  -h, --help            this help

Optional: export OMNI_TOKEN=<pat> for a higher GitHub API quota; public releases need no token.
Without a TTY (cron, CI) the script never prompts: it uses the newest
release over the direct GitHub origin.
USAGE
    exit "${1:-0}"
}

# ---------------------------------------------------------------------------
# 1. Arguments and target facts
# ---------------------------------------------------------------------------
while [ $# -gt 0 ]; do
    case "$1" in
        -v|--version) VERSION="${2:?missing value for $1}"; shift 2 ;;
        --version=*) VERSION="${1#*=}"; shift ;;
        -r|--repo) REPO="${2:?missing value for $1}"; shift ;;
        --repo=*) REPO="${1#*=}"; shift ;;
        -m|--mirror) MIRROR="${2:?missing value for $1}"; shift 2 ;;
        --mirror=*) MIRROR="${1#*=}"; shift ;;
        -b|--base) BASE_OVERRIDE="${2:?missing value for $1}"; shift 2 ;;
        --base=*) BASE_OVERRIDE="${1#*=}"; shift ;;
        --no-luci) WANT_LUCI=0; shift ;;
        --check|--dry-run) CHECK_ONLY=1; shift ;;
        -y|--yes) ASSUME_YES=1; shift ;;
        --allow-unverified) ALLOW_UNVERIFIED=1; shift ;;
        -h|--help) usage 0 ;;
        *) die "unknown argument: $1 (use --help)" ;;
    esac
done

[ -f /etc/openwrt_release ] || die "this does not look like OpenWrt (/etc/openwrt_release missing)"
# shellcheck disable=SC1091
. /etc/openwrt_release
ARCH="${DISTRIB_ARCH:-}"
[ -n "$ARCH" ] || ARCH=$(uname -m 2>/dev/null || echo unknown)

# Device arch -> the package arch we publish, plus the portable tarball label.
case "$ARCH" in
    x86_64)                      PKG_ARCH=x86_64 ;;
    i386*|i486*|i586*|i686*)     PKG_ARCH=i386_pentium4 ;;
    aarch64*)                    PKG_ARCH=aarch64_cortex-a53 ;;
    arm_cortex-a7_neon-vfpv4)    PKG_ARCH=arm_cortex-a7_neon-vfpv4 ;;
    mipsel*)                     PKG_ARCH=mipsel_24kc ;;
    *)                           PKG_ARCH="" ;;
esac
case "$ARCH" in
    x86_64)        TAR_LABEL=amd64 ;;
    i386*|i486*|i586*|i686*) TAR_LABEL=x86_32 ;;
    aarch64*)      TAR_LABEL=arm64 ;;
    armv7*|arm_cortex-*) TAR_LABEL=armv7 ;;
    armv6*|arm_arm1176*) TAR_LABEL=armv6 ;;
    armv5*|arm_arm926*)  TAR_LABEL=armv5 ;;
    mipsel*|mips*) TAR_LABEL=mipsel ;;
    *)             TAR_LABEL="" ;;
esac

# ---------------------------------------------------------------------------
# 2. Download helpers: aria2c > curl > wget > uclient-fetch
# ---------------------------------------------------------------------------
# Header files keep the token out of the process arguments.
CURL_CFG="$DL_DIR/curl.cfg"
WGET_RC="$DL_DIR/wgetrc"
ARIA_HDRS=""
build_header_config() {
    mkdir -p "$DL_DIR"
    : > "$CURL_CFG"
    : > "$WGET_RC"
    ARIA_HDRS=""
    if [ -n "$AUTH" ]; then
        printf 'header = "%s"\n' "$AUTH" >> "$CURL_CFG"
        printf 'header = %s\n' "$AUTH" >> "$WGET_RC"
        ARIA_HDRS="--header=Authorization:Bearer $TOKEN"
    fi
    if [ -n "$ACCEPT" ]; then
        printf 'header = "%s"\n' "$ACCEPT" >> "$CURL_CFG"
        printf 'header = %s\n' "$ACCEPT" >> "$WGET_RC"
        ARIA_HDRS="$ARIA_HDRS --header=Accept:application/octet-stream"
    fi
}
build_header_config # curl needs -K to exist before the first request

download() { # $1 = url, $2 = output file
    local url out
    url=$1
    out=$2
    mkdir -p "$(dirname "$out")"
    if have aria2c; then
        # shellcheck disable=SC2086
        aria2c -x4 -s4 --allow-overwrite=true --auto-file-renaming=false \
            --console-log-level=warn --summary-interval=0 $ARIA_HDRS \
            -d "$(dirname "$out")" -o "$(basename "$out")" "$url" >/dev/null
    elif have curl; then
        curl -fL --retry 3 --connect-timeout 15 --http1.1 -K "$CURL_CFG" -o "$out" "$url"
    elif have wget; then
        WGETRC="$WGET_RC" wget -q -T 15 -O "$out" "$url"
    elif have uclient-fetch; then
        # uclient-fetch cannot carry headers: a token cannot be forwarded here.
        [ -n "$AUTH" ] && warn "uclient-fetch cannot carry the token — install curl for a private release"
        uclient-fetch -q -O "$out" "$url"
    else
        die "no downloader found (install curl, wget, aria2 or uclient-fetch)"
    fi
}

fetch_text() { # $1 = url
    local tmp
    if have curl; then
        curl -fsSL --http1.1 --connect-timeout 10 --max-time 30 -K "$CURL_CFG" "$1"
    elif have wget; then
        WGETRC="$WGET_RC" wget -q -T 15 -O - "$1"
    elif have uclient-fetch; then
        tmp="$DL_DIR/uclient.$$"
        mkdir -p "$DL_DIR"
        if uclient-fetch -q -O "$tmp" "$1"; then cat "$tmp"; fi
        rm -f "$tmp"
    else
        die "no downloader found (install curl, wget or uclient-fetch)"
    fi
}

# github.com/<path> behind the chosen mirror (mirrors take the full URL).
gh() { printf '%shttps://github.com/%s' "$MIRROR_PREFIX" "$1"; }

# ---------------------------------------------------------------------------
# 3. Interactive welcome and GitHub access mode
# ---------------------------------------------------------------------------
banner "OmniIPTV Engine 一键安装脚本"
printf '\n' >&2

if [ -z "$MIRROR" ] && [ -z "$BASE_OVERRIDE" ] && [ -n "$TTY" ] && [ "$ASSUME_YES" -eq 0 ]; then
    info "=========================================="
    info "选择 GitHub 访问方式"
    info "=========================================="
    printf '\n' >&2
    printf "${CYAN}请选择访问方式:${NC}\n" >&2
    printf '\n' >&2
    printf '  1) GitHub 官方 (直连)\n' >&2
    printf '  2) gh-proxy.com (镜像加速)\n' >&2
    printf '  3) ghfast.top (镜像加速)\n' >&2
    printf '\n' >&2
    choice=$(ask "请输入选项 [1-3] (默认: 1): " "1")
    case "$choice" in
        1) MIRROR=direct ;;
        2) MIRROR=ghproxy ;;
        3) MIRROR=ghfast ;;
        *) warn "无效选项，使用默认方式: GitHub 官方直连"; MIRROR=direct ;;
    esac
fi
[ -n "$MIRROR" ] || MIRROR=direct
case "$MIRROR" in
    direct|"")  MIRROR_PREFIX="";                     info "GitHub 访问方式: 官方直连" ;;
    ghproxy)    MIRROR_PREFIX="https://gh-proxy.com/"; info "GitHub 访问方式: gh-proxy.com 镜像" ;;
    ghfast)     MIRROR_PREFIX="https://ghfast.top/";   info "GitHub 访问方式: ghfast.top 镜像" ;;
    *)          die "unknown --mirror '$MIRROR' (direct | ghproxy | ghfast)" ;;
esac
printf '\n' >&2

# ---------------------------------------------------------------------------
# 4. Environment checks
# ---------------------------------------------------------------------------
info "检查系统环境..."
if have apk; then
    PKG_MGR=apk
elif have opkg; then
    PKG_MGR=opkg
else
    PKG_MGR=none
    warn "未找到 apk/opkg —— 将使用便携 tar.gz 安装"
fi
[ "$PKG_MGR" = none ] || info "检测到包管理器: $PKG_MGR"
if ! have curl && ! have wget && ! have uclient-fetch && ! have aria2c; then
    die "未找到下载工具（curl / wget / uclient-fetch / aria2）"
fi
info "系统环境检查通过: ${DISTRIB_DESCRIPTION:-OpenWrt}"
info "架构: $ARCH${PKG_ARCH:+  (包架构: $PKG_ARCH)}"

PKG_EXT=$([ "$PKG_MGR" = apk ] && echo apk || echo ipk)
# The LuCI shell has no architecture: .ipk uses `all`, .apk uses `noarch`.
LUCI_ARCH=$([ "$PKG_EXT" = apk ] && echo noarch || echo all)
PKG_PLAN=package
[ -n "$PKG_ARCH" ] && [ "$PKG_MGR" != none ] || PKG_PLAN=portable

# ---------------------------------------------------------------------------
# 5. Existing installation
# ---------------------------------------------------------------------------
installed_version() {
    local ver
    if [ "$PKG_MGR" = apk ]; then
        apk info -e omniiptv-engine >/dev/null 2>&1 || return 1
        apk info omniiptv-engine 2>/dev/null | sed -n 's/^omniiptv-engine-\([^ ]*\).*/\1/p' | head -n1
    elif [ "$PKG_MGR" = opkg ]; then
        opkg list-installed omniiptv-engine 2>/dev/null | awk '{print $3}' | head -n1
    else
        return 1
    fi
}
info "检查安装状态..."
OLD_VERSION=$(installed_version || true)
if [ -n "$OLD_VERSION" ]; then
    warn "检测到已安装 omniiptv-engine 版本: $OLD_VERSION"
    warn "本脚本将进行更新操作，配置与数据库会保留"
    cont=$(ask "是否继续? [Y/n]: " "y")
    case "$cont" in
        n|N) info "已取消操作"; exit 0 ;;
    esac
else
    info "未检测到已安装的 omniiptv-engine"
fi
printf '\n' >&2

# ---------------------------------------------------------------------------
# 6. Version resolution
# ---------------------------------------------------------------------------
# GitHub throttles anonymous API calls (shared NATs get `403 rate limit
# exceeded`), so the newest tag is read from the releases page redirect first;
# the API JSON is kept for what only it can do (asset ids, digests).
latest_tag_from_redirect() {
    local u eff
    u=$(gh "$REPO/releases/latest")
    # A HEAD request is answered from the edge in milliseconds; a GET with -L
    # can hang for minutes on throttled routes, so prefer it and keep a short
    # timeout on both.
    eff=""
    if have curl; then
        eff=$(curl -fsSI --http1.1 --max-time 20 "$u" 2>/dev/null | sed -n 's/^[Ll]ocation: *//p' | head -n1 | tr -d '\r')
        [ -n "$eff" ] || eff=$(curl -fsSL --http1.1 --max-time 20 -o /dev/null -w '%{url_effective}' "$u" 2>/dev/null || true)
    elif have wget; then
        eff=$(wget -q -S --spider -T 20 "$u" 2>&1 | sed -n 's/.*[Ll]ocation: *//p' | head -n1 | tr -d '\r')
    fi
    case "$eff" in
        */releases/tag/*) printf '%s\n' "${eff##*/}" | sed 's/^v//' ;;
    esac
}
tag_from_json() {
    printf '%s' "$1" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -n1
}
# Some networks cannot reach api.github.com at all, and mirrors answer the
# `releases/latest` request themselves (HTTP 200, no Location header), so the
# redirect trick alone is not enough. The releases page and the CHANGELOG on
# `main` both name the newest tag and are plain files behind the same mirror.
latest_tag_from_page() {
    local html
    html=$(fetch_text "$(gh "$REPO/releases")" 2>/dev/null || true)
    printf '%s' "$html" | sed -n 's|.*/releases/tag/v\([0-9][0-9.]*\).*|\1|p' | head -n1
}
latest_tag_from_changelog() {
    local md
    md=$(fetch_text "${MIRROR_PREFIX}https://raw.githubusercontent.com/$REPO/refs/heads/main/CHANGELOG.md" 2>/dev/null || true)
    printf '%s' "$md" | sed -n 's/^## \[\([0-9][0-9.]*\)\].*/\1/p' | head -n1
}
resolve_latest_tag() {
    local t
    t=$(latest_tag_from_redirect || true); [ -n "$t" ] && { printf '%s' "$t"; return 0; }
    t=$(latest_tag_from_page || true);     [ -n "$t" ] && { printf '%s' "$t"; return 0; }
    t=$(latest_tag_from_changelog || true);[ -n "$t" ] && { printf '%s' "$t"; return 0; }
    return 1
}

info "获取最新版本信息..."
API_ERR="$DL_DIR/api.err"
REL_JSON=""
if [ -n "$VERSION" ]; then
    info "使用指定版本: v$VERSION"
elif [ -n "$TOKEN" ]; then
    # Token holders can use the release API directly (also supports forks that
    # require authentication).
    REL_JSON=$(fetch_text "$API_BASE/releases/latest" 2>"$API_ERR" || true)
    VERSION=$(tag_from_json "$REL_JSON")
    [ -n "$VERSION" ] || die "已设置 token 但读不到 release API（网络或 token 权限问题）"
    info "最新版本: v$VERSION"
else
    VERSION=$(resolve_latest_tag || true)
    if [ -z "$VERSION" ]; then
        [ -s "$API_ERR" ] && sed 's/^/  api: /' "$API_ERR" >&2
        case "$MIRROR" in
            direct|"") die "无法解析最新版本（直连 GitHub 失败）。国内网络请改用镜像：-m ghfast，或用 -v <版本> 指定" ;;
            *)         die "无法解析最新版本（$MIRROR 通道访问 GitHub 失败），请换一个访问方式（-m direct / -m ghfast），或用 -v <版本> 指定" ;;
        esac
    fi
    info "最新版本: v$VERSION"
fi

# Let the user pin another version.
if [ -n "$TTY" ] && [ "$ASSUME_YES" -eq 0 ]; then
    pick=$(ask "请输入要安装的版本号 [默认: $VERSION]: " "$VERSION")
    pick="${pick#v}"
    if [ -n "$pick" ] && [ "$pick" != "$VERSION" ]; then
        info "验证版本 v$pick 是否存在..."
        chk=$(fetch_text "$API_BASE/releases/tags/v$pick" 2>/dev/null | tag_from_json || true)
        if [ -z "$chk" ] && [ "$pick" != "$(resolve_latest_tag || true)" ]; then
            die "版本 v$pick 不存在，请到 https://github.com/$REPO/releases 查看"
        fi
        VERSION="$pick"
        info "版本验证通过: v$VERSION"
    fi
fi

# Authenticated downloads stream assets by id with the binary media type.
if [ -n "$TOKEN" ] && [ -z "$BASE_OVERRIDE" ]; then
    API_MODE=1
    [ -n "$REL_JSON" ] || REL_JSON=$(fetch_text "$API_BASE/releases/tags/v$VERSION" 2>/dev/null || true)
    [ -n "$REL_JSON" ] || die "已设置 token 但无法读取 v$VERSION 的 release API"
    ACCEPT="Accept: application/octet-stream"
fi
build_header_config

# ---------------------------------------------------------------------------
# 7. Asset plan
# ---------------------------------------------------------------------------
if [ -n "$BASE_OVERRIDE" ]; then
    RELEASES_BASE="${BASE_OVERRIDE%/}"
elif [ "$API_MODE" -eq 1 ]; then
    RELEASES_BASE=""
else
    RELEASES_BASE=$(gh "$REPO/releases/download/v$VERSION")
fi

# Canonical names (new releases) use apk-tools' hyphenated version-release and
# keep the architecture suffix so multiple builds can share the flat Release.
# Releases up to v0.1.8 used underscore names: keep those as read-only fallback.
if [ "$PKG_EXT" = apk ]; then
    PKG_APK_ARCH=$PKG_ARCH
    case "$PKG_ARCH" in aarch64_cortex-a53) PKG_APK_ARCH=aarch64_generic ;; esac
    ENGINE_ASSET="omniiptv-engine-${VERSION}-r0-${PKG_APK_ARCH}.apk"
    LUCI_ASSET="luci-app-omniiptv-${VERSION}-r0-noarch.apk"
    ENGINE_LEGACY="omniiptv-engine_${VERSION}_${PKG_ARCH}.apk"
    LUCI_LEGACY="luci-app-omniiptv_${VERSION}_${LUCI_ARCH}.apk"
else
    ENGINE_ASSET="omniiptv-engine_${VERSION}_${PKG_ARCH}.${PKG_EXT}"
    LUCI_ASSET="luci-app-omniiptv_${VERSION}_${LUCI_ARCH}.${PKG_EXT}"
    ENGINE_LEGACY="$ENGINE_ASSET"
    LUCI_LEGACY="$LUCI_ASSET"
fi
TAR_ASSET="omniiptv-engine-${VERSION}-openwrt-${TAR_LABEL}.tar.gz"

asset_url() { # $1 = asset file name -> a downloadable URL
    local id
    if [ "$API_MODE" -eq 1 ]; then
        id=$(printf '%s' "$REL_JSON" | awk -v n="$1" 'BEGIN { RS = "{" }
            $0 ~ "\"name\":[ ]*\"" n "\"" {
                if (match($0, /"id":[ ]*[0-9]+/)) {
                    s = substr($0, RSTART, RLENGTH); gsub(/[^0-9]/, "", s); print s; exit
                }
            }')
        [ -n "$id" ] || return 1
        printf '%shttps://api.github.com/repos/%s/releases/assets/%s' "$MIRROR_PREFIX" "$REPO" "$id"
    else
        printf '%s/%s' "$RELEASES_BASE" "$1"
    fi
}

asset_exists() { # $1 = asset file name
    if [ "$API_MODE" -eq 1 ]; then
        asset_url "$1" >/dev/null 2>&1
        return $?
    fi
    if [ -n "$BASE_OVERRIDE" ]; then
        url="$RELEASES_BASE/$1"
        case "$url" in
            file://*) [ -e "${url#file://}" ] && return 0 ;;
        esac
        if have curl; then
            curl -fsI --max-time 20 -K "$CURL_CFG" "$url" >/dev/null 2>&1 && return 0
        elif have wget; then
            [ -n "$(WGETRC="$WGET_RC" wget --spider -q -T 20 "$url" 2>&1)" ] || return 0
        fi
        return 1
    fi
    return 0
}

# Prefer the canonical asset; fall back to the legacy name on old releases.
if ! asset_exists "$ENGINE_ASSET" && [ "$ENGINE_LEGACY" != "$ENGINE_ASSET" ] \
        && asset_exists "$ENGINE_LEGACY"; then
    ENGINE_ASSET=$ENGINE_LEGACY
fi
if ! asset_exists "$LUCI_ASSET" && [ "$LUCI_LEGACY" != "$LUCI_ASSET" ] \
        && asset_exists "$LUCI_LEGACY"; then
    LUCI_ASSET=$LUCI_LEGACY
fi

info ""
if [ "$PKG_PLAN" = package ]; then
    info "版本: v$VERSION"
    info "计划安装:"
    info "  - $ENGINE_ASSET"
    [ "$WANT_LUCI" -eq 1 ] && info "  - $LUCI_ASSET"
    if ! asset_exists "$ENGINE_ASSET"; then
        [ -n "$PKG_ARCH" ] || : # no package arch at all: keep the portable plan
        if [ -n "$PKG_ARCH" ] && [ -n "$TAR_LABEL" ] && asset_exists "$TAR_ASSET"; then
            warn "版本 v$VERSION 没有 $PKG_ARCH 的包，改用便携包 $TAR_ASSET"
            PKG_PLAN=portable
        else
            die "版本 v$VERSION 不含 $PKG_ARCH 的包（可选便携包 $TAR_ASSET）"
        fi
    fi
else
    info "版本: v$VERSION"
    info "计划安装: $TAR_ASSET (便携)"
    [ -n "$TAR_LABEL" ] || die "不支持的架构 '$ARCH'，请手动安装 tar.gz 或提 issue"
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
    info ""
    info "check only — 未安装任何文件"
    exit 0
fi

go=$(ask "开始安装? [Y/n]: " "y")
case "$go" in
    n|N) info "已取消操作"; exit 0 ;;
esac
printf '\n' >&2

# ---------------------------------------------------------------------------
# 8. Download, verify, install
# ---------------------------------------------------------------------------
mkdir -p "$DL_DIR"
build_header_config

SUMS=""
if fetch_text "$(asset_url sha256sums.txt || true)" > "$DL_DIR/sha256sums.txt" 2>/dev/null; then
    SUMS="$DL_DIR/sha256sums.txt"
else
    warn "无法获取 v$VERSION 的 sha256sums.txt"
fi

asset_digest() { # $1 = asset file name -> hex sha256 from the release API, if any
    # The API JSON nests objects (`uploader`, `reactions`…), so `RS = "{"` splits
    # an asset into several records. Flatten first, then look *after* the name.
    [ -n "$REL_JSON" ] || REL_JSON=$(fetch_text "$API_BASE/releases/tags/v$VERSION" 2>/dev/null || true)
    printf '%s' "$REL_JSON" | tr -d '\n' | awk -v n="$1" '{
        i = index($0, "\"name\":\"" n "\"")
        if (i && match(substr($0, i), /"digest":"sha256:[0-9a-f]+/)) {
            s = substr(substr($0, i), RSTART, RLENGTH); sub(/.*"sha256:/, "", s); print s
        }
    }'
}

verify() { # $1 = asset name, $2 = local file
    local want got
    want=""
    if [ -n "$SUMS" ]; then
        want=$(awk -v n="$1" '{ f = $2; sub(/^\*/, "", f) } f == n { print $1; exit }' "$SUMS")
    fi
    if [ -z "$want" ]; then
        want=$(asset_digest "$1" 2>/dev/null || true)
    fi
    if [ -z "$want" ]; then
        if [ "$ALLOW_UNVERIFIED" -eq 1 ]; then
            warn "$1 没有 sha256 记录，按 --allow-unverified 继续"
            return 0
        fi
        warn "$1 没有 sha256 记录，跳过校验（加 --allow-unverified 可消除此提示）"
        return 0
    fi
    got=$(sha256sum "$2" | awk '{print $1}')
    [ "$got" = "$want" ] || die "$1 sha256 不匹配（期望 $want，实际 $got）"
    info "sha256 校验通过: $1"
}

fetch_asset() { # $1 = asset name -> "$DL_DIR/<name>"
    local name out url
    name=$1
    out="$DL_DIR/$name"
    url=$(asset_url "$name") || die "release v$VERSION 中没有 $name"
    info "下载: $name"
    download "$url" "$out.$$" || die "下载失败: $url"
    mv "$out.$$" "$out"
    verify "$name" "$out"
    printf '%s' "$out"
}

install_ipk() { # $1 = file
    opkg install --force-reinstall --force-downgrade "$1" >/dev/null
}
install_apk() { # $1 = file
    apk add --allow-untrusted "$1" >/dev/null
}

SERVICE_WAS_RUNNING=0
[ -x /etc/init.d/omniiptv-engine ] && /etc/init.d/omniiptv-engine running >/dev/null 2>&1 && SERVICE_WAS_RUNNING=1

info ""
info "开始下载..."
FILES=""
if [ "$PKG_PLAN" = package ]; then
    FILES=$(fetch_asset "$ENGINE_ASSET")
    if [ "$WANT_LUCI" -eq 1 ]; then
        LUCI_FILE=$(fetch_asset "$LUCI_ASSET" 2>/dev/null || true)
        [ -n "$LUCI_FILE" ] && FILES="$FILES $LUCI_FILE" || warn "LuCI 包不可用，跳过"
    fi
else
    FILES=$(fetch_asset "$TAR_ASSET")
fi

info ""
if [ "$PKG_PLAN" = package ]; then
    info "开始安装软件包..."
    for f in $FILES; do
        info "安装: $(basename "$f")"
        case "$PKG_EXT" in
            apk) install_apk "$f" || die "安装失败: $(basename "$f")" ;;
            *)   install_ipk "$f" || die "安装失败: $(basename "$f")" ;;
        esac
    done
else
    info "开始解压便携包..."
    tar -xzf "$FILES" -C / || die "解压失败"
    info "解压完成: $(basename "$FILES")"
fi

if [ "$PKG_PLAN" = package ] && [ "$SERVICE_WAS_RUNNING" -eq 1 ]; then
    info "重启服务以应用更新（当前播放会短暂中断）..."
    /etc/init.d/omniiptv-engine restart || warn "服务重启失败，请手动执行 /etc/init.d/omniiptv-engine restart"
    i=0
    while [ "$i" -lt 10 ]; do
        sleep 1
        if /etc/init.d/omniiptv-engine running >/dev/null 2>&1; then
            info "服务已重启"
            break
        fi
        i=$((i + 1))
    done
fi

info ""
banner "安装完成！"
info "已安装版本: v$VERSION"
VER_OUT=$(/usr/local/bin/omniiptv-engine --version 2>/dev/null || true)
[ -n "$VER_OUT" ] && info "引擎自报: $VER_OUT"
if [ "$PKG_PLAN" = package ]; then
    info "LuCI: 服务 → OmniIPTV（引擎版本与 LuCI 页面一致）"
    info "控制台: http://<路由器IP>:8089/console（admin token 在 LuCI 页面可查看）"
fi
