//! SPS quality probe API — the gap filler for sources that carry no label.
//!
//! Reads a source's real resolution from the stream itself (see
//! [`omni_core_network::quality_probe`]) and persists it on the source, so a
//! third-party / supplement / hand-imported source can carry a quality tail
//! like the captured ones do.
//!
//! Sources that already carry a label from the capture or the import are
//! skipped by default (see [`already_labelled`]); `?all=1` re-measures
//! everything but still only fills missing fields — existing labels and
//! measured data on the same address are never overwritten.
//!
//! The probe pulls real traffic — a 4K source is ~24 Mbps — so it is gated by
//! `[network] quality_probe_enabled` and bounded by
//! `quality_probe_timeout_ms` / `quality_probe_concurrency`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use serde_json::{json, Map, Value};

use omni_core_logic::channel_manager::SourceType;
use omni_core_network::quality_probe::{
    probe_multicast, MulticastProbeCfg, ProbeOutcome, SpsFinder,
};

use super::handlers::ApiResponse;
use super::state::AppState;
use crate::upstream;
use crate::upstream_policy::UpstreamPolicy;

/// Hard cap on bytes read from a unicast source (a probe that never finds an
/// SPS must not download an endless segment).
const MAX_HTTP_BYTES: usize = 8 << 20;
/// Hard cap on transport-stream bytes read from an RTSP interleaved session.
const MAX_RTSP_BYTES: u64 = 4 << 20;
/// DESCRIBE redirects followed before giving up (matches the `/rtsp/*` relay).
const RTSP_PROBE_MAX_REDIRECTS: usize = 3;

/// Effective probe configuration.
#[derive(Debug, Clone)]
pub struct ProbeCfg {
    pub enabled: bool,
    pub timeout: Duration,
    pub concurrency: usize,
    pub multicast_interface: Option<String>,
    /// Unicast upstream egress NIC. A multi-homed IPTV gateway must send these
    /// requests out the IPTV line, exactly like the engine's own `/http/*`
    /// upstream path — otherwise the operator never answers.
    pub unicast_interface: Option<String>,
    /// Same destination policy as the `/http/*` / `/rtsp/*` proxy: private
    /// RTSP/HTTP origins require `[network] upstream_private_allowlist`.
    pub upstream_policy: Arc<UpstreamPolicy>,
    /// `[network] upstream_user_agent` override for the RTSP probe UA.
    pub upstream_user_agent: Option<String>,
}

impl ProbeCfg {
    /// Snapshot the effective probe settings from the live AppState overlay
    /// (seeded from `[network]` at boot and updated immediately when the
    /// config-file fields are saved).
    pub fn from_state(state: &AppState) -> Self {
        let s = &state.settings;
        let rt = state.probe_runtime_cfg();
        Self {
            enabled: rt.enabled,
            timeout: Duration::from_millis(rt.timeout_ms.clamp(200, 30_000) as u64),
            concurrency: rt.concurrency.clamp(1, 16) as usize,
            multicast_interface: s.network.multicast_interface.clone(),
            unicast_interface: s.network.unicast_interface.clone(),
            upstream_policy: Arc::clone(&state.upstream_policy),
            upstream_user_agent: s.network.upstream_user_agent.clone(),
        }
    }
}

/// `rtp://` / `udp://` / an engine `/rtp/<ip:port>` URL → the multicast group.
fn multicast_target(url: &str) -> Option<(std::net::Ipv4Addr, u16)> {
    let lower = url.trim().to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("rtp://") {
        r
    } else if let Some(r) = lower.strip_prefix("udp://") {
        r
    } else if let Some(idx) = lower.find("/rtp/") {
        &lower[idx + 5..]
    } else {
        return None;
    };
    // Drop an `iface@` prefix and any query / `$tag` tail.
    let rest = rest.split('@').next_back().unwrap_or(rest);
    let rest = rest.split('?').next().unwrap_or(rest);
    let rest = rest.split('$').next().unwrap_or(rest);
    let rest = rest.split('/').next().unwrap_or(rest);
    let (ip, port) = rest.split_once(':')?;
    let ip: std::net::Ipv4Addr = ip.trim().parse().ok()?;
    let port: u16 = port.trim().parse().ok()?;
    if !ip.is_multicast() {
        return None;
    }
    Some((ip, port))
}

/// Drop a trailing `$quality-tag` from a source URL.
///
/// Exported lists stamp the tag on the URL line; the operator's server answers
/// 400 when it arrives verbatim, exactly like the engine's own inbound routes
/// (`strip_quality_suffix`). A `$` followed by a `/` is a legitimate path
/// character and is left alone.
fn strip_tail(url: &str) -> &str {
    match url.rfind('$') {
        Some(pos) if !url[pos + 1..].contains('/') => &url[..pos],
        _ => url,
    }
}

/// Probe one source URL.
pub async fn probe_source(url: &str, cfg: &ProbeCfg) -> Result<ProbeOutcome, String> {
    if let Some((group, port)) = multicast_target(url) {
        let iface_ip = cfg
            .multicast_interface
            .as_deref()
            .and_then(omni_core_network::iface::ipv4_of)
            .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
        let fcc_server = crate::iptv_interface::fcc_from_url(strip_tail(url))
            .and_then(|v| v.parse::<std::net::SocketAddr>().ok());
        let mcfg = MulticastProbeCfg {
            timeout: cfg.timeout,
            interface_ip: iface_ip,
            interface_name: cfg.multicast_interface.clone(),
            fcc_server,
        };
        return probe_multicast(group, port, &mcfg)
            .await
            .map_err(|e| format!("组播探测失败：{}", e));
    }
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http") {
        return probe_http(strip_tail(trimmed), cfg).await;
    }
    if lower.starts_with("rtsp://") {
        return probe_rtsp(strip_tail(trimmed), cfg).await;
    }
    Err(format!("不支持的源类型：{}", url))
}

/// Probe a unicast source: an HLS playlist is followed to its first segment,
/// anything else is treated as a transport stream.
async fn probe_http(url: &str, cfg: &ProbeCfg) -> Result<ProbeOutcome, String> {
    use tokio::io::AsyncReadExt;

    let started = Instant::now();
    let deadline = started + cfg.timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());

    let mut target = url.trim().to_string();
    let mut out = ProbeOutcome::default();
    let mut finder = SpsFinder::new();

    // The operator's unicast URL is a *master* playlist pointing at a media
    // playlist that points at segments, so follow playlists until a transport
    // stream answers (bounded, so a playlist loop can never spin).
    for _ in 0..4 {
        let (host, port, path_query) = parse_http_target(&target)?;
        let authority = upstream::normalize_authority(&format!("{host}:{port}"), 80);
        let rem = remaining();
        if rem.is_zero() {
            return Err(format!(
                "HTTP 探测超时（{} ms）：{}",
                cfg.timeout.as_millis(),
                redact_userinfo(&target)
            ));
        }
        let mut origin = tokio::time::timeout(
            rem,
            upstream::HttpOrigin::connect(
                &host,
                port,
                cfg.unicast_interface.as_deref(),
                &cfg.upstream_policy,
            ),
        )
        .await
        .map_err(|_| format!("HTTP 连接超时：{authority}"))?
        .map_err(|e| format!("HTTP 连接 {authority} 失败：{e}"))?;

        let mut headers: Vec<(String, String)> = vec![
            (
                "user-agent".to_string(),
                cfg.upstream_user_agent
                    .clone()
                    .unwrap_or_else(|| upstream::DEFAULT_USER_AGENT.to_string()),
            ),
            ("accept".to_string(), "*/*".to_string()),
        ];
        headers.retain(|(_, v)| !v.trim().is_empty());

        let head = tokio::time::timeout(
            remaining(),
            origin.request("GET", &path_query, &authority, &headers),
        )
        .await
        .map_err(|_| format!("HTTP 请求超时：{authority}"))?
        .map_err(|e| format!("HTTP 请求 {authority} 失败：{e}"))?;

        if (300..400).contains(&head.status) {
            if let Some(loc) = head.header("location") {
                target = resolve_url(&target, loc.trim());
                continue;
            }
            return Err(format!("HTTP {} 重定向缺少 Location", head.status));
        }
        if !(200..300).contains(&head.status) {
            return Err(format!("请求 {} -> HTTP {}", redact_userinfo(&target), head.status));
        }

        let content_type = head.content_type().map(|c| c.to_ascii_lowercase());
        let looks_playlist = content_type
            .as_deref()
            .map(|c| c.contains("mpegurl"))
            .unwrap_or(false)
            || path_query
                .split('?')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".m3u8");
        if !looks_playlist {
            // Media stream: read chunks until an SPS parses, bounded by the
            // timeout and the byte cap.
            let (mut tcp, leftover) = origin.into_parts(&head);
            let mut pending = leftover;
            loop {
                if !pending.is_empty() {
                    out.bytes += pending.len() as u64;
                    if let Some(info) = finder.feed(&pending) {
                        out.info = Some(info);
                        break;
                    }
                    pending.clear();
                }
                if started.elapsed() >= cfg.timeout || out.bytes >= MAX_HTTP_BYTES as u64 {
                    break;
                }
                let wait = remaining().min(Duration::from_millis(200));
                if wait.is_zero() {
                    break;
                }
                let mut buf = vec![0u8; 64 * 1024];
                match tokio::time::timeout(wait, tcp.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        buf.truncate(n);
                        pending = buf;
                    }
                    Ok(Err(e)) => return Err(format!("读取 {authority} 失败：{e}")),
                    Err(_) => continue,
                }
            }
            out.fps_from_pts = finder.fps_from_pts();
            out.elapsed = started.elapsed();
            if out.info.is_none() {
                out.reason = Some(format!(
                    "{} ms 内未解析到 SPS（已收 {} 字节）",
                    cfg.timeout.as_millis(),
                    out.bytes
                ));
            }
            return Ok(out);
        }

        let raw = tokio::time::timeout(remaining(), origin.read_body(&head))
            .await
            .map_err(|_| format!("读取播放列表超时：{authority}"))?
            .map_err(|e| format!("读取播放列表失败：{e}"))?;
        let raw = if head.is_chunked() {
            upstream::decode_chunked(&raw)
                .map_err(|e| format!("解码 chunked 播放列表失败：{e}"))?
        } else {
            raw
        };
        let text = String::from_utf8_lossy(&raw).to_string();
        if !text.trim_start().starts_with("#EXTM3U") {
            out.bytes += raw.len() as u64;
            if let Some(info) = finder.feed(&raw) {
                out.info = Some(info);
                out.fps_from_pts = finder.fps_from_pts();
                out.elapsed = started.elapsed();
                return Ok(out);
            }
            break;
        }
        let first = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .ok_or_else(|| "播放列表中没有可用的分片".to_string())?;
        target = resolve_url(&target, first);
    }
    out.elapsed = started.elapsed();
    if out.info.is_none() && out.reason.is_none() {
        out.reason = Some("播放列表层级过深，未取到传输流".into());
    }
    Ok(out)
}

/// Split an `http://host[:port]/path?query` URL into `(host, port, path?query)`.
fn parse_http_target(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("HTTP://"))
        .ok_or_else(|| format!("仅支持 http:// 单播探测：{}", redact_userinfo(url)))?;
    let (auth, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, "/"),
    };
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().map_err(|_| format!("无效端口：{p}"))?;
            (h.to_string(), port)
        }
        None => (auth.to_string(), 80u16),
    };
    if host.is_empty() {
        return Err("缺少主机名".to_string());
    }
    Ok((host, port, path.to_string()))
}

/// Resolve an SDP `a=control:` value against the RTSP base URL.
///
/// An absolute `rtsp://` URL is used as-is; a root-relative path keeps the
/// base authority; anything else is resolved relative to the base URL's
/// directory (the SDP session-level or media-level control attribute).
fn resolve_sdp_control(base: &str, control: &str) -> String {
    let control = control.trim();
    if control.to_ascii_lowercase().starts_with("rtsp://") {
        return control.to_string();
    }
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let rest = &base[scheme_end..];
    let (origin, path) = match rest.find('/') {
        Some(i) => (&base[..scheme_end + i], &rest[i..]),
        None => (base, "/"),
    };
    if control.starts_with('/') {
        return format!("{}{}", origin, control);
    }
    let path_no_query = path.split('?').next().unwrap_or(path);
    let dir = if path_no_query.ends_with('/') {
        path_no_query
    } else {
        match path_no_query.rfind('/') {
            Some(i) => &path_no_query[..=i],
            None => "/",
        }
    };
    format!("{}{}{}", origin, dir, control)
}

/// Pick the video track's SETUP URL from an SDP body.
///
/// Standard RTSP servers put `a=control:trackID=…` inside the `m=video`
/// section and expect SETUP on that track URL; servers that omit it (the
/// operator `.smil` endpoints) fall back to the target URL itself.
fn sdp_video_control(sdp: &str, base: &str) -> Option<String> {
    let mut in_video = false;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(media) = line.strip_prefix("m=") {
            in_video = media.starts_with("video");
            if !in_video {
                continue;
            }
        }
        if in_video {
            if let Some(control) = line.strip_prefix("a=control:") {
                let control = control.trim();
                if !control.is_empty() && control != "*" {
                    return Some(resolve_sdp_control(base, control));
                }
            }
        }
    }
    None
}

/// Probe a unicast RTSP source over TCP-interleaved RTP.
///
/// Mirrors the `/rtsp/*` relay handshake: DESCRIBE (following 3xx Location,
/// bounded), optional SDP track control, SETUP `RTP/AVP/TCP;unicast;
/// interleaved=0-1`, PLAY, then strip the interleaved `$` framing and RTP
/// headers until the first SPS parses. Bounded by the configured timeout and a
/// 4 MiB media byte cap; any DESCRIBE/SETUP/PLAY failure returns a clear
/// reason and writes nothing.
async fn probe_rtsp(url: &str, cfg: &ProbeCfg) -> Result<ProbeOutcome, String> {
    use tokio::io::AsyncReadExt;

    let started = Instant::now();
    let deadline = started + cfg.timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());

    let mut target = upstream::parse_rtsp_url(url)
        .ok_or_else(|| format!("无效的 RTSP 地址：{}", redact_userinfo(url)))?;
    let iface = cfg.unicast_interface.as_deref();
    let mut client: Option<upstream::RtspClient> = None;
    let mut describe = None;
    for hop in 0..=RTSP_PROBE_MAX_REDIRECTS {
        let rem = remaining();
        if rem.is_zero() {
            return Err(format!(
                "RTSP 探测超时（{} ms）：DESCRIBE 未完成",
                cfg.timeout.as_millis()
            ));
        }
        let mut candidate = tokio::time::timeout(
            rem,
            upstream::RtspClient::connect(&target.host, target.port, iface, &cfg.upstream_policy),
        )
        .await
        .map_err(|_| format!("RTSP 连接超时：{}:{}", target.host, target.port))?
        .map_err(|e| format!("RTSP 连接 {}:{} 失败：{}", target.host, target.port, e))?;
        if let Some(ua) = cfg.upstream_user_agent.as_deref() {
            candidate.set_user_agent(ua);
        }
        let reply = tokio::time::timeout(
            remaining(),
            candidate.request(
                "DESCRIBE",
                &target.url(),
                None,
                &[("Accept", "application/sdp")],
            ),
        )
        .await
        .map_err(|_| format!("RTSP DESCRIBE 超时（{} ms）", cfg.timeout.as_millis()))?
        .map_err(|e| format!("RTSP DESCRIBE 失败：{}", e))?;
        if (300..400).contains(&reply.status) {
            let location = reply
                .header("location")
                .map(str::to_string)
                .ok_or_else(|| format!("RTSP DESCRIBE 重定向 {} 但缺少 Location", reply.status))?;
            if hop == RTSP_PROBE_MAX_REDIRECTS {
                return Err(format!(
                    "RTSP DESCRIBE 重定向超过 {} 次",
                    RTSP_PROBE_MAX_REDIRECTS
                ));
            }
            target = upstream::resolve_rtsp_redirect(&target, &location)
                .map_err(|e| format!("RTSP 重定向无效：{}", e))?;
            continue;
        }
        if !(200..300).contains(&reply.status) {
            return Err(format!("RTSP DESCRIBE 返回 {}", reply.status));
        }
        describe = Some(reply);
        client = Some(candidate);
        break;
    }
    let describe = describe.ok_or_else(|| "RTSP DESCRIBE 未取得有效响应".to_string())?;
    let mut client = client.expect("client is set with describe");

    let target_url = target.url();
    let base = describe
        .header("content-base")
        .map(str::to_string)
        .unwrap_or_else(|| target_url.clone());
    let sdp = String::from_utf8_lossy(&describe.body);
    let setup_url = sdp_video_control(&sdp, &base).unwrap_or_else(|| target_url.clone());

    let setup = tokio::time::timeout(
        remaining(),
        client.request(
            "SETUP",
            &setup_url,
            None,
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        ),
    )
    .await
    .map_err(|_| format!("RTSP SETUP 超时（{} ms）", cfg.timeout.as_millis()))?
    .map_err(|e| format!("RTSP SETUP 失败：{}", e))?;
    if !(200..300).contains(&setup.status) {
        return Err(format!(
            "RTSP SETUP 返回 {}（该源可能只接受 UDP 传输）",
            setup.status
        ));
    }
    let transport = setup.header("transport").unwrap_or("").to_string();
    let Some((rtp_channel, _rtcp_channel)) = upstream::interleaved_channels(&transport) else {
        return Err(format!(
            "RTSP SETUP 未协商 TCP 交织传输（{}）",
            if transport.is_empty() {
                "无 Transport"
            } else {
                transport.as_str()
            }
        ));
    };
    let session = setup
        .header("session")
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());

    let play = tokio::time::timeout(
        remaining(),
        client.request(
            "PLAY",
            &target_url,
            session.as_deref(),
            &[("Range", "npt=0.000-")],
        ),
    )
    .await
    .map_err(|_| format!("RTSP PLAY 超时（{} ms）", cfg.timeout.as_millis()))?
    .map_err(|e| format!("RTSP PLAY 失败：{}", e))?;
    if !(200..300).contains(&play.status) {
        return Err(format!("RTSP PLAY 返回 {}", play.status));
    }

    let (mut tcp, initial) = client.into_parts();
    let mut buf = initial;
    let mut finder = SpsFinder::new();
    let mut bytes: u64 = 0;
    let mut hit_cap = false;
    let mut eof = false;
    let mut read_err: Option<String> = None;
    let mut found = None;
    let mut read_buf = [0u8; 64 * 1024];
    'probe: loop {
        // Drain every complete interleaved frame currently buffered.
        loop {
            if let Some((channel, len, total)) = upstream::parse_interleaved(&buf) {
                let payload = buf[4..4 + len].to_vec();
                buf.drain(..total);
                if channel != rtp_channel {
                    continue;
                }
                let ts = omni_core_network::strip_rtp_payload(&payload);
                if ts.is_empty() {
                    continue;
                }
                bytes += ts.len() as u64;
                if let Some(info) = finder.feed(ts) {
                    found = Some(info);
                    break 'probe;
                }
                if bytes >= MAX_RTSP_BYTES {
                    hit_cap = true;
                    break 'probe;
                }
                continue;
            }
            if buf.first() == Some(&0x24) {
                break; // incomplete `$` frame: read more bytes
            }
            match buf.iter().position(|b| *b == 0x24) {
                Some(pos) => {
                    buf.drain(..pos);
                    continue;
                }
                None => {
                    let keep = buf.len().saturating_sub(3);
                    buf.drain(..keep);
                    break;
                }
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= cfg.timeout {
            break;
        }
        let wait = cfg.timeout - elapsed;
        match tokio::time::timeout(wait, tcp.read(&mut read_buf)).await {
            Ok(Ok(0)) => {
                eof = true;
                break;
            }
            Ok(Ok(n)) => buf.extend_from_slice(&read_buf[..n]),
            Ok(Err(e)) => {
                read_err = Some(e.to_string());
                break;
            }
            Err(_) => break,
        }
    }

    let elapsed = started.elapsed();
    let mut out = ProbeOutcome {
        info: found,
        fps_from_pts: finder.fps_from_pts(),
        bytes,
        elapsed,
        reason: None,
    };
    if out.info.is_none() {
        out.reason = Some(if hit_cap {
            format!(
                "RTSP 读取达到上限 {} MiB，仍未解析到 SPS（已收 {} 字节，耗时 {} ms）",
                MAX_RTSP_BYTES / (1024 * 1024),
                bytes,
                elapsed.as_millis()
            )
        } else if let Some(e) = read_err {
            format!("RTSP 读取失败：{}（已收 {} 字节）", e, bytes)
        } else if eof && bytes == 0 {
            format!(
                "RTSP 连接提前关闭（{} ms，未收到媒体数据）",
                elapsed.as_millis()
            )
        } else {
            format!(
                "RTSP {} ms 内未解析到 SPS（已收 {} 字节）",
                cfg.timeout.as_millis(),
                bytes
            )
        });
    }
    Ok(out)
}

/// Hide `user:pass@` when reporting a malformed/refused URL.
fn redact_userinfo(url: &str) -> String {
    match url.find("://") {
        Some(i) => {
            let rest = &url[i + 3..];
            match rest.split_once('@') {
                Some((_, host)) => format!("{}://{}", &url[..i], host),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    }
}

/// Resolve a possibly relative playlist URI against the playlist URL.
fn resolve_url(base: &str, uri: &str) -> String {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_string();
    }
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let (origin, path) = match base[scheme_end..].find('/') {
        Some(i) => (&base[..scheme_end + i], &base[scheme_end + i..]),
        None => (base, "/"),
    };
    if uri.starts_with('/') {
        return format!("{}{}", origin, uri);
    }
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "/",
    };
    format!("{}{}{}", origin, dir, uri)
}

/// Quality label used by the engine's tail (`UHD` / `HD` / `SD`).
fn quality_label(outcome: &ProbeOutcome) -> Option<&'static str> {
    outcome.info.as_ref().map(|i| i.quality().label())
}

/// Does this source already carry a quality label?
///
/// The capture/import path writes `extra.tag` (`组播-HD` …) from the portal's
/// own class, so such a source is already answered and must not be probed
/// again — a probe pulls real traffic. `extra.quality` means an earlier probe
/// already measured it. Only unlabelled sources (third-party / supplement /
/// hand-imported lists) are probed by default; `?all=1` forces a re-measure.
fn already_labelled(item: &Value) -> bool {
    let extra = item.get("extra");
    let present = |key: &str| {
        extra
            .and_then(|e| e.get(key))
            .map(|v| match v {
                Value::String(s) => !s.trim().is_empty(),
                Value::Null => false,
                _ => true,
            })
            .unwrap_or(false)
    };
    present("tag") || present("quality")
}

/// Write the probe result onto one source item.
///
/// Update policy (2026-12-31): a probe only **fills missing** quality data.
/// A source that already carries a quality label (`extra.tag` or
/// `extra.quality`) is never overwritten — the same address normally keeps the
/// same class, and a forced `?all=1` re-measure must not clobber captured
/// labels, dimensions, codec or `portal_tag`. Existing non-empty fields are
/// preserved; only absent keys are filled from the measurement.
///
/// The tail is deliberately `<mode>-<quality>` only; frame rate is not part of
/// the probe's quality metrics (an existing legacy `extra.fps` is left alone).
fn apply_outcome(item: &mut Value, outcome: &ProbeOutcome) -> Option<Value> {
    let info = outcome.info.as_ref()?;
    // Defence in depth: even if a future parser lets a dirty SPS through, the
    // persistence layer refuses implausible dimensions (all four dirty samples
    // observed on device were <160 wide or <120 high).
    if !info.is_plausible() {
        return None;
    }
    let extra_before = item.get("extra").and_then(|v| v.as_object()).cloned();
    let has_value = |extra: &Option<Map<String, Value>>, key: &str| {
        extra
            .as_ref()
            .and_then(|e| e.get(key))
            .map(|v| match v {
                Value::String(s) => !s.trim().is_empty(),
                Value::Null => false,
                _ => true,
            })
            .unwrap_or(false)
    };
    let already_labelled = has_value(&extra_before, "tag") || has_value(&extra_before, "quality");
    let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
    // Explicit source family wins over URL inference (P1); legacy rows still
    // fall back to the multicast target detector.
    let explicit_type = item
        .get("source_type")
        .and_then(|v| v.as_str())
        .and_then(SourceType::parse);
    let source_type = explicit_type.unwrap_or_else(|| {
        if multicast_target(url).is_some() {
            SourceType::Multicast
        } else {
            SourceType::Unicast
        }
    });
    let mode = if source_type.is_multicast() {
        "组播"
    } else {
        "单播"
    };
    let tag = format!("{}-{}", mode, info.quality().label());
    let mut summary = json!({
        "quality": info.quality().label(),
        "width": info.width,
        "height": info.height,
        "codec": info.codec,
        "elapsed_ms": outcome.elapsed.as_millis() as u64,
        "bytes": outcome.bytes,
        "applied": !already_labelled,
    });
    if already_labelled {
        // Keep the existing source data untouched; report what was measured.
        summary["preserved"] = json!(true);
        return Some(summary);
    }
    let mut extra = extra_before.unwrap_or_default();
    if !has_value(&Some(extra.clone()), "quality") {
        extra.insert("quality".into(), json!(info.quality().label()));
    }
    if !has_value(&Some(extra.clone()), "width") {
        extra.insert("width".into(), json!(info.width));
    }
    if !has_value(&Some(extra.clone()), "height") {
        extra.insert("height".into(), json!(info.height));
    }
    if !has_value(&Some(extra.clone()), "codec") {
        extra.insert("codec".into(), json!(info.codec));
    }
    if !has_value(&Some(extra.clone()), "tag") {
        extra.insert("tag".into(), json!(tag));
    }
    if explicit_type.is_none() && !item.get("source_type").is_some() {
        item["source_type"] = json!(source_type.as_str());
    }
    item["extra"] = Value::Object(extra);
    Some(summary)
}

async fn probe_channel_sources(
    state: &Arc<AppState>,
    number: i64,
    sources_json: &str,
    cfg: &ProbeCfg,
    all: bool,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let mut sources: Vec<Value> = serde_json::from_str(sources_json).unwrap_or_default();
    let mut results = Vec::new();
    // One pull per distinct address: duplicate URLs in the same channel reuse
    // the first measurement instead of pulling the stream again.
    let mut cache: std::collections::HashMap<String, Result<ProbeOutcome, String>> =
        std::collections::HashMap::new();
    for (idx, item) in sources.iter_mut().enumerate() {
        let Some(url) = item.get("url").and_then(|v| v.as_str()).map(str::to_string) else {
            continue;
        };
        if !all && already_labelled(item) {
            results.push(json!({
                "index": idx,
                "url": url,
                "ok": false,
                "skipped": true,
                "reason": "已有画质标签（抓取/导入），未探测；?all=1 可强制重测",
            }));
            continue;
        }
        if !cache.contains_key(&url) {
            cache.insert(url.clone(), probe_source(&url, cfg).await);
        }
        let outcome = cache.get(&url).cloned().unwrap_or_else(|| {
            Err("探测结果缺失".to_string())
        });
        let entry = match outcome {
            Ok(o) => {
                let summary = apply_outcome(item, &o);
                let reason = o.reason.clone().or_else(|| {
                    summary
                        .is_none()
                        .then(|| "SPS 宽高不合理，已丢弃（未写入任何字段）".to_string())
                });
                json!({
                    "index": idx,
                    "url": url,
                    "ok": summary.is_some(),
                    "result": summary,
                    "reason": reason,
                })
            }
            Err(e) => json!({"index": idx, "url": url, "ok": false, "reason": e}),
        };
        results.push(entry);
    }
    let _ = state; // persistence happens in the caller
    Ok((sources, results))
}

async fn persist_sources(
    state: &Arc<AppState>,
    number: i64,
    sources: &[Value],
) -> Result<(), String> {
    let payload = serde_json::to_string(sources).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE logical_channels SET sources = ?, updated_at = strftime('%s','now') WHERE number = ?",
    )
    .bind(&payload)
    .bind(number)
    .execute(&state.db)
    .await
    .map_err(|e| format!("写入频道 {} 失败：{}", number, e))?;
    Ok(())
}

/// POST /api/channels/:id/quality-probe - probe one channel's sources.
///
/// Only sources without a quality label are probed (third-party / supplement /
/// hand-imported lists); `?all=1` re-measures every source.
pub async fn probe_channel_handler(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<i64>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let cfg = ProbeCfg::from_state(&state);
    if !cfg.enabled {
        return ApiResponse::<Value>::error_with_status(
            axum::http::StatusCode::BAD_REQUEST,
            "质量探测未启用（[network] quality_probe_enabled = false）",
        )
        .into_response();
    }
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT COALESCE(name,''), COALESCE(sources,'[]') FROM logical_channels WHERE number = ?",
    )
    .bind(channel_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();
    let Some((name, sources_json)) = row else {
        return ApiResponse::<Value>::error_with_status(
            axum::http::StatusCode::NOT_FOUND,
            format!("频道 {} 不存在", channel_id),
        )
        .into_response();
    };

    let all = matches!(
        params.get("all").map(|v| v.trim()),
        Some("1") | Some("true") | Some("yes")
    );
    let (sources, results) =
        match probe_channel_sources(&state, channel_id, &sources_json, &cfg, all).await {
            Ok(v) => v,
            Err(e) => return ApiResponse::<Value>::error(e).into_response(),
        };
    let before: Vec<Value> = serde_json::from_str(&sources_json).unwrap_or_default();
    if before != sources {
        if let Err(e) = persist_sources(&state, channel_id, &sources).await {
            return ApiResponse::<Value>::error(e).into_response();
        }
        state.reload_channels().await;
        state.refresh_playback_catalog().await;
    }

    ApiResponse::success(json!({
        "channel": channel_id,
        "name": name,
        "sources": results,
    }))
    .into_response()
}

/// POST /api/channels/quality-probe - probe every channel, bounded by
/// `quality_probe_concurrency`.
///
/// Sources that already carry a quality label (capture/import `extra.tag`, or
/// an earlier probe's `extra.quality`) are skipped and reported with
/// `"skipped": true`; `?all=1` re-measures everything. `?only_missing=1` is
/// still accepted and is now the default behaviour.
pub async fn probe_all_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let cfg = ProbeCfg::from_state(&state);
    if !cfg.enabled {
        return ApiResponse::<Value>::error_with_status(
            axum::http::StatusCode::BAD_REQUEST,
            "质量探测未启用（[network] quality_probe_enabled = false）",
        )
        .into_response();
    }
    let all = matches!(
        params.get("all").map(|v| v.trim()),
        Some("1") | Some("true") | Some("yes")
    );

    let rows: Vec<(i64, String, String)> = match sqlx::query_as(
        "SELECT COALESCE(number,0), COALESCE(name,''), COALESCE(sources,'[]') FROM logical_channels",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return ApiResponse::<Value>::error(format!("读取频道失败：{}", e)).into_response(),
    };

    let sem = Arc::new(tokio::sync::Semaphore::new(cfg.concurrency));
    let mut handles = Vec::new();
    for (number, name, sources_json) in rows {
        let state = state.clone();
        let cfg = cfg.clone();
        let sem = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let mut sources: Vec<Value> = serde_json::from_str(&sources_json).unwrap_or_default();
            let mut results = Vec::new();
            let mut changed = false;
            let mut cache: std::collections::HashMap<String, Result<ProbeOutcome, String>> =
                std::collections::HashMap::new();
            for (idx, item) in sources.iter_mut().enumerate() {
                let Some(url) = item.get("url").and_then(|v| v.as_str()).map(str::to_string) else {
                    continue;
                };
                if !all && already_labelled(item) {
                    results.push(json!({
                        "index": idx, "url": url,
                        "ok": false, "skipped": true,
                        "reason": "已有画质标签（抓取/导入），未探测；?all=1 可强制重测",
                    }));
                    continue;
                }
                if !cache.contains_key(&url) {
                    cache.insert(url.clone(), probe_source(&url, &cfg).await);
                }
                let outcome = cache.get(&url).cloned().unwrap_or_else(|| {
                    Err("探测结果缺失".to_string())
                });
                match outcome {
                    Ok(o) => {
                        let summary = apply_outcome(item, &o);
                        if summary
                            .as_ref()
                            .map(|s| s["applied"] == json!(true))
                            .unwrap_or(false)
                        {
                            changed = true;
                        }
                        let reason = o.reason.clone().or_else(|| {
                            summary
                                .is_none()
                                .then(|| "SPS 宽高不合理，已丢弃（未写入任何字段）".to_string())
                        });
                        results.push(json!({
                            "index": idx, "url": url,
                            "ok": summary.is_some(), "result": summary, "reason": reason,
                        }));
                    }
                    Err(e) => {
                        results.push(json!({"index": idx, "url": url, "ok": false, "reason": e}))
                    }
                }
            }
            if changed {
                if let Err(e) = persist_sources(&state, number, &sources).await {
                    return (number, name, results, Some(e));
                }
            }
            (number, name, results, None)
        }));
    }

    let mut channels = Vec::new();
    let mut probed = 0usize;
    let mut ok = 0usize;
    let mut skipped = 0usize;
    for h in handles {
        if let Ok((number, name, results, err)) = h.await {
            let is_skipped = |r: &Value| r["skipped"] == json!(true);
            probed += results.iter().filter(|r| !is_skipped(r)).count();
            skipped += results.iter().filter(|r| is_skipped(r)).count();
            ok += results.iter().filter(|r| r["ok"] == json!(true)).count();
            channels.push(json!({
                "channel": number, "name": name,
                "error": err, "sources": results,
            }));
        }
    }
    state.reload_channels().await;
    state.refresh_playback_catalog().await;

    ApiResponse::success(json!({
        "probed": probed,
        "ok": ok,
        "failed": probed - ok,
        "skipped": skipped,
        "channels": channels,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multicast_targets() {
        assert_eq!(
            multicast_target("rtp://239.76.253.151:9000?fcc=124.232.149.47:15970"),
            Some(("239.76.253.151".parse().unwrap(), 9000))
        );
        assert_eq!(
            multicast_target("udp://239.76.252.112:9000"),
            Some(("239.76.252.112".parse().unwrap(), 9000))
        );
        assert_eq!(
            multicast_target("http://12.12.12.254:8090/rtp/239.76.253.62:9000$组播4K"),
            Some(("239.76.253.62".parse().unwrap(), 9000))
        );
        assert_eq!(
            multicast_target("http://124.232.231.172:8089/x/index.m3u8"),
            None
        );
        assert_eq!(multicast_target("rtsp://61.150.162.201/PLTV/x.smil"), None);
    }

    #[test]
    fn strips_a_quality_tail_from_a_url() {
        assert_eq!(
            strip_tail("http://h/index.m3u8?zte_offset=30$单播FHD"),
            "http://h/index.m3u8?zte_offset=30"
        );
        assert_eq!(strip_tail("http://h/a$b/c"), "http://h/a$b/c");
        assert_eq!(strip_tail("http://h/index.m3u8"), "http://h/index.m3u8");
    }

    #[test]
    fn resolves_playlist_uris() {
        assert_eq!(
            resolve_url("http://h:8080/a/b/index.m3u8", "1000.m3u8"),
            "http://h:8080/a/b/1000.m3u8"
        );
        assert_eq!(
            resolve_url("http://h:8080/a/index.m3u8", "/x/1.ts"),
            "http://h:8080/x/1.ts"
        );
        assert_eq!(
            resolve_url("http://h:8080/a/index.m3u8", "http://o/2.ts"),
            "http://o/2.ts"
        );
    }

    #[test]
    fn writes_quality_and_keeps_the_captured_tail_as_portal_tag() {
        let outcome = ProbeOutcome {
            info: Some(omni_core_network::sps::VideoInfo {
                codec: "h264",
                width: 1920,
                height: 1080,
                fps: Some(50.0),
            }),
            fps_from_pts: None,
            bytes: 1024,
            elapsed: Duration::from_millis(120),
            reason: None,
        };
        let mut item = json!({"url": "rtp://239.76.253.151:9000"});
        let summary = apply_outcome(&mut item, &outcome).expect("summary");
        assert_eq!(summary["quality"], json!("HD"));
        // The tail carries mode + quality only — never a frame rate.
        assert_eq!(item["extra"]["tag"], json!("组播-HD"));
        // Quality metrics exclude frame rate entirely (even when the SPS/VUI
        // reported one).
        assert!(item["extra"].get("fps").is_none(), "{item}");
        assert!(summary.get("fps").is_none(), "{summary}");
        assert_eq!(item["extra"]["quality"], json!("HD"));
        assert_eq!(item["extra"]["width"], json!(1920));
        assert_eq!(item["extra"]["height"], json!(1080));
        assert_eq!(item["extra"]["codec"], json!("h264"));

        // A re-measure never overwrites an already-labelled source: the same
        // address keeps its captured/probed label and extra fields.
        let mut tagged = json!({
            "url": "rtp://239.76.253.151:9000",
            "extra": {"tag": "组播-HD-50fps", "fps": 50.0}
        });
        let summary = apply_outcome(&mut tagged, &outcome).expect("summary");
        assert_eq!(summary["applied"], json!(false));
        assert_eq!(summary["preserved"], json!(true));
        assert_eq!(tagged["extra"]["tag"], json!("组播-HD-50fps"));
        assert!(tagged["extra"].get("portal_tag").is_none(), "{tagged}");
        assert_eq!(tagged["extra"]["fps"], json!(50.0));

        // An earlier probe result (`quality` present) is preserved too, and an
        // existing `portal_tag` is never overwritten.
        let mut reprobed = json!({
            "url": "rtp://239.76.253.151:9000",
            "extra": {"tag": "组播-SD", "quality": "SD", "portal_tag": "组播-SD-25fps"}
        });
        let summary = apply_outcome(&mut reprobed, &outcome).expect("summary");
        assert_eq!(summary["applied"], json!(false));
        assert_eq!(reprobed["extra"]["tag"], json!("组播-SD"));
        assert_eq!(reprobed["extra"]["quality"], json!("SD"));
        assert_eq!(reprobed["extra"]["portal_tag"], json!("组播-SD-25fps"));

        // An unlabelled source with partial data only gets its missing fields
        // filled; existing non-empty values stay as they were.
        let mut partial = json!({
            "url": "rtp://239.76.253.151:9000",
            "extra": {"width": 1280, "tag": ""}
        });
        let summary = apply_outcome(&mut partial, &outcome).expect("summary");
        assert_eq!(summary["applied"], json!(true));
        assert_eq!(partial["extra"]["width"], json!(1280));
        assert_eq!(partial["extra"]["height"], json!(1080));
        assert_eq!(partial["extra"]["tag"], json!("组播-HD"));
    }

    #[test]
    fn skips_sources_that_already_carry_a_label() {
        assert!(!already_labelled(
            &json!({"url": "rtp://239.76.253.151:9000"})
        ));
        assert!(!already_labelled(&json!({"url": "rtp://x", "extra": {}})));
        assert!(!already_labelled(
            &json!({"url": "rtp://x", "extra": {"tag": "  "}})
        ));
        assert!(already_labelled(
            &json!({"url": "rtp://x", "extra": {"tag": "组播-HD"}})
        ));
        assert!(already_labelled(
            &json!({"url": "rtp://x", "extra": {"quality": "HD"}})
        ));
    }

    #[test]
    fn tail_mode_follows_the_explicit_source_type() {
        let outcome = ProbeOutcome {
            info: Some(omni_core_network::sps::VideoInfo {
                codec: "h264",
                width: 1920,
                height: 1080,
                fps: Some(25.0),
            }),
            fps_from_pts: None,
            bytes: 1024,
            elapsed: Duration::from_millis(100),
            reason: None,
        };
        // A gateway-shaped URL explicitly tagged unicast keeps the unicast tail.
        let mut item = json!({
            "url": "http://gw/live/10.0.0.1:8080/index.m3u8",
            "source_type": "unicast"
        });
        apply_outcome(&mut item, &outcome);
        assert_eq!(item["extra"]["tag"], json!("单播-HD"));
        // A legacy row without the field gets it backfilled from URL inference.
        let mut legacy = json!({"url": "rtp://239.76.253.151:9000"});
        apply_outcome(&mut legacy, &outcome);
        assert_eq!(legacy["source_type"], json!("multicast"));
        assert_eq!(legacy["extra"]["tag"], json!("组播-HD"));
    }

    #[test]
    fn tail_ignores_an_unreliable_pts_frame_rate() {
        let outcome = ProbeOutcome {
            info: Some(omni_core_network::sps::VideoInfo {
                codec: "hevc",
                width: 3840,
                height: 2160,
                fps: None,
            }),
            fps_from_pts: Some(0.97),
            bytes: 4096,
            elapsed: Duration::from_millis(300),
            reason: None,
        };
        let mut item = json!({"url": "http://h/index.m3u8"});
        let summary = apply_outcome(&mut item, &outcome).expect("summary");
        assert_eq!(item["extra"]["tag"], json!("单播-UHD"));
        assert!(item["extra"].get("fps").is_none());
        assert!(summary.get("fps").is_none());
    }

    #[test]
    fn probe_matrix_covers_multicast_and_unicast_uhd_hd_sd_without_fps() {
        let cases = [
            (
                "rtp://239.76.253.151:9000",
                "multicast",
                "组播",
                3840,
                2160,
                "UHD",
            ),
            (
                "rtp://239.76.253.152:9000",
                "multicast",
                "组播",
                1920,
                1080,
                "HD",
            ),
            (
                "rtp://239.76.253.153:9000",
                "multicast",
                "组播",
                720,
                576,
                "SD",
            ),
            (
                "http://10.0.0.5:8080/live.m3u8",
                "unicast",
                "单播",
                3840,
                2160,
                "UHD",
            ),
            (
                "http://10.0.0.5:8080/live.m3u8",
                "unicast",
                "单播",
                1920,
                1080,
                "HD",
            ),
            (
                "http://10.0.0.5:8080/live.m3u8",
                "unicast",
                "单播",
                720,
                576,
                "SD",
            ),
        ];
        for (url, source_type, mode, width, height, quality) in cases {
            let outcome = ProbeOutcome {
                info: Some(omni_core_network::sps::VideoInfo {
                    codec: "h264",
                    width,
                    height,
                    fps: Some(50.0),
                }),
                fps_from_pts: Some(25.0),
                bytes: 2048,
                elapsed: Duration::from_millis(80),
                reason: None,
            };
            let mut item = json!({"url": url, "source_type": source_type});
            let summary = apply_outcome(&mut item, &outcome).expect("summary");
            assert_eq!(
                item["extra"]["tag"],
                json!(format!("{mode}-{quality}")),
                "{url} {width}x{height}"
            );
            assert_eq!(item["extra"]["quality"], json!(quality), "{url}");
            assert_eq!(item["extra"]["width"], json!(width));
            assert_eq!(item["extra"]["height"], json!(height));
            assert_eq!(item["source_type"], json!(source_type));
            assert!(item["extra"].get("fps").is_none(), "{url} kept fps: {item}");
            assert!(summary.get("fps").is_none(), "{url} kept fps: {summary}");
        }
    }

    #[test]
    fn implausible_dimensions_are_never_persisted() {
        for (width, height) in [(12, 8), (1, 5), (32, 416), (112, 16)] {
            let outcome = ProbeOutcome {
                info: Some(omni_core_network::sps::VideoInfo {
                    codec: "h264",
                    width,
                    height,
                    fps: None,
                }),
                fps_from_pts: None,
                bytes: 1024,
                elapsed: Duration::from_millis(50),
                reason: None,
            };
            let mut item = json!({"url": "rtp://239.76.253.151:9000"});
            assert!(
                apply_outcome(&mut item, &outcome).is_none(),
                "{width}x{height} must be rejected"
            );
            assert!(
                item.get("extra").is_none(),
                "nothing written for {width}x{height}"
            );
        }
    }

    fn ts_with_h264_sps() -> Vec<u8> {
        const TS_PACKET: usize = 188;
        fn packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
            let mut p = vec![0u8; TS_PACKET];
            p[0] = 0x47;
            p[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
            p[2] = (pid & 0xFF) as u8;
            p[3] = 0x10;
            let n = payload.len().min(TS_PACKET - 4);
            p[4..4 + n].copy_from_slice(&payload[..n]);
            p
        }
        const H264_SPS: &[u8] = &[
            0x67, 0x64, 0x00, 0x29, 0xac, 0x2b, 0x40, 0x3c, 0x02, 0x23, 0xef, 0x01, 0x10, 0x00,
            0x00, 0x3e, 0x80, 0x00, 0x0c, 0x35, 0x0e, 0x00, 0x00, 0x30, 0x1e, 0xe6, 0x20, 0x00,
            0x02, 0xb4, 0x62, 0x6e, 0xf2, 0xe0, 0xf8, 0xe1, 0x35, 0x00, 0x00,
        ];
        let mut out = Vec::new();
        let pat: Vec<u8> = vec![
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut pat_payload = vec![0x00u8];
        pat_payload.extend_from_slice(&pat);
        out.extend(packet(0, true, &pat_payload));
        let pmt: Vec<u8> = vec![
            0x02, 0xB0, 0x12, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x00, 0xF0, 0x00, 0x1B, 0xE1,
            0x00, 0xF0, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut pmt_payload = vec![0x00u8];
        pmt_payload.extend_from_slice(&pmt);
        out.extend(packet(0x1000, true, &pmt_payload));
        let mut es = vec![0u8, 0, 0, 1];
        es.extend_from_slice(H264_SPS);
        let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes.extend_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
        pes.extend_from_slice(&es);
        out.extend(packet(0x0100, true, &pes));
        out
    }

    #[test]
    fn resolves_sdp_video_control_values() {
        let sdp = "v=0\r\nm=audio 0 RTP/AVP 14\r\na=control:audio\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=1\r\n";
        assert_eq!(
            sdp_video_control(sdp, "rtsp://h:554/live/index.smil").as_deref(),
            Some("rtsp://h:554/live/trackID=1")
        );
        assert_eq!(
            sdp_video_control(
                "m=video 0 RTP/AVP 33\r\na=control:rtsp://edge/v",
                "rtsp://h/a"
            )
            .as_deref(),
            Some("rtsp://edge/v")
        );
        assert_eq!(
            sdp_video_control("m=video 0 RTP/AVP 33\r\n", "rtsp://h/a"),
            None
        );
    }

    #[tokio::test]
    async fn rtsp_probe_reads_interleaved_sps_via_sdp_track_control() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ts = ts_with_h264_sps();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut media_sent = false;
            for _ in 0..3 {
                let head = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        buf.drain(..pos + 4);
                        break head;
                    }
                    let mut tmp = [0u8; 4096];
                    let n = sock.read(&mut tmp).await.unwrap();
                    assert!(n > 0, "client closed before handshake finished");
                    buf.extend_from_slice(&tmp[..n]);
                };
                let first = head.lines().next().unwrap_or("");
                let method = first.split_whitespace().next().unwrap_or("");
                match method {
                    "DESCRIBE" => {
                        let body = "v=0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=1\r\n";
                        let resp = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "SETUP" => {
                        assert!(first.contains("/live/trackID=1"), "SETUP {first}");
                        let resp = "RTSP/1.0 200 OK\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 12345678\r\n\r\n";
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "PLAY" => {
                        assert!(first.contains("/live/index.smil"), "PLAY {first}");
                        let resp = "RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: 12345678\r\n\r\n";
                        sock.write_all(resp.as_bytes()).await.unwrap();
                        let mut rtp = vec![0x80u8, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
                        rtp.extend_from_slice(&ts);
                        let len = u16::try_from(rtp.len()).unwrap();
                        let frame = [
                            &[0x24, 0, len.to_be_bytes()[0], len.to_be_bytes()[1]][..],
                            &rtp,
                        ]
                        .concat();
                        sock.write_all(&frame).await.unwrap();
                        media_sent = true;
                        break;
                    }
                    other => panic!("unexpected RTSP method {other}"),
                }
            }
            assert!(media_sent);
        });
        let cfg = ProbeCfg {
            enabled: true,
            timeout: Duration::from_secs(2),
            concurrency: 1,
            multicast_interface: None,
            unicast_interface: None,
            upstream_policy: Arc::new(UpstreamPolicy::from_allowlist(&["127.0.0.0/8".into()])),
            upstream_user_agent: None,
        };
        let outcome = probe_source(&format!("rtsp://{}/live/index.smil$单播-HD", addr), &cfg)
            .await
            .expect("rtsp probe");
        let info = outcome.info.expect("sps");
        assert_eq!((info.codec, info.width, info.height), ("h264", 1920, 1080));
        assert!(outcome.reason.is_none(), "{:?}", outcome.reason);
        assert!(outcome.bytes >= 564);
        server.await.unwrap();
    }
}
