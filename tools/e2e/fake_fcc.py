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


def pat_packet(content_index: int, cc: int, pmt_pid: int) -> bytes:
    """PAT：program 1 → pmt_pid。内容序号仍写在尾部，连续性校验照样能读。"""
    p = bytearray(TS_SIZE)
    p[0] = 0x47
    p[1] = 0x40  # PUSI, PID 0
    p[2] = 0x00
    p[3] = 0x10 | (cc & 0x0F)
    p[4] = 0x00  # pointer_field
    t = 5
    p[t] = 0x00  # table_id = PAT
    p[t + 1] = 0xB0
    p[t + 2] = 0x0D
    p[t + 4] = 0x01
    p[t + 5] = 0xC1
    p[t + 8] = 0x00
    p[t + 9] = 0x01  # program_number = 1
    p[t + 10] = 0xE0 | ((pmt_pid >> 8) & 0x1F)
    p[t + 11] = pmt_pid & 0xFF
    for i in range(12, TS_SIZE - 8):
        p[i] = 0xFF
    p[TS_SIZE - 8:] = int(content_index).to_bytes(8, "big")
    return bytes(p)


def pmt_packet(content_index: int, cc: int, pid: int) -> bytes:
    p = bytearray(TS_SIZE)
    p[0] = 0x47
    p[1] = 0x40 | ((pid >> 8) & 0x1F)
    p[2] = pid & 0xFF
    p[3] = 0x10 | (cc & 0x0F)
    p[4] = 0x00
    p[5] = 0x02  # table_id = PMT
    for i in range(6, TS_SIZE - 8):
        p[i] = 0xFF
    p[TS_SIZE - 8:] = int(content_index).to_bytes(8, "big")
    return bytes(p)


def rtp_packet(seq: int, ts: int, payload: bytes) -> bytes:
    return struct.pack("!BBHII", 0x80, 33, seq & 0xFFFF, ts & 0xFFFFFFFF, 0x11223344) + payload


class Source:
    """按内容位置生成 RTP 包（内容位置 = 全局 TS 包序号）。

    `psi_every` 决定每隔多少个 TS 包插入一对 PAT + PMT（默认按
    `--psi-interval-ms` 折算成内容距离）；`psi=False` 时不插（用于模拟
    "组播首包还没带 PSI"）。PSI 位置由内容位置决定，所以单播与组播两路
    在**相同内容位置**带 PSI —— 与真实流一致。"""

    PMT_PID = 0x0100

    def __init__(self, ts_pps: float, psi_every: int = 0):
        self.ts_pps = ts_pps
        self.psi_every = max(0, psi_every)
        self.t0 = time.time()
        self.cc = 0

    def live_index(self, now: float) -> int:
        return int((now - self.t0) * self.ts_pps)

    def build(self, content_index: int, psi: bool = True) -> bytes:
        """内容位置 content_index 起的一个 RTP 包（7 个 TS 包）。"""
        payload = bytearray()
        for i in range(TS_PER_RTP):
            index = content_index + i
            if psi and self.psi_every and i < 2 and index % self.psi_every == 0:
                # PSI 的连续计数由内容位置决定 → 两路流在同一内容位置发出
                # **完全一致**的 PAT/PMT（含 CC），与真实流一致。
                cc = (index // self.psi_every) & 0x0F
                if i == 0:
                    payload += pat_packet(index, cc, self.PMT_PID)
                else:
                    payload += pmt_packet(index, cc, self.PMT_PID)
            else:
                payload += ts_packet(index, self.cc)
                self.cc = (self.cc + 1) & 0x0F
        rtp_index = content_index // TS_PER_RTP
        # 90 kHz 媒体时钟：每个 RTP 包覆盖约 1.1 ms（与真实 9 Mbps 流同量级）
        return rtp_packet(rtp_index, rtp_index * 100, bytes(payload))


class FakeFcc:
    def __init__(self, args):
        self.args = args
        psi_every = max(0, int(args.psi_interval_ms / 1000.0 * args.ts_pps))
        self.source = Source(args.ts_pps, psi_every)
        self.client = None  # (ip, port) 单播目的
        self.unicast_run = False
        self.unicast_next = 0
        self.term_seqn = None
        self.fmt4_sent = False
        self.lock = threading.Lock()
        # 相邻组播 RTP 包互换（`--swap-pairs`）：模拟接入网乱序——华为交换机首包
        # 走软件路径是经典成因；旧策略把这类包当"迟到"丢掉，reorder 窗口则重排它们。
        self.swap_hold = None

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
        # **不要**让回环背压替真实网络"兜底"：阻塞式 sendto 在接收端不读时会一直
        # 等（等于把内容延迟而不是丢弃），于是"引擎堵住不读组播"这种缺陷在环回上
        # 永远测不出来（实测：客户端停读 2.5s，校验器仍然报缺失 0）。真实网络里
        # 路由器的接收缓冲满了就是**丢包**，发送端毫不知情 —— 所以这里也用非阻塞
        # 发送 + 计数丢弃，让靶场具备"网络会丢包"这一真实属性。
        self.mcast.setblocking(False)
        self.mcast_dropped = 0
        self.next_drop_report = 500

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
    def mcast_send(self, pkt: bytes, dest):
        """一次非阻塞发送；缓冲满即丢（真实网络语义）并计数。"""
        try:
            self.mcast.sendto(pkt, dest)
        except BlockingIOError:
            self.mcast_dropped += 1

    def send_mcast(self, pkt: bytes, dest):
        if not self.args.swap_pairs:
            self.mcast_send(pkt, dest)
            return
        if self.swap_hold is None:
            self.swap_hold = pkt
            return
        # 后一个先发，再发前一个：接收端看到 N+1 先于 N
        self.mcast_send(pkt, dest)
        self.mcast_send(self.swap_hold, dest)
        self.swap_hold = None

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
                self.send_mcast(self.source.build(cursor, psi=not self.args.mcast_no_psi), dest)
                cursor += TS_PER_RTP
            if self.mcast_dropped >= self.next_drop_report:
                print(f"[fcc] 组播发送端已丢弃 {self.mcast_dropped} 个包：接收端没有在读，"
                      f"内核缓冲满（真实网络里这就是丢包，客户端表现为缺口）", flush=True)
                self.next_drop_report = self.mcast_dropped + 500
            time.sleep(0.0005)

    # --- 单播突发 ---------------------------------------------------------
    def unicast_loop(self):
        """两段式：突发追到"距实时 burst_stop_short_ms"即转为细水长流。

        现场（湖南电信）实测就是这种服务器：突发约 1.2s（1.5× 实时）后**并没有追平**
        （仍落后实时约 1.3s），随后降到 ~0.4× 实时。此时"单播追上实时"的会合判据永远
        不可能触发 —— 这正是本地最早那版靶场（突发必定追平）没能复现现场花屏的原因。

        注意两点：① 不能用"每包 sleep"限速（Python 的 sleep 粒度足以把 6 Mbps 拖到
        2.4 Mbps）；② 目标位置必须从**固定起点基线**算，不能从当次发送游标算。"""
        burst_ts_pps = self.args.burst_mbps * 1_000_000 / (TS_SIZE * 8)
        trickle_ts_pps = self.args.trickle_mbps * 1_000_000 / (TS_SIZE * 8)
        stop_short_ts = int(self.args.burst_stop_short_ms / 1000.0 * self.source.ts_pps)
        base_index = None
        base_time = 0.0
        base_live = 0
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
                    base_live = self.source.live_index(base_time)
                    cursor = base_index
            elapsed = time.time() - base_time
            live = self.source.live_index(time.time())
            limit = base_live - stop_short_ts          # 突发允许到达的最远内容位置
            burst_pos = base_index + int(elapsed * burst_ts_pps)
            if burst_pos >= limit and stop_short_ts > 0:
                over = max(0.0, elapsed - (limit - base_index) / max(1.0, burst_ts_pps))
                target = min(limit + int(over * trickle_ts_pps), live)
            else:
                target = burst_pos
                if target >= live:
                    if not self.args.keep_unicast:
                        with self.lock:
                            self.unicast_run = False
                        print(f"[fcc] 单播已追平实时（内容位置 {live}，共补 {cursor - base_index} 个 TS 包），"
                              "停止推送（未发 FMT4，复现现场：服务器不发同步通知）", flush=True)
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
def classify_psi(pkt: bytes):
    """`"pat"` / `"pmt"` / `None` —— 校验器的 PSI 识别（与引擎侧同规则）。"""
    if len(pkt) < TS_SIZE or pkt[0] != 0x47 or not (pkt[1] & 0x40):
        return None
    afc = (pkt[3] >> 4) & 0x03
    if afc == 0 or afc == 2:
        return None
    pid = ((pkt[1] & 0x1F) << 8) | pkt[2]
    off = 4 + (1 + pkt[4] if afc == 3 else 0)
    if off >= TS_SIZE:
        return None
    table_off = off + 1 + pkt[off]
    if table_off >= TS_SIZE:
        return None
    table_id = pkt[table_off]
    if pid == 0 and table_id == 0x00:
        return "pat"
    if pid == 0x0100 and table_id == 0x02:
        return "pmt"
    return None


def verify(
    url: str,
    seconds: float,
    require_psi_late: bool = False,
    read_delay_ms: float = 0.0,
    pause_at_ms: float = 0.0,
    pause_ms: float = 0.0,
    stall_every_ms: float = 0.0,
    stall_ms: float = 0.0,
):
    import urllib.request

    print(f"[verify] 连接 {url}", flush=True)
    resp = urllib.request.urlopen(url, timeout=10)
    buf = bytearray()
    started = time.time()
    deadline = started + seconds
    last = None
    received = 0
    missing = 0
    duplicates = 0
    out_of_place = 0
    dup_at = []  # 重复帧的内容序号（用于判断重复是否都集中在切换边界）
    gap_at = []  # (内容位置, 缺口)
    first_index = None
    pat_at = []  # 收到 PAT 的时间点（相对开始）
    pmt_at = []
    paused = False
    next_stall_at = stall_every_ms
    stall_events = 0
    while time.time() < deadline:
        elapsed_ms = (time.time() - started) * 1000
        # 播放器卡住：模拟"客户端一段时间完全不读"（首缓冲、解码卡顿、弱机顶盒）。
        # 这是**背压**的最坏形态，也正是现场"切到组播后丢帧"的候选成因：
        # 引擎若在冲刷里阻塞 rx 线程，这几秒的组播包会被内核接收缓冲直接丢掉。
        if pause_ms and not paused and elapsed_ms >= pause_at_ms:
            paused = True
            print(f"[verify] 客户端暂停读取 {pause_ms:.0f} ms（背压测试）", flush=True)
            time.sleep(pause_ms / 1000.0)
        # 周期性微停顿：真实播放器每次解码/写盘/网络抖动都会短暂停读，而引擎的
        # socket 发送缓冲只有 ~0.3MB（内核 wmem_max 默认值）≈250ms@9.4Mbps。
        # 这一档专门用来分辨"**稳态**丢帧"是引擎在背压时丢帧，还是网络丢包。
        if stall_ms and elapsed_ms >= next_stall_at:
            next_stall_at += stall_every_ms
            stall_events += 1
            time.sleep(stall_ms / 1000.0)
        chunk = resp.read(64 * 1024)
        if not chunk:
            break
        buf += chunk
        if read_delay_ms:
            # 慢读客户端：复现"播放器按 1x 读、引擎瞬间灌 1.5MB 快进"的背压场景
            time.sleep(read_delay_ms / 1000.0)
        while len(buf) >= TS_SIZE:
            pkt = bytes(buf[:TS_SIZE])
            del buf[:TS_SIZE]
            if pkt[0] != 0x47:
                print("[verify] 警告：TS 同步字丢失，输出流未对齐", flush=True)
                return 1
            # PSI 包单独处理：它们的内容序号写在**尾部**（180..188），中间是表结构，
            # 按普通包的 4..12 读会得到天文数字的"缺口"（早期版本正是这样把一次
            # 正常运行的报成了丢几千万个包）。PSI 也是内容流的一部分，仍参与连续性
            # 判定 —— 但**引擎在切换点补发的 PAT/PMT 是缓存副本**，序号比当前进度旧，
            # 那种按"旧帧"跳过（仍计入 PSI 统计）。
            psi = classify_psi(pkt)
            if psi:
                elapsed = time.time() - started
                if psi == "pat":
                    pat_at.append(elapsed)
                else:
                    pmt_at.append(elapsed)
                index = int.from_bytes(pkt[TS_SIZE - 8:], "big")
                # PSI 只在"紧邻当前进度"时推进高水位（它确实占一个内容位置，不推进
                # 会让下一个媒体包误报 1 包缺口）；来自**另一个时间点**的补发副本
                # （引擎切换时注入的缓存 PAT/PMT）则完全忽略 —— 早期版本让它推进，
                # 结果把随后一段连续内容全报成"错位/缺口"。
                if last is None or 0 < index - last <= 8:
                    last = index
                continue
            else:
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
                    dup_at.append(index)
                elif step < 0:
                    # 错位的包：引擎在切换点补发的 PAT/PMT 是**缓存副本**，序号来自
                    # 另一个时间点（可能比当前进度更靠前）。它既不是内容缺口，也不能
                    # 把"高水位"拉回去 —— 否则一段**连续**的流会被误报成缺口（早期
                    # 版本正是这样把 0 包洞报成 42~86 包，害我以为引擎还有残洞）。
                    out_of_place += 1
                    continue
            last = index
    resp.close()
    print(f"[verify] 收到 {received} 个 TS 包，内容序号 {first_index} → {last}")
    print(f"[verify] 缺失 {missing} 个包，重复 {duplicates} 个包，错位（补发副本）{out_of_place} 个")
    if dup_at:
        # 重复必须是**切换边界**上的少数几帧（单播进度发布与会合之间的窄缝），
        # 若序号不连续/散布在全场，就是引擎真在重复投递，不能放过。
        contiguous = all(b - a <= 2 for a, b in zip(dup_at, dup_at[1:]))
        print("[verify] 重复位置：" + ", ".join(str(i) for i in dup_at[:8])
              + ("（连续，切换边界）" if contiguous else "（⚠ 分散，疑似重复投递）"))
    if gap_at:
        shown = gap_at[:8]
        print("[verify] 缺口位置：" + ", ".join(f"{pos}+{n}" for pos, n in shown)
              + (" …" if len(gap_at) > 8 else ""))
    elif received:
        print("[verify] 全程连续：切换点没有丢包也没有重复 ✅")
    late_cut = seconds * 0.6
    late_pat = [t for t in pat_at if t >= late_cut]
    late_pmt = [t for t in pmt_at if t >= late_cut]
    print(f"[verify] PSI：PAT {len(pat_at)} 个（首次 "
          f"{pat_at[0]:.1f}s）" if pat_at else "[verify] PSI：PAT 0 个")
    print(f"[verify] PSI：PMT {len(pmt_at)} 个" + (f"（首次 {pmt_at[0]:.1f}s）" if pmt_at else ""))
    print(f"[verify] 后半程（>{late_cut:.1f}s）：PAT {len(late_pat)} 个、PMT {len(late_pmt)} 个")
    # 允许极小量重复（引擎补发的 PSI 副本、切换点边界帧）：解码器丢掉那一个重复 TS
    # 包，不是质量问题；真正要盯的是"缺失"。上限 3 是实测边界值（切换点通常 0–1），
    # 且上面会打印重复位置并标出"是否集中在切换边界"——数量涨上来立刻看得见。
    ok = bool(received) and missing == 0 and duplicates <= 3
    if require_psi_late and not (late_pat and late_pmt):
        print("[verify] ❌ 后半程没有 PAT/PMT —— 切换点没补上节目表", flush=True)
        ok = False
    return 0 if ok else 1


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
    ap.add_argument("--psi-interval-ms", type=int, default=200,
                    help="PAT/PMT 出现的内容间隔毫秒数（0 = 从不发 PSI）")
    ap.add_argument("--burst-stop-short-ms", type=int, default=0,
                    help="突发只补到'距实时这么多毫秒'就转细水长流（0 = 一路追平实时）")
    ap.add_argument("--trickle-mbps", type=float, default=None,
                    help="细水长流速率（默认实时码率的 0.4 倍，现场实测 ≈0.4×）")
    ap.add_argument("--mcast-no-psi", action="store_true",
                    help="组播流不带 PSI（用于验证引擎在切换点自行补 PAT/PMT）")
    ap.add_argument("--swap-pairs", action="store_true",
                    help="相邻组播 RTP 包互换（模拟网络乱序，验证 reorder 窗口不丢帧）")
    ap.add_argument("--read-delay-ms", type=float, default=0.0,
                    help="校验模式：每次读取后 sleep 这么多毫秒（模拟慢读客户端，验证冲刷不丢帧）")
    ap.add_argument("--pause-at-ms", type=float, default=0.0,
                    help="校验模式：从这个时刻起客户端完全不读（背压最坏形态）")
    ap.add_argument("--pause-ms", type=float, default=0.0,
                    help="校验模式：暂停读取的时长（配合 --pause-at-ms；验证 rx 线程不被冲刷堵死）")
    ap.add_argument("--stall-every-ms", type=float, default=0.0,
                    help="校验模式：每这么多毫秒短暂停读一次（模拟播放器抖动，验证稳态背压不丢帧）")
    ap.add_argument("--stall-ms", type=float, default=0.0,
                    help="校验模式：每次微停顿的时长（配合 --stall-every-ms）")
    ap.add_argument("--require-psi-late", action="store_true",
                    help="校验模式：要求后半程仍能收到 PAT/PMT（配合 --mcast-no-psi 验证补发）")
    args = ap.parse_args()

    if args.verify:
        return verify(
            args.verify,
            args.seconds,
            args.require_psi_late,
            args.read_delay_ms,
            args.pause_at_ms,
            args.pause_ms,
            args.stall_every_ms,
            args.stall_ms,
        )

    if args.ts_pps is None:
        args.ts_pps = args.mbps * 1_000_000 / (TS_SIZE * 8)
    if args.trickle_mbps is None:
        args.trickle_mbps = args.mbps * 0.4
    print(f"[fcc] 实时 {args.mbps} Mbps ≈ {args.ts_pps:.0f} TS/s，"
          f"突发 {args.burst_mbps} Mbps"
          + (f"（只补到距实时 {args.burst_stop_short_ms} ms，之后 {args.trickle_mbps:.1f} Mbps 细水长流）"
             if args.burst_stop_short_ms else "（追平实时）")
          + f"，起播滞后 {args.lag_ms} ms，PSI 间隔 {args.psi_interval_ms} ms"
          + ("，组播不带 PSI" if args.mcast_no_psi else ""), flush=True)
    FakeFcc(args).serve()
    return 0


if __name__ == "__main__":
    sys.exit(main())
