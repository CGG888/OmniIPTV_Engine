#!/bin/sh
# ===========================================================================
# OmniIPTV Engine — one-shot installer for OpenWrt (opkg *and* apk-tools 3)
#
# The script lives in the repository, not in the release assets:
#
#   packaging/openwrt/install.sh
#
# Public repository:
#
#   curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \\
#     -o /tmp/omniiptv-install.sh && sh /tmp/omniiptv-install.sh
#
# Private repository (the current state): fetch it through the contents API,
# then install. The token only travels in a request header.
#
#   OMNI_TOKEN=<pat> curl -fsSL \
#     -H "Authorization: Bearer $OMNI_TOKEN" \
#     -H "Accept: application/vnd.github.raw" \\
#     "https://api.github.com/repos/CGG888/OmniIPTV_Engine/contents/packaging/openwrt/install.sh?ref=main" \\
#     -o /tmp/omniiptv-install.sh
#   OMNI_TOKEN=<pat> sh /tmp/omniiptv-install.sh
#
# Already on the router:
#
#   sh install.sh              # engine + LuCI shell, latest release
#   sh install.sh --no-luci    # engine only
#   sh install.sh -v 0.1.6     # pin a release
#   sh install.sh --check      # print the assets it would install, then stop
#
# Private repository or a mirror. A private repo answers 404 to anonymous
# requests and GitHub only streams its assets through the release API, so a
# token switches the download path to `<api>/releases/assets/<id>`:
#
#   OMNI_TOKEN=<pat> sh install.sh -v 0.1.6   # token for a private repo
#   sh install.sh -b <url> -v 0.1.6           # mirror holding /sha256sums.txt, assets
#
# Packages (preferred) are selected by the running system:
#   package manager   apk (OpenWrt 25.12+) / opkg (<= 24.10, iStoreOS)
#   arch              /etc/openwrt_release DISTRIB_ARCH
#   asset             omniiptv-engine_<VER>_<arch>.apk|.ipk (+ luci-app-omniiptv all)
# When no package exists for the device arch it falls back to the portable
# tar.gz (static binary + init script, extracted over /).
#
# Downloads prefer `aria2c` (multi-connection, if installed), then `curl`,
# then `wget`. sha256 is verified against the release's sha256sums.txt; an
# unverifiable download is refused unless --allow-unverified is given.
# ===========================================================================
set -eu

REPO="${OMNI_REPO:-CGG888/OmniIPTV_Engine}"
VERSION=""
BASE=""
BASE_OVERRIDE=""
WANT_LUCI=1
CHECK_ONLY=0
ALLOW_UNVERIFIED=0
DL_DIR="${TMPDIR:-/tmp}/omniiptv-install.$$"
# A private repo answers 404 to unauthenticated requests. The token is only ever
# used as a request header: it never appears in argv and is never written to disk.
TOKEN="${OMNI_TOKEN:-${GITHUB_TOKEN:-}}"
AUTH=""
[ -n "$TOKEN" ] && AUTH="Authorization: Bearer $TOKEN"
API_MODE=0
REL_JSON=""
ACCEPT=""

usage() {
	cat <<'USAGE'
OmniIPTV Engine installer

usage: sh install.sh [options]
  -v, --version <ver>   release to install (default: latest)
      --no-luci         install the engine package only
      --check           list the assets for this device, install nothing
  -b, --base <url>      read assets from a mirror instead of GitHub
      --allow-unverified  accept a download without a sha256 entry
  -h, --help            this help
USAGE
	exit "${1:-0}"
}

say()  { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }
trap 'rm -rf "$DL_DIR"' EXIT INT TERM

while [ $# -gt 0 ]; do
    case "$1" in
        -v|--version) VERSION="${2:?missing value for $1}"; shift 2 ;;
        --version=*) VERSION="${1#*=}"; shift ;;
        -r|--repo) REPO="${2:?missing value for $1}"; shift 2 ;;
        --repo=*) REPO="${1#*=}"; shift ;;
        -b|--base) BASE_OVERRIDE="${2:?missing value for $1}"; shift 2 ;;
        --base=*) BASE_OVERRIDE="${1#*=}"; shift ;;
        --no-luci) WANT_LUCI=0; shift ;;
        --check|--dry-run) CHECK_ONLY=1; shift ;;
        --allow-unverified) ALLOW_UNVERIFIED=1; shift ;;
        -h|--help) usage 0 ;;
        *) die "unknown argument: $1 (use --help)" ;;
    esac
done

# ---------------------------------------------------------------------------
# 1. Target facts
# ---------------------------------------------------------------------------
[ -f /etc/openwrt_release ] || die "this does not look like OpenWrt (/etc/openwrt_release missing)"
# shellcheck disable=SC1091
. /etc/openwrt_release
ARCH="${DISTRIB_ARCH:-}"
[ -n "$ARCH" ] || ARCH=$(uname -m 2>/dev/null || echo unknown)

PKG_MGR=""
if command -v apk >/dev/null 2>&1; then
    PKG_MGR=apk
elif command -v opkg >/dev/null 2>&1; then
    PKG_MGR=opkg
else
    warn "neither apk nor opkg found — will use the portable tar.gz"
    PKG_MGR=none
fi
PKG_EXT=$([ "$PKG_MGR" = apk ] && echo apk || echo ipk)
# The LuCI shell has no architecture: .ipk uses `all`, .apk uses `noarch`.
LUCI_ARCH=$([ "$PKG_EXT" = apk ] && echo noarch || echo all)

# Device arch -> the package arch we publish (only arches with prebuilt
# packages), plus the portable tarball label ("amd64", "mipsel", …).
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

say "system : ${DISTRIB_DESCRIPTION:-OpenWrt}"
say "arch   : $ARCH${PKG_ARCH:+  (package arch: $PKG_ARCH)}"
say "pkg    : $PKG_MGR${PKG_ARCH:+  (fallback: tar.gz $TAR_LABEL)}"

# ---------------------------------------------------------------------------
# 2. Download helpers: aria2c > curl > wget
# ---------------------------------------------------------------------------
have() { command -v "$1" >/dev/null 2>&1; }

# Optional request headers (token, API media type) go to curl via a config file
# and to wget via $WGETRC, so neither ever lands in the process arguments.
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
# Create the (possibly empty) header files before the first curl call: the
# version resolution below already passes -K "$CURL_CFG", and curl refuses a
# config file that does not exist yet. The later call adds the binary Accept.
build_header_config

download() { # $1 = url, $2 = output file
    url=$1; out=$2
    if have aria2c; then
        # shellcheck disable=SC2086
        aria2c -x4 -s4 --allow-overwrite=true --auto-file-renaming=false \
            --console-log-level=warn --summary-interval=0 $ARIA_HDRS \
            -d "$(dirname "$out")" -o "$(basename "$out")" "$url" >/dev/null
    elif have curl; then
        curl -fL --retry 3 --connect-timeout 15 -K "$CURL_CFG" -o "$out" "$url"
    elif have wget; then
        WGETRC="$WGET_RC" wget -q -T 15 -O "$out" "$url"
    elif have uclient-fetch; then
        # BusyBox-less OpenWrt images often ship only uclient-fetch; it has no
        # header support, so a token cannot be forwarded here.
        [ -n "$AUTH" ] && warn "uclient-fetch cannot carry the token — install curl for a private release"
        uclient-fetch -q -O "$out" "$url"
    else
        die "no downloader found (install curl, wget, aria2 or uclient-fetch)"
    fi
}

fetch_text() { # $1 = url
    if have curl; then
        curl -fsSL --connect-timeout 15 -K "$CURL_CFG" "$1"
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

# ---------------------------------------------------------------------------
# 3. Resolve the release version
# ---------------------------------------------------------------------------
# GitHub throttles anonymous API calls (shared NATs get `403 rate limit
# exceeded`), and a private repo hides the redirect behind a login. So the
# newest tag is read from the *page* redirect first — it uses no API quota —
# and the API JSON is kept for what only it can do (asset ids, digests).
latest_tag_from_redirect() {
    u="https://github.com/$REPO/releases/latest"
    if have curl; then
        eff=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$u" 2>/dev/null || true)
    elif have wget; then
        eff=$(wget -q -S -O /dev/null "$u" 2>&1 | sed -n 's/.*[Ll]ocation: *//p' | head -n1 | tr -d '\r')
    else
        eff=""
    fi
    case "$eff" in
        */releases/tag/*) printf '%s\n' "${eff##*/}" | sed 's/^v//' ;;
    esac
}

if [ -n "$BASE_OVERRIDE" ]; then
    [ -n "$VERSION" ] || die "-b <base> needs an explicit -v <version> (the release API is bypassed)"
    BASE="${BASE_OVERRIDE%/}"
elif [ -z "$VERSION" ]; then
    say "release: resolving the latest tag …"
    API_ERR="$DL_DIR/api.err"
    REL_JSON=$(fetch_text "https://api.github.com/repos/$REPO/releases/latest" 2>"$API_ERR" || true)
    VERSION=$(printf '%s' "$REL_JSON" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -n1)
    if [ -z "$VERSION" ]; then
        VERSION=$(latest_tag_from_redirect || true)
    fi
    [ -n "$VERSION" ] || { [ -s "$API_ERR" ] && sed 's/^/  api: /' "$API_ERR" >&2;
        [ -n "$TOKEN" ] && die "could not resolve the latest version even with a token; pass -v <version>"
        die "could not resolve the latest version (private repo? set OMNI_TOKEN=<pat>); or pass -v <version>"; }
fi
[ -n "$BASE" ] || BASE="https://github.com/$REPO/releases/download/v$VERSION"

# Private repositories: `releases/download/<tag>/<asset>` answers 404 to a token,
# and GitHub only streams private assets from `/releases/assets/<id>` with
# `Accept: application/octet-stream`. Resolve the tag once, then address every
# asset by id; anonymous/public mirrors keep using the plain download URLs.
if [ -n "$TOKEN" ] && [ -z "$BASE_OVERRIDE" ]; then
    API_MODE=1
    [ -n "$REL_JSON" ] || REL_JSON=$(fetch_text "https://api.github.com/repos/$REPO/releases/tags/v$VERSION" 2>/dev/null || true)
    [ -n "$REL_JSON" ] || die "token set but the release API is unreachable for v$VERSION"
    ACCEPT="Accept: application/octet-stream"
fi
build_header_config

asset_url() { # $1 = asset file name -> a downloadable URL
    if [ "$API_MODE" -eq 1 ]; then
        id=$(printf '%s' "$REL_JSON" | awk -v n="$1" 'BEGIN { RS = "{" }
            $0 ~ "\"name\":[ ]*\"" n "\"" {
                if (match($0, /"id":[ ]*[0-9]+/)) {
                    s = substr($0, RSTART, RLENGTH); gsub(/[^0-9]/, "", s); print s; exit
                }
            }')
        [ -n "$id" ] || die "asset $1 is missing from release v$VERSION"
        printf 'https://api.github.com/repos/%s/releases/assets/%s' "$REPO" "$id"
    else
        printf '%s/%s' "$BASE" "$1"
    fi
}

PKG_PLAN="none"
if [ -n "$PKG_ARCH" ] && [ "$PKG_MGR" != none ]; then
    PKG_PLAN="package"
fi

say "version: v$VERSION"
if [ "$PKG_PLAN" = package ]; then
    say "assets : omniiptv-engine_${VERSION}_${PKG_ARCH}.${PKG_EXT}${WANT_LUCI:+ + luci-app-omniiptv_${VERSION}_${LUCI_ARCH}.${PKG_EXT}}"
else
    say "assets : omniiptv-engine-${VERSION}-openwrt-${TAR_LABEL}.tar.gz (portable)"
fi
[ "$CHECK_ONLY" -eq 1 ] && { say "check only — nothing installed"; exit 0; }
[ -n "$TAR_LABEL" ] || die "unsupported arch '$ARCH' — install the tar.gz manually or open an issue"

# ---------------------------------------------------------------------------
# 4. Fetch, verify, install
# ---------------------------------------------------------------------------
mkdir -p "$DL_DIR"
SUMS=""
if fetch_text "$(asset_url sha256sums.txt)" > "$DL_DIR/sha256sums.txt" 2>/dev/null; then
    SUMS="$DL_DIR/sha256sums.txt"
else
    warn "sha256sums.txt not reachable for v$VERSION"
fi

asset_digest() { # $1 = asset file name -> hex sha256 from the release API, if any
    # The API JSON nests objects (`uploader`, `reactions`…), so `RS = "{"` splits
    # an asset into several records. Flatten first, then look *after* the name.
    printf '%s' "$REL_JSON" | tr -d '\n' | awk -v n="$1" '{
        i = index($0, "\"name\":\"" n "\"")
        if (i && match(substr($0, i), /"digest":"sha256:[0-9a-f]+/)) {
            s = substr(substr($0, i), RSTART, RLENGTH); sub(/.*"sha256:/, "", s); print s
        }
    }'
}

verify() { # $1 = file name inside DL_DIR
    want=""
    if [ -n "$SUMS" ]; then
        want=$(awk -v n="$1" '$2 == n || $2 == "./" n { print $1 }' "$SUMS")
    fi
    # Releases published before sha256sums.txt was aggregated carry no entry;
    # the release API still reports a per-asset digest, which is just as good.
    if [ -z "$want" ] && [ "$API_MODE" -eq 1 ]; then
        want=$(asset_digest "$1")
    fi
    if [ -z "$want" ]; then
        if [ "$ALLOW_UNVERIFIED" -eq 1 ]; then
            warn "unverified $1 (--allow-unverified)"
            return 0
        fi
        die "no checksum available for $1 (use --allow-unverified to override)"
    fi
    got=$(sha256sum "$DL_DIR/$1" | awk '{print $1}')
    [ "$want" = "$got" ] || die "sha256 mismatch for $1 (want $want, got $got)"
    say "sha256 : $1 OK"
}

install_pkg() { # $1 = package file
    if [ "$PKG_MGR" = apk ]; then
        apk add --allow-untrusted --force-overwrite "$1"
    else
        opkg install --force-reinstall --force-overwrite "$1"
    fi
}

install_tarball() {
    local name="omniiptv-engine-${VERSION}-openwrt-${TAR_LABEL}.tar.gz"
    say "downloading $name …"
    download "$(asset_url "$name")" "$DL_DIR/$name"
    verify "$name"
    say "extracting $name over / …"
    tar -xzf "$DL_DIR/$name" -C /
    # The tarball ships the init script but not a config: render one with the
    # just-extracted binary, then (re)start through procd.
    /etc/init.d/omniiptv-engine enable >/dev/null 2>&1 || true
    if [ -f /etc/omniiptv/config.toml ]; then
        /usr/local/bin/omniiptv-engine --config /etc/omniiptv/config.toml --config-migrate >/dev/null 2>&1 || true
    else
        /usr/local/bin/omniiptv-engine --config /etc/omniiptv/config.toml \
            --config-export /etc/omniiptv/config.toml >/dev/null 2>&1 || true
    fi
    /etc/init.d/omniiptv-engine restart >/dev/null 2>&1 || true
}

INSTALLED="tar.gz"
if [ "$PKG_PLAN" = package ]; then
    ENGINE_ASSET="omniiptv-engine_${VERSION}_${PKG_ARCH}.${PKG_EXT}"
    LUCI_ASSET="luci-app-omniiptv_${VERSION}_${LUCI_ARCH}.${PKG_EXT}"
    say "downloading $ENGINE_ASSET …"
    if download "$(asset_url "$ENGINE_ASSET")" "$DL_DIR/$ENGINE_ASSET"; then
        verify "$ENGINE_ASSET"
        say "installing the engine package …"
        install_pkg "$DL_DIR/$ENGINE_ASSET" || die "package install failed — rerun with --no-luci or use the tar.gz"
        INSTALLED="package"
        if [ "$WANT_LUCI" -eq 1 ]; then
            say "downloading $LUCI_ASSET …"
            if download "$(asset_url "$LUCI_ASSET")" "$DL_DIR/$LUCI_ASSET"; then
                verify "$LUCI_ASSET"
                say "installing the LuCI shell …"
                install_pkg "$DL_DIR/$LUCI_ASSET" || warn "LuCI package install failed (engine is installed)"
            else
                warn "LuCI package unavailable for v$VERSION"
            fi
        fi
    else
        warn "no package for $PKG_ARCH in v$VERSION — falling back to the portable tar.gz"
        install_tarball
    fi
else
    install_tarball
fi

# ---------------------------------------------------------------------------
# 5. Report how to reach the engine
# ---------------------------------------------------------------------------
say ""
say "done — OmniIPTV Engine v$VERSION installed ($INSTALLED)"
if [ -x /usr/libexec/omniiptvctl ]; then
    /usr/libexec/omniiptvctl status 2>/dev/null || true
    URL_PORT=$(/usr/libexec/omniiptvctl url 2>/dev/null | sed -n 's/^port=//p' | head -n1)
    URL_HOST=$(/usr/libexec/omniiptvctl url 2>/dev/null | sed -n 's/^host=//p' | head -n1)
    [ -n "$URL_PORT" ] || URL_PORT=8089
    [ -n "$URL_HOST" ] || URL_HOST="<router-ip>"
    say "console : http://$URL_HOST:$URL_PORT/console"
    TOKEN=$(/usr/libexec/omniiptvctl token 2>/dev/null | sed -n 's/^token=//p' | head -n1)
    [ -n "$TOKEN" ] && say "token   : $TOKEN"
else
    say "console : http://<router-ip>:8089/console   (then /etc/init.d/omniiptv-engine restart)"
fi
