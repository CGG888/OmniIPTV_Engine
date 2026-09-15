#!/usr/bin/env python3
"""电信制式 FCC 靶场：假 FCC 服务器 + 组播源 + 切换连续性校验器。

为什么需要它：FCC→组播的切换是否**无损**（不跳内容、不重复）只能靠"同一路内容
在两条通路上对齐"来验证。造假运营商源不现实，但 FCC 的机制本身就是"单播把同一
路流从过去高速补发一遍"，所以可以在本机精确复现：

* 组播线程按实时速率发送内容位置 `t` 的包（seq = 内容位置/每包 TS 数）；
* 单播线程从 `t - lag` 开始，用**高于实时**的速率追，追上实时后停止
  （真服务器就是这样：追平就没有可发的了）；
* 两者**共用同一 RTP 序号空间**，这正是切换能"会合"的前提。

每个 188 字节 TS 包里写入 8 字节的**内容序号**（大端），于是校验器只要读客户端
收到的字节流，就能算出切换点是否**丢了内容**（序号跳变）或**重复了内容**。

用法：
    # 1) 起靶场（FCC 信令 + 组播 + 单播突发）
    python3 fake_fcc.py --fcc-port 15970 --media-port 15000 \\
        --group 239.1.1.1 --mcast-port 5140 --iface-addr 172.20.0.5 \\
        --lag-ms 2000 --burst-mbps 30 --mbps 9

    # 2) 校验引擎这次切换（连引擎的 /rtp/...?fcc=... 并解析收到的 TS）
    python3 fake_fcc.py --verify http://127.0.0.1:18099/rtp/239.1.1.1:5140?fcc=127.0.0.1:15970 \\
        --seconds 12

输出：收到的包数、内容序号缺口（丢了多少 TS 包）、重复包数、以及**切换窗口**内的
缺口。无损切换的判据是 `missing == 0 and duplicates == 0`。
"""

import argparse
import socket
import struct
import sys
import threading
import time

TS_SIZE = 188
TS_PER_RTP = 7


def ts_packet(content_index: int, cc: int) -> bytes:
    """188 字节 TS 包：同步字 + 一个 PID + 8 字节内容序号 + 填充。"""
    pkt = bytearray(TS_SIZE)
    pkt[0] = 0x47
    pkt[1] = 0x1F  # PID 0x1FFF (null)，payload_unit_start=0
    pkt[2] = 0xFF
    pkt[3] = 0x10 | (cc & 0x0F)  # payload only + 连续计数
    pkt[4:12] = int(content_index).to_bytes(8, "big")
    for i in range(12, TS_SIZE):
        pkt[i] = 0xFF
    return bytes(pkt)


def rtp_packet(seq: int, ts: int, payload: bytes) -> bytes:
    return struct.pack("!BBHII", 0x80, 33, seq & 0xFFFF, ts & 0xFFFFFFFF, 0x11223344) + payload


class Source:
    """按内容位置生成 RTP 包（内容位置 = 全局 TS 包序号）。"""

    def __init__(self, ts_pps: float):
        self.ts_pps = ts_pps
        self.t0 = time.time()
        self.cc = 0

    def live_index(self, now: float) -> int:
        return int((now - self.t0) * self.ts_pps)

    def build(self, content_index: int) -> bytes:
        """内容位置 content_index 起的一个 RTP 包（7 个 TS 包）。"""
        payload = bytearray()
        for i in range(TS_PER_RTP):
            payload += ts_packet(content_index + i, self.cc)
            self.cc = (self.cc + 1) & 0x0F
        rtp_index = content_index // TS_PER_RTP
        # 90 kHz 媒体时钟：每个 RTP 包覆盖约 1.1 ms（与真实 9 Mbps 流同量级）
        return rtp_packet(rtp_index, rtp_index * 100, bytes(payload))


class FakeFcc:
    def __init__(self, args):
        self.args = args
        self.source = Source(args.ts_pps)
        self.client = None  # (ip, port) 单播目的
        self.unicast_run = False
        self.unicast_next = 0
        self.term_seqn = None
        self.fmt4_sent = False
        self.lock = threading.Lock()

        self.fcc = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.fcc.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.fcc.bind((args.bind, args.fcc_port))

        self.media = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.media.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.media.bind((args.bind, args.media_port))

        self.mcast = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.mcast.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 16)
        self.mcast.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_LOOP, 1)
        if args.iface_addr:
            self.mcast.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF,
                                  socket.inet_aton(args.iface_addr))

    # --- 信令 -------------------------------------------------------------
    def serve(self):
        print(f"[fcc] 信令监听 {self.args.bind}:{self.args.fcc_port}，"
              f"媒体端口 {self.media.getsockname()[1]}", flush=True)
        threading.Thread(target=self.mcast_loop, daemon=True).start()
        threading.Thread(target=self.unicast_loop, daemon=True).start()
        while True:
            data, addr = self.fcc.recvfrom(2048)
            if len(data) < 12:
                continue  # 空探针（引擎用它让某些服务器开始推流）
            fmt = data[0] & 0x1F
            if fmt == 2:
                self.on_request(data, addr)
            elif fmt == 5:
                seqn = struct.unpack("!H", data[14:16])[0] if len(data) >= 16 else 0
                force = data[12] if len(data) >= 13 else 0
                with self.lock:
                    self.term_seqn = (seqn, force)
                    self.unicast_run = False
                print(f"[fcc] 收到 FMT5 终止：seqn={seqn} force={force} → 停止单播", flush=True)

    def on_request(self, data, addr):
        client_port = struct.unpack("!H", data[16:18])[0]
        group = socket.inet_ntoa(data[20:24])
        group_port = struct.unpack("!H", data[18:20])[0]
        print(f"[fcc] FMT2 请求来自 {addr[0]}:{addr[1]}，客户端媒体口 {client_port}，"
              f"目标组 {group}:{group_port}", flush=True)
        reply = bytearray(36)
        reply[0] = 0x80 | 3  # FMT 3
        reply[1] = 205
        struct.pack_into("!H", reply, 2, 36 // 4 - 1)
        reply[12] = 0  # result = 接受
        reply[13] = 2  # type 2 = 单播即将到来
        struct.pack_into("!H", reply, 14, self.fcc.getsockname()[1])  # 信令口（不变）
        struct.pack_into("!H", reply, 16, self.media.getsockname()[1])  # 媒体口
        # reply[20..24] 留 0 = “信令服务器不变”（引擎会在探测新端口后沿用原地址）
        struct.pack_into("!I", reply, 24, 60)  # valid_time
        struct.pack_into("!I", reply, 28, int(self.args.burst_mbps * 1_000_000))
        struct.pack_into("!I", reply, 32, int(self.args.mbps * 1_000_000))
        self.fcc.sendto(bytes(reply), addr)
        with self.lock:
            self.client = (addr[0], client_port)
            now = time.time()
            # 单播从"过去 lag 毫秒"的内容开始追
            self.unicast_next = max(0, self.source.live_index(now) - int(self.args.lag_ms / 1000.0 * self.source.ts_pps))
            self.unicast_run = True
        print(f"[fcc] 已回复 FMT3（type=2），单播从内容位置 {self.unicast_next} 开始，"
              f"速率 {self.args.burst_mbps} Mbps", flush=True)

    # --- 组播（实时）------------------------------------------------------
    def mcast_loop(self):
        """逐包推进内容游标，绝不跳过内容。

        早期版本按 `live_index(now)` 采样发送：线程被抢占时时钟会跳 2 个包，内容里
        就出现 1 个 RTP 包的洞（校验器报 7 包缺口），把**靶场的**抖动误记成引擎丢包。
        游标式不会跳：落后就补发，绝不越过。"""
        dest = (self.args.group, self.args.mcast_port)
        cursor = None
        while True:
            live = self.source.live_index(time.time())
            live -= live % TS_PER_RTP
            if cursor is None:
                cursor = live
            while cursor + TS_PER_RTP <= live:
                self.mcast.sendto(self.source.build(cursor), dest)
                cursor += TS_PER_RTP
            time.sleep(0.0005)

    # --- 单播突发 ---------------------------------------------------------
    def unicast_loop(self):
        """按"时间表"追赶发送，速率由时钟决定。

        两处必须注意：① 不能用"每包 sleep"限速 —— Python 的 sleep 粒度足以把 6 Mbps
        拖到 2.4 Mbps（低于实时），突发永远追不上，测的就是兜底路径而不是会合路径；
        ② 目标位置必须从**固定起点基线**算，不能从当次发送游标算 —— 后者把"已发送量"
        和"时钟进度"重复计入，实测导致突发在实时之前 375 个包就停了。"""
        burst_ts_pps = self.args.burst_mbps * 1_000_000 / (TS_SIZE * 8)
        base_index = None
        base_time = 0.0
        cursor = 0
        while True:
            if not self.unicast_run or self.client is None:
                base_index = None
                time.sleep(0.005)
                continue
            with self.lock:
                dest = self.client
                if base_index is None:
                    base_index = self.unicast_next
                    base_time = time.time()
                    cursor = base_index
            live = self.source.live_index(time.time())
            target = base_index + int((time.time() - base_time) * burst_ts_pps)
            if target >= live:
                if not self.args.keep_unicast:
                    with self.lock:
                        self.unicast_run = False
                    print(f"[fcc] 单播已追平实时（内容位置 {live}，共补 {cursor - base_index} 个 TS 包），"
                          "停止推送"
                          + ("（未发 FMT4，复现现场：服务器不发同步通知）"
                             if not self.args.fmt4 else ""), flush=True)
                    continue
                target = live
            sent = 0
            while cursor + TS_PER_RTP <= target and sent < 40:
                if self.args.fmt4 and not self.fmt4_sent:
                    self.fmt4_sent = True
                    threading.Thread(target=self.send_fmt4, args=(dest[0],), daemon=True).start()
                self.media.sendto(self.source.build(cursor), dest)
                cursor += TS_PER_RTP
                sent += 1
            time.sleep(0.0005)

    def send_fmt4(self, ip):
        pk = bytearray(12)
        pk[0] = 0x80 | 4
        pk[1] = 205
        struct.pack_into("!H", pk, 2, 12 // 4 - 1)
        self.fcc.sendto(bytes(pk), (ip, self.args.fcc_port))
        print("[fcc] 已发送 FMT4 同步通知", flush=True)


# --- 校验：读引擎输出，检查内容序号连续性 ---------------------------------
def verify(url: str, seconds: float):
    import urllib.request

    print(f"[verify] 连接 {url}", flush=True)
    resp = urllib.request.urlopen(url, timeout=10)
    buf = bytearray()
    deadline = time.time() + seconds
    last = None
    received = 0
    missing = 0
    duplicates = 0
    gap_at = []  # (内容位置, 缺口)
    first_index = None
    while time.time() < deadline:
        chunk = resp.read(64 * 1024)
        if not chunk:
            break
        buf += chunk
        while len(buf) >= TS_SIZE:
            pkt = bytes(buf[:TS_SIZE])
            del buf[:TS_SIZE]
            if pkt[0] != 0x47:
                print("[verify] 警告：TS 同步字丢失，输出流未对齐", flush=True)
                return 1
            index = int.from_bytes(pkt[4:12], "big")
            received += 1
            if first_index is None:
                first_index = index
            if last is not None:
                step = index - last
                if step > 1:
                    missing += step - 1
                    gap_at.append((last, step - 1))
                elif step == 0:
                    duplicates += 1
            last = index
    resp.close()
    print(f"[verify] 收到 {received} 个 TS 包，内容序号 {first_index} → {last}")
    print(f"[verify] 缺失 {missing} 个包，重复 {duplicates} 个包")
    if gap_at:
        shown = gap_at[:8]
        print("[verify] 缺口位置：" + ", ".join(f"{pos}+{n}" for pos, n in shown)
              + (" …" if len(gap_at) > 8 else ""))
    elif received:
        print("[verify] 全程连续：切换点没有丢包也没有重复 ✅")
    return 0 if (received and missing == 0 and duplicates == 0) else 1


def main():
    ap = argparse.ArgumentParser(description="电信 FCC 靶场（服务器 + 校验器）")
    ap.add_argument("--verify", metavar="URL", help="改为校验模式：读引擎输出并检查连续性")
    ap.add_argument("--seconds", type=float, default=12.0, help="校验时长")
    ap.add_argument("--bind", default="127.0.0.1", help="FCC 信令绑定地址")
    ap.add_argument("--fcc-port", type=int, default=15970)
    ap.add_argument("--media-port", type=int, default=15000, help="对外宣称的媒体端口")
    ap.add_argument("--group", default="239.1.1.1")
    ap.add_argument("--mcast-port", type=int, default=5140)
    ap.add_argument("--iface-addr", default=None, help="组播发送网卡地址（引擎 join 的那块）")
    ap.add_argument("--mbps", type=float, default=9.0, help="实时码率")
    ap.add_argument("--burst-mbps", type=float, default=30.0, help="单播突发码率")
    ap.add_argument("--ts-pps", type=float, default=None, help="每秒 TS 包数（默认按码率折算）")
    ap.add_argument("--lag-ms", type=int, default=2000, help="单播从过去多少毫秒开始补")
    ap.add_argument("--keep-unicast", action="store_true",
                    help="追平实时后继续按实时速率推（模拟服务器不停）")
    ap.add_argument("--fmt4", action="store_true", help="追平前发送 FMT4 同步通知")
    args = ap.parse_args()

    if args.verify:
        return verify(args.verify, args.seconds)

    if args.ts_pps is None:
        args.ts_pps = args.mbps * 1_000_000 / (TS_SIZE * 8)
    print(f"[fcc] 实时 {args.mbps} Mbps ≈ {args.ts_pps:.0f} TS/s，"
          f"突发 {args.burst_mbps} Mbps，起播滞后 {args.lag_ms} ms", flush=True)
    FakeFcc(args).serve()
    return 0


if __name__ == "__main__":
    sys.exit(main())
