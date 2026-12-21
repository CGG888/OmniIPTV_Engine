#!/bin/sh
# Offline regression tests for the LuCI upgrade state protocol.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")/../../.." && pwd)
SRC=${OMNI_CTL_SRC:-"$ROOT/packaging/openwrt/pkg/luci-app-omniiptv/root/usr/libexec/omniiptvctl"}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT INT TERM

mkdir -p "$T/bin" "$T/tmp"
cat > "$T/bin/omniiptv-engine" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "--version" ]; then
	printf 'omniiptv-engine %s\n' "$(cat "$(dirname "$0")/version")"
fi
exit 0
EOF
printf '0.1.9\n' > "$T/bin/version"
cat > "$T/bin/init" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$T/bin/omniiptv-engine" "$T/bin/init"

# The helper uses fixed appliance paths. Point only those at the fixture.
CTL="$T/omniiptvctl"
sed -e "s|^PROG=.*|PROG=$T/bin/omniiptv-engine|" \
	-e "s|^INIT=.*|INIT=$T/bin/init|" "$SRC" > "$CTL"
chmod +x "$CTL"
export TMPDIR="$T/tmp"
STATE="$TMPDIR/omniiptv-upgrade.state"
failures=0

pass() { printf 'ok - %s\n' "$1"; }
fail() { printf 'not ok - %s\n' "$1"; failures=$((failures + 1)); }
expect_line() { # expect_line <label> <output> <literal line>
	if printf '%s\n' "$2" | grep -Fxq "$3"; then pass "$1"; else fail "$1 (missing: $3)"; fi
}
reject_line() { # reject_line <label> <output> <literal line>
	if printf '%s\n' "$2" | grep -Fxq "$3"; then fail "$1 (unexpected: $3)"; else pass "$1"; fi
}
field() { # field <name> <output>
	printf '%s\n' "$2" | sed -n "s/^$1=//p" | head -n1
}

out=$("$CTL" upgrade-status)
expect_line "no state reports idle" "$out" "state=idle"
expect_line "status reports running engine version" "$out" "current=0.1.9"

printf 'state=done\nversion=0.1.8\nerror=\n' > "$STATE"
out=$("$CTL" upgrade-status)
expect_line "legacy v1 completion is ignored" "$out" "state=idle"
reject_line "legacy version is never replayed" "$out" "version=0.1.8"

current=$(date +%s)
cat > "$STATE" <<EOF
schema=2
task_id=$current-100
started_at=$current
updated_at=$current
target_version=0.1.9
channel=direct
state=done
version=0.1.9
error=
EOF
out=$("$CTL" upgrade-status)
expect_line "v2 completion for running version is visible" "$out" "state=done"
expect_line "v2 completion keeps its installed version" "$out" "version=0.1.9"
out=$("$CTL" upgrade-ack wrong-task)
expect_line "ack rejects a different task" "$out" "acked=0"
[ -f "$STATE" ] && pass "foreign task leaves state in place" || fail "foreign task deleted state"
out=$("$CTL" upgrade-ack "$current-100")
expect_line "matching terminal task is acknowledged" "$out" "acked=1"
[ ! -f "$STATE" ] && pass "ack consumes the terminal state" || fail "ack left state behind"
out=$("$CTL" upgrade-status)
expect_line "acknowledged result is not replayed" "$out" "state=idle"

printf '0.1.10\n' > "$T/bin/version"
out=$("$CTL" upgrade-status)
expect_line "old completion is hidden after engine changes" "$out" "state=idle"
reject_line "old completion version is not emitted" "$out" "version=0.1.9"
printf '0.1.9\n' > "$T/bin/version"

cat > "$STATE" <<EOF
schema=2
task_id=$current-101
started_at=$current
updated_at=$current
target_version=0.1.10
state=done
version=0.1.8
error=
EOF
out=$("$CTL" upgrade-status)
expect_line "mismatched done is rejected even with a v2 envelope" "$out" "state=idle"

cat > "$STATE" <<EOF
schema=2
task_id=$current-102
started_at=$current
updated_at=$current
target_version=0.1.10
state=failed
error=sha256 mismatch
EOF
out=$("$CTL" upgrade-status)
expect_line "terminal failure is visible" "$out" "state=failed"
expect_line "terminal failure carries its error" "$out" "error=sha256 mismatch"
out=$("$CTL" upgrade-ack "$current-102")
expect_line "terminal failure is acknowledged" "$out" "acked=1"

cat > "$STATE" <<EOF
schema=2
task_id=$current-103
started_at=$((current - 60))
updated_at=$((current - 60))
target_version=0.1.10
state=downloading
error=
EOF
out=$("$CTL" upgrade-status)
expect_line "orphaned worker becomes a failure" "$out" "state=failed"
expect_line "orphaned worker explains the failure" "$out" "error=upgrade worker stopped unexpectedly"
out=$("$CTL" upgrade-ack "$current-103")
expect_line "orphaned result can be acknowledged" "$out" "acked=1"

cat > "$STATE" <<EOF
schema=2
task_id=$current-104
started_at=$current
updated_at=$current
target_version=0.1.10
state=downloading
error=
EOF
out=$("$CTL" upgrade-status)
expect_line "fresh dispatch keeps startup grace" "$out" "state=downloading"
mkdir "$TMPDIR/omniiptv-upgrade.lock"
printf '%s\n' "$$" > "$TMPDIR/omniiptv-upgrade.lock/pid"
printf 'updated_at=1\n' >> "$STATE"
out=$("$CTL" upgrade-status)
expect_line "live worker is never expired" "$out" "state=downloading"
out=$("$CTL" upgrade-ack "$current-104")
expect_line "active task cannot be acknowledged" "$out" "acked=0"
[ -f "$STATE" ] && pass "active state survives ack" || fail "ack removed active state"
rm -rf "$TMPDIR/omniiptv-upgrade.lock"

if "$CTL" upgrade https://example.invalid/a.tar.gz '' '../bad' > "$T/out" 2>&1; then
	fail "unsafe target version rejected"
else
	pass "unsafe target version rejected"
fi

# Full detached-worker dogfood: fake curl serves a tar carrying a scripted
# "new" engine. The worker must issue a task envelope, verify sha256, replace
# the binary, and produce a terminal done record bound to the observed version.
mkdir -p "$T/payload/usr/local/bin"
command -v cc >/dev/null 2>&1 || { echo "cc is required to build the ELF fixture" >&2; exit 2; }
cat > "$T/payload.c" <<'EOF'
#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
	if (argc > 1 && strcmp(argv[1], "--version") == 0)
		puts("omniiptv-engine 0.1.10");
	return 0;
}
EOF
cc -O2 -o "$T/payload/usr/local/bin/omniiptv-engine" "$T/payload.c"
tar -czf "$T/payload.tar.gz" -C "$T/payload" usr/local/bin/omniiptv-engine
cat > "$T/bin/curl" <<EOF
#!/bin/sh
out=
while [ \$# -gt 0 ]; do
	case "\$1" in
		-o) shift; out=\$1 ;;
	esac
	shift
done
[ -n "\$out" ] || exit 2
cp "$T/payload.tar.gz" "\$out"
EOF
chmod +x "$T/bin/curl"
PATH="$T/bin:$PATH"
export PATH
want=$(sha256sum "$T/payload.tar.gz" | awk '{print $1}')
out=$(PATH="$T/bin:$PATH" "$CTL" upgrade https://api.github.com/repos/CGG888/OmniIPTV_Engine/releases/assets/1 "$want" v0.1.10)
expect_line "worker dispatch reports started" "$out" "started=1"
task=$(field task_id "$out")
[ -n "$task" ] && pass "worker dispatch returns task identity" || fail "worker dispatch omitted task identity"
tries=0
while [ "$tries" -lt 100 ]; do
	out=$("$CTL" upgrade-status)
	case $(field state "$out") in
		done|failed) break ;;
	esac
	tries=$((tries + 1))
	sleep 0.05
done
expect_line "worker completes with actual installed version" "$out" "state=done"
expect_line "worker terminal version is the new binary" "$out" "version=0.1.10"
expect_line "worker reports current engine version" "$out" "current=0.1.10"
expect_line "worker envelope has schema 2" "$out" "schema=2"
expect_line "worker envelope keeps task identity" "$out" "task_id=$task"
expect_line "worker envelope records target version" "$out" "target_version=0.1.10"
[ -n "$(field started_at "$out")" ] && pass "worker envelope records start time" || fail "worker omitted start time"
out=$("$CTL" upgrade-ack "$task")
expect_line "worker completion is acknowledged once" "$out" "acked=1"
out=$("$CTL" upgrade-status)
expect_line "completed worker result is not replayed" "$out" "state=idle"

if [ "$failures" -ne 0 ]; then
	printf '%s checks failed\n' "$failures" >&2
	exit 1
fi
printf 'all ctl upgrade checks passed\n'
