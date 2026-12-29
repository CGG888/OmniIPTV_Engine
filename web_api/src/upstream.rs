//! Unicast upstream plumbing for the engine's proxy routes (v10 backlog
//! T-06…T-09).
//!
//! Three pieces, deliberately small and testable:
//!
//! * [`HttpOrigin`] — a buffer-owning HTTP client used by `/http/*`. It treats
//!   the upstream response *semantically*: the real status line and headers are
//!   parsed (and re-emitted), so a `404`, a `302` or an
//!   `application/vnd.apple.mpegurl` body reaches the player as such instead of
//!   being flattened to `200 video/mp2t`. `Transfer-Encoding: chunked` bodies
//!   are passed through untouched, or decoded with [`decode_chunked`] when the
//!   body has to be rewritten.
//! * [`RtspClient`] — a minimal RTSP/1.0 client for `/rtsp/*`: request/reply
//!   round-trips that tolerate interleaved binary frames, `SETUP` with
//!   `interleaved=` (the only transport this relay can carry today) and frame
//!   extraction via [`parse_interleaved`].
//! * [`rewrite_manifest`] — the HLS playlist rewriter.
//!
//! Design note on manifest rewriting: the engine's proxy path mirrors the
//! upstream path exactly (`/http/<host:port>/<path>`), so **relative** URIs in
//! a playlist keep working untouched. Only absolute (`http(s)://…`) and
//! root-relative (`/…`) URIs need a rewrite — and the query string is never
//! touched, so signed URLs stay valid.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Upper bound for a buffered upstream body (manifests are tiny; this only
/// exists so a misdetected stream cannot balloon memory).
pub const MAX_BUFFERED_BODY: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// One parsed HTTP response head plus whatever body bytes were read with it.
#[derive(Debug, Default, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Body bytes that arrived together with the header block.
    pub leftover: Vec<u8>,
}

impl HttpReply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_chunked(&self) -> bool {
        self.header("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
    }

    pub fn content_length(&self) -> Option<usize> {
        self.header("content-length")
            .and_then(|v| v.trim().parse().ok())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }
}

/// Fallback `User-Agent` for upstream requests when neither the player nor the
/// `[network] upstream_user_agent` override supplies one.
pub const DEFAULT_USER_AGENT: &str = "OmniIPTV-Engine/1.0";

/// Canonical `host:port` authority used on **both** sides of a source match:
/// the proxy request (after defaulting the port) and the channel library's
/// source URL. Lower-case host, userinfo stripped, default port applied,
/// IPv6 literals kept bracketed.
///
/// Why this matters: the matching code used to normalize the library URL
/// (`http://host/path` -> `host:80`) but not the proxy request's authority
/// (`host`), so an HTTP unicast source written without an explicit `:80` could
/// not be recognised at connection time: the session was never bound to the
/// channel and every health result was dropped.
pub fn normalize_authority(raw: &str, default_port: u16) -> String {
    let raw = raw.trim();
    // Drop userinfo (`user:pass@host`) — never part of the identity.
    let raw = raw.rsplit('@').next().unwrap_or(raw);
    if raw.starts_with('[') {
        if let Some(end) = raw.find(']') {
            let host = raw[..=end].to_ascii_lowercase();
            let port = raw[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.trim().parse::<u16>().ok())
                .unwrap_or(default_port);
            return format!("{host}:{port}");
        }
    }
    if let Some((host, port)) = raw.rsplit_once(':') {
        if !host.is_empty()
            && !port.is_empty()
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u16>().is_ok()
        {
            return format!("{}:{}", host.to_ascii_lowercase(), port);
        }
    }
    format!("{}:{}", raw.to_ascii_lowercase(), default_port)
}

/// Split a source URL into `(scheme, normalized authority, path)` — the single
/// parser shared by proxy matching, diagnostics and quality probing. Returns
/// `None` for URLs without a supported scheme.
pub fn parse_source_url(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "rtsp" => 554,
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let (auth, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, "/"),
    };
    let authority = normalize_authority(auth, default_port);
    let path = path.split('?').next().unwrap_or("/").to_string();
    Some((scheme, authority, path))
}

/// TCP connect with an optional **egress interface** pin.
///
/// `iface` is `[network] unicast_interface`. Without it the kernel picks the
/// egress from the routing table, which is wrong on a multi-homed IPTV
/// gateway: a request to the operator's unicast server leaves through the
/// default route (WAN), and the operator only answers clients inside its own
/// network — so **both** live unicast and catch-up fail (catch-up is the same
/// `/http/*` path with `playseek`/`starttime` in the query).
///
/// Pinning is `SO_BINDTODEVICE` (needs root / `CAP_NET_RAW` — how the engine
/// runs on OpenWrt), falling back to binding the interface's own IPv4 address
/// when that is not permitted. `None` keeps the historical behaviour.
pub async fn connect_tcp(
    host: &str,
    port: u16,
    iface: Option<&str>,
    policy: &crate::upstream_policy::UpstreamPolicy,
) -> io::Result<TcpStream> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no usable address for {host}:{port}"),
        ));
    }
    // Validate every answer before connecting. Connecting to the vetted socket
    // address (never the hostname again) closes the DNS-rebinding window.
    if let Some(blocked) = addrs.iter().find(|addr| !policy.allows_ip(addr.ip())) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "upstream {} is not publicly routable; configure [network] upstream_private_allowlist for trusted LAN sources",
                blocked.ip()
            ),
        ));
    }
    let iface = iface.map(str::trim).filter(|s| !s.is_empty());
    let mut last: Option<io::Error> = None;
    for addr in addrs {
        let result = match iface {
            Some(iface) => connect_bound(addr, iface).await,
            None => TcpStream::connect(addr).await,
        };
        match result {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no usable address for {host}:{port}"),
        )
    }))
}

#[cfg(target_os = "linux")]
async fn connect_bound(addr: std::net::SocketAddr, iface: &str) -> io::Result<TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    // SO_BINDTODEVICE first (root / CAP_NET_RAW), else bind the interface's own
    // IPv4 — the shared implementation also used by the FCC socket.
    omni_core_network::iface::pin_socket(&socket, iface)?;
    socket.set_nonblocking(true)?;
    match socket.connect(&addr.into()) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
        Err(e) => return Err(e),
    }
    let stream = TcpStream::from_std(socket.into())?;
    // A non-blocking connect only *starts* here: wait for it to settle and
    // surface the real error (refused / unreachable / no route) instead of
    // handing back a half-open socket the caller will read EOF from.
    stream.writable().await?;
    if let Some(e) = stream.take_error()? {
        return Err(e);
    }
    Ok(stream)
}

#[cfg(not(target_os = "linux"))]
async fn connect_bound(addr: std::net::SocketAddr, _iface: &str) -> io::Result<TcpStream> {
    TcpStream::connect(addr).await
}

/// A TCP connection to an HTTP origin plus its read buffer. The buffer is kept
/// between calls so bytes that arrive prematurely are never lost.
pub struct HttpOrigin {
    tcp: TcpStream,
    buf: Vec<u8>,
}

impl HttpOrigin {
    /// `iface` = `[network] unicast_interface` (see [`connect_tcp`]).
    pub async fn connect(
        host: &str,
        port: u16,
        iface: Option<&str>,
        policy: &crate::upstream_policy::UpstreamPolicy,
    ) -> io::Result<Self> {
        let tcp = connect_tcp(host, port, iface, policy).await?;
        tcp.set_nodelay(true).ok();
        Ok(Self {
            tcp,
            buf: Vec::with_capacity(16 * 1024),
        })
    }

    /// Send one request. `path_query` must include the query string verbatim
    /// (signed URLs depend on it).
    ///
    /// `headers` carries every header the caller wants on the wire — the caller
    /// resolves the player's own headers plus the `[network]` overrides (see
    /// `upstream_forward_headers` in `handlers`). Only `Host` and
    /// `Connection: close` are added here.
    pub async fn request(
        &mut self,
        method: &str,
        path_query: &str,
        host_header: &str,
        headers: &[(String, String)],
    ) -> io::Result<HttpReply> {
        let mut req = format!("{method} {path_query} HTTP/1.1\r\nHost: {host_header}\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("Connection: close\r\n\r\n");
        self.tcp.write_all(req.as_bytes()).await?;
        self.read_head().await
    }

    /// Read until the end of the header block, then split off whatever body
    /// bytes came with it.
    async fn read_head(&mut self) -> io::Result<HttpReply> {
        loop {
            // Some operator origins send leading blank lines before the status
            // line; they are not part of any response and used to make the
            // parser reject the whole connection ("malformed HTTP status
            // line"). Skip them before looking for the header block.
            loop {
                if self.buf.starts_with(b"\r\n") {
                    self.buf.drain(..2);
                } else if self.buf.starts_with(b"\n") {
                    self.buf.drain(..1);
                } else {
                    break;
                }
            }
            // Reuse bytes left over from an earlier call first.
            if let Some(pos) = find_subslice(&self.buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..pos]).to_string();
                let leftover = self.buf[pos + 4..].to_vec();
                self.buf.clear();
                let (status, headers) = parse_http_head(&head).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP status line")
                })?;
                // Interim responses (100 Continue, 102, 103) precede the real
                // one: drop them and keep reading the same connection.
                if (100..200).contains(&status) {
                    self.buf = leftover;
                    continue;
                }
                return Ok(HttpReply {
                    status,
                    headers,
                    leftover,
                });
            }
            if self.buf.len() > 64 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "upstream HTTP header block too large",
                ));
            }
            let mut chunk = [0u8; 8192];
            let n = self.tcp.read(&mut chunk).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "upstream closed before sending a complete HTTP header",
                ));
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Read the whole body up to EOF (the request always asks for
    /// `Connection: close`), honouring a `Content-Length` when present.
    pub async fn read_body(&mut self, head: &HttpReply) -> io::Result<Vec<u8>> {
        let mut body = head.leftover.clone();
        if let Some(len) = head.content_length() {
            while body.len() < len {
                let mut chunk = [0u8; 16 * 1024];
                let n = self.tcp.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
                if body.len() > MAX_BUFFERED_BODY {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "upstream body too large to buffer",
                    ));
                }
            }
            body.truncate(len);
            return Ok(body);
        }
        loop {
            let mut chunk = [0u8; 16 * 1024];
            let n = self.tcp.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > MAX_BUFFERED_BODY {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "upstream body too large to buffer",
                ));
            }
        }
        Ok(body)
    }

    /// Split the connection into (socket, already-read bytes) for streaming.
    pub fn into_parts(self, head: &HttpReply) -> (TcpStream, Vec<u8>) {
        (self.tcp, head.leftover.clone())
    }
}

/// Parse `HTTP/1.x <status> <reason>` plus headers.
pub fn parse_http_head(head: &str) -> Option<(u16, Vec<(String, String)>)> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let mut parts = status_line.split_whitespace();
    let _version = parts.next()?;
    let status: u16 = parts.next()?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Some((status, headers))
}

/// Decode an HTTP chunked body (`Transfer-Encoding: chunked`).
///
/// Used only on the manifest rewrite path; media is passed through untouched.
pub fn decode_chunked(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0usize;
    loop {
        // Chunk size line.
        let line_end = find_subslice(&data[pos..], b"\r\n")
            .ok_or_else(|| "truncated chunk size line".to_string())?;
        let size_line = String::from_utf8_lossy(&data[pos..pos + line_end]).to_string();
        let size_token = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_token, 16)
            .map_err(|_| format!("bad chunk size {:?}", size_token))?;
        pos += line_end + 2;
        if size == 0 {
            return Ok(out); // trailers (if any) are ignored
        }
        if pos + size > data.len() {
            return Err("truncated chunk body".to_string());
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size;
        // Skip the CRLF after the chunk data.
        if data.len() >= pos + 2 && &data[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// RTSP
// ---------------------------------------------------------------------------

/// One RTSP reply (or server-initiated request) plus any interleaved bytes that
/// were already in the buffer.
#[derive(Debug, Default, Clone)]
pub struct RtspMessage {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Binary bytes read past this message (media arriving early).
    pub leftover: Vec<u8>,
}

impl RtspMessage {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Parse `Transport:` into the interleaved channels the server agreed to.
/// `None` = the server chose plain UDP (unsupported by this relay today).
pub fn interleaved_channels(transport: &str) -> Option<(u8, u8)> {
    let lower = transport.to_ascii_lowercase();
    if !lower.contains("tcp") {
        return None;
    }
    let spec = lower
        .split("interleaved=")
        .nth(1)?
        .split(';')
        .next()?
        .trim();
    let (a, b) = spec.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// Split one `$`-framed interleaved packet: `(channel, payload_len, total_len)`.
/// `None` when the buffer does not hold a complete frame yet.
pub fn parse_interleaved(buf: &[u8]) -> Option<(u8, usize, usize)> {
    if buf.len() < 4 || buf[0] != 0x24 {
        return None;
    }
    let channel = buf[1];
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if buf.len() < 4 + len {
        return None;
    }
    Some((channel, len, 4 + len))
}

/// One absolute RTSP target (`rtsp://host:port/path?query`).
///
/// Kept as parsed pieces instead of only the URL string because an operator
/// redirect (`3xx` + `Location`, what a carrier's catch-up edge answers a
/// DESCRIBE with) may point at a **different host and port**: following it
/// means reconnecting, not just re-addressing the request line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspTarget {
    pub host: String,
    pub port: u16,
    /// Path plus query, always starting with `/` (RTSP request-line form).
    pub target: String,
}

impl RtspTarget {
    /// `rtsp://host:port/path?query` form used on the request line.
    pub fn url(&self) -> String {
        format!("rtsp://{}:{}{}", self.host, self.port, self.target)
    }
}

/// Parse an absolute `rtsp://` URL. `None` for every other scheme (HTTP URLs
/// and bare relative references are rejected by the `/rtsp/*` caller with an
/// explicit error instead of being guessed at).
pub fn parse_rtsp_url(url: &str) -> Option<RtspTarget> {
    if url.len() < 7 || !url[..7].eq_ignore_ascii_case("rtsp://") {
        return None;
    }
    let rest = &url[7..];
    let (authority, target) = match rest.find(['/', '?']) {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, ""),
    };
    // Drop userinfo (`user:pass@`): the relay never logs in at connect time.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port.parse().ok()?),
        _ => (authority, 554),
    };
    if host.is_empty() {
        return None;
    }
    let target = if target.is_empty() {
        "/".to_string()
    } else if target.starts_with('?') {
        format!("/{target}")
    } else {
        target.to_string()
    };
    Some(RtspTarget {
        host: host.to_string(),
        port,
        target,
    })
}

/// Resolve a `Location` value from an RTSP `3xx` reply against the URL that was
/// requested (`base`).
///
/// Absolute `rtsp://` URLs are followed as-is; root-relative paths keep the
/// current authority (some edges redirect `/a` → `/b`). Anything else (HTTP
/// URL, opaque value) becomes an error string that the route turns into a 502,
/// so the caller can still see why the hop was refused.
pub fn resolve_rtsp_redirect(base: &RtspTarget, location: &str) -> Result<RtspTarget, String> {
    let location = location.trim();
    if location.is_empty() {
        return Err("empty Location header".to_string());
    }
    if let Some(abs) = parse_rtsp_url(location) {
        return Ok(abs);
    }
    if location.starts_with('/') {
        return Ok(RtspTarget {
            host: base.host.clone(),
            port: base.port,
            target: location.to_string(),
        });
    }
    Err(format!(
        "unsupported RTSP redirect target {location:?} (only rtsp:// and root-relative paths are followed)"
    ))
}

/// A minimal RTSP/1.0 client.
pub struct RtspClient {
    tcp: TcpStream,
    buf: Vec<u8>,
    cseq: u32,
    /// `User-Agent` sent on every request. RTSP keeps a fixed engine UA (the
    /// player's own UA is not forwarded) unless `[network] upstream_user_agent`
    /// overrides it.
    user_agent: String,
}

impl RtspClient {
    /// `iface` = `[network] unicast_interface` (see [`connect_tcp`]).
    pub async fn connect(
        host: &str,
        port: u16,
        iface: Option<&str>,
        policy: &crate::upstream_policy::UpstreamPolicy,
    ) -> io::Result<Self> {
        let tcp = connect_tcp(host, port, iface, policy).await?;
        tcp.set_nodelay(true).ok();
        Ok(Self {
            tcp,
            buf: Vec::with_capacity(16 * 1024),
            cseq: 1,
            user_agent: DEFAULT_USER_AGENT.to_string(),
        })
    }

    /// Override the `User-Agent` sent to the RTSP server. Blank values are
    /// ignored (the engine default stays in place).
    pub fn set_user_agent(&mut self, user_agent: &str) {
        let user_agent = user_agent.trim();
        if !user_agent.is_empty() {
            self.user_agent = user_agent.to_string();
        }
    }

    /// Send one request and read its reply. Any interleaved media frames that
    /// arrive before the reply are skipped (they cannot be shown yet) but the
    /// buffer position is preserved.
    pub async fn request(
        &mut self,
        method: &str,
        url: &str,
        session: Option<&str>,
        extra: &[(&str, &str)],
    ) -> io::Result<RtspMessage> {
        self.cseq += 1;
        let mut req = format!("{method} {url} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
        req.push_str(&format!("User-Agent: {}\r\n", self.user_agent));
        if let Some(s) = session {
            req.push_str(&format!("Session: {s}\r\n"));
        }
        for (k, v) in extra {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        self.tcp.write_all(req.as_bytes()).await?;
        self.read_message().await
    }

    async fn read_message(&mut self) -> io::Result<RtspMessage> {
        loop {
            // Drop any complete interleaved frames sitting in the buffer.
            while let Some((_ch, _len, total)) = parse_interleaved(&self.buf) {
                self.buf.drain(..total);
            }
            if let Some(pos) = find_subslice(&self.buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..pos]).to_string();
                self.buf.drain(..pos + 4);
                let mut msg = parse_rtsp_head(&head).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "malformed RTSP status line")
                })?;
                let body_len = msg
                    .header("content-length")
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while self.buf.len() < body_len {
                    let mut chunk = [0u8; 8192];
                    let n = self.tcp.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                msg.body = self.buf.drain(..body_len.min(self.buf.len())).collect();
                msg.leftover = self.buf.clone();
                return Ok(msg);
            }
            if self.buf.len() > 64 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RTSP header block too large",
                ));
            }
            let mut chunk = [0u8; 8192];
            let n = self.tcp.read(&mut chunk).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RTSP connection closed",
                ));
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Split into (socket, buffered bytes) for the streaming stage.
    pub fn into_parts(self) -> (TcpStream, Vec<u8>) {
        (self.tcp, self.buf)
    }
}

/// Parse `RTSP/1.0 <status> <reason>` plus headers.
pub fn parse_rtsp_head(head: &str) -> Option<RtspMessage> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let mut parts = status_line.split_whitespace();
    let first = parts.next()?;
    if !first.starts_with("RTSP/") {
        return None;
    }
    let status: u16 = parts.next()?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Some(RtspMessage {
        status,
        headers,
        body: Vec::new(),
        leftover: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// HLS manifest rewriting
// ---------------------------------------------------------------------------

/// Is this a playlist (by upstream path or content type)?
pub fn is_manifest(path: &str, content_type: Option<&str>) -> bool {
    let path = path.split('?').next().unwrap_or(path).to_ascii_lowercase();
    if path.ends_with(".m3u8") || path.ends_with(".m3u") {
        return true;
    }
    match content_type {
        Some(ct) => {
            let ct = ct.to_ascii_lowercase();
            ct.contains("application/vnd.apple.mpegurl")
                || ct.contains("application/x-mpegurl")
                || ct.contains("audio/x-mpegurl")
                || ct.contains("audio/mpegurl")
        }
        None => false,
    }
}

/// Rewrite a playlist so its URIs come back through this engine's `/http/`
/// proxy. `upstream_host_port` is the authority the playlist was fetched from
/// (`host:port`), used to resolve root-relative URIs.
///
/// Rules (query strings are never modified — signed URLs must stay valid):
/// * `http://…` / `https://…` → `/http/<authority><path?query>`
/// * `/…` (root-relative)      → `/http/<upstream_host_port>/…`
/// * anything else (relative)  → unchanged: the engine path mirrors upstream,
///   so the player resolves it to the same proxy route.
/// How manifest / redirect URIs must be rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteBase {
    /// Legacy `/http/<upstream authority>/<tail>` mapping (unchanged).
    Legacy { authority: String },
    /// Symbolic playback mapping: every child URI is rewritten to
    /// `/play/<channel>/<source>/<subpath>` (with the optional replay marker
    /// `__r=1` so HLS segment requests keep resolving the replay base even
    /// when their playlist's URL differs from the live source URL).
    Keyed {
        /// `/play/<channelKey>/<sourceKey>` (no trailing slash).
        prefix: String,
        /// Effective upstream authority (`host:port`) of the playlist; absolute
        /// URIs pointing elsewhere are cross-authority (legacy fallback until
        /// the signed-authority mapping lands).
        authority: String,
        /// Directory of the effective playlist path (no trailing slash), e.g.
        /// `/PLTV/88888888/224/3221229774`.
        base_dir: String,
        /// Upstream path of the playlist being rewritten (relative URIs resolve
        /// against its directory).
        playlist_path: String,
        /// This playlist was fetched from the replay base: mark child URIs.
        replay: bool,
    },
}

impl RewriteBase {
    fn legacy_authority(&self) -> Option<&str> {
        match self {
            RewriteBase::Legacy { authority } => Some(authority),
            _ => None,
        }
    }
}

pub fn rewrite_manifest(text: &str, upstream_host_port: &str) -> String {
    rewrite_manifest_with_base(
        text,
        &RewriteBase::Legacy {
            authority: upstream_host_port.to_string(),
        },
    )
}

/// Context-aware variant of [`rewrite_manifest`] used by the keyed handler.
pub fn rewrite_manifest_with_base(text: &str, base: &RewriteBase) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(b) => (b.strip_suffix('\r').unwrap_or(b), "\n"),
            None => (line, ""),
        };
        let trimmed = body.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            // Tags may still carry URIs in attributes (`#EXT-X-KEY:URI="…"`).
            if trimmed.starts_with("#EXT-X-KEY")
                || trimmed.starts_with("#EXT-X-MEDIA")
                || trimmed.starts_with("#EXT-X-MAP")
                || trimmed.starts_with("#EXT-X-PART")
                || trimmed.starts_with("#EXT-X-PRELOAD-HINT")
            {
                out.push_str(&rewrite_uri_attributes_with_base(body, base));
            } else {
                out.push_str(body);
            }
            out.push_str(newline);
            continue;
        }
        out.push_str(&rewrite_uri_with_base(trimmed, base));
        out.push_str(newline);
    }
    out
}

fn rewrite_uri_attributes_with_base(line: &str, base: &RewriteBase) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut rest = line;
    while let Some(idx) = rest.find("URI=\"") {
        let (before, after) = rest.split_at(idx + 5);
        out.push_str(before);
        match after.find('"') {
            Some(end) => {
                out.push_str(&rewrite_uri_with_base(&after[..end], base));
                out.push('"');
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Rewrite a single URI reference (see [`rewrite_manifest`]).
pub fn rewrite_uri(uri: &str, upstream_host_port: &str) -> String {
    rewrite_uri_with_base(
        uri,
        &RewriteBase::Legacy {
            authority: upstream_host_port.to_string(),
        },
    )
}

/// Normalise a dot-segment path (`/a/b/../c` → `/a/c`), keeping a leading `/`.
fn normalize_path(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(last) if *last != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    if abs {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn dirname_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => "/".to_string(),
    }
}

fn resolve_against(dir: &str, relative: &str) -> String {
    let base = if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{}/", dir)
    };
    normalize_path(&format!("{}{}", base, relative))
}

fn strip_leading_slash(p: &str) -> &str {
    p.strip_prefix('/').unwrap_or(p)
}

/// Rewrite one URI for the given base. Legacy output is byte-identical to the
/// historical implementation; keyed output maps same-authority / relative /
/// root-absolute URIs onto `/play/<channel>/<source>/<subpath>`.
pub fn rewrite_uri_with_base(uri: &str, base: &RewriteBase) -> String {
    if let Some(authority) = base.legacy_authority() {
        let lower = uri.to_ascii_lowercase();
        for scheme in ["http://", "https://"] {
            if let Some(rest) = lower.strip_prefix(scheme) {
                let original = &uri[scheme.len()..];
                let authority_len = rest.find(['/', '?']).unwrap_or(rest.len());
                let auth = &original[..authority_len];
                let tail = &original[authority_len..];
                return format!("/http/{}{}", auth, tail);
            }
        }
        if uri.starts_with('/') {
            return format!("/http/{}{}", authority, uri);
        }
        return uri.to_string();
    }

    let RewriteBase::Keyed {
        prefix,
        authority,
        base_dir,
        playlist_path,
        replay,
    } = base
    else {
        return uri.to_string();
    };
    let t = uri.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    // Schemes with no engine proxy (data:, skd:, https:) stay untouched.
    if lower.starts_with("https://")
        || (lower.contains("://") && !lower.starts_with("http://"))
        || lower.starts_with("data:")
        || lower.starts_with("skd:")
    {
        return t.to_string();
    }

    // Separate query (and fragment, kept verbatim at the tail).
    let (before_q, query) = match t.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (t, None),
    };
    let (path_part, fragment) = match before_q.split_once('#') {
        Some((a, f)) => (a, Some(f)),
        None => (before_q, None),
    };

    let upstream_path = if lower.starts_with("http://") {
        let rest = &t["http://".len()..];
        let rest_no_q = rest.split(['?', '#']).next().unwrap_or(rest);
        let auth_len = rest_no_q.find('/').unwrap_or(rest_no_q.len());
        let auth_raw = &rest_no_q[..auth_len];
        // Normalise default port for comparison (`host` == `host:80`).
        let auth_norm = if auth_raw.ends_with(":80") {
            &auth_raw[..auth_raw.len() - 3]
        } else {
            auth_raw
        };
        let base_auth_norm = authority.strip_suffix(":80").unwrap_or(authority);
        if !auth_norm.eq_ignore_ascii_case(base_auth_norm) {
            // Cross-authority CDN: keep the legacy path for now (functional
            // fallback; signed-authority mapping is a follow-up).
            let tail = &t["http://".len() + auth_raw.len()..];
            let tail = if tail.is_empty() { "/" } else { tail };
            return format!("/http/{}{}", auth_raw, tail);
        }
        let tail = &rest_no_q[auth_len..];
        let tail = if tail.is_empty() { "/" } else { tail };
        normalize_path(tail)
    } else if path_part.starts_with('/') {
        normalize_path(path_part)
    } else {
        // Relative reference resolves against the playlist's directory.
        resolve_against(&dirname_of(playlist_path), path_part)
    };

    let rel = if upstream_path == *base_dir {
        String::new()
    } else if let Some(stripped) =
        upstream_path.strip_prefix(&format!("{}/", base_dir.trim_end_matches('/')))
    {
        stripped.to_string()
    } else {
        format!("_a/{}", strip_leading_slash(&upstream_path))
    };
    let mut out = if rel.is_empty() {
        prefix.clone()
    } else {
        format!("{}/{}", prefix, rel)
    };
    let mut q_parts: Vec<String> = Vec::new();
    if *replay {
        q_parts.push("__r=1".to_string());
    }
    if let Some(q) = query {
        if !q.is_empty() {
            q_parts.push(q.to_string());
        }
    }
    if !q_parts.is_empty() {
        out.push('?');
        out.push_str(&q_parts.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyed_base(replay: bool) -> RewriteBase {
        RewriteBase::Keyed {
            prefix: "/play/CCTV1/sabc".to_string(),
            authority: "10.0.0.5:8080".to_string(),
            base_dir: "/PLTV/xxx".to_string(),
            playlist_path: "/PLTV/xxx/index.m3u8".to_string(),
            replay,
        }
    }

    #[test]
    fn keyed_rewrite_maps_playlist_children_onto_key_paths() {
        let b = keyed_base(false);
        assert_eq!(
            rewrite_uri_with_base("seg1.ts", &b),
            "/play/CCTV1/sabc/seg1.ts"
        );
        assert_eq!(
            rewrite_uri_with_base("a/seg.ts?x=1", &b),
            "/play/CCTV1/sabc/a/seg.ts?x=1"
        );
        assert_eq!(
            rewrite_uri_with_base("/PLTV/xxx/b.ts?t=2", &b),
            "/play/CCTV1/sabc/b.ts?t=2"
        );
        assert_eq!(
            rewrite_uri_with_base("http://10.0.0.5:8080/PLTV/xxx/c.ts", &b),
            "/play/CCTV1/sabc/c.ts"
        );
        // Children outside the playlist directory use the reserved `_a/` prefix.
        assert_eq!(
            rewrite_uri_with_base("/other/d.ts", &b),
            "/play/CCTV1/sabc/_a/other/d.ts"
        );
        // Cross-authority falls back to the legacy path for now (functional,
        // documented limitation until the signed-authority mapping lands).
        assert_eq!(
            rewrite_uri_with_base("http://cdn.example/e.ts?token=1", &b),
            "/http/cdn.example/e.ts?token=1"
        );
        // Replay playlists mark every child so segments keep the replay base.
        let r = keyed_base(true);
        assert_eq!(
            rewrite_uri_with_base("seg1.ts", &r),
            "/play/CCTV1/sabc/seg1.ts?__r=1"
        );
        assert_eq!(
            rewrite_uri_with_base("seg2.ts?x=2", &r),
            "/play/CCTV1/sabc/seg2.ts?__r=1&x=2"
        );
        // Key / map tags are rewritten too.
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\nseg1.ts\n";
        let out = rewrite_manifest_with_base(text, &b);
        assert!(out.contains("URI=\"/play/CCTV1/sabc/key.bin\""), "{out}");
        assert!(out.contains("\n/play/CCTV1/sabc/seg1.ts\n"), "{out}");
        // Legacy output stays unchanged.
        let legacy = RewriteBase::Legacy {
            authority: "10.0.0.5:8080".into(),
        };
        assert_eq!(rewrite_uri_with_base("seg1.ts", &legacy), "seg1.ts");
        assert_eq!(
            rewrite_uri_with_base("/a.ts", &legacy),
            "/http/10.0.0.5:8080/a.ts"
        );
    }

    #[test]
    fn parses_http_head_with_status_and_headers() {
        let (status, headers) =
            parse_http_head("HTTP/1.1 302 Found\r\nLocation: /x\r\nContent-Length: 0").unwrap();
        assert_eq!(status, 302);
        assert_eq!(headers.len(), 2);
        assert!(parse_http_head("garbage").is_none());
    }

    #[test]
    fn decodes_chunked_bodies() {
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(body).unwrap(), b"hello world");
        // Size tokens may carry chunk extensions.
        assert_eq!(
            decode_chunked(b"3;a=b\r\nabc\r\n0\r\n\r\n").unwrap(),
            b"abc"
        );
        // Truncated input is an error, never a silent partial body.
        assert!(decode_chunked(b"9\r\nabc").is_err());
    }

    #[test]
    fn parses_interleaved_frames_and_transport() {
        let frame = [0x24, 0x00, 0x00, 0x03, 9, 9, 9];
        assert_eq!(parse_interleaved(&frame), Some((0, 3, 7)));
        // Incomplete frame → nothing yet (the caller keeps buffering).
        assert_eq!(parse_interleaved(&frame[..5]), None);
        assert_eq!(parse_interleaved(b"RTSP/1.0 200 OK"), None);

        // The server may pick TCP interleaved…
        assert_eq!(
            interleaved_channels("RTP/AVP/TCP;unicast;interleaved=0-1"),
            Some((0, 1))
        );
        assert_eq!(
            interleaved_channels("MP2T/RTP/TCP;unicast;interleaved=2-3;ssrc=1"),
            Some((2, 3))
        );
        // …or plain UDP, which this relay cannot carry yet (explicit `None`).
        assert_eq!(
            interleaved_channels("RTP/AVP;unicast;client_port=5000-5001;server_port=6000-6001"),
            None
        );
    }

    #[test]
    fn rewrites_manifest_uris_without_touching_query() {
        let manifest = "#EXTM3U\n#EXTINF:2.000,\nseg1.ts\n\
                        #EXTINF:2.000,\n/root/seg2.ts?token=abc&expires=1\n\
                        #EXTINF:2.000,\nhttp://up.example:8080/dir/seg3.ts?token=xyz\n\
                        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?token=k\"\n";
        let out = rewrite_manifest(manifest, "up.example:8080");
        // Relative stays relative (the engine path mirrors upstream).
        assert!(out.contains("\nseg1.ts\n"));
        // Root-relative gets the upstream authority.
        assert!(out.contains("/http/up.example:8080/root/seg2.ts?token=abc&expires=1"));
        // Absolute is folded into an engine proxy path, query untouched.
        assert!(out.contains("/http/up.example:8080/dir/seg3.ts?token=xyz"));
        // A relative URI in an attribute stays relative as well: the player
        // resolves it against the manifest URL, which is already an engine path
        // (T-08 keeps relative references untouched).
        assert!(out.contains("URI=\"key.bin?token=k\""));
        // Tag lines and ordering survive.
        assert!(out.starts_with("#EXTM3U\n"));
        assert_eq!(out.matches("#EXTINF:2.000,").count(), 3);
    }

    #[test]
    fn detects_manifests_by_path_or_content_type() {
        assert!(is_manifest("/live/media.m3u8", None));
        assert!(is_manifest("/live/list.M3U?x=1", None));
        assert!(is_manifest("/live", Some("application/vnd.apple.mpegurl")));
        assert!(is_manifest("/live", Some("audio/x-mpegurl")));
        assert!(!is_manifest("/live/seg1.ts", Some("video/mp2t")));
        assert!(!is_manifest("/live/stream", None));
    }

    #[test]
    fn parses_absolute_rtsp_urls() {
        let t = parse_rtsp_url("rtsp://125.88.104.40:554/PLTV/1/index.m3u8?token=abc").unwrap();
        assert_eq!(t.host, "125.88.104.40");
        assert_eq!(t.port, 554);
        assert_eq!(t.target, "/PLTV/1/index.m3u8?token=abc");
        assert_eq!(
            t.url(),
            "rtsp://125.88.104.40:554/PLTV/1/index.m3u8?token=abc"
        );

        // Port defaults to 554; userinfo is dropped.
        let t = parse_rtsp_url("RTSP://user:pass@10.0.0.1/live").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.target.as_str()),
            ("10.0.0.1", 554, "/live")
        );

        // Query without a path still gets the mandatory leading slash.
        let t = parse_rtsp_url("rtsp://10.0.0.1:8554?playseek=1").unwrap();
        assert_eq!(t.target, "/?playseek=1");

        // Non-RTSP schemes and relative references are not parsed.
        assert!(parse_rtsp_url("http://10.0.0.1/live").is_none());
        assert!(parse_rtsp_url("/live").is_none());
    }

    #[test]
    fn resolves_rtsp_redirects() {
        let base = RtspTarget {
            host: "183.59.168.166".to_string(),
            port: 554,
            target: "/PLTV/1/index.m3u8".to_string(),
        };
        // Absolute Location: a different edge host wins.
        let next = resolve_rtsp_redirect(&base, "rtsp://125.88.104.40:554/PLTV/9/index.m3u8?tk=x")
            .unwrap();
        assert_eq!((next.host.as_str(), next.port), ("125.88.104.40", 554));
        assert_eq!(next.target, "/PLTV/9/index.m3u8?tk=x");
        // Root-relative Location keeps the current authority.
        let next = resolve_rtsp_redirect(&base, "/PLTV/2/index.m3u8").unwrap();
        assert_eq!((next.host.as_str(), next.port), ("183.59.168.166", 554));
        assert_eq!(next.target, "/PLTV/2/index.m3u8");
        // Opaque / HTTP locations are refused with a reason.
        assert!(resolve_rtsp_redirect(&base, "http://edge.example/x").is_err());
        assert!(resolve_rtsp_redirect(&base, "   ").is_err());
    }

    #[test]
    fn normalize_authority_applies_default_port_and_strips_userinfo() {
        assert_eq!(normalize_authority("Example.COM", 80), "example.com:80");
        assert_eq!(normalize_authority("user:pass@10.0.0.1", 80), "10.0.0.1:80");
        assert_eq!(normalize_authority("10.0.0.1:8080", 80), "10.0.0.1:8080");
        assert_eq!(normalize_authority("[::1]", 80), "[::1]:80");
        assert_eq!(normalize_authority("[::1]:8080", 80), "[::1]:8080");
    }

    #[test]
    fn parse_source_url_normalizes_both_sides_of_a_match() {
        let (scheme, auth, path) = parse_source_url("HTTP://Host/live/a.ts?token=1").unwrap();
        assert_eq!(scheme, "http");
        assert_eq!(auth, "host:80");
        assert_eq!(path, "/live/a.ts");
        let (scheme, auth, path) = parse_source_url("rtsp://10.0.0.2/ch").unwrap();
        assert_eq!(scheme, "rtsp");
        assert_eq!(auth, "10.0.0.2:554");
        assert_eq!(path, "/ch");
        assert!(parse_source_url("udp://239.0.0.1:1234").is_none());
    }
}
