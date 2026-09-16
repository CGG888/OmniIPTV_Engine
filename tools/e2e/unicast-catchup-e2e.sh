#!/usr/bin/env bash
# 单播 / 回看（`/http/*` 代理）两个行为的端到端回归 —— 不是单测，而是**真实引擎**：
#   ① `[server] unicast_session_idle_secs`：GET/PUT 往返 + 磁盘写入 + **热生效**
#      （`/api/diag` → `data.settings.unicast_session_idle_secs` 立刻变，未重启）
#   ② 回看识别：ZTE 回看分片 URL（只有 `ztestarttime`/`zteendtime`/`prog_time`，
#      没有 `starttime`/`playseek`）必须标成 `catchup`；直播（空值 `starttime=` /
#      无时移参数）必须仍是 `live`；且**一次播放只占一行**（播放列表 + 分片合并）
#   ③ 保留时间真的在生效：把值改小后，无请求超过该时长，会话行会消失
#
# 用法（WSL 内）：`bash tools/e2e/unicast-catchup-e2e.sh [nobuild]`
# 需要 `$HOME/omni-build` 里已经有 amd64-musl 的 release 二进制（默认会先重建）。
set -uo pipefail
export PATH="$HOME/.cargo/bin:$HOME/bin:$PATH"
export CARGO_BUILD_JOBS=4
SRC="/mnt/d/github/OmniIPTV Engine/omni-iptv-engine"
DST="${DST:-$HOME/omni-build}"
BIN="$DST/target/x86_64-unknown-linux-musl/release/omniiptv-engine"
W="/tmp/unicast-e2e"
UPSTREAM_PORT=19090
API_PORT=18099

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

rm -rf "$W"; mkdir -p "$W/log" "$W/logos"
sed -e "s#^path = \"/var/lib/omniiptv/omniiptv.db\"#path = \"$W/omni.db\"#" \
    -e "s#^dir = \"/var/lib/omniiptv/logos\"#dir = \"$W/logos\"#" \
    -e "s#^dir = \"/var/log/omniiptv\"#dir = \"$W/log\"#" \
    -e 's#^bind_address = .*#bind_address = "127.0.0.1"#' \
    -e "s#^port = 8080#port = $API_PORT#" \
    -e 's#^unicast_interface = .*#unicast_interface = ""#' \
    -e 's#^unicast_session_idle_secs = .*#unicast_session_idle_secs = 5#' \
    "$SRC/config.toml.example" > "$W/config.toml"
grep -q '^unicast_session_idle_secs' "$W/config.toml" || \
  sed -i "s#^\[server\]#[server]\nunicast_session_idle_secs = 5#" "$W/config.toml"

python3 "$SRC/tools/e2e/fake_upstream.py" "$UPSTREAM_PORT" >/dev/null 2>&1 &
UPPID=$!
"$BIN" --config "$W/config.toml" > "$W/engine.log" 2>&1 &
ENGPID=$!
for _ in $(seq 1 24); do sleep 0.5; curl -s -m 2 "http://127.0.0.1:$API_PORT/api/health" -o /dev/null && break; done

API="http://127.0.0.1:$API_PORT"
echo "=== ① 空闲值：磁盘表单 vs 运行中生效值（种子 5）==="
curl -s -m 5 "$API/api/config/file/fields" | python3 -c 'import json,sys;d=json.load(sys.stdin)["data"];print("  表单 =", d["server"].get("unicast_session_idle_secs"), "| source =", d["source"])'
curl -s -m 5 "$API/api/diag" | python3 -c 'import json,sys;d=json.load(sys.stdin)["data"];print("  生效 =", d["settings"].get("unicast_session_idle_secs"))'

echo "=== ② 回看 / 直播识别 + 一次播放一行 ==="
# 回看播放列表（starttime/endtime）+ 回看分片（只有 ZTE 记账参数）
curl -s -m 5 -o /dev/null "$API/http/127.0.0.1:$UPSTREAM_PORT/000000002000/201500000129/index.m3u8?starttime=20260914T215900&endtime=20260914T225800"
curl -s -m 5 -o /dev/null "$API/http/127.0.0.1:$UPSTREAM_PORT/000000002000/201500000129/1/1000/202609/seg1.ts?ts_min=1&zduration=7&zte_bandwidth=1000&prog_time=20260914215856&ztestarttime=20260914215900&zteendtime=20260914225800&IASHttpSessionId=RR97"
# 直播播放列表（空值 starttime=）+ 直播分片（无时移参数）
curl -s -m 5 -o /dev/null "$API/http/127.0.0.1:$UPSTREAM_PORT/000000002000/201500000130/index.m3u8?zte_offset=30&ispcode=2&starttime="
curl -s -m 5 -o /dev/null "$API/http/127.0.0.1:$UPSTREAM_PORT/000000002000/201500000130/1/1000/202609/seg2.ts?ts_min=1&zduration=7&IASHttpSessionId=RR98&ispcode=2"
sleep 1
curl -s -m 5 "$API/api/diag" | python3 -c '
import json,sys
rows=json.load(sys.stdin)["data"]["streaming"]["unicast"]
rows.sort(key=lambda r: r["group"])
rc=0
for r in rows:
    want = "catchup" if "129" in r["group"] else "live"
    ok = "OK" if r["mode"] == want and r["requests"] == 2 else "FAIL"
    if ok == "FAIL": rc=1
    print("  [%s] %-28s mode=%-8s reqs=%s bytes=%s" % (ok, r["group"], r["mode"], r["requests"], r["bytes"]))
print("  行数 =", len(rows), "(每路播放 1 行)")
raise SystemExit(rc)'
rc_rows=$?

echo "=== ③ 热改 5 → 120（PUT /api/config/file/fields）==="
curl -s -m 5 -X PUT -H 'Content-Type: application/json' \
  -d '{"fields":{"server":{"unicast_session_idle_secs":120}}}' \
  "$API/api/config/file/fields" | python3 -c 'import json,sys;d=json.load(sys.stdin);print("  saved =", d.get("success"))'
sleep 1
curl -s -m 5 "$API/api/diag" | python3 -c 'import json,sys;d=json.load(sys.stdin)["data"];v=d["settings"].get("unicast_session_idle_secs");print("  改后生效 =", v, "(期望 120)");raise SystemExit(0 if v==120 else 1)'
rc_hot=$?
grep -n 'unicast_session_idle_secs' "$W/config.toml" | sed 's/^/  磁盘: /'

echo "=== ③ 改回 5，验证超过空闲时长后会话消失 ==="
curl -s -m 5 -X PUT -H 'Content-Type: application/json' \
  -d '{"fields":{"server":{"unicast_session_idle_secs":5}}}' "$API/api/config/file/fields" >/dev/null
sleep 8
curl -s -m 5 "$API/api/diag" | python3 -c '
import json,sys
n=len(json.load(sys.stdin)["data"]["streaming"]["unicast"])
print("  8 秒后会话数 =", n, "(期望 0)")
raise SystemExit(0 if n==0 else 1)'
rc_sweep=$?

kill "$ENGPID" "$UPPID" 2>/dev/null; wait "$ENGPID" 2>/dev/null
echo "===== 汇总：会话标记/一行=$rc_rows  热生效=$rc_hot  空闲到期=$rc_sweep（0 = 通过）====="
[ "$rc_rows" = 0 ] && [ "$rc_hot" = 0 ] && [ "$rc_sweep" = 0 ]
