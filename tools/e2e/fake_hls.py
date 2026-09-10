#!/usr/bin/env python3
"""Minimal HLS origin for the e2e harness (backlog T-01, regression target T-07/T-08/T-15).

Serves synthetic MPEG-TS segments plus a master/media playlist, with the
variations the engine's HLS proxy has to survive:

* **relative vs absolute** segment URIs (`--absolute`) — the rewrite rules must
  handle both (T-08).
* **signed URLs** (`--signed`): segment URIs carry `?token=...&expires=...` and
  the origin **rejects any request whose query is missing or altered** (403) —
  this is the regression guard for "只动 path 前缀、绝不增删 query" (T-08).
* **live rolling window** (`--live`): the media playlist advances every
  `--target-duration` seconds, to exercise manifest polling (T-15).
* **catch-up echo** (`--catchup`): any `playseek=`/`starttime=`/`tvdr=` query
  received on the playlist is echoed verbatim into the segment URIs, so a test
  can prove the engine passed the client's time parameters through unchanged
  (T-09) instead of dropping them.

Request log goes to stderr — that is the harness evidence.

Examples
--------
  python3 fake_hls.py --port 8080 --absolute --signed
  python3 fake_hls.py --port 8080 --live --window 4
  python3 fake_hls.py --port 8080 --catchup      # then request /media.m3u8?playseek=...
"""

from __future__ import annotations

import argparse
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

import gen_ts  # type: ignore  # noqa: E402

TS_PACKET_SIZE = 188
SEEK_PARAMS = ("playseek", "tvdr", "starttime", "endtime", "seek")


class Origin:
    """State shared by all request handlers."""

    def __init__(self, args) -> None:
        self.args = args
        self.segment_count = args.segments
        self.segment_bytes = args.segment_packets * TS_PACKET_SIZE
        base = gen_ts.generate(
            seconds=args.segment_count * 2.0,
            fps=25,
            gop=25,
            frame_bytes=2000,
            pad_nulls=0,
        )
        per_segment = max(1, len(base) // args.segment_count)
        self.segments: list[bytes] = [
            base[i * per_segment : (i + 1) * per_segment] for i in range(args.segment_count)
        ]
        self.started = time.monotonic()

    def window(self) -> list[int]:
        """Segment indices currently advertised (rolling window when --live)."""
        if not self.args.live:
            return list(range(self.segment_count))
        advance = int((time.monotonic() - self.started) / max(1, self.args.target_duration))
        end = min(self.segment_count, 1 + advance)
        start = max(0, end - self.args.window)
        return list(range(start, end))

    def token_ok(self, query: dict[str, list[str]]) -> bool:
        if not self.args.signed:
            return True
        got = (query.get("token") or [""])[0]
        return got == self.args.token

    def seg_query(self, extra: dict[str, str]) -> str:
        parts = dict(extra)
        if self.args.signed:
            parts["token"] = self.args.token
            parts["expires"] = str(int(time.time()) + 3600)
        if not parts:
            return ""
        return "?" + "&".join(f"{k}={v}" for k, v in parts.items())


class Handler(BaseHTTPRequestHandler):
    origin: Origin
    server_version = "e2e-fake-hls"

    def log_message(self, fmt, *args):  # noqa: D102 - quieter default logging
        pass

    def do_GET(self):  # noqa: N802 - http.server API
        parsed = urlparse(self.path)
        query = parse_qs(parsed.query)
        o = self.origin
        print(f"HLS GET {self.path}", file=sys.stderr, flush=True)

        if parsed.path in ("/master.m3u8", "/master"):
            self._send_master(o, query)
        elif parsed.path in ("/media.m3u8", "/media"):
            self._send_media(o, query)
        elif parsed.path.startswith("/seg") and parsed.path.endswith(".ts"):
            self._send_segment(o, parsed.path, query)
        else:
            self.send_error(404, "not found")

    # -- playlists ----------------------------------------------------------
    def _uri(self, path: str, query: str) -> str:
        if self.origin.args.absolute:
            host = self.headers.get("Host") or f"{self.server.server_address[0]}:{self.server.server_address[1]}"
            return f"http://{host}{path}{query}"
        return f"{path.lstrip('/')}{query}"

    def _send_master(self, o: Origin, query) -> None:
        body = (
            "#EXTM3U\n"
            "#EXT-X-VERSION:3\n"
            "#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080\n"
            + self._uri("/media.m3u8", o.seg_query({})) + "\n"
        )
        self._send_text(body, "application/vnd.apple.mpegurl")

    def _send_media(self, o: Origin, query) -> None:
        # Catch-up: echo the client's time parameters into the segment URIs.
        extra: dict[str, str] = {}
        echoed = None
        if o.args.catchup:
            for key in SEEK_PARAMS:
                if key in query:
                    echoed = f"{key}={(query[key] or [''])[0]}"
                    extra[key] = (query[key] or [""])[0]
                    break

        lines = ["#EXTM3U", "#EXT-X-VERSION:3", f"#EXT-X-TARGETDURATION:{o.args.target_duration}"]
        if echoed:
            lines.append(f"#EXT-X-OMNI-ECHO:{echoed}")
        for idx in o.window():
            lines.append("#EXTINF:2.000,")
            lines.append(self._uri(f"/seg{idx}.ts", o.seg_query(extra)))
        if not o.args.live:
            lines.append("#EXT-X-ENDLIST")
        self._send_text("\n".join(lines) + "\n", "application/vnd.apple.mpegurl")

    def _send_segment(self, o: Origin, path: str, query) -> None:
        if not o.token_ok(query):
            print("  -> 403 (signed URL missing/altered token)", file=sys.stderr, flush=True)
            self.send_error(403, "bad or missing token")
            return
        try:
            idx = int(path[len("/seg") : -len(".ts")])
        except ValueError:
            self.send_error(404, "bad segment index")
            return
        if not 0 <= idx < len(o.segments):
            self.send_error(404, "segment out of range")
            return
        data = o.segments[idx]
        self.send_response(200)
        self.send_header("Content-Type", "video/mp2t")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _send_text(self, body: str, ctype: str) -> None:
        raw = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Minimal HLS origin (e2e harness)")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=8080)
    ap.add_argument("--segments", type=int, default=6)
    ap.add_argument("--segment-packets", type=int, default=700)
    ap.add_argument("--target-duration", type=int, default=2)
    ap.add_argument("--absolute", action="store_true", help="emit absolute http:// segment URIs")
    ap.add_argument("--signed", action="store_true", help="require ?token= on segment requests")
    ap.add_argument("--token", default="e2e-token")
    ap.add_argument("--live", action="store_true", help="rolling window instead of VOD list")
    ap.add_argument("--window", type=int, default=4)
    ap.add_argument("--catchup", action="store_true", help="echo seek parameters into segment URIs")
    args = ap.parse_args(argv)

    Handler.origin = Origin(args)
    srv = ThreadingHTTPServer((args.host, args.port), Handler)
    print(
        f"fake HLS listening on {args.host}:{args.port} "
        f"({'absolute' if args.absolute else 'relative'} URIs, "
        f"{'signed' if args.signed else 'unsigned'}, "
        f"{'live' if args.live else 'vod'}"
        f"{', catchup-echo' if args.catchup else ''})",
        file=sys.stderr,
        flush=True,
    )
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        print("stopped", file=sys.stderr)
    finally:
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
