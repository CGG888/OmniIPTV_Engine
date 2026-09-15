#!/usr/bin/env bash
# 复现"握手冲刷把 rx 线程堵死 → 内核接收缓冲（WSL1 实测只有 0.31MB）溢出丢包"
# 现场形态：突发补不完 + 细水长流 + 深缓冲（lag 2.5s）+ 客户端按 ~1.7× 读。
set -uo pipefail
export PATH="$HOME/.cargo/bin:$HOME/bin:$PATH"
export CARGO_BUILD_JOBS=4
SRC="/mnt/d/github/OmniIPTV Engine/omni-iptv-engine"
DST="$HOME/omni-build"
if [ "${1:-nobuild}" = "build" ]; then
  if command -v rsync >/dev/null 2>&1; then
    rsync -a --exclude target --exclude .git --exclude dist "$SRC/" "$DST/"
  fi
  cd "$DST" || exit 3
  CC_x86_64_unknown_linux_musl="$HOME/bin/x86_64-linux-musl-gcc" \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$HOME/bin/x86_64-linux-musl-gcc" \
  RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build --release --locked --target x86_64-unknown-linux-musl -p omniiptv-engine --bin omniiptv-engine 2>&1 | tail -2
fi
sed -i 's/\r$//' "$SRC/tools/e2e/fake_fcc.py"

BIN="$DST/target/x86_64-unknown-linux-musl/release/omniiptv-engine"
IFACE=eth0; W=/tmp/fcc-deep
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

GROUP=239.255.42.90; MPORT=5190
# 现场量级（湖南电信 9.37 Mbps）：突发只补到距实时 ~1.3s 就转 3.88 Mbps 细水长流 →
# 握手要等 3s 上限 force_arm，持帧 ≈2000 帧（≈2.7MB）——与现场 1632 帧同量级。
# 客户端在握手点前后完全停读 6s（播放器首缓冲/卡顿的最坏形态）：引擎若在冲刷里
# 阻塞 rx 线程，这几秒的组播包会被内核接收缓冲（WSL1 实测 0.31MB ≈ 0.27s@9.4Mbps）
# 丢掉，客户端在切换后就是一大段缺口。
python3 "$SRC/tools/e2e/fake_fcc.py" --bind 127.0.0.1 --fcc-port 15970 --media-port 15000 \
  --group "$GROUP" --mcast-port "$MPORT" --iface-addr "$IFIP" --lag-ms 2500 \
  --burst-mbps 15 --mbps 9.37 --burst-stop-short-ms 1300 --trickle-mbps 3.88 > "$W/fcc.log" 2>&1 &
FCCPID=$!
sleep 1.2
"$BIN" --config "$W/config.toml" > "$W/engine.log" 2>&1 &
ENGPID=$!
for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 http://127.0.0.1:18099/api/status -o /dev/null && break; done
echo "===== [deep] 现场量级 9.37Mbps + 客户端 1.5s 起停读 2.5s ====="
python3 "$SRC/tools/e2e/fake_fcc.py" --verify "http://127.0.0.1:18099/rtp/$GROUP:$MPORT?fcc=127.0.0.1:15970" \
  --seconds 22 --pause-at-ms 1500 --pause-ms 2500 2>&1 | grep -E "^\[verify\]"
rc=${PIPESTATUS[0]}
grep -a -E "flush:|queued|dropped|handover:|buffer|组播发送端" "$W/engine.log" "$W/fcc.log" | tail -8 | \
  sed -e 's/.*"message":"//' -e 's/","target.*//'
curl -s -m 3 http://127.0.0.1:18099/api/diag | python3 -c '
import json,sys
try:
    ch = json.load(sys.stdin)["data"]["streaming"]["channels"]
except Exception as e:
    print("  [counters] 读取失败: %s" % e); raise SystemExit(0)
for c in ch:
    print("  [counters] %s:%s recovered=%s lost=%s late=%s pending_drops=%s pkts=%s" % (
        c.get("multicast_ip"), c.get("port"), c.get("reorder_recovered_total"),
        c.get("reorder_lost_total"), c.get("late_drops_total"),
        c.get("pending_drops_total"), c.get("packets_total")))'
kill "$ENGPID" "$FCCPID" 2>/dev/null; wait "$ENGPID" 2>/dev/null
echo "[deep] exit=$rc"

# ---- 纯组播稳态（不带 ?fcc=）：现场"纯组播也丢帧"的等价形态 ----------------
# 客户端按 1× 读、但每隔 600ms 抖一下停读 300ms（播放器解码/写盘/网络抖动），
# 任何一次抖动都会把引擎 ~0.3MB 的发送缓冲填满。旧实现在这里**丢帧**（RTSP/TS
# 客户端看到的就是缺帧），修复后应当进 pending 队列、按序补发、缺失 0。
GROUP2=239.255.42.91; MPORT2=5191
python3 "$SRC/tools/e2e/fake_fcc.py" --bind 127.0.0.1 --fcc-port 15971 --media-port 15001 \
  --group "$GROUP2" --mcast-port "$MPORT2" --iface-addr "$IFIP" --mbps 9.37 > "$W/fcc2.log" 2>&1 &
FCCPID2=$!
sleep 1.2
"$BIN" --config "$W/config.toml" > "$W/engine2.log" 2>&1 &
ENGPID2=$!
for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 http://127.0.0.1:18099/api/status -o /dev/null && break; done
echo "===== [pure] 纯组播 9.37Mbps + 客户端每 600ms 抖停 300ms ====="
python3 "$SRC/tools/e2e/fake_fcc.py" --verify "http://127.0.0.1:18099/rtp/$GROUP2:$MPORT2" \
  --seconds 20 --stall-every-ms 600 --stall-ms 300 2>&1 | grep -E "^\[verify\]"
rc2=${PIPESTATUS[0]}
grep -a -E "SO_RCVBUF|SO_SNDBUF|client .*behind|组播发送端" "$W/engine2.log" "$W/fcc2.log" | tail -6 | \
  sed -e 's/.*"message":"//' -e 's/","target.*//'
curl -s -m 3 http://127.0.0.1:18099/api/diag | python3 -c '
import json,sys
try:
    ch = json.load(sys.stdin)["data"]["streaming"]["channels"]
except Exception as e:
    print("  [counters] 读取失败: %s" % e); raise SystemExit(0)
for c in ch:
    print("  [counters] %s:%s recovered=%s lost=%s late=%s pending_drops=%s pkts=%s" % (
        c.get("multicast_ip"), c.get("port"), c.get("reorder_recovered_total"),
        c.get("reorder_lost_total"), c.get("late_drops_total"),
        c.get("pending_drops_total"), c.get("packets_total")))'
kill "$ENGPID2" "$FCCPID2" 2>/dev/null; wait "$ENGPID2" 2>/dev/null
echo "[pure] exit=$rc2"

# ---- `?fcc_handover=live`：不追平，直接跳到直播边缘（对齐 I 帧） ----------
GROUP3=239.255.42.92; MPORT3=5192
python3 "$SRC/tools/e2e/fake_fcc.py" --bind 127.0.0.1 --fcc-port 15972 --media-port 15002 \
  --group "$GROUP3" --mcast-port "$MPORT3" --iface-addr "$IFIP" --lag-ms 2500 \
  --burst-mbps 15 --mbps 9.37 --burst-stop-short-ms 1300 --trickle-mbps 3.88 > "$W/fcc3.log" 2>&1 &
FCCPID3=$!
sleep 1.2
"$BIN" --config "$W/config.toml" > "$W/engine3.log" 2>&1 &
ENGPID3=$!
for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 http://127.0.0.1:18099/api/status -o /dev/null && break; done
echo "===== [live] 同上 + ?fcc_handover=live（不追平）====="
python3 "$SRC/tools/e2e/fake_fcc.py" --verify \
  "http://127.0.0.1:18099/rtp/$GROUP3:$MPORT3?fcc=127.0.0.1:15972&fcc_handover=live" \
  --seconds 20 --stall-every-ms 600 --stall-ms 300 2>&1 | grep -E "^\[verify\]"
rc3=${PIPESTATUS[0]}
grep -a -E "live mode|queued .* buffered|jumping" "$W/engine3.log" | tail -3 | \
  sed -e 's/.*"message":"//' -e 's/","target.*//'
kill "$ENGPID3" "$FCCPID3" 2>/dev/null; wait "$ENGPID3" 2>/dev/null
echo "[live] exit=$rc3"
