//! SPS quality probe API — the gap filler for sources that carry no label.
//!
//! Reads a source's real resolution from the stream itself (see
//! [`omni_core_network::quality_probe`]) and persists it on the source, so a
//! third-party / supplement / hand-imported source can carry a quality tail
//! like the captured ones do.
//!
//! Sources that already carry a label from the capture or the import are
//! skipped by default (see [`already_labelled`]); `?all=1` re-measures
//! everything and the measured class then wins, with the captured tail kept as
//! `extra.portal_tag`.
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

/// Hard cap on bytes read from a unicast source (a probe that never finds an
/// SPS must not download an endless segment).
const MAX_HTTP_BYTES: usize = 8 << 20;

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
}

impl ProbeCfg {
    pub fn from_settings(s: &omni_core_logic::settings::Settings) -> Self {
        Self {
            enabled: s.network.quality_probe_enabled,
            timeout: Duration::from_millis(
                s.network.quality_probe_timeout_ms.clamp(200, 30_000) as u64
            ),
            concurrency: s.network.quality_probe_concurrency.clamp(1, 16) as usize,
            multicast_interface: s.network.multicast_interface.clone(),
            unicast_interface: s.network.unicast_interface.clone(),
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
        let mcfg = MulticastProbeCfg {
            timeout: cfg.timeout,
            interface_ip: iface_ip,
            interface_name: cfg.multicast_interface.clone(),
        };
        return probe_multicast(group, port, &mcfg)
            .await
            .map_err(|e| format!("组播探测失败：{}", e));
    }
    if url.trim().to_ascii_lowercase().starts_with("http") {
        return probe_http(
            strip_tail(url.trim()),
            cfg.timeout,
            cfg.unicast_interface.as_deref(),
        )
        .await;
    }
    Err(format!("不支持的源类型：{}", url))
}

/// Probe a unicast source: an HLS playlist is followed to its first segment,
/// anything else is treated as a transport stream.
async fn probe_http(
    url: &str,
    timeout: Duration,
    unicast_interface: Option<&str>,
) -> Result<ProbeOutcome, String> {
    let started = Instant::now();
    let mut builder = reqwest::Client::builder().timeout(timeout);
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "fuchsia"))]
    if let Some(iface) = unicast_interface.map(str::trim).filter(|i| !i.is_empty()) {
        builder = builder.interface(iface);
    }
    let client = builder
        .build()
        .map_err(|e| format!("HTTP 客户端初始化失败：{}", e))?;

    let mut out = ProbeOutcome::default();
    let mut target = url.to_string();
    let mut finder = SpsFinder::new();

    // The operator's unicast URL is a *master* playlist pointing at a media
    // playlist that points at segments, so follow playlists until a transport
    // stream answers (bounded, so a playlist loop can never spin).
    let mut resp = None;
    for _ in 0..4 {
        let r = client
            .get(&target)
            .send()
            .await
            .map_err(|e| format!("请求 {} 失败：{}", target, e))?;
        if !r.status().is_success() {
            return Err(format!("请求 {} -> HTTP {}", target, r.status()));
        }
        let looks_playlist = r
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|c| c.contains("mpegurl") || c.contains("mpegURL"))
            .unwrap_or(false)
            || target.to_ascii_lowercase().contains(".m3u8");
        if !looks_playlist {
            resp = Some(r);
            break;
        }
        let text = r
            .text()
            .await
            .map_err(|e| format!("读取播放列表失败：{}", e))?;
        if !text.trim_start().starts_with("#EXTM3U") {
            // Not a playlist after all: feed what we have as transport stream.
            out.bytes += text.len() as u64;
            if let Some(info) = finder.feed(text.as_bytes()) {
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
    let Some(mut resp) = resp else {
        out.elapsed = started.elapsed();
        out.reason = Some("播放列表层级过深，未取到传输流".into());
        return Ok(out);
    };

    while started.elapsed() < timeout && out.bytes < MAX_HTTP_BYTES as u64 {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => return Err(format!("读取 {} 失败：{}", target, e)),
        };
        out.bytes += chunk.len() as u64;
        if let Some(info) = finder.feed(&chunk) {
            out.info = Some(info);
            break;
        }
    }

    out.fps_from_pts = finder.fps_from_pts();
    out.elapsed = started.elapsed();
    if out.info.is_none() {
        out.reason = Some(format!(
            "{} ms 内未解析到 SPS（已收 {} 字节）",
            timeout.as_millis(),
            out.bytes
        ));
    }
    Ok(out)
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
/// A measured class wins over the captured label (the capture's own wording is
/// kept as `extra.portal_tag` so nothing is lost), and the tail is deliberately
/// `<mode>-<quality>` only. Quality metrics are restricted to resolution class
/// and dimensions/codec: frame rate is **not** part of the probe's quality
/// metrics, so no `extra.fps` is written (and a legacy `extra.fps` is removed
/// when a source is re-probed).
///
/// The default endpoints never reach a labelled source (see
/// [`already_labelled`]); overwriting therefore only happens on an explicit
/// `?all=1` re-measure. A tail written by an earlier probe (the source already
/// carries `extra.quality`) is replaced without a `portal_tag` copy, so
/// `portal_tag` always means "what the capture/import said".
fn apply_outcome(item: &mut Value, outcome: &ProbeOutcome) -> Option<Value> {
    let info = outcome.info.as_ref()?;
    // Defence in depth: even if a future parser lets a dirty SPS through, the
    // persistence layer refuses implausible dimensions (all four dirty samples
    // observed on device were <160 wide or <120 high).
    if !info.is_plausible() {
        return None;
    }
    let mut extra: Map<String, Value> = item
        .get("extra")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let already_probed = extra.contains_key("quality");
    let previous_tag = extra
        .get("tag")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    extra.insert("quality".into(), json!(info.quality().label()));
    extra.insert("width".into(), json!(info.width));
    extra.insert("height".into(), json!(info.height));
    extra.insert("codec".into(), json!(info.codec));
    // Frame rate is not a quality metric on this path.
    extra.remove("fps");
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
    if explicit_type.is_none() {
        item["source_type"] = json!(source_type.as_str());
    }
    if let Some(previous) = previous_tag {
        if previous != tag && !already_probed && !extra.contains_key("portal_tag") {
            extra.insert("portal_tag".into(), json!(previous));
        }
    }
    extra.insert("tag".into(), json!(tag));
    let summary = json!({
        "quality": info.quality().label(),
        "width": info.width,
        "height": info.height,
        "codec": info.codec,
        "elapsed_ms": outcome.elapsed.as_millis() as u64,
        "bytes": outcome.bytes,
    });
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
        let outcome = probe_source(&url, cfg).await;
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
    let cfg = ProbeCfg::from_settings(&state.settings);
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
    if let Err(e) = persist_sources(&state, channel_id, &sources).await {
        return ApiResponse::<Value>::error(e).into_response();
    }
    state.reload_channels().await;
    state.refresh_playback_catalog().await;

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
    let cfg = ProbeCfg::from_settings(&state.settings);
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
                match probe_source(&url, &cfg).await {
                    Ok(o) => {
                        let summary = apply_outcome(item, &o);
                        if summary.is_some() {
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

        // A forced re-measure wins over the captured label, which is kept as
        // `portal_tag` so the operator's own wording is never lost.
        let mut tagged = json!({
            "url": "rtp://239.76.253.151:9000",
            "extra": {"tag": "组播-HD-50fps"}
        });
        apply_outcome(&mut tagged, &outcome);
        assert_eq!(tagged["extra"]["tag"], json!("组播-HD"));
        assert_eq!(tagged["extra"]["portal_tag"], json!("组播-HD-50fps"));

        // A tail written by an earlier probe is replaced without a bogus
        // `portal_tag`, and an existing `portal_tag` is never overwritten.
        let mut reprobed = json!({
            "url": "rtp://239.76.253.151:9000",
            "extra": {"tag": "组播-SD", "quality": "SD", "portal_tag": "组播-SD-25fps"}
        });
        apply_outcome(&mut reprobed, &outcome);
        assert_eq!(reprobed["extra"]["tag"], json!("组播-HD"));
        assert_eq!(reprobed["extra"]["portal_tag"], json!("组播-SD-25fps"));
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
}
