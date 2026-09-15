#!/usr/bin/env bash
# 全量 FCC 靶场回归：normal / no-psi / field-like / field-like+慢读 / 组播乱序
#
# 靶场构建树 = $DST（保留 cargo 增量缓存，避免每次全量重编）。源码同步用 rsync
# 整棵覆盖，**不要**只 cp 几个文件——曾经漏同步 `web_api/src/handlers.rs`，
# 结果 `/status` 里新加的计数字段永远是默认值 0，白跑一轮还以为"窗口没救回包"。
#
# 在 WSL 里跑：`cp <仓库>/tools/e2e/fcc-regress.sh /tmp/ && sed -i 's/\r$//' /tmp/fcc-regress.sh && bash /tmp/fcc-regress.sh`
# **不要**经 PowerShell 复制本文件：PS 5.1 按 GBK 读无 BOM 的 UTF-8 再写回，
# 注释里的全角括号尾字节会把换行吃掉，注释和下一行命令粘成一行 → bash 语法错。
set -uo pipefail
export PATH="$HOME/.cargo/bin:$HOME/bin:$PATH"
export CARGO_BUILD_JOBS=4
SRC="/mnt/d/github/OmniIPTV Engine/omni-iptv-engine"
DST="$HOME/omni-build"
if command -v rsync >/dev/null 2>&1; then
  rsync -a --exclude target --exclude .git --exclude dist "$SRC/" "$DST/"
else
  for d in core_network core_logic web_api src qos_engine packaging tools; do
    [ -d "$SRC/$d" ] && cp -a "$SRC/$d/." "$DST/$d/"
  done
  cp -a "$SRC/Cargo.toml" "$SRC/Cargo.lock" "$DST/" 2>/dev/null || true
fi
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
  # 乱序窗口计数：recovered>0 证明窗口在真乱序下救回了包（而不是当迟到丢掉）。
  # 取数口径：完整快照在 `GET /api/diag` 的 `data.streaming.channels`（组播源平面）。
  # **不是** `/api/status`（那只是个 uptime/channel_count 的桩），也**不是**
  # `data.channels`（逻辑频道表）——写错了只会静默读到 0/异常，看着像"窗口没生效"。
  curl -s -m 3 http://127.0.0.1:18099/api/diag | python3 -c '
import json,sys
try:
    ch = json.load(sys.stdin)["data"]["streaming"]["channels"]
except Exception as e:
    print("  [counters] 读取失败: %s" % e); raise SystemExit(0)
for c in ch:
    print("  [counters] %s:%s recovered=%s lost=%s late=%s pkts=%s" % (
        c.get("multicast_ip"), c.get("port"), c.get("reorder_recovered_total"),
        c.get("reorder_lost_total"), c.get("late_drops_total"), c.get("packets_total")))'
  kill "$engpid" "$fccpid" 2>/dev/null; wait "$engpid" 2>/dev/null
  echo "[$name] exit=$rc"
  return $rc
}

a=0; b=0; c=0; d=0; e=0
run_case normal 239.255.42.80 5180 1000 || a=$?
run_case nopsi 239.255.42.81 5181 1000 --mcast-no-psi || b=$?
run_case field 239.255.42.82 5182 1000 --burst-stop-short-ms 550 --trickle-mbps 2.2 || c=$?
READ_DELAY=40 run_case slow 239.255.42.83 5183 1000 --burst-stop-short-ms 550 --trickle-mbps 2.2 || d=$?
# ⑤ 组播源侧相邻包互换（真乱序）：窗口必须救回而不是丢帧
run_case reorder 239.255.42.84 5184 1000 --swap-pairs || e=$?
echo "===== 汇总：normal=$a nopsi=$b field=$c slow=$d reorder=$e（0 = 通过）====="
