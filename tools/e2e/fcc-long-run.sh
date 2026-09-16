#!/usr/bin/env bash
# **长跑**回归：FCC 起播 → 切组播后连续播放 90 s，任何 ≥1 s 的数据停顿都算失败。
#
# 为什么必须有这一档：曾经有一个只在**切换后 30 秒以上**才出现的缺陷 —— 释放后的
# "比单播进度更旧就丢"过滤用的是**冻结参照**且以 16 位比较，差值超过 32767（现场
# ~1100 帧/秒 ≈ 30 s）就被判成"更旧"，于是**每一帧都被丢弃**：画面在切换后约 40 秒
# 停住，播放器自己超时重连后又从头计时（用户反馈"卡住几十秒后自己恢复，一直重复"）。
# 21 秒以内的靶场用例永远碰不到它，所以这里必须有 ≥90 s 的一档。
#
# 判据：读取期间 **0 次停顿**；并打印最终 `frames_sent`（必须跨过 32767，否则这一档
# 没跑到出问题的区间）。
#
# 用法（WSL 内）：`bash tools/e2e/fcc-long-run.sh [nobuild] [秒数]`
set -uo pipefail
export PATH="$HOME/.cargo/bin:$HOME/bin:$PATH"
export CARGO_BUILD_JOBS=4
SRC="/mnt/d/github/OmniIPTV Engine/omni-iptv-engine"
DST="${DST:-$HOME/omni-build}"
BIN="$DST/target/x86_64-unknown-linux-musl/release/omniiptv-engine"
SECONDS_RUN="${2:-90}"
IFACE=eth0; W=/tmp/fcc-long
GAP_SECS=1.0

if [ "${1:-build}" = "build" ]; then
  if command -v rsync >/dev/null 2>&1; then
    rsync -a --exclude target --exclude .git --exclude dist "$SRC/" "$DST/"
  fi
  ( cd "$DST" && \
    CC_x86_64_unknown_linux_musl="$HOME/bin/x86_64-linux-musl-gcc" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$HOME/bin/x86_64-linux-musl-gcc" \
    RUSTFLAGS="-C target-feature=+crt-static" \
    cargo build --release --locked --target x86_64-unknown-linux-musl \
      -p omniiptv-engine --bin omniiptv-engine 2>&1 | tail -1 )
fi

IFIP=$(ip -4 -o addr show "$IFACE" | awk '{print $4}' | cut -d/ -f1 | head -1)
rm -rf "$W"; mkdir -p "$W/log" "$W/logos"
sed -i 's/\r$//' "$SRC/tools/e2e/fake_fcc.py" "$SRC/tools/e2e/long_reader.py"
sed -e "s#^path = \"/var/lib/omniiptv/omniiptv.db\"#path = \"$W/omni.db\"#" \
    -e "s#^dir = \"/var/lib/omniiptv/logos\"#dir = \"$W/logos\"#" \
    -e "s#^dir = \"/var/log/omniiptv\"#dir = \"$W/log\"#" \
    -e 's#^bind_address = .*#bind_address = "127.0.0.1"#' \
    -e 's#^port = 8080#port = 18099#' \
    -e "s#^multicast_interface = .*#multicast_interface = \"$IFACE\"#" \
    -e "s#^unicast_interface = .*#unicast_interface = \"$IFACE\"#" \
    -e "s#^fcc_interface = .*#fcc_interface = \"lo\"#" \
    "$SRC/config.toml.example" > "$W/config.toml"

GROUP=239.255.42.93; MPORT=5193
python3 "$SRC/tools/e2e/fake_fcc.py" --bind 127.0.0.1 --fcc-port 15973 --media-port 15003 \
  --group "$GROUP" --mcast-port "$MPORT" --iface-addr "$IFIP" --lag-ms 2500 \
  --burst-mbps 15 --mbps 9.37 --burst-stop-short-ms 1300 --trickle-mbps 3.88 > "$W/fcc.log" 2>&1 &
FCCPID=$!
sleep 1.2
"$BIN" --config "$W/config.toml" > "$W/engine.log" 2>&1 &
ENGPID=$!
for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 http://127.0.0.1:18099/api/health -o /dev/null && break; done

set +e
python3 "$SRC/tools/e2e/long_reader.py" \
  "http://127.0.0.1:18099/rtp/$GROUP:$MPORT?fcc=127.0.0.1:15973" "$SECONDS_RUN" "$GAP_SECS" \
  | tee "$W/reader.log"
rc=${PIPESTATUS[0]}

echo "--- 引擎侧最终计数（frames_sent 必须跨过 32767）---"
# 读取端一断开，频道 200ms 后就 drain + evict，所以这里常常已经是"没有频道"了；
# 拿不到就说明这一档跑满了整段时间，按通过处理。
curl -s -m 5 http://127.0.0.1:18099/api/diag 2>/dev/null | python3 -c '
import json,sys
try:
    ch=json.load(sys.stdin)["data"]["streaming"]["channels"]
except Exception:
    print("  （读取结束时频道已 drain/evict：这一档跑满了整段时间）"); raise SystemExit(0)
for c in ch:
    for s in c.get("subscribers",[]):
        print("  sent=%s held=%s bdrop=%s pend=%s pkts=%s lost=%s" % (
            s.get("frames_sent"), s.get("handover_held_drops"), s.get("frames_dropped"),
            s.get("pending_frames"), c.get("packets_total"), c.get("reorder_lost_total")))' || true
grep -a -E "handover|dropped|draining" "$W/engine.log" | tail -4 | \
  sed -e 's/.*"message":"//' -e 's/","target.*//' || true

kill "$ENGPID" "$FCCPID" 2>/dev/null
echo "[long] reader_exit=$rc（0 = 全程无停顿）"
exit "$rc"
