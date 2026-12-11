#!/bin/sh
# ===========================================================================
# OmniIPTV Engine — one-shot installer for OpenWrt (opkg *and* apk-tools 3)
#
#   wget -qO- https://github.com/CGG888/OmniIPTV_Engine/releases/latest/download/install.sh | sh
#
# or, when the file is already on the router:
#
#   sh install.sh              # engine + LuCI shell, latest release
#   sh install.sh --no-luci    # engine only
#   sh install.sh -v 0.1.4     # pin a release
#   sh install.sh --check      # print the assets it would install, then stop
#
# Packages (preferred) are selected by the running system:
#   package manager   apk (OpenWrt 25.12+) / opkg (≤ 24.10, iStoreOS)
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
WANT_LUCI=1
CHECK_ONLY=0
ALLOW_UNVERIFIED=0
DL_DIR="${TMPDIR:-/tmp}/omniiptv-install.$$"

usage() { sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }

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

download() { # $1 = url, $2 = output file
    url=$1; out=$2
    if have aria2c; then
        aria2c -x4 -s4 --allow-overwrite=true --auto-file-renaming=false \
            --console-log-level=warn --summary-interval=0 \
            -d "$(dirname "$out")" -o "$(basename "$out")" "$url" >/dev/null
    elif have curl; then
        curl -fL --retry 3 --connect-timeout 15 -o "$out" "$url"
    elif have wget; then
        wget -q -T 15 -O "$out" "$url"
    else
        die "no downloader found (install curl, wget or aria2)"
    fi
}

fetch_text() { # $1 = url
    if have curl; then
        curl -fsSL --connect-timeout 15 "$1"
    elif have wget; then
        wget -q -T 15 -O - "$1"
    else
        die "no downloader found (install curl or wget)"
    fi
}

# ---------------------------------------------------------------------------
# 3. Resolve the release version
# ---------------------------------------------------------------------------
if [ -z "$VERSION" ]; then
    say "release: resolving the latest tag …"
    REL_JSON=$(fetch_text "https://api.github.com/repos/$REPO/releases/latest" || true)
    [ -n "$REL_JSON" ] || die "could not reach the GitHub API; pass -v <version>"
    VERSION=$(printf '%s' "$REL_JSON" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -n1)
    [ -n "$VERSION" ] || die "could not parse the latest version (pass -v <version>)"
fi
BASE="https://github.com/$REPO/releases/download/v$VERSION"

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
if fetch_text "$BASE/sha256sums.txt" > "$DL_DIR/sha256sums.txt" 2>/dev/null; then
    SUMS="$DL_DIR/sha256sums.txt"
else
    warn "sha256sums.txt not reachable for v$VERSION"
fi

verify() { # $1 = file name inside DL_DIR
    if [ -z "$SUMS" ]; then
        if [ "$ALLOW_UNVERIFIED" -eq 1 ]; then
            warn "unverified $1 (--allow-unverified)"
            return 0
        fi
        die "no checksums available for $1 (use --allow-unverified to override)"
    fi
    want=$(awk -v n="$1" '$2 == n || $2 == "./" n { print $1 }' "$SUMS")
    [ -n "$want" ] || die "$1 missing from sha256sums.txt"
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
    download "$BASE/$name" "$DL_DIR/$name"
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
    if download "$BASE/$ENGINE_ASSET" "$DL_DIR/$ENGINE_ASSET"; then
        verify "$ENGINE_ASSET"
        say "installing the engine package …"
        install_pkg "$DL_DIR/$ENGINE_ASSET" || die "package install failed — rerun with --no-luci or use the tar.gz"
        INSTALLED="package"
        if [ "$WANT_LUCI" -eq 1 ]; then
            say "downloading $LUCI_ASSET …"
            if download "$BASE/$LUCI_ASSET" "$DL_DIR/$LUCI_ASSET"; then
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
    IP=$(/usr/libexec/omniiptvctl url 2>/dev/null | sed 's|https\?://||' | cut -d/ -f1)
    [ -n "$IP" ] && say "console : http://$IP/console"
    TOKEN=$(/usr/libexec/omniiptvctl token 2>/dev/null || true)
    [ -n "$TOKEN" ] && say "token   : $TOKEN"
else
    say "console : http://<router-ip>:8089/console   (then /etc/init.d/omniiptv-engine restart)"
fi
