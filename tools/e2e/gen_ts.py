#!/usr/bin/env python3
"""Synthetic MPEG-TS generator for the OmniIPTV Engine e2e harness (backlog T-01).

Emits a single-program transport stream (PAT + PMT + one H.264 video PID) whose
payload carries recognisable byte patterns, so the engine under test can
exercise the paths the v10 backlog touches:

* TS sync-byte (0x47) alignment probing / "first datagram freezes mode"   -> T-05
* per-PID continuity counters (QoE degradation work)                     -> T-22
* IDR boundaries (00 00 00 01 65)                                        -> FCC-L1 ring
* PCR in the adaptation field (player timing, ring/burst ordering)       -> T-21

Stdlib only, no third-party muxer. Linux is the target for the engine, but this
generator runs anywhere Python 3 does.

Examples
--------
  python3 gen_ts.py --out /tmp/test.ts --seconds 10
  python3 gen_ts.py --stdout --gop 12 | ffprobe -
"""

from __future__ import annotations

import argparse
import sys

TS_PACKET_SIZE = 188
SYNC_BYTE = 0x47
PAT_PID = 0x0000
PMT_PID = 0x0100
VIDEO_PID = 0x0101
NULL_PID = 0x1FFF
PROGRAM_NUMBER = 1
STREAM_TYPE_H264 = 0x1B
PCR_PID = VIDEO_PID


def crc32_mpeg(data: bytes) -> int:
    """MPEG-2 / DVB CRC32 (poly 0x04C11DB7, init 0xFFFFFFFF, no final xor)."""
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte << 24
        for _ in range(8):
            crc = ((crc << 1) ^ 0x04C11DB7) & 0xFFFFFFFF if crc & 0x80000000 else (crc << 1) & 0xFFFFFFFF
    return crc


def psi_section(table_id: int, table_id_ext: int, body: bytes) -> bytes:
    """Wrap `body` into a PSI section with a valid CRC32."""
    length = len(body) + 4  # section_length counts everything after itself
    header = bytes(
        [
            table_id,
            0xB0 | ((length >> 8) & 0x0F),  # section_syntax_indicator=1, reserved, len hi
            length & 0xFF,
            (table_id_ext >> 8) & 0xFF,
            table_id_ext & 0xFF,
            0xC1,  # reserved(2) + version(5)=0 + current_next(1)=1
            0x00,  # section_number
            0x00,  # last_section_number
        ]
    )
    section = header + body
    return section + crc32_mpeg(section).to_bytes(4, "big")


def build_pat() -> bytes:
    body = (PROGRAM_NUMBER << 8).to_bytes(2, "big") + bytes(
        [0xE0 | ((PMT_PID >> 8) & 0x1F), PMT_PID & 0xFF]
    )
    return psi_section(0x00, 0x0001, body)


def build_pmt() -> bytes:
    body = bytes([0xE0 | ((PCR_PID >> 8) & 0x1F), PCR_PID & 0xFF, 0xF0, 0x00])
    body += bytes(
        [
            STREAM_TYPE_H264,
            0xE0 | ((VIDEO_PID >> 8) & 0x1F),
            VIDEO_PID & 0xFF,
            0xF0,
            0x00,
        ]
    )
    return psi_section(0x02, PROGRAM_NUMBER, body)


def encode_pts(pts: int, prefix: int = 0x2) -> bytes:
    """5-byte PTS/DTS field (prefix 0x2 = PTS only, 0x3 = PTS, 0x1 = DTS)."""
    pts &= 0x1FFFFFFFF
    return bytes(
        [
            (prefix << 4) | (((pts >> 30) & 0x07) << 1) | 0x01,
            (pts >> 22) & 0xFF,
            (((pts >> 15) & 0x7F) << 1) | 0x01,
            (pts >> 7) & 0xFF,
            ((pts & 0x7F) << 1) | 0x01,
        ]
    )


def encode_pcr(pcr_base: int) -> bytes:
    """6-byte PCR field (33-bit base, 9-bit extension = 0)."""
    pcr_base &= 0x1FFFFFFFF
    return bytes(
        [
            (pcr_base >> 25) & 0xFF,
            (pcr_base >> 17) & 0xFF,
            (pcr_base >> 9) & 0xFF,
            (pcr_base >> 1) & 0xFF,
            ((pcr_base & 0x01) << 7) | 0x7E,
            0x00,
        ]
    )


def frame_payload(is_idr: bool, size: int) -> bytes:
    """Fake H.264 access unit: start code + NAL header + deterministic filler.

    NAL 0x65 = IDR slice, 0x41 = non-IDR slice — the same bytes the engine's
    FCC ring parser looks for to find a safe (decodable) restart point.
    """
    nal = 0x65 if is_idr else 0x41
    filler = bytes(((i * 7 + 11) & 0xFF) for i in range(max(0, size - 5)))
    return b"\x00\x00\x00\x01" + bytes([nal]) + filler


class Muxer:
    def __init__(self, frame_bytes: int) -> None:
        self.frame_bytes = frame_bytes
        self.cc: dict[int, int] = {}

    # -- TS packet emitters -------------------------------------------------
    def _next_cc(self, pid: int) -> int:
        cc = self.cc.get(pid, 0)
        self.cc[pid] = (cc + 1) & 0x0F
        return cc

    def ts_packet(self, pid: int, payload: bytes, pusi: bool, pcr: int | None = None) -> bytes:
        """One 188-byte TS packet; payload is padded/truncated to fit."""
        cc = self._next_cc(pid)
        header = bytes(
            [
                SYNC_BYTE,
                ((0x40 if pusi else 0x00) | ((pid >> 8) & 0x1F)),
                pid & 0xFF,
            ]
        )
        if pcr is None:
            body = payload[:184].ljust(184, b"\xFF")
            return header + bytes([0x10 | cc]) + body
        # Adaptation field carries the PCR: 1 length byte + 1 flags + 6 PCR.
        adapt = bytes([0x07, 0x10]) + encode_pcr(pcr)
        room = 184 - len(adapt)
        body = payload[:room].ljust(room, b"\xFF")
        return header + bytes([0x30 | cc]) + adapt + body

    def null_packets(self, count: int) -> bytes:
        out = bytearray()
        for _ in range(max(0, count)):
            cc = self._next_cc(NULL_PID)
            out += bytes([SYNC_BYTE, 0x1F, 0xFF, 0x10 | cc]) + b"\xFF" * 184
        return bytes(out)

    def psi_packets(self) -> bytes:
        out = bytearray()
        for section, pid in ((build_pat(), PAT_PID), (build_pmt(), PMT_PID)):
            payload = b"\x00" + section  # pointer_field
            first, rest = payload[:184], payload[184:]
            out += self.ts_packet(pid, first, pusi=True)
            while rest:
                chunk, rest = rest[:184], rest[184:]
                out += self.ts_packet(pid, chunk, pusi=False)
        return bytes(out)

    def frame(self, pts: int, is_idr: bool, pad_nulls: int = 0) -> bytes:
        """One synthetic video frame: PES header + payload, TS packetised."""
        payload = frame_payload(is_idr, self.frame_bytes)
        pes_header = (
            b"\x00\x00\x01\xE0"
            + (0).to_bytes(2, "big")  # PES_packet_length 0 (unbounded, video)
            + bytes([0x80, 0x80, 0x05])  # marker + PTS present, header_data_length
            + encode_pts(pts)
        )
        data = pes_header + payload

        out = bytearray()
        first, rest = data[:176], data[176:]
        out += self.ts_packet(VIDEO_PID, first, pusi=True, pcr=pts)
        while rest:
            chunk, rest = rest[:184], rest[184:]
            out += self.ts_packet(VIDEO_PID, chunk, pusi=False)
        out += self.null_packets(pad_nulls)
        return bytes(out)


def generate(seconds: float, fps: int, gop: int, frame_bytes: int, pad_nulls: int):
    mux = Muxer(frame_bytes)
    total_frames = max(1, int(seconds * fps))
    out = bytearray()
    out += mux.psi_packets()
    for i in range(total_frames):
        if i and i % fps == 0:
            out += mux.psi_packets()
        pts = (i * 90000) // fps
        out += mux.frame(pts, is_idr=(i % gop == 0), pad_nulls=pad_nulls)
    return bytes(out)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Synthetic MPEG-TS generator (e2e harness)")
    ap.add_argument("--out", help="output .ts path (default: stdout with --stdout)")
    ap.add_argument("--stdout", action="store_true", help="write the stream to stdout")
    ap.add_argument("--seconds", type=float, default=10.0)
    ap.add_argument("--fps", type=int, default=25)
    ap.add_argument("--gop", type=int, default=25, help="IDR interval in frames")
    ap.add_argument("--frame-bytes", type=int, default=2000, help="payload bytes per frame")
    ap.add_argument("--pad-nulls", type=int, default=0, help="null packets per frame")
    args = ap.parse_args(argv)

    data = generate(args.seconds, args.fps, args.gop, args.frame_bytes, args.pad_nulls)
    if args.stdout or not args.out:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
    else:
        with open(args.out, "wb") as fh:
            fh.write(data)
        print(f"wrote {len(data)} bytes ({len(data) // TS_PACKET_SIZE} TS packets) to {args.out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
