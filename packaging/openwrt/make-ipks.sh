#!/bin/sh
# Build the OpenWrt .ipk packages for OmniIPTV Engine from a **prebuilt static
# binary** — no OpenWrt SDK, no cross toolchain, no network.
#
# An OpenWrt .ipk is a **gzipped tar** holding three members: `debian-binary`,
# `control.tar.gz` and `data.tar.gz` (not a Debian `ar` archive — opkg rejects
# `ar` with "Malformed package file"), so any host with tar/gzip can produce
# one. This is the packaging path used
# by CI/release and by developers; `packaging/openwrt/Makefile` remains for
# SDK/userspace builds.
#
# usage: make-ipks.sh <path-to-static-binary> <version> <arch> <outdir>
#        arch: x86_64 | aarch64_cortex-a53 | mipsel_24kc | arm_cortex-a7 | ...
set -eu

BIN=${1:?usage: make-ipks.sh <binary> <version> <arch> <outdir>}
VER=${2:?version}
ARCH=${3:?arch}
OUT=${4:?outdir}

HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# gzip -n: no timestamp/name in the header, so rebuilds are byte-identical.

pack_ipk() {
    # $1 = package dir with control/ (+ optional conffiles, scripts, root/)
    # $2 = extra data tree merged into the package root
    pkgdir=$1
    extra=$2
    name=$(sed -n 's/^Package:[[:space:]]*//p' "$pkgdir/control")
    staging="$WORK/$name"
    data="$staging/data"
    ctrl="$staging/control"
    mkdir -p "$data" "$ctrl"

    [ -d "$pkgdir/root" ] && cp -a "$pkgdir/root/." "$data/"
    [ -n "$extra" ] && cp -a "$extra/." "$data/"

    # Normalise modes. The source tree may live on a Windows mount (everything
    # 0777) and rpcd refuses to exec world-writable commands, so pin the usual
    # OpenWrt layout: dirs 0755, files 0644, scripts under the known bin dirs 0755.
    find "$data" -type d -exec chmod 0755 {} +
    find "$data" -type f -exec chmod 0644 {} +
    for d in usr/libexec etc/init.d usr/local/bin; do
        [ -d "$data/$d" ] && find "$data/$d" -type f -exec chmod 0755 {} +
    done

    # Control fields: @VERSION@ / @ARCH@ / @SIZE@ / @DEPENDS@ placeholders.
    # `depends` (one file per package) keeps the control file readable.
    size=$(du -sk "$data" | cut -f1)
    dep=""
    [ -f "$pkgdir/depends" ] && dep=$(tr -d "\n" < "$pkgdir/depends")
    sed -e "s|@VERSION@|$VER|g" \
        -e "s|@DEPENDS@|$dep|g" \
        -e "s|@ARCH@|$ARCH|g" \
        -e "s|@SIZE@|$size|g" \
        "$pkgdir/control" > "$ctrl/control"
    # An empty `Depends:` line crashes some opkg builds (iStoreOS 24.10 segfaults
    # while parsing the stanza) — drop it when there is nothing to depend on.
    [ -n "$dep" ] || sed -i '/^Depends:[[:space:]]*$/d' "$ctrl/control"
    if [ -f "$pkgdir/conffiles" ]; then
        cp "$pkgdir/conffiles" "$ctrl/conffiles"
    fi
    for s in preinst postinst prerm postrm; do
        if [ -f "$pkgdir/$s" ]; then
            cp "$pkgdir/$s" "$ctrl/$s"
            chmod 0755 "$ctrl/$s"
        fi
    done

    echo "2.0" > "$staging/debian-binary"
    ( cd "$ctrl" && tar --owner=0 --group=0 --numeric-owner -cf - . | gzip -n > "$staging/control.tar.gz" )
    ( cd "$data" && tar --owner=0 --group=0 --numeric-owner -cf - . | gzip -n > "$staging/data.tar.gz" )

    file_arch=$ARCH
    grep -qi "^Architecture:[[:space:]]*all" "$ctrl/control" && file_arch=all
    # opkg reads the package as a gzipped tar: pack the three members into one.
    ( cd "$staging" && tar --owner=0 --group=0 --numeric-owner -cf - \
        ./debian-binary ./control.tar.gz ./data.tar.gz | gzip -n > "$OUT/${name}_${VER}_${file_arch}.ipk" )
    echo "built $OUT/${name}_${VER}_${file_arch}.ipk"
}

# ---------------------------------------------------------------------------
# 1. omniiptv-engine: the binary + init script. The config file is NOT shipped:
#    the postinst renders it with the engine itself (`--config-export`), so it
#    is always in the schema of the installed binary (no stale template).
# ---------------------------------------------------------------------------
eng="$WORK/engine-root"
mkdir -p "$eng/usr/local/bin" "$eng/etc/init.d" "$eng/etc/omniiptv"
cp "$BIN" "$eng/usr/local/bin/omniiptv-engine"
chmod 0755 "$eng/usr/local/bin/omniiptv-engine"
cp "$HERE/omniiptv-engine.init" "$eng/etc/init.d/omniiptv-engine"
chmod 0755 "$eng/etc/init.d/omniiptv-engine"
pack_ipk "$HERE/pkg/omniiptv-engine" "$eng"

# ---------------------------------------------------------------------------
# 2. luci-app-omniiptv: the LuCI shell (menu, ACL, view, helper script).
# ---------------------------------------------------------------------------
pack_ipk "$HERE/pkg/luci-app-omniiptv" ""

echo "done: $(ls -1 "$OUT" | tr '\n' ' ')"
