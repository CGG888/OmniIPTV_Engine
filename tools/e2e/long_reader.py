#!/usr/bin/env python3
"""Long-run reader: measure **data stalls** in an engine stream.

Usage: ``long_reader.py <url> [seconds] [gap_seconds]``

Reads as fast as the socket delivers, reports every gap longer than
``gap_seconds`` (default 0.6 s) with its position and length, and exits non-zero
when the worst gap reaches twice that budget. It exists because the
FCC→multicast handover once stopped delivering ~30 s after the switch — a frozen
16-bit sequence comparison started discarding every frame — a defect no short
test can see, and one that looks like "the player froze" from the outside.
"""
import sys
import time
import urllib.request

URL = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:18099/rtp/239.255.42.90:5190?fcc=127.0.0.1:15970"
SECONDS = float(sys.argv[2]) if len(sys.argv) > 2 else 150.0
GAP = float(sys.argv[3]) if len(sys.argv) > 3 else 0.6
FAIL_AT = GAP * 2

started = time.time()
deadline = started + SECONDS
resp = urllib.request.urlopen(URL, timeout=10)
total = 0
last_at = time.time()
gaps = []
print(f"[reader] 读取 {SECONDS:.0f}s，停顿判定 >{GAP}s", flush=True)
while time.time() < deadline:
    chunk = resp.read(256 * 1024)
    now = time.time()
    if not chunk:
        print(f"[reader] {now - started:6.1f}s EOF（上游关闭连接）", flush=True)
        break
    total += len(chunk)
    dt = now - last_at
    if dt >= GAP:
        gaps.append((now - started, dt))
        print(f"[reader] {now - started:6.1f}s **停顿 {dt:.1f}s**（累计 {total/1e6:.2f} MB）", flush=True)
    last_at = now

print(f"[reader] 结束：{SECONDS:.0f}s 内收到 {total/1e6:.2f} MB，停顿 {len(gaps)} 次", flush=True)
for at, dt in gaps:
    print(f"[reader]   gap at {at:.1f}s for {dt:.1f}s", flush=True)
worst = max((dt for _, dt in gaps), default=0.0)
if worst >= FAIL_AT:
    print(f"[reader] ❌ 最长停顿 {worst:.1f}s ≥ {FAIL_AT:.1f}s：引擎/链路在播出中途停过", flush=True)
    sys.exit(1)
sys.exit(0)
