#!/bin/sh
# Build OpenWrt packages for OmniIPTV Engine from a **prebuilt static binary**
# — no OpenWrt SDK, no cross toolchain, no network, no app signing.
#
# Package managers on the target (OpenWrt switched from opkg to apk-tools 3 in
# 25.12, so both are shipped):
#   * `.ipk` — opkg (OpenWrt ≤ 24.10 / iStoreOS): a **gzipped tar** holding
#     `debian-binary`, `control.tar.gz` and `data.tar.gz` (not a Debian `ar`
#     archive — opkg rejects that with "Malformed package file").
#   * `.apk` — apk-tools 3 (OpenWrt 25.12+, Alpine): produced by `apk mkpkg`
#     from the same staged tree. Unsigned on purpose: install with
#     `apk add --allow-untrusted ./pkg.apk` (OpenWrt images have no package key
#     installed for a third-party repository, so signing adds no trust).
#
# usage: make-ipks.sh <path-to-static-binary> <version> <arch> <outdir>
#        arch: x86_64 | aarch64_cortex-a53 | mipsel_24kc | arm_cortex-a7 | ...
#        env:  APK_TOOLS=/path/to/apk  (static apk-tools; omitted => skip .apk)
#              APK_ARCH=...           (optional apk arch; defaults below)
#              PACKAGE_LUCI=0         (optional: skip the shared LuCI package)
#
# apk filenames keep the architecture suffix because several builds share one
# flat GitHub Release namespace. iStore's per-arch repo drops that suffix when
# publishing the same package (see tools/istore-sync.py).
set -eu

BIN=${1:?usage: make-ipks.sh <binary> <version> <arch> <outdir>}
VER=${2:?version}
ARCH=${3:?arch}
OUT=${4:?outdir}

# OpenWrt's opkg arch and apk-tools' architecture are not the same vocabulary.
# iStore publishes arch-specific apk files under e.g. bin/apks/aarch64_generic;
# an apk declaring aarch64_cortex-a53 is rejected there even though the ipk
# using that arch is valid.  Keep the explicit override for non-iStore targets.
case "${APK_ARCH:-}" in
    "") case "$ARCH" in
            aarch64_cortex-a53) APK_ARCH=aarch64_generic ;;
            *) APK_ARCH=$ARCH ;;
        esac ;;
esac

HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# apk-tools 3 creates packages from a staged tree:
#   apk mkpkg --info key:value … --files <dir> [--script post-install:<file>]
# The working host/CI image rarely has it, so callers may pass a downloaded
# static build. Missing apk => the .ipk path still works, only .apk is skipped.
APK_BIN=""
if [ -n "${APK_TOOLS:-}" ]; then
    APK_BIN=$APK_TOOLS
elif command -v apk >/dev/null 2>&1; then
    APK_BIN=$(command -v apk)
fi
APK_VER="$VER-r0"

# The source tree may live on a Windows mount (everything 0777) and rpcd refuses
# to exec world-writable commands, so pin the usual OpenWrt layout: dirs 0755,
# files 0644, scripts under the known bin dirs 0755.
normalise_tree() {
    find "$1" -type d -exec chmod 0755 {} +
    find "$1" -type f -exec chmod 0644 {} +
    for d in usr/libexec etc/init.d usr/local/bin; do
        if [ -d "$1/$d" ]; then
            find "$1/$d" -type f -exec chmod 0755 {} +
        fi
    done
}

# gzip -n: no timestamp/name in the header, so rebuilds are byte-identical.
pack_ipk() {
    # $1 = package dir with control/ (+ optional conffiles, scripts, root/)
    # $2 = data tree for the package root
    pkgdir=$1
    data=$2
    name=$(sed -n 's/^Package:[[:space:]]*//p' "$pkgdir/control")
    staging="$WORK/ipk-$name"
    ctrl="$staging/control"
    mkdir -p "$staging" "$ctrl"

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
    [ -f "$pkgdir/conffiles" ] && cp "$pkgdir/conffiles" "$ctrl/conffiles"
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

pack_apk() {
    # $1 = package name, $2 = apk arch (OpenWrt arch name or noarch),
    # $3 = data tree, $4 = literal one-line description,
    # $5 = install/upgrade script, $6 = optional pre-deinstall/upgrade script,
    # $7 = optional post-deinstall cleanup script
    name=$1
    apk_arch=$2
    data=$3
    desc=$4
    script=${5:-}
    prerm=${6:-}
    post_deinstall=${7:-}
    [ -n "$APK_BIN" ] || { echo "skip ${name}.apk (no apk-tools: set APK_TOOLS)"; return 0; }
    if [ -n "$script" ]; then
        set -- --info name:"$name" --info version:"$APK_VER" \
            --info description:"$desc" --info arch:"$apk_arch" \
            --info origin:"$name" --info license:GPL-2.0-only \
            --info url:"https://github.com/CGG888/OmniIPTV_Engine" \
            --files "$data" --script post-install:"$script" \
            --script post-upgrade:"$script" \
            --output "$OUT/${name}-${APK_VER}-${apk_arch}.apk"
    else
        set -- --info name:"$name" --info version:"$APK_VER" \
            --info description:"$desc" --info arch:"$apk_arch" \
            --info origin:"$name" --info license:GPL-2.0-only \
            --info url:"https://github.com/CGG888/OmniIPTV_Engine" \
            --files "$data" \
            --output "$OUT/${name}-${APK_VER}-${apk_arch}.apk"
    fi
    if [ -n "$prerm" ]; then
        set -- "$@" --script pre-deinstall:"$prerm" --script pre-upgrade:"$prerm"
    fi
    if [ -n "$post_deinstall" ]; then
        set -- "$@" --script post-deinstall:"$post_deinstall"
    fi
    "$APK_BIN" mkpkg "$@"
    echo "built $OUT/${name}-${APK_VER}-${apk_arch}.apk"
}

# ---------------------------------------------------------------------------
# 1. omniiptv-engine: the binary + init script. The config file is NOT shipped:
#    postinst renders it with the engine itself (`--config-export`), so it is
#    always in the schema of the installed binary (no stale template).
# ---------------------------------------------------------------------------
eng="$WORK/engine-root"
mkdir -p "$eng/usr/local/bin" "$eng/etc/init.d"
cp "$BIN" "$eng/usr/local/bin/omniiptv-engine"
cp "$HERE/omniiptv-engine.init" "$eng/etc/init.d/omniiptv-engine"
normalise_tree "$eng"
pack_ipk "$HERE/pkg/omniiptv-engine" "$eng"
pack_apk omniiptv-engine "$APK_ARCH" "$eng" \
    "OmniIPTV Engine - IPTV gateway (static musl build)" \
    "$HERE/pkg/omniiptv-engine/postinst" "$HERE/pkg/omniiptv-engine/prerm"

# ---------------------------------------------------------------------------
# 2. luci-app-omniiptv: the LuCI shell (menu, ACL, view, helper script).
#    Architecture independent => `all` in the ipk control, `noarch` in apk.
#    Release builds package it once (amd64): every matrix job otherwise tries
#    to replace/upload the same release asset concurrently.
# ---------------------------------------------------------------------------
if [ "${PACKAGE_LUCI:-1}" = "1" ]; then
    luci="$WORK/luci-root"
    mkdir -p "$luci"
    cp -a "$HERE/pkg/luci-app-omniiptv/root/." "$luci/"
    # LinkEaseFull reads device-absolute links. Keep the shared icon owned by
    # app-meta and stage links here so a Windows checkout needs no symlinks.
    mkdir -p "$luci/usr/share/linkease/apps.d" "$luci/usr/share/omniiptv/www"
    ln -sf /usr/share/omniiptv/omniiptv-plugin.json \
        "$luci/usr/share/linkease/apps.d/20-omniiptv.json"
    ln -sf /www/luci-static/resources/app-icons/omniiptv.png \
        "$luci/usr/share/omniiptv/www/logo.png"
    normalise_tree "$luci"
    chmod 0755 "$luci/usr/share/omniiptv/register-desktop.sh"
    pack_ipk "$HERE/pkg/luci-app-omniiptv" "$luci"
    pack_apk luci-app-omniiptv noarch "$luci" "LuCI shell for the OmniIPTV Engine" \
        "$HERE/pkg/luci-app-omniiptv/postinst" "$HERE/pkg/luci-app-omniiptv/prerm" \
        "$HERE/pkg/luci-app-omniiptv/postrm"
fi

echo "done: $(ls -1 "$OUT" | tr '\n' ' ')"
