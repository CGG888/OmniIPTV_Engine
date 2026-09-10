#!/usr/bin/env python3
"""Minimal RTSP server for the e2e harness (backlog T-01, regression target T-06).

Implements just enough of RTSP/1.0 to serve one MPEG-TS track over either
transport, so the engine's unicast path can be exercised without an operator:

* `OPTIONS` / `DESCRIBE` (SDP: one `m=video` track, `a=control:trackID=0`)
* `SETUP` with transport negotiation. The three modes matter:
  - `--mode auto` (default): honours what the client asked for. If the client
    asks for UDP (`client_port=`) — which is what the engine does today — this
    server streams **UDP RTP** and nothing arrives on the control TCP socket.
    That is the T-06 failure mode, reproduced locally.
  - `--mode tcp`: only `interleaved=`/TCP is accepted; UDP-only requests get
    `461 Unsupported Transport`.
  - `--mode udp`: only UDP is accepted; TCP/interleaved requests get `461`.
* `PLAY` (streams RTP), `GET_PARAMETER` (keepalive), `TEARDOWN`.

Every request is logged to stderr (`SETUP transport=...`) as harness evidence.

Examples
--------
  python3 fake_rtsp.py --port 8554 --mode auto     # behave like a real server
  python3 fake_rtsp.py --port 8554 --mode tcp      # interleaved-only server
"""

from __future__ import annotations

import argparse
import socket
import sys
import threading
import time

TS_PACKET_SIZE = 188
DATAGRAM_TS_PACKETS = 7

# Reuse the harness helpers (same directory is sys.path[0] when run as a script).
import gen_ts  # type: ignore  # noqa: E402
import send_udp  # type: ignore  # noqa: E402


class Session:
    def __init__(self, session_id: str) -> None:
        self.id = session_id
        self.transport = None  # "tcp" | "udp"
        self.channels = (0, 1)
        self.udp_dest: tuple[str, int] | None = None
        self.udp_sock: socket.socket | None = None
        self.client_host: str | None = None
        self.playing = False
        self.stop = threading.Event()


class RtspHandler:
    """One TCP connection; parsed inline (no regex sprawl, easy to read)."""

    def __init__(self, conn: socket.socket, addr, stream: bytes, mode: str) -> None:
        self.conn = conn
        self.addr = addr
        self.stream = stream
        self.mode = mode
        self.sess = Session("0" * 15 + "1")
        self.lock = threading.Lock()
        self.sender: threading.Thread | None = None

    # -- wire helpers -------------------------------------------------------
    def read_request(self) -> tuple[str, str, dict[str, str]] | None:
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.conn.recv(4096)
            if not chunk:
                return None
            buf += chunk
        head = buf.decode("latin-1")
        lines = head.split("\r\n")
        parts = lines[0].split()
        if len(parts) < 3:
            return None
        method, url = parts[0], parts[1]
        headers: dict[str, str] = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        return method, url, headers

    def send_response(self, cseq: str, extra: str = "", body: str = "", code: str = "200 OK") -> None:
        payload = body.encode()
        msg = f"RTSP/1.0 {code}\r\nCSeq: {cseq}\r\nServer: e2e-fake-rtsp\r\n"
        if extra:
            msg += extra
        if body:
            msg += f"Content-Type: application/sdp\r\nContent-Length: {len(payload)}\r\n"
        msg += "\r\n"
        with self.lock:
            self.conn.sendall(msg.encode() + payload)

    def sdp(self, url: str) -> str:
        return (
            "v=0\r\n"
            f"o=- 0 0 IN IP4 {self.conn.getsockname()[0]}\r\n"
            "s=OmniIPTV e2e\r\n"
            "c=IN IP4 0.0.0.0\r\n"
            "t=0 0\r\n"
            "a=control:*\r\n"
            "a=range:npt=0-3600\r\n"
            f"m=video 0 RTP/AVP 33\r\n"
            f"a=rtpmap:33 MP2T/90000\r\n"
            f"a=control:{url.rstrip('/')}/trackID=0\r\n"
        )

    # -- streaming ----------------------------------------------------------
    def interleaved_write(self, payload: bytes) -> None:
        channel = self.sess.channels[0]
        frame = bytes([0x24, channel]) + len(payload).to_bytes(2, "big") + payload
        with self.lock:
            self.conn.sendall(frame)

    def stream_loop(self) -> None:
        data = self.stream
        chunk = DATAGRAM_TS_PACKETS * TS_PACKET_SIZE
        payloads = [data[i : i + chunk] for i in range(0, len(data), chunk)]
        seq, ts = 0, 0
        started = time.monotonic()
        sent = 0
        while not self.sess.stop.is_set() and payloads:
            for idx, payload in enumerate(payloads):
                if self.sess.stop.is_set():
                    return
                packet = send_udp.rtp_packet(seq, ts, marker=(idx == len(payloads) - 1), payload=payload)
                seq = (seq + 1) & 0xFFFF
                ts = (ts + 3600) & 0xFFFFFFFF
                sent += len(packet)
                try:
                    if self.sess.transport == "tcp":
                        self.interleaved_write(packet)
                    elif self.sess.udp_dest and self.sess.udp_sock:
                        self.sess.udp_sock.sendto(packet, self.sess.udp_dest)
                except OSError:
                    return
                # ~8 Mbps pacing, so the receiver sees a realistic rate.
                target = sent * 8.0 / 8_000_000
                behind = target - (time.monotonic() - started)
                if behind > 0:
                    time.sleep(min(behind, 0.2))

    # -- request dispatch ---------------------------------------------------
    def handle(self) -> None:
        while True:
            req = self.read_request()
            if req is None:
                return
            method, url, headers = req
            cseq = headers.get("cseq", "1")
            transport_req = headers.get("transport", "")
            print(f"RTSP {method} {url} transport={transport_req!r}", file=sys.stderr, flush=True)

            if method == "OPTIONS":
                self.send_response(
                    cseq,
                    extra="Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n",
                )
            elif method == "DESCRIBE":
                self.send_response(cseq, extra="Content-Base: " + url + "\r\n", body=self.sdp(url))
            elif method == "SETUP":
                self.handle_setup(cseq, transport_req)
            elif method in ("PLAY",):
                self.send_response(
                    cseq,
                    extra=f"Session: {self.sess.id}\r\nRange: npt=0.000-\r\n",
                )
                if self.sender is None:
                    self.sess.playing = True
                    self.sender = threading.Thread(target=self.stream_loop, daemon=True)
                    self.sender.start()
            elif method in ("GET_PARAMETER", "SET_PARAMETER"):
                self.send_response(cseq, extra=f"Session: {self.sess.id}\r\n")
            elif method == "TEARDOWN":
                self.send_response(cseq, extra=f"Session: {self.sess.id}\r\n")
                self.sess.stop.set()
                return
            else:
                self.send_response(cseq, code="405 Method Not Allowed")

    def handle_setup(self, cseq: str, transport_req: str) -> None:
        wants_tcp = "TCP" in transport_req.upper() or "interleaved" in transport_req.lower()
        wants_udp = "client_port" in transport_req.lower()

        if self.mode == "tcp" and not wants_tcp:
            print("  -> 461 (server is interleaved-only)", file=sys.stderr, flush=True)
            self.send_response(cseq, code="461 Unsupported Transport")
            return
        if self.mode == "udp" and not wants_udp:
            print("  -> 461 (server is UDP-only)", file=sys.stderr, flush=True)
            self.send_response(cseq, code="461 Unsupported Transport")
            return

        use_tcp = wants_tcp if self.mode == "auto" else self.mode == "tcp"
        if use_tcp:
            channels = (0, 1)
            low = transport_req.lower()
            if "interleaved=" in low:
                spec = low.split("interleaved=", 1)[1].split(";")[0]
                try:
                    a, _, b = spec.partition("-")
                    channels = (int(a), int(b))
                except ValueError:
                    channels = (0, 1)
            self.sess.transport = "tcp"
            self.sess.channels = channels
            self.send_response(
                cseq,
                extra=(
                    f"Session: {self.sess.id}\r\n"
                    f"Transport: RTP/AVP/TCP;unicast;interleaved={channels[0]}-{channels[1]}\r\n"
                ),
            )
            print(f"  -> 200 interleaved={channels[0]}-{channels[1]}", file=sys.stderr, flush=True)
            return

        # UDP transport.
        low = transport_req.lower()
        client_port = 5000
        if "client_port=" in low:
            spec = low.split("client_port=", 1)[1].split(";")[0]
            try:
                client_port = int(spec.split("-")[0])
            except ValueError:
                client_port = 5000
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind((self.conn.getsockname()[0], 0))
        self.sess.udp_sock = sock
        self.sess.udp_dest = (self.addr[0], client_port)
        self.sess.transport = "udp"
        server_port = sock.getsockname()[1]
        self.send_response(
            cseq,
            extra=(
                f"Session: {self.sess.id}\r\n"
                f"Transport: RTP/AVP;unicast;client_port={client_port}-{client_port + 1};"
                f"server_port={server_port}-{server_port + 1};source={self.conn.getsockname()[0]}\r\n"
            ),
        )
        print(f"  -> 200 UDP client_port={client_port} server_port={server_port}", file=sys.stderr, flush=True)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Minimal RTSP server (e2e harness)")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=8554)
    ap.add_argument("--mode", choices=["auto", "tcp", "udp"], default="auto")
    ap.add_argument("--ts", help="input .ts file (default: generate on the fly)")
    ap.add_argument("--seconds", type=float, default=30.0, help="generated stream length")
    args = ap.parse_args(argv)

    if args.ts:
        with open(args.ts, "rb") as fh:
            stream = fh.read()
    else:
        stream = gen_ts.generate(seconds=args.seconds, fps=25, gop=25, frame_bytes=2000, pad_nulls=0)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((args.host, args.port))
    srv.listen(8)
    print(
        f"fake RTSP listening on {args.host}:{args.port} (mode={args.mode}, "
        f"{len(stream) // TS_PACKET_SIZE} TS packets ready)",
        file=sys.stderr,
        flush=True,
    )
    try:
        while True:
            conn, addr = srv.accept()
            handler = RtspHandler(conn, addr, stream, args.mode)
            threading.Thread(target=_serve, args=(handler,), daemon=True).start()
    except KeyboardInterrupt:
        print("stopped", file=sys.stderr)
    finally:
        srv.close()
    return 0


def _serve(handler: RtspHandler) -> None:
    try:
        handler.handle()
    except OSError:
        pass
    finally:
        handler.sess.stop.set()
        if handler.sess.udp_sock is not None:
            handler.sess.udp_sock.close()
        try:
            handler.conn.close()
        except OSError:
            pass


if __name__ == "__main__":
    raise SystemExit(main())
