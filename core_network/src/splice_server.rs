//! Front HTTP server with Linux splice() zero-copy streaming.
//!
//! This is the **single public-facing TCP listener**. It reads each HTTP
//! request's first line and forks:
//!
//! ```text
//! client
//!   |
//!   v
//! front server (public port from config [server])
//!   |-- GET /rtp/<mcast-ip:port> -> join multicast, then per-stream:
//!   |      raw TS     -> splice() UDP->pipe->TCP (kernel zero-copy)
//!   |      TS-over-RTP -> userspace RTP header strip + write (rtp2httpd
//!   |                     style; splice cannot strip headers in-kernel)
//!   +-- everything else -> byte tunnel to the internal axum API
//!                          server bound on 127.0.0.1:<random port>
//! ```
//!
//! axum therefore never listens on the public port; the front server does.
//! One public port, one process - the same shape as rtp2httpd/udpxy.

use omni_compat::AtomicU64;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

use crate::channel::{
    is_restart_frame, ChannelCfg, ChannelKey, ChannelRegistry, Handover, RtpStamp,
};
use crate::fcc;
use crate::iface;
use crate::playback::{PlaybackLookup, PlaybackRoute};
use crate::policy::{Admission, SourceAddr, SourcePolicy};
use crate::snapshot::{self, SnapshotCfg};
use crate::stream_guard::{StreamGuard, StreamGuardCfg};

/// Configuration handed to the front server at startup.
#[derive(Debug, Clone)]
pub struct FrontServerConfig {
    /// Public bind address (config `[server] bind_address:port`).
    pub public_addr: SocketAddr,
    /// Internal axum API server (127.0.0.1:<ephemeral>).
    pub backend_addr: SocketAddr,
    /// Multicast receive interface name (e.g. "eth2"); None = default route.
    pub multicast_interface: Option<String>,
    /// Interface for **FCC** signaling and the unicast fast-start burst
    /// (config `[network] fcc_interface`); None = the OS picks, which is wrong
    /// on a multi-homed IPTV gateway where FCC lives inside the IPTV network.
    pub fcc_interface: Option<String>,
    /// UDP receive buffer size in bytes.
    pub recv_buffer_size: u32,
    /// Multicast TTL.
    pub multicast_ttl: u32,
    /// Drain window: how long to keep a channel after its last viewer leaves.
    pub igmp_leave_delay_ms: u64,
    /// Max concurrent multicast channels (each holds a UDP fd + rx thread).
    pub max_channels: usize,
    /// Max concurrent client subscriptions (each holds TCP fd + 2 pipe fds).
    pub max_subscriptions: usize,
    /// Mode-probe hardening (T-05): re-decide the RTP/bare-TS mode while the
    /// first datagrams contradict the initial guess, and drop datagrams that do
    /// not look like MPEG-TS instead of splicing them into the client stream.
    pub strict_ts_probe: bool,
    /// Channel-snapshot tunables (`[snapshot]`). The feature is **off** by
    /// default; when on, the front server answers `X-Request-Snapshot: 1` /
    /// `Accept: image/jpeg` / `?snapshot=1` on the stream URL with a JPEG.
    pub snapshot: SnapshotCfg,
    /// Operator seek parameter names configured via `[timeshift] seek_name` /
    /// `seek_end_name` (empty when unset). A multicast join can never satisfy a
    /// replay window, so any request carrying one of these (or one of the
    /// built-in names) is refused with `409 Conflict` instead of silently
    /// playing live. Kept as a list so the front server shares the unicast
    /// proxy's wording without depending on its settings type.
    pub seek_params: Vec<String>,
    /// Shared symbolic-playback multicast table (owned/replaced by the web API
    /// catalog). `/play/<channelKey>[/<sourceKey>]` requests resolving to a
    /// multicast source are served here with IGMP + splice(); everything else
    /// is tunneled to axum unchanged.
    pub playback: PlaybackLookup,
    /// Public media data-plane resource guard (idle timeout / minimum average
    /// throughput for slow or dead clients). Applies to the direct multicast
    /// splice path and media tunnels; never limits total session duration.
    pub stream_guard: StreamGuardCfg,
    /// Optional SMPTE 2022-1 FEC side channel for multicast reception.
    pub qos_fec: Option<crate::channel::QosFecCfg>,
}

/// Start the front server on a background thread. Blocks forever on accept.
///
/// Returns the accept-loop handle plus the shared [`ChannelRegistry`] so the
/// web API layer can expose live channel/subscription diagnostics.
/// `policy` enforces one-active-source-per-channel admission on every
/// `/rtp/` join (backup-source requests are redirected to the active source).
pub fn start_front_server(
    cfg: FrontServerConfig,
    policy: Arc<SourcePolicy>,
) -> io::Result<(thread::JoinHandle<()>, Arc<ChannelRegistry>)> {
    let channel_cfg = ChannelCfg {
        multicast_interface: cfg.multicast_interface.clone(),
        recv_buffer_size: cfg.recv_buffer_size,
        multicast_ttl: cfg.multicast_ttl,
        leave_delay: Duration::from_millis(cfg.igmp_leave_delay_ms),
        // Tunables exposed on the front-server config; default to conservative
        // values that fit an OpenWrt box with a 1024-fd ulimit.
        max_channels: cfg.max_channels,
        max_subscriptions: cfg.max_subscriptions,
        strict_ts_probe: cfg.strict_ts_probe,
        snapshot: cfg.snapshot.clone(),
        snapshot_enabled: Arc::new(AtomicBool::new(cfg.snapshot.enabled)),
        qos_fec: cfg.qos_fec.clone(),
    };
    let registry: Arc<ChannelRegistry> = Arc::new(ChannelRegistry::new(channel_cfg));
    let registry_handle = Arc::clone(&registry);

    let listener = TcpListener::bind(cfg.public_addr)?;
    // Size the kernel's pre-socket receive path once, here: the softirq backlog
    // sits in front of every socket this server uses (see `iface::tune_kernel_rx`).
    iface::tune_kernel_rx();
    info!(
        "Front server listening on {} (backend: {}, multicast iface: {:?})",
        cfg.public_addr, cfg.backend_addr, cfg.multicast_interface
    );

    let handle = thread::spawn(move || {
        let mut backoff = Duration::from_millis(5);
        for client in listener.incoming() {
            match client {
                Ok(stream) => {
                    backoff = Duration::from_millis(5); // reset on success
                                                        // One thread per client -matches rtp2httpd; blocking IO.
                    let backend = cfg.backend_addr;
                    let miface = cfg.multicast_interface.clone();
                    let fcc_iface = cfg.fcc_interface.clone();
                    let seek_params = cfg.seek_params.clone();
                    let playback = cfg.playback.clone();
                    let stream_guard = cfg.stream_guard;
                    let registry = Arc::clone(&registry);
                    let policy = Arc::clone(&policy);
                    let _ = thread::spawn(move || {
                        if let Err(e) = handle_client(
                            stream,
                            backend,
                            miface,
                            fcc_iface,
                            seek_params,
                            playback,
                            stream_guard,
                            registry,
                            policy,
                        ) {
                            // ConnectionReset/BrokenPipe are normal client disconnects.
                            if e.kind() != io::ErrorKind::ConnectionReset
                                && e.kind() != io::ErrorKind::BrokenPipe
                                && e.kind() != io::ErrorKind::UnexpectedEof
                            {
                                warn!("Client error: {}", e);
                            }
                        }
                    });
                }
                Err(e) => {
                    // EMFILE/ENFILE (fd exhaustion) or transient accept errors:
                    // back off instead of hammering the log. Under a channel
                    // scan storm this previously produced hundreds of
                    // thousands of WARN lines and starved the process.
                    warn!("Accept error: {}", e);
                    thread::sleep(backoff);
                    if backoff < Duration::from_millis(500) {
                        backoff *= 2;
                    }
                }
            }
        }
    });

    Ok((handle, registry_handle))
}

/// HTTP/1.1 request head captured from the client: the request line plus all
/// headers through the terminating blank line (`\r\n\r\n`). The complete head
/// is needed so tunneled requests can be rewritten (X-Omni-Peer injection and
/// deterministic Connection: close) without colliding with the client's own
/// headers. Bytes read past the blank line (an over-read into a request body)
/// stay in the buffer and are preserved in order when the head is replayed.
fn read_request_head(client: &mut TcpStream) -> io::Result<Vec<u8>> {
    // Slow clients must not pin a thread forever.
    client.set_read_timeout(Some(Duration::from_secs(10)))?;

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        let n = client.read(&mut chunk)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "empty request",
                ));
            }
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        // Cap the head at 16 KiB; stop once the header block is complete.
        if buf.len() >= 16 * 1024 || buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    client.set_read_timeout(None)?;
    Ok(buf)
}

/// First line of an HTTP request, e.g. "GET /rtp/239.1.1.1:5146 HTTP/1.1".
fn request_line(head: &[u8]) -> String {
    let end = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    String::from_utf8_lossy(&head[..end]).into_owned()
}

/// Make a request line safe for logs. Query values can carry `admin_token`,
/// signed-URL credentials, or catch-up account data, so every value (including
/// parameters without `=`) is replaced. Paths stay visible for routing diagnosis.
fn sanitize_request_line(line: &str) -> String {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method.is_empty()
        || method.len() > 16
        || !method.bytes().all(|b| b.is_ascii_alphabetic())
        || !(version == "HTTP/1.0" || version == "HTTP/1.1")
        || parts.next().is_some()
    {
        return "<malformed request line>".to_string();
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let safe_path = if path.starts_with('/') {
        path
    } else {
        "/<non-origin>"
    };
    if query.is_empty() {
        return format!("{method} {safe_path} {version}");
    }
    let redacted = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if !key.is_empty() => format!("{key}=***"),
            _ => "***".to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{method} {safe_path}?{redacted} {version}")
}

/// Reduce an HTTP request target to its origin-form path. HTTP proxies (and
/// some browser/extension stacks behind them) send absolute-form request lines
/// — "GET http://host:port/rtp/239.1.1.1:5146 HTTP/1.1" — instead of a bare
/// path. Normalize first so `/rtp/<ip:port>` is still recognized here and is
/// never tunneled to the axum backend (which has no /rtp route and answers 404).
fn origin_form_path(target: &str) -> &str {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"));
    match rest {
        Some(after_scheme) => match after_scheme.find('/') {
            Some(i) => &after_scheme[i..],
            None => "/",
        },
        None => target,
    }
}

/// True for high-frequency read-only HTTP requests that carry no per-request
/// diagnostic value: dashboard polling endpoints and embedded page assets.
/// They are recorded only at TRACE (see the two request logs in
/// [`handle_client`]) so the DEBUG log stays free of poll traffic; every
/// state-changing request (POST/PUT/PATCH/DELETE) and every stream request is
/// always logged. The rule is method-based on purpose: any future GET/HEAD
/// poller is covered without maintaining a per-path list.
fn is_quiet_poll_get(line: &str, target: &str) -> bool {
    let method = line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if method != "GET" && method != "HEAD" {
        return false;
    }
    let quiet_roots: [&str; 5] = ["/api/", "/assets/", "/console", "/status", "/favicon.ico"];
    quiet_roots.iter().any(|root| target.starts_with(*root))
}

/// Handle one accepted client connection.
fn handle_client(
    mut client: TcpStream,
    backend: SocketAddr,
    miface: Option<String>,
    fcc_iface: Option<String>,
    seek_params: Vec<String>,
    playback: PlaybackLookup,
    stream_guard: StreamGuardCfg,
    registry: Arc<ChannelRegistry>,
    policy: Arc<SourcePolicy>,
) -> io::Result<()> {
    let _ = client.set_nodelay(true);

    // --- 1. Read the HTTP request head and decide the route -----------------
    let head = match read_request_head(&mut client) {
        Ok(h) => h,
        // Idle client (no request within read timeout) or early EOF: close quietly.
        Err(e)
            if e.kind() == io::ErrorKind::UnexpectedEof
                || e.kind() == io::ErrorKind::WouldBlock
                || e.kind() == io::ErrorKind::TimedOut =>
        {
            return Ok(())
        }
        Err(e) => return Err(e),
    };
    let line = request_line(&head);
    let log_line = sanitize_request_line(&line);
    let log_target = origin_form_path(log_line.split_whitespace().nth(1).unwrap_or(""));

    // --- 2. /rtp/<ip:port> (and the /udp/ + /live/<ip:port> aliases) --------
    // Accept the stream marker wherever it appears in the (normalized) request
    // target. Browsers always send origin-form, but some proxies/extension
    // stacks rewrite the request line (absolute-form or extra prefixes);
    // classification must never fall through to axum, which has no /rtp route
    // and answers 404 — that is what the console player observed. /live/ is an
    // identical alias used by the console to sidestep browser rules that block
    // URLs containing "/rtp/"; **/udp/ is the udpxy-compatible spelling**
    // (udpxy and rtp2httpd treat `/udp/` and `/rtp/` as exactly the same
    // thing), so existing udpxy playlists work against the engine unchanged.
    // All three register the same ChannelRegistry view and the payload is
    // classified per datagram (RTP vs bare TS), never by the URL.
    let stream_markers: [&str; 3] = ["/rtp/", "/udp/", "/live/"];
    let target = origin_form_path(line.split_whitespace().nth(1).unwrap_or(""));

    // Per-request routing log. Polling/static GET traffic (dashboard
    // refreshes, /api/diag + /api/logs tails, page assets) would otherwise
    // flood the DEBUG log on its own cadence, so it is demoted to TRACE;
    // state-changing requests and stream joins stay at DEBUG.
    if is_quiet_poll_get(&line, target) {
        trace!(path = %log_target, raw = %log_line, "incoming request");
    } else {
        debug!(path = %log_target, raw = %log_line, "incoming request");
    }
    // --- 2b. /play/<channelKey>[/<sourceKey>] (symbolic entry) -------------
    // Resolve multicast targets right here so they keep the zero-copy splice
    // path; everything else (unicast keys, sub-paths, unknown keys, feature
    // disabled) is tunneled unchanged to axum, which owns the full catalog and
    // the HTTP/RTSP proxy handlers.
    let is_play_target = target.starts_with("/play/");
    if is_play_target {
        if let Some((channel, source, has_subpath, play_query)) = parse_play_target(target) {
            if !has_subpath {
                match playback.resolve(channel, source) {
                    PlaybackRoute::NotReady => {
                        let _ = client.write_all(playback_not_ready_response().as_bytes());
                        let _ = client.flush();
                        return Ok(());
                    }
                    PlaybackRoute::Multicast(route) => {
                        let addr = format!("{}:{}", route.ip, route.port);
                        let method = line.split_whitespace().next().unwrap_or("GET");
                        if method.eq_ignore_ascii_case("HEAD") {
                            let _ = client.write_all(rtp_head_response(&registry));
                            return Ok(());
                        }
                        let merged = query_with_fcc(play_query, route.fcc.as_deref());
                        return handle_rtp_subscribe(
                            client,
                            &head,
                            &addr,
                            merged.as_deref(),
                            &seek_params,
                            route.iface.clone().or(miface),
                            route.fcc_iface.clone().or(fcc_iface),
                            stream_guard,
                            registry,
                            policy,
                            Some((&playback, channel)),
                        );
                    }
                    PlaybackRoute::NotMulticast => {}
                }
            }
        }
    }

    let hit = stream_markers
        .iter()
        .filter_map(|m| target.find(*m).map(|i| (i, m.len())))
        .min_by_key(|(i, _)| *i);
    if let Some((i, len)) = hit {
        if is_play_target {
            // A /play path that merely contains a marker-like sub-path (e.g.
            // an HLS segment under "rtp/") must stay on the axum keyed path.
        } else {
            let addr_path = &target[i + len..];

            // Split the query off the address, but **keep** it: `?fcc=<ip>:<port>`
            // names the operator's FCC server and is what makes fast zapping work
            // (it used to be dropped here, so `?fcc=` never reached anything).
            let (addr_path, query) = match addr_path.split_once('?') {
                Some((a, q)) => (a, Some(q)),
                None => (addr_path, None),
            };

            // HEAD requests are channel-list probes: return a static metadata
            // response WITHOUT joining the multicast group or creating a
            // subscription (probe storms must never pull real streams).
            let method = line.split_whitespace().next().unwrap_or("GET");
            if method.eq_ignore_ascii_case("HEAD") {
                info!("rtp HEAD probe {} (static metadata, no join)", addr_path);
                // Advertise snapshot support here too: a player may discover the
                // feature before it ever asks for a picture.
                let resp: &[u8] = if registry.snapshot_enabled() {
                    b"HTTP/1.1 200 OK\r\n\
                  Content-Type: video/mp2t\r\n\
                  Cache-Control: no-cache\r\n\
                  Content-Length: 0\r\n\
                  X-Snapshot: supported\r\n\
                  Connection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\n\
                  Content-Type: video/mp2t\r\n\
                  Cache-Control: no-cache\r\n\
                  Content-Length: 0\r\n\
                  Connection: close\r\n\r\n"
                };
                let _ = client.write_all(resp);
                return Ok(());
            }

            // Raw `/rtp/<ip>:<port>` requests carry no source key, so when the
            // URL has no legacy `iface@` prefix look the egress NICs up from the
            // catalog's metadata-derived address map (per-line bindings).
            let (explicit_iface, bare_addr) = split_iface_prefix(addr_path);
            let (meta_iface, meta_fcc) = if explicit_iface.is_some() {
                (None, None)
            } else {
                bare_addr
                    .split_once(':')
                    .and_then(|(ip, port)| {
                        let ip: std::net::Ipv4Addr = ip.trim().parse().ok()?;
                        let port: u16 = port
                            .split(|c: char| !c.is_ascii_digit())
                            .next()
                            .and_then(|p| p.parse().ok())?;
                        Some(playback.resolve_egress(ip, port))
                    })
                    .unwrap_or((None, None))
            };
            return handle_rtp_subscribe(
                client,
                &head,
                addr_path,
                query,
                &seek_params,
                miface.or(meta_iface),
                fcc_iface.or(meta_fcc),
                stream_guard,
                registry,
                policy,
                None,
            );
        }
    }

    // --- 3. Everything else ->tunnel to the internal axum backend -----------
    // Any stream-looking request that still did not classify would be answered
    // 404 by axum — log it so exotic request shapes stay visible.
    if !is_play_target
        && stream_markers
            .iter()
            .any(|m| target.to_ascii_lowercase().contains(*m))
    {
        warn!("unclassified /rtp-looking request line: {}", log_line);
    }
    let peer = client
        .peer_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)))
        .to_string();
    // A WebSocket upgrade must survive the 101 handshake, so it is relayed
    // without forcing Connection: close (detected from the request target or
    // the Upgrade header — the full head is available now).
    let ws_upgrade = target == "/ws" || contains_ignore_case(&head, b"upgrade: websocket");
    // Every other tunneled request is told to close: rewritten_head drops the
    // client's own Connection header and injects a single "Connection: close",
    // so the backend reliably closes each relayed connection after its response.
    // The browser then opens a fresh connection per request and each request's
    // first (only) line is re-classified here — /rtp//live/ stream requests can
    // no longer slip past the front server into axum, where no ChannelRegistry
    // entry (and thus no /status row with the real client address) would exist.
    if is_quiet_poll_get(&line, target) {
        trace!(path = %log_target, ws_upgrade = %ws_upgrade, "tunneling request to backend");
    } else {
        debug!(path = %log_target, ws_upgrade = %ws_upgrade, "tunneling request to backend");
    }
    let path_only = target.split('?').next().unwrap_or(target);
    let guard_cfg = if !ws_upgrade && is_media_tunnel_target(path_only) {
        Some(stream_guard)
    } else {
        None
    };
    tunnel_to_backend(
        client,
        backend,
        &head,
        &peer,
        !ws_upgrade,
        guard_cfg,
        log_target.to_string(),
    )
}

/// Parse a `/play/<channelKey>[/<sourceKey>[/<subpath>...]]` target.
///
/// Returns `(channel, source, has_subpath, query)`. Quality-tag suffixes
/// (`$组播-HD-50fps` / `%24…`) are stripped from the path before splitting.
/// Percent-decoding is left to axum; exported keys are ASCII and never need
/// encoding.
fn parse_play_target(target: &str) -> Option<(&str, Option<&str>, bool, Option<&str>)> {
    let after = target.strip_prefix("/play/")?;
    let (path, query) = match after.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (after, None),
    };
    let path = strip_quality_tag(path);
    let mut segs = path.splitn(3, '/');
    let channel = segs.next().unwrap_or("");
    if channel.is_empty() {
        return None;
    }
    let second = segs.next().filter(|s| !s.is_empty());
    let third = segs.next().filter(|s| !s.is_empty());
    match (second, third) {
        (None, None) => Some((channel, None, false, query)),
        (Some(source), None) => Some((channel, Some(source), false, query)),
        (Some(source), Some(_)) => Some((channel, Some(source), true, query)),
        (None, Some(_)) => Some((channel, None, true, query)),
    }
}

/// Drop any client-supplied `fcc` pair and append the server-side one. On a
/// keyed route the FCC server comes from the source record only — a client
/// must not be able to point the engine's FCC socket at an arbitrary host.
fn query_with_fcc(query: Option<&str>, fcc: Option<&str>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(q) = query {
        let q = q.strip_prefix('?').unwrap_or(q);
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
            if key.eq_ignore_ascii_case("fcc") {
                continue;
            }
            parts.push(pair.to_string());
        }
    }
    if let Some(f) = fcc.map(str::trim).filter(|f| !f.is_empty()) {
        parts.push(format!("fcc={}", f));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("&"))
    }
}

/// Static metadata answer for a HEAD probe (no IGMP join / subscription).
fn rtp_head_response(registry: &ChannelRegistry) -> &'static [u8] {
    if registry.snapshot_enabled() {
        b"HTTP/1.1 200 OK\r\n\
          Content-Type: video/mp2t\r\n\
          Cache-Control: no-cache\r\n\
          Content-Length: 0\r\n\
          X-Snapshot: supported\r\n\
          Connection: close\r\n\r\n"
    } else {
        b"HTTP/1.1 200 OK\r\n\
          Content-Type: video/mp2t\r\n\
          Cache-Control: no-cache\r\n\
          Content-Length: 0\r\n\
          Connection: close\r\n\r\n"
    }
}

/// 503 while the playback catalog has not published its first snapshot yet.
fn playback_not_ready_response() -> String {
    let body = "playback routes are starting; retry shortly\n";
    format!(
        "HTTP/1.1 503 Service Unavailable\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Retry-After: 1\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Query parameters that mean "this request asks for a replay window".
///
/// Must stay in sync with the unicast proxy's catch-up detection (`seek.rs`:
/// `DEFAULT_SEEK_NAMES` + `CATCHUP_MARKER_NAMES`) so the multicast path refuses
/// exactly the requests the unicast path handles as catch-up. The operator's
/// configured `[timeshift] seek_name` / `seek_end_name` arrive through
/// [`FrontServerConfig::seek_params`]. A parameter present with an **empty**
/// value means "no seek" (`starttime=` is how live unicast URLs spell it) and
/// is not a replay request.
pub const BUILTIN_SEEK_PARAMS: [&str; 7] = [
    "playseek",
    "tvdr",
    "starttime",
    "endtime",
    "ztestarttime",
    "zteendtime",
    "prog_time",
];

/// First non-empty replay-window parameter in `query`, if any (case-insensitive
/// whole-name match, same rule as the unicast path).
fn find_seek_param(query: Option<&str>, extra: &[String]) -> Option<String> {
    let query = query?;
    let query = query.strip_prefix('?').unwrap_or(query);
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let key = key.trim();
        let wanted = BUILTIN_SEEK_PARAMS
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            || extra
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name.trim()));
        if wanted {
            return Some(key.to_string());
        }
    }
    None
}

/// `409 Conflict` response for a replay request that reached the multicast
/// path. The body names the offending parameter and points at the unicast
/// catch-up URL, so a player/operator log shows why nothing was played.
fn seek_rejected_response(param: &str) -> String {
    let body = format!(
        "multicast source has no catch-up window: `{}` cannot be served on a multicast URL (/rtp/ or the keyed /play/ route). Use the channel's unicast catch-up URL (catchup-source) instead.\n",
        param
    );
    format!(
        "HTTP/1.1 409 Conflict\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Strip the `$quality-tag` tail some playlists append to a media URL
/// (`/rtp/239.77.0.86:5146$组播-HD-50fps`).
///
/// The tag is a display hint for the player (our `/iptv.m3u` writes it and the
/// desktop reference list does the same). Players that do not understand the
/// convention send it verbatim, so it lands in the request path — here it used
/// to be glued to the port, which failed `parse::<u16>()` and answered
/// `400 Bad Request`, making the exported list unplayable for those players.
/// Both the literal `$` and a percent-encoded `%24` are accepted; a `$`
/// followed by a `/` is left alone (legitimate path character, not a tag).
fn strip_quality_tag(value: &str) -> &str {
    let literal = value.find('$');
    let encoded = value.to_ascii_lowercase().find("%24");
    let cut = match (literal, encoded) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    match cut {
        Some(pos) if !value[pos + 1..].contains('/') => &value[..pos],
        _ => value,
    }
}

/// Split the optional per-line multicast NIC prefix off a request path
/// (`<iface>@<ip>:<port>`). Only interface-name characters are accepted; an
/// invalid prefix is returned untouched so the address parse rejects it with
/// 400 instead of silently joining on the wrong NIC.
fn split_iface_prefix(addr_path: &str) -> (Option<String>, &str) {
    match addr_path.rsplit_once('@') {
        Some((iface, tail))
            if !iface.trim().is_empty()
                && iface
                    .trim()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':')) =>
        {
            (Some(iface.trim().to_string()), tail)
        }
        _ => (None, addr_path),
    }
}

/// Stream `/rtp/<ip:port>` via the per-channel registry: subscribe (reusing
/// the channel's single IGMP join when others watch it too), write the HTTP
/// response, then splice the private pipe ->TCP until the client leaves.
fn handle_rtp_subscribe(
    mut client: TcpStream,
    // The full request head: the snapshot protocol is triggered by request
    // headers (`X-Request-Snapshot` / `Accept`), and it has to be decided before
    // any part of the media response is written.
    head: &[u8],
    addr_path: &str,
    query: Option<&str>,
    seek_params: &[String],
    miface: Option<String>,
    fcc_iface: Option<String>,
    stream_guard: StreamGuardCfg,
    registry: Arc<ChannelRegistry>,
    policy: Arc<SourcePolicy>,
    // `(lookup, channel_key)` when this join came from a `/play/<key>` route:
    // follow-mode redirects must stay keyed (never leak the active ip:port).
    keyed_origin: Option<(&PlaybackLookup, &str)>,
) -> io::Result<()> {
    // Parse "<ip>:<port>". The request may still carry the `$quality-tag` tail
    // from `/iptv.m3u` (players that do not know the convention send it as-is),
    // so strip it before the port is parsed — otherwise it fails and we 400.
    let addr_path = strip_quality_tag(addr_path);
    // Optional per-line multicast NIC prefix: `/rtp/<iface>@<ip>:<port>`.
    // It overrides the global default for this request only.
    let (explicit_iface, addr_path) = split_iface_prefix(addr_path);
    let miface = explicit_iface.or(miface);
    let fcc_iface = parse_query_value(query, "fcc_iface").or(fcc_iface);
    let (ip_str, port_str) = match addr_path.split_once(':') {
        Some((ip, p)) => (ip, p.split_whitespace().next().unwrap_or(p)),
        None => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };
    let multicast_ip: Ipv4Addr = match ip_str.parse() {
        Ok(ip) => ip,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };
    let port: u16 = match port_str.trim_end_matches(" HTTP/1.1").parse() {
        Ok(p) => p,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };

    let key = ChannelKey::new(miface, multicast_ip, port);

    // Peer identity so log timelines can separate concurrent players (each
    // player app / instance has its own source IP:port) and so the registry
    // diagnostics can list per-client connections.
    let peer_addr = client
        .peer_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    let peer = peer_addr.to_string();

    // --- Replay window on a multicast join: refuse explicitly ----------------
    // A multicast source has no past window: it can only play live. The unicast
    // proxy (`/http/*`, `/rtsp/*`) interprets these very parameters as a
    // catch-up / timeshift request; if such a request ever reaches `/rtp/`
    // (e.g. a player appending `catchup-source` to a multicast entry), dropping
    // the query would silently play live instead of the replay the client asked
    // for. Refuse with 409 before admission so a doomed request also cannot
    // promote a backup source under follow mode or create a session.
    if let Some(param) = find_seek_param(query, seek_params) {
        warn!(
            "rtp seek rejected {}:{} requested by {}: `{}` asks for a replay window but a multicast source has no past window",
            multicast_ip, port, peer, param
        );
        let _ = client.write_all(seek_rejected_response(&param).as_bytes());
        let _ = client.flush();
        return Ok(());
    }

    // --- Join admission: one active source per logical channel --------------
    // A player may hold several candidate URLs per channel and request them
    // (nearly) simultaneously; every join pulls a full-rate multicast stream.
    // Only the channel's *active* source may be joined — backup-source
    // requests are redirected (302) to the active source instead of joining a
    // second feed. Addresses owned by no channel stay unmanaged.
    let addr = SourceAddr::new(multicast_ip, port);
    match policy.check(addr) {
        Admission::Unmanaged | Admission::Active => {}
        Admission::Backup(channel_id) => {
            // Follow mode: the viewer picked this channel's backup source, so
            // instead of redirecting we promote it to the channel's current
            // active source and let the join proceed.
            if policy.is_follow_enabled() && policy.promote_active(channel_id, addr) {
                info!(
                    "follow: channel {} active -> {}:{} (requested by {})",
                    channel_id, multicast_ip, port, peer
                );
            } else {
                let redirect = policy
                    .active_of(channel_id)
                    .filter(|a| *a != addr)
                    .map(|a| match keyed_origin {
                        Some((lookup, channel_key)) => {
                            match lookup.source_key_for_multicast(
                                channel_key,
                                a.multicast_ip,
                                a.port,
                            ) {
                                Some(sk) => format!("/play/{}/{}", channel_key, sk),
                                None => format!("/play/{}", channel_key),
                            }
                        }
                        None => format!("/rtp/{}:{}", a.multicast_ip, a.port),
                    });
                match redirect {
                    Some(location) => {
                        policy.inc_redirect();
                        info!(
                            "rtp backup {}:{} requested by {} → redirect to {}",
                            multicast_ip, port, peer, location
                        );
                        let msg = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            location
                        );
                        let _ = client.write_all(msg.as_bytes());
                        return Ok(());
                    }
                    None => {
                        policy.inc_rejected();
                        warn!(
                            "rtp backup {}:{} requested by {} but channel {} has no active multicast source",
                            multicast_ip, port, peer, channel_id
                        );
                        let msg = "HTTP/1.1 503 Service Unavailable\r\n\r\nno active multicast source for this channel";
                        let _ = client.write_all(msg.as_bytes());
                        return Ok(());
                    }
                }
            }
        }
    }

    // --- Channel snapshot (rtp2httpd-compatible player protocol) -------------
    // A player asks for a preview image on the very URL it plays and decides
    // what it got from the response `Content-Type`. Nothing is written unless a
    // JPEG is in hand: **every** failure falls through to the media stream
    // below, which is what players rely on (they send the header unconditionally).
    if registry.snapshot_enabled() && snapshot::wants_snapshot(head, query) {
        let iface = fcc_iface
            .clone()
            .or_else(|| key.interface.clone())
            .filter(|s| !s.trim().is_empty());
        let started = Instant::now();
        match registry.snapshot_hub().snapshot(
            &registry,
            &key,
            peer_addr,
            parse_fcc(query),
            iface.as_deref(),
        ) {
            Ok(jpeg) => {
                info!(
                    "snapshot {}:{} → {} B JPEG in {} ms (peer {})",
                    multicast_ip,
                    port,
                    jpeg.len(),
                    started.elapsed().as_millis(),
                    peer
                );
                let _ = client.write_all(&snapshot::jpeg_response(&jpeg));
                let _ = client.flush();
                return Ok(());
            }
            Err(e) => info!(
                "snapshot {}:{} unavailable ({}), falling back to the media stream (peer {})",
                multicast_ip, port, e, peer
            ),
        }
    }

    // --- Order: FCC first, multicast after ----------------------------------
    // The player's URL is the multicast one, but the picture must come from the
    // operator's unicast burst first (it starts at an I-frame, so the viewer gets
    // a picture immediately). The multicast is joined **when the burst is over**,
    // exactly like the reference implementation: joining earlier would pull two
    // full streams at once (the burst alone runs above real time) and the IPTV
    // link is the bottleneck on a router.
    let fcc_server = parse_fcc(query);
    let handover_mode = parse_handover_mode(query);

    // Size the client's **send** buffer before anything is written to it: this
    // socket is what the rx thread feeds on the single-viewer direct path, and a
    // full buffer there is what makes the engine drop frames it has already
    // received. A stock `net.core.wmem_max` caps a plain request at ~208 KB —
    // about 180 ms of a 9.37 Mbps stream — so a player that stops reading for a
    // moment longer than that (WiFi jitter, decoder hiccup, its own buffer
    // refill) used to lose frames; the reference implementation survives because
    // its per-client buffer is far larger. Read the granted size back and log it.
    match iface::set_socket_buffer(
        client.as_raw_fd(),
        iface::BufferKind::Send,
        SEND_BUFFER_BYTES,
    ) {
        Ok((got, forced)) => iface::log_socket_buffer(
            &format!("client {}", peer_addr),
            iface::BufferKind::Send,
            SEND_BUFFER_BYTES,
            got,
            forced,
        ),
        Err(e) => warn!("SO_SNDBUF on the client socket failed: {}", e),
    }

    // Frame the streamed TS body as close-delimited (RFC 7230 §3.3.3): a
    // response without Content-Length and without Transfer-Encoding is legal
    // only when the server closes the connection to mark the end of body.
    // keep-alive + no framing is ambiguous; browser fetch/MediaSource stacks
    // reject such responses even when curl/VLC tolerate them (console player
    // reported errors on otherwise healthy /rtp streams). The raw TS keeps
    // flowing until teardown closes the socket, which curl/VLC still read as
    // a normal endless stream.
    //
    // While the snapshot feature is on, the media response also advertises it
    // (`X-Snapshot: supported`) so a player can discover support without paying
    // for a picture request that this server would refuse.
    let mut headers: Vec<u8> = b"HTTP/1.1 200 OK\r\n\
                   Content-Type: video/mp2t\r\n\
                   Cache-Control: no-cache\r\n\
                   Connection: close\r\n\
                   X-Forwarded-By: OmniIPTV-Engine/1.0\r\n"
        .to_vec();
    if registry.snapshot_enabled() {
        headers.extend_from_slice(snapshot::SUPPORTED_HEADER.as_bytes());
    }
    headers.extend_from_slice(b"\r\n");

    // With `?fcc=` the response has to go out before the burst starts. Without
    // it the historical order is kept (join first) so a rejected join can still
    // answer 503 instead of a bare disconnect.
    // One FCC burst per channel at a time. HTTP clients retry and open
    // parallel connections; each burst is a separate FMT 2 plus an
    // above-realtime unicast pull that competes with the multicast on the same
    // uplink (and with other viewers). A second connection joins the plain
    // multicast instead of firing a duplicate burst.
    const FCC_CLAIM_TTL: Duration = Duration::from_secs(30);
    let mut fcc_server = fcc_server;
    let mut fcc_claimed = false;
    if fcc_server.is_some() {
        if registry.try_claim_fcc(&key, FCC_CLAIM_TTL) {
            fcc_claimed = true;
        } else {
            info!(
                "FCC {}:{} already active for another connection — peer {} joins plain multicast",
                multicast_ip, port, peer
            );
            fcc_server = None;
        }
    }

    let mut fcc_session: Option<fcc::Session> = None;
    let mut fcc_started_at: Option<std::time::Instant> = None;
    if fcc_server.is_some() {
        client.write_all(&headers)?;
        let _ = client.flush();
    }

    if let Some(server) = fcc_server {
        // `miface` was moved into the channel key; its interface is the natural
        // fallback for single-IPTV setups (one NIC carries both).
        let iface = fcc_iface
            .clone()
            .or_else(|| key.interface.clone())
            .filter(|s| !s.trim().is_empty());
        match fcc::Session::start(multicast_ip, port, server, iface.as_deref()) {
            Ok(sess) => {
                info!(
                    "FCC start {}:{} egress {} (server {}, local port {})",
                    multicast_ip,
                    port,
                    iface.as_deref().unwrap_or("default route"),
                    server,
                    sess.local_port()
                );
                // Make the viewer visible on /status *now*: the burst has not
                // delivered anything yet, so without this row the panel showed
                // nothing for the whole burst (see `FccPending`).
                registry.mark_fcc_pending(&key, peer_addr);
                // The burst is **not** played here: the multicast is joined
                // first (in "hold" mode) so the handover has live sequence
                // numbers to rendezvous with while the burst catches up. See
                // `channel::Handover` for why joining after the burst can only
                // ever produce a ~0.4 s hole.
                fcc_session = Some(sess);
                fcc_started_at = Some(std::time::Instant::now());
                registry.note_fcc_start();
            }
            Err(e) => {
                warn!(
                    "FCC request for {}:{} failed ({}), using plain multicast",
                    multicast_ip, port, e
                );
                if fcc_claimed {
                    registry.release_fcc_claim(&key);
                    fcc_claimed = false;
                }
            }
        }
    }

    // Subscribe -joins the group if we are the first viewer of this channel,
    // otherwise reuses the shared receiver (one IGMP join per channel). Offer
    // a dup of our TCP socket so a sole viewer can later be switched to the
    // single-viewer direct path (rx → socket, no pipe hop). The registry
    // consumes/closes the fd on every outcome; a dup failure only loses that
    // optimization — the shared pipe fan-out still works.
    let dup_fd = unsafe { libc::dup(client.as_raw_fd()) };
    let duped = if dup_fd >= 0 {
        Some(unsafe { OwnedFd::from_raw_fd(dup_fd) })
    } else {
        None
    };
    // Sole-viewer direct streaming bypasses the pipe, so the splice loop's
    // stream guard cannot see its bytes; the rx thread reports bytes accepted
    // by the client's socket through this counter instead.
    let direct_progress = Arc::new(AtomicU64::new(0));
    // With `?fcc=` the join happens **before** the burst plays: the handover
    // rendezvous needs the multicast's live sequence numbers while the burst is
    // still catching up, and the subscriber is created in "hold" mode so not one
    // multicast frame reaches the client before the burst has caught up with it.
    let subscription = if fcc_session.is_some() {
        registry.subscribe_direct_hold(
            &key,
            peer_addr,
            duped,
            handover_mode == HandoverMode::Live,
            Some(direct_progress.clone()),
        )
    } else {
        match duped {
            Some(fd) => {
                registry.subscribe_direct(&key, peer_addr, fd, Some(direct_progress.clone()))
            }
            None => registry.subscribe(&key, peer_addr),
        }
    };
    let handover = subscription.as_ref().ok().and_then(|s| s.handover());
    let subscription = match subscription {
        Ok(sub) => sub,
        Err(e) => {
            // Rejections are otherwise invisible in the log (they were only
            // inferable from caps being pinned at their limits). Log them so
            // saturation / join failures are directly observable.
            warn!(
                "rtp subscribe {}:{} rejected (peer {}): {} (active channels={}, subscriptions={})",
                multicast_ip,
                port,
                peer,
                e,
                registry.channel_count(),
                registry.subscription_count()
            );
            if fcc_server.is_some() {
                // The 200 is already on the wire (the burst needed it), so this
                // can only be a disconnect; the player will retry. Stop the
                // operator's unicast feed and drop the FCC state first.
                if let Some(sess) = fcc_session.take() {
                    if sess.should_terminate() {
                        sess.send_term(0);
                    }
                }
                registry.clear_fcc_pending(&key);
                registry.set_fcc_phase(&key, 0);
                if fcc_claimed {
                    registry.release_fcc_claim(&key);
                }
                if let Some(started) = fcc_started_at {
                    registry.note_fcc_result(
                        false,
                        false,
                        true,
                        started.elapsed().as_millis() as u64,
                    );
                }
                let _ = client.shutdown(std::net::Shutdown::Both);
                return Ok(());
            }
            let msg = format!(
                "HTTP/1.1 503 Service Unavailable\r\n\r\nIGMP join failed: {}",
                e
            );
            let _ = client.write_all(msg.as_bytes());
            return Ok(());
        }
    };

    if fcc_server.is_none() {
        client.write_all(&headers)?;
        let _ = client.flush();
    }

    // Headers are on the wire: arm the single-viewer direct path if this
    // subscriber got one (no-op under the shared pipe fan-out). With `?fcc=`
    // this is safe *before* the burst because the subscriber is in "hold" mode:
    // the rx thread keeps dropping multicast frames until the handover
    // rendezvous, so no multicast byte can overtake the unicast burst.
    subscription.mark_direct_ready();

    // --- FCC: play the burst, then hand over on the sequence rendezvous ------
    // The multicast is already joined (in "hold" mode). The burst plays until
    // the unicast delivery progress reaches the multicast frame right after it
    // (`channel::Handover`), at which point the held frames continue the
    // client's stream with no gap and no duplicate. Every other exit — the
    // server stops early, a rate collapse, the 3 s cap — falls back to a
    // deadline handover and reports the residual hole in the summary line.
    if let Some(sess) = fcc_session.take() {
        let (outcome, sess) = fcc_prelude(
            sess,
            multicast_ip,
            port,
            None,
            client.as_raw_fd(),
            &peer,
            &registry,
            &key,
            handover.as_ref(),
        );
        if outcome == FccOutcome::ClientGone {
            registry.clear_fcc_pending(&key);
            registry.set_fcc_phase(&key, 0);
            if fcc_claimed {
                registry.release_fcc_claim(&key);
            }
            if let Some(started) = fcc_started_at {
                registry.note_fcc_result(false, false, true, started.elapsed().as_millis() as u64);
            }
            // Stop the operator's unicast feed as well: the client is gone, and
            // leaving the FCC server pushing a burst at a closed socket keeps
            // the uplink double-pulled (and the next connection may be refused).
            if sess.should_terminate() {
                sess.send_term(0);
                info!(
                    "FCC {}:{} termination (FMT5 seqn=0) sent after client {} left during FCC — \
                     releasing the operator's unicast feed",
                    multicast_ip, port, peer
                );
            }
            info!(
                "stream {}:{} client {} left during FCC",
                multicast_ip, port, peer
            );
            return Ok(());
        }
        // The burst may have ended (server stopped / rate collapsed) before the
        // rendezvous: keep feeding its tail until the multicast catches up.
        let mut tail_packets = 0u64;
        if let Some(h) = &handover {
            tail_packets = fcc_handover_wait(
                &sess,
                h,
                client.as_raw_fd(),
                multicast_ip,
                port,
                registry.fcc_traffic(&key).as_ref(),
            );
        }
        // Publish the final FCC phase only now: 3 when the client really is on
        // multicast (server sync, seamless rendezvous, or a flushed forced
        // hand-over / re-anchor), 4 only when the operator refused/failed and
        // the channel falls back to plain multicast.
        let end_phase = fcc_end_phase(
            sess.state(),
            handover.as_ref().is_some_and(|h| h.met()),
            handover.as_ref().is_some_and(|h| h.released() || h.armed()),
        );
        registry.set_fcc_phase(&key, end_phase);
        // Aggregate FCC diagnostics: one final outcome per started burst.
        if let Some(started) = fcc_started_at {
            registry.note_fcc_result(
                handover.as_ref().is_some_and(|h| h.met()),
                end_phase == 4,
                false,
                started.elapsed().as_millis() as u64,
            );
        }
        // The burst is over (handed over / refused): let the next connection
        // use FCC again while this one keeps watching the multicast.
        if fcc_claimed {
            registry.release_fcc_claim(&key);
        }
        // Tell the operator's FCC server where we are: the sequence the client's
        // stream **really** continues at — the first frame the hand-off flush
        // handed over (see [`term_stop_seq`]; the reference's "first multicast
        // sequence + 2" is only the fallback when no flush was observed). seqn 0 =
        // "force" only when it is not observable. The unicast socket is closed
        // right after this block, which also stops a server that ignores the
        // message. Both facts are logged: an operator unicast that keeps running
        // competes with the multicast for the IPTV uplink, and that shows up as
        // holes in the buffered multicast.
        if sess.should_terminate() {
            let seqn = handover.as_ref().map(|h| term_stop_seq(h)).unwrap_or(0);
            sess.send_term(seqn);
            info!(
                "FCC {}:{} termination (FMT5 seqn={}) sent, unicast socket closed — the operator's \
                 relay should stop here (it would otherwise double-pull with the multicast)",
                multicast_ip, port, seqn
            );
        }
        if let Some(h) = &handover {
            let term_seqn = term_stop_seq(h);
            // Cross-check the sequence rendezvous against the media clock: the
            // mechanism assumes both feeds number the **same content timeline**,
            // and an operator that re-stamps the unicast RTP sequence numbers
            // would make the arm fire at the wrong content position — bytes stay
            // "continuous" while the picture jumps (花屏 with no visible gap).
            // The 90 kHz timestamp is content-derived, so this tells them apart.
            match h.ts_gap_ms() {
                Some(ms) if ms.abs() > 200 => warn!(
                    "FCC {}:{} handover: the sequence rendezvous aligned a DIFFERENT content \
                     position — burst vs multicast media clock differ by {} ms (expected about one \
                     frame, ~40 ms); the operator is likely re-stamping the unicast RTP sequence \
                     numbers, so the switch needs timestamp alignment",
                    multicast_ip, port, ms
                ),
                Some(ms) => info!(
                    "FCC {}:{} handover: content alignment ok — burst vs multicast media clock \
                     differ by {} ms",
                    multicast_ip, port, ms
                ),
                None => {}
            }
            if h.met() {
                info!(
                    "FCC {}:{} handover: SEAMLESS — the multicast frame right after the burst's last \
                     one arrived while {} frames were held back ({} tail packets, term seqn {})",
                    multicast_ip,
                    port,
                    h.held_drops(),
                    tail_packets,
                    term_seqn
                );
            } else {
                let hole = h
                    .hole_packets()
                    .map(|packets| format!("{} packets", packets))
                    .unwrap_or_else(|| "unknown (no multicast frame seen)".to_string());
                warn!(
                    "FCC {}:{} handover: NOT seamless — the unicast never reached the buffered \
                     content; the player loses {} ({} tail packets, {} frames held, term seqn {}); \
                     it resumes at the next I-frame",
                    multicast_ip,
                    port,
                    hole,
                    tail_packets,
                    h.held_drops(),
                    term_seqn
                );
            }
        }
    }

    // The multicast is live now: drop the "FCC pending" row so the ordinary
    // channel row (with its own `fcc` phase) takes over.
    registry.clear_fcc_pending(&key);

    info!(
        "streaming {}:{} to client via shared channel (peer {})",
        multicast_ip, port, peer
    );

    // Consume the private pipe ->TCP (kernel zero-copy splice).
    let result = splice_pipe_to_tcp(
        subscription.rx_pipe_r.as_raw_fd(),
        client.as_raw_fd(),
        stream_guard,
        direct_progress,
        &format!("{}:{}", multicast_ip, port),
    );

    // subscription drops here ->unsubscribes from the channel.
    info!(
        "stream {}:{} session ended (peer {})",
        multicast_ip, port, peer
    );
    result
}

/// How the handover should treat the frames the burst did not deliver.
///
/// Selected per source with `?fcc=<ip>:<port>&fcc_handover=live|full`, so a
/// single build can compare both behaviours on the same box and channel:
/// * `full` (default) — hand the whole buffered backlog over: bit-exact when the
///   player can hold it, with the catch-up watchdog as the safety net;
/// * `live` — never ask the player to catch up: keep only the newest
///   [`channel::HANDOVER_CATCHUP_KEEP`] frames (aligned to a decodable frame)
///   and drop the rest. For this operator the burst always stops 0.4–1.3 s short
///   of the live edge, so `full` asks the player to absorb >1 MB on every zap;
///   `live` trades that for one short jump and keeps the stream flowing for
///   players that cannot buffer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverMode {
    /// Buffer everything the multicast holds and hand it over (default).
    Full,
    /// Jump straight to the live edge on the first held frame.
    Live,
}

/// `?fcc_handover=full|live` (absent or unknown → [`HandoverMode::Full`]).
fn parse_handover_mode(query: Option<&str>) -> HandoverMode {
    let Some(query) = query else {
        return HandoverMode::Full;
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("fcc_handover") {
            continue;
        }
        return match value.trim().to_ascii_lowercase().as_str() {
            "live" | "jump" => HandoverMode::Live,
            _ => HandoverMode::Full,
        };
    }
    HandoverMode::Full
}

/// `?fcc=<ip>:<port>` → the operator's FCC server address.
///
/// Accepts the raw colon and the percent-encoded `%3A` spelling (playlists and
/// players differ), ignores every other query parameter, and never fails hard:
/// an unparseable value simply means "no FCC, plain multicast".
/// Read one percent-tolerant query value (e.g. `fcc_iface=eth1`).
fn parse_query_value(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let Some((k, value)) = pair.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn parse_fcc(query: Option<&str>) -> Option<SocketAddr> {
    let query = query?;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("fcc") {
            continue;
        }
        let value = value.replace("%3A", ":").replace("%3a", ":");
        let (ip, port) = value.trim().rsplit_once(':')?;
        let ip: Ipv4Addr = ip.trim().parse().ok()?;
        let port: u16 = port.trim().parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some(SocketAddr::from(SocketAddrV4::new(ip, port)));
    }
    None
}

/// How long the handover keeps the unicast tail alive while waiting for the
/// multicast to become the continuation of the client's stream.
///
/// The wait is only as long as the unicast needs to reach the **oldest buffered
/// frame** (the reference implementation's frozen `mcast_first_seq`): in the field
/// that was ~150 frames behind, and the trickle closes it in ~300 ms. A slower
/// trickle or a deeper start needs more, and the client is being fed the whole
/// time, so the window is generous — the alternative (giving up early) is exactly
/// the 花屏 this exists to prevent.
///
/// 2026-12-11 (field feedback): raised from 3 s — the residual-hole line fired on
/// several channels and showed as light 花屏 right after the handover, so give a
/// slow trickle more room to close the gap (the FMT4 sync path exits earlier).
const HANDOVER_WAIT: Duration = Duration::from_millis(4000);

/// Consecutive collapsed rate windows before the burst is declared over.
/// A single slow window is a scheduler/reorder hiccup, not the end of the burst.
const RATE_COLLAPSE_SAMPLES: u32 = 2;

/// How long the session waits for the rx thread to publish the hand-over flush.
///
/// The verdict lines and the FMT5 stop sequence are based on the frame the flush
/// really handed over ([`Handover::flush_first_seq`]); reading that before the
/// flush ran would silently fall back to a derived guess. The flush itself is
/// immediate (it only queues frames into `pending`), so this is a race guard,
/// not a real wait.
const HANDOVER_RELEASE_SETTLE: Duration = Duration::from_millis(80);

/// How many frames a burst may consume before its first random-access frame and
/// still count as "starts on an I-frame".
///
/// PSI and the tail of the access unit that was already in flight are normal
/// (about one frame); a burst that starts mid-GOP shows its first
/// `random_access_indicator` up to a whole GOP later — ~800–1600 frames at the
/// field's ~820 frames/s — so 20 separates the two cleanly.
const BURST_IFRAME_GRACE_FRAMES: u64 = 20;

/// Continuity of the FCC unicast burst **as it arrives**, plus where its first
/// decodable frame is.
///
/// The burst is plain UDP with no retransmission and no FEC, and it shares the
/// IPTV uplink with the multicast join that is being pulled at the same time, so
/// a packet lost on the way is the one defect that turns into 花屏 at a zap
/// while leaving no trace anywhere else: every other counter describes what *the
/// engine* dropped (`non-TS` / `slower-node` / `backpressure`), never what the
/// network dropped. A gap counted here is content the player never receives.
///
/// The random-access position answers the other half of the same question: a
/// burst that does not start on an I-frame hands the decoder references it never
/// got, so the picture is garbage for up to one GOP — indistinguishable from
/// packet loss in a player's own log.
#[derive(Debug, Default)]
struct BurstContinuity {
    /// Media frames that passed the TS gate and were offered to the client.
    forwarded: u64,
    /// Highest RTP sequence forwarded so far (`None` before the first frame).
    last_seq: Option<u16>,
    /// Jumps forward of more than one sequence number (upstream loss).
    gaps: u64,
    /// Packets missing across those gaps (`sum(jump - 1)`).
    missing: u64,
    /// Frames that repeated or arrived older than the high-water mark.
    dups: u64,
    /// Forwarded-frame index (1-based) and sequence of the first gap.
    first_gap_at: Option<u64>,
    first_gap_seq: Option<u16>,
    /// Forwarded-frame index of the first frame carrying a TS
    /// `random_access_indicator` (the burst's first I-frame).
    first_ra_at: Option<u64>,
}

impl BurstContinuity {
    /// Record one media frame that passed the TS gate.
    ///
    /// Counted **independently of the client write**, so a gap here means "never
    /// arrived upstream", while a frame a full client socket refused stays
    /// visible in the separate `backpressure` counter. The high-water mark never
    /// moves backwards, so a re-ordered datagram cannot turn the next in-order
    /// frame into a phantom gap.
    fn note(&mut self, seq: u16, random_access: bool) {
        self.forwarded = self.forwarded.saturating_add(1);
        if self.first_ra_at.is_none() && random_access {
            self.first_ra_at = Some(self.forwarded);
        }
        let Some(prev) = self.last_seq else {
            self.last_seq = Some(seq);
            return;
        };
        match seq.wrapping_sub(prev) as i16 {
            0 => self.dups = self.dups.saturating_add(1),
            d if d > 0 => {
                if d > 1 {
                    self.gaps = self.gaps.saturating_add(1);
                    self.missing = self.missing.saturating_add((d - 1) as u64);
                    if self.first_gap_at.is_none() {
                        self.first_gap_at = Some(self.forwarded);
                        self.first_gap_seq = Some(seq);
                    }
                }
                self.last_seq = Some(seq);
            }
            // Older than the high-water mark: duplicate or re-ordered, not a
            // hole — and it must not move the reference backwards.
            _ => self.dups = self.dups.saturating_add(1),
        }
    }

    /// One INFO line (always) plus the WARNs that name the network/operator as
    /// the cause when there is one. `phase` is `burst` or `burst tail`.
    fn report(&self, ip: Ipv4Addr, port: u16, phase: &str) {
        let ra = match self.first_ra_at {
            Some(at) => format!("frame {} of {}", at, self.forwarded),
            None if self.forwarded > 0 => format!(
                "NONE observed in {} frames (this stream may not set the flag)",
                self.forwarded
            ),
            None => "none (no media forwarded)".to_string(),
        };
        info!(
            "FCC {}:{} {} continuity: {} media frames forwarded, {} sequence gaps ({} packets \
             missing), {} duplicate/out-of-order, first random-access (I-frame) at {}",
            ip, port, phase, self.forwarded, self.gaps, self.missing, self.dups, ra
        );
        if self.gaps > 0 {
            warn!(
                "FCC {}:{} {} lost {} packets upstream in {} gap(s) (first at frame {} of {}, seq \
                 {}): the player receives those holes and shows them as 花屏 until the next \
                 I-frame — this is the network/operator side, the engine forwarded everything \
                 that arrived",
                ip,
                port,
                phase,
                self.missing,
                self.gaps,
                self.first_gap_at.unwrap_or(0),
                self.forwarded,
                self.first_gap_seq
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "?".to_string())
            );
        }
        if let Some(at) = self.first_ra_at {
            if at > BURST_IFRAME_GRACE_FRAMES {
                warn!(
                    "FCC {}:{} {} did NOT start on an I-frame: the first random-access frame is \
                     frame {} of {} — the decoder is handed references it never received, so the \
                     first GOP after the zap is visibly corrupt",
                    ip, port, phase, at, self.forwarded
                );
            }
        }
    }
}

/// Ask the kernel for this much **send** buffer on every client socket.
///
/// This is the buffer that decides whether a momentary player stall costs
/// frames: the rx thread writes with `MSG_DONTWAIT` and a full buffer used to
/// mean "drop this frame". 8 MB ≈ 7 s of a 9.37 Mbps stream, i.e. enough that
/// only a client that has genuinely stopped reading ever forces a drop.
const SEND_BUFFER_BYTES: u32 = 8 * 1024 * 1024;

/// Consecutive quiet polls (40 ms each) after which the tail counts as exhausted
/// — waiting longer would only delay the switch without feeding the player.
/// The field's trickle pauses in bursts, so this is deliberately a few hundred ms.
const HANDOVER_SILENT_POLLS: u32 = 12;

/// How the FCC unicast phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FccOutcome {
    /// Unicast phase over (switched, refused or timed out): splice multicast.
    Multicast,
    /// The player disconnected while the unicast burst was playing.
    ClientGone,
}

/// First multicast sequence number the client's stream continues at — the value
/// the FMT5 termination carries.
///
/// The rx thread publishes the frame the hand-off flush really handed over
/// ([`Handover::flush_first_seq`]); only while that is still unknown (a deadline
/// release that never flushed, or no multicast frame at all) fall back to the
/// reference implementation's "first multicast sequence + 2".
///
/// `first() + 2` alone is wrong whenever the flush does not skip exactly two
/// frames: in the field a rendezvous that started **on** the buffered head made
/// the engine tell the operator to keep relaying two frames past the switch
/// point (`seqn=52886` while the client's next frame was `52884`).
fn term_stop_seq(handover: &Handover) -> u16 {
    handover
        .flush_first_seq()
        .or_else(|| handover.first().map(|s| s.seq.wrapping_add(2)))
        .unwrap_or(0)
}

/// Wait (bounded) for the rx thread to finish the hand-over flush.
///
/// The verdict lines and the FMT5 stop sequence are read after this: the flush
/// publishes its first frame and only then `released`, and a report written
/// before the flush ran would silently state a derived guess instead of the real
/// switch point. The flush only queues frames, so this returns in ~1 ms in
/// practice — it is a race guard, not a wait for the player.
fn settle_release(handover: &Arc<Handover>) {
    let settle = Instant::now() + HANDOVER_RELEASE_SETTLE;
    while !handover.released() && Instant::now() < settle {
        thread::sleep(Duration::from_millis(2));
    }
}

/// One delivery-rate sample: update the observed peak, count consecutive
/// collapsed windows and report whether the burst is confirmed over.
///
/// Pure logic so the decision can be unit-tested without sockets: the burst's
/// real peak is learned from incoming data, and a single slow window (scheduler
/// hiccup, reorder gap) must not end the unicast phase.
fn rate_collapse_step(bps: f64, peak: f64, slow: u32) -> (f64, u32, bool) {
    let peak = peak.max(bps);
    let slow = if peak > 0.0 && bps < peak * fcc::RATE_MIN_RATIO {
        slow.saturating_add(1)
    } else {
        0
    };
    (peak, slow, slow >= RATE_COLLAPSE_SAMPLES)
}

/// Final `/status` FCC phase. Only a received sync notification or a completed
/// (seamless) rendezvous means the client is actually on the multicast group;
/// a unicast phase that ended on a deadline / rate collapse must not be
/// reported as "multicast" while the player is still frozen.
fn fcc_end_phase(state: fcc::State, rendezvous_met: bool, released: bool) -> u8 {
    // The client is on the multicast stream once the rx thread has flushed the
    // hand-over (released), or the server confirmed the sync (Multicast), or
    // the rendezvous was the arithmetic continuation. A forced arm that the rx
    // thread already flushed (possibly via re-anchor) is also "on multicast" —
    // reporting 4 ("refused") there made the panel show a failed FCC forever
    // after a perfectly working switch.
    if state == fcc::State::Multicast || rendezvous_met || released {
        3
    } else {
        4
    }
}

/// Run the FCC unicast phase, forwarding media to the client until the
/// multicast feed has caught up with it.
///
/// The multicast join happened before this call, in **hold** mode: the rx thread
/// is already receiving the group but drops every frame until the rendezvous, so
/// nothing from the two streams can interleave at the client. While the burst
/// plays, each forwarded frame publishes its RTP sequence to `handover`; the rx
/// thread arms the subscriber the moment a multicast frame turns out to be the
/// exact continuation of that progress, and this function then stops the unicast
/// immediately — that is the seamless switch (see [`crate::channel::Handover`]).
fn fcc_prelude(
    mut sess: fcc::Session,
    mcast_ip: Ipv4Addr,
    mcast_port: u16,
    // Receive end of the channel's subscription pipe when the multicast has
    // already been joined (only then is there anything to discard). The FCC path
    // holds frames inside the rx thread instead, so it passes `None`.
    pipe_r: Option<libc::c_int>,
    tcp_fd: libc::c_int,
    peer: &str,
    registry: &Arc<ChannelRegistry>,
    key: &ChannelKey,
    handover: Option<&Arc<crate::channel::Handover>>,
) -> (FccOutcome, fcc::Session) {
    // Publish the phase for /status: this is what makes the "stream format" of a
    // channel visibly change (FCC 单播起播 → 已切组播) while it keeps playing.
    registry.set_fcc_phase(key, 1);
    // Byte counters for the playback-traffic ledger: during a zap the picture
    // comes from this operator unicast feed, so without these the panel would
    // report ~0 播放 RX/TX for the very seconds the viewer waits for a picture.
    let traffic = registry.fcc_traffic(key);
    let mut announced_unicast = false;
    // Datagrams that looked like media but carried no 188-aligned MPEG-TS.
    let mut non_media = 0u64;
    // Media datagrams from an FCC node other than the locked one.
    let mut foreign = 0u64;
    // Frames dropped because the player temporarily stopped reading.
    let mut backpressure = 0u64;
    // Continuity of the burst as it arrives (upstream loss / duplicated
    // datagrams) and where its first decodable frame is — see [`BurstContinuity`].
    let mut continuity = BurstContinuity::default();
    // **Order the burst before it reaches the player.** The unicast feed can
    // deliver a packet *late* (a redirect chain leaves two nodes pushing and the
    // network can reorder), and writing it in arrival order puts the player's TS
    // stream out of order — the decoder sees a continuity break and throws the
    // access unit away: 花屏 until the next I-frame. The multicast path has had
    // this window from the start; the burst path did not, which is exactly the
    // "the same streams, only this engine shows it" difference the field
    // reported — and why only the high-bitrate channels suffer (one late packet
    // costs a whole, much larger access unit there).
    // 2026-10-04 field log: every affected hand-over reported `missing N` **equal
    // to** `duplicate N` (1/1, 3/3, 5/5) — those packets were late, not lost.
    let mut reorder = crate::channel::ReorderWindow::new();
    // Frames the window could never place (older than the window).
    let mut late_dropped = 0u64;
    // Signaling address of every FCC node we have heard from (accept/redirect
    // datagrams carry it as their source), so a losing node can be told to stop.
    let mut node_signal: std::collections::HashMap<std::net::Ipv4Addr, std::net::SocketAddr> =
        std::collections::HashMap::new();
    // Nodes already terminated (each loser once), and the media-datagram counter
    // that paces the sweep — the chain can deliver the loser's first datagram a
    // few hundred packets after the winner's.
    let mut stopped_nodes: Vec<std::net::Ipv4Addr> = Vec::new();
    let mut since_loser_sweep = 0u32;
    let mut buf = vec![0u8; 2048];
    let devnull = unsafe {
        libc::open(
            b"/dev/null\0".as_ptr() as *const libc::c_char,
            libc::O_WRONLY,
        )
    };
    let started = Instant::now();
    let sync_deadline = started + fcc::SYNC_TIMEOUT;
    // Phase deadline: first the answer to our request, then the first media
    // packet (a longer window, see MEDIA_WAIT), then the sync notification.
    let mut deadline = started + fcc::SIGNALING_TIMEOUT;
    let mut awaiting_media = false;
    // When the last unicast media datagram was forwarded.
    let mut last_media_at: Option<Instant> = None;
    // When the first media arrived (drives the unicast cap).
    let mut first_media_at: Option<Instant> = None;
    // Bytes received from the locked node inside the current rate sample.
    let mut sample_start = started;
    let mut sample_bytes = 0u64;
    // Observed burst peak (bits/s) and consecutive collapsed windows. The FMT 3
    // `speed_after_sync_bps` is only the operator's declared rate: on ZTE
    // platforms it does not describe the burst actually delivered, so anchoring
    // the collapse test on it ended the unicast phase right after the player's
    // first picture and stranded the handover rendezvous.
    let mut peak_bps = 0.0f64;
    let mut slow_samples = 0u32;
    // Why the unicast phase ended (for the summary line).
    let mut end_reason = "phase deadline";
    let mut outcome = FccOutcome::Multicast;
    /// Set the moment the rx thread reports the multicast frame that continues
    // the burst's progress (the seamless switch point).
    let mut handover_armed = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            match sess.state() {
                fcc::State::Requested => info!(
                    "FCC {}:{} no response from {} within {:?}, using multicast",
                    mcast_ip,
                    mcast_port,
                    sess.server(),
                    fcc::SIGNALING_TIMEOUT
                ),
                fcc::State::UnicastPending => warn!(
                    "FCC {}:{} accepted by {} but no unicast media within {:?} \
                     ({} probes sent, local port {}), using multicast",
                    mcast_ip,
                    mcast_port,
                    sess.server(),
                    fcc::MEDIA_WAIT,
                    sess.probes(),
                    sess.local_port()
                ),
                _ => {}
            }
            break;
        }
        // While waiting for the burst, keep poking the media port: a single
        // zero-length datagram is what makes some servers start pushing.
        sess.reprobe();
        // The server accepted: switch from the "answer" window to the longer
        // "first packet" window (the burst can take a moment to start when the
        // server redirected us to a media node).
        if !awaiting_media && sess.state() == fcc::State::UnicastPending {
            awaiting_media = true;
            deadline = Instant::now() + fcc::MEDIA_WAIT;
        }
        // Burst finished? The unicast feed is finite: once it has caught up with
        // the live edge the server stops pushing and waits for us to move to the
        // multicast. The explicit FMT 4 notification does not always arrive, so a
        // gap in the media means "switch now" — otherwise we sit here until the
        // sync deadline while the player starves and disconnects.
        if sess.state() == fcc::State::UnicastActive {
            // Production hand-overs keep a genuinely healthy unicast in charge
            // for a minimum dwell. Before this gate opens the multicast feed is
            // held (covered duplicates are discarded); once it opens the normal
            // sequence rendezvous decides the exact switch frame.
            if let (Some(first), Some(h)) = (first_media_at, handover) {
                if !h.soak_ready() && now.duration_since(first) >= fcc::UNICAST_SOAK {
                    h.open_handover_gate();
                    info!(
                        "FCC {}:{} unicast healthy for {:?} — hand-over gate open, \
                         waiting for the multicast rendezvous",
                        mcast_ip,
                        mcast_port,
                        now.duration_since(first)
                    );
                }
            }
            // Delivery-rate check: the burst is over when the server stops
            // feeding us at burst speed. Field log: after ~2 s it keeps
            // *trickling* (~3 Mbps against a 9.2 Mbps stream) instead of
            // stopping, so the gap check below never fires and the session sat
            // until the 15 s sync deadline while the player starved.
            //
            // Anchor on the **observed** peak and require two consecutive
            // collapsed windows. rtp2httpd decides this from incoming data and
            // the FMT 4 sync notification, never from the declared rate in the
            // server response; using `speed_after_sync()` as an absolute target
            // made a mislabelled ZTE response end the unicast phase immediately
            // after the player's first picture, before the rendezvous could arm.
            let sample_elapsed = now.duration_since(sample_start);
            if sample_elapsed >= fcc::RATE_SAMPLE {
                let bps = sample_bytes as f64 * 8.0 / sample_elapsed.as_secs_f64();
                let (peak, slow, collapsed) = rate_collapse_step(bps, peak_bps, slow_samples);
                peak_bps = peak;
                slow_samples = slow;
                if collapsed {
                    end_reason = "burst caught up";
                    info!(
                        "FCC {}:{} unicast rate fell to {:.2} Mbps (observed peak {:.2} Mbps, \
                         {} consecutive slow windows) — burst caught up, switching to multicast",
                        mcast_ip,
                        mcast_port,
                        bps / 1_000_000.0,
                        peak_bps / 1_000_000.0,
                        slow_samples
                    );
                    break;
                }
                sample_start = now;
                sample_bytes = 0;
            }
            // Hard cap: FCC is a startup accelerator, not a permanent feed.
            if let Some(first) = first_media_at {
                if now.duration_since(first) >= fcc::UNICAST_MAX {
                    end_reason = "unicast cap";
                    info!(
                        "FCC {}:{} unicast cap reached ({:?}, {} packets) — switching to multicast",
                        mcast_ip,
                        mcast_port,
                        now.duration_since(first),
                        sess.unicast_packets
                    );
                    break;
                }
            }
            if let Some(last) = last_media_at {
                if now.duration_since(last) >= fcc::BURST_END_GAP {
                    end_reason = "burst ended";
                    info!(
                        "FCC {}:{} unicast burst ended ({} ms without media, {} packets) — \
                         switching to multicast",
                        mcast_ip,
                        mcast_port,
                        now.duration_since(last).as_millis(),
                        sess.unicast_packets
                    );
                    break;
                }
            }
        }

        let wait_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(1000) as libc::c_int;
        // While the burst is playing, never sleep past the burst-end gap: the
        // poll timeout is the detection latency for "the server stopped".
        let wait_ms = if sess.state() == fcc::State::UnicastActive {
            wait_ms.min(fcc::BURST_END_GAP.as_millis() as libc::c_int)
        } else {
            wait_ms
        };
        let mut fds = [
            libc::pollfd {
                fd: sess.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            // The FCC path joins the multicast *after* the burst, so there may be
            // no pipe to drain at all (poll ignores negative fds).
            libc::pollfd {
                fd: pipe_r.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: tcp_fd,
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, wait_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        // Player gone? Video clients send nothing during playback, so a
        // readable client socket almost always means EOF.
        if fds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            && client_gone(tcp_fd)
        {
            end_reason = "player closed";
            outcome = FccOutcome::ClientGone;
            break;
        }
        // Drop multicast data that arrives before the switch point (nothing to
        // drop when the join has not happened yet).
        if fds[1].revents & libc::POLLIN != 0 {
            if let Some(fd) = pipe_r {
                discard_pipe(fd, devnull);
            }
        }
        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // Drain every datagram that is ready: the burst arrives faster than
        // real time, so handling one per poll would build a backlog.
        loop {
            let (n, src) = match sess.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    debug!("FCC {}:{} socket read: {}", mcast_ip, mcast_port, e);
                    break;
                }
            };
            let src_ip = match src.ip() {
                std::net::IpAddr::V4(v4) => v4,
                _ => continue,
            };
            let action = sess.on_datagram(&buf[..n]);
            // Non-media datagrams (accept / redirect / sync) come **from** the node
            // that sent them: remember that address, it is where a "stop" for a
            // losing feed has to go.
            if !matches!(action, fcc::Action::ForwardMedia) {
                node_signal.insert(src_ip, src);
            }
            match action {
                fcc::Action::ForwardMedia => {
                    let before = sess.media_source();
                    // ---- stop a losing node before it costs us the line ----
                    // A redirect chain can leave two (or three) nodes pushing, and
                    // their feeds share the uplink: 2 × ~53 Mbps plus the multicast
                    // is more than the IPTV line carries, so the loss lands in
                    // **both** streams (2026-10-04: 21% of the burst *and* 22% of
                    // the multicast prefetch in the same second on a 4K channel —
                    // the same two-node chain on a 26 Mbps channel lost nothing).
                    // The loser's datagrams are dropped in software anyway; this
                    // also stops them from arriving.
                    since_loser_sweep = since_loser_sweep.saturating_add(1);
                    // Act on the **first** sign of a second node — that onset is
                    // exactly where the multicast lost its frames — and keep a slow
                    // sweep for one that appears late.
                    if sess.pushing_nodes_count() > 1 || since_loser_sweep >= 512 {
                        since_loser_sweep = 0;
                        if let Some(locked) = sess.media_source() {
                            for node in sess.pushing_nodes() {
                                if node == locked || stopped_nodes.contains(&node) {
                                    continue;
                                }
                                let Some(addr) = node_signal.get(&node).copied() else {
                                    continue;
                                };
                                sess.send_stop_to(addr, 0);
                                stopped_nodes.push(node);
                                info!(
                                    "FCC {}:{} told the extra feed {} ({}) to stop — it was pushing \
                                     alongside {} over the same uplink, and two bursts plus the \
                                     multicast exceed the line",
                                    mcast_ip, mcast_port, node, addr, locked
                                );
                            }
                        }
                    }
                    if !sess.accept_media(src_ip, n) {
                        // A slower (or stalled-elsewhere) node's feed: mixing it
                        // with the chosen one is what made decoders give up.
                        foreign = foreign.saturating_add(1);
                        continue;
                    }
                    let now_source = sess.media_source();
                    if before.is_none() {
                        info!(
                            "FCC {}:{} media from {} (a redirect chain can leave several nodes \
                             pushing; the fastest feed wins)",
                            mcast_ip, mcast_port, src
                        );
                    } else if now_source != before {
                        // A different node's feed can re-stamp the sequence space:
                        // start the window over instead of calling every one of its
                        // frames "late" forever.
                        reorder = crate::channel::ReorderWindow::new();
                        info!(
                            "FCC {}:{} switching feed to {} (source switch #{})",
                            mcast_ip,
                            mcast_port,
                            src,
                            sess.source_switches()
                        );
                    }
                    if !announced_unicast {
                        announced_unicast = true;
                        // Say what the burst actually is: the summary line alone
                        // ("N packets forwarded") could not explain a player that
                        // keeps giving up while packets clearly flow.
                        info!(
                            "FCC {}:{} first unicast datagram: {}",
                            mcast_ip,
                            mcast_port,
                            fcc::describe_datagram(&buf[..n])
                        );
                        registry.set_fcc_phase(key, 2);
                        registry.set_fcc_pending_phase(key, 2);
                    }
                    // Content-first gate, identical to the multicast rx thread:
                    // RTP whose payload is 188-aligned MPEG-TS, else a bare-TS
                    // datagram. Forwarding "everything that is not RTCP" (the
                    // previous behaviour) splices control/garbage bytes into the
                    // client's stream.
                    let Some(payload) = crate::channel::fcc_media_payload(&buf[..n]) else {
                        non_media = non_media.saturating_add(1);
                        deadline = sync_deadline;
                        continue;
                    };
                    // Order it before writing it (see `reorder` above). `Now` means
                    // the arrival was in order: the window does **not** hand the
                    // current frame back — the caller owns it (zero copy here, as in
                    // the multicast rx loop) — so it is written first, followed by
                    // whatever the window had held behind it.
                    let mut ready: Vec<(Option<RtpStamp>, std::borrow::Cow<'_, [u8]>)> = Vec::new();
                    match RtpStamp::parse(&buf[..n]) {
                        Some(stamp) => match reorder.feed(stamp, payload) {
                            crate::channel::ReorderFeed::Now(follow) => {
                                ready.push((Some(stamp), std::borrow::Cow::Borrowed(payload)));
                                ready.extend(
                                    follow
                                        .into_iter()
                                        .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                                );
                            }
                            crate::channel::ReorderFeed::Started(v)
                            | crate::channel::ReorderFeed::Released(v) => ready.extend(
                                v.into_iter()
                                    .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                            ),
                            crate::channel::ReorderFeed::Buffered => {}
                            crate::channel::ReorderFeed::Late => {
                                late_dropped = late_dropped.saturating_add(1);
                            }
                        },
                        // No RTP header (bare TS): nothing to order it by.
                        None => ready.push((None, std::borrow::Cow::Borrowed(payload))),
                    }
                    let mut client_gone = false;
                    for (stamp, bytes) in ready {
                        let bytes = bytes.as_ref();
                        // Hold the hand-over gate across write + progress
                        // publication. The rx thread takes the same gate before
                        // flushing, so it can only snapshot `delivered` after
                        // this write has finished and become visible.
                        let write_guard = handover.map(|h| h.lock_write());
                        if handover.is_some_and(|h| h.armed()) {
                            // The rx thread already armed: this frame belongs to
                            // the multicast hand-over, never write it twice.
                            handover_armed = true;
                            break;
                        }
                        // Continuity of what the **player** gets (the window has
                        // already put it in order): a gap here is real loss, not a
                        // late packet — the distinction the old arrival-order
                        // accounting could not make.
                        if let Some(s) = stamp {
                            // `is_restart_frame`: the TS random-access flag **or** a
                            // payload IDR. Asking only for the flag made this report say
                            // "first random-access (I-frame) at NONE observed" for the
                            // field's operator on 2026-10-04 — a stream that does carry
                            // IDRs, it just never flags them.
                            continuity.note(s.seq, is_restart_frame(bytes));
                        }
                        let delivered = match write_client(tcp_fd, bytes) {
                            Ok(true) => true,
                            // The player is not reading this instant: drop the frame,
                            // keep the session (see `write_client`).
                            Ok(false) => {
                                backpressure = backpressure.saturating_add(1);
                                false
                            }
                            Err(e) => {
                                end_reason = "player write failed";
                                debug!("FCC {}:{} client write: {}", mcast_ip, mcast_port, e);
                                outcome = FccOutcome::ClientGone;
                                client_gone = true;
                                break;
                            }
                        };
                        if delivered {
                            if let Some(t) = &traffic {
                                t.add_tx(bytes.len());
                            }
                        }
                        // Publish the delivered progress for the handover rendezvous.
                        // The rx thread compares every multicast frame against it and
                        // arms the subscriber on the exact continuation frame.
                        //
                        // Only a frame that really reached the client may advance it:
                        // publishing a **dropped** frame as delivered would make the
                        // rendezvous arm past content the player never received, and
                        // the flush (which only hands over sequences after the
                        // reference) would then skip exactly the frames that filled
                        // the hole. Anchoring on the last delivered frame lets the
                        // multicast backlog hand the missing content over instead.
                        if let Some(h) = handover {
                            // PSI travels on both feeds: remember what the burst
                            // carries, so a handover that lands mid-PSI-interval can
                            // still start the client with a program map.
                            h.note_psi(bytes);
                            if delivered {
                                if let Some(s) = stamp {
                                    h.set_delivered(s);
                                    h.note_delivered_video_clock(bytes);
                                }
                            }
                        }
                        let armed_now = handover.is_some_and(|h| h.armed());
                        drop(write_guard);
                        if armed_now {
                            // The multicast reached the continuation while this
                            // frame was in flight. It is now published as
                            // delivered; stop before offering the next one.
                            handover_armed = true;
                            break;
                        }
                    }
                    if client_gone || handover_armed {
                        break;
                    }
                    // Media is flowing: the remaining wait is for the sync
                    // notification (bounded), not for the request/media phases.
                    deadline = sync_deadline;
                    let now_media = Instant::now();
                    last_media_at = Some(now_media);
                    if first_media_at.is_none() {
                        first_media_at = Some(now_media);
                        // Start the rate sample with the burst, not with the
                        // signaling round trips before it.
                        sample_start = now_media;
                        sample_bytes = 0;
                    }
                    sample_bytes = sample_bytes.saturating_add(n as u64);
                    if let Some(t) = &traffic {
                        t.add_rx(n);
                    }
                }
                fcc::Action::SwitchToMulticast => break,
                fcc::Action::ResendRequest => {
                    if let Err(e) = sess.resend_request() {
                        warn!("FCC {}:{} re-request failed: {}", mcast_ip, mcast_port, e);
                        break;
                    }
                    deadline = Instant::now() + fcc::SIGNALING_TIMEOUT;
                }
                fcc::Action::Ignore => {}
            }
        }

        if outcome == FccOutcome::ClientGone {
            break;
        }
        // The rendezvous fired: the multicast is at the frame right after the
        // last one the client got. Feeding more unicast now would duplicate it.
        if handover_armed {
            end_reason = "handover rendezvous";
            info!(
                "FCC {}:{} unicast caught up with the multicast after {:?} ({} packets) — \
                 switching on the sequence rendezvous",
                mcast_ip,
                mcast_port,
                started.elapsed(),
                sess.unicast_packets
            );
            break;
        }
        // The datagram loop breaks out on a switch; leave the outer loop too.
        if matches!(sess.state(), fcc::State::Multicast | fcc::State::Failed) {
            end_reason = if sess.state() == fcc::State::Multicast {
                "sync notification"
            } else {
                "server refused"
            };
            info!(
                "FCC {}:{} unicast phase over (state {:?}, {} packets, {:?})",
                mcast_ip,
                mcast_port,
                sess.state(),
                sess.unicast_packets,
                started.elapsed()
            );
            break;
        }
    }

    // Whatever ended unicast (healthy cap, falling rate, idle burst, FMT 4,
    // socket error), the hand-over must never stay gated: release the rx side
    // so the buffered continuation or the existing forced fallback can finish.
    if let Some(h) = handover {
        if !h.soak_ready() {
            h.open_handover_gate();
            info!(
                "FCC {}:{} unicast phase ended ({}), handing over: dwell gate released",
                mcast_ip, mcast_port, end_reason
            );
        }
    }

    // FMT 4 says "the multicast has caught up with what the server has emitted",
    // *not* "you have forwarded everything": a burst running faster than real
    // time can leave hundreds of KB queued in our 4 MiB socket buffer. Dropping
    // that tail cuts a hole in the stream exactly at the switch — the player
    // then waits for the next I-frame — so forward it first, then terminate.
    let mut tail_packets = 0u64;
    if outcome == FccOutcome::Multicast && sess.state() == fcc::State::Multicast {
        let tail_deadline = Instant::now() + Duration::from_millis(300);
        loop {
            if Instant::now() >= tail_deadline {
                break;
            }
            match sess.recv_from(&mut buf) {
                Ok((n, src)) => {
                    let same_source = match src.ip() {
                        std::net::IpAddr::V4(v4) => sess.accepts_media_from(v4),
                        _ => false,
                    };
                    if !same_source {
                        foreign = foreign.saturating_add(1);
                        continue;
                    }
                    if let Some(payload) = crate::channel::fcc_media_payload(&buf[..n]) {
                        if let Some(t) = &traffic {
                            t.add_rx(n);
                        }
                        // Same ordering step as the main burst loop (and the same
                        // window: this drain continues that stream).
                        let mut ready: Vec<(Option<RtpStamp>, std::borrow::Cow<'_, [u8]>)> =
                            Vec::new();
                        match RtpStamp::parse(&buf[..n]) {
                            Some(stamp) => match reorder.feed(stamp, payload) {
                                crate::channel::ReorderFeed::Now(follow) => {
                                    ready.push((Some(stamp), std::borrow::Cow::Borrowed(payload)));
                                    ready.extend(
                                        follow
                                            .into_iter()
                                            .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                                    );
                                }
                                crate::channel::ReorderFeed::Started(v)
                                | crate::channel::ReorderFeed::Released(v) => ready.extend(
                                    v.into_iter()
                                        .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                                ),
                                crate::channel::ReorderFeed::Buffered => {}
                                crate::channel::ReorderFeed::Late => {
                                    late_dropped = late_dropped.saturating_add(1);
                                }
                            },
                            None => ready.push((None, std::borrow::Cow::Borrowed(payload))),
                        }
                        let mut write_failed = false;
                        for (stamp, bytes) in ready {
                            let bytes = bytes.as_ref();
                            let write_guard = handover.map(|h| h.lock_write());
                            if handover.is_some_and(|h| h.armed()) {
                                // The multicast flush owns the socket now.
                                write_failed = true;
                                break;
                            }
                            tail_packets += 1;
                            let delivered = match write_client(tcp_fd, bytes) {
                                Ok(true) => true,
                                Ok(false) => {
                                    backpressure = backpressure.saturating_add(1);
                                    false
                                }
                                Err(_) => {
                                    end_reason = "player write failed";
                                    outcome = FccOutcome::ClientGone;
                                    write_failed = true;
                                    break;
                                }
                            };
                            if delivered {
                                if let Some(t) = &traffic {
                                    t.add_tx(bytes.len());
                                }
                                if let Some(h) = handover {
                                    h.note_psi(bytes);
                                    if let Some(s) = stamp {
                                        h.set_delivered(s);
                                        h.note_delivered_video_clock(bytes);
                                    }
                                }
                            }
                            let armed_now = handover.is_some_and(|h| h.armed());
                            drop(write_guard);
                            if armed_now {
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if tail_packets > 0 {
            info!(
                "FCC {}:{} forwarded {} queued unicast packets after sync (closing the switch gap)",
                mcast_ip, mcast_port, tail_packets
            );
        }
    }

    // The termination packet is sent by the **caller**, after the multicast join:
    // the operator keeps pushing until it is told to stop, and until the join is
    // up that feed is the only thing keeping the picture alive.
    // Skip whatever the multicast pipe buffered *before* the switch point:
    // replaying it would jump the picture backwards, and sequence numbers are
    // unavailable after the RTP strip.
    if let Some(fd) = pipe_r {
        discard_pipe(fd, devnull);
    }
    if devnull >= 0 {
        unsafe { libc::close(devnull) };
    }
    // The final /status phase is published by the caller **after** the
    // hand-over wait/flush: at this point the burst may have ended before the
    // multicast rendezvous, so the switch has not happened yet (reporting here
    // made a seamless handover that completed during `fcc_handover_wait` stay
    // "refused" in the panel).
    // What the burst actually delivered to this socket: upstream gaps (the one
    // defect no other counter can see) and whether it started on an I-frame.
    continuity.report(mcast_ip, mcast_port, "burst");
    // One summary line for **every** exit path — including "the player left",
    // which used to be silent and left the FCC outcome (how many packets
    // actually arrived) invisible in the field logs.
    let (reordered_rescued, window_lost, window_recycled) = reorder.counters();
    info!(
        "FCC {}:{} prelude ended as {:?} ({}) after {:?} ({} unicast packets / {} bytes, {} probes, \
         {} non-TS dropped, {} slower-node dropped, {} backpressure drops, reorder: {} rescued / {} \
         late-dropped / {} declared lost / {} slot recycles, {} source switches [{}], media source \
         {:?}, state {:?}, peer {})",
        mcast_ip,
        mcast_port,
        outcome,
        end_reason,
        started.elapsed(),
        sess.unicast_packets,
        sess.unicast_bytes,
        sess.probes(),
        non_media,
        foreign,
        backpressure,
        reordered_rescued,
        late_dropped,
        window_lost,
        window_recycled,
        sess.source_switches(),
        sess.source_stats(),
        sess.media_source(),
        sess.state(),
        peer
    );
    debug!(
        "FCC {}:{} prelude finished in {:?} (peer {})",
        mcast_ip,
        mcast_port,
        started.elapsed(),
        peer
    );
    (outcome, sess)
}

/// Keep the unicast tail flowing until the multicast rendezvous (or give up).
///
/// The burst normally ends on the rendezvous itself. It can also end first: the
/// operator's server stops (or trickles below the stream rate) before the
/// unicast has caught up — in the field that is the common case when the server
/// never sends the FMT 4 sync notification. Continuing to forward the tail keeps
/// the picture alive (it is still real content, just slightly stale) while the
/// multicast advances towards the burst's progress; the moment it becomes the
/// continuation frame the rx thread arms the subscriber and this returns.
///
/// If the deadline expires the handover cannot be seamless: the residual hole is
/// `handover.gap()` and the caller logs it. Returns the number of tail frames
/// forwarded.
fn fcc_handover_wait(
    sess: &fcc::Session,
    handover: &Arc<crate::channel::Handover>,
    tcp_fd: libc::c_int,
    mcast_ip: Ipv4Addr,
    mcast_port: u16,
    traffic: Option<&Arc<crate::channel::FccTraffic>>,
) -> u64 {
    if handover.armed() {
        // The rendezvous fired while the burst was still running: the rx thread
        // is flushing this very instant. Wait for it (bounded) so the caller
        // reports the real switch point instead of racing the flush.
        settle_release(handover);
        return 0;
    }
    // One line at the critical moment: the burst has stopped (or is trickling)
    // and this is the difference the rendezvous has to close. Without it a
    // "NOT seamless" verdict says nothing about *why* (wrong sequence space?
    // burst never caught up? multicast not flowing?).
    {
        let (delivered, last) = handover.progress();
        info!(
            "FCC {}:{} handover window opens: burst delivered seq {:?}, multicast at seq {:?}, \
             first multicast seq {:?}, {} frames held so far",
            mcast_ip,
            mcast_port,
            delivered.map(|s| s.seq),
            last.map(|s| s.seq),
            handover.first().map(|s| s.seq),
            handover.held_drops()
        );
    }
    let deadline = Instant::now() + HANDOVER_WAIT;
    let mut buf = vec![0u8; 2048];
    let mut fds = [libc::pollfd {
        fd: sess.fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let mut tail_packets = 0u64;
    let mut silent_polls = 0u32;
    // Continuity of the tail frames (same accounting as the main burst loop: the
    // tail is still the operator's unicast feed, not the multicast) — and the
    // same reorder window, for the same reason (a late tail packet written in
    // arrival order breaks the player's TS continuity).
    let mut continuity = BurstContinuity::default();
    let mut reorder = crate::channel::ReorderWindow::new();
    let mut late_dropped = 0u64;
    while Instant::now() < deadline {
        if handover.armed() {
            break;
        }
        if sess.state() != fcc::State::UnicastActive && silent_polls > 0 {
            break; // nothing left to forward
        }
        let pr = unsafe { libc::poll(fds.as_mut_ptr(), 1, 40) };
        if pr <= 0 {
            silent_polls += 1;
            // The tail is what keeps the picture alive; once the server is
            // quiet there is nothing to gain by waiting further.
            if silent_polls >= HANDOVER_SILENT_POLLS {
                break;
            }
            continue;
        }
        silent_polls = 0;
        match sess.recv_from(&mut buf) {
            Ok((n, src)) => {
                let same_source = match src.ip() {
                    std::net::IpAddr::V4(v4) => sess.accepts_media_from(v4),
                    _ => false,
                };
                if !same_source {
                    continue;
                }
                if let Some(payload) = crate::channel::fcc_media_payload(&buf[..n]) {
                    if let Some(t) = traffic {
                        t.add_rx(n);
                    }
                    // Same ordering step as the main burst loop: `Now` hands back
                    // only the frames the window had held, the current one is
                    // written from the receive buffer (zero copy).
                    let mut ready: Vec<(Option<RtpStamp>, std::borrow::Cow<'_, [u8]>)> = Vec::new();
                    match RtpStamp::parse(&buf[..n]) {
                        Some(stamp) => match reorder.feed(stamp, payload) {
                            crate::channel::ReorderFeed::Now(follow) => {
                                ready.push((Some(stamp), std::borrow::Cow::Borrowed(payload)));
                                ready.extend(
                                    follow
                                        .into_iter()
                                        .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                                );
                            }
                            crate::channel::ReorderFeed::Started(v)
                            | crate::channel::ReorderFeed::Released(v) => ready.extend(
                                v.into_iter()
                                    .map(|(s, b)| (Some(s), std::borrow::Cow::Owned(b))),
                            ),
                            crate::channel::ReorderFeed::Buffered => {}
                            crate::channel::ReorderFeed::Late => {
                                late_dropped = late_dropped.saturating_add(1);
                            }
                        },
                        None => ready.push((None, std::borrow::Cow::Borrowed(payload))),
                    }
                    let mut write_failed = false;
                    for (stamp, bytes) in ready {
                        let bytes = bytes.as_ref();
                        let write_guard = handover.lock_write();
                        if handover.armed() {
                            write_failed = true;
                            break;
                        }
                        if let Some(s) = stamp {
                            // `is_restart_frame`: the TS random-access flag **or** a
                            // payload IDR — see the main burst loop.
                            continuity.note(s.seq, is_restart_frame(bytes));
                        }
                        let delivered = match write_client(tcp_fd, bytes) {
                            Ok(v) => v,
                            Err(_) => {
                                write_failed = true;
                                break;
                            }
                        };
                        if delivered {
                            if let Some(t) = traffic {
                                t.add_tx(bytes.len());
                            }
                            tail_packets += 1;
                            handover.note_psi(bytes);
                            if let Some(s) = stamp {
                                handover.set_delivered(s);
                                handover.note_delivered_video_clock(bytes);
                            }
                        }
                        let armed_now = handover.armed();
                        drop(write_guard);
                        if armed_now {
                            write_failed = true;
                            break;
                        }
                    }
                    if write_failed {
                        break;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    if !handover.armed() {
        // Deadline: the multicast never became the continuation of the burst.
        // Measure the hole **now** (the rx thread keeps advancing its own
        // progress, so reading it later would overstate it), then release the
        // subscriber anyway — the alternative is a frozen picture — and let the
        // caller report the hole.
        let hole = handover
            .hole_packets()
            .map(|packets| format!("{} packets", packets))
            .unwrap_or_else(|| "unknown".to_string());
        handover.force_arm();
        info!(
            "FCC {}:{} handover deadline after {:?}: releasing the subscriber with a residual hole of {} \
             (whatever the buffered frames do not cover)",
            mcast_ip, mcast_port, HANDOVER_WAIT, hole
        );
    }
    // Give the rx thread a moment to flush its buffered frames and record
    // whether the handover ended up continuous: the caller's summary line reads
    // that verdict, and printing it before the flush would misreport it.
    settle_release(handover);
    if continuity.forwarded > 0 {
        let (rescued, lost, recycled) = reorder.counters();
        info!(
            "FCC {}:{} burst tail reorder: {} rescued / {} late-dropped / {} declared lost / {} \
             slot recycles",
            mcast_ip, mcast_port, rescued, late_dropped, lost, recycled
        );
        continuity.report(mcast_ip, mcast_port, "burst tail");
    }
    tail_packets
}

/// EOF probe on the client socket (see [`splice_pipe_to_tcp`]).
fn client_gone(tcp_fd: libc::c_int) -> bool {
    let mut probe = [0u8; 256];
    let pr = unsafe {
        libc::recv(
            tcp_fd,
            probe.as_mut_ptr() as *mut libc::c_void,
            probe.len(),
            libc::MSG_DONTWAIT,
        )
    };
    if pr == 0 {
        return true;
    }
    if pr < 0 {
        let e = io::Error::last_os_error();
        return e.kind() != io::ErrorKind::WouldBlock && e.kind() != io::ErrorKind::Interrupted;
    }
    false
}

/// Discard everything currently buffered in the multicast pipe (zero-copy).
fn discard_pipe(pipe_r: libc::c_int, devnull: libc::c_int) {
    if devnull < 0 {
        return;
    }
    loop {
        let r = unsafe {
            libc::splice(
                pipe_r,
                ptr::null_mut(),
                devnull,
                ptr::null_mut(),
                65536,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        };
        if r <= 0 {
            return; // 0 = drained, <0 = empty (WouldBlock)
        }
    }
}

/// Write one TS payload to the client during the FCC phase.
///
/// `Ok(true)` = written, `Ok(false)` = **dropped because the player is not
/// reading right now**, `Err` = the connection is really gone (EPIPE/ECONNRESET).
///
/// Dropping is the whole point: a live stream loses frames, never its viewer.
/// The multicast path has always behaved this way (`channel.rs`: "socket send
/// buffer full — treat exactly like a full subscriber pipe: drop frames"), but
/// this function used to give up after 200 ms and report the client as gone.
/// Players routinely stop reading for a moment to prime their buffer, so the
/// FCC phase was tearing the channel down after ~1.8 s — which the box showed as
/// "the multicast drops and comes back on another source".
fn write_client(tcp_fd: libc::c_int, data: &[u8]) -> io::Result<bool> {
    let mut off = 0usize;
    while off < data.len() {
        let n = unsafe {
            libc::send(
                tcp_fd,
                data[off..].as_ptr() as *const libc::c_void,
                data.len() - off,
                libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            off += n as usize;
            continue;
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "send() returned 0",
            ));
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                let mut p = [libc::pollfd {
                    fd: tcp_fd,
                    events: libc::POLLOUT,
                    revents: 0,
                }];
                let pr = unsafe { libc::poll(p.as_mut_ptr(), 1, 250) };
                if pr > 0 && p[0].revents & libc::POLLOUT != 0 {
                    continue; // the player drained its buffer, carry on
                }
                if pr > 0 && p[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "client socket hung up while sending",
                    ));
                }
                return Ok(false); // still full: drop this frame, keep the session
            }
            _ => return Err(e),
        }
    }
    Ok(true)
}

/// splice(pipe_r ->tcp) until EOF/error. The pipe write end lives in the
/// channel; when the channel tears down (drain elapsed, slow-subscriber drop)
/// it closes the write end and this loop sees EOF.
///
/// The client's TCP fd is watched for both POLLIN and POLLHUP/POLLERR: a
/// normal peer close (FIN) surfaces as "readable with EOF", not POLLHUP, so on
/// a silent channel (multicast not delivering — no pipe data, no direct-path
/// send EPIPE) an EOF probe is the only way to notice the disconnect promptly.
fn splice_pipe_to_tcp(
    pipe_r: libc::c_int,
    tcp_fd: libc::c_int,
    guard_cfg: StreamGuardCfg,
    direct_progress: Arc<AtomicU64>,
    label: &str,
) -> io::Result<()> {
    // Read timeout used purely as a keep-alive tick: while the channel is
    // alive but momentarily idle we keep waiting; if the pipe write end is
    // closed (teardown) poll reports POLLHUP which we handle below.
    let tick_ms: libc::c_int = 5000;
    let mut guard = StreamGuard::new(guard_cfg, Instant::now());
    // Bytes delivered directly to the socket before the loop started belong to
    // pre-guard time; do not let them bias the first window.
    let _ = direct_progress.swap(0, Ordering::Relaxed);
    loop {
        let mut fds = [
            libc::pollfd {
                fd: pipe_r,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: tcp_fd,
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, tick_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Ok(());
        }
        // Direct-path progress (sole viewer) never touches the pipe; collect
        // it on every wake-up and on the keep-alive tick. `observe(0)` still
        // runs on a timeout so a dead/silent stream hits the idle deadline.
        let direct = direct_progress.swap(0, Ordering::Relaxed);
        if direct > 0 || r == 0 {
            if let Err(reason) = guard.observe(direct, Instant::now()) {
                warn!("stream guard closing {}: {}", label, reason);
                return Ok(());
            }
            if r == 0 {
                continue;
            }
        }
        if fds[1].revents & libc::POLLERR != 0 {
            return Ok(()); // socket error
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            // Probe for EOF (peer closed). Video clients send nothing during
            // playback, so readable data is almost always "EOF available"; any
            // stray inbound bytes are consumed and ignored.
            let mut probe = [0u8; 256];
            let pr = unsafe {
                libc::recv(
                    tcp_fd,
                    probe.as_mut_ptr() as *mut libc::c_void,
                    probe.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if pr == 0 {
                return Ok(()); // peer closed → unsubscribe on drop
            }
            if pr < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::WouldBlock && e.kind() != io::ErrorKind::Interrupted {
                    return Ok(());
                }
            }
        }
        // Pipe writers closed AND pipe drained → EOF (channel teardown or the
        // channel dropped us). Without this, POLLHUP-only would busy-loop.
        if fds[0].revents & libc::POLLHUP != 0 && fds[0].revents & libc::POLLIN == 0 {
            return Ok(());
        }
        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // Drain the pipe fully before returning to poll: a single 64 KiB
        // splice per poll under-supplies high-bitrate (4K) streams and lets
        // the pipe fill up, which would make the channel drop frames for us.
        loop {
            let r = unsafe {
                libc::splice(
                    pipe_r,
                    ptr::null_mut(),
                    tcp_fd,
                    ptr::null_mut(),
                    65536,
                    libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                )
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    // Pipe drained (or TCP full). If TCP is the bottleneck,
                    // back off a moment and re-poll rather than spin.
                    std::thread::sleep(Duration::from_millis(1));
                    if let Err(reason) = guard.observe(0, Instant::now()) {
                        warn!("stream guard closing {}: {}", label, reason);
                        return Ok(());
                    }
                    // Distinguish "pipe empty" (back to poll) from "TCP full"
                    // (keep waiting on POLLOUT via poll on the tcp fd).
                    let mut p = [libc::pollfd {
                        fd: pipe_r,
                        events: libc::POLLIN,
                        revents: 0,
                    }];
                    let pr = unsafe { libc::poll(p.as_mut_ptr(), 1, 0) };
                    if pr > 0 && p[0].revents & libc::POLLIN != 0 {
                        continue; // more pipe data waiting → keep splicing
                    }
                    break; // pipe empty → back to outer poll
                }
                return Ok(()); // pipe error
            }
            if r == 0 {
                return Ok(()); // EOF (all writers closed and drained)
            }
            if let Err(reason) = guard.observe(r as u64, Instant::now()) {
                warn!("stream guard closing {}: {}", label, reason);
                return Ok(());
            }
        }
    }
}

/// Case-insensitive substring scan (header tokens like `upgrade: websocket`).
fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Rewrite the request head replayed to the backend:
/// - `X-Omni-Peer` is injected right after the request line (the real client
///   address, so backend endpoints that stream through the shared
///   [`ChannelRegistry`] register the true viewer);
/// - when `close_after`, any `Connection:` header the client sent is dropped
///   and a single `Connection: close` is injected instead — with no conflicting
///   `keep-alive` token the backend (hyper/axum) deterministically closes each
///   relayed connection after its response. The browser then opens a fresh
///   connection per request, and every request's first (only) line is
///   re-classified here (see [`handle_client`]).
///
/// `head` must contain the complete header block (through the blank line); any
/// bytes read past it (an over-read into a request body) are preserved verbatim
/// at the end. If the header block is incomplete (overlong/odd client) the head
/// is forwarded unmodified.
fn rewritten_head(head: &[u8], peer: &str, close_after: bool) -> Vec<u8> {
    // hdr_end points at the blank line that terminates the header block; the
    // block itself is the request line + headers without their trailing CRLF.
    // `body_prefix` holds only bytes read past the terminator (an over-read
    // into the request body). The terminator itself is re-emitted exactly once
    // below, so the body is never shifted by duplicated CRLFs — an extra
    // "\r\n" would silently drop a body's last bytes under Content-Length
    // (axum then answers "Failed to parse the request body as JSON: … EOF").
    let Some(hdr_end) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
        return head.to_vec();
    };
    let block = &head[..hdr_end];
    let body_prefix = &head[hdr_end + 4..];

    let mut out = Vec::with_capacity(head.len() + peer.len() + 32);
    let mut first = true;
    for line in block.split(|b| *b == b'\n') {
        let line = match line.strip_suffix(b"\r") {
            Some(l) => l,
            None => line,
        };
        if line.is_empty() {
            continue; // trailing empty piece after the final \n
        }
        if first {
            // Request line, followed immediately by the injected peer header.
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(b"X-Omni-Peer: ");
            out.extend_from_slice(peer.as_bytes());
            out.extend_from_slice(b"\r\n");
            first = false;
            continue;
        }
        // Drop the client's own Connection header so it cannot keep the relay
        // alive with a conflicting keep-alive token.
        if close_after
            && line
                .get(..11)
                .map(|p| p.eq_ignore_ascii_case(b"connection:"))
                == Some(true)
        {
            continue;
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    if close_after {
        out.extend_from_slice(b"Connection: close\r\n");
    }
    // Exactly one blank line (header terminator), then the preserved over-read
    // body bytes verbatim.
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body_prefix);
    out
}

/// Byte-for-byte tunnel to the backend axum server.
///
/// The client request head (already read for routing) is replayed to the
/// backend (see [`rewritten_head`]), then both directions are copied until
/// either side closes. axum handles all API/stream/:id logic.
fn tunnel_to_backend(
    mut client: TcpStream,
    backend: SocketAddr,
    head: &[u8],
    peer: &str,
    close_after: bool,
    guard_cfg: Option<StreamGuardCfg>,
    label: String,
) -> io::Result<()> {
    let mut upstream = TcpStream::connect(backend)?;
    let _ = upstream.set_nodelay(true);

    // Replay the rewritten request head (peer header + deterministic close).
    // Any over-read body bytes are preserved inside; the rest of the client's
    // body follows via the copy loops below.
    let forwarded = rewritten_head(head, peer, close_after);
    upstream.write_all(&forwarded)?;
    upstream.flush()?;

    // backend ->client on a helper thread. When the backend closes (e.g.
    // "Connection: close"), shut down the client write side so the client
    // sees EOF and drops the connection, which unblocks the copy below.
    let mut client2 = client.try_clone()?;
    let mut upstream2 = upstream.try_clone()?;
    let b2c = thread::spawn(move || {
        let mut stopped_by_guard = false;
        match guard_cfg {
            Some(cfg) if !cfg.is_disabled() => {
                match copy_guarded(&mut upstream2, &mut client2, cfg, &label) {
                    Ok(stopped) => stopped_by_guard = stopped,
                    Err(e) => warn!("stream copy error {}: {}", label, e),
                }
            }
            _ => {
                let _ = io::copy(&mut upstream2, &mut client2);
            }
        }
        if stopped_by_guard {
            // A dead/slow client must not keep the request side alive: close
            // both directions so the main-thread copy unblocks immediately.
            let _ = client2.shutdown(std::net::Shutdown::Both);
        } else {
            let _ = client2.shutdown(std::net::Shutdown::Write);
        }
    });

    // client ->backend on this thread.
    let _ = io::copy(&mut client, &mut upstream);
    // Do NOT forward the client's EOF as a half-close (`shutdown(Write)`) to
    // the backend: some clients (PotPlayer's playlist downloader) send the
    // request and immediately `shutdown(SHUT_WR)`. Propagating that FIN makes
    // hyper drop the pending response, so the client reads zero bytes (while
    // curl/browsers, which keep their write side open, work fine). The request
    // framing (Content-Length / chunked / header-terminated GET) tells hyper
    // where the request ends; the backend still closes after responding.
    //
    // Wait for the reverse direction to finish up, then close the backend
    // request side.
    let _ = b2c.join();
    let _ = upstream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

/// Public media routes whose responses are long-lived streams and therefore
/// subject to the slow/dead-client guard once tunneled to axum.
fn is_media_tunnel_target(path: &str) -> bool {
    [
        "/rtp/", "/udp/", "/live/", "/play/", "/http/", "/rtsp/", "/stream/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

/// Poll interval for the guarded copy loop: frequent enough to notice a slow
/// client promptly, capped at 5s so the default 30s idle timeout gets several
/// checks before firing.
fn guard_tick(cfg: &StreamGuardCfg) -> Duration {
    let mut tick = Duration::from_secs(5);
    if !cfg.idle_timeout.is_zero() {
        tick = tick.min((cfg.idle_timeout / 2).max(Duration::from_millis(200)));
    }
    tick
}

/// Copy bytes from the backend response to the client while enforcing the
/// media stream guard. Returns `Ok(true)` when the guard closed the stream
/// (idle or sustained low throughput), `Ok(false)` on clean EOF.
fn copy_guarded(
    src: &mut TcpStream,
    dst: &mut TcpStream,
    cfg: StreamGuardCfg,
    label: &str,
) -> io::Result<bool> {
    let tick = guard_tick(&cfg);
    let _ = src.set_read_timeout(Some(tick));
    let _ = dst.set_write_timeout(Some(tick));
    let mut guard = StreamGuard::new(cfg, Instant::now());
    let mut buf = vec![0u8; 64 * 1024];
    let mut len = 0usize;
    let mut off = 0usize;
    loop {
        if off == len {
            len = match src.read(&mut buf) {
                Ok(0) => return Ok(false),
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if let Err(reason) = guard.observe(0, Instant::now()) {
                        warn!("stream guard closing {}: {}", label, reason);
                        return Ok(true);
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            off = 0;
        }
        match dst.write(&buf[off..len]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "client socket write returned 0",
                ))
            }
            Ok(n) => {
                off += n;
                if let Err(reason) = guard.observe(n as u64, Instant::now()) {
                    warn!("stream guard closing {}: {}", label, reason);
                    return Ok(true);
                }
                if off == len {
                    len = 0;
                    off = 0;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if let Err(reason) = guard.observe(0, Instant::now()) {
                    warn!("stream guard closing {}: {}", label, reason);
                    return Ok(true);
                }
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcc_parameter_is_parsed_from_the_query() {
        // The exact shape operator playlists use (湖南电信).
        assert_eq!(
            parse_fcc(Some("fcc=124.232.149.47:15970")),
            Some(SocketAddr::from(SocketAddrV4::new(
                Ipv4Addr::new(124, 232, 149, 47),
                15970
            )))
        );
        // Extra parameters, any order, case-insensitive key.
        assert_eq!(
            parse_fcc(Some("rtp=1&FCC=10.0.0.1:9000&x=2")),
            Some(SocketAddr::from(SocketAddrV4::new(
                Ipv4Addr::new(10, 0, 0, 1),
                9000
            )))
        );
        // Percent-encoded colon (players that escape the value).
        assert_eq!(
            parse_fcc(Some("fcc=124.232.149.47%3A15970")),
            Some(SocketAddr::from(SocketAddrV4::new(
                Ipv4Addr::new(124, 232, 149, 47),
                15970
            )))
        );
    }

    #[test]
    fn absent_or_broken_fcc_never_joins() {
        assert_eq!(parse_fcc(None), None);
        assert_eq!(parse_fcc(Some("")), None);
        assert_eq!(parse_fcc(Some("rtp=1")), None);
        assert_eq!(parse_fcc(Some("fcc=")), None);
        assert_eq!(parse_fcc(Some("fcc=124.232.149.47")), None);
        assert_eq!(parse_fcc(Some("fcc=124.232.149.47:0")), None);
        assert_eq!(parse_fcc(Some("fcc=not-an-ip:15970")), None);
        assert_eq!(parse_fcc(Some("fcc=124.232.149.47:99999")), None);
    }

    /// `/iptv.m3u` tags every media URL with `$<mode>-<quality>-<fps>fps`, and
    /// players that do not understand the convention send the tag verbatim, so
    /// it must not break the address parse (it used to 400 as a bad port).
    #[test]
    fn strips_the_quality_tag_from_the_request_path() {
        assert_eq!(
            strip_quality_tag("239.77.0.86:5146$组播-HD-50fps"),
            "239.77.0.86:5146"
        );
        assert_eq!(
            strip_quality_tag("239.77.0.86:5146%24%E7%BB%84%E6%92%AD-HD-50fps"),
            "239.77.0.86:5146"
        );
        // No tag, and a genuine `$` before a slash, are left untouched.
        assert_eq!(strip_quality_tag("239.77.0.86:5146"), "239.77.0.86:5146");
        assert_eq!(strip_quality_tag("a$b/c"), "a$b/c");
    }

    /// Per-line multicast NIC prefixes (`/rtp/eth1@239.x.x.x:5146`) and the
    /// `fcc_iface=` query pair are what line bindings write into source URLs.
    #[test]
    fn parses_the_per_line_multicast_nic_prefix_and_fcc_iface() {
        assert_eq!(
            split_iface_prefix("eth1@239.77.0.86:5146"),
            (Some("eth1".to_string()), "239.77.0.86:5146")
        );
        assert_eq!(
            split_iface_prefix("pppoe-IPTV.2@239.77.0.86:5146"),
            (Some("pppoe-IPTV.2".to_string()), "239.77.0.86:5146")
        );
        assert_eq!(
            split_iface_prefix("239.77.0.86:5146"),
            (None, "239.77.0.86:5146")
        );
        // Invalid interface characters stay in the address so it fails 400.
        assert_eq!(
            split_iface_prefix("eth 1@239.77.0.86:5146"),
            (None, "eth 1@239.77.0.86:5146")
        );
        assert_eq!(
            parse_query_value(Some("fcc=1.2.3.4:8027&fcc_iface=ppp-fcc"), "fcc_iface"),
            Some("ppp-fcc".to_string())
        );
        assert_eq!(
            parse_query_value(Some("FCC_IFACE=eth2"), "fcc_iface"),
            Some("eth2".to_string())
        );
        assert_eq!(
            parse_query_value(Some("fcc_iface=&fcc=1.2.3.4:8027"), "fcc_iface"),
            None
        );
        assert_eq!(parse_query_value(None, "fcc_iface"), None);
    }

    #[test]
    fn play_target_parsing_and_fcc_injection() {
        assert_eq!(
            parse_play_target("/play/CCTV1"),
            Some(("CCTV1", None, false, None))
        );
        assert_eq!(
            parse_play_target("/play/CCTV1/sabc"),
            Some(("CCTV1", Some("sabc"), false, None))
        );
        assert_eq!(
            parse_play_target("/play/CCTV1/sabc/index.m3u8?token=1"),
            Some(("CCTV1", Some("sabc"), true, Some("token=1")))
        );
        // `$quality-tag` (literal or percent-encoded) is a display hint only.
        assert_eq!(
            parse_play_target("/play/CCTV1$组播-HD-50fps"),
            Some(("CCTV1", None, false, None))
        );
        assert_eq!(
            parse_play_target("/play/CCTV1/sabc%24单播-HD-50fps"),
            Some(("CCTV1", Some("sabc"), false, None))
        );
        assert_eq!(parse_play_target("/rtp/239.1.1.1:5146"), None);
        assert_eq!(parse_play_target("/play/"), None);

        // Server FCC wins; client fcc is dropped; other params survive.
        assert_eq!(
            query_with_fcc(None, Some("1.2.3.4:8027")),
            Some("fcc=1.2.3.4:8027".to_string())
        );
        assert_eq!(
            query_with_fcc(
                Some("fcc=evil:1&playseek=1&starttime="),
                Some("1.2.3.4:8027")
            ),
            Some("playseek=1&starttime=&fcc=1.2.3.4:8027".to_string())
        );
        assert_eq!(query_with_fcc(Some("fcc=evil:1"), None), None);
        assert_eq!(
            query_with_fcc(Some("playseek=1"), Some("  ")),
            Some("playseek=1".to_string())
        );
    }

    /// A multicast join can never serve a replay window: the parameter names
    /// recognised here must match what the unicast proxy treats as catch-up
    /// (`seek.rs`), and an empty value (`starttime=`, the live unicast spelling)
    /// is not a seek request.
    #[test]
    fn detects_replay_window_parameters_on_the_multicast_path() {
        assert_eq!(find_seek_param(None, &[]), None);
        assert_eq!(find_seek_param(Some(""), &[]), None);
        assert_eq!(find_seek_param(Some("fcc=1.2.3.4:9000"), &[]), None);
        assert_eq!(find_seek_param(Some("starttime="), &[]), None);
        assert_eq!(
            find_seek_param(
                Some("fcc=1.2.3.4:9000&playseek=20240101120000-20240101130000"),
                &[],
            ),
            Some("playseek".to_string())
        );
        // ZTE two-parameter form and the HLS segment bookkeeping names.
        for q in [
            "starttime=20240101120000&endtime=20240101130000",
            "prog_time=20240101120000",
            "ztestarttime=20240101120100",
            "zteendtime=20240101130000",
            "tvdr=20240101120000",
        ] {
            assert!(find_seek_param(Some(q), &[]).is_some(), "{q}");
        }
        // Configured `[timeshift] seek_name` / `seek_end_name` count too.
        let extra = vec!["myseek".to_string(), "endseek".to_string()];
        assert_eq!(
            find_seek_param(Some("FCC=1.2.3.4:9000&MySeek=20240101120000"), &extra),
            Some("MySeek".to_string())
        );
        assert_eq!(find_seek_param(Some("myseek="), &extra), None);
    }

    /// The 409 names the offending parameter and points at the catch-up URL.
    #[test]
    fn replay_rejection_is_an_explicit_409() {
        let resp = seek_rejected_response("playseek");
        assert!(resp.starts_with("HTTP/1.1 409 Conflict\r\n"));
        assert!(resp.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(resp.contains("playseek"));
        assert!(resp.contains("no catch-up window"));
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let len_line = head
            .lines()
            .find(|l| l.starts_with("Content-Length:"))
            .unwrap();
        let len: usize = len_line
            .trim_start_matches("Content-Length:")
            .trim()
            .parse()
            .unwrap();
        assert_eq!(len, body.len());
    }

    /// Upstream burst loss must be visible: it is the one defect that shows as
    /// 花屏 at a zap while every other counter (`non-TS` / `slower-node` /
    /// `backpressure`) still reads clean. A re-ordered datagram must not turn the
    /// next in-order frame into a phantom gap.
    #[test]
    fn burst_continuity_counts_upstream_loss_duplicates_and_the_first_iframe() {
        let mut c = BurstContinuity::default();
        c.note(10, false);
        c.note(11, false);
        c.note(14, true); // 12 + 13 never arrived
        c.note(14, false); // duplicated datagram
        c.note(9, false); // re-ordered/older datagram: not a hole
        c.note(15, false); // still in order after the duplicate
        assert_eq!(c.forwarded, 6);
        assert_eq!(c.gaps, 1);
        assert_eq!(c.missing, 2);
        assert_eq!(c.dups, 2);
        assert_eq!(c.first_gap_at, Some(3));
        assert_eq!(c.first_gap_seq, Some(14));
        assert_eq!(c.first_ra_at, Some(3));
        assert_eq!(c.last_seq, Some(15));
    }

    /// Sequence numbers wrap at 16 bits and a ~2 s burst crosses the wrap.
    #[test]
    fn burst_continuity_survives_the_sequence_wrap() {
        let mut c = BurstContinuity::default();
        c.note(65_534, false);
        c.note(65_535, false);
        c.note(0, false);
        c.note(1, false);
        assert_eq!(c.gaps, 0);
        assert_eq!(c.missing, 0);
        assert_eq!(c.dups, 0);
        assert_eq!(c.last_seq, Some(1));
        // …and a wrap-around gap is still counted as a gap.
        c.note(5, false);
        assert_eq!(c.gaps, 1);
        assert_eq!(c.missing, 3);
    }

    #[test]
    fn request_logs_redact_all_query_values_but_keep_routing_keys() {
        let line =
            "GET /http/203.0.113.5/live.ts?token=signed-secret&playseek=account-value HTTP/1.1";
        let safe = sanitize_request_line(line);
        assert_eq!(
            safe,
            "GET /http/203.0.113.5/live.ts?token=***&playseek=*** HTTP/1.1"
        );
        assert!(!safe.contains("signed-secret"));
        assert!(!safe.contains("account-value"));
    }

    #[test]
    fn request_logs_hide_malformed_credentials() {
        let safe = sanitize_request_line("GET /status?admin_token=top-secret garbage");
        assert_eq!(safe, "<malformed request line>");
        assert!(!safe.contains("top-secret"));

        let bare = sanitize_request_line("GET /live?top-secret HTTP/1.1");
        assert_eq!(bare, "GET /live?*** HTTP/1.1");
        assert!(!bare.contains("top-secret"));
    }

    #[test]
    fn rate_collapse_needs_an_observed_peak_and_two_slow_windows() {
        // The peak is learned from the delivered burst, not from the FMT 3
        // declared rate that a ZTE server may mislabel.
        let (peak, slow, done) = rate_collapse_step(9_000_000.0, 0.0, 0);
        assert_eq!((peak, slow, done), (9_000_000.0, 0, false));
        // One scheduler/reorder hiccup must not end the unicast phase.
        let (peak, slow, done) = rate_collapse_step(2_000_000.0, peak, slow);
        assert_eq!((peak, slow, done), (9_000_000.0, 1, false));
        // A healthy window resets the counter instead of accumulating.
        let (peak, slow, done) = rate_collapse_step(9_500_000.0, peak, slow);
        assert_eq!((peak, slow, done), (9_500_000.0, 0, false));
        let (_, slow, done) = rate_collapse_step(2_000_000.0, peak, slow);
        assert_eq!((slow, done), (1, false));
        let (_, slow, done) = rate_collapse_step(2_000_000.0, peak, slow);
        assert_eq!((slow, done), (2, true));
    }

    #[test]
    fn fcc_end_phase_reports_multicast_only_after_a_real_handover() {
        assert_eq!(fcc_end_phase(crate::fcc::State::Requested, false, false), 4);
        assert_eq!(
            fcc_end_phase(crate::fcc::State::UnicastPending, false, false),
            4
        );
        assert_eq!(
            fcc_end_phase(crate::fcc::State::UnicastActive, false, false),
            4
        );
        assert_eq!(fcc_end_phase(crate::fcc::State::Failed, false, false), 4);
        assert_eq!(fcc_end_phase(crate::fcc::State::Multicast, false, false), 3);
        assert_eq!(
            fcc_end_phase(crate::fcc::State::UnicastActive, true, false),
            3
        );
        // Forced arm / deadline hand-over that the rx thread already flushed:
        // the client is on multicast (possibly after a re-anchor), not refused.
        assert_eq!(
            fcc_end_phase(crate::fcc::State::UnicastActive, false, true),
            3
        );
    }
    /// PotPlayer's playlist downloader sends the request and immediately
    /// half-closes its write side. The front-server tunnel used to propagate
    /// that EOF as `shutdown(Write)` on the backend socket, which made hyper
    /// drop the pending response (client read zero bytes). The backend reply
    /// must still reach the client after a client half-close.
    #[test]
    fn tunnel_keeps_backend_response_alive_after_client_half_close() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let backend = TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_addr = backend.local_addr().unwrap();
        let backend_thread = std::thread::spawn(move || {
            let (mut conn, _) = backend.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = conn.read(&mut buf);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let _ = conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            );
            let _ = conn.flush();
        });

        let front = TcpListener::bind("127.0.0.1:0").unwrap();
        let front_addr = front.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            let (client, _) = front.accept().unwrap();
            let head = b"GET /iptv.m3u HTTP/1.1\r\nHost: x\r\nConnection: Keep-Alive\r\n\r\n";
            tunnel_to_backend(
                client,
                backend_addr,
                head,
                "127.0.0.1:1",
                true,
                None,
                "test".into(),
            )
        });

        let mut c = TcpStream::connect(front_addr).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        c.write_all(b"GET /iptv.m3u HTTP/1.1\r\nHost: x\r\nConnection: Keep-Alive\r\n\r\n")
            .unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        let mut resp = Vec::new();
        c.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp).to_string();
        assert!(text.ends_with("hello"), "client got {:?}", text);
        server_thread.join().unwrap().unwrap();
        backend_thread.join().unwrap();
    }

}
