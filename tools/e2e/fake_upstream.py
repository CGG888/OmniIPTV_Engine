#!/usr/bin/env python3
"""极简上游：给引擎当单播/回看的上游 HTTP 服务（播放列表 + 分片）。"""
import http.server
import socketserver
import sys

PLAYLIST = (
    b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:7\n"
    b"#EXTINF:7.0,\n1/1000/seg1.ts\n#EXTINF:7.0,\n1/1000/seg2.ts\n#EXT-X-ENDLIST\n"
)
SEGMENT = bytes([0x47]) * (188 * 40)


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802
        if ".m3u8" in self.path:
            body = PLAYLIST
            ctype = "application/vnd.apple.mpegurl"
        elif ".ts" in self.path:
            body = SEGMENT
            ctype = "video/MP2T"
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):  # silence
        pass


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 19090
    socketserver.TCPServer.allow_reuse_address = True
    with socketserver.TCPServer(("127.0.0.1", port), Handler) as httpd:
        httpd.serve_forever()
