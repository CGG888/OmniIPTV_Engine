#!/usr/bin/env python3
"""UDP / multicast sender for the e2e harness (backlog T-01).

Streams a synthetic (or supplied) MPEG-TS either:

* **raw** (`R2H-Upstream-Payload: mp2t-direct`): each datagram is 7 x 188 bytes of
  bare TS — the "裸 UDP TS" case the engine auto-detects via `(b0 & 0xC0) != 0x80`
  and forwards untouched (T-05).
* **RTP-wrapped** (`mp2t-rtp`): each datagram is a 12-byte RTP v2 header
  (PT 33 = MP2T) followed by 7 x 188 bytes of TS, sequence numbers incrementing —
  the "TS-over-RTP" case the engine strips (T-05).

Both cases go to a multicast group (IGMP join on the receiving side) or to a
plain unicast address (`udp://` source work, T-03).

Examples
--------
  # multicast, RTP wrapped, 8 Mbps, default interface
  python3 send_udp.py --group 239.1.1.1 --port 5140 --rtp --mbps 8 --loop

  # multicast, bare TS on a specific IPTV interface
  python3 send_udp.py --group 239.1.1.1 --port 5140 --iface-addr 10.0.0.2 --loop

  # unicast bare TS (for /udp/ or udp:// source tests)
  python3 send_udp.py --host 127.0.0.1 --port 5000
"""

from __future__ import annotations

import argparse
import os
import socket
import struct
import sys
import time

TS_PACKET_SIZE = 188
DATAGRAM_TS_PACKETS = 7  # 7 x 188 = 1316 B, fits a 1500-byte MTU with RTP
RTP_HEADER_SIZE = 12
RTP_PAYLOAD_TYPE_MP2T = 33


def build_source(path: str | None) -> bytes:
    if path:
        with open(path, "rb") as fh:
            return fh.read()
    # Import the sibling generator (same directory), on any platform.
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import gen_ts  # type: ignore

    return gen_ts.generate(seconds=2.0, fps=25, gop=25, frame_bytes=2000, pad_nulls=0)


def rtp_packet(seq: int, timestamp: int, marker: bool, payload: bytes) -> bytes:
    header = struct.pack(
        "!BBHII",
        0x80,  # V=2, P=0, X=0, CC=0
        (0x80 if marker else 0x00) | RTP_PAYLOAD_TYPE_MP2T,
        seq & 0xFFFF,
        timestamp & 0xFFFFFFFF,
        0x12345678,  # arbitrary SSRC
    )
    return header + payload


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="UDP/multicast TS sender (e2e harness)")
    dst = ap.add_mutually_exclusive_group(required=True)
    dst.add_argument("--group", help="multicast group address")
    dst.add_argument("--host", help="unicast destination address")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--ts", help="input .ts file (default: generate on the fly)")
    ap.add_argument("--rtp", action="store_true", help="wrap TS in RTP v2 (PT 33)")
    ap.add_argument("--iface-addr", help="local interface address (multicast egress / bind)")
    ap.add_argument("--ttl", type=int, default=8)
    ap.add_argument("--mbps", type=float, default=8.0, help="target send rate")
    ap.add_argument("--loop", action="store_true", help="repeat forever")
    ap.add_argument("--once", action="store_true", help="send the buffer once and exit")
    args = ap.parse_args(argv)

    data = build_source(args.ts)
    if len(data) < TS_PACKET_SIZE:
        print("source stream too short", file=sys.stderr)
        return 2

    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, args.ttl)
    if args.iface_addr:
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(args.iface_addr))
        sock.bind((args.iface_addr, 0))
    dest = (args.group or args.host, args.port)

    chunk = DATAGRAM_TS_PACKETS * TS_PACKET_SIZE
    payloads = [data[i : i + chunk] for i in range(0, len(data), chunk)]
    bytes_per_pass = sum(len(p) + (RTP_HEADER_SIZE if args.rtp else 0) for p in payloads)
    passes = 1 if args.once else 0
    print(
        f"sending {len(payloads)} datagrams/pass, {bytes_per_pass} B/pass to {dest[0]}:{dest[1]} "
        f"({'RTP/PT33' if args.rtp else 'raw TS'}) at ~{args.mbps} Mbps",
        file=sys.stderr,
    )

    seq = 0
    ts = 0
    started = time.monotonic()
    sent_bytes = 0
    try:
        while True:
            for idx, payload in enumerate(payloads):
                frame = rtp_packet(seq, ts, marker=(idx == len(payloads) - 1), payload=payload) if args.rtp else payload
                sock.sendto(frame, dest)
                seq = (seq + 1) & 0xFFFF
                sent_bytes += len(frame)
                # Timestamp advances one frame-ish per datagram (90 kHz clock).
                ts = (ts + 3600) & 0xFFFFFFFF
                # Rate limit by wall clock so the engine sees a realistic stream.
                target = sent_bytes * 8.0 / (args.mbps * 1_000_000)
                behind = target - (time.monotonic() - started)
                if behind > 0:
                    time.sleep(min(behind, 0.25))
            passes += 1
            if not args.loop and (args.once or passes >= 1):
                break
    except KeyboardInterrupt:
        print("stopped", file=sys.stderr)
    finally:
        sock.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
