#!/usr/bin/env bash
# 全量 FCC 靶场回归：normal / no-psi / field-like / field-like+慢读
set -uo pipefail
export PATH="$HOME/.cargo/bin:$HOME/bin:$PATH"
export CARGO_BUILD_JOBS=4
SRC="/mnt/d/github/OmniIPTV Engine/omni-iptv-engine"
DST="$HOME/omni-build"
cp "$SRC/core_network/src/channel.rs" "$DST/core_network/src/channel.rs"
cp "$SRC/core_network/src/splice_server.rs" "$DST/core_network/src/splice_server.rs"
sed -i 's/\r$//' "$SRC/tools/e2e/fake_fcc.py"
python3 -m py_compile "$SRC/tools/e2e/fake_fcc.py" && echo "假 FCC 脚本语法 ok"
python3 -m py_compile "$SRC/tools/e2e/send_udp.py" 2>/dev/null || true
cd "$DST" || exit 3
echo "=== 单测（core_network）==="
cargo test --locked -p omni_core_network 2>&1 | grep -E "^test result|FAILED" | head -4
if [ "${1:-build}" = "build" ]; then
  echo "=== 重建 ==="
  CC_x86_64_unknown_linux_musl="$HOME/bin/x86_64-linux-musl-gcc" \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$HOME/bin/x86_64-linux-musl-gcc" \
  RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build --release --locked --target x86_64-unknown-linux-musl -p omniiptv-engine --bin omniiptv-engine 2>&1 | tail -2
fi

BIN="$DST/target/x86_64-unknown-linux-musl/release/omniiptv-engine"
IFACE=eth0; W=/tmp/fcc-reg
IFIP=$(ip -4 -o addr show "$IFACE" | awk '{print $4}' | cut -d/ -f1 | head -1)
rm -rf "$W"; mkdir -p "$W/log" "$W/logos"

sed -e "s#^path = \"/var/lib/omniiptv/omniiptv.db\"#path = \"$W/omni.db\"#" \
    -e "s#^dir = \"/var/lib/omniiptv/logos\"#dir = \"$W/logos\"#" \
    -e "s#^dir = \"/var/log/omniiptv\"#dir = \"$W/log\"#" \
    -e 's#^bind_address = .*#bind_address = "127.0.0.1"#' \
    -e 's#^port = 8080#port = 18099#' \
    -e "s#^multicast_interface = .*#multicast_interface = \"$IFACE\"#" \
    -e "s#^unicast_interface = .*#unicast_interface = \"$IFACE\"#" \
    -e "s#^fcc_interface = .*#fcc_interface = \"lo\"#" \
    "$SRC/config.toml.example" > "$W/config.toml"

run_case() {
  local name="$1"; shift
  local group="$1"; shift
  local mport="$1"; shift
  local lag="$1"; shift
  echo "===== [$name] ====="
  python3 "$SRC/tools/e2e/fake_fcc.py" --bind 127.0.0.1 --fcc-port 15970 --media-port 15000 \
    --group "$group" --mcast-port "$mport" --iface-addr "$IFIP" --lag-ms "$lag" \
    --burst-mbps 6 --mbps 3 "$@" > "$W/fcc-$name.log" 2>&1 &
  local fccpid=$!
  sleep 1.2
  "$BIN" --config "$W/config.toml" > "$W/engine-$name.log" 2>&1 &
  local engpid=$!
  for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 http://127.0.0.1:18099/api/status -o /dev/null && break; done
  python3 "$SRC/tools/e2e/fake_fcc.py" --verify "http://127.0.0.1:18099/rtp/$group:$mport?fcc=127.0.0.1:15970" \
    --seconds 14 ${READ_DELAY:+--read-delay-ms $READ_DELAY} 2>&1 | grep -E "^\[verify\]"
  local rc=${PIPESTATUS[0]}
  grep -a -E "flush:|missing|termination|handover:" "$W/engine-$name.log" | tail -4 | \
    sed -e 's/.*"message":"//' -e 's/","target.*//'
  kill "$engpid" "$fccpid" 2>/dev/null; wait "$engpid" 2>/dev/null
  echo "[$name] exit=$rc"
  return $rc
}

a=0; b=0; c=0; d=0
run_case normal 239.255.42.80 5180 1000 || a=$?
run_case nopsi 239.255.42.81 5181 1000 --mcast-no-psi || b=$?
run_case field 239.255.42.82 5182 1000 --burst-stop-short-ms 550 --trickle-mbps 2.2 || c=$?
READ_DELAY=40 run_case slow 239.255.42.83 5183 1000 --burst-stop-short-ms 550 --trickle-mbps 2.2 || d=$?
echo "===== 汇总：normal=$a nopsi=$b field=$c slow=$d（0 = 通过）====="
