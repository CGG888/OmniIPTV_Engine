//! HTTP request handlers
//!
//! Implements REST API endpoints for channels, streams, and admin.

use axum::{
    extract::{ConnectInfo, Path, Query, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json},
};
use bytes::Bytes;
use futures_util::stream;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    os::fd::AsRawFd,
    sync::Arc,
};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;

use omni_core_logic::channel_manager::{
    FailoverConfig, SourceHealth, SourceType, WatchdogTunables,
};
use omni_core_logic::settings::Settings;
use omni_core_network::{
    parse_multicast_addr, prefer_source, prefer_source_in, same_source, same_source_in, Admission,
    ChannelKey, SourceAddr, SourcePolicy,
};

use super::config_file;
use super::m3u_exporter::{parse_m3u, ParsedM3uEntry};
use super::net_ifaces;
use super::state::AppState;
use super::web_assets;
use crate::seek;
use crate::source_plane::{
    HttpTsJoin, HttpTsResult, RtspJoin, RtspResult, SharedComplete, SharedError, SharedHttpHead,
    SharedKey, SourceKey, SourceKind,
};
use crate::upstream;

/// API response wrapper
///
/// HTTP status is carried separately (not serialized into the JSON body) so
/// that client errors such as "channel not found" map to 404 instead of an
/// indiscriminate 500.
#[derive(Serialize)]
pub struct ApiResponse<T> {
    pub success: bool,
    pub data: Option<T>,
    pub error: Option<String>,
    #[serde(skip)]
    pub status: StatusCode,
}

impl<T: Serialize> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
            status: StatusCode::OK,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }

    /// Error response with an explicit HTTP status (e.g. 404, 400).
    pub fn error_with_status(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(msg.into()),
            status,
        }
    }
}

impl<T: Serialize> IntoResponse for ApiResponse<T> {
    fn into_response(self) -> axum::response::Response {
        let json_string = serde_json::to_string(&self).unwrap();
        let body = axum::body::Body::from(json_string);

        axum::response::Response::builder()
            .status(self.status)
            .header("Content-Type", "application/json")
            .header("Cache-Control", "no-store")
            .body(body)
            .unwrap()
    }
}

/// GET /api/health - Health check endpoint
pub async fn health_check() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// GET /api/status - Server status
pub async fn get_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let channel_count = state
        .channel_manager
        .read()
        .await
        .get_channels()
        .await
        .len() as u32;
    let uptime = state.uptime_secs();

    ApiResponse::success(json!({
        "uptime_seconds": uptime,
        "channel_count": channel_count,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// GET /api/metrics - Prometheus text-format metrics export
///
/// Exposes the global `METRICS` registry from core_logic in the standard
/// Prometheus exposition format (`# HELP <name> <help>` / `# TYPE ...`).
/// Refreshes live gauges (uptime, channel count) from app state first so
/// the export reflects reality instead of registry defaults.
pub async fn get_metrics(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    use omni_core_logic::METRICS;

    let channel_count = state
        .channel_manager
        .read()
        .await
        .get_channels()
        .await
        .len() as u64;
    METRICS.uptime_seconds.set(state.uptime_secs());
    METRICS.active_channels.set(channel_count);

    let body = METRICS.export();
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )
        .body(axum::body::Body::from(body))
        .unwrap()
}

/// GET /favicon.ico - Multi-size ICO favicon (16..256 px), embedded at build time.
pub async fn favicon_ico() -> impl IntoResponse {
    let body = axum::body::Body::from(Bytes::from_static(include_bytes!("../../favicon.ico")));
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "image/x-icon")
        .header("Cache-Control", "public, max-age=86400")
        .body(body)
        .unwrap()
}

/// GET /status - Standalone connection status page (embedded asset)
pub async fn get_status_page() -> impl IntoResponse {
    web_assets::file("status/index.html")
}

/// `/api/diag` DB snapshot cache.
///
/// `get_diag` reads three read-only row-sets (channel metadata, play results,
/// watchdog verdicts) that change only on imports / watchdog writes, while the
/// `/status` and `/console` dashboards poll it up to twice a second. A 1s
/// snapshot keeps the pollers off SQLite without visible staleness on the UI;
/// the live streaming-registry part of the response is never cached.
struct DiagDbSnapshot {
    meta: Vec<(i64, Option<String>, Option<String>, Option<String>)>,
    play: Vec<(i64, i64, i64, Option<String>, i64)>,
    data: Vec<(i64, i64, String, i64)>,
    at: std::time::Instant,
}

static DIAG_DB_SNAPSHOT: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::Arc<DiagDbSnapshot>>>,
> = std::sync::OnceLock::new();

/// Row-set snapshot TTL for [`DiagDbSnapshot`].
const DIAG_DB_SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(1);

/// Return a fresh-or-cached `/api/diag` DB snapshot (see [`DiagDbSnapshot`]).
///
/// The mutex is only ever held for the short cache-hit check, never across an
/// `.await`, so a plain `std::sync::Mutex` is safe here.
async fn diag_db_snapshot(db: &sqlx::Pool<sqlx::Sqlite>) -> std::sync::Arc<DiagDbSnapshot> {
    let cache = DIAG_DB_SNAPSHOT.get_or_init(|| std::sync::Mutex::new(None));
    {
        let guard = cache.lock().unwrap();
        if let Some(snap) = guard.as_ref() {
            if snap.at.elapsed() < DIAG_DB_SNAPSHOT_TTL {
                return std::sync::Arc::clone(snap);
            }
        }
    }
    let fresh = std::sync::Arc::new(DiagDbSnapshot {
        meta: sqlx::query_as(
            "SELECT number, group_name, logo, epg_channel_id FROM logical_channels",
        )
        .fetch_all(db)
        .await
        .unwrap_or_default(),
        play: sqlx::query_as(
            "SELECT channel_id, source_index, ok, err, at_ms FROM channel_source_status
             WHERE NOT (ok = 0 AND err IS NULL)",
        )
        .fetch_all(db)
        .await
        .unwrap_or_default(),
        data: sqlx::query_as(
            "SELECT channel_id, source_index, data_state, data_at_ms
             FROM channel_source_status WHERE data_state IS NOT NULL",
        )
        .fetch_all(db)
        .await
        .unwrap_or_default(),
        at: std::time::Instant::now(),
    });
    *cache.lock().unwrap() = Some(std::sync::Arc::clone(&fresh));
    fresh
}

/// Aggregated live diagnostics snapshot shared by `GET /api/diag` and the
/// `/ws` real-time Diag frames. The payload shape is identical to the REST
/// response data: front-server stream registry (per-channel + per-client),
/// WebSocket console connections, database pool usage, and logical-channel
/// source health with circuit-breaker state.
pub(crate) async fn build_diag(state: &Arc<AppState>) -> Value {
    use std::time::{SystemTime, UNIX_EPOCH};

    // Symbolic playback keys are copied onto the channel/source rows below
    // (additive diagnostic fields).
    let playback_snapshot = state.playback_catalog.snapshot();
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let streaming = state.streaming_registry.snapshot();
    // Channel-snapshot counters (live switch, cache hits, produced/refused).
    let snap = state.streaming_registry.snapshot_stats();
    let channel_status = state.channel_manager.read().await.status_snapshot().await;

    // channel id -> display name (used to tag streaming groups with their
    // logical channel / active-or-backup role).
    let name_by_id: std::collections::HashMap<u32, String> = channel_status
        .iter()
        .map(|(c, _)| (c.id, c.name.clone()))
        .collect();

    // Read-only DB lookups below are served from a ~1s snapshot (see
    // DiagDbSnapshot) so the dashboard pollers never hammer SQLite.

    // channel number -> (group, logo, tvg_id) metadata from the DB.
    let db_rows = diag_db_snapshot(&state.db).await;
    let meta_by_number: std::collections::HashMap<
        i64,
        (Option<String>, Option<String>, Option<String>),
    > = db_rows
        .meta
        .iter()
        .cloned()
        .map(|(n, g, l, t)| (n, (g, l, t)))
        .collect();

    // Per-source play results (recorded when a user actually plays a channel
    // from the console). Key: (channel_id, source_index) → (ok, err, at_ms).
    let play_by_source: std::collections::HashMap<(i64, i64), (bool, Option<String>, i64)> =
        db_rows
            .play
            .iter()
            .cloned()
            .map(|(cid, idx, ok, err, at)| ((cid, idx), (ok != 0, err, at)))
            .collect();

    // Persisted no-data/stalled verdicts (server watchdog). Key: (channel, idx)
    // → (state, at_ms). Survives channel drain / restart.
    let data_by_source: std::collections::HashMap<(i64, i64), (String, i64)> = db_rows
        .data
        .iter()
        .cloned()
        .map(|(cid, idx, st, at)| ((cid, idx), (st, at)))
        .collect();

    // Playback-traffic ledger sample (see `web_api::playback_traffic`). Read
    // **before** the per-channel rows below, which tag each channel with its own
    // sampled RX/TX.
    let play = state.playback_traffic.metrics().await;
    // Per-address playback rates (multicast `ip:port`), so each channel row in
    // `streaming.channels[]` can carry its own RX/TX without the page having to
    // diff counters itself. Keyed exactly like the ledger's rows.
    let play_by_addr: HashMap<(String, u16), (u64, u64)> = play
        .channels
        .iter()
        .map(|c| ((c.multicast_ip.clone(), c.port), (c.rx_bps, c.tx_bps)))
        .collect();
    // Unicast rows keyed by `(mode, upstream host:port, group)` — the session's
    // own identity, so two plays through one upstream host never share a number.
    let play_by_upstream: HashMap<(String, String, String), (u64, u64)> = play
        .unicast
        .iter()
        .map(|u| {
            (
                (u.mode.to_string(), u.authority.clone(), u.group.clone()),
                (u.rx_bps, u.tx_bps),
            )
        })
        .collect();

    let streaming_channels: Vec<Value> = streaming
        .channels
        .iter()
        .map(|c| {
            let addr = omni_core_network::SourceAddr::new(c.multicast_ip, c.port);
            let channel_tag = state
                .source_policy
                .resolve_channel(addr)
                .map(|(cid, is_active)| {
                    // 1-based index of this source within the channel's list.
                    let index = channel_status
                        .iter()
                        .find(|(cc, _)| cc.id == cid)
                        .and_then(|(cc, _)| {
                            cc.sources.iter().position(|s| {
                                omni_core_network::parse_multicast_addr(&s.url) == Some(addr)
                            })
                        })
                        .map(|i| i as u32 + 1);
                    json!({
                        "id": cid,
                        "name": name_by_id.get(&cid).cloned().unwrap_or_default(),
                        "role": if is_active { "active" } else { "backup" },
                        "index": index,
                    })
                });
            json!({
                "multicast_ip": c.multicast_ip.to_string(),
                "port": c.port,
                // Playback traffic of **this** group, sampled by the ledger and
                // matched by `multicast_ip:port` (0 while the sampler has not
                // ticked or the channel just started). `rx_bps` = payload received
                // from the multicast incl. an FCC burst, `tx_bps` = payload handed
                // to this channel's viewers — the two numbers the top cards sum.
                "rx_bps": play_by_addr.get(&(c.multicast_ip.to_string(), c.port)).map(|v| v.0).unwrap_or(0),
                "tx_bps": play_by_addr.get(&(c.multicast_ip.to_string(), c.port)).map(|v| v.1).unwrap_or(0),
                "interface": c.interface.clone(),
                "lifecycle": c.lifecycle,
                "mode": c.mode,
                // FCC phase (diagnostics): none | requesting | unicast |
                // multicast | refused — lets /status show that a zap is
                // currently being served from the operator's unicast burst.
                "fcc": c.fcc,
                // Duplicates / late RTP datagrams dropped by the rx thread
                // (late-loss policy) — non-zero means the source is reordering
                // or repeating packets.
                "late_drops_total": c.late_drops_total,
                // Reorder window (rx thread, all sources): `recovered` counts
                // frames rescued from a source-side swap (delivered in order
                // instead of being dropped as late), `lost` counts frames the
                // window gave up on. Non-zero `recovered` is the proof that the
                // window is doing its job on this operator's network.
                // Reached through `GET /api/diag` → `data.streaming.channels[]`
                // (the status page's source); `/api/status` is only a stub.
                "reorder_recovered_total": c.reorder_recovered_total,
                "reorder_lost_total": c.reorder_lost_total,
                // Slots the window had to recycle (a stale occupant from an
                // earlier lap): 0 on a healthy feed, rising means the window is
                // starved by network loss.
                "reorder_recycled_total": c.reorder_recycled_total,
                // SMPTE 2022-1 FEC side channel on the multicast rx thread
                // (0 when `[qos] fec_enabled = false`).
                "fec_packets_total": c.fec_packets_total,
                "fec_recovered_total": c.fec_recovered_total,
                // Receive buffer the kernel actually granted the multicast
                // socket. Compare with `[network] recv_buffer_size`: when this is
                // far smaller, one scheduling hiccup on the rx thread is enough
                // for the kernel to drop live packets, and no engine-side queue
                // can get them back. Before the 2026-09-17 fix this read
                // ~0.34 MB while the engine had asked for 16 MB, because the
                // plain `SO_RCVBUF` call silently undid the `SO_RCVBUFFORCE`
                // that had just succeeded.
                "recv_buffer_bytes": c.recv_buffer_effective,
                // Frames the engine threw away because this client stopped
                // draining for seconds (backlog overflow) — a client-side
                // problem, never the network's. Distinguishes "my player is too
                // slow" from "the line is losing packets" without guessing.
                "pending_drops_total": c.pending_drops_total,
                // The measured rate of this channel's stream (kbit/s). Compare it
                // with each subscriber's `client_kbps`: a client below it cannot be
                // served without dropping content, and the engine's only choice is
                // *how* to drop (it does so in short, I-frame aligned live-edge
                // skips). This is what turns "why are frames dropping?" into one
                // number instead of a log dig.
                "stream_kbps": c.stream_kbps,
                // Backpressure events: the client's socket was full when a frame
                // was due. Non-zero with `pending_drops_total == 0` means the
                // player stalled and the engine absorbed it without losing a
                // frame — i.e. the stream is healthy and any *visible* glitch is
                // downstream of this engine.
                "client_stalls_total": c.pending_stalls_total,
                "channel": channel_tag,
                "viewers": c.subscriber_count,
                "packets_total": c.packets_total,
                "bytes_total": c.bytes_total,
                "dropped_subs_total": c.dropped_subs_total,
                "age_secs": c.age_secs,
                // Unified source-plane fields (T-00, v10 backlog): identical
                // shape for every source kind, so console/status JS never needs
                // per-kind handling. `verdict` is diagnostics only — failover
                // still runs in web_api::auto_failover.
                "source_kind": c.source_kind,
                "position": c.position,
                "verdict": c.verdict,
                "upstream_sessions": c.upstream_sessions,
                "last_data_secs_ago": c.last_data_secs_ago,
                "last_reason": c.last_reason,
                "subscribers": c
                    .subscribers
                    .iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "peer": s.peer.to_string(),
                            "connected_secs": s.connected_secs,
                            "idle_secs": s.idle_secs,
                            // Client-side health, so "who is slow?" is answerable
                            // from the panel: a *rising* `pending_frames` means the
                            // player drains slower than the stream arrives, and
                            // `frames_sent` sampled twice gives its drain rate.
                            "pending_frames": s.pending_frames,
                            "frames_sent": s.frames_sent,
                            "pending_drops": s.pending_drops,
                            // Socket-full events that the engine **absorbed**
                            // (the frame was queued and resumed). Non-zero with
                            // `pending_drops == 0` is healthy; only `pending_drops`
                            // / `frames_dropped` mean the picture lost frames.
                            "frames_deferred": s.frames_deferred,
                            "frames_dropped": s.frames_dropped,
                            // What this client actually takes (kbit/s) vs the
                            // channel's `stream_kbps`. `behind` is a *sustained*
                            // shortfall (link or CPU), not a hiccup; `live_skips`
                            // counts the short decodable hops the engine used to
                            // keep it near the live edge.
                            "client_kbps": s.client_kbps,
                            "behind": s.behind,
                            "live_skips": s.live_skips,
                            "live_track": s.live_track,
                            "handover_held_drops": s.handover_held_drops,
                            "handover_released": s.handover_released,
                            "handover_armed": s.handover_armed,
                        })
                    })
                    .collect::<Vec<_>>(),
            })
        })
        .collect();

    // Per-channel logo registry status (small table; join for badge column).
    let logo_status_by_number: HashMap<i64, String> =
        sqlx::query_as::<_, (i64, String)>("SELECT channel_pk, status FROM logo_registry")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();

    // Logical channels that own an EPG alias binding (auto or manual). A
    // channel "has EPG" when it declares a tvg-id (`epg_channel_id`) OR owns
    // an alias row; association writes aliases, not epg_channel_id, so the
    // list badge must not depend on the M3U tvg-id alone.
    let alias_pks: HashSet<i64> =
        sqlx::query_scalar::<_, i64>("SELECT DISTINCT channel_pk FROM epg_aliases")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();

    // The same catch-up rule the playlist export uses, so the console badge and
    // the exported /iptv.m3u can never disagree (see `source_exports_catchup`).
    let catchup_cfg = crate::playlist_export::CatchupCfg::from_settings(&state.settings.timeshift);
    let channels_status: Vec<Value> = channel_status
        .iter()
        .map(|(c, cb)| {
            // Effective active source: if the join-admission policy currently
            // points this channel at one of its sources (e.g. follow-mode
            // promoted it), the console should highlight that one.
            let eff_active = state
                .source_policy
                .active_of(c.id)
                .and_then(|a| {
                    c.sources
                        .iter()
                        .position(|s| omni_core_network::parse_multicast_addr(&s.url) == Some(a))
                })
                .unwrap_or(c.active_source);
            let meta = meta_by_number.get(&(c.id as i64));
            // Logo registry status (EPG/台标本机化徽标) + own-EPG hit flag.
            let logo_status = logo_status_by_number
                .get(&(c.id as i64))
                .cloned()
                .or_else(|| {
                    if meta.and_then(|m| m.1.as_deref()).is_some() {
                        Some("pending".to_string())
                    } else {
                        Some("none".to_string())
                    }
                })
                .unwrap_or_else(|| "none".to_string());
            let has_epg = (meta
                .and_then(|m| m.2.as_deref())
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false))
                || alias_pks.contains(&(c.id as i64));
            let play_key = playback_snapshot.by_channel_id.get(&c.id).cloned();
            json!({
                "id": c.id,
                "name": c.name.clone(),
                "play_key": play_key,
                "active_source": eff_active,
                "group": meta.and_then(|m| m.0.clone()),
                "logo": meta.and_then(|m| m.1.clone()),
                "tvg_id": meta.and_then(|m| m.2.clone()),
                "logo_status": logo_status,
                "has_epg": has_epg,
                // Catch-up (回看) badge: unicast source with a template — declared
                // by the playlist, or synthesized when `[timeshift]
                // catchup_fallback` is on. Multicast-only channels never light up.
                "catchup": c.sources.iter().any(|s| {
                    crate::playlist_export::source_exports_catchup_typed(
                        &s.url,
                        s.source_type,
                        s.catchup_source.as_deref(),
                        s.catchup_supported,
                        &catchup_cfg,
                    )
                }),
                "sources": c
                    .sources
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let play = play_by_source.get(&(c.id as i64, i as i64)).map(
                            |(ok, err, at)| {
                                json!({ "ok": ok, "err": err.clone(), "at_ms": at })
                            },
                        );
                        let data = data_by_source
                            .get(&(c.id as i64, i as i64))
                            .map(|(st, at)| json!({ "state": st, "at_ms": at }));
                        let source_key = playback_snapshot
                            .source_for_url(c.id, &s.url)
                            .map(|r| r.source_key.clone());
                        json!({
                            "id": s.id,
                            "name": s.name.clone(),
                            "source_key": source_key,
                            "url": s.url.clone(),
                            "priority": s.priority,
                            "source_type": s.source_type.as_str(),
                            "extra": s.extra.clone(),
                            "domain": s.domain.clone(),
                            // Catch-up metadata of this source (absent = null),
                            // so the source editor can show and edit it.
                            "catchup": s.catchup.clone(),
                            "catchup_source": s.catchup_source.clone(),
                            "catchup_days": s.catchup_days,
                            "catchup_supported": s.catchup_supported,
                            "catchup_window_days": s.catchup_window_days,
                            "health": match s.health {
                                SourceHealth::Healthy => json!("healthy"),
                                SourceHealth::Failed => json!("failed"),
                                SourceHealth::Degraded(pct) => json!({ "degraded": pct }),
                            },
                            "play_status": play,
                            "data_status": data,
                        })
                    })
                    .collect::<Vec<_>>(),
                "circuit": {
                    "open": cb.open,
                    "failures": cb.failures,
                    "cooldown_secs": cb.cooldown_secs,
                },
            })
        })
        .collect();

    // Unicast rows must name their channel and source ordinal too — the panel
    // shows `频道 / 源序号` for both kinds. A session knows `host:port` plus the
    // request path, the registry keeps full source URLs, so both sides are
    // reduced to `host:port` + path (query and `$quality-tag` dropped) first.
    let unicast_index: Vec<(String, String, u32, String, u32)> = channel_status
        .iter()
        .flat_map(|(c, _)| {
            c.sources.iter().enumerate().filter_map(move |(i, s)| {
                let (scheme, rest) = s.url.split_once("://")?;
                let default_port = match scheme {
                    "rtsp" => 554,
                    "http" => 80,
                    "https" => 443,
                    _ => return None,
                };
                let (authority, path) = match rest.find('/') {
                    Some(pos) => (&rest[..pos], &rest[pos..]),
                    None => (rest, "/"),
                };
                let authority = if authority.contains(':') {
                    authority.to_string()
                } else {
                    format!("{}:{}", authority, default_port)
                };
                let path = path.split('?').next().unwrap_or("/").to_string();
                Some((authority, path, c.id, c.name.clone(), i as u32 + 1))
            })
        })
        .collect();

    let db_open = state.db.size();
    let db_idle = state.db.num_idle();

    let host = state.host_stats.metrics().await;

    let (policy_channels, policy_sources, policy_redirects, policy_rejects) =
        state.source_policy.stats();

    // EPG fetch job summary (additive; present even while the feature is off,
    // with enabled=false so dashboards can render a dormant state).
    let epg_job = state.epg_runtime.snapshot().await;

    // Weak-network QoS snapshot: process-wide proxy/QoS counters plus the
    // multicast rx thread's FEC totals (which live in the channel snapshots).
    let qos_snapshot = {
        let mut q = state.source_plane.qos_snapshot();
        let fec_media: u64 = streaming.channels.iter().map(|c| c.fec_packets_total).sum();
        let fec_rec: u64 = streaming.channels.iter().map(|c| c.fec_recovered_total).sum();
        if let Some(fec) = q.get_mut("fec").and_then(|v| v.as_object_mut()) {
            fec.insert("multicast_media_packets".to_string(), json!(fec_media));
            fec.insert("multicast_packets_recovered".to_string(), json!(fec_rec));
        }
        q
    };

    json!({
        "ts": ts_ms,
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_seconds": state.uptime_secs(),
            "public_addr": state.public_addr.clone(),
        },
        "sys": {
            "cpu_pct": host.cpu_pct,
            "proc_cpu_pct": host.proc_cpu_pct,
            "ncpu": host.ncpu,
            "mem_total_kb": host.mem_total_kb,
            "mem_avail_kb": host.mem_avail_kb,
            "proc_rss_kb": host.proc_rss_kb,
            "mem_used_pct": host.mem_used_pct(),
            // --- 播放流量（/status 主数字）------------------------------------
            // Scoped to what is actually playing and matched by address+port:
            // multicast groups from the channel registry, unicast/catch-up
            // upstreams from the session registry, FCC bursts as part of their
            // channel. Nothing here can see host/WAN/API traffic, which is what
            // the old `net_*` numbers silently included.
            "play_rx_bps": play.rx_bps,
            "play_tx_bps": play.tx_bps,
            // Process-lifetime playback bytes (immune to host reboots and to NIC
            // counter resets — unlike `net_*_total` below, which is since boot).
            "play_rx_total": play.rx_total,
            "play_tx_total": play.tx_total,
            "play_rx_multicast_bps": play.rx_multicast_bps,
            "play_tx_multicast_bps": play.tx_multicast_bps,
            "play_rx_fcc_bps": play.rx_fcc_bps,
            "play_tx_fcc_bps": play.tx_fcc_bps,
            "play_rx_unicast_bps": play.rx_unicast_bps,
            "play_tx_unicast_bps": play.tx_unicast_bps,
            // Ledger sample count: 0 bps with `samples > 0` = "nothing is
            // playing", while `samples == 0` = "the sampler has not ticked yet".
            "play_samples": play.samples,
            // --- 整机网卡：**只含 [network] 配的 IPTV 网卡** -------------------
            // Not "the host": the old implementation summed every interface
            // except `lo`, which on a gateway reports WAN/SSH/EPG/API traffic and
            // double counts bridged or VLANed interfaces. `net_scoped=false` means
            // no IPTV interface is configured, so there is nothing to attribute —
            // the panel says so instead of showing the whole machine.
            "net_scoped": host.net_scoped,
            "net_ifaces": host.net_ifaces.clone(),
            "net_rx_bps": host.net_rx_bps,
            "net_tx_bps": host.net_tx_bps,
            "net_rx_total": host.net_rx_total,
            "net_tx_total": host.net_tx_total,
        },
        "streaming": {
            "channel_count": streaming.channel_count,
            "subscription_count": streaming.subscription_count,
            "caps": {
                "max_channels": streaming.max_channels,
                "max_subscriptions": streaming.max_subscriptions,
            },
            "counters": {
                "shed_total": streaming.shed_total,
                "join_refreshes_total": streaming.join_refreshes_total,
                "join_refresh_failures": streaming.join_refresh_failures,
                "orphans_reaped_total": streaming.orphans_reaped_total,
            },
            // Channel snapshots (player preview images). Without these numbers a
            // slow preview cannot be told apart from "ffmpeg is missing", "the
            // concurrency cap refused it" or "the channel I-frame cache missed".
            "snapshot": {
                "enabled": state.streaming_registry.snapshot_enabled(),
                "requests": snap.requests,
                "cache_hits": snap.cache_hits,
                "coalesced": snap.coalesced,
                "ok": snap.ok,
                "busy": snap.busy,
                "failed": snap.failed,
                "last_bytes": snap.last_bytes,
                "last_ms": snap.last_ms,
                "gop_cache_hits": snap.gop_cache_hits,
                "gop_cache_misses": snap.gop_cache_misses,
            },
            "channels": streaming_channels,
            // Unicast / catch-up proxy sessions: they never enter the multicast
            // channel registry, so the panel used to show nothing for them.
            // Matched by upstream `host:port` for the per-session RX/TX rates
            // (the session struct stays the single source of truth for its own
            // fields — the rates are the ledger's, so they are merged in here).
            "unicast": state
                .unicast_sessions
                .snapshot()
                .into_iter()
                .map(|s| {
                    let key = (s.mode.to_string(), s.authority.clone(), s.group.clone());
                    let (rx_bps, tx_bps) =
                        play_by_upstream.get(&key).copied().unwrap_or((0, 0));
                    let mut v = serde_json::to_value(&s).unwrap_or_else(|_| json!({}));
                    if let Some(o) = v.as_object_mut() {
                        o.insert("rx_bps".to_string(), json!(rx_bps));
                        o.insert("tx_bps".to_string(), json!(tx_bps));
                        // Channel + 1-based source ordinal, same shape as the
                        // multicast rows (`channel.id/name/index`) so the panel
                        // renders both kinds identically. `null` = a unicast
                        // URL that no channel owns (e.g. a hand-typed proxy URL).
                        o.insert(
                            "channel".to_string(),
                            match_unicast_channel(&s, &unicast_index)
                                .map(|(id, name, index)| {
                                    json!({ "id": id, "name": name, "index": index })
                                })
                                .unwrap_or(Value::Null),
                        );
                    }
                    v
                })
                .collect::<Vec<Value>>(),
            // Unified source plane: one row per (channel, source index) for the
            // unicast paths (RTSP / HTTP-TS / HLS, live and catch-up), using the
            // same verdict vocabulary and stall threshold as the multicast
            // `channels[]` rows above.
            "sources": state.source_plane.snapshot(),
            // Weak-network QoS counters (jitter buffer, TS continuity, upstream
            // connect/TTFB latency, shared-upstream reuse, SMPTE 2022-1 FEC).
            "qos": qos_snapshot,
        },
        "playback": {
            "symbolic_enabled": state.settings.playback.symbolic_enabled,
            "export_style": state.settings.playback.effective_export_style(),
            "catalog_version": playback_snapshot.version,
            "catalog_ready": playback_snapshot.ready,
            "channels": playback_snapshot.channel_count,
            "sources": playback_snapshot.source_count,
            "built_at_ms": playback_snapshot.built_at_ms,
            "last_error": state.playback_catalog.last_error(),
        },
        "ws_console": {
            "connections": state.ws_connection_count(),
        },
        "db": {
            "open": db_open,
            "idle": db_idle,
        },
        "policy": {
            "managed_channels": policy_channels,
            "managed_sources": policy_sources,
            "redirects_total": policy_redirects,
            "rejected_no_target_total": policy_rejects,
        },
        "settings": {
            "source_policy_enabled": state.app_settings.is_source_policy_enabled(),
            "import_group_enabled": state.app_settings.is_import_group_enabled(),
            // Live value of the runtime knob (not the on-disk file): a settings
            // save applies it immediately, and this is how the panel/user can
            // see that it did — without restarting the engine.
            "unicast_session_idle_secs": state.unicast_sessions.idle_secs(),
            // Live snapshot switch (the settings page flips it without a restart,
            // so the panel/tests read the running value, not the file's).
            "snapshot_enabled": state.streaming_registry.snapshot_enabled(),
        },
        "epg": {
            "enabled": state.epg_enabled(),
            "job": epg_job,
        },
        "channels": channels_status,
    })
}

/// GET /api/diag - Aggregated live connection diagnostics (REST; payload shape
/// shared with the `/ws` real-time Diag frames).
pub async fn get_diag(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    ApiResponse::success(build_diag(&state).await).into_response()
}

/// GET /api/logs - Tail of the engine's rotating log file
///
/// Reads the newest `omniiptv.log.*` file under `[logging].dir` (or an
/// explicitly selected file via `?file=`). Supports `?max_lines=` and
/// `?tail_bytes=` bounds. When `?after=<byte offset>` is given, only lines
/// appended after that offset are returned (incremental tail); the response
/// carries `next_offset` for the following poll. When `[logging].dir` is unset
/// it reports `enabled:false` so the page can show a hint instead of an error.
pub async fn get_logs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let file = params.get("file").map(|s| s.as_str());
    let after = params.get("after").and_then(|v| v.parse::<u64>().ok());
    let max_lines = params
        .get("max_lines")
        .and_then(|v| v.parse().ok())
        .unwrap_or(800);
    let tail_bytes = params
        .get("tail_bytes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(384 * 1024);
    let dir = state.settings.logging.dir.clone();
    let level = state.settings.logging.level.clone();
    ApiResponse::success(json!(crate::log_tail::collect(
        dir.as_deref(),
        level,
        file,
        after,
        max_lines,
        tail_bytes,
    )))
}

/// DELETE /api/logs?file=… - delete a rotated (historical) log file.
///
/// The currently-written file (today's local-date file) is protected: deleting
/// or truncating it underneath the open appender would orphan/garble output.
pub async fn delete_log(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let Some(file) = params.get("file") else {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "Missing 'file' query parameter",
        )
        .into_response();
    };
    let dir = state.settings.logging.dir.clone();
    match crate::log_tail::delete_log_file(dir.as_deref(), file) {
        Ok(()) => ApiResponse::<Value>::success(json!({ "deleted": file })).into_response(),
        Err(e) if e.contains("正在写入") => {
            ApiResponse::<Value>::error_with_status(StatusCode::CONFLICT, e).into_response()
        }
        Err(e) => {
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

/// Record the outcome of a real play attempt for one source into
/// `channel_source_status` — the table `/api/channels` reads `play_status` from.
///
/// Two producers share it: the console player (`POST
/// /api/channels/:id/play-result`, a user play it can actually observe) and the
/// proxies themselves. The engine-side producer matters because external players
/// (SrcBox, TVH, ffmpeg…) never call our API: without it a source that was
/// playing stayed 「未播放」 forever, which users read as "the engine thinks this
/// source is broken". A successful upstream handshake *is* proof of
/// playability, and the failure paths record the reason instead.
pub async fn record_source_result(
    state: &AppState,
    channel_id: u32,
    index: u32,
    ok: bool,
    err: Option<&str>,
) {
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let res = sqlx::query(
        "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(channel_id, source_index)
         DO UPDATE SET ok = excluded.ok, err = excluded.err, at_ms = excluded.at_ms",
    )
    .bind(channel_id as i64)
    .bind(index as i64)
    .bind(if ok { 1i64 } else { 0i64 })
    .bind(err)
    .bind(at_ms)
    .execute(&state.db)
    .await;
    if let Err(e) = res {
        tracing::warn!(
            "record source result (channel {} source {}): {}",
            channel_id,
            index,
            e
        );
    }
}

/// [`record_source_result`] in the background: a bookkeeping write must never
/// delay or fail the player's stream (and the SQLite pool is small).
fn record_source_result_later(
    state: &Arc<AppState>,
    target: Option<(u32, u32)>,
    ok: bool,
    err: Option<String>,
) {
    let Some((channel_id, index)) = target else {
        return;
    };
    let st = Arc::clone(state);
    tokio::spawn(async move {
        record_source_result(&st, channel_id, index, ok, err.as_deref()).await;
    });
}

/// POST /api/channels/:id/play-result — record the outcome of an actual
/// play attempt for one source (recorded by the console player; a probe would
/// not prove playability).
///
/// Body: `{ "index": <0-based source index>, "ok": bool, "err": string|null }`
pub async fn post_play_result(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    // Validate channel + source index against the in-memory channel list so a
    // stale client can never write into a deleted/out-of-range source slot.
    let index = match payload.get("index").and_then(|v| v.as_u64()) {
        Some(i) if i <= u32::MAX as u64 => i as u32,
        _ => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing or invalid 'index'",
            )
            .into_response();
        }
    };
    let ok = payload.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let err = payload
        .get("err")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty());

    let valid = {
        let channels = state.channel_manager.read().await.get_channels().await;
        channels
            .iter()
            .find(|c| c.id == channel_id)
            .map(|c| (index as usize) < c.sources.len())
            .unwrap_or(false)
    };
    if !valid {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "Channel or source index not found",
        )
        .into_response();
    }

    record_source_result(&state, channel_id, index, ok, err.as_deref()).await;
    ApiResponse::success(json!({ "recorded": true })).into_response()
}

/// POST /api/stream/disconnect?ip=<mcast>&port=<udp>
///
/// Console “断开” action: tears down the live multicast group(s) for the
/// address, closing every viewer's stream (pipes EOF) and releasing the IGMP
/// join.
pub async fn disconnect_group(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let ip: Ipv4Addr = match params.get("ip").and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing or invalid 'ip' parameter",
            )
            .into_response()
        }
    };
    let port: u16 = match params.get("port").and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing or invalid 'port' parameter",
            )
            .into_response()
        }
    };
    // Optional per-viewer kick: when `peer` is provided, only that client's
    // subscription on this group is closed; otherwise the whole group.
    if let Some(peer_raw) = params.get("peer") {
        let peer: std::net::SocketAddr = match peer_raw.parse() {
            Ok(p) => p,
            Err(_) => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "Invalid 'peer' parameter (expected ip:port)",
                )
                .into_response()
            }
        };
        let kicked = state.streaming_registry.kick_peer(ip, port, peer);
        return ApiResponse::success(json!({
            "kicked": kicked,
            "ip": ip.to_string(),
            "port": port,
            "peer": peer.to_string(),
        }))
        .into_response();
    }

    let kicked = state.streaming_registry.kick_addr(ip, port);
    ApiResponse::success(json!({
        "kicked": kicked,
        "ip": ip.to_string(),
        "port": port,
    }))
    .into_response()
}

/// POST /api/stream/disconnect-unicast?peer=<ip:port>&authority=<host:port>
///
/// `/status` 单播 / 回看行的「断开」动作：停掉这个播放器在这条上游上的转发（在途
/// 响应体 / RTSP 泵按取消位收尾），并在 [`crate::unicast_sessions`] 的封禁窗口内
/// 拒绝它重连；组播仍走 `/api/stream/disconnect`。
pub async fn disconnect_unicast(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let peer = params
        .get("peer")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let authority = params
        .get("authority")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let (peer, authority) = match (peer, authority) {
        (Some(p), Some(a)) => (p, a),
        _ => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'peer' or 'authority' parameter",
            )
            .into_response()
        }
    };
    let kicked = state.unicast_sessions.cancel(&peer, &authority);
    ApiResponse::success(json!({
        "kicked": kicked,
        "peer": peer,
        "authority": authority,
    }))
    .into_response()
}

/// GET /api/channels - List all channels
/// GET /api/channels - list logical channels.
///
/// Default shape is unchanged (`id`/`name`/`active_source`). Passing
/// `?meta=1` additively attaches per-channel `group`, `logo`, `tvg_id`,
/// `logo_status` and `has_epg` fields for the EPG/logos console badges.
pub async fn list_channels(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let include_meta = params
        .get("meta")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let channels = state.channel_manager.read().await.get_channels().await;
    // Symbolic playback keys (additive fields: existing console/API consumers
    // ignore them). `play_key` is the channel key; each source row may carry
    // its own stable `source_key`.
    let playback_snapshot = state.playback_catalog.snapshot();

    // EPG/logos meta maps (only loaded when requested): number -> meta tuple,
    // number -> logo_registry status.
    let mut meta_by_number: HashMap<
        i64,
        (
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ),
    > = HashMap::new();
    let mut logo_status_by_number: HashMap<i64, String> = HashMap::new();
    let mut alias_pks: HashSet<i64> = HashSet::new();
    if include_meta {
        let rows: Vec<(i64, Option<String>, Option<String>, Option<String>, String, String)> =
            sqlx::query_as(
                "SELECT number, group_name, logo, epg_channel_id, COALESCE(fcc_server, ''), COALESCE(meta_locks, '[]') \
                 FROM logical_channels",
            )
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
        for (number, group, logo, tvg, fcc, locks) in rows {
            meta_by_number.insert(number, (group, logo, tvg, fcc, locks));
        }
        let logos: Vec<(i64, String)> =
            sqlx::query_as("SELECT channel_pk, status FROM logo_registry")
                .fetch_all(&state.db)
                .await
                .unwrap_or_default();
        for (number, status) in logos {
            logo_status_by_number.insert(number, status);
        }
        // Alias-bound channels also count as having EPG (see diag).
        alias_pks = sqlx::query_scalar::<_, i64>("SELECT DISTINCT channel_pk FROM epg_aliases")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    }

    let channel_list: Vec<HashMap<String, Value>> = channels
        .iter()
        .map(|c| {
            let mut map = HashMap::new();
            map.insert("id".to_string(), json!(c.id));
            map.insert("name".to_string(), json!(c.name));
            map.insert(
                "play_key".to_string(),
                json!(playback_snapshot.by_channel_id.get(&c.id)),
            );
            map.insert("active_source".to_string(), json!(c.active_source));
            if include_meta {
                let (group, logo, tvg, fcc, locks) = meta_by_number
                    .get(&(c.id as i64))
                    .cloned()
                    .unwrap_or((None, None, None, String::new(), "[]".to_string()));
                let has_epg = (tvg
                    .as_deref()
                    .map(|t| !t.trim().is_empty())
                    .unwrap_or(false))
                    || alias_pks.contains(&(c.id as i64));
                let logo_status = match logo_status_by_number.get(&(c.id as i64)) {
                    Some(s) => s.clone(),
                    None if logo.as_deref().is_some() => "pending".to_string(),
                    None => "none".to_string(),
                };
                map.insert("group".to_string(), json!(group));
                map.insert("logo".to_string(), json!(logo));
                map.insert("tvg_id".to_string(), json!(tvg));
                map.insert("fcc_server".to_string(), json!(fcc));
                map.insert("meta_locks".to_string(), json!(decode_meta_locks(&locks)));
                map.insert("logo_status".to_string(), json!(logo_status));
                map.insert("has_epg".to_string(), json!(has_epg));
            }
            map
        })
        .collect();

    ApiResponse::success(channel_list)
}

/// Helper to create error response as Value
fn error_response(msg: &str) -> Value {
    json!({
        "success": false,
        "error": msg
    })
}

/// GET /api/channels/:id - Get specific channel
pub async fn get_channel(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let include_meta = params
        .get("meta")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let channels = state.channel_manager.read().await.get_channels().await;
    if let Some(channel) = channels.iter().find(|c| c.id == channel_id) {
        let active_url = channel.get_active_source().map(|s| s.url.clone());
        let mut body = json!({
            "id": channel.id,
            "name": channel.name,
            "sources": channel.sources,
            "active_source": channel.active_source,
            "active_url": active_url,
        });
        // Additive meta for the edit modal (only when requested). The FCC
        // server is independent of EPG, so it is read even when EPG is off.
        if include_meta {
            let num = channel_id as i64;
            let fcc = sqlx::query_scalar::<_, String>(
                "SELECT COALESCE(fcc_server, '') FROM logical_channels WHERE number = ?",
            )
            .bind(num)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None)
            .unwrap_or_default();
            body["fcc_server"] = json!(fcc);
            let locks = sqlx::query_scalar::<_, String>(
                "SELECT COALESCE(meta_locks, '[]') FROM logical_channels WHERE number = ?",
            )
            .bind(num)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| "[]".to_string());
            body["meta_locks"] = json!(decode_meta_locks(&locks));
        }
        if include_meta && state.epg_enabled() {
            let num = channel_id as i64;
            let meta: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT group_name, logo, epg_channel_id FROM logical_channels WHERE number = ?",
            )
            .bind(num)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None);
            if let Some((group, logo, tvg)) = meta {
                body["group"] = json!(group);
                body["logo"] = json!(logo);
                body["tvg_id"] = json!(tvg);
            }
            let aliases: Vec<Value> = sqlx::query_as::<_, (String, String, String)>(
                "SELECT provider, epg_key, source FROM epg_aliases WHERE channel_pk = ? ORDER BY provider, source",
            )
            .bind(num)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(provider, epg_key, source)| {
                json!({ "provider": provider, "epg_key": epg_key, "source": source })
            })
            .collect();
            body["aliases"] = json!(aliases);
        }
        ApiResponse::success(body)
    } else {
        ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found")
    }
}

/// GET /api/channels/:id/stream - Get stream URL for channel
pub async fn get_stream_url(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    let url = state
        .channel_manager
        .read()
        .await
        .get_active_url(channel_id)
        .await;
    match url {
        Some(url) => ApiResponse::success(json!({ "url": url })),
        None => ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "Channel not found or no active source",
        ),
    }
}

/// GET /stream/:id - Stream channel via HTTP
///
/// A query string supplied by the caller (`?playseek=…`, `?starttime=…`) is
/// carried into the unicast proxy redirect so catch-up requests keep their time
/// parameters end to end (T-09).
pub async fn stream_channel(
    headers: HeaderMap,
    ConnectInfo(conn_peer): ConnectInfo<SocketAddr>,
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
    RawQuery(raw_query): RawQuery,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    // Resolve the logical channel and its current active source URL.
    let (_channel, active_url) = {
        let channels = state.channel_manager.read().await.get_channels().await;
        let channel = channels
            .iter()
            .find(|c| c.id == channel_id)
            .ok_or_else(|| {
                ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found")
            })?;
        let url = channel.get_active_url().ok_or_else(|| {
            ApiResponse::<Value>::error_with_status(
                StatusCode::NOT_FOUND,
                "Channel has no active source",
            )
        })?;
        (channel.clone(), url)
    };

    // Scheme decides how the active source is served.
    let scheme = {
        let s = active_url.trim().to_ascii_lowercase();
        match s.find("://") {
            Some(idx) => s[..idx].to_string(),
            None => s,
        }
    };

    match scheme.as_str() {
        // Multicast/group address: subscribe through the shared front
        // ChannelRegistry (one IGMP join per group; registered on /status and
        // under the no-data watchdog) instead of joining a private UDP socket
        // that would be invisible to diagnostics.
        //
        // `udp://` is accepted as an exact synonym of `rtp://` (udpxy and
        // rtp2httpd treat `/udp/` and `/rtp/` alike, and operator playlists use
        // both spellings). The scheme says *nothing* about encapsulation: the
        // rx thread classifies each datagram (RTP v2 vs bare TS), so a source
        // written as udp:// that actually carries RTP works, and vice versa.
        "rtp" | "udp" => {
            let addr = parse_multicast_addr(&active_url).ok_or_else(|| {
                ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "Invalid rtp://udp:// source URL (expected scheme://[iface@]<ip>:<port>)",
                )
            })?;
            // Same join-admission rule as the front server (one active source
            // per channel): a stale/backup address is redirected to the
            // channel's current active source before subscribing.
            if let Some(resp) = multicast_admission_response(&state.source_policy, addr) {
                return Ok(resp);
            }
            let peer = request_peer(&headers, conn_peer);
            let body = registry_multicast_body(state.clone(), addr, peer).await?;
            Ok(axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "video/mp2t")
                .header("Cache-Control", "no-cache")
                .body(body)
                .unwrap())
        }
        // Unicast http/rtsp: redirect to the existing engine proxy routes so
        // the stream is served by the same code paths as /http/* and /rtsp/*.
        // The caller's query (catch-up time parameters) travels along, and the
        // source URL's own query is kept by `unicast_proxy_location`.
        "rtsp" | "http" => {
            let mut location = unicast_proxy_location(&active_url).ok_or_else(|| {
                ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "Unsupported source URL",
                )
            })?;
            if let Some(q) = raw_query.as_deref() {
                if !q.trim().is_empty() {
                    location.push(if location.contains('?') { '&' } else { '?' });
                    location.push_str(q);
                }
            }
            Ok(axum::response::Response::builder()
                .status(StatusCode::FOUND)
                .header("Location", absolute_redirect(&headers, &state, &location))
                .body(axum::body::Body::from(""))
                .unwrap())
        }
        // https: no engine TLS proxy exists; hand the upstream URL to the
        // player directly (cross-origin media is fine for players).
        "https" => Ok(axum::response::Response::builder()
            .status(StatusCode::FOUND)
            .header("Location", active_url.as_str())
            .body(axum::body::Body::from(""))
            .unwrap()),
        _ => {
            // Unknown scheme (rtmp://, file://, a bare path, …): fail fast with
            // an explicit message instead of leaving the player hanging.
            let hint = if scheme == "rtmp" {
                " — rtmp:// is not supported by design (the engine has no RTMP client)"
            } else {
                ""
            };
            Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "Unsupported active source scheme \"{}\" (expected rtp:// udp:// rtsp:// http:// https://){}",
                    scheme, hint
                ),
            ))
        }
    }
}

/// Strip the quality tag some playlists append to the URL line.
///
/// The standard convention for "list with quality labels" is
/// `http://engine/rtp/239.77.0.86:5146$组播-HD-50fps`: the `$…` tail is a
/// display hint meant for the player, not part of the URL. Players that do not
/// know the convention send it verbatim (it lands in the path or the query), so
/// every inbound proxy route strips it before parsing — otherwise any exported
/// `/iptv.m3u` is unplayable in those players (they see HTTP 400).
///
/// A `$` followed by a `/` is left alone: that pattern is a legitimate path
/// character, not a tag.
fn strip_quality_suffix(value: &str) -> &str {
    match value.rfind('$') {
        Some(pos) if !value[pos + 1..].contains('/') => &value[..pos],
        _ => value,
    }
}

/// GET /rtp/*addr - Direct RTP proxy fallback for requests the front server
/// could not classify (absolute-form or otherwise exotic request lines that
/// still reach axum). Streams through the shared front ChannelRegistry so the
/// play is registered on /status and covered by the no-data watchdog — the
/// same path the front server's own /rtp//live/ handling uses.
pub async fn rtp_proxy_fallback(
    headers: HeaderMap,
    ConnectInfo(conn_peer): ConnectInfo<SocketAddr>,
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    // Parse addr like "239.77.0.119:5146" (a `$quality-tag` tail may be present).
    let addr = strip_quality_suffix(&addr);
    let (ip_str, port_str) = addr.split_once(':').ok_or_else(|| {
        ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "Invalid format, use IP:PORT",
        )
    })?;
    let multicast_ip: Ipv4Addr = ip_str.parse().map_err(|_| {
        ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid IP address")
    })?;
    let port: u16 = port_str.parse().map_err(|_| {
        ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid port")
    })?;

    let source = SourceAddr::new(multicast_ip, port);
    // Same join-admission rule as the front server: unmanaged/active addresses
    // stream; a channel backup source is promoted to active in follow mode,
    // else answered with a 302 to the channel's current active source.
    if let Some(resp) = multicast_admission_response(&state.source_policy, source) {
        return Ok(resp);
    }

    let peer = request_peer(&headers, conn_peer);
    let body = registry_multicast_body(state.clone(), source, peer).await?;

    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// Ensure an explicit port on `host[:port]` (engine proxy routes require one).
fn ensure_host_port(host_port: &str, default_port: u16) -> String {
    if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{}:{}", host_port, default_port)
    }
}

/// Make a media redirect absolute.
///
/// RFC 7231 allows a relative `Location`, but several IPTV STBs/players take
/// it literally and never fall back to the request URI, so a once-working
/// channel plays as "nothing happens". The authority comes from the player's
/// own `Host` header (correct for reverse proxies, LAN IPs and hostnames
/// alike); `X-Forwarded-Proto` decides the scheme. When `Host` is missing we
/// only use `[server] bind_address` if it is a real address, otherwise the
/// relative path is returned unchanged.
fn absolute_redirect(headers: &HeaderMap, state: &AppState, path: &str) -> String {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let authority = match host {
        Some(h) => h.to_string(),
        None => {
            let bind = state.settings.server.bind_address.trim();
            if bind.is_empty() || bind == "0.0.0.0" || bind == "::" {
                return path.to_string();
            }
            format!("{}:{}", bind, state.settings.server.port)
        }
    };
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| v == "https")
        .unwrap_or_else(|| "http".to_string());
    format!("{}://{}{}", scheme, authority, path)
}

/// Map a unicast (rtsp:// or http://) source URL to an engine proxy path
/// (`/rtsp/<host:port[/path]>` / `/http/<host:port[/path]>`), filling in the
/// default port when the source URL omits it. The source's own query string is
/// preserved verbatim — catch-up source URLs carry `playseek=`/`starttime=`
/// (T-09). Returns `None` for other schemes.
fn unicast_proxy_location(url: &str) -> Option<String> {
    let t = url.trim();
    let lower = t.to_ascii_lowercase();
    let (prefix, rest) = if lower.starts_with("rtsp://") {
        ("/rtsp/", &t[7..])
    } else if lower.starts_with("http://") {
        ("/http/", &t[7..])
    } else {
        return None;
    };
    let default_port: u16 = if prefix == "/rtsp/" { 554 } else { 80 };
    // The authority ends at the first '/'… and at a '?' when the URL has no path.
    let authority_end = rest.find(|c| c == '/' || c == '?').unwrap_or(rest.len());
    let host_part = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let path_part = if tail.starts_with('?') || tail.is_empty() {
        format!("/{}", tail)
    } else {
        tail.to_string()
    };
    let host = ensure_host_port(host_part, default_port);
    Some(format!("{}{}{}", prefix, host, path_part))
}

/// POST /api/channels/:id/switch - Switch to next source
pub async fn switch_source(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    // Remember the multicast address viewers are currently on (the old active
    // source), so after the switch we can disconnect them and let them
    // reconnect to the new source.
    let old_active = {
        let cm = state.channel_manager.read().await;
        cm.get_channels()
            .await
            .iter()
            .find(|c| c.id == channel_id)
            .and_then(|c| c.get_active_source())
            .and_then(|s| omni_core_network::parse_multicast_addr(&s.url))
    };

    let switched = state
        .channel_manager
        .write()
        .await
        .switch_to_next_backup(channel_id)
        .await;

    // The active source changed — rebuild the admission policy so the front
    // server allows joins of the new source and redirects the old one away,
    // then kick viewers still streaming the old source (they reconnect and are
    // 302-redirected onto the new active source).
    if switched == Some(true) {
        state.refresh_policy().await;
        crate::diag_push::poke(); // active source changed → push diag promptly
        if let Some(old) = old_active {
            let kicked = state
                .streaming_registry
                .kick_addr(old.multicast_ip, old.port);
            if kicked > 0 {
                tracing::info!(
                    "channel {} switched; disconnected {} group(s) still on old source {}:{}",
                    channel_id,
                    kicked,
                    old.multicast_ip,
                    old.port
                );
            }
        }
    }

    match switched {
        Some(true) => ApiResponse::success(json!({ "switched": true })),
        // None covers both "channel not found" and "circuit breaker open";
        // Some(false) means no further available source.
        None => ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "Channel not found or circuit breaker is open",
        ),
        Some(false) => ApiResponse::<Value>::error_with_status(
            StatusCode::CONFLICT,
            "No more backup sources available",
        ),
    }
}

/// GET /api/epg/match?name=xxx - Match channel name to EPG
pub async fn match_epg(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(name) = params.get("name") {
        let mut matcher = state.epg_matcher.write().await;
        let normalized = matcher.normalize(name);
        ApiResponse::success(json!({
            "original": name,
            "normalized": normalized,
        }))
    } else {
        ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Missing 'name' parameter")
    }
}

/// How many `3xx` redirects the RTSP relay follows before giving up.
///
/// The carrier's unicast/回看 edge answers DESCRIBE with a `302` to the
/// session's real edge; the observed chains are a single hop, and three leaves
/// slack for regional/failover layers without risking a redirect loop.
const RTSP_MAX_REDIRECTS: usize = 3;

/// GET /rtsp/:addr - RTSP proxy (e.g. `/rtsp/192.168.1.100:554/stream`).
///
/// The addr format is `host:port[/path]`; the caller's query string is appended
/// verbatim (operator catch-up URLs carry `playseek=`/`tvdr=` there — T-09).
///
/// Redirects: a `3xx` DESCRIBE reply is followed through its `Location` (up to
/// [`RTSP_MAX_REDIRECTS`] hops, reconnecting when the host/port changes) before
/// OPTIONS/SETUP/PLAY are issued, because the operator's first address is an
/// entry point, not the media edge.
///
/// Transport: `SETUP` asks for **TCP interleaved** (`RTP/AVP/TCP;unicast;
/// interleaved=0-1`), which is the only transport this HTTP relay can carry.
/// The old implementation asked for plain UDP (`client_port=5000-5001`) and
/// then read interleaved frames off the TCP socket anyway, so a spec-compliant
/// server sent nothing at all (T-06). If the server insists on UDP we fail with
/// an explicit 502 instead of hanging.
///
/// Media: interleaved payloads are stripped of their RTP header with the same
/// helper the multicast path uses (`omni_core_network::strip_rtp_payload`) and
/// forwarded as `video/mp2t`.
/// `GET /play/<channelKey>[/<sourceKey>][/<subpath>]` — symbolic playback entry.
///
/// The front server already handled multicast targets (IGMP + splice) before
/// tunneling; unicast targets arrive here. This handler resolves the key from
/// the immutable catalog, merges the operator's fixed query (credentials stay
/// server-side), and reuses the normal HTTP/RTSP proxy internals.
pub async fn play_entry(
    State(state): State<Arc<AppState>>,
    ConnectInfo(conn_peer): ConnectInfo<SocketAddr>,
    Path(addr): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    use crate::playback_catalog::{merge_keyed_query, PlaybackSource, SourceKind};
    use crate::upstream::RewriteBase;

    if !state.settings.playback.symbolic_enabled {
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "symbolic playback is disabled",
        ));
    }
    let raw_addr = strip_quality_suffix(&addr).to_string();
    let segments: Vec<&str> = raw_addr.split('/').collect();
    let channel_key = segments.first().copied().unwrap_or("");
    if channel_key.is_empty()
        || channel_key.len() > 64
        || !channel_key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "invalid channel key",
        ));
    }
    let (source_key, subpath) = match segments.as_slice() {
        [_] => (None, None),
        [_, s, rest @ ..] if !s.is_empty() => {
            let raw_sub = if rest.is_empty() {
                None
            } else {
                Some(rest.join("/"))
            };
            (Some(*s), raw_sub)
        }
        _ => {
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "invalid playback key path",
            ))
        }
    };
    if let Some(sk) = source_key {
        if sk.len() > 80
            || !sk
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "invalid source key",
            ));
        }
    }
    if let Some(sub) = &subpath {
        if sub.is_empty()
            || sub.len() > 1024
            || sub.contains('\\')
            || sub.chars().any(|c| c.is_control())
            || sub.split('/').any(|seg| seg == ".." || seg == ".")
        {
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "invalid sub-path",
            ));
        }
    }

    let snapshot = state.playback_catalog.snapshot();
    let source: Arc<PlaybackSource> =
        snapshot.resolve(channel_key, source_key).ok_or_else(|| {
            ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "unknown playback key")
        })?;

    let client_query = raw_query
        .as_deref()
        .map(strip_quality_suffix)
        .map(|q| q.trim_start_matches('?').to_string())
        .unwrap_or_default();
    if client_query.len() > 4096 || client_query.chars().any(|c| c.is_control()) {
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "invalid query",
        ));
    }
    let profile = source.effective_profile(&state.settings);
    let seek_cfg = profile.as_config(state.settings.timeshift.enabled);

    match source.kind {
        SourceKind::Http => {
            let target = effective_target_for(&source, &client_query, &seek_cfg);
            let upstream_path = match &subpath {
                Some(sub) => keyed_subpath_to_upstream(sub, &target.path),
                None => target.path.clone(),
            };
            let merged = if subpath.is_some() {
                crate::playback_catalog::merge_keyed_query_for_subpath(
                    &target.fixed_query,
                    Some(&client_query),
                    &seek_cfg,
                )
            } else {
                merge_keyed_query(&target.fixed_query, Some(&client_query), &seek_cfg)
            };
            let base_dir = dirname_upstream(&target.path);
            let prefix = format!("/play/{}/{}", source.channel_key, source.source_key);
            let rewrite_base = RewriteBase::Keyed {
                prefix,
                authority: format!("{}:{}", target.host, target.port),
                base_dir,
                playlist_path: upstream_path.clone(),
                replay: target.replay,
            };
            let pre = KeyedUnicastPre {
                host: target.host,
                port: target.port,
                path: upstream_path,
                profile,
                binding: Some((source.channel_id, source.source_index as u32)),
                rewrite_base: Some(rewrite_base),
            };
            http_proxy_inner(state, None, Some(merged), headers, Some(pre)).await
        }
        SourceKind::Rtsp => {
            if subpath.is_some() {
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::NOT_FOUND,
                    "RTSP sources have no sub-paths",
                ));
            }
            let target = effective_target_for(&source, &client_query, &seek_cfg);
            let merged = merge_keyed_query(&target.fixed_query, Some(&client_query), &seek_cfg);
            let pre = KeyedUnicastPre {
                host: target.host,
                port: target.port,
                path: target.path.trim_start_matches('/').to_string(),
                profile,
                binding: Some((source.channel_id, source.source_index as u32)),
                rewrite_base: None,
            };
            rtsp_proxy_inner(state, None, Some(merged), headers, Some(pre)).await
        }
        SourceKind::Multicast => {
            if subpath.is_some() {
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::NOT_FOUND,
                    "multicast sources have no sub-paths",
                ));
            }
            keyed_multicast_response(
                &state,
                &headers,
                conn_peer,
                &source,
                &client_query,
                &seek_cfg,
            )
            .await
        }
        SourceKind::HttpsDirect => Err(ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "source is direct-only (no TLS proxy)",
        )),
        SourceKind::Unsupported => Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "unsupported source scheme",
        )),
    }
}

/// Force the replay base when a rewritten HLS child URI carries `__r=1`.
fn effective_target_for(
    source: &crate::playback_catalog::PlaybackSource,
    client_query: &str,
    cfg: &seek::SeekConfig<'_>,
) -> crate::playback_catalog::EffectiveTarget {
    let force_replay = client_query.split('&').any(|p| {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        k.trim() == "__r" && v.trim() == "1"
    });
    if force_replay {
        if let Some(r) = &source.replay {
            return crate::playback_catalog::EffectiveTarget {
                scheme: r.scheme.clone(),
                host: r.host.clone(),
                port: r.port,
                path: r.path.clone(),
                fixed_query: r.fixed_query.clone(),
                replay: true,
            };
        }
    }
    crate::playback_catalog::keyed_target(source, Some(client_query), cfg)
}

fn dirname_upstream(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => "/".to_string(),
    }
}

/// Map a keyed sub-path back onto the operator path.
///
/// Normal sub-paths are relative to the effective source directory (so an HLS
/// playlist exported as `/play/<ch>/<src>/index.m3u8` maps its sibling
/// `seg1.ts` correctly). The reserved `_a/` prefix carries an absolute
/// operator path for children outside that directory.
fn keyed_subpath_to_upstream(sub: &str, target_path: &str) -> String {
    if let Some(abs) = sub.strip_prefix("_a/") {
        return format!("/{}", abs);
    }
    let dir = dirname_upstream(target_path);
    let base = if dir == "/" { String::new() } else { dir };
    let joined = format!("{}/{}", base, sub);
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

async fn keyed_multicast_response(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    conn_peer: SocketAddr,
    source: &crate::playback_catalog::PlaybackSource,
    client_query: &str,
    cfg: &seek::SeekConfig<'_>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    // Keyed multicast normally stays in the front server (zero-copy splice).
    // This path only runs when a request reaches axum directly; keep the same
    // rules: non-empty replay window → 409, FCC injected server-side.
    let mut query_parts: Vec<String> = Vec::new();
    for pair in client_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if v.trim().is_empty() {
            if k.eq_ignore_ascii_case("fcc") {
                continue;
            }
            query_parts.push(pair.to_string());
            continue;
        }
        if seek::is_seek_param_name(k, cfg) {
            let body = format!(
                "multicast source has no catch-up window: `{}` cannot be served on /play/. Use the channel's unicast catch-up URL (catchup-source) instead.\n",
                k.trim()
            );
            return Ok(axum::response::Response::builder()
                .status(StatusCode::CONFLICT)
                .header("Content-Type", "text/plain; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(axum::body::Body::from(body))
                .unwrap());
        }
        if k.eq_ignore_ascii_case("fcc") || k.trim() == "__r" {
            continue;
        }
        query_parts.push(pair.to_string());
    }
    if let Some(fcc) = source
        .fcc
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        query_parts.push(format!("fcc={}", fcc));
    }
    let ip: Ipv4Addr = source.host.parse().map_err(|_| {
        ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "invalid multicast source")
    })?;
    let addr = SourceAddr::new(ip, source.port);
    if let Some(resp) = multicast_admission_response(&state.source_policy, addr) {
        return Ok(resp);
    }
    let peer = request_peer(headers, conn_peer);
    let _ = query_parts; // join-time FCC injection happens in the front path
    let body = registry_multicast_body(state.clone(), addr, peer).await?;
    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// Mask credential query values before a URL/query is written to the log.
/// Sensitive-key matching reuses the same list as the preview masking (P1-3).
fn redact_query_for_log(query: &str) -> String {
    let (lead, rest) = match query.strip_prefix('?') {
        Some(r) => ("?", r),
        None => ("", query),
    };
    if rest.is_empty() {
        return query.to_string();
    }
    let parts: Vec<String> = rest
        .split('&')
        .map(|p| {
            if p.is_empty() {
                return String::new();
            }
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            if crate::iptv_interface::is_sensitive_query_key(k) && !v.is_empty() {
                format!("{}=***", k)
            } else {
                p.to_string()
            }
        })
        .collect();
    format!("{}{}", lead, parts.join("&"))
}

fn redact_url_for_log(url: &str) -> String {
    match url.split_once('?') {
        Some((base, q)) => format!(
            "{}?{}",
            base,
            redact_query_for_log(q).trim_start_matches('?')
        ),
        None => url.to_string(),
    }
}

/// Pre-resolved target for a symbolic (`/play/<key>`) request. When present
/// the proxy skips operator-address parsing, channel-library lookup and the
/// per-request interface query (the catalog already knows all of it).
struct KeyedUnicastPre {
    host: String,
    port: u16,
    /// HTTP: path with a leading `/`; RTSP: operator path without leading `/`.
    path: String,
    /// Effective seek profile (interface overlay + global), computed by caller.
    profile: seek::SeekProfile,
    /// `(channel_id, original source index)` for session binding/health.
    binding: Option<(u32, u32)>,
    /// HTTP/HLS only: keyed child-URI rewriting context.
    rewrite_base: Option<upstream::RewriteBase>,
}

pub async fn rtsp_proxy(
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    rtsp_proxy_inner(state, Some(addr), raw_query, headers, None).await
}

async fn rtsp_proxy_inner(
    state: Arc<AppState>,
    addr: Option<String>,
    raw_query: Option<String>,
    headers: HeaderMap,
    pre: Option<KeyedUnicastPre>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    let upstream_permit = state
        .upstream_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiResponse::<Value>::error_with_status(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many concurrent upstream streams",
            )
        })?;
    let (host, port, path, raw_query, seek_profile, pre_binding) = if let Some(pre) = pre {
        (
            pre.host,
            pre.port,
            pre.path.trim_start_matches('/').to_string(),
            raw_query,
            pre.profile,
            pre.binding,
        )
    } else {
        // Parse RTSP address: "host:port[/path]". A `$quality-tag` tail from an
        // exported playlist may sit in the path or the query; drop it first.
        let addr = strip_quality_suffix(addr.as_deref().unwrap_or("")).to_string();
        let raw_query = raw_query
            .as_deref()
            .map(strip_quality_suffix)
            .map(str::to_string);
        let (host_port, rtsp_path) = if let Some(pos) = addr.find('/') {
            (&addr[..pos], Some(&addr[pos + 1..]))
        } else {
            (addr.as_str(), None)
        };
        let (host, port_str) = host_port.split_once(':').ok_or_else(|| {
            ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Invalid RTSP address format, use host:port[/path]",
            )
        })?;
        let port: u16 = port_str.parse().map_err(|_| {
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid port")
        })?;
        let path = rtsp_path.unwrap_or("").to_string();
        let rtsp_authority = upstream::normalize_authority(&format!("{}:{}", host, port), 554);
        let op_path = format!("/{}", path);
        // P1-2: the owning IPTV interface's seek profile overrides `[timeshift]`.
        let seek_profile = seek_profile_for_request(&state, &rtsp_authority, &op_path).await;
        (host.to_string(), port, path, raw_query, seek_profile, None)
    };
    let rtsp_authority = upstream::normalize_authority(&format!("{}:{}", host, port), 554);
    let op_path = format!("/{}", path);

    // Build the upstream URL: path (may be empty) + the caller's query with the
    // catch-up time rewritten (`[timeshift]`) when one is present.
    let seek_cfg = seek_profile.as_config(state.settings.timeshift.enabled);
    let (query, query_trace) = upstream_query(raw_query.as_deref(), &seek_cfg, &headers);
    let url = if path.is_empty() {
        format!("rtsp://{}:{}{}", host, port, query)
    } else {
        format!("rtsp://{}:{}/{}{}", host, port, path, query)
    };

    tracing::info!(
        "RTSP proxy connecting to {}:{} (url={})",
        host,
        port,
        redact_url_for_log(&url)
    );

    // Unicast/回看 sessions are invisible to the multicast registry; register
    // the RTSP bridge too so /status shows it.
    let rtsp_peer = headers
        .get("x-omni-peer")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let rtsp_path = format!("/{}/{}", host, path);
    // RTSP carries catch-up too (`?playseek=…`), so it gets the same
    // 单播直播 / 时移 / 回看 label as the HTTP proxy.
    let rtsp_mode: &'static str = replay_session_mode(&query, &seek_cfg);
    // 与 http_proxy 同样的「断开」封禁期（见 unicast_sessions::cancel）。
    if state
        .unicast_sessions
        .is_blocked(&rtsp_peer, &rtsp_authority)
    {
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::FORBIDDEN,
            "Playback was disconnected from /status; retry in a minute",
        ));
    }
    let (rtsp_session, rtsp_new) =
        state
            .unicast_sessions
            .begin("rtsp", rtsp_mode, &rtsp_authority, &rtsp_path, &rtsp_peer);
    if let Some(trace) = query_trace {
        state
            .unicast_sessions
            .note_rewrite(&rtsp_session, trace.into());
    }
    // Same per-play binding as `http_proxy`: RTSP sessions record
    // `example_path` as `/host/<operator path>`, so resolve the raw operator path.
    // Keyed requests already know their `(channel, source index)`. Reconnects
    // reuse the session's stored binding; only an unbound session scans the
    // channel list.
    let mut source_target: Option<(u32, u32)> = pre_binding;
    let mut target_name = String::new();
    if source_target.is_none() {
        source_target = rtsp_session.bound_source();
    }
    if rtsp_new {
        if let Some((channel_id, index)) = source_target {
            state
                .unicast_sessions
                .note_channel(&rtsp_session, channel_id, index);
        }
    }
    if source_target.is_none() {
        if let Some((channel_id, index, name)) =
            resolve_unicast_source_info(&state, &rtsp_authority, &op_path).await
        {
            state
                .unicast_sessions
                .note_channel(&rtsp_session, channel_id, index);
            source_target = Some((channel_id, index));
            target_name = name;
        }
    }

    let source_key = source_target.map(|(c, i)| SourceKey::new(c, i));
    // Share one RTSP interleaved session per (source, path, replay position)
    // across viewers; the follower path subscribes to the leader's broadcast.
    let shared_key = shared_key_for(
        source_target,
        &rtsp_authority,
        &op_path,
        rtsp_mode,
        &url,
    );
    let mut rtsp_leader: Option<crate::source_plane::RtspLeader> = match state
        .source_plane
        .join_rtsp(shared_key)
    {
        RtspJoin::Follower(f) => match f.wait().await {
            RtspResult::Body(body) => {
                if let Some(sk) = source_key {
                    state.source_plane.note_reuse(sk);
                }
                drop(upstream_permit);
                return Ok(shared_rtsp_response(body.rx, rtsp_session, false));
            }
            RtspResult::Failed(e) => {
                drop(upstream_permit);
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY),
                    e.message,
                ));
            }
        },
        RtspJoin::Leader(l) => Some(l),
    };
    // Only the leader opens the RTSP session; count the upstream here. The
    // lease releases it on any early return; publishing hands it to the reader.
    let mut upstream_guard: Option<crate::source_plane::UpstreamLease> = None;
    if let Some(sk) = source_key {
        upstream_guard = Some(state.source_plane.begin_upstream(
            sk,
            &target_name,
            SourceKind::Rtsp,
            rtsp_mode,
            &rtsp_authority,
            &op_path,
        ));
    }
    let rtsp_started = std::time::Instant::now();

    let rtsp_iface = state.settings.network.unicast_interface.clone();
    let upstream_ua = state.settings.network.upstream_user_agent.clone();

    // Follow the operator's DESCRIBE redirects: the address the playlist hands
    // us is the carrier's *entry* point, and its `302 Location` leads to the
    // session's real edge (a different host and port, usually with a signed
    // query). Each hop needs its own TCP connection, so the client is rebuilt
    // and OPTIONS/SETUP/PLAY continue on the final target.
    let mut target = upstream::parse_rtsp_url(&url).ok_or_else(|| {
        ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            format!("Invalid RTSP URL {:?}", url),
        )
    })?;
    let mut client: Option<upstream::RtspClient> = None;
    let mut describe = None;
    for hop in 0..=RTSP_MAX_REDIRECTS {
        let mut candidate = upstream::RtspClient::connect(
            &target.host,
            target.port,
            rtsp_iface.as_deref(),
            &state.upstream_policy,
        )
        .await
        .map_err(|e| {
            record_source_result_later(
                &state,
                source_target,
                false,
                Some(format!(
                    "connect {}:{} failed: {}",
                    target.host, target.port, e
                )),
            );
            let ms = rtsp_started.elapsed().as_millis() as u64;
            state.source_plane.qos.note_connect(false, ms);
            if let Some(sk) = source_key {
                state.source_plane.note_failure(
                    sk,
                    "connect",
                    &format!("{}:{} {}", target.host, target.port, e),
                );
                state.source_plane.end_upstream(sk, "connect failed");
            }
            let msg = format!(
                "Failed to connect to RTSP server {}:{} (egress {}): {}",
                target.host,
                target.port,
                rtsp_iface.as_deref().unwrap_or("default route"),
                e
            );
            if let Some(l) = rtsp_leader.take() {
                l.fail(SharedError {
                    status: 502,
                    message: msg.clone(),
                });
            }
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_GATEWAY, msg)
        })?;

        // RTSP keeps a fixed UA (`OmniIPTV-Engine/1.0`) unless
        // `[network] upstream_user_agent` overrides it: unlike HTTP, the
        // player's own UA is never relayed (M1-10).
        if let Some(ua) = upstream_ua.as_deref() {
            candidate.set_user_agent(ua);
        }

        // DESCRIBE (SDP is not parsed yet — see the v10 backlog T-14 for track
        // selection; today the request URL itself is used for SETUP/PLAY, which
        // is what operator catch-up URLs and simple servers expect).
        let reply = candidate
            .request(
                "DESCRIBE",
                &target.url(),
                None,
                &[("Accept", "application/sdp")],
            )
            .await
            .map_err(|e| {
                record_source_result_later(
                    &state,
                    source_target,
                    false,
                    Some(format!("DESCRIBE failed: {}", e)),
                );
                if let Some(sk) = source_key {
                    state
                        .source_plane
                        .note_failure(sk, "request", &format!("DESCRIBE failed: {}", e));
                    state.source_plane.end_upstream(sk, "DESCRIBE failed");
                }
                let msg = format!("RTSP DESCRIBE failed: {}", e);
                if let Some(l) = rtsp_leader.take() {
                    l.fail(SharedError {
                        status: 502,
                        message: msg.clone(),
                    });
                }
                ApiResponse::<Value>::error_with_status(StatusCode::BAD_GATEWAY, msg)
            })?;

        if (300..400).contains(&reply.status) {
            let location = reply
                .header("location")
                .map(str::to_string)
                .ok_or_else(|| {
                    ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_GATEWAY,
                        format!(
                            "RTSP DESCRIBE redirected with status {} but no Location header",
                            reply.status
                        ),
                    )
                })?;
            if hop == RTSP_MAX_REDIRECTS {
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "RTSP DESCRIBE still redirected after {} hops (last Location: {})",
                        RTSP_MAX_REDIRECTS,
                        redact_url_for_log(&location)
                    ),
                ));
            }
            tracing::info!(
                "RTSP DESCRIBE redirected ({}) {} -> {}",
                reply.status,
                redact_url_for_log(&target.url()),
                redact_url_for_log(&location)
            );
            target = upstream::resolve_rtsp_redirect(&target, &location)
                .map_err(|e| ApiResponse::<Value>::error_with_status(StatusCode::BAD_GATEWAY, e))?;
            continue;
        }

        describe = Some(reply);
        client = Some(candidate);
        break;
    }
    let describe = describe.ok_or_else(|| {
        ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_GATEWAY,
            "RTSP DESCRIBE redirect chain did not reach a final target",
        )
    })?;
    let mut client = client.expect("RTSP client is set whenever DESCRIBE returned a reply");
    if !(200..300).contains(&describe.status) {
        record_source_result_later(
            &state,
            source_target,
            false,
            Some(format!("DESCRIBE {}", describe.status)),
        );
        if let Some(sk) = source_key {
            state
                .source_plane
                .note_failure(sk, "status", &format!("DESCRIBE {}", describe.status));
            state.source_plane.end_upstream(sk, "DESCRIBE rejected");
        }
        let msg = format!("RTSP DESCRIBE rejected with status {}", describe.status);
        if let Some(l) = rtsp_leader.take() {
            l.fail(SharedError {
                status: 502,
                message: msg.clone(),
            });
        }
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_GATEWAY,
            msg,
        ));
    }
    let target_url = target.url();

    // OPTIONS is advisory: a server that does not answer it must not break the
    // stream, so its outcome is only logged.
    match client.request("OPTIONS", &target_url, None, &[]).await {
        Ok(reply) if !(200..300).contains(&reply.status) => {
            tracing::debug!("RTSP OPTIONS returned {}", reply.status)
        }
        Err(e) => tracing::debug!("RTSP OPTIONS failed (ignored): {}", e),
        Ok(_) => {}
    }

    // SETUP: ask for TCP interleaved explicitly.
    let setup = client
        .request(
            "SETUP",
            &target_url,
            None,
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        )
        .await
        .map_err(|e| {
            if let Some(sk) = source_key {
                state
                    .source_plane
                    .note_failure(sk, "request", &format!("SETUP failed: {}", e));
                state.source_plane.end_upstream(sk, "SETUP failed");
            }
            let msg = format!("RTSP SETUP failed: {}", e);
            if let Some(l) = rtsp_leader.take() {
                l.fail(SharedError {
                    status: 502,
                    message: msg.clone(),
                });
            }
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_GATEWAY, msg)
        })?;
    if !(200..300).contains(&setup.status) {
        record_source_result_later(
            &state,
            source_target,
            false,
            Some(format!("SETUP {}", setup.status)),
        );
        if let Some(sk) = source_key {
            state
                .source_plane
                .note_failure(sk, "status", &format!("SETUP {}", setup.status));
            state.source_plane.end_upstream(sk, "SETUP rejected");
        }
        let msg = format!(
            "RTSP SETUP rejected with status {} (the source may require UDP transport)",
            setup.status
        );
        if let Some(l) = rtsp_leader.take() {
            l.fail(SharedError {
                status: 502,
                message: msg.clone(),
            });
        }
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_GATEWAY,
            msg,
        ));
    }
    let transport = setup.header("transport").unwrap_or("").to_string();
    let Some((rtp_channel, _rtcp_channel)) = upstream::interleaved_channels(&transport) else {
        if let Some(sk) = source_key {
            state
                .source_plane
                .note_failure(sk, "status", "non-interleaved transport");
            state.source_plane.end_upstream(sk, "non-interleaved transport");
        }
        let msg = format!(
            "RTSP server negotiated a non-interleaved transport ({}): UDP RTP relay is not supported yet",
            transport
        );
        if let Some(l) = rtsp_leader.take() {
            l.fail(SharedError {
                status: 502,
                message: msg.clone(),
            });
        }
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_GATEWAY,
            msg,
        ));
    };

    let session = setup
        .header("session")
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());

    let play = client
        .request(
            "PLAY",
            &target_url,
            session.as_deref(),
            &[("Range", "npt=0.000-")],
        )
        .await
        .map_err(|e| {
            if let Some(sk) = source_key {
                state
                    .source_plane
                    .note_failure(sk, "request", &format!("PLAY failed: {}", e));
                state.source_plane.end_upstream(sk, "PLAY failed");
            }
            let msg = format!("RTSP PLAY failed: {}", e);
            if let Some(l) = rtsp_leader.take() {
                l.fail(SharedError {
                    status: 502,
                    message: msg.clone(),
                });
            }
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_GATEWAY, msg)
        })?;
    if !(200..300).contains(&play.status) {
        if let Some(sk) = source_key {
            state
                .source_plane
                .note_failure(sk, "status", &format!("PLAY {}", play.status));
            state.source_plane.end_upstream(sk, "PLAY rejected");
        }
        let msg = format!("RTSP PLAY rejected with status {}", play.status);
        if let Some(l) = rtsp_leader.take() {
            l.fail(SharedError {
                status: 502,
                message: msg.clone(),
            });
        }
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_GATEWAY,
            msg,
        ));
    }

    tracing::info!(
        "RTSP PLAY started (interleaved channel {}, session {})",
        rtp_channel,
        session.as_deref().unwrap_or("-")
    );

    // PLAY accepted: the RTSP source plays. Record it before pumping the body so
    // the channel list reflects the play the moment it starts.
    record_source_result_later(&state, source_target, true, None);
    let connect_ms = rtsp_started.elapsed().as_millis() as u64;
    state.source_plane.qos.note_connect(true, connect_ms);
    state.source_plane.qos.note_ttfb(connect_ms);
    if let Some(sk) = source_key {
        state.source_plane.note_ready(sk, connect_ms, connect_ms);
    }

    let (tcp, leftover) = client.into_parts();
    if let Some(l) = rtsp_leader.take() {
        if let Some(g) = upstream_guard.take() {
            g.disarm();
        }
        let body = l.publish_stream(
            tcp,
            leftover,
            rtp_channel,
            Arc::clone(&state.source_plane),
            upstream_permit,
        );
        return Ok(shared_rtsp_response(body.rx, rtsp_session, true));
    }
    let body = stream_rtsp_interleaved(tcp, leftover, rtp_channel, rtsp_session, upstream_permit);

    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// Forward interleaved RTSP media as a raw MPEG-TS byte stream.
///
/// `$`-framed packets on the negotiated RTP channel are stripped of their RTP
/// header (`strip_rtp_payload`, shared with the multicast path); the RTCP
/// channel and any non-framed server chatter are dropped.
#[allow(dead_code)]
fn stream_rtsp_interleaved(
    tcp: tokio::net::TcpStream,
    first: Vec<u8>,
    rtp_channel: u8,
    session: crate::unicast_sessions::Handle,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> axum::body::Body {
    axum::body::Body::from_stream(stream::unfold(
        (tcp, first, session, permit),
        move |(mut tcp, buf, session, _permit)| async move {
            let mut buf = buf;
            loop {
                // 面板「断开」：正在泵的 RTSP 交织流立刻收尾，播放器看到 EOF。
                if session.cancelled() {
                    return None;
                }
                // Emit every complete media frame already buffered.
                if let Some((channel, len, total)) = upstream::parse_interleaved(&buf) {
                    let payload = buf[4..4 + len].to_vec();
                    buf.drain(..total);
                    if channel != rtp_channel {
                        continue; // RTCP / control channel
                    }
                    let ts = omni_core_network::strip_rtp_payload(&payload);
                    if ts.is_empty() {
                        continue;
                    }
                    session.add_tx(ts.len() as u64);
                    return Some((
                        Ok::<Bytes, io::Error>(Bytes::copy_from_slice(ts)),
                        (tcp, buf, session, _permit),
                    ));
                }
                // Drop non-framed bytes up to the next frame marker, keeping a few
                // bytes in case a frame header straddles the read boundary.
                match buf.iter().position(|b| *b == 0x24) {
                    Some(0) => {}
                    Some(pos) => {
                        buf.drain(..pos);
                    }
                    None => {
                        let keep = buf.len().saturating_sub(3);
                        buf.drain(..keep);
                    }
                }
                let mut chunk = vec![0u8; 64 * 1024];
                match tcp.read(&mut chunk).await {
                    Ok(0) => return None,
                    Ok(n) => {
                        // RX: everything the upstream TCP socket hands us (interleaved
                        // framing and RTP headers included) — the player only ever sees
                        // the stripped TS counted as TX above.
                        session.add_rx(n as u64);
                        chunk.truncate(n);
                        buf.extend_from_slice(&chunk);
                    }
                    Err(e) => return Some((Err(e), (tcp, Vec::new(), session, _permit))),
                }
            }
        },
    ))
}

/// Box-wide catch-up rewrite profile from `[timeshift]`.
fn global_seek_profile(state: &AppState) -> seek::SeekProfile {
    seek::SeekProfile::from_settings(&state.settings.timeshift)
}

/// `interface:<id>` (the importer owner label) → interface id.
fn interface_id_from_owner(owner: &str) -> Option<i64> {
    let (kind, id) = owner.trim().split_once(':')?;
    if !kind.eq_ignore_ascii_case("interface") {
        return None;
    }
    let id = id.trim().parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

/// Effective catch-up profile for a proxied request (P1-2).
///
/// The IPTV interface owning the matched channel source overrides `[timeshift]`
/// field by field; manual sources, unknown owners and deleted interfaces fall
/// back to the global settings. Only interfaces that captured the source via
/// `apply` (`owner = interface:<id>`) take part, so a manual playlist can never
/// be rewritten by an unrelated interface.
async fn seek_profile_for_request(
    state: &AppState,
    authority: &str,
    path: &str,
) -> seek::SeekProfile {
    let base = global_seek_profile(state);
    let owner = {
        let channels = state.channel_manager.read().await.get_channels().await;
        match match_unicast_source_in(&channels, authority, path) {
            Some((_, _, owner)) => owner,
            None => return base,
        }
    };
    let Some(id) = interface_id_from_owner(&owner) else {
        return base;
    };
    match crate::iptv_interface::seek_profile_for_interface(&state.db, id).await {
        Some(over) => base.overlay(over),
        None => base,
    }
}

/// `/status` label for a proxied unicast session: `live` / `timeshift` / `catchup`.
///
/// The three states the panel shows (直播 / 时移 / 回看) must all come from the
/// same seek judgement the rewriter uses, otherwise a row could say 直播 while
/// the engine is rewriting its time window.
fn replay_session_mode(query: &str, cfg: &seek::SeekConfig<'_>) -> &'static str {
    if !seek::is_catchup(query, cfg) {
        "live"
    } else {
        seek::replay_kind(query, cfg).unwrap_or("catchup")
    }
}

/// Match one proxied unicast session back to `(channel id, name, source
/// ordinal)` using the reduced index built in [`build_diag`].
///
/// RTSP sessions record `example_path` as `/host/<operator path>` while HTTP
/// sessions record just `<operator path>`, so the host prefix is stripped before
/// comparing. Sources of one channel may nest (an HLS playlist path is a prefix
/// of its segments, a `…/index.smil` source of a range of segment URLs), so the
/// **longest** matching path wins.
fn match_unicast_channel(
    session: &crate::unicast_sessions::UnicastSession,
    index: &[(String, String, u32, String, u32)],
) -> Option<(u32, String, u32)> {
    let raw = session.example_path.as_str();
    let host = session.authority.split(':').next().unwrap_or("");
    let rtsp_prefix = format!("/{}/", host);
    let path = match raw.strip_prefix(&rtsp_prefix) {
        Some(rest) => format!("/{}", rest),
        None => raw.to_string(),
    };
    let mut best: Option<&(String, String, u32, String, u32)> = None;
    for row in index {
        if row.0 != session.authority {
            continue;
        }
        // Exact path, a playlist that prefixes its segments, or a session path
        // that is a prefix of the source (truncated request path).
        let matched =
            row.1 == path || path.starts_with(row.1.as_str()) || row.1.starts_with(path.as_str());
        if matched && best.map(|b| row.1.len() > b.1.len()).unwrap_or(true) {
            best = Some(row);
        }
    }
    best.map(|row| (row.2, row.3.clone(), row.4))
}

/// Resolve one proxied unicast request (`authority` + operator path) back to the
/// channel library row and its **0-based** source ordinal.
///
/// Used by the proxies for two things that are per *play*, not per request:
/// attaching the session to its channel (so a zap can retire the previous
/// channel's row at once) and writing the source's play result. Matching mirrors
/// [`match_unicast_channel`]: both sides are reduced to `host:port` + path
/// (query dropped), RTSP's `/host/` prefix is stripped, and the longest matching
/// path wins (an HLS playlist path prefixes its segments).
///
/// Cost: one channel-list read per **new** play (callers check `session_new`);
/// it must not run per HLS segment.
/// Match one proxied upstream (`authority` + operator path) against the channel
/// library, returning `(channel id, 0-based source index, source owner)`.
///
/// RTSP sessions record their path as `/<host>/<operator path>` while sources
/// carry the bare operator URL, so the `/host/` prefix is stripped first. The
/// longest matching source path wins (an HLS playlist path prefixes its
/// segments). The owner (`interface:<id>` for captured sources) drives the
/// per-interface seek profile (P1-2).
fn match_unicast_source_in(
    channels: &[omni_core_logic::channel_manager::Channel],
    authority: &str,
    path: &str,
) -> Option<(u32, u32, String)> {
    let host = authority.split(':').next().unwrap_or("");
    let rtsp_prefix = format!("/{}/", host);
    let want = match path.strip_prefix(&rtsp_prefix) {
        Some(rest) => format!("/{}", rest),
        None => path.to_string(),
    };
    let want = want.split('?').next().unwrap_or("/");
    // Normalize the request side exactly like the library side: a request for
    // `/http/host/path` (implicit :80) must match a `http://host/path` source
    // and vice versa. `authority` is already normalized by the proxy, this is
    // the belt-and-braces path for direct callers.
    let default_port = if authority.ends_with(":554") { 554 } else { 80 };
    let authority = crate::upstream::normalize_authority(authority, default_port);
    let mut best: Option<(usize, u32, u32, String)> = None;
    for c in channels {
        for (i, src) in c.sources.iter().enumerate() {
            let Some((_scheme, auth, src_path)) =
                crate::upstream::parse_source_url(strip_quality_suffix(&src.url))
            else {
                continue;
            };
            if !auth.eq_ignore_ascii_case(&authority) {
                continue;
            }
            let matched =
                src_path == want || want.starts_with(src_path.as_str()) || src_path.starts_with(want);
            if matched
                && best
                    .as_ref()
                    .map(|(len, _, _, _)| src_path.len() > *len)
                    .unwrap_or(true)
            {
                best = Some((src_path.len(), c.id, i as u32, src.owner.clone()));
            }
        }
    }
    best.map(|(_, id, index, owner)| (id, index, owner))
}

/// Same as [`resolve_unicast_source`] but also returns the channel name so the
/// unified source plane can label its health row without a second lookup.
async fn resolve_unicast_source_info(
    state: &Arc<AppState>,
    authority: &str,
    path: &str,
) -> Option<(u32, u32, String)> {
    let channels = state.channel_manager.read().await.get_channels().await;
    let (id, index, _) = match_unicast_source_in(&channels, authority, path)?;
    let name = channels
        .iter()
        .find(|c| c.id == id)
        .map(|c| c.name.clone())
        .unwrap_or_default();
    Some((id, index, name))
}

/// The query string to put on the upstream URL (leading `?` included, empty
/// when the caller sent none).
///
/// This is where catch-up times are handled (M1-13…16): the `playseek`/`tvdr`
/// value is re-framed for the configured zone and shifted by the configured
/// offset. When nothing has to change the caller's query is passed through
/// byte-for-byte (T-09: a signed URL must survive the relay).
fn upstream_query(
    raw_query: Option<&str>,
    cfg: &seek::SeekConfig<'_>,
    headers: &HeaderMap,
) -> (String, Option<seek::QueryTrace>) {
    let Some(query) = raw_query else {
        return (String::new(), None);
    };
    let user_agent = headers.get("user-agent").and_then(|v| v.to_str().ok());
    // P0-2: what the engine read the window as, for /status + /api/diag. The
    // forwarded bytes are still decided by `rewrite_query` below (and the
    // trace never replaces that decision).
    let trace = seek::trace_query(query, cfg, user_agent);
    let rewritten = seek::rewrite_query(query, cfg, user_agent)
        .map(|rewrite| {
            // debug, not info: an HLS catch-up replays the query on every
            // segment request. An empty `parameter` means only the engine-only
            // pairs were stripped.
            if !rewrite.parameter.is_empty() {
                tracing::debug!(
                    "catch-up seek rewritten {}={} -> {} (rule {}, tz {} {:+}s)",
                    rewrite.parameter,
                    rewrite.from,
                    rewrite.to,
                    rewrite.rule,
                    rewrite.tz_source,
                    rewrite.tz_offset_secs
                );
            }
            rewrite.query
        })
        .unwrap_or_else(|| query.to_string());
    // The admin token is ours: it must never reach the operator. `RawQuery`
    // arrives without the leading `?`, so `strip_query_token` returns the
    // remaining pairs without it too; re-add the `?` or the upstream URL
    // becomes `.../path?x=1` -> `.../pathx=1` (a signed RTSP/HTTP URL with
    // other parameters plus an admin token failed with 400/404).
    let query = match crate::admin_token::strip_query_token(&rewritten) {
        Some(stripped) if !stripped.is_empty() => stripped,
        Some(_) => String::new(),
        None => format!("?{}", rewritten),
    };
    let query = if !query.is_empty() && !query.starts_with('?') {
        format!("?{}", query)
    } else {
        query
    };
    (query, trace)
}

/// Header names the `/http/*` relay must never forward upstream.
///
/// `host` is replaced by the upstream authority; the hop-by-hop headers describe
/// the connection between the player and this engine; `content-length` /
/// `transfer-encoding` belong to a request body this relay does not forward (it
/// always issues its own `GET`); `accept-encoding` is dropped because the HLS
/// manifest rewrite path expects an identity body. Viewer credentials are also
/// dropped: `/http/*` is anonymous, so forwarding `Authorization`, `Cookie`, or
/// `Proxy-Authorization` would hand the caller's secrets (including the console
/// cookie) to any URL they name. Player fingerprint and media headers such as
/// `User-Agent`, `Referer`, and `Range` still pass through.
const UPSTREAM_DROPPED_HEADERS: [&str; 13] = [
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "content-length",
    "accept-encoding",
    "upgrade",
    "authorization",
    "proxy-authorization",
    "cookie",
];

/// Strip CR/LF (and surrounding blanks) so a player-supplied header value can
/// never inject an extra header line into the upstream request.
fn sanitize_header_value(value: &str) -> String {
    value.replace(['\r', '\n'], " ").trim().to_string()
}

/// Build the header list of an upstream `/http/*` request.
///
/// Default behaviour (both overrides unset) passes the player's non-credential
/// headers (`User-Agent`, `Referer`, `Range`, ...) so per-source fingerprints
/// keep working. Viewer credentials (`Authorization`, `Proxy-Authorization`, and
/// `Cookie`) are always stripped because the proxy destination is caller-chosen.
///
/// `user_agent` / `referer` are the `[network] upstream_user_agent` /
/// `upstream_referer` overrides: when set they **replace** the player's value
/// instead of being appended (duplicate `User-Agent` headers make some origins
/// reject the request). Blank overrides count as unset.
fn upstream_forward_headers(
    headers: &HeaderMap,
    user_agent: Option<&str>,
    referer: Option<&str>,
) -> Vec<(String, String)> {
    let user_agent = user_agent.map(str::trim).filter(|v| !v.is_empty());
    let referer = referer.map(str::trim).filter(|v| !v.is_empty());
    let mut out: Vec<(String, String)> = Vec::with_capacity(headers.len() + 3);
    for (name, value) in headers.iter() {
        // HeaderMap keys are lowercase already; normalize defensively.
        let name_lower = name.as_str().to_ascii_lowercase();
        if UPSTREAM_DROPPED_HEADERS.contains(&name_lower.as_str())
            || name_lower.starts_with("x-omni")
            || (user_agent.is_some() && name_lower == "user-agent")
            || (referer.is_some() && name_lower == "referer")
        {
            continue;
        }
        // Non-ASCII / opaque values cannot be relayed as a header line.
        let Ok(value) = value.to_str() else { continue };
        let value = sanitize_header_value(value);
        if value.is_empty() {
            continue;
        }
        out.push((name_lower, value));
    }
    let has_ua = out.iter().any(|(k, _)| k == "user-agent");
    match user_agent {
        Some(ua) => out.push(("user-agent".to_string(), sanitize_header_value(ua))),
        None if !has_ua => out.push((
            "user-agent".to_string(),
            upstream::DEFAULT_USER_AGENT.to_string(),
        )),
        None => {}
    }
    if !out.iter().any(|(k, _)| k == "accept") {
        out.push(("accept".to_string(), "*/*".to_string()));
    }
    if let Some(referer) = referer {
        out.push(("referer".to_string(), sanitize_header_value(referer)));
    }
    // The admin token may ride in the User-Agent (`OMNITOKEN/<token>`): it is
    // ours and must never reach the operator.
    for (name, value) in out.iter_mut() {
        if name == "user-agent" {
            *value = crate::admin_token::strip_user_agent_token(value);
        }
    }
    out.retain(|(name, value)| name != "user-agent" || !value.is_empty());
    out
}

/// GET /http/:addr - HTTP proxy (e.g. `/http/192.168.1.100:8080/stream.ts`).
///
/// Semantics (T-07/T-08/T-09):
/// * the caller's query string is forwarded verbatim — signed HLS URLs and
///   catch-up parameters depend on it;
/// * the upstream status line and headers are relayed (no more flattening every
///   answer to `200 video/mp2t`), with hop-by-hop headers left to us;
/// * a playlist (`.m3u8`/`.m3u` by path, or an HLS content type) is buffered,
///   de-chunked if needed and rewritten so its segments come back through this
///   proxy — relative URIs are left alone because the engine path mirrors the
///   upstream path;
/// * everything else (TS segments, `video/mp4`, …) is streamed as-is,
///   chunked pass-through included.
/// * the player's own request headers are relayed to the origin (M1-10), minus
///   the ones that would corrupt the relay and minus an explicit
///   `[network] upstream_user_agent` / `upstream_referer` override.
pub async fn http_proxy(
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    http_proxy_inner(state, Some(addr), raw_query, headers, None).await
}

async fn http_proxy_inner(
    state: Arc<AppState>,
    addr: Option<String>,
    raw_query: Option<String>,
    headers: HeaderMap,
    pre: Option<KeyedUnicastPre>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    let upstream_permit = state
        .upstream_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiResponse::<Value>::error_with_status(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many concurrent upstream streams",
            )
        })?;
    let (host, port, path, raw_query, seek_profile, pre_binding, rewrite_base, host_port) =
        if let Some(pre) = pre {
            let path = if pre.path.starts_with('/') {
                pre.path
            } else {
                format!("/{}", pre.path)
            };
            let host_port = upstream::normalize_authority(&format!("{}:{}", pre.host, pre.port), 80);
            let rewrite_base = pre
                .rewrite_base
                .unwrap_or_else(|| upstream::RewriteBase::Legacy {
                    authority: host_port.clone(),
                });
            (
                pre.host,
                pre.port,
                path,
                raw_query,
                pre.profile,
                pre.binding,
                rewrite_base,
                host_port,
            )
        } else {
            // Parse HTTP address: "host:port[/path]" (port defaults to 80). A
            // `$quality-tag` tail from an exported playlist may sit in path or query.
            let addr = strip_quality_suffix(addr.as_deref().unwrap_or("")).to_string();
            let raw_query = raw_query
                .as_deref()
                .map(strip_quality_suffix)
                .map(str::to_string);
            let (host_port, http_path) = if let Some(pos) = addr.find('/') {
                (&addr[..pos], Some(&addr[pos + 1..]))
            } else {
                (addr.as_str(), None)
            };
            let (host, port) = match host_port.split_once(':') {
                Some((h, p)) => {
                    let port: u16 = p.parse().map_err(|_| {
                        ApiResponse::<Value>::error_with_status(
                            StatusCode::BAD_REQUEST,
                            "Invalid port",
                        )
                    })?;
                    (h.to_string(), port)
                }
                None => (host_port.to_string(), 80u16),
            };
            let path = http_path
                .map(|p| format!("/{}", p))
                .unwrap_or_else(|| "/".to_string());
            // Canonical `host:port` (default :80, userinfo stripped, lower-case
            // host): the channel-library matcher normalizes source URLs the same
            // way, so an HTTP source written without an explicit `:80` is still
            // recognised at connection time.
            let host_port = upstream::normalize_authority(host_port, 80);
            // Catch-up times are re-framed/shifted here when `[timeshift]` (or the
            // owning interface's P1-2 profile) asks for it.
            let seek_profile = seek_profile_for_request(&state, &host_port, &path).await;
            let rewrite_base = upstream::RewriteBase::Legacy {
                authority: host_port.clone(),
            };
            (
                host,
                port,
                path,
                raw_query,
                seek_profile,
                None,
                rewrite_base,
                host_port,
            )
        };
    let seek_cfg = seek_profile.as_config(state.settings.timeshift.enabled);
    let (query, query_trace) = upstream_query(raw_query.as_deref(), &seek_cfg, &headers);
    let path_query = format!("{}{}", path, query);
    let path_query_log = format!("{}{}", path, redact_query_for_log(&query));

    tracing::info!("HTTP proxy {}:{}{}", host, port, path_query_log);

    // Register the play session for /status: the multicast registry cannot see
    // proxied unicast/catch-up streams, so without this the panel showed nothing
    // while segments were clearly being fetched.
    let peer = headers
        .get("x-omni-peer")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    // 面板「断开」之后的封禁期：HLS 播放器几秒内就会重新请求播放列表/分片，
    // 只有直接回 403 才能让"断开"看起来真的停了（见 unicast_sessions::cancel）。
    if state.unicast_sessions.is_blocked(&peer, &host_port) {
        return Err(ApiResponse::<Value>::error_with_status(
            StatusCode::FORBIDDEN,
            "Playback was disconnected from /status; retry in a minute",
        ));
    }
    let session_kind: &'static str = if upstream::is_manifest(&path, None) {
        "hls"
    } else {
        "http"
    };
    // 单播直播 vs 回看（时移）：面板必须分得清 —— 判据与 seek 改写同源，见
    // `replay_session_mode`（回看的 query 里带 `playseek`/`starttime` 之类的时间参数）。
    let session_mode: &'static str = replay_session_mode(&query, &seek_cfg);
    let (session, session_new) =
        state
            .unicast_sessions
            .begin(session_kind, session_mode, &host_port, &path, &peer);
    if let Some(trace) = query_trace {
        state.unicast_sessions.note_rewrite(&session, trace.into());
    }
    // Bind the session to its channel-library source (so a zap retires the
    // previous channel's row immediately) and keep the target for the health
    // marker written after the upstream handshake. A later request of the same
    // play (HLS segment, reconnect) reuses the binding stored on the session;
    // only when nothing is bound yet do we scan the channel list. Previously
    // only the very first request resolved the source, so a connect failure on
    // a reconnect was recorded with `target = None` and vanished from the
    // source's health history.
    let mut target: Option<(u32, u32)> = pre_binding;
    let mut target_name = String::new();
    if target.is_none() {
        target = session.bound_source();
    }
    if session_new {
        if let Some((channel_id, index)) = target {
            state
                .unicast_sessions
                .note_channel(&session, channel_id, index);
        }
    }
    if target.is_none() {
        if let Some((channel_id, index, name)) =
            resolve_unicast_source_info(&state, &host_port, &path).await
        {
            state
                .unicast_sessions
                .note_channel(&session, channel_id, index);
            target = Some((channel_id, index));
            target_name = name;
        }
    }

    // The player's own headers are relayed upstream (full passthrough) unless
    // `[network] upstream_user_agent` / `upstream_referer` override them.
    let upstream_headers = upstream_forward_headers(
        &headers,
        state.settings.network.upstream_user_agent.as_deref(),
        state.settings.network.upstream_referer.as_deref(),
    );

    // `[network] unicast_interface` pins the egress NIC; without it the kernel
    // routes the request by table (wrong on a multi-homed IPTV gateway).
    let http_iface = state.settings.network.unicast_interface.clone();
    let egress = http_iface.as_deref().unwrap_or("default route");
    if http_iface.is_some() {
        tracing::info!("HTTP proxy egress interface: {}", egress);
    }
    // Timeouts: a silent server must not hang a player forever. Field logs used
    // to stop right after "HTTP proxy host:port/…" with no answer at all — that
    // is exactly what a missing read timeout looks like from the outside.
    const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
    const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

    // ---- Unified source plane: health + shared upstream -------------------
    let source_key = target.map(|(c, i)| SourceKey::new(c, i));
    let source_kind = if upstream::is_manifest(&path, None) {
        SourceKind::Hls
    } else {
        SourceKind::HttpTs
    };
    // Share every proxied request by (source, path, replay position): a second
    // viewer of the same HTTP-TS stream, HLS segment or manifest reuses the
    // upstream connection instead of opening another one. Buffered answers
    // (redirects / playlists) stay in the slot for a short TTL.
    let shared_key = shared_key_for(target, &host_port, &path, session_mode, &path_query);
    let mut leader: Option<crate::source_plane::HttpTsLeader> = match state
        .source_plane
        .join_http_ts(shared_key)
    {
        HttpTsJoin::Follower(f) => match f.wait().await {
            HttpTsResult::Body(body) => {
                if let Some(sk) = source_key {
                    state.source_plane.note_reuse(sk);
                }
                session.status(body.head.status);
                drop(upstream_permit);
                return Ok(shared_http_response(&body.head, body.rx, session, false));
            }
            HttpTsResult::Complete(c) => {
                if let Some(sk) = source_key {
                    state.source_plane.note_reuse(sk);
                }
                session.status(c.status);
                session.add_tx(c.body.len() as u64);
                drop(upstream_permit);
                return Ok(shared_complete_response(c));
            }
            HttpTsResult::Failed(e) => {
                drop(upstream_permit);
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY),
                    e.message,
                ));
            }
        },
        HttpTsJoin::Leader(l) => Some(l),
    };
    // Only the leader opens an upstream connection: count it on the source
    // plane here (followers are dedup hits, not new connects). The lease
    // releases `upstream_sessions` on every early return; a published stream
    // hands ownership to its reader task.
    let mut upstream_guard: Option<crate::source_plane::UpstreamLease> = None;
    if let Some(sk) = source_key {
        upstream_guard = Some(state.source_plane.begin_upstream(
            sk,
            &target_name,
            source_kind,
            session_mode,
            &host_port,
            &path,
        ));
    }
    let started = std::time::Instant::now();

    let mut origin = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        upstream::HttpOrigin::connect(&host, port, http_iface.as_deref(), &state.upstream_policy),
    )
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(
                "HTTP proxy connect failed {}:{} (egress {}): {}",
                host,
                port,
                egress,
                e
            );
            record_source_result_later(
                &state,
                target,
                false,
                Some(format!("connect {}:{} failed: {}", host, port, e)),
            );
            let ms = started.elapsed().as_millis() as u64;
            state.source_plane.qos.note_connect(false, ms);
            if let Some(sk) = source_key {
                state
                    .source_plane
                    .note_failure(sk, "connect", &format!("{}:{} {}", host, port, e));
                state.source_plane.end_upstream(sk, "connect failed");
            }
            let msg = format!(
                "Failed to connect to HTTP upstream {}:{} (egress {}): {}",
                host, port, egress, e
            );
            if let Some(l) = leader.take() {
                l.fail(SharedError {
                    status: 502,
                    message: msg.clone(),
                });
            }
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_GATEWAY,
                msg,
            ));
        }
        Err(_) => {
            tracing::warn!(
                "HTTP proxy connect timeout {}:{} (egress {}, {:?})",
                host,
                port,
                egress,
                CONNECT_TIMEOUT
            );
            record_source_result_later(
                &state,
                target,
                false,
                Some(format!("connect {}:{} timed out", host, port)),
            );
            let ms = started.elapsed().as_millis() as u64;
            state.source_plane.qos.note_connect(false, ms);
            if let Some(sk) = source_key {
                state.source_plane.note_failure(
                    sk,
                    "connect",
                    &format!("{}:{} timed out", host, port),
                );
                state.source_plane.end_upstream(sk, "connect timeout");
            }
            let msg = format!(
                "HTTP upstream {}:{} did not accept a connection within {:?} (egress {})",
                host, port, CONNECT_TIMEOUT, egress
            );
            if let Some(l) = leader.take() {
                l.fail(SharedError {
                    status: 504,
                    message: msg.clone(),
                });
            }
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::GATEWAY_TIMEOUT,
                msg,
            ));
        }
    };
    let connect_ms = started.elapsed().as_millis() as u64;
    state.source_plane.qos.note_connect(true, connect_ms);

    let head = match tokio::time::timeout(
        RESPONSE_TIMEOUT,
        origin.request("GET", &path_query, &host_port, &upstream_headers),
    )
    .await
    {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            tracing::warn!(
                "HTTP proxy request failed {}:{}{} (egress {}): {}",
                host,
                port,
                path_query_log,
                egress,
                e
            );
            record_source_result_later(
                &state,
                target,
                false,
                Some(format!("request failed: {}", e)),
            );
            if let Some(sk) = source_key {
                state
                    .source_plane
                    .note_failure(sk, "request", &format!("request failed: {}", e));
                state.source_plane.end_upstream(sk, "request failed");
            }
            let msg = format!("Upstream request failed: {}", e);
            if let Some(l) = leader.take() {
                l.fail(SharedError {
                    status: 502,
                    message: msg.clone(),
                });
            }
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_GATEWAY,
                msg,
            ));
        }
        Err(_) => {
            tracing::warn!(
                "HTTP proxy no response within {:?} from {}:{}{} (egress {})",
                RESPONSE_TIMEOUT,
                host,
                port,
                path_query_log,
                egress
            );
            record_source_result_later(
                &state,
                target,
                false,
                Some(format!("no response within {:?}", RESPONSE_TIMEOUT)),
            );
            if let Some(sk) = source_key {
                state.source_plane.note_failure(
                    sk,
                    "request",
                    &format!("no response within {:?}", RESPONSE_TIMEOUT),
                );
                state.source_plane.end_upstream(sk, "response timeout");
            }
            let msg = format!(
                "HTTP upstream {}:{} sent no response within {:?} (egress {})",
                host, port, RESPONSE_TIMEOUT, egress
            );
            if let Some(l) = leader.take() {
                l.fail(SharedError {
                    status: 504,
                    message: msg.clone(),
                });
            }
            return Err(ApiResponse::<Value>::error_with_status(
                StatusCode::GATEWAY_TIMEOUT,
                msg,
            ));
        }
    };

    let content_type = head.content_type().map(|s| s.to_string());
    session.status(head.status);
    let ttfb_ms = started.elapsed().as_millis() as u64;
    state.source_plane.qos.note_ttfb(ttfb_ms);
    if let Some(sk) = source_key {
        state.source_plane.note_ready(sk, connect_ms, ttfb_ms);
    }
    // Upstream answered: this is the play outcome of that source. A 4xx/5xx is a
    // real failure (and belongs in the channel list, not only in the log); a 2xx
    // or a redirect proves the source responds, which is what the marker means.
    if head.status >= 400 {
        record_source_result_later(&state, target, false, Some(format!("HTTP {}", head.status)));
        if let Some(sk) = source_key {
            state
                .source_plane
                .note_failure(sk, "status", &format!("HTTP {}", head.status));
        }
    } else {
        record_source_result_later(&state, target, true, None);
    }
    // One line per upstream answer: without it a failing channel is a silent
    // black box (the old log printed only the outgoing URL).
    tracing::info!(
        "HTTP proxy {}:{}{} → {} ({})",
        host,
        port,
        path_query_log,
        head.status,
        content_type.as_deref().unwrap_or("-")
    );

    // Redirects are relayed **before** playlist handling: a 3xx answer to a
    // `.m3u8` URL has an empty body, and the playlist branch rebuilds the
    // response without the upstream headers — including `Location` — which left
    // the player with nothing to follow. The Location is rewritten to come back
    // through this proxy: the operator's host is unreachable from the player's
    // LAN, so handing it out verbatim fails the channel.
    if (300..400).contains(&head.status) {
        if let Some(loc) = head.header("location") {
            let rewritten = upstream::rewrite_uri_with_base(loc, &rewrite_base);
            tracing::info!(
                "HTTP proxy {}:{} redirect {} → {}",
                host,
                port,
                redact_url_for_log(loc),
                rewritten
            );
            let resp = SharedComplete {
                status: head.status,
                headers: vec![
                    ("Location".to_string(), rewritten),
                    ("Cache-Control".to_string(), "no-cache".to_string()),
                ],
                body: Bytes::new(),
            };
            if let Some(g) = upstream_guard.take() {
                g.disarm();
            }
            if let Some(sk) = source_key {
                state.source_plane.end_upstream(sk, "redirect");
            }
            if let Some(l) = leader.take() {
                l.complete(resp.clone());
            }
            return Ok(shared_complete_response(resp));
        }
    }

    // --- HLS playlist: buffer, de-chunk, rewrite ---------------------------
    if upstream::is_manifest(&path, content_type.as_deref()) {
        let raw = tokio::time::timeout(RESPONSE_TIMEOUT, origin.read_body(&head))
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upstream playlist response timed out",
                ))
            })
            .map_err(|e| {
                tracing::warn!(
                    "HTTP proxy playlist read failed {}:{}{}: {}",
                    host,
                    port,
                    path_query_log,
                    e
                );
                ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to read upstream playlist: {}", e),
                )
            })?;
        let raw = if head.is_chunked() {
            upstream::decode_chunked(&raw).map_err(|e| {
                ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to decode chunked playlist: {}", e),
                )
            })?
        } else {
            raw
        };
        let text = String::from_utf8_lossy(&raw).to_string();
        let rewritten = upstream::rewrite_manifest_with_base(&text, &rewrite_base);
        let bytes = Bytes::from(rewritten.into_bytes());
        // A playlist is read whole, so both directions are known here: RX = the
        // upstream body (post-dechunk payload), TX = the rewritten body the player
        // receives (rewritten URLs make it marginally larger).
        session.add_rx(raw.len() as u64);
        session.add_tx(bytes.len() as u64);
        tracing::info!(
            "HTTP proxy rewrote playlist {}:{} ({} -> {} bytes)",
            host_port,
            path,
            raw.len(),
            bytes.len()
        );
        let resp = SharedComplete {
            status: head.status,
            headers: vec![
                (
                    "Content-Type".to_string(),
                    content_type
                        .unwrap_or_else(|| "application/vnd.apple.mpegurl".to_string()),
                ),
                ("Content-Length".to_string(), bytes.len().to_string()),
                ("Cache-Control".to_string(), "no-cache".to_string()),
            ],
            body: bytes,
        };
        if let Some(g) = upstream_guard.take() {
            g.disarm();
        }
        if let Some(sk) = source_key {
            state.source_plane.end_upstream(sk, "playlist served");
        }
        if let Some(l) = leader.take() {
            l.complete(resp.clone());
        }
        return Ok(shared_complete_response(resp));
    }

    // --- Everything else: relay status + headers and stream the body -------
    let status = StatusCode::from_u16(head.status).unwrap_or(StatusCode::OK);
    let chunked = head.is_chunked();
    let content_length = head.content_length();
    let shared_head = shared_head_from_reply(&head);
    let (tcp, leftover) = origin.into_parts(&head);

    if let Some(l) = leader.take() {
        if let Some(g) = upstream_guard.take() {
            g.disarm();
        }
        let body = l.publish_stream(
            shared_head,
            tcp,
            leftover,
            content_length,
            Arc::clone(&state.source_plane),
            upstream_permit,
        );
        return Ok(shared_http_response(&body.head, body.rx, session, true));
    }

    let mut builder = axum::response::Response::builder().status(status);
    for (k, v) in &head.headers {
        match k.to_ascii_lowercase().as_str() {
            // Hop-by-hop headers: we decide these ourselves.
            "connection" | "keep-alive" | "transfer-encoding" | "content-length" => continue,
            _ => {
                builder = builder.header(k.as_str(), v.as_str());
            }
        }
    }
    if chunked {
        builder = builder.header("Transfer-Encoding", "chunked");
    } else if let Some(len) = content_length {
        builder = builder.header("Content-Length", len.to_string());
    }
    if content_type.is_none() {
        builder = builder.header("Content-Type", "video/mp2t");
    }

    Ok(builder
        .body(stream_http_body(
            tcp,
            leftover,
            content_length,
            session,
            upstream_permit,
            Arc::clone(&state.source_plane),
            source_key,
        ))
        .unwrap())
}

/// Rewrite an upstream redirect (`Location`) so the player comes back through
/// this proxy instead of trying to reach an IPTV-only address itself.
///
/// `/http/*` relays statuses verbatim (T-07), which is right for playlists and
/// segments but wrong for `3xx`: an operator `Location` is unreachable from the
/// player's LAN, so the channel never starts. `https://` targets and odd shapes
/// are handed through unchanged (the engine has no TLS proxy).
fn rewrite_redirect_location(location: &str, upstream_authority: &str) -> String {
    let t = location.trim();
    let lower = t.to_ascii_lowercase();
    if let Some(rest) = lower.starts_with("http://").then(|| &t["http://".len()..]) {
        return format!("/http/{}", rest);
    }
    if t.starts_with('/') {
        return format!("/http/{}{}", upstream_authority, t);
    }
    t.to_string()
}

/// Shared-upstream key for one proxied request: library source when known,
/// otherwise the raw authority + path. The replay position is part of the key
/// so live and catch-up (and two different catch-up windows) never share one
/// upstream; for live the request query is ignored so two viewers with
/// different session tokens still share the stream.
fn position_key(mode: &str, query: &str) -> String {
    if mode == "live" {
        return "live".to_string();
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    query.hash(&mut h);
    format!("{}:{:x}", mode, h.finish())
}

fn shared_key_for(
    target: Option<(u32, u32)>,
    authority: &str,
    path: &str,
    mode: &str,
    query: &str,
) -> SharedKey {
    let pos = position_key(mode, query);
    match target {
        Some((cid, idx)) => SharedKey::channel(SourceKey::new(cid, idx), path, &pos),
        None => SharedKey::raw(authority, path, &pos),
    }
}

/// Response head of an upstream reply, with the same header filtering the
/// direct (non-shared) relay applies.
fn shared_head_from_reply(head: &upstream::HttpReply) -> SharedHttpHead {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in &head.headers {
        match k.to_ascii_lowercase().as_str() {
            "connection" | "keep-alive" | "transfer-encoding" | "content-length" => continue,
            _ => headers.push((k.clone(), v.clone())),
        }
    }
    if head.is_chunked() {
        headers.push(("Transfer-Encoding".to_string(), "chunked".to_string()));
    } else if let Some(len) = head.content_length() {
        headers.push(("Content-Length".to_string(), len.to_string()));
    }
    if head.content_type().is_none() {
        headers.push(("Content-Type".to_string(), "video/mp2t".to_string()));
    }
    SharedHttpHead {
        status: head.status,
        headers,
        chunked: head.is_chunked(),
        content_length: head.content_length(),
    }
}

/// Build the streaming response for a shared HTTP upstream subscriber.
fn shared_http_response(
    head: &SharedHttpHead,
    rx: broadcast::Receiver<Bytes>,
    session: crate::unicast_sessions::Handle,
    count_rx: bool,
) -> axum::response::Response {
    let mut builder = axum::response::Response::builder()
        .status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::OK));
    for (k, v) in &head.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let body = axum::body::Body::from_stream(stream::unfold(
        (rx, session, count_rx),
        |(mut rx, session, count_rx)| async move {
            loop {
                if session.cancelled() {
                    return None;
                }
                match rx.recv().await {
                    Ok(chunk) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        if count_rx {
                            session.add_rx(chunk.len() as u64);
                        }
                        session.add_tx(chunk.len() as u64);
                        return Some((Ok::<Bytes, io::Error>(chunk), (rx, session, count_rx)));
                    }
                    // Slow viewer: skip to the live edge instead of buffering.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ));
    builder.body(body).unwrap()
}

/// Build the response for a shared buffered answer (redirect / playlist).
fn shared_complete_response(resp: SharedComplete) -> axum::response::Response {
    let mut builder = axum::response::Response::builder()
        .status(StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK));
    for (k, v) in &resp.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    builder.body(axum::body::Body::from(resp.body)).unwrap()
}

/// Build the streaming response for a shared RTSP upstream subscriber.
fn shared_rtsp_response(
    rx: broadcast::Receiver<Bytes>,
    session: crate::unicast_sessions::Handle,
    count_rx: bool,
) -> axum::response::Response {
    let body = axum::body::Body::from_stream(stream::unfold(
        (rx, session, count_rx),
        |(mut rx, session, count_rx)| async move {
            loop {
                if session.cancelled() {
                    return None;
                }
                match rx.recv().await {
                    Ok(chunk) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        if count_rx {
                            session.add_rx(chunk.len() as u64);
                        }
                        session.add_tx(chunk.len() as u64);
                        return Some((Ok::<Bytes, io::Error>(chunk), (rx, session, count_rx)));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ));
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap()
}

/// Stream an upstream body to the client: already-read bytes first, then the
/// socket, stopping at `Content-Length` when the upstream declared one.
fn stream_http_body(
    tcp: tokio::net::TcpStream,
    first: Vec<u8>,
    content_length: Option<usize>,
    session: crate::unicast_sessions::Handle,
    permit: tokio::sync::OwnedSemaphorePermit,
    plane: Arc<crate::source_plane::SourcePlane>,
    source_key: Option<SourceKey>,
) -> axum::body::Body {
    axum::body::Body::from_stream(stream::unfold(
        (tcp, first, content_length, session, permit, plane, source_key),
        |(mut tcp, pending, remaining, session, _permit, plane, source_key)| async move {
            let mut pending = pending;
            let mut remaining = remaining;
            loop {
                // 面板「断开」：正在转发的主体立刻收尾（连接随流结束关闭）。
                if session.cancelled() {
                    if let Some(k) = source_key {
                        plane.end_upstream(k, "viewer disconnected");
                    }
                    return None;
                }
                if !pending.is_empty() {
                    let (chunk, rest) = match remaining {
                        Some(rem) => {
                            let take = rem.min(pending.len());
                            (pending[..take].to_vec(), pending[take..].to_vec())
                        }
                        None => (std::mem::take(&mut pending), Vec::new()),
                    };
                    if let Some(rem) = remaining {
                        remaining = Some(rem.saturating_sub(chunk.len()));
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    // Keep the /status session alive and count real payload
                    // bytes (this is the only place that sees them for a
                    // streamed body). TX = what the player gets; the upstream
                    // reads below are this session's RX.
                    session.add_tx(chunk.len() as u64);
                    return Some((
                        Ok::<Bytes, io::Error>(Bytes::from(chunk)),
                        (tcp, rest, remaining, session, _permit, plane, source_key),
                    ));
                }
                if remaining == Some(0) {
                    if let Some(k) = source_key {
                        plane.end_upstream(k, "upstream closed");
                    }
                    return None;
                }
                let mut chunk = vec![0u8; 64 * 1024];
                match tcp.read(&mut chunk).await {
                    Ok(0) => {
                        if let Some(k) = source_key {
                            plane.end_upstream(k, "upstream closed");
                        }
                        return None;
                    }
                    Ok(n) => {
                        // RX: the bytes this segment cost us upstream (the first
                        // `pending` chunk was read during the header phase and is
                        // only counted as TX below — at most one buffer's worth).
                        session.add_rx(n as u64);
                        if let Some(k) = source_key {
                            plane.note_data(k, n as u64);
                        }
                        chunk.truncate(n);
                        pending = chunk;
                    }
                    Err(e) => {
                        if let Some(k) = source_key {
                            plane.end_upstream(k, "upstream read error");
                        }
                        return Some((
                            Err(e),
                            (tcp, Vec::new(), remaining, session, _permit, plane, source_key),
                        ));
                    }
                }
            }
        },
    ))
}

/// Best-effort client identity for an axum-served stream request. The front
/// server injects `X-Omni-Peer` (its own TCP peer = the real viewer address)
/// on every tunneled request; `ConnectInfo` is only the loopback relay
/// endpoint and serves as a fallback for direct/internal callers.
fn request_peer(headers: &HeaderMap, conn_peer: SocketAddr) -> SocketAddr {
    headers
        .get("x-omni-peer")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(conn_peer)
}

/// Join-admission outcome for an axum-side multicast join, mirroring the
/// front server (`splice_server::handle_rtp_subscribe`): unmanaged/active
/// addresses stream; a channel backup source is promoted to active in follow
/// mode, else answered with a 302 to the channel's current active source (or
/// 503 when the channel has no multicast active target). `None` = proceed.
fn multicast_admission_response(
    policy: &SourcePolicy,
    addr: SourceAddr,
) -> Option<axum::response::Response> {
    match policy.check(addr) {
        Admission::Unmanaged | Admission::Active => None,
        Admission::Backup(channel_id) => {
            if policy.is_follow_enabled() && policy.promote_active(channel_id, addr) {
                tracing::info!(
                    "follow: channel {} active -> {}:{} (requested via axum)",
                    channel_id,
                    addr.multicast_ip,
                    addr.port
                );
                None
            } else {
                match policy.active_of(channel_id).filter(|a| *a != addr) {
                    Some(a) => {
                        policy.inc_redirect();
                        Some(
                            axum::response::Response::builder()
                                .status(StatusCode::FOUND)
                                .header("Location", format!("/rtp/{}:{}", a.multicast_ip, a.port))
                                .body(axum::body::Body::from(""))
                                .unwrap(),
                        )
                    }
                    None => {
                        policy.inc_rejected();
                        Some(
                            axum::response::Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .body(axum::body::Body::from(
                                    "no active multicast source for this channel",
                                ))
                                .unwrap(),
                        )
                    }
                }
            }
        }
    }
}

/// Subscribe to a multicast address through the shared front ChannelRegistry
/// and return an MPEG-TS HTTP response body that streams the subscriber's
/// private pipe (chunked, RTP already stripped channel-wide by the rx thread).
///
/// Registering through the registry is what makes the play appear on /status
/// and under the no-data watchdog — exactly the front server's `/rtp/`/`/live/`
/// semantics. `subscribe()` performs the blocking IGMP join on first use and
/// may wait for a channel/subscription slot, so it runs on `spawn_blocking`;
/// the pipe read pump runs on another blocking task and the `Subscription` is
/// dropped (auto-unsubscribe) when the HTTP client disconnects or the stream
/// ends.
async fn registry_multicast_body(
    state: Arc<AppState>,
    addr: SourceAddr,
    peer: SocketAddr,
) -> Result<axum::body::Body, ApiResponse<Value>> {
    let iface = state.settings.network.multicast_interface.clone();
    let key = ChannelKey::new(iface, addr.multicast_ip, addr.port);
    let registry = Arc::clone(&state.streaming_registry);

    let subscription =
        match tokio::task::spawn_blocking(move || registry.subscribe(&key, peer)).await {
            Ok(Ok(sub)) => {
                // Distinguishes axum-served plays from front /rtp//live/ plays
                // in the engine log (front logs its own "streaming ... peer"
                // line); peer here is real only when X-Omni-Peer arrived.
                tracing::info!(
                    "axum multicast stream registered in ChannelRegistry ({}:{}, peer {})",
                    addr.multicast_ip,
                    addr.port,
                    peer
                );
                sub
            }
            Ok(Err(e)) => {
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("multicast join failed: {}", e),
                ))
            }
            Err(e) => {
                return Err(ApiResponse::<Value>::error_with_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("join task failed: {}", e),
                ))
            }
        };

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(8);
    tokio::task::spawn_blocking(move || {
        // Non-blocking pipe (channel.rs new_pipe): drain on POLLIN, watch for
        // HUP/ERR (channel teardown closes the write end → EOF).
        let fd = subscription.rx_pipe_r.as_raw_fd();
        let mut buf = vec![0u8; 65536];
        let tick_ms: libc::c_int = 1000;
        loop {
            if tx.is_closed() {
                return; // HTTP client disconnected → drop → unsubscribe
            }
            let mut fds = [libc::pollfd {
                fd,
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            }];
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 1, tick_ms) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = tx.blocking_send(Err(e));
                return;
            }
            if r == 0 {
                continue; // idle keep-alive tick
            }
            let ev = fds[0].revents;
            if ev & (libc::POLLIN | libc::POLLHUP) != 0 {
                let mut eof = false;
                loop {
                    let n =
                        unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                    if n > 0 {
                        if tx
                            .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n as usize])))
                            .is_err()
                        {
                            return; // client disconnected
                        }
                        continue;
                    }
                    if n == 0 {
                        eof = true;
                        break;
                    }
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted
                    {
                        break;
                    }
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
                // Writer closed and pipe drained (channel teardown) or error:
                // end the stream cleanly; the subscription drops on return.
                if eof || (ev & (libc::POLLERR | libc::POLLHUP)) != 0 {
                    return;
                }
            } else if (ev & (libc::POLLERR | libc::POLLHUP)) != 0 {
                return;
            }
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok(axum::body::Body::from_stream(body_stream))
}

// ============================================================================
// M3U Import Handler
// ============================================================================

/// POST /api/import/m3u - Import M3U playlist
pub async fn import_m3u(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let m3u_content = match payload.get("content").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'content' field with M3U playlist",
            )
            .into_response()
        }
    };

    // Optional operator/domain label for every source this import adds (M3 #34);
    // absent = the default domain.
    let import_domain = payload
        .get("domain")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let scope = match manual_import_scope(
        payload.get("role").and_then(|v| v.as_str()),
        import_domain.as_deref(),
        payload.get("region").and_then(|v| v.as_str()),
    ) {
        Ok(s) => s,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response()
        }
    };

    let parsed = match parse_m3u(m3u_content) {
        Ok(p) => p,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!("Failed to parse M3U: {}", e),
            )
            .into_response()
        }
    };

    if parsed.is_empty() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "No entries found in M3U playlist",
        )
        .into_response();
    }

    match run_m3u_import(
        &state,
        parsed,
        import_domain.as_deref(),
        state.app_settings.is_import_group_enabled(),
        false,
        scope.as_ref(),
    )
    .await
    {
        Ok(v) => ApiResponse::success(v).into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// GET /api/import/m3u/url?url=xxx - Import M3U from URL
pub async fn import_m3u_from_url(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let url = match params.get("url") {
        Some(s) => s,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'url' parameter",
            )
            .into_response()
        }
    };
    // Optional operator/domain label for every source this import adds (M3 #34).
    let import_domain = params.get("domain").cloned();
    let scope = match manual_import_scope(
        params.get("role").map(String::as_str),
        import_domain.as_deref(),
        params.get("region").map(String::as_str),
    ) {
        Ok(s) => s,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response()
        }
    };

    // Fetch M3U content from URL
    let response = match reqwest::get(url).await {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!("Failed to fetch M3U: {}", e),
            )
            .into_response()
        }
    };

    let content = match response.text().await {
        Ok(c) => c,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!("Failed to read M3U content: {}", e),
            )
            .into_response()
        }
    };

    let parsed = match parse_m3u(&content) {
        Ok(p) => p,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!("Failed to parse M3U: {}", e),
            )
            .into_response()
        }
    };

    if parsed.is_empty() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "No entries found in M3U playlist",
        )
        .into_response();
    }

    match run_m3u_import(
        &state,
        parsed,
        import_domain.as_deref(),
        state.app_settings.is_import_group_enabled(),
        false,
        scope.as_ref(),
    )
    .await
    {
        Ok(v) => ApiResponse::success(v).into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// Canonical import identity of one playlist line: `tvg-id` → `tvg-name` →
/// display name, lowercased/trimmed. This exact value is persisted in
/// `logical_channels.import_key`, so a later import can match the channel in
/// place and overwrite it instead of appending a duplicate.
fn channel_identity(entry: &ParsedM3uEntry) -> String {
    let candidate = entry
        .tvg_id
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry
                .tvg_name
                .as_ref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            let n = entry.name.trim();
            if n.is_empty() {
                None
            } else {
                Some(n)
            }
        });
    match candidate {
        Some(c) => normalize_identity_twin(c).to_lowercase(),
        // Anonymous line (no id/name): identity by URL so it is stable.
        None => format!("url:{}", entry.url.trim().to_lowercase()),
    }
}

/// Strip the unicast-twin marker from a playlist identity.
///
/// Playlists that pair a multicast line with its unicast twin often stamp the
/// unicast line's `tvg-id` with a `-u` suffix (`201500000063-u`) while the
/// multicast line keeps the bare id (`201500000063`). They are two sources of
/// one channel; operator captures emit one shared tvg-id for every source of a
/// channel, so manual imports must treat them as one identity too (otherwise
/// the same channel is inserted twice — one multicast row, one unicast row).
fn normalize_identity_twin(raw: &str) -> String {
    let t = raw.trim();
    let bytes = t.as_bytes();
    if bytes.len() > 2
        && bytes[bytes.len() - 2] == b'-'
        && (bytes[bytes.len() - 1] == b'u' || bytes[bytes.len() - 1] == b'U')
    {
        t[..t.len() - 2].trim_end().to_string()
    } else {
        t.to_string()
    }
}

/// Strip trailing quality/test markers so variants of the same channel share
/// one identity (`湖南卫视超清` → `湖南卫视`, `金鹰纪实超清测试` → `金鹰纪实`).
fn strip_quality_markers(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    loop {
        let mut hit = false;
        for sfx in [
            "超清测试",
            "高清测试",
            "超清",
            "高清",
            "标清",
            "HD",
            "hd",
            "SD",
            "sd",
        ] {
            if let Some(stripped) = s.strip_suffix(sfx) {
                let t = stripped.trim_end().to_string();
                if !t.is_empty() {
                    s = t;
                    hit = true;
                    break;
                }
            }
        }
        if !hit {
            break;
        }
    }
    s
}

/// Number of non-ASCII letters in a display name, excluding a `时移专用`
/// suffix.  Used to prefer the descriptive portal spelling (`CCTV-1综合`,
/// `CCTV-5+体育`, `CCTV-14少儿`) over a bare abbreviation (`CCTV-1`).
fn display_descriptor_len(name: &str) -> usize {
    let s = name.replace("时移专用", "").replace("时移", "");
    s.chars()
        .filter(|c| !c.is_ascii() && c.is_alphanumeric())
        .count()
}

/// Order two display candidates: more descriptive first, then shorter, then
/// lexicographic for deterministic tie-breaking.
fn compare_display_names(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (ca, cb) = (display_descriptor_len(a), display_descriptor_len(b));
    if ca != cb {
        return cb.cmp(&ca);
    }
    let (la, lb) = (a.chars().count(), b.chars().count());
    if la != lb {
        return la.cmp(&lb);
    }
    a.cmp(b)
}

fn display_name_better(candidate: &str, current: &str) -> bool {
    compare_display_names(candidate, current) == std::cmp::Ordering::Less
}

/// Canonical identity of a 4K/UHD spelling: folds quality descriptors while
/// keeping the station stem, so `广东4K超高清 窄色域 30`, `广东4K 宽色域AVS2(4k)`
/// and `广东4K 4K` share `广东4k`, while `广东4K` and `广东卫视4K` stay distinct.
fn canonical_4k_key(raw: &str) -> String {
    let mut s = raw.to_lowercase();
    for token in [
        "超高清",
        "超清",
        "高清",
        "窄色域",
        "宽色域",
        "avs2+",
        "avs2",
        "avs+",
        "avs",
        "hdr10",
        "hdr",
        "2160p",
        "2160",
        "60p",
        "50p",
        "25p",
        "30p",
        "25帧",
        "30帧",
        "50帧",
        "60帧",
        "4k",
    ] {
        s = s.replace(token, " ");
    }
    let kept = s
        .split_whitespace()
        .filter(|t| !t.chars().all(|c| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned: String = kept
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '+')
        .collect();
    format!("{}4k", cleaned)
}

/// Conservative aliases used to compare a supplementary playlist with the
/// official library. They fold display-only spelling noise (spacing, harmless
/// parentheses, the operator's `IPTV` prefix, CETV punctuation, trailing
/// quality markers) and 4K descriptor variants, never channel-defining
/// markers: CCTV keys keep their family/episode identity, and `广东4K` /
/// `广东卫视4K` remain separate stations. No edit-distance guessing.
fn supplement_name_aliases(raw: &str) -> Vec<String> {
    let base = crate::iptv_interface::channel_match_key(raw);
    if base.is_empty() {
        return Vec::new();
    }
    // CCTV identity is already normalized by the portal matcher. Do not strip
    // spacing or punctuation from these keys: `+`, `K` and episode markers are
    // part of the channel name (`CCTV5+` must never become `CCTV5`).
    if base.to_ascii_uppercase().starts_with("CCTV") {
        return vec![base];
    }
    let raw_lower = raw.to_lowercase();
    let is_4k = raw_lower.contains("4k") || raw.contains("超高清") || raw_lower.contains("2160");
    if is_4k {
        let mut aliases = Vec::new();
        let key = canonical_4k_key(raw);
        if !key.is_empty() {
            aliases.push(key);
        }
        let compact: String = base
            .chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect();
        if !compact.is_empty() && !aliases.contains(&compact) {
            aliases.push(compact);
        }
        return aliases;
    }
    let stripped_base = strip_quality_markers(&base);
    let mut canonical = stripped_base.clone();
    for marker in ["广播电视台", "电视台"] {
        if let Some((city, rest)) = stripped_base.split_once(marker) {
            if !city.is_empty() && !rest.is_empty() {
                canonical = format!("{}{}", city, rest);
                break;
            }
        }
    }
    if let Some(stripped) = canonical.strip_suffix("频道") {
        if stripped.chars().count() >= 2 {
            canonical = stripped.to_string();
        }
    }
    // The first alias is also the aggregation key for new imports. Removing
    // display whitespace here merges `深圳卫视 4K` with `深圳卫视4K`.
    canonical = canonical
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();

    // Keep the canonical key first: it is the import identity used to aggregate
    // duplicate lines. The remaining entries are comparison-only aliases.
    let mut aliases: Vec<String> = Vec::new();
    let mut push = |value: String| {
        if !value.is_empty() && !aliases.contains(&value) {
            aliases.push(value);
        }
    };
    push(canonical.clone());
    push(stripped_base.clone());
    push(base.clone());
    for value in [canonical, stripped_base, base] {
        let compacted: String = value
            .chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect();
        if compacted.is_empty() {
            continue;
        }
        push(compacted.clone());
        let stripped = strip_quality_markers(&compacted);
        if stripped != compacted {
            push(stripped);
        }
        // The operator appends a redundant station name in parentheses, e.g.
        // `广东卫视时移专用(广东卫视)`. Drop it only when it repeats the
        // prefix, which keeps meaningful qualifiers such as `广东体育（深圳）`.
        for (opening, closing) in [('(', ')'), ('（', '）')] {
            if let Some(before_close) = compacted.strip_suffix(closing) {
                if let Some(at) = before_close.rfind(opening) {
                    let outer = &before_close[..at];
                    let inner = &before_close[at + opening.len_utf8()..];
                    if !outer.is_empty() && !inner.is_empty() && outer.starts_with(inner) {
                        push(outer.to_string());
                    }
                }
            }
        }
        // Community lists brand the operator's IPTV-only channels with an
        // `IPTV` prefix (`IPTV魅力时尚`), while the official row omits it.
        // Never strip it from numbered slots like `IPTV1`/`IPTV2`.
        if let Some(rest) = compacted.strip_prefix("iptv") {
            let rest = rest.trim_start_matches(['-', '_', ' ']);
            if rest.chars().next().is_some_and(|c| !c.is_ascii_digit()) {
                push(rest.to_string());
            }
        }
        // The official portal spells these `CETV4`, community lists `CETV-4`.
        if compacted.starts_with("cetv") {
            let cleaned: String = compacted
                .chars()
                .filter(|c| *c != '-' && *c != '_')
                .collect();
            push(cleaned);
        }
        // `山东教育卫视` is the same station the official EPG names
        // `山东教育`.
        if let Some(stem) = compacted.strip_suffix("卫视") {
            if stem.chars().count() >= 2 {
                push(stem.to_string());
            }
        }
    }
    aliases
}

/// One canonical identity for a channel spelling, shared by official portal
/// captures, scoped imports and alias matching. It picks the shortest alias of
/// [`supplement_name_aliases`], so quality/4K/prefix variants converge on the
/// same key (`广东体育超清` → `广东体育`, `广东4K超高清 窄色域 30` → `广东4k`,
/// `CCTV-14高清` → `CCTV14`) while `CCTV-5` and `CCTV-5+` never collide.
pub(crate) fn canonical_channel_key(raw: &str) -> String {
    let mut aliases = supplement_name_aliases(raw);
    if aliases.is_empty() {
        return crate::iptv_interface::channel_match_key(raw);
    }
    // The first alias is the canonical key built before display-only aliases
    // (IPTV prefix / 卫视 stem / CETV punctuation) are appended.
    aliases.swap_remove(0)
}

/// Cluster supplementary playlist entries by alias overlap (union-find) and
/// return one stable aggregation key per entry. This keeps `魅力时尚` and
/// `IPTV魅力时尚` (or `CETV4` and `CETV-4高清`) in the same aggregate channel
/// even when their first aliases differ, so a re-run merges instead of
/// inserting a duplicate.
fn supplement_cluster_keys(entries: &[ParsedM3uEntry]) -> Vec<Option<String>> {
    let n = entries.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            parent[hi] = lo;
        }
    }
    let mut per_entry: Vec<Vec<String>> = Vec::with_capacity(n);
    let mut owner: HashMap<String, usize> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        // Only the display name drives clustering. The playlist's `tvg-name`
        // is often a generic parent (`睛彩` for 睛彩篮球/睛彩竞技, `CCTV-16`
        // for CCTV-16 4K) and would fold genuinely distinct channels into one.
        let mut aliases = supplement_name_aliases(&entry.name);
        aliases.sort();
        aliases.dedup();
        for alias in &aliases {
            match owner.get(alias) {
                Some(&prev) => union(&mut parent, i, prev),
                None => {
                    owner.insert(alias.clone(), i);
                }
            }
        }
        per_entry.push(aliases);
    }
    let mut root_aliases: HashMap<usize, Vec<String>> = HashMap::new();
    for (i, aliases) in per_entry.iter().enumerate() {
        let root = find(&mut parent, i);
        let bucket = root_aliases.entry(root).or_default();
        for alias in aliases {
            if !bucket.contains(alias) {
                bucket.push(alias.clone());
            }
        }
    }
    let mut key_for_root: HashMap<usize, String> = HashMap::new();
    for (root, mut aliases) in root_aliases {
        aliases.sort_by(|a, b| {
            a.chars()
                .count()
                .cmp(&b.chars().count())
                .then_with(|| a.cmp(b))
        });
        if let Some(best) = aliases.into_iter().next() {
            key_for_root.insert(root, best);
        }
    }
    (0..n)
        .map(|i| {
            let root = find(&mut parent, i);
            key_for_root.get(&root).cloned()
        })
        .collect()
}

fn supplement_row_matches(
    name: &str,
    epg: Option<&str>,
    import_key: Option<&str>,
    incoming: &str,
) -> bool {
    let incoming_aliases = supplement_name_aliases(incoming);
    [Some(name), epg, import_key]
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .flat_map(supplement_name_aliases)
        .any(|alias| incoming_aliases.contains(&alias))
}

/// A row already carrying sources for another account service region must not
/// receive this account's supplement just because a generic local name happens
/// to match. Compare the effective service region, not the lineup's origin;
/// rows with only untagged/global sources remain eligible for legacy merge.
fn supplement_row_region_compatible(sources_json: &str, region: &str) -> bool {
    let Ok(sources) = serde_json::from_str::<Vec<Value>>(sources_json) else {
        return false;
    };
    let regions: HashSet<String> = sources
        .iter()
        .filter_map(|source| {
            let service = source
                .get("service_region")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let origin = source
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let effective = if service.is_empty() { origin } else { service };
            (!effective.is_empty()).then(|| effective.to_ascii_uppercase())
        })
        .collect();
    regions.is_empty() || regions.iter().any(|value| value == region)
}

/// Merge parsed M3U entries into the database + channel manager.
///
/// **Incremental sync (same-name merge, everything else kept)**:
/// 1. Playlist lines sharing one identity (`tvg-id` → `tvg-name` → display
///    name) collapse into a single logical channel with deduplicated sources.
/// 2. Each aggregate channel is **upserted**: an existing channel whose
///    persisted `import_key` matches (legacy rows fall back to matching by
///    stored tvg-id or display name) is updated in place. Sources are
///    **merged**, never replaced wholesale — an imported URL the channel
///    already has is dropped, a missing one is appended, and existing sources
///    are kept (removing a source is an explicit console action); metadata is
///    refreshed and the channel number kept. Unknown identities are appended
///    with fresh numbers (`max(number)+1`).
/// 3. Surplus duplicate copies of the same identity (left behind by the old
///    append-every-time importer) collapse into the updated channel.
/// Channels that do not appear in this playlist are left untouched, so a
/// re-import never loses manual edits or channels from other lists.
/// Who owns an import. Untagged legacy rows mean manual ownership. A scoped
/// import may refresh or remove only sources with the same owner and role;
/// sources supplied by another interface or by the user are never collateral.
#[derive(Debug, Clone, Default)]
pub(crate) struct ImportScope {
    pub role: String,
    pub owner: String,
    pub region: String,
    pub service_region: String,
}

impl ImportScope {
    pub(crate) fn normalized(role: &str, owner: &str, region: &str) -> Self {
        let region = region.trim().to_ascii_uppercase();
        Self {
            role: role.trim().to_ascii_lowercase(),
            owner: owner.trim().to_ascii_lowercase(),
            service_region: region.clone(),
            region,
        }
    }
}

/// Ownership follows the durable interface row, not the editable import label.
pub(crate) fn interface_import_scope(interface_id: i64, region: &str) -> ImportScope {
    ImportScope::normalized("official", &format!("interface:{}", interface_id), region)
}

/// The interface row supplies both the durable owner and its source role. The
/// role is validated again here so a bad caller can never mint `official`.
pub(crate) fn interface_import_scope_for_role(
    interface_id: i64,
    role: &str,
    region: &str,
) -> ImportScope {
    interface_import_scope_for_service(interface_id, role, region, "")
}

/// Like [`interface_import_scope_for_role`], with the account's service region
/// recorded separately from the captured lineup's origin region.
pub(crate) fn interface_import_scope_for_service(
    interface_id: i64,
    role: &str,
    region: &str,
    service_region: &str,
) -> ImportScope {
    let role = if role.eq_ignore_ascii_case("supplement") {
        "supplement"
    } else {
        "official"
    };
    let mut scope = ImportScope::normalized(role, &format!("interface:{}", interface_id), region);
    let service_region = service_region.trim().to_ascii_uppercase();
    if !service_region.is_empty() {
        scope.service_region = service_region;
    }
    scope
}

/// Opt-in scope for a manual region supplement. Plain imports remain untagged;
/// only the interface importer can claim the privileged `official` role.
fn manual_import_scope(
    role: Option<&str>,
    domain: Option<&str>,
    region: Option<&str>,
) -> Result<Option<ImportScope>, String> {
    let role = role.map(str::trim).unwrap_or("");
    let region = region.map(str::trim).unwrap_or("");
    if role.is_empty() && region.is_empty() {
        return Ok(None);
    }
    if !role.is_empty() && !role.eq_ignore_ascii_case("supplement") {
        return Err("Manual imports only accept role 'supplement'".into());
    }
    if region.chars().count() > 64 || region.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Region must be at most 64 non-whitespace characters".into());
    }
    if region.is_empty() {
        return Err("A manual supplement requires a region".into());
    }
    let mut owner = format!("manual:{}", domain.unwrap_or("").trim());
    if owner == "manual:" {
        owner.push_str("default");
    }
    Ok(Some(ImportScope::normalized("supplement", &owner, region)))
}

/// Whether an existing stored source belongs to this import. Old portal rows
/// predate provenance tags: an untagged source on the same non-empty domain is
/// treated as owned by the official importer so the first refresh upgrades it
/// in place instead of duplicating every address.
fn owned_by_scope(v: &Value, scope: &ImportScope, import_domain: &str) -> bool {
    let text = |key: &str| v.get(key).and_then(|x| x.as_str()).unwrap_or("").trim();
    let role = text("role").to_ascii_lowercase();
    let owner = text("owner").to_ascii_lowercase();
    let domain = text("domain").to_ascii_lowercase();
    if role.is_empty() && owner.is_empty() {
        return scope.role == "official" && !import_domain.is_empty() && domain == import_domain;
    }
    if role == scope.role && owner == scope.owner {
        return true;
    }
    // Releases before stable interface ids tagged rows with the current import
    // label. Adopt those rows during refresh/release so upgrading never strands
    // or duplicates an interface's old official sources.
    scope.role == "official"
        && role == "official"
        && !import_domain.is_empty()
        && domain == import_domain
        && owner == format!("interface:{}", domain)
}

fn source_role_rank(v: &Value) -> u8 {
    match v
        .get("role")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "official" => 0,
        "supplement" => 1,
        _ => 2,
    }
}

/// A scoped refresh may collapse an old duplicate only when every stream in
/// that row belongs to the same importer. Untagged user rows and rows carrying
/// another provider's streams must survive even when the channel name matches.
fn surplus_is_owned_by_scope(sources_json: &str, scope: &ImportScope, import_domain: &str) -> bool {
    serde_json::from_str::<Vec<Value>>(sources_json)
        .map(|sources| {
            sources
                .iter()
                .all(|v| owned_by_scope(v, scope, import_domain))
        })
        .unwrap_or(false)
}

/// One `sources[]` element. `domain` is written **only when non-empty**, so a
/// default-domain channel's stored JSON stays byte-identical to a pre-domain
/// engine (no migration churn).
fn source_json(
    id: u32,
    name: String,
    url: &str,
    priority: u32,
    domain: &str,
    meta: Option<&SourceMeta>,
    scope: Option<&ImportScope>,
) -> Value {
    let mut obj = json!({
        "id": id,
        "name": name,
        "url": url,
        "priority": priority,
        "source_type": SourceType::infer(url).as_str(),
    });
    let d = domain.trim().to_ascii_lowercase();
    if !d.is_empty() {
        obj["domain"] = json!(d);
    }
    if let Some(scope) = scope {
        for (key, value) in [
            ("role", &scope.role),
            ("owner", &scope.owner),
            ("region", &scope.region),
            ("service_region", &scope.service_region),
        ] {
            if !value.is_empty() {
                obj[key] = json!(value);
            }
        }
    }
    if let Some(m) = meta {
        m.write_into(&mut obj);
    }
    obj
}

/// Storage form of one `extra` value. The quality probe writes numeric
/// width/height/fps; the runtime map is string-typed, so restore the numeric
/// JSON shape on write-back instead of degrading them to quoted numbers.
fn extra_value_for_storage(key: &str, value: &str) -> Value {
    match key {
        "width" | "height" => value
            .trim()
            .parse::<u64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(value.to_string())),
        "fps" => value
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string())),
        _ => Value::String(value.to_string()),
    }
}

/// Catch-up (回看) + unknown-attribute metadata of one source, carried from the
/// playlist line to the stored `sources[]` JSON and back again.
///
/// It is **source** metadata, not channel metadata: only a unicast (HTTP/RTSP)
/// source can replay an operator's past window, so a channel that mixes a
/// multicast live source with a unicast archive one must advertise catch-up on
/// the latter only.
#[derive(Debug, Clone, Default)]
struct SourceMeta {
    /// `catchup="default" | "append" | "shift"`.
    catchup: Option<String>,
    /// `catchup-source="…"` URL template, `${(b)…}`/`${(e)…}` placeholders kept
    /// verbatim — that syntax belongs to the player, not to this engine.
    catchup_source: Option<String>,
    /// `catchup-days=`.
    catchup_days: Option<u32>,
    /// Explicit catch-up capability declaration (P1-4) and the operator's own
    /// window in days (before the 7-day export floor).
    catchup_supported: Option<bool>,
    catchup_window_days: Option<u32>,
    /// Attributes this engine does not interpret yet, kept so a round-trip
    /// cannot silently drop them.
    extra: std::collections::BTreeMap<String, String>,
}

impl SourceMeta {
    /// Metadata declared on one parsed playlist line.
    fn from_entry(entry: &ParsedM3uEntry) -> Self {
        Self {
            catchup: entry.catchup.clone(),
            catchup_source: entry.catchup_source.clone(),
            catchup_days: entry.catchup_days,
            catchup_supported: entry.catchup_supported,
            catchup_window_days: entry.catchup_window_days,
            extra: entry.extra.clone(),
        }
    }

    /// Metadata already stored for one `sources[]` element.
    fn from_json(v: &Value) -> Self {
        let text = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        Self {
            catchup: text("catchup"),
            catchup_source: text("catchup_source"),
            catchup_days: v
                .get("catchup_days")
                .and_then(|x| x.as_u64())
                .map(|d| d.min(u32::MAX as u64) as u32),
            catchup_supported: v.get("catchup_supported").and_then(|x| x.as_bool()),
            catchup_window_days: v
                .get("catchup_window_days")
                .and_then(|x| x.as_u64())
                .map(|d| d.min(u32::MAX as u64) as u32),
            extra: v
                .get("extra")
                .and_then(|x| x.as_object())
                .map(|o| {
                    o.iter()
                        .filter(|(k, _)| k.as_str() != "fps")
                        .filter_map(|(k, val)| match val {
                            Value::String(s) => Some((k.clone(), s.to_string())),
                            Value::Number(n) => Some((k.clone(), n.to_string())),
                            Value::Bool(b) => Some((k.clone(), b.to_string())),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Playlist metadata wins where it carries a value; what is already stored
    /// is kept otherwise. A re-import must never erase a hand-set template, and
    /// an operator dropping the attribute is not treated as "delete it".
    fn absorb(&mut self, other: &Self) {
        if other.catchup.is_some() {
            self.catchup = other.catchup.clone();
        }
        if other.catchup_source.is_some() {
            self.catchup_source = other.catchup_source.clone();
        }
        if other.catchup_days.is_some() {
            self.catchup_days = other.catchup_days;
        }
        if other.catchup_supported.is_some() {
            self.catchup_supported = other.catchup_supported;
        }
        if other.catchup_window_days.is_some() {
            self.catchup_window_days = other.catchup_window_days;
        }
        for (k, val) in &other.extra {
            self.extra.insert(k.clone(), val.clone());
        }
    }

    /// Does this source declare an operator catch-up template?
    fn has_catchup(&self) -> bool {
        self.catchup_source
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }

    /// Write only the keys that carry a value, so a playlist without metadata
    /// leaves the stored JSON byte-identical to what a pre-catch-up engine wrote.
    fn write_into(&self, obj: &mut Value) {
        let Some(map) = obj.as_object_mut() else {
            return;
        };
        if let Some(c) = self
            .catchup
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            map.insert("catchup".to_string(), json!(c));
        }
        if let Some(cs) = self
            .catchup_source
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            map.insert("catchup_source".to_string(), json!(cs));
        }
        if let Some(d) = self.catchup_days {
            map.insert("catchup_days".to_string(), json!(d));
        }
        if let Some(supported) = self.catchup_supported {
            map.insert("catchup_supported".to_string(), json!(supported));
        }
        if let Some(days) = self.catchup_window_days {
            map.insert("catchup_window_days".to_string(), json!(days));
        }
        if !self.extra.is_empty() {
            let mut extra_map = serde_json::Map::new();
            for (k, v) in &self.extra {
                // Frame rate is not a quality metric; never persist it back.
                if k == "fps" {
                    continue;
                }
                extra_map.insert(k.clone(), extra_value_for_storage(k, v));
            }
            if !extra_map.is_empty() {
                map.insert("extra".to_string(), Value::Object(extra_map));
            }
        }
    }
}

/// Compatibility summary for the legacy channel-level FCC field.
///
/// FCC is carried by each multicast URL (`?fcc=ip:port`), so a channel-wide
/// value is truthful only while every source that declares one agrees. A mixed
/// official/supplement channel with different FCC servers has no shared value;
/// callers must inspect each source URL instead.
fn shared_multicast_fcc_label<'a>(urls: impl IntoIterator<Item = &'a str>) -> String {
    let labels: std::collections::BTreeSet<String> = urls
        .into_iter()
        .filter(|u| {
            let u = u.trim().to_ascii_lowercase();
            u.starts_with("rtp://") || u.starts_with("udp://") || u.starts_with("igmp://")
        })
        .filter_map(super::iptv_interface::fcc_from_url)
        .collect();
    if labels.len() == 1 {
        labels.into_iter().next().unwrap_or_default()
    } else {
        String::new()
    }
}

/// Ownership key for deciding whether the legacy channel-wide FCC write is
/// unambiguous. Untagged historical manual rows and explicitly tagged manual
/// rows are the same owner scope. Different snapshots/roles are not.
fn source_fcc_owner_scope(
    source: &omni_core_logic::channel_manager::ChannelSource,
) -> (String, String, String) {
    let role = source.role.trim().to_ascii_lowercase();
    let owner = source.owner.trim().to_ascii_lowercase();
    let region = source.region.trim().to_ascii_lowercase();
    if role.is_empty() && owner.is_empty() && region.is_empty() {
        ("manual".into(), "manual".into(), String::new())
    } else {
        (role, owner, region)
    }
}

const LOCKABLE_META_FIELDS: [&str; 4] = ["name", "group", "logo", "tvg_id"];

/// Decode the user-protection set. Unknown names and malformed historical
/// values are ignored rather than making a channel impossible to refresh.
fn decode_meta_locks(raw: &str) -> Vec<String> {
    let mut locks: Vec<String> = serde_json::from_str::<Vec<String>>(raw)
        .unwrap_or_default()
        .into_iter()
        .filter(|field| LOCKABLE_META_FIELDS.contains(&field.as_str()))
        .collect();
    locks.sort();
    locks.dedup();
    locks
}

/// Apply a hand-edited quality tail to one source's stored extras. An empty
/// value clears the label (`tag` + `quality`) so the source becomes a probe
/// candidate again; a non-empty value restates `quality` when the tail carries
/// a recognisable class (UHD/HD/SD).
fn apply_label_override(meta: &mut SourceMeta, raw: &str) {
    let tag = raw.trim();
    if tag.is_empty() {
        meta.extra.remove("tag");
        meta.extra.remove("quality");
        return;
    }
    meta.extra.insert("tag".to_string(), tag.to_string());
    let class = match crate::playlist_export::quality_rank_tag(Some(tag)) {
        3 => Some("UHD"),
        2 => Some("HD"),
        1 => Some("SD"),
        _ => None,
    };
    match class {
        Some(c) => {
            meta.extra.insert("quality".to_string(), c.to_string());
        }
        None => {
            meta.extra.remove("quality");
        }
    }
}

fn encode_meta_locks(locks: &[String]) -> String {
    let mut locks = locks.to_vec();
    locks.sort();
    locks.dedup();
    serde_json::to_string(&locks).unwrap_or_else(|_| "[]".to_string())
}

/// Shared with `iptv_interface`: both the manual import and a portal capture
/// converge on this one upsert path.
pub(crate) async fn run_m3u_import(
    state: &Arc<AppState>,
    entries: Vec<ParsedM3uEntry>,
    domain: Option<&str>,
    grouping: bool,
    replace_domain: bool,
    scope: Option<&ImportScope>,
) -> Result<Value, String> {
    // Operator/domain label applied to every source this import adds (M3 #34).
    // Empty = the default domain → byte-identical behaviour to before.
    let import_domain = domain.unwrap_or("").trim().to_ascii_lowercase();
    let scoped_replace = replace_domain && scope.is_some();
    let official_import = scope.map(|s| s.role == "official").unwrap_or(false);
    let supplement_import = scope.map(|s| s.role == "supplement").unwrap_or(false);
    // Both portal captures and supplementary lists carry portal spelling
    // noise (quality suffixes, frame-rate/gamut tokens, lower-case `4k`).
    // Clean the display label once, before grouping/clustering, so every
    // import path lands the same human-readable channel name.
    let entries: Vec<ParsedM3uEntry> = if official_import || supplement_import {
        entries
            .into_iter()
            .map(|mut e| {
                let n = crate::iptv_interface::normalize_display_name(&e.name);
                if !n.is_empty() {
                    e.name = n;
                }
                e
            })
            .collect()
    } else {
        entries
    };
    use sqlx::Acquire; // for `state.db.begin()`
    use std::collections::{HashMap, HashSet};

    // `grouping` is a parameter: the interactive import passes the runtime
    // `import_group_enabled` knob, IPTV interface capture always groups by
    // identity (one portal channel = one logical channel).

    // Group URL lines by channel identity (first-seen order preserved).
    let mut names: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut tvg_ids: Vec<Option<String>> = Vec::new();
    let mut group_names: Vec<Option<String>> = Vec::new();
    let mut logos: Vec<Option<String>> = Vec::new();
    let mut url_sets: Vec<Vec<(String, SourceMeta)>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut line_seq: usize = 0;
    // Equivalent-source entries dropped by identity dedup (T-32), reported back
    // to the caller so the console can tell the user what was collapsed.
    let mut deduped: u32 = 0;

    // Supplementary imports aggregate spellings of the same station by their
    // full alias sets (union-find), not by the first alias of each line. That
    // keeps `魅力时尚` / `IPTV魅力时尚` and `CETV4` / `CETV-4高清` in one
    // aggregate channel, so a repeated capture merges into the existing row
    // instead of minting a duplicate.
    let supplement_keys: Option<Vec<Option<String>>> =
        (grouping && supplement_import).then(|| supplement_cluster_keys(&entries));

    for (entry_pos, entry) in entries.into_iter().enumerate() {
        let url = entry.url.trim().to_string();
        if url.is_empty() {
            continue;
        }
        // Catch-up metadata of this playlist line travels with its URL.
        let meta = SourceMeta::from_entry(&entry);
        let (key, supplement_tvg) = if grouping && supplement_import {
            match supplement_keys
                .as_ref()
                .and_then(|ks| ks.get(entry_pos).cloned().flatten())
            {
                Some(canonical) => (canonical.clone(), Some(canonical)),
                None => (channel_identity(&entry), None),
            }
        } else if grouping {
            (channel_identity(&entry), None)
        } else {
            // Grouping disabled: keep every URL line as its own channel.
            (format!("__line_{}", line_seq), None)
        };
        line_seq += 1;

        let idx = match index.get(&key) {
            Some(&i) => {
                // Portal and supplement variants of one identity share a
                // canonical tvg-id. Prefer the cleaned descriptive spelling
                // (`CCTV-1综合` over bare `CCTV-1`, `CCTV-5+体育` over
                // `CCTV-5+`) instead of letting the shortest raw spelling win.
                if (official_import || supplement_import)
                    && display_name_better(entry.name.trim(), &names[i])
                {
                    names[i] = entry.name.trim().to_string();
                }
                // A merged multicast/unicast pair must keep the base tvg-id
                // (without the `-u` twin marker) for EPG matching, even when
                // the unicast line came first in the playlist.
                if !official_import && !supplement_import {
                    let current_is_twin = tvg_ids[i]
                        .as_deref()
                        .is_some_and(|t| normalize_identity_twin(t) != t.trim());
                    if current_is_twin {
                        if let Some(base) = entry
                            .tvg_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|t| !t.is_empty() && normalize_identity_twin(t) == *t)
                        {
                            tvg_ids[i] = Some(base.to_string());
                        }
                    }
                }
                i
            }
            None => {
                index.insert(key.clone(), names.len());
                names.push(entry.name.clone());
                keys.push(key.clone());
                tvg_ids.push(supplement_tvg.or_else(|| entry.tvg_id.clone()));
                group_names.push(entry.group.clone());
                logos.push(entry.logo.clone());
                url_sets.push(Vec::new());
                names.len() - 1
            }
        };
        // Identity-based dedup (T-32): spellings of the *same* source — `/rtp/`
        // vs `/udp/` vs `/live/`, `rtp://` vs `udp://`, gateway hop vs direct
        // join — collapse to a single entry. The best delivery form is kept
        // (direct join beats a gateway HTTP hop) and, at equal form, the variant
        // carrying more parameters (a future `?fcc=`) survives.
        match url_sets[idx].iter().position(|(u, _)| same_source(u, &url)) {
            Some(pos) => {
                deduped += 1;
                // Never drop a source silently: the two spellings are printed so an
                // operator can spot "same address, different provider" by eye. The
                // identity key has no domain dimension yet (M3 #34/#35), so the
                // engine cannot tell those apart on its own.
                tracing::info!(
                    "source deduped within playlist ({}): {} == {}",
                    entry.name,
                    url,
                    url_sets[idx][pos].0
                );
                if prefer_source(&url, &url_sets[idx][pos].0) {
                    url_sets[idx][pos].0 = url;
                }
                // The dropped spelling denotes the same stream, so its catch-up
                // metadata is kept instead of vanishing with the duplicate.
                url_sets[idx][pos].1.absorb(&meta);
            }
            None => url_sets[idx].push((url, meta)),
        }
    }
    // Snapshot what already exists: (number, name, epg_channel_id, import_key,
    // sources JSON, active_source).
    let rows: Vec<(i64, String, Option<String>, Option<String>, String, i64)> = sqlx::query_as(
        "SELECT COALESCE(number, 0), name, epg_channel_id, import_key,
                COALESCE(sources, '[]'), COALESCE(active_source, 0)
         FROM logical_channels",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("Failed to read existing channels: {}", e))?;
    // Existing sources per number, for source-level merging on matched rows.
    let existing_by_number: HashMap<i64, (String, i64)> = rows
        .iter()
        .map(|(n, _, _, _, src, act)| (*n, (src.clone(), *act)))
        .collect();
    let existing_names: HashMap<i64, String> = rows
        .iter()
        .map(|(n, name, _, _, _, _)| (*n, name.clone()))
        .collect();
    // Replace-sources mode ('IPTV 接口' capture with replace_sources): every
    // channel this playlist matches gets its previous source list dropped and
    // rebuilt from the capture, so expiring unicast ccountinfo URLs, moved
    // multicast addresses and duplicate spellings are refreshed in place instead
    // of piling up. Channels absent from the playlist keep their sources (a
    // capture never deletes channels implicitly - deletion stays an explicit
    // console action).
    let mut emptied: Vec<i64> = Vec::new();
    let existing_by_number: HashMap<i64, (String, i64)> = existing_by_number;
    // Which channels held sources owned by this importer before the update?
    // This is the candidate set for stale cleanup; it cannot be empty merely
    // because none of those old channels happened to appear in the new list.
    let owned_before: HashSet<i64> = if scoped_replace {
        if let Some(scope) = scope {
            rows.iter()
                .filter(|(_, _, _, _, src, _)| {
                    serde_json::from_str::<Vec<Value>>(src)
                        .unwrap_or_default()
                        .iter()
                        .any(|v| owned_by_scope(v, scope, &import_domain))
                })
                .map(|(n, _, _, _, _, _)| *n)
                .collect()
        } else {
            HashSet::new()
        }
    } else {
        HashSet::new()
    };
    let max_existing = rows.iter().map(|(n, _, _, _, _, _)| *n).max().unwrap_or(0);
    let mut next_new: i64 = max_existing + 1;

    // Plan per aggregate channel: (primary number, url-set index, is_new).
    // A matching row is reused in place (its number is kept); surplus duplicate
    // copies of the same identity collapse into it. Rows already claimed by
    // another identity are left untouched.
    let mut claimed: HashSet<i64> = HashSet::new();
    let mut todo: Vec<(i64, usize, bool)> = Vec::new();
    let mut surplus: Vec<i64> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        let mut candidates: Vec<i64> = rows
            .iter()
            .filter(|(_, name, epg, import_key, sources, _)| {
                if supplement_import || official_import {
                    let region = scope.map(|s| s.service_region.as_str()).unwrap_or("");
                    let compatible = supplement_row_region_compatible(sources, region);
                    if supplement_import {
                        return supplement_row_matches(
                            name,
                            epg.as_deref(),
                            import_key.as_deref(),
                            key,
                        ) && compatible;
                    }
                    // Official captures reuse the exact import key when it is
                    // stable (e.g. an explicitly configured tvg-id), and also
                    // collapse older spelling variants of the same station that
                    // a previous capture imported as separate rows.
                    let exact = import_key.as_deref() == Some(key.as_str())
                        || epg.as_deref().map(|e| e.trim().to_lowercase())
                            == Some(key.to_lowercase())
                        || name.trim().to_lowercase() == key.to_lowercase();
                    return exact
                        || (compatible
                            && supplement_row_matches(
                                name,
                                epg.as_deref(),
                                import_key.as_deref(),
                                key,
                            ));
                }
                // Import key is the strongest signal, but a channel captured by
                // the IPTV-interface flow keyed on its EPG id must still find the
                // row a manual M3U import created (and vice versa): the same
                // channel must converge instead of being inserted a second time.
                // Rows created before twin merging carry the `-u` unicast id as
                // their key/epg; normalise it so a re-import collapses the old
                // split pair into one channel instead of leaving a duplicate.
                let key_lower = key.to_lowercase();
                import_key
                    .as_deref()
                    .map(|k| {
                        k.trim().to_lowercase() == key_lower
                            || normalize_identity_twin(k).to_lowercase() == key_lower
                    })
                    .unwrap_or(false)
                    || epg
                        .as_deref()
                        .map(|e| normalize_identity_twin(e).to_lowercase() == key_lower)
                        .unwrap_or(false)
                    || name.trim().to_lowercase() == key_lower
            })
            .map(|(n, _, _, _, _, _)| *n)
            .collect();
        candidates.sort_unstable();
        if supplement_import && candidates.len() > 1 {
            let numbers = candidates
                .iter()
                .map(|number| format!("#{}", number))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Ambiguous supplement channel '{}': matches existing channels {}; resolve the ambiguity before importing",
                names[i], numbers
            ));
        }

        let mut primary: Option<i64> = None;
        for n in candidates {
            if claimed.insert(n) {
                match primary {
                    None => primary = Some(n),
                    Some(_) => surplus.push(n), // duplicate copy, unclaimed elsewhere
                }
            }
            // Already claimed by another identity -> leave it alone.
        }
        match primary {
            Some(number) => todo.push((number, i, false)),
            None => {
                todo.push((next_new, i, true));
                next_new += 1;
            }
        }
    }
    surplus.sort_unstable();
    surplus.dedup();
    if scope.is_some() {
        surplus.retain(|number| {
            scoped_replace
                && existing_by_number.get(number).is_some_and(|(sources, _)| {
                    surplus_is_owned_by_scope(sources, scope.unwrap(), &import_domain)
                })
        });
    }
    let removed_count = surplus.len();

    let total_urls: usize = url_sets.iter().map(|u| u.len()).sum();
    let multi_source: u32 = url_sets.iter().filter(|u| u.len() > 1).count() as u32;

    // Apply the plan in one transaction (one commit instead of N).
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| format!("Failed to begin import transaction: {}", e))?;

    for &(number, i, is_new) in &todo {
        let display = names[i].trim().to_string();
        let name = if display.is_empty() {
            format!("Channel {}", number)
        } else {
            display
        };
        let channel_id = format!("ch_{}", number);

        // Source list for this aggregate channel: brand-new channels take every
        // URL of the playlist line; **matched channels merge instead of
        // replacing** — an imported URL the channel already has (exact string)
        // is dropped, a URL it lacks is appended, and existing sources are
        // never removed by an import (deleting a source is an explicit console
        // action). The stored active source index is preserved when it stays
        // in range.
        let urls = &url_sets[i];
        let (sources_json, active_source): (String, i64) = if is_new {
            let source_objs: Vec<Value> = urls
                .iter()
                .enumerate()
                .map(|(j, (u, meta))| {
                    source_json(
                        j as u32 + 1,
                        format!("源 {}", j + 1),
                        u,
                        j as u32 + 1,
                        &import_domain,
                        Some(meta),
                        scope,
                    )
                })
                .collect();
            (
                serde_json::to_string(&source_objs).unwrap_or_else(|_| "[]".to_string()),
                0,
            )
        } else {
            let (old_json, old_active) = if scoped_replace {
                // Replace mode: rebuild this channel's sources from the capture
                // alone (the old list is dropped), and remember the number so an
                // all-empty channel is not pruned on the way out - it is listed
                // by this very playlist.
                emptied.push(number);
                existing_by_number
                    .get(&number)
                    .cloned()
                    .unwrap_or_else(|| ("[]".to_string(), 0i64))
            } else if replace_domain && scope.is_none() {
                emptied.push(number);
                ("[]".to_string(), 0i64)
            } else {
                existing_by_number
                    .get(&number)
                    .cloned()
                    .unwrap_or_else(|| ("[]".to_string(), 0i64))
            };
            let mut merged: Vec<Value> = serde_json::from_str(&old_json).unwrap_or_default();
            // Backfill the explicit source family for legacy rows on any rewrite.
            for v in merged.iter_mut() {
                if v.get("source_type").is_none() {
                    if let Some(u) = v.get("url").and_then(|x| x.as_str()) {
                        v["source_type"] = json!(SourceType::infer(u).as_str());
                    }
                }
            }
            let before_merge = merged.clone();
            let old_active_id = before_merge
                .get(old_active.max(0) as usize)
                .and_then(|v| v.get("id"))
                .and_then(|x| x.as_u64())
                .map(|x| x as u32);
            if scoped_replace {
                if let Some(scope) = scope {
                    merged.retain(|v| !owned_by_scope(v, scope, &import_domain));
                }
            }
            let mut next_id: u32 = merged
                .iter()
                .filter_map(|v| v.get("id").and_then(|x| x.as_u64()))
                .max()
                .map(|m| m as u32)
                .unwrap_or(0)
                + 1;
            for (u, meta) in urls {
                // Same identity-based dedup as within the playlist: an existing
                // source that denotes the same stream (any spelling) is not
                // appended again; instead the better spelling replaces it.
                // Domain-aware (M3 #34): the same address from a *different*
                // operator is a different source → appended, not dropped.
                let existing = merged.iter().position(|v| {
                    let owned = scope
                        .map(|s| owned_by_scope(v, s, &import_domain))
                        .unwrap_or(true);
                    owned
                        && v.get("url")
                            .and_then(|x| x.as_str())
                            .map(|old| {
                                same_source_in(
                                    old,
                                    v.get("domain").and_then(|d| d.as_str()).unwrap_or(""),
                                    u,
                                    &import_domain,
                                )
                            })
                            .unwrap_or(false)
                });
                match existing {
                    Some(pos) => {
                        deduped += 1;
                        let old = merged[pos]
                            .get("url")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let old_domain = merged[pos]
                            .get("domain")
                            .and_then(|d| d.as_str())
                            .unwrap_or("")
                            .to_string();
                        // Same visibility rule as above: this is the branch where a
                        // *second provider's* URL for an already-known address is
                        // dropped, so both spellings go to the log.
                        tracing::info!(
                            "source deduped against existing channel (number {}): {} == {}",
                            number,
                            u,
                            old
                        );
                        if prefer_source_in(u, &import_domain, &old, &old_domain) {
                            if let Some(obj) = merged[pos].as_object_mut() {
                                obj.insert("url".to_string(), json!(u));
                            }
                        }
                        // Refresh the stored catch-up metadata from the playlist
                        // (only keys the line actually carries — an operator
                        // dropping the attribute never erases what is stored).
                        let mut stored = SourceMeta::from_json(&merged[pos]);
                        stored.absorb(meta);
                        stored.write_into(&mut merged[pos]);
                    }
                    None => {
                        merged.push(source_json(
                            next_id,
                            format!("源 {}", next_id),
                            u,
                            next_id,
                            &import_domain,
                            Some(meta),
                            scope,
                        ));
                        next_id += 1;
                    }
                }
            }
            let active = if scope.is_some() {
                // Portal captures lead; regional supplements and manual sources
                // remain available but never take over an official stream.
                merged.sort_by_key(|v| source_role_rank(v));
                let surviving_id = old_active_id.and_then(|id| {
                    merged
                        .iter()
                        .position(|v| v.get("id").and_then(|x| x.as_u64()) == Some(id as u64))
                });
                if official_import {
                    0i64
                } else if let Some(idx) = merged.iter().position(|v| source_role_rank(v) == 0) {
                    idx as i64
                } else if let Some(idx) = surviving_id {
                    idx as i64
                } else {
                    0
                }
            } else if (old_active as usize) < merged.len() {
                old_active
            } else {
                0
            };
            // Status is keyed by source position. Preserve the observation for
            // every surviving source when an ownership-scoped import removes,
            // appends or reorders entries. Never copy one role's health onto
            // another role that happens to occupy the same index afterwards.
            if scope.is_some() {
                let old_ids: Vec<u32> = before_merge
                    .iter()
                    .filter_map(|v| v.get("id").and_then(|x| x.as_u64()).map(|x| x as u32))
                    .collect();
                let new_positions: HashMap<u32, i64> = merged
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, v)| {
                        v.get("id")
                            .and_then(|x| x.as_u64())
                            .map(|id| (id as u32, idx as i64))
                    })
                    .collect();
                let statuses: Vec<(i64, i64, Option<String>, i64, Option<String>, Option<i64>)> =
                    sqlx::query_as("SELECT source_index, ok, err, at_ms, data_state, data_at_ms FROM channel_source_status WHERE channel_id = ?")
                        .bind(number)
                        .fetch_all(&mut *tx)
                        .await
                        .unwrap_or_default();
                if !statuses.is_empty() {
                    sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                        .bind(number)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| format!("Failed to remap source status: {}", e))?;
                    for (old_idx, ok, err, at_ms, data_state, data_at_ms) in statuses {
                        let Some(new_idx) = old_ids
                            .get(old_idx.max(0) as usize)
                            .and_then(|id| new_positions.get(id))
                        else {
                            continue;
                        };
                        sqlx::query("INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)")
                            .bind(number)
                            .bind(*new_idx)
                            .bind(ok)
                            .bind(err)
                            .bind(at_ms)
                            .bind(data_state)
                            .bind(data_at_ms)
                            .execute(&mut *tx)
                            .await
                            .map_err(|e| format!("Failed to restore source status: {}", e))?;
                    }
                }
            }
            (
                serde_json::to_string(&merged).unwrap_or_else(|_| "[]".to_string()),
                active,
            )
        };

        let epg = tvg_ids[i].clone();
        let group = group_names[i].clone();
        let logo = logos[i].clone();
        let key = keys[i].clone();
        // The source URLs are authoritative for FCC. Keep the legacy channel
        // column only as a summary shared by every declaring multicast source;
        // never resurrect a previous value after its URL was refreshed away.
        let merged_values: Vec<Value> = serde_json::from_str(&sources_json).unwrap_or_default();
        let fcc = shared_multicast_fcc_label(
            merged_values
                .iter()
                .filter_map(|s| s.get("url").and_then(|v| v.as_str())),
        );

        if is_new {
            sqlx::query(
                r#"INSERT INTO logical_channels
                   (channel_id, name, number, epg_channel_id, sources, active_source, group_name, logo, import_key, fcc_server)
                   VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?)"#,
            )
            .bind(&channel_id)
            .bind(&name)
            .bind(number)
            .bind(epg)
            .bind(&sources_json)
            .bind(group)
            .bind(logo)
            .bind(Some(key))
            .bind(&fcc)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Insert failed for '{}': {}", name, e))?;
        } else if supplement_import {
            // A supplement fills gaps but never renames the operator channel,
            // replaces its icon/EPG identity, or steals its default source.
            // Explicit locks protect even an intentionally empty field from
            // being filled by a later regional supplement.
            let lock_raw: String = sqlx::query_scalar(
                "SELECT COALESCE(meta_locks, '[]') FROM logical_channels WHERE number = ?",
            )
            .bind(number)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| format!("Failed to read metadata locks for '{}': {}", name, e))?
            .unwrap_or_else(|| "[]".to_string());
            let locks = decode_meta_locks(&lock_raw);
            let lock_name = locks.iter().any(|field| field == "name");
            let lock_group = locks.iter().any(|field| field == "group");
            let lock_logo = locks.iter().any(|field| field == "logo");
            let lock_epg = locks.iter().any(|field| field == "tvg_id");
            let normalized_existing = existing_names
                .get(&number)
                .map(|n| crate::iptv_interface::normalize_display_name(n))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| name.clone());
            sqlx::query(
                r#"UPDATE logical_channels SET
                   name = CASE WHEN ? THEN name WHEN name IS NOT NULL AND trim(name) != '' THEN ? ELSE ? END,
                   epg_channel_id = CASE WHEN ? OR (epg_channel_id IS NOT NULL AND trim(epg_channel_id) != '') THEN epg_channel_id ELSE ? END,
                   sources = ?, active_source = ?,
                   group_name = CASE WHEN ? OR (group_name IS NOT NULL AND trim(group_name) != '') THEN group_name ELSE ? END,
                   logo = CASE WHEN ? OR (logo IS NOT NULL AND trim(logo) != '') THEN logo ELSE ? END,
                   import_key = CASE WHEN import_key IS NULL OR trim(import_key) = '' THEN ? ELSE import_key END,
                   fcc_server = ?
                   WHERE number = ?"#,
            )
            .bind(lock_name)
            .bind(&normalized_existing)
            .bind(&name)
            .bind(lock_epg)
            .bind(epg)
            .bind(&sources_json)
            .bind(active_source)
            .bind(lock_group)
            .bind(group)
            .bind(lock_logo)
            .bind(logo)
            .bind(Some(key))
            .bind(&fcc)
            .bind(number)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Supplement update failed for '{}': {}", name, e))?;
        } else {
            let lock_raw: String = sqlx::query_scalar(
                "SELECT COALESCE(meta_locks, '[]') FROM logical_channels WHERE number = ?",
            )
            .bind(number)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| format!("Failed to read metadata locks for '{}': {}", name, e))?
            .unwrap_or_else(|| "[]".to_string());
            let locks = decode_meta_locks(&lock_raw);
            let lock_name = locks.iter().any(|field| field == "name");
            let lock_group = locks.iter().any(|field| field == "group");
            let lock_logo = locks.iter().any(|field| field == "logo");
            let lock_epg = locks.iter().any(|field| field == "tvg_id");
            sqlx::query(
                r#"UPDATE logical_channels SET
                   name = CASE WHEN ? THEN name ELSE ? END,
                   epg_channel_id = CASE WHEN ? THEN epg_channel_id ELSE ? END,
                   sources = ?, active_source = ?,
                   group_name = CASE WHEN ? THEN group_name ELSE ? END,
                   logo = CASE WHEN ? THEN logo ELSE ? END,
                   import_key = ?,
                   fcc_server = ?
                   WHERE number = ?"#,
            )
            .bind(lock_name)
            .bind(&name)
            .bind(lock_epg)
            .bind(epg)
            .bind(&sources_json)
            .bind(active_source)
            .bind(lock_group)
            .bind(group)
            .bind(lock_logo)
            .bind(logo)
            .bind(Some(key))
            .bind(&fcc)
            .bind(number)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Update failed for '{}': {}", name, e))?;
        }
    }

    for &number in &surplus {
        sqlx::query("DELETE FROM logical_channels WHERE number = ?")
            .bind(number)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Dedupe remove failed for channel {}: {}", number, e))?;
        let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
            .bind(number)
            .execute(&mut *tx)
            .await;
    }

    // Replace mode: drop channels whose sources were all owned by this domain
    // and that the current capture no longer lists (removed/renamed channels).
    let mut stale_removed: Vec<i64> = Vec::new();
    if replace_domain && !emptied.is_empty() {
        let live: HashSet<i64> = todo.iter().map(|(n, _, _)| *n).collect();
        for &number in &emptied {
            if live.contains(&number) {
                continue;
            }
            sqlx::query("DELETE FROM logical_channels WHERE number = ?")
                .bind(number)
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("Replace remove failed for channel {}: {}", number, e))?;
            let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                .bind(number)
                .execute(&mut *tx)
                .await;
            stale_removed.push(number);
        }
    }
    // A full snapshot is authoritative only for sources it owns. Channels
    // absent from the new snapshot lose those owned sources; a channel with
    // surviving user/supplement sources stays, and only an otherwise empty
    // channel is deleted. This is also what makes stale removal reachable for
    // channels that disappeared from the playlist entirely.
    if scoped_replace {
        if let Some(scope) = scope {
            let live: HashSet<i64> = todo.iter().map(|(n, _, _)| *n).collect();
            let mut stale_owned: Vec<i64> = owned_before.difference(&live).copied().collect();
            stale_owned.sort_unstable();
            for number in stale_owned {
                let Some((src, old_active)) = existing_by_number.get(&number) else {
                    continue;
                };
                let before: Vec<Value> = serde_json::from_str(src).unwrap_or_default();
                if before.is_empty() {
                    continue;
                }
                let mut kept: Vec<Value> = before
                    .iter()
                    .filter(|v| !owned_by_scope(v, scope, &import_domain))
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    sqlx::query("DELETE FROM logical_channels WHERE number = ?")
                        .bind(number)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| {
                            format!("Scoped stale remove failed for channel {}: {}", number, e)
                        })?;
                    let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                        .bind(number)
                        .execute(&mut *tx)
                        .await;
                    stale_removed.push(number);
                    continue;
                }
                let old_active_id = before
                    .get(*old_active as usize)
                    .and_then(|v| v.get("id"))
                    .and_then(|x| x.as_u64())
                    .map(|x| x as u32);
                let active = old_active_id
                    .and_then(|id| {
                        kept.iter()
                            .position(|v| v.get("id").and_then(|x| x.as_u64()) == Some(id as u64))
                    })
                    .unwrap_or(0) as i64;
                let old_ids: Vec<u32> = before
                    .iter()
                    .filter_map(|v| v.get("id").and_then(|x| x.as_u64()).map(|x| x as u32))
                    .collect();
                let new_pos: HashMap<u32, i64> = kept
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, v)| {
                        v.get("id")
                            .and_then(|x| x.as_u64())
                            .map(|id| (id as u32, idx as i64))
                    })
                    .collect();
                let statuses: Vec<(i64, i64, Option<String>, i64, Option<String>, Option<i64>)> =
                    sqlx::query_as("SELECT source_index, ok, err, at_ms, data_state, data_at_ms FROM channel_source_status WHERE channel_id = ?")
                        .bind(number).fetch_all(&mut *tx).await.unwrap_or_default();
                sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                    .bind(number)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("Failed to remap pruned sources: {}", e))?;
                for (old_idx, ok, err, at_ms, data_state, data_at_ms) in statuses {
                    let Some(new_idx) = old_ids
                        .get(old_idx.max(0) as usize)
                        .and_then(|id| new_pos.get(id))
                    else {
                        continue;
                    };
                    sqlx::query("INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)")
                        .bind(number).bind(*new_idx).bind(ok).bind(err).bind(at_ms).bind(data_state).bind(data_at_ms)
                        .execute(&mut *tx).await.map_err(|e| format!("Failed to restore pruned source status: {}", e))?;
                }
                sqlx::query(
                    "UPDATE logical_channels SET sources = ?, active_source = ? WHERE number = ?",
                )
                .bind(serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_string()))
                .bind(active)
                .bind(number)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    format!(
                        "Failed to prune stale sources for channel {}: {}",
                        number, e
                    )
                })?;
            }
        }
    }
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit import: {}", e))?;

    // Memory mirrors the DB again (also drops any stale duplicate entries).
    state.reload_channels().await;
    state.refresh_policy().await;
    crate::diag_push::poke(); // channel set changed → push diag promptly

    // Async logo backfill after import (never blocks the import response);
    // no-op unless EPG/logos are enabled in local mode.
    crate::logo_download::backfill_after_import(state.clone());
    // Cascade-clean collapsed duplicate copies (aliases/registry/logo files).
    crate::epg_cleanup::purge_channels(&state, &surplus).await;
    if !stale_removed.is_empty() {
        crate::epg_cleanup::purge_channels(&state, &stale_removed).await;
    }

    let added = todo.iter().filter(|(_, _, n)| *n).count();
    // Receipt numbers for catch-up: how many channels now advertise an operator
    // replay window, and how many unknown attributes were kept for a later
    // version instead of being dropped on the floor. Same rule as the export and
    // the console badge: a **unicast** source with a template (declared, or
    // synthesized when `[timeshift] catchup_fallback` is on) — a multicast-only
    // channel never counts.
    let catchup_cfg = crate::playlist_export::CatchupCfg::from_settings(&state.settings.timeshift);
    let catchup_channels = state
        .channel_manager
        .read()
        .await
        .get_channels()
        .await
        .iter()
        .filter(|c| {
            c.sources.iter().any(|s| {
                crate::playlist_export::source_exports_catchup_typed(
                    &s.url,
                    s.source_type,
                    s.catchup_source.as_deref(),
                    s.catchup_supported,
                    &catchup_cfg,
                )
            })
        })
        .count();
    let extra_attributes: usize = url_sets.iter().flatten().map(|(_, m)| m.extra.len()).sum();
    Ok(json!({
        "imported": added,
        "channels_imported": added,
        "updated": todo.len() - added,
        "duplicates_removed": removed_count,
        "deduped_sources": deduped,
        "total_urls": total_urls,
        "multi_source_channels": multi_source,
        "catchup_channels": catchup_channels,
        "extra_attributes": extra_attributes,
        "replaced_domain": if replace_domain { import_domain.clone() } else { String::new() },
        "stale_channels_removed": stale_removed.len(),
        "errors": [],
    }))
}

/// Withdraw only the official streams owned by one interface snapshot. Shared
/// channels keep foreign/manual/supplement sources and surviving health rows;
/// channels left with no sources are removed inside the same import transaction.
pub(crate) async fn release_interface_sources(
    state: &Arc<AppState>,
    interface_id: i64,
    domain: &str,
) -> Result<Value, String> {
    release_interface_sources_for_role(state, interface_id, "official", domain).await
}

/// Release only the sources owned by one interface in its current role. Used
/// when a supplementary playlist is deleted/repointed or an interface changes
/// role: an official snapshot and a supplement snapshot must not erase each
/// other even when both were imported through the same interface id.
pub(crate) async fn release_interface_sources_for_role(
    state: &Arc<AppState>,
    interface_id: i64,
    role: &str,
    domain: &str,
) -> Result<Value, String> {
    let scope = interface_import_scope_for_role(interface_id, role, "");
    run_m3u_import(state, Vec::new(), Some(domain), true, true, Some(&scope)).await
}

/// POST /api/channels/dedupe-sources - collapse equivalent spellings of the
/// same source across every channel (T-32 maintenance action, manual trigger).
///
/// Two entries are equivalent when [`omni_core_network::source_identity`]
/// agrees — same multicast address with the same explicit interface, or the
/// same normalised unicast URL. That covers the operator-list case
/// `/rtp/<ip>:<port>` vs `/udp/<ip>:<port>` (same gateway) and `rtp://` vs
/// `udp://`. The best delivery form survives (direct join beats a gateway HTTP
/// hop; at equal form the variant with more parameters wins) and each channel's
/// `active_source` is remapped **by identity**, so a viewer keeps watching the
/// same stream.
///
/// `?dry_run=1` reports the plan without writing. Before any write, a JSON
/// backup of the affected rows is written next to the database file (skipped
/// for in-memory databases); the response always carries the full per-channel
/// before/after report.
pub async fn dedupe_channel_sources(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    use sqlx::Acquire;

    let dry_run = matches!(
        params.get("dry_run").map(|v| v.trim()),
        Some("1") | Some("true") | Some("yes")
    );

    let rows: Vec<(i64, String, String, i64)> = match sqlx::query_as(
        "SELECT COALESCE(number, 0), name, COALESCE(sources, '[]'), COALESCE(active_source, 0)
         FROM logical_channels",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("Failed to read channels: {}", e))
                .into_response()
        }
    };

    let scanned = rows.len();
    let mut changes: Vec<Value> = Vec::new();
    let mut affected: Vec<(i64, String, String, i64)> = Vec::new();
    let mut plan: Vec<(i64, String, i64)> = Vec::new();
    let (mut before_total, mut after_total) = (0usize, 0usize);
    let mut active_remapped: u32 = 0;

    for (number, name, sources_json, active_source) in &rows {
        let old: Vec<Value> = serde_json::from_str(sources_json).unwrap_or_default();
        if old.is_empty() {
            continue;
        }
        before_total += old.len();

        let mut kept: Vec<Value> = Vec::with_capacity(old.len());
        // old index -> index in `kept` (`usize::MAX` = entry was invalid/dropped)
        let mut index_map: Vec<usize> = Vec::with_capacity(old.len());
        let mut dropped: Vec<String> = Vec::new();

        for value in &old {
            let url = value
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                index_map.push(usize::MAX);
                continue;
            }
            // Domain-aware (M3 #34): only spellings of the *same* operator's
            // source are collapsed; two operators' identical address stays two.
            let url_domain = value
                .get("domain")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let same = kept.iter().position(|k| {
                same_source_in(
                    k.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                    k.get("domain").and_then(|v| v.as_str()).unwrap_or(""),
                    &url,
                    &url_domain,
                )
            });
            match same {
                Some(pos) => {
                    index_map.push(pos);
                    let current = kept[pos]
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let current_domain = kept[pos]
                        .get("domain")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if prefer_source_in(&url, &url_domain, &current, &current_domain) {
                        if let Some(obj) = kept[pos].as_object_mut() {
                            obj.insert("url".to_string(), json!(url));
                        }
                    }
                    dropped.push(url);
                }
                None => {
                    index_map.push(kept.len());
                    kept.push(value.clone());
                }
            }
        }
        after_total += kept.len();

        // Remap the active index by identity, never by position.
        let old_active = (*active_source).max(0) as usize;
        let new_active = index_map
            .get(old_active)
            .copied()
            .filter(|v| *v != usize::MAX && *v < kept.len())
            .unwrap_or(0);

        if kept.len() == old.len() && (new_active as i64) == *active_source {
            continue; // nothing equivalent to collapse in this channel
        }
        if (new_active as i64) != *active_source {
            active_remapped += 1;
        }

        changes.push(json!({
            "number": number,
            "name": name,
            "sources_before": old.len(),
            "sources_after": kept.len(),
            "dropped": dropped,
            "kept": kept
                .iter()
                .filter_map(|v| v.get("url").and_then(|x| x.as_str()))
                .collect::<Vec<_>>(),
            "active_source": new_active,
        }));
        affected.push((*number, name.clone(), sources_json.clone(), *active_source));
        plan.push((
            *number,
            serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_string()),
            new_active as i64,
        ));
    }

    let removed = before_total.saturating_sub(after_total);

    if dry_run || plan.is_empty() {
        return ApiResponse::success(json!({
            "dry_run": true,
            "channels_scanned": scanned,
            "channels_changed": changes.len(),
            "channels_applied": 0,
            "sources_before": before_total,
            "sources_after": after_total,
            "removed": removed,
            "active_remapped": active_remapped,
            "backup": Value::Null,
            "changes": changes,
        }))
        .into_response();
    }

    // Back up the rows we are about to rewrite before touching anything.
    let backup = write_source_backup(&state, &affected).await;

    let mut applied = 0usize;
    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("Failed to begin dedupe: {}", e))
                .into_response()
        }
    };
    for (number, sources_json, active) in &plan {
        if let Err(e) = sqlx::query(
            "UPDATE logical_channels SET sources = ?, active_source = ? WHERE number = ?",
        )
        .bind(sources_json)
        .bind(active)
        .bind(number)
        .execute(&mut *tx)
        .await
        {
            return ApiResponse::<Value>::error(format!(
                "Dedupe update failed for {}: {}",
                number, e
            ))
            .into_response();
        }
        applied += 1;
    }
    if let Err(e) = tx.commit().await {
        return ApiResponse::<Value>::error(format!("Failed to commit dedupe: {}", e))
            .into_response();
    }

    // Memory mirrors the DB again (source lists + policy table).
    state.reload_channels().await;
    state.refresh_policy().await;
    crate::diag_push::poke();

    tracing::info!(
        "dedupe-sources: {} channel(s) rewritten, {} equivalent source(s) removed, {} active index(es) remapped (backup {:?})",
        applied,
        removed,
        active_remapped,
        backup
    );

    ApiResponse::success(json!({
        "dry_run": false,
        "channels_scanned": scanned,
        "channels_changed": changes.len(),
        "channels_applied": applied,
        "sources_before": before_total,
        "sources_after": after_total,
        "removed": removed,
        "active_remapped": active_remapped,
        "backup": backup,
        "changes": changes,
    }))
    .into_response()
}

/// Known auto-group labels (old + new). A channel whose current group is one
/// of these is safe to re-derive from its name; custom manual groups are kept.
fn is_auto_group_label(group: &str) -> bool {
    matches!(
        group.trim(),
        "" | "央视"
            | "央视网台"
            | "卫视"
            | "4K频道"
            | "付费频道"
            | "少儿频道"
            | "少儿"
            | "教育频道"
            | "体育频道"
            | "地方台"
            | "地方频道"
            | "广东本地"
            | "广州频道"
            | "深圳频道"
    )
}

/// POST /api/channels/normalize?apply=1 — one-shot maintenance pass that
/// (1) collapses duplicate channels that share a normalized alias family
/// (IPTV prefix / CETV punctuation / 超清 variants / 4K descriptor variants;
/// `广东4K` and `广东卫视4K` stay distinct) into one row with merged sources,
/// and (2) re-derives auto groups with the current nine-group rules while
/// respecting `meta_locks` group locks and custom manual groups.
/// Default is a dry run; pass `apply=1` to write. Duplicate rows' playback key
/// rows are dropped so a future channel reusing the number cannot inherit a
/// stale key.
pub async fn normalize_channels(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    use sqlx::Acquire;
    use std::collections::{HashMap, HashSet};

    let apply = matches!(
        params.get("apply").map(|v| v.trim()),
        Some("1") | Some("true") | Some("yes")
    );

    let rows: Vec<(
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        i64,
        String,
    )> = match sqlx::query_as(
        "SELECT COALESCE(number, 0), name, group_name, epg_channel_id, import_key,
                    COALESCE(sources, '[]'), COALESCE(active_source, 0), COALESCE(meta_locks, '[]')
             FROM logical_channels ORDER BY number",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("Failed to read channels: {}", e))
                .into_response()
        }
    };
    let n = rows.len();

    // Alias family per row (name + epg id + import key).
    let mut aliases_per_row: Vec<Vec<String>> = Vec::with_capacity(n);
    for (_, name, _, epg, ik, _, _, _) in &rows {
        let mut set: Vec<String> = Vec::new();
        for raw in [Some(name.as_str()), epg.as_deref(), ik.as_deref()]
            .into_iter()
            .flatten()
        {
            if raw.trim().is_empty() {
                continue;
            }
            for alias in supplement_name_aliases(raw) {
                if !set.contains(&alias) {
                    set.push(alias);
                }
            }
        }
        set.sort();
        set.dedup();
        aliases_per_row.push(set);
    }

    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            parent[hi] = lo;
        }
    }
    let mut owner: HashMap<String, usize> = HashMap::new();
    for (i, aliases) in aliases_per_row.iter().enumerate() {
        for alias in aliases {
            match owner.get(alias) {
                Some(&prev) => union(&mut parent, i, prev),
                None => {
                    owner.insert(alias.clone(), i);
                }
            }
        }
    }
    let mut clusters: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let root = find(&mut parent, i);
        clusters.entry(root).or_default().push(i);
    }

    let official_count = |sources_json: &str| -> usize {
        serde_json::from_str::<Vec<Value>>(sources_json)
            .unwrap_or_default()
            .iter()
            .filter(|v| v.get("role").and_then(Value::as_str) == Some("official"))
            .count()
    };
    // Merge plan: (survivor row index, duplicate row indices).
    let mut merge_plan: Vec<(usize, Vec<usize>)> = Vec::new();
    for mut members in clusters.into_values() {
        if members.len() <= 1 {
            continue;
        }
        // Survivor: official source present first, then shorter display name,
        // then lower channel number (stable across repeated runs).
        members.sort_by(|&a, &b| {
            let oa = official_count(&rows[a].5) > 0;
            let ob = official_count(&rows[b].5) > 0;
            ob.cmp(&oa)
                .then_with(|| compare_display_names(&rows[a].1, &rows[b].1))
                .then_with(|| rows[a].0.cmp(&rows[b].0))
        });
        let survivor = members[0];
        let dups = members[1..].to_vec();
        merge_plan.push((survivor, dups));
    }
    let mut merged_away: HashSet<i64> = HashSet::new();
    for (_, dups) in &merge_plan {
        for &d in dups {
            merged_away.insert(rows[d].0);
        }
    }

    // Per-row group decision (after merge, survivor keeps its name).
    let mut group_updates: Vec<(i64, String, String)> = Vec::new(); // number, old, new
    for (i, (number, name, group, _, _, _, _, locks_json)) in rows.iter().enumerate() {
        if merged_away.contains(number) {
            continue;
        }
        let old = group.clone().unwrap_or_default();
        if !is_auto_group_label(&old) {
            continue;
        }
        let locks: Vec<String> = serde_json::from_str(locks_json).unwrap_or_default();
        if locks.iter().any(|l| l == "group") {
            continue;
        }
        let new_group = crate::iptv_interface::auto_group(name);
        if new_group != old {
            group_updates.push((*number, old, new_group));
        }
        let _ = i;
    }

    let merge_report: Vec<Value> = merge_plan
        .iter()
        .map(|(s, dups)| {
            json!({
                "keep": rows[*s].0,
                "name": rows[*s].1,
                "merged": dups.iter().map(|&d| json!({"number": rows[d].0, "name": rows[d].1})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let group_report: Vec<Value> = group_updates
        .iter()
        .map(|(number, old, new)| json!({"number": number, "from": old, "to": new}))
        .collect();

    if !apply {
        return ApiResponse::success(json!({
            "dry_run": true,
            "channels_before": n,
            "channels_after": n.saturating_sub(merged_away.len()),
            "merges": merge_report,
            "group_changes": group_report,
            "applied": false,
        }))
        .into_response();
    }

    // Build merged rows plan: (survivor number, sources_json, active, new_group)
    let mut writes: Vec<(i64, String, i64, String)> = Vec::new();
    let mut removed_numbers: Vec<i64> = Vec::new();
    for (s, dups) in &merge_plan {
        let survivor = &rows[*s];
        let mut merged: Vec<Value> = serde_json::from_str(&survivor.5).unwrap_or_default();
        let mut used_ids: HashSet<u64> = merged
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_u64))
            .collect();
        let mut next_id = used_ids.iter().copied().max().unwrap_or(0) + 1;
        for &d in dups {
            let dup_sources: Vec<Value> = serde_json::from_str(&rows[d].5).unwrap_or_default();
            for value in dup_sources {
                let url = value
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if url.is_empty() {
                    continue;
                }
                let domain = value.get("domain").and_then(Value::as_str).unwrap_or("");
                let dup_domain = domain.to_ascii_lowercase();
                let same = merged.iter().any(|k| {
                    same_source_in(
                        k.get("url").and_then(Value::as_str).unwrap_or(""),
                        k.get("domain").and_then(Value::as_str).unwrap_or(""),
                        url,
                        &dup_domain,
                    )
                });
                if same {
                    continue;
                }
                let mut v = value;
                let id = v.get("id").and_then(Value::as_u64).unwrap_or(0);
                if id == 0 || used_ids.contains(&id) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("id".to_string(), json!(next_id));
                    }
                    used_ids.insert(next_id);
                    next_id += 1;
                } else {
                    used_ids.insert(id);
                }
                merged.push(v);
            }
        }
        let active = survivor.6.max(0) as usize;
        let active = if active < merged.len() { active } else { 0 } as i64;
        let new_group = crate::iptv_interface::auto_group(&survivor.1);
        writes.push((
            survivor.0,
            serde_json::to_string(&merged).unwrap_or_else(|_| "[]".to_string()),
            active,
            new_group,
        ));
        for &d in dups {
            removed_numbers.push(rows[d].0);
        }
    }

    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("Failed to begin normalize: {}", e))
                .into_response()
        }
    };
    for (number, sources_json, active, new_group) in &writes {
        let locks_json: String = match sqlx::query_scalar::<_, String>(
            "SELECT COALESCE(meta_locks, '[]') FROM logical_channels WHERE number = ?",
        )
        .bind(number)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(v) => v.unwrap_or_else(|| "[]".to_string()),
            Err(e) => {
                return ApiResponse::<Value>::error(format!(
                    "Failed to read locks for {}: {}",
                    number, e
                ))
                .into_response()
            }
        };
        let locks: Vec<String> = serde_json::from_str(&locks_json).unwrap_or_default();
        let lock_group = locks.iter().any(|l| l == "group");
        let old_group: String = sqlx::query_scalar::<_, Option<String>>(
            "SELECT group_name FROM logical_channels WHERE number = ?",
        )
        .bind(number)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten()
        .flatten()
        .unwrap_or_default();
        let group_sql = if lock_group || !is_auto_group_label(&old_group) {
            "UPDATE logical_channels SET sources = ?, active_source = ? WHERE number = ?"
        } else {
            "UPDATE logical_channels SET sources = ?, active_source = ?, group_name = ? WHERE number = ?"
        };
        let result = if group_sql.contains("group_name") {
            sqlx::query(group_sql)
                .bind(sources_json)
                .bind(active)
                .bind(new_group)
                .bind(number)
                .execute(&mut *tx)
                .await
        } else {
            sqlx::query(group_sql)
                .bind(sources_json)
                .bind(active)
                .bind(number)
                .execute(&mut *tx)
                .await
        };
        if let Err(e) = result {
            return ApiResponse::<Value>::error(format!(
                "Normalize update failed for {}: {}",
                number, e
            ))
            .into_response();
        }
    }
    // Group-only updates (no merge) for surviving single rows.
    let merged_survivors: HashSet<i64> = writes.iter().map(|w| w.0).collect();
    for (number, _, new_group) in &group_updates {
        if merged_survivors.contains(number) {
            continue;
        }
        if let Err(e) = sqlx::query("UPDATE logical_channels SET group_name = ? WHERE number = ?")
            .bind(new_group)
            .bind(number)
            .execute(&mut *tx)
            .await
        {
            return ApiResponse::<Value>::error(format!(
                "Group update failed for {}: {}",
                number, e
            ))
            .into_response();
        }
    }
    for number in &removed_numbers {
        if let Err(e) = sqlx::query("DELETE FROM logical_channels WHERE number = ?")
            .bind(number)
            .execute(&mut *tx)
            .await
        {
            return ApiResponse::<Value>::error(format!(
                "Normalize delete failed for {}: {}",
                number, e
            ))
            .into_response();
        }
        let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
            .bind(number)
            .execute(&mut *tx)
            .await;
        let _ = sqlx::query("DELETE FROM playback_channel_keys WHERE channel_id = ?")
            .bind(number)
            .execute(&mut *tx)
            .await;
        let _ = sqlx::query("DELETE FROM playback_source_keys WHERE channel_id = ?")
            .bind(number)
            .execute(&mut *tx)
            .await;
    }
    if let Err(e) = tx.commit().await {
        return ApiResponse::<Value>::error(format!("Failed to commit normalize: {}", e))
            .into_response();
    }

    state.reload_channels().await;
    state.refresh_policy().await;
    crate::diag_push::poke();
    if !removed_numbers.is_empty() {
        crate::epg_cleanup::purge_channels(&state, &removed_numbers).await;
    }
    tracing::info!(
        "normalize-channels: {} duplicate channel(s) merged away, {} group change(s)",
        removed_numbers.len(),
        group_updates.len()
    );

    ApiResponse::success(json!({
        "dry_run": false,
        "channels_before": n,
        "channels_after": n.saturating_sub(removed_numbers.len()),
        "merges": merge_report,
        "merged_removed": removed_numbers,
        "group_changes": group_report,
        "applied": true,
    }))
    .into_response()
}

/// Best-effort JSON backup of the channel rows a dedupe run is about to
/// rewrite, written next to the database file as
/// `<db>.dedupe-backup-<unix-seconds>.json`. Returns the path, or `None` for
/// in-memory/relative-free database paths (nothing to back up safely).
async fn write_source_backup(
    state: &Arc<AppState>,
    rows: &[(i64, String, String, i64)],
) -> Option<String> {
    let raw = state.settings.database.path.trim();
    let path = raw.strip_prefix("sqlite:").unwrap_or(raw);
    let path = path.split('?').next().unwrap_or(path);
    if path.is_empty() || path == ":memory:" {
        return None;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = format!("{}.dedupe-backup-{}.json", path, secs);
    let payload = json!({
        "created_unix_secs": secs,
        "reason": "POST /api/channels/dedupe-sources",
        "channels": rows
            .iter()
            .map(|(number, name, sources, active)| json!({
                "number": number,
                "name": name,
                "sources": sources,
                "active_source": active,
            }))
            .collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec_pretty(&payload).ok()?;
    match tokio::fs::write(&backup, bytes).await {
        Ok(()) => Some(backup),
        Err(e) => {
            tracing::warn!("dedupe-sources: backup write failed ({}): {}", backup, e);
            None
        }
    }
}

/// DELETE /api/channels/:id - Remove a logical channel (DB + memory + policy)
pub async fn delete_channel(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    // Remove from the in-memory manager first (id == channel number).
    state
        .channel_manager
        .write()
        .await
        .remove_channel(channel_id)
        .await;

    // Remove the persisted row (logical_channels is keyed by channel number).
    let result = sqlx::query("DELETE FROM logical_channels WHERE number = ?")
        .bind(channel_id as i64)
        .execute(&state.db)
        .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            // Drop per-source play/verdict rows so they cannot accumulate as
            // orphans after the channel is gone.
            let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                .bind(channel_id as i64)
                .execute(&state.db)
                .await;
            // Cascade: epg aliases / logo registry row + logo file.
            crate::epg_cleanup::purge_channels(&state, &[channel_id as i64]).await;
            state.refresh_policy().await;
            crate::diag_push::poke(); // channel deleted → push diag promptly
            ApiResponse::success(json!({ "deleted": true, "id": channel_id }))
        }
        _ => ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found"),
    }
}

/// POST /api/channels/batch-delete - Remove several logical channels in one
/// transaction: memory + DB row + per-source status rows, then a single policy
/// rebuild. Body: `{"ids": [<channel number>, ...]}`.
///
/// The console bulk-delete previously issued one DELETE per channel
/// (N commits, N fsyncs on flash, N policy rebuilds); batching collapses that
/// to one transaction and one commit, which is what makes deleting 5–10 (or
/// hundreds) of channels fast on OpenWrt.
pub async fn delete_channels_batch(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    use sqlx::Acquire; // for `state.db.begin()`
    let mut ids: Vec<u32> = match payload.get("ids").and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|x| x.as_u64())
            .map(|n| n as u32)
            .collect(),
        None => Vec::new(),
    };
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "Missing non-empty 'ids' array (logical channel numbers)",
        )
        .into_response();
    }

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            return ApiResponse::<Value>::error(format!(
                "Failed to begin delete transaction: {}",
                e
            ))
            .into_response();
        }
    };
    let mut removed: u32 = 0;
    for id in &ids {
        // Remove from the in-memory manager first (id == channel number).
        state
            .channel_manager
            .write()
            .await
            .remove_channel(*id)
            .await;
        match sqlx::query("DELETE FROM logical_channels WHERE number = ?")
            .bind(*id as i64)
            .execute(&mut *tx)
            .await
        {
            Ok(r) => removed += r.rows_affected() as u32,
            Err(e) => {
                return ApiResponse::<Value>::error(format!(
                    "Delete failed for channel {}: {}",
                    id, e
                ))
                .into_response();
            }
        }
        let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
            .bind(*id as i64)
            .execute(&mut *tx)
            .await;
    }
    if let Err(e) = tx.commit().await {
        return ApiResponse::<Value>::error(format!("Failed to commit delete: {}", e))
            .into_response();
    }

    // Cascade: epg aliases / logo registry rows + logo files for removed ids.
    let removed_ids: Vec<i64> = ids.iter().map(|&n| n as i64).collect();
    crate::epg_cleanup::purge_channels(&state, &removed_ids).await;

    state.refresh_policy().await;
    crate::diag_push::poke(); // channels deleted → push diag promptly
    ApiResponse::success(json!({
        "deleted": removed,
        "requested": ids.len(),
    }))
    .into_response()
}

/// Carry logical source identity across an editor rewrite. URLs are the
/// surviving identity here because the editor submits the complete list; a
/// repeated URL consumes a distinct old id, and only genuinely new entries get
/// fresh ids. `old_active` is a zero-based position.
fn plan_rewritten_source_identity(
    old_sources: &[omni_core_logic::channel_manager::ChannelSource],
    old_active: usize,
    new_urls: &[String],
) -> (Vec<u32>, usize) {
    let mut used = vec![false; old_sources.len()];
    let mut next_id = old_sources
        .iter()
        .map(|s| s.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(1);
    let new_ids: Vec<u32> = new_urls
        .iter()
        .map(|url| {
            if let Some(pos) = old_sources
                .iter()
                .enumerate()
                .position(|(idx, s)| !used[idx] && &s.url == url)
            {
                used[pos] = true;
                old_sources[pos].id
            } else {
                let id = next_id;
                next_id = next_id.saturating_add(1);
                id
            }
        })
        .collect();
    let active = old_sources
        .get(old_active)
        .and_then(|old| new_ids.iter().position(|id| *id == old.id))
        .unwrap_or_else(|| old_active.min(new_ids.len().saturating_sub(1)));
    (new_ids, active)
}

/// A surviving explicitly tagged source keeps its provenance. Newly added
/// entries are manual. Legacy untagged rows stay untagged rather than being
/// silently relabelled by an unrelated editor operation.
fn rewritten_source_scope(
    old: Option<&omni_core_logic::channel_manager::ChannelSource>,
) -> Option<ImportScope> {
    match old {
        Some(s)
            if !s.role.is_empty()
                || !s.owner.is_empty()
                || !s.region.is_empty()
                || !s.service_region.is_empty() =>
        {
            Some(ImportScope {
                role: s.role.clone(),
                owner: s.owner.clone(),
                region: s.region.clone(),
                service_region: s.service_region.clone(),
            })
        }
        Some(_) => None,
        None => Some(ImportScope {
            role: "manual".into(),
            owner: "manual".into(),
            region: String::new(),
            service_region: String::new(),
        }),
    }
}

/// PATCH /api/channels/:id/meta - edit channel display metadata
///
/// JSON fields (all optional): `name` (non-empty), `group` (string or null to
/// clear), `logo` (string or null to clear). Persisted to the DB; `name` also
/// updates the in-memory channel.
pub async fn update_channel_meta(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let num = channel_id as i64;
    let mut ok_name = true;

    // Legacy channel-wide FCC write (`<ip:port>`, empty = off). Only a channel
    // whose current sources all belong to one ownership scope may use it; a
    // merged channel is edited through each source URL's own `?fcc=` instead.
    let fcc_new: Option<String> = match payload.get("fcc_server").and_then(|v| v.as_str()) {
        Some(raw) => match super::iptv_interface::normalize_fcc_label(raw) {
            Ok(v) => Some(v),
            Err(e) => {
                return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                    .into_response()
            }
        },
        None => None,
    };
    if fcc_new.is_some() {
        let mixed_owners = {
            let cm = state.channel_manager.read().await;
            let chans = cm.get_channels().await;
            let Some(ch) = chans.iter().find(|c| c.id == channel_id) else {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::NOT_FOUND,
                    format!("channel {} not found", channel_id),
                )
                .into_response();
            };
            let scopes: std::collections::BTreeSet<_> =
                ch.sources.iter().map(source_fcc_owner_scope).collect();
            scopes.len() > 1
        };
        if mixed_owners {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "fcc_server cannot restamp a channel with multiple source owners; edit the ?fcc= parameter in each source URL instead",
            )
            .into_response();
        }
    }

    // Metadata protection is explicit: many PATCH callers resend the full
    // metadata block while only editing sources, so the mere presence of a
    // field is not consent to lock it. The edit dialog opts in via lock_meta
    // and can release fields via unlock_meta.
    let mut lock_change: Option<Vec<String>> = None;
    if payload.get("lock_meta").is_some() || payload.get("unlock_meta").is_some() {
        let raw: String = sqlx::query_scalar(
            "SELECT COALESCE(meta_locks, '[]') FROM logical_channels WHERE number = ?",
        )
        .bind(num)
        .fetch_optional(&state.db)
        .await
        .unwrap_or(None)
        .unwrap_or_else(|| "[]".to_string());
        let mut locks = decode_meta_locks(&raw);
        for (key, add) in [("lock_meta", true), ("unlock_meta", false)] {
            if let Some(value) = payload.get(key) {
                let Some(items) = value.as_array() else {
                    return ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_REQUEST,
                        format!("{} must be an array of field names", key),
                    )
                    .into_response();
                };
                for item in items {
                    let Some(field) = item.as_str().filter(|f| LOCKABLE_META_FIELDS.contains(f))
                    else {
                        return ApiResponse::<Value>::error_with_status(
                            StatusCode::BAD_REQUEST,
                            format!("{} accepts only name, group, logo, tvg_id", key),
                        )
                        .into_response();
                    };
                    if add {
                        if !locks.iter().any(|v| v == field) {
                            locks.push(field.to_string());
                        }
                    } else {
                        locks.retain(|v| v != field);
                    }
                }
            }
        }
        lock_change = Some(locks);
    }

    if let Some(name) = payload.get("name").and_then(|v| v.as_str()) {
        let name = name.trim();
        if name.is_empty() {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "name must not be empty",
            )
            .into_response();
        }
        if sqlx::query("UPDATE logical_channels SET name = ? WHERE number = ?")
            .bind(name)
            .bind(num)
            .execute(&state.db)
            .await
            .map(|r| r.rows_affected() > 0)
            .unwrap_or(false)
        {
            state
                .channel_manager
                .write()
                .await
                .rename_channel(channel_id, name.to_string())
                .await;
        } else {
            ok_name = false;
        }
    }

    // A manual logo edit invalidates the derived registry row (cache status,
    // local download path) so a previously "ok" logo can be completed or
    // replaced. Only an actual logo value change triggers the invalidation:
    // callers often resend the whole metadata block while editing sources.
    let old_logo: Option<String> = if payload.get("logo").is_some() {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT logo FROM logical_channels WHERE number = ?",
        )
        .bind(num)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    } else {
        None
    };
    let mut logo_changed = false;
    let mut ok_meta = true;
    for (field, dbcol) in [
        ("group", "group_name"),
        ("logo", "logo"),
        ("tvg_id", "epg_channel_id"),
    ] {
        if payload.get(field).is_some() {
            let val: Option<String> = payload
                .get(field)
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if field == "logo" && val != old_logo {
                logo_changed = true;
            }
            let q = format!("UPDATE logical_channels SET {} = ? WHERE number = ?", dbcol);
            if !sqlx::query(&q)
                .bind(val)
                .bind(num)
                .execute(&state.db)
                .await
                .map(|r| r.rows_affected() > 0)
                .unwrap_or(false)
            {
                ok_meta = false;
            }
        }
    }

    if logo_changed && ok_meta {
        if let Err(e) = sqlx::query("DELETE FROM logo_registry WHERE channel_pk = ?")
            .bind(num)
            .execute(&state.db)
            .await
        {
            tracing::warn!("logo_registry cleanup after manual logo edit failed: {e}");
        }
        crate::logo_download::request_refetch(Arc::clone(&state), false);
    }

    if let Some(locks) = lock_change {
        let _ = sqlx::query("UPDATE logical_channels SET meta_locks = ? WHERE number = ?")
            .bind(encode_meta_locks(&locks))
            .bind(num)
            .execute(&state.db)
            .await;
    }

    // EPG alias binding (additive; ignored while the runtime EPG switch is
    // off so the default meta payload/behaviour never regresses).
    // `epg_aliases` is an array of { "provider": "...", "epg_key": "..." }
    // manual rows; include `"remove": true` to delete that binding instead of
    // upserting it.
    if state.epg_enabled() {
        if let Some(arr) = payload.get("epg_aliases").and_then(|v| v.as_array()) {
            for item in arr {
                let provider = item
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let epg_key = item
                    .get("epg_key")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let remove = item
                    .get("remove")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let (Some(provider), Some(epg_key)) = (provider, epg_key) {
                    if remove {
                        let _ = sqlx::query(
                            "DELETE FROM epg_aliases WHERE channel_pk = ?1 AND provider = ?2 AND epg_key = ?3",
                        )
                        .bind(num)
                        .bind(provider)
                        .bind(epg_key)
                        .execute(&state.db)
                        .await;
                    } else {
                        let _ = omni_core_logic::epg_store::upsert_alias(
                            &state.db, num, provider, epg_key, "manual", 1.0,
                        )
                        .await;
                    }
                }
            }
            // Channel ownership changed -> export B must rebuild once.
            super::epg_xmltv_export::mark_dirty();
        }
    }

    // Optional full source-list rewrite: `sources` is an array of URL strings.
    // Runtime priorities follow list order, but a surviving URL keeps its
    // stable source id and, if it was active, remains active at its new index.
    let mut ok_sources = true;
    // A payload `sources` array rewrites the list; an fcc-only save rebuilds it
    // from the current channel so the multicast URLs get restamped in place.
    if payload.get("sources").is_some() || fcc_new.is_some() || payload.get("labels").is_some() {
        // Accept both shapes: a plain URL string (what older callers send) and
        // `{ "url": …, "domain": …, "source_type": "multicast"|"unicast" }`
        // (explicit source family from the split console editor / API callers).
        let mut entries: Vec<(String, Option<String>, Option<SourceType>)> = Vec::new();
        if let Some(arr) = payload.get("sources").and_then(|v| v.as_array()) {
            for x in arr {
                if let Some(s) = x.as_str() {
                    let u = s.trim();
                    if !u.is_empty() {
                        entries.push((u.to_string(), None, None));
                    }
                } else if let Some(u) = x.get("url").and_then(|v| v.as_str()) {
                    let u = u.trim();
                    if !u.is_empty() {
                        let source_type = x
                            .get("source_type")
                            .and_then(|d| d.as_str())
                            .and_then(SourceType::parse);
                        entries.push((
                            u.to_string(),
                            x.get("domain")
                                .and_then(|d| d.as_str())
                                .map(|d| d.trim().to_ascii_lowercase()),
                            source_type,
                        ));
                    }
                }
            }
        } else {
            let cm = state.channel_manager.read().await;
            let chans = cm.get_channels().await;
            if let Some(c) = chans.iter().find(|c| c.id == channel_id) {
                entries = c
                    .sources
                    .iter()
                    .map(|s| (s.url.clone(), None, Some(s.source_type)))
                    .collect();
            }
        }
        if entries.is_empty() {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "sources must contain at least one URL",
            )
            .into_response();
        }
        // Only an explicit legacy write restamps multicast sources. A plain
        // source/meta save keeps every URL's own `?fcc=`: deriving a label from
        // one source or the old channel column would leak it onto other sources.
        let restamp_fcc = fcc_new.is_some();
        let fcc_label = fcc_new.clone().unwrap_or_default();
        // Keep the previous active index when possible, and remember each
        // source's domain **and catch-up metadata** so a plain-string rewrite
        // (the console sends URLs only) cannot erase what the playlist declared.
        let (old_active, old_fields, old_ids_by_index, old_sources) = {
            let cm = state.channel_manager.read().await;
            let chans = cm.get_channels().await;
            match chans.iter().find(|c| c.id == channel_id) {
                Some(c) => (
                    c.active_source,
                    c.sources
                        .iter()
                        .map(|s| {
                            (
                                s.url.clone(),
                                (
                                    s.domain.clone(),
                                    SourceMeta {
                                        catchup: s.catchup.clone(),
                                        catchup_source: s.catchup_source.clone(),
                                        catchup_days: s.catchup_days,
                                        catchup_supported: s.catchup_supported,
                                        catchup_window_days: s.catchup_window_days,
                                        extra: s.extra.clone(),
                                    },
                                    // Identity and provenance belong to the
                                    // logical source, not to its list position.
                                    s.id,
                                    s.role.clone(),
                                    s.owner.clone(),
                                    s.region.clone(),
                                    s.source_type,
                                ),
                            )
                        })
                        .collect::<std::collections::HashMap<_, _>>(),
                    c.sources.iter().map(|s| s.id).collect::<Vec<_>>(),
                    c.sources.clone(),
                ),
                None => (0, std::collections::HashMap::new(), Vec::new(), Vec::new()),
            }
        };
        let provenance_of = |u: &str| -> Option<ImportScope> {
            rewritten_source_scope(old_sources.iter().find(|s| s.url == u))
        };
        let urls: Vec<String> = entries.iter().map(|(u, _, _)| u.clone()).collect();
        let (new_ids, retained_active) =
            plan_rewritten_source_identity(&old_sources, old_active, &urls);
        let domain_of = |u: &str, explicit: &Option<String>| -> String {
            explicit
                .clone()
                .or_else(|| old_fields.get(u).map(|f| f.0.clone()))
                .unwrap_or_default()
        };
        let source_type_of = |u: &str, explicit: &Option<SourceType>| -> SourceType {
            explicit
                .or_else(|| old_fields.get(u).map(|f| f.6))
                .unwrap_or_else(|| SourceType::infer(u))
        };
        // Optional per-URL catch-up overrides (the console's per-source editor):
        // `catchup: [{ url, source, days, catchup }]`. A present-but-empty
        // `source` clears that source's template on purpose; a URL not listed
        // keeps whatever the import stored for it.
        let overrides: std::collections::HashMap<String, (SourceMeta, bool)> = payload
            .get("catchup")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        let url = x.get("url").and_then(|u| u.as_str())?.trim().to_string();
                        if url.is_empty() {
                            return None;
                        }
                        let clearing = x
                            .get("source")
                            .map(|s| s.as_str().map(|t| t.trim().is_empty()).unwrap_or(false))
                            .unwrap_or(false);
                        Some((
                            url,
                            (
                                SourceMeta {
                                    catchup: x
                                        .get("catchup")
                                        .and_then(|c| c.as_str())
                                        .map(str::to_string),
                                    catchup_source: x
                                        .get("source")
                                        .and_then(|c| c.as_str())
                                        .map(str::to_string),
                                    catchup_days: x
                                        .get("days")
                                        .and_then(|d| d.as_u64())
                                        .map(|d| d.min(u32::MAX as u64) as u32),
                                    catchup_supported: x.get("supported").and_then(|d| d.as_bool()),
                                    catchup_window_days: x
                                        .get("window_days")
                                        .and_then(|d| d.as_u64())
                                        .map(|d| d.min(u32::MAX as u64) as u32),
                                    extra: std::collections::BTreeMap::new(),
                                },
                                clearing,
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Optional per-source manual quality-tail correction:
        // `labels: [{ url, tag }]`. An empty tag clears tag + quality so the
        // source can be probed again; a non-empty tag also refreshes
        // `extra.quality` from its quality class when recognisable.
        let label_overrides: std::collections::HashMap<String, String> = payload
            .get("labels")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        let url = x.get("url").and_then(|u| u.as_str())?.trim().to_string();
                        let tag = x.get("tag")?.as_str()?.trim().to_string();
                        (!url.is_empty()).then_some((url, tag))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let meta_of = |u: &str| -> SourceMeta {
            let mut m = old_fields.get(u).map(|f| f.1.clone()).unwrap_or_default();
            if let Some((o, clearing)) = overrides.get(u) {
                if *clearing {
                    // Clear only the catch-up fields; the quality label and
                    // measurements stored in `extra` must survive.
                    m.catchup = None;
                    m.catchup_source = None;
                    m.catchup_days = None;
                    m.catchup_supported = None;
                    m.catchup_window_days = None;
                } else {
                    m.absorb(o);
                }
            }
            if let Some(tag) = label_overrides.get(u) {
                apply_label_override(&mut m, tag);
            }
            m
        };
        let final_urls: Vec<String> = entries
            .iter()
            .map(|(u, _, _)| {
                if restamp_fcc {
                    super::iptv_interface::stamp_fcc_in_url(u, &fcc_label)
                } else {
                    u.clone()
                }
            })
            .collect();
        let fcc_summary = shared_multicast_fcc_label(final_urls.iter().map(String::as_str));
        let source_objs: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(j, (u, explicit, explicit_type))| {
                let mut obj = source_json(
                    new_ids[j],
                    format!("源 {}", j + 1),
                    &final_urls[j],
                    j as u32 + 1,
                    &domain_of(u, explicit),
                    Some(&meta_of(u)),
                    provenance_of(u).as_ref(),
                );
                obj["source_type"] = json!(source_type_of(u, explicit_type).as_str());
                obj
            })
            .collect();
        let sources_json = serde_json::to_string(&source_objs).unwrap_or_else(|_| "[]".to_string());

        let source_vec: Vec<omni_core_logic::channel_manager::ChannelSource> = entries
            .iter()
            .enumerate()
            .map(|(j, (u, explicit, explicit_type))| {
                let meta = meta_of(u);
                let provenance = provenance_of(u);
                let mut source = omni_core_logic::channel_manager::ChannelSource::new(
                    new_ids[j],
                    format!("源 {}", j + 1),
                    final_urls[j].clone(),
                    j as u8 + 1,
                )
                .with_source_type(source_type_of(u, explicit_type))
                .with_domain(domain_of(u, explicit))
                .with_catchup(
                    meta.catchup.clone(),
                    meta.catchup_source.clone(),
                    meta.catchup_days,
                )
                .with_catchup_decl(meta.catchup_supported, meta.catchup_window_days)
                .with_extra(meta.extra.clone());
                if let Some(scope) = provenance {
                    source.role = scope.role;
                    source.owner = scope.owner;
                    source.region = scope.region;
                    source.service_region = scope.service_region;
                }
                source
            })
            .collect();

        let up = sqlx::query(
            "UPDATE logical_channels SET sources = ?, active_source = ?, fcc_server = ? WHERE number = ?",
        )
        .bind(&sources_json)
        .bind(retained_active as i64)
        .bind(&fcc_summary)
        .bind(num)
        .execute(&state.db)
        .await
        .map(|r| r.rows_affected() > 0)
        .unwrap_or(false);

        if up {
            let new_index_by_id: HashMap<u32, i64> = source_vec
                .iter()
                .enumerate()
                .map(|(idx, s)| (s.id, idx as i64))
                .collect();
            state
                .channel_manager
                .write()
                .await
                .replace_channel_sources(channel_id, source_vec, retained_active)
                .await;
            state.refresh_policy().await;
            crate::diag_push::poke(); // sources changed → push diag promptly
                                      // Positions changed but surviving URLs kept their stable source id.
                                      // Follow those ids to the new indices; removed sources' markers are
                                      // deliberately dropped with the old rows below.
            let statuses: Vec<(i64, i64, Option<String>, i64, Option<String>, Option<i64>)> =
                sqlx::query_as("SELECT source_index, ok, err, at_ms, data_state, data_at_ms FROM channel_source_status WHERE channel_id = ?")
                    .bind(num)
                    .fetch_all(&state.db)
                    .await
                    .unwrap_or_default();
            let _ = sqlx::query("DELETE FROM channel_source_status WHERE channel_id = ?")
                .bind(num)
                .execute(&state.db)
                .await;
            for (old_idx, ok, err, at_ms, data_state, data_at_ms) in statuses {
                let Some(new_idx) = old_ids_by_index
                    .get(old_idx.max(0) as usize)
                    .and_then(|id| new_index_by_id.get(id))
                else {
                    continue;
                };
                let _ = sqlx::query("INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)")
                    .bind(num)
                    .bind(*new_idx)
                    .bind(ok)
                    .bind(err)
                    .bind(at_ms)
                    .bind(data_state)
                    .bind(data_at_ms)
                    .execute(&state.db)
                    .await;
            }
        } else {
            ok_sources = false;
        }
    }

    if !ok_name || !ok_meta || !ok_sources {
        return ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found")
            .into_response();
    }

    crate::diag_push::poke(); // channel metadata edited → push diag promptly
    ApiResponse::success(json!({ "updated": true, "id": channel_id })).into_response()
}

/// GET /assets/*path - embedded page assets (css/js) referenced by the pages.
pub async fn get_asset(Path(path): Path<String>) -> impl IntoResponse {
    web_assets::file(&path)
}

/// GET /console - standalone control page (M3U import / channel management)
pub async fn get_console_page() -> impl IntoResponse {
    web_assets::file("console/index.html")
}

/// GET /logos/:name - serve one locally hosted logo file with a long cache
/// header. Only exact sanitized keys are served (no path traversal); inert
/// (404) unless the runtime EPG switch is on in `local` logo mode.
pub async fn logo_file(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> axum::http::Response<axum::body::Body> {
    fn done(status: StatusCode) -> axum::http::Response<axum::body::Body> {
        axum::http::Response::builder()
            .status(status)
            .body(axum::body::Body::empty())
            .unwrap()
    }
    let cfg = state.epg_runtime_cfg();
    if !cfg.logo.enabled || cfg.logo.mode != "local" {
        return done(StatusCode::NOT_FOUND);
    }
    match omni_core_logic::logo_store::sanitize_std_key(&name) {
        Some(k) if k == name => {}
        _ => return done(StatusCode::NOT_FOUND),
    }
    let path = std::path::Path::new(&cfg.logo.dir).join(&name);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return done(StatusCode::NOT_FOUND),
    };
    let ctype =
        super::logo_download::sniff_content_type(&bytes).unwrap_or("application/octet-stream");
    axum::http::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", ctype)
        .header("Cache-Control", "public, max-age=604800")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

/// GET /api/config - Read-only summary of the *effective* engine configuration.
///
/// Returns the values actually in effect (loaded from config.toml at startup).
/// Each section carries `wired`: true = the key affects runtime behaviour,
/// false = parsed/validated only (see
/// docs/配置文件与已实现功能对照分析报告.md). No secret material is exposed
/// (the config has no secret keys today).
pub async fn get_config(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let s = &state.settings;
    let probe_rt = state.probe_runtime_cfg();
    let (file_exists, _, _) = config_file::info(&state.config_path);
    ApiResponse::success(json!({
        "server": {
            "bind_address": s.server.bind_address,
            "port": s.server.port,
            "wired": true,
        },
        "server_security": {
            "cors_enabled": s.server.security.cors_enabled,
            "allowed_origins": s.server.security.allowed_origins,
            "rate_limit_rpm": s.server.security.rate_limit_rpm,
            "wired": false,
        },
        "network": {
            "multicast_ttl": s.network.multicast_ttl,
            "multicast_recv_buffer_mb": s.network.multicast_recv_buffer_mb,
            "multicast_interface": s.network.multicast_interface,
            "unicast_interface": s.network.unicast_interface,
            "fcc_interface": s.network.fcc_interface,
            "strict_ts_probe": s.network.strict_ts_probe,
            "igmp_version": s.network.igmp_version,
            "igmp_join_delay_ms": s.network.igmp_join_delay_ms,
            // igmp_leave_delay_ms is runtime-hot: report the live registry
            // knob (config saves apply it immediately, no restart needed)
            // rather than the boot-time snapshot.
            "igmp_leave_delay_ms": state.streaming_registry.leave_delay_ms(),
            "max_channels": s.network.max_channels,
            "max_subscriptions": s.network.max_subscriptions,
            "stream_idle_timeout_secs": s.network.stream_idle_timeout_secs,
            "stream_slow_min_kbps": s.network.stream_slow_min_kbps,
            "stream_slow_grace_secs": s.network.stream_slow_grace_secs,
            "quality_probe_enabled": probe_rt.enabled,
            "quality_probe_timeout_ms": probe_rt.timeout_ms,
            "quality_probe_concurrency": probe_rt.concurrency,
            "upstream_user_agent": s.network.upstream_user_agent,
            "upstream_referer": s.network.upstream_referer,
            "wired": true,
            "parsed_only": ["igmp_version", "igmp_join_delay_ms"],
        },
        "network_igmp": {
            "auto_fallback": s.network.igmp.auto_fallback,
            "wired": false,
        },
        "splice": {
            "pipe_capacity_kb": s.splice.pipe_capacity_kb,
            "write_buffer_size_kb": s.splice.write_buffer_size_kb,
            "wired": false,
        },
        "qos": {
            "jitter_buffer_max": s.qos.jitter_buffer_max,
            "jitter_buffer_watchdog_ms": s.qos.jitter_buffer_watchdog_ms,
            "fec_enabled": s.qos.fec_enabled,
            "fec_primary_port": s.qos.fec_primary_port,
            "fec_secondary_port": s.qos.fec_secondary_port,
            "fec_matrix_rows": s.qos.fec_matrix_rows,
            "fec_matrix_cols": s.qos.fec_matrix_cols,
            "fec_window_ms": s.qos.fec_window_ms,
            "wired": false,
        },
        "timeshift": {
            "enabled": s.timeshift.enabled,
            "default_mode": s.timeshift.default_mode,
            "local_rolling": {
                "storage_path": s.timeshift.local_rolling.storage_path,
                "chunk_size_mb": s.timeshift.local_rolling.chunk_size_mb,
                "retention_hours": s.timeshift.local_rolling.retention_hours,
                "write_buffer_kb": s.timeshift.local_rolling.write_buffer_kb,
            },
            "http_template": s.timeshift.http_template.template,
            "wired": false,
        },
        "failover": {
            "watchdog_interval_ms": s.failover.watchdog_interval_ms,
            "switch_cooldown_ms": s.failover.switch_cooldown_ms,
            "circuit_breaker_max_failures": s.failover.circuit_breaker_max_failures,
            "circuit_breaker_cooldown_secs": s.failover.circuit_breaker_cooldown_secs,
            "allow_supplement_failover": s.failover.allow_supplement_failover,
            "allow_cross_operator_failover": s.failover.allow_cross_operator_failover,
            "wired": true,
            "deprecated": ["watchdog_interval_ms"],
        },
        "failover_watchdog": {
            "poll_interval_ms": s.failover.watchdog.poll_interval_ms,
            "no_data_polls": s.failover.watchdog.no_data_polls,
            "switch_cooldown_ms": s.failover.watchdog.switch_cooldown_ms,
            "wired": true,
        },
        "database": {
            "backend": s.database.backend,
            "path": s.database.path,
            "max_connections": s.database.max_connections,
            "wired": true,
        },
        "epg": {
            "max_levenshtein_distance": s.epg.max_levenshtein_distance,
            "fts5_tokenizer": s.epg.fts5_tokenizer,
            "wired": false,
        },
        "logging": {
            "level": s.logging.level,
            "format": s.logging.format,
            "dir": s.logging.dir,
            "max_file_size_mb": s.logging.max_file_size_mb,
            "max_files": s.logging.max_files,
            "wired": true,
            "parsed_only": ["max_file_size_mb", "max_files"],
        },
        "file": {
            "path": state.config_path,
            "exists": file_exists,
        },
        "playback": {
            "symbolic_enabled": s.playback.symbolic_enabled,
            "export_style": s.playback.effective_export_style(),
            "include_https": s.playback.include_https,
        },
    }))
}

/// GET /api/config/file - full raw contents of the on-disk config file.
pub async fn get_config_file(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = state.config_path.clone();
    let (exists, size, mtime) = config_file::info(&path);
    match config_file::read(&path) {
        Ok(content) => ApiResponse::success(json!({
            "path": path,
            "exists": exists,
            "size": size,
            "mtime": mtime,
            "content": content,
        }))
        .into_response(),
        Err(e) => {
            if exists {
                ApiResponse::<Value>::error(e).into_response()
            } else {
                ApiResponse::success(json!({
                    "path": path,
                    "exists": false,
                    "size": 0,
                    "mtime": null,
                    "content": "",
                    "note": "配置文件尚不存在，可用「保存并校验」新建（需先确保父目录可写）",
                }))
                .into_response()
            }
        }
    }
}

/// PUT /api/config/file - validate then atomically save new config content.
pub async fn put_config_file(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let content = match payload.get("content").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "请求体需含 \"content\" (配置全文)",
            )
            .into_response();
        }
    };
    let path = state.config_path.clone();
    match config_file::write_validated(&path, content) {
        Ok(backup) => {
            // Hot-apply the runtime-updatable IGMP leave delay so a whole-file
            // save takes effect immediately; every other field is a boot-time
            // snapshot and still needs a restart.
            if let Ok(s) = Settings::parse(content) {
                state
                    .streaming_registry
                    .set_leave_delay_ms(s.network.igmp_leave_delay_ms);
            }
            ApiResponse::success(json!({
                "path": path,
                "saved": true,
                "backup": backup,
                "note": "已写入磁盘；igmp_leave_delay_ms 已即时生效，其余字段请重启进程使其生效",
            }))
            .into_response()
        }
        Err(e) => {
            let status = if e.starts_with("配置校验失败") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ApiResponse::<Value>::error_with_status(status, e).into_response()
        }
    }
}

/// GET /api/config/file/backups - list timestamped backups (newest first).
pub async fn get_config_backups(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = state.config_path.clone();
    let backups: Vec<Value> = config_file::list_backups(&path)
        .into_iter()
        .map(|(name, size, mtime)| json!({ "name": name, "size": size, "mtime": mtime }))
        .collect();
    ApiResponse::success(json!({ "path": path, "backups": backups }))
}

/// POST /api/config/file/restore - restore a backup (latest unless `name` given).
pub async fn post_config_restore(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let name = payload
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let path = state.config_path.clone();
    match config_file::restore(&path, name.as_deref()) {
        Ok(()) => {
            // Hot-apply the runtime-updatable IGMP leave delay from the
            // restored file (best effort; parse errors leave the knob as-is).
            if let Ok(content) = config_file::read(&path) {
                if let Ok(s) = Settings::parse(&content) {
                    state
                        .streaming_registry
                        .set_leave_delay_ms(s.network.igmp_leave_delay_ms);
                }
            }
            ApiResponse::success(json!({
                "path": path,
                "restored": true,
                "note": "已恢复并写入磁盘；igmp_leave_delay_ms 已即时生效，其余字段请重启进程使其生效",
            }))
            .into_response()
        }
        Err(e) => {
            let status = if e.starts_with("配置校验失败") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ApiResponse::<Value>::error_with_status(status, e).into_response()
        }
    }
}

/// POST /api/config/file/default - reset to the shipped example template.
pub async fn post_config_default(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = state.config_path.clone();
    match config_file::reset_default(&path) {
        Ok(backup) => {
            // Hot-apply the runtime-updatable IGMP leave delay from the reset
            // example template (10000 ms unless the file default changes).
            if let Ok(content) = config_file::read(&path) {
                if let Ok(s) = Settings::parse(&content) {
                    state
                        .streaming_registry
                        .set_leave_delay_ms(s.network.igmp_leave_delay_ms);
                }
            }
            ApiResponse::success(json!({
                "path": path,
                "restored": true,
                "backup": backup,
                "note": "已恢复为示例默认并写入磁盘；igmp_leave_delay_ms 已即时生效，其余字段请重启进程使其生效",
            }))
            .into_response()
        }
        Err(e) => {
            let status = if e.starts_with("配置校验失败") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ApiResponse::<Value>::error_with_status(status, e).into_response()
        }
    }
}

/// `POST /api/admin/restart` — restart the engine after a settings save.
///
/// Only startup-read fields (bind address, TLS paths, log rotation, …) need
/// this; the settings page calls it right after a successful save so the
/// operator does not have to leave the console. The reply is sent *before* the
/// process exits: a detached shell replaces it ~2 s later, which gives the
/// client time to poll `/api/health` and reload.
pub async fn post_admin_restart() -> impl IntoResponse {
    if !crate::restart::claim() {
        return ApiResponse::success(json!({
            "restarting": true,
            "already": true,
            "note": "重启已在进行中，控制台会自动重连",
        }))
        .into_response();
    }
    let (plan, via_init_script, spawned) = crate::restart::schedule();
    tracing::info!(
        target: "omniiptv",
        "restart requested through the console (init_script={via_init_script}, spawned={spawned}): {plan}"
    );
    ApiResponse::success(json!({
        "restarting": true,
        "strategy": if via_init_script { "init-script" } else { "re-exec" },
        "delay_secs": 2,
        "note": "引擎将在约 2 秒后重启，控制台会自动重连",
    }))
    .into_response()
}

/// Field set of the structured config editor (whitelisted section/key only).
/// Values not present in the request are left untouched on disk.
const FIELD_SECTIONS: [&str; 3] = ["server", "network", "snapshot"];
const SERVER_FIELD_KEYS: [&str; 5] = [
    "bind_address",
    "port",
    "unicast_session_idle_secs",
    // Admin gate. The mode and the token are always written as a pair — see
    // `resolve_admin_token` for why they cannot be edited independently.
    "admin_token_mode",
    "admin_token",
];
const SNAPSHOT_FIELD_KEYS: [&str; 9] = [
    "enabled",
    "ffmpeg_path",
    "ffmpeg_args",
    "timeout_ms",
    "cache_ttl_ms",
    "max_concurrent",
    "max_width",
    "prefer",
    "gop_cache_kb",
];
const NETWORK_FIELD_KEYS: [&str; 16] = [
    "multicast_ttl",
    "multicast_recv_buffer_mb",
    "multicast_interface",
    "unicast_interface",
    "fcc_interface",
    "igmp_leave_delay_ms",
    "max_channels",
    "max_subscriptions",
    // Public media stream guard (GET/PUT fields and the console form both
    // expose these; the whitelist used to omit them, so every console save
    // failed with `节 [network] 不支持键 "stream_idle_timeout_secs"`).
    "stream_idle_timeout_secs",
    "stream_slow_min_kbps",
    "stream_slow_grace_secs",
    "upstream_user_agent",
    "upstream_referer",
    // SPS quality probe (see core_network::quality_probe).
    "quality_probe_enabled",
    "quality_probe_timeout_ms",
    "quality_probe_concurrency",
];

/// Resolve the `[server] admin_token_mode` / `admin_token` pair for the
/// structured config editor.
///
/// The two keys are validated together so the console cannot save a protected
/// mode with no usable credential. Boot still succeeds without a token and
/// fails closed at request time, but the editor should catch the mistake
/// before restart. A mode-only change is accepted when the file already has a
/// token; `None` means "leave the one on disk alone" (a blank box must never
/// clear it).
///
/// `Err` carries the operator-facing reason for a 400.
fn resolve_admin_token(
    mode: &str,
    presented: Option<&str>,
    file_token: Option<&str>,
) -> Result<(&'static str, Option<String>), String> {
    let mode = match mode.trim().to_ascii_lowercase().as_str() {
        "" | "off" => "off",
        "write" => "write",
        "all" => "all",
        other => {
            return Err(format!(
                "[server] admin_token_mode 只能是 off / write / all（收到 \"{}\"）",
                other
            ))
        }
    };
    let presented = presented.map(str::trim).filter(|t| !t.is_empty());
    if let Some(t) = presented {
        if t.len() < 8 {
            return Err("[server] admin_token 至少 8 个字符".into());
        }
        if t.len() > 128 {
            return Err("[server] admin_token 过长（最多 128 字符）".into());
        }
        // The third carrier is `User-Agent: OMNITOKEN/<token>`, which ends the
        // token at the first whitespace — a blank inside would break it.
        if t.chars().any(char::is_whitespace) {
            return Err("[server] admin_token 不能包含空白字符".into());
        }
    }
    let file_has_token = file_token.map(str::trim).is_some_and(|t| !t.is_empty());
    if mode != "off" && presented.is_none() && !file_has_token {
        return Err(format!(
            "[server] admin_token_mode = \"{}\" 时必须同时填写或生成 admin_token（否则受保护请求会全部被拒绝）",
            mode
        ));
    }
    Ok((mode, presented.map(str::to_string)))
}

/// GET /api/network/interfaces - host network interfaces (Linux sysfs) for the
/// multicast-interface picker. Read-only; empty list + platform marker on
/// non-Linux so the console can fall back to free-text input.
pub async fn get_network_interfaces() -> impl IntoResponse {
    let ifaces: Vec<Value> = net_ifaces::list()
        .into_iter()
        .map(|i| {
            json!({
                "name": i.name,
                "up": i.up,
                "loopback": i.loopback,
                "multicast": i.multicast,
                "kind": i.kind,
            })
        })
        .collect();
    ApiResponse::success(json!({
        "platform": net_ifaces::platform(),
        "interfaces": ifaces,
    }))
}

/// GET /api/config/file/fields - structured [server]/[network] values taken
/// from the on-disk file (or `Settings::default` when no file exists yet),
/// for seeding the console's structured editor form.
pub async fn get_config_file_fields(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = state.config_path.clone();
    let (exists, _, _) = config_file::info(&path);
    // Parse the live file when present; otherwise the engine defaults (which
    // is what a missing-file boot uses).
    let s = if exists {
        match config_file::read(&path).and_then(|c| Settings::parse(&c).map_err(|e| e.to_string()))
        {
            Ok(s) => s,
            Err(e) => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读取配置文件失败：{}", e),
                )
                .into_response()
            }
        }
    } else {
        Settings::default()
    };
    // The token itself is never echoed: the console only needs to know whether
    // one is set, so that a blank input can mean "keep the one on disk".
    let admin_token_set = s
        .server
        .admin_token
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());
    ApiResponse::success(json!({
        "server": {
            "bind_address": s.server.bind_address,
            "port": s.server.port,
            "unicast_session_idle_secs": s.server.unicast_session_idle_secs,
            "admin_token_mode": s.server.admin_token_mode,
            "admin_token_set": admin_token_set,
        },
        "network": {
            "multicast_ttl": s.network.multicast_ttl,
            "multicast_recv_buffer_mb": s.network.multicast_recv_buffer_mb,
            "multicast_interface": s.network.multicast_interface,
            "unicast_interface": s.network.unicast_interface,
            "fcc_interface": s.network.fcc_interface,
            "igmp_leave_delay_ms": s.network.igmp_leave_delay_ms,
            "max_channels": s.network.max_channels,
            "max_subscriptions": s.network.max_subscriptions,
            "stream_idle_timeout_secs": s.network.stream_idle_timeout_secs,
            "stream_slow_min_kbps": s.network.stream_slow_min_kbps,
            "stream_slow_grace_secs": s.network.stream_slow_grace_secs,
            "quality_probe_enabled": s.network.quality_probe_enabled,
            "quality_probe_timeout_ms": s.network.quality_probe_timeout_ms,
            "quality_probe_concurrency": s.network.quality_probe_concurrency,
            "strict_ts_probe": s.network.strict_ts_probe,
            "upstream_user_agent": s.network.upstream_user_agent,
            "upstream_referer": s.network.upstream_referer,
        },
        // Channel snapshots (player preview images; rtp2httpd-compatible). The
        // file value seeds the form, the live switch is reported by /api/diag.
        "snapshot": {
            "enabled": s.snapshot.enabled,
            "ffmpeg_path": s.snapshot.ffmpeg_path,
            "ffmpeg_args": s.snapshot.ffmpeg_args,
            "timeout_ms": s.snapshot.timeout_ms,
            "cache_ttl_ms": s.snapshot.cache_ttl_ms,
            "max_concurrent": s.snapshot.max_concurrent,
            "max_width": s.snapshot.max_width,
            "prefer": s.snapshot.prefer,
            "gop_cache_kb": s.snapshot.gop_cache_kb,
        },
        "source": if exists { "file" } else { "default" },
    }))
    .into_response()
}

/// PUT /api/config/file/fields - section-scoped field update on the config
/// file: only the whitelisted [server]/[network] keys are accepted, each is
/// range-checked, then the raw text is patched in place (comments and other
/// sections preserved) and saved through the validate+backup+atomic path.
/// A restart is required for the new values to take effect.
pub async fn put_config_file_fields(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let fields = match payload.get("fields").and_then(|v| v.as_object()) {
        Some(o) => o,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "请求体需含 \"fields\" 对象，如 {\"fields\":{\"server\":{\"port\":8080},\"network\":{}}}",
            )
            .into_response()
        }
    };

    // Validate unknown sections/keys early so a typo never silently no-ops.
    for (sec, secval) in fields {
        if !FIELD_SECTIONS.contains(&sec.as_str()) {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "不支持的节 \"{}\"（仅支持 server / network / snapshot）",
                    sec
                ),
            )
            .into_response();
        }
        // Each section value must itself be an object of fields.
        let Some(obj) = secval.as_object() else {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "节 [{}] 的值必须是对象（示例：fields.server.port = 8080）",
                    sec
                ),
            )
            .into_response();
        };
        let allowed: &[&str] = match sec.as_str() {
            "server" => &SERVER_FIELD_KEYS,
            "snapshot" => &SNAPSHOT_FIELD_KEYS,
            _ => &NETWORK_FIELD_KEYS,
        };
        for k in obj.keys() {
            if !allowed.contains(&k.as_str()) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    format!("节 [{}] 不支持键 \"{}\"", sec, k),
                )
                .into_response();
            }
        }
    }

    // Build raw-TEXT patches (values serialized as TOML) with range checks.
    let mut patches: Vec<config_file::FieldPatch> = Vec::new();
    let mut updated: Vec<String> = Vec::new();
    // Captured before the patch builders so the server section can fill it in.
    let mut live_unicast_idle_secs: Option<u64> = None;

    // helper to emit a numeric patch after a range check. `$val` is
    // Option<&Value>; present-but-not-an-integer is a client error.
    macro_rules! push_num {
        ($sec:expr, $key:expr, $val:expr, $min:expr, $max:expr) => {
            if let Some(raw) = $val {
                let v = match raw.as_u64() {
                    Some(v) => v,
                    None => {
                        return ApiResponse::<Value>::error_with_status(
                            StatusCode::BAD_REQUEST,
                            format!("[{}] {} 必须是整数", $sec, $key),
                        )
                        .into_response()
                    }
                };
                if v < $min || v > $max {
                    return ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_REQUEST,
                        format!("[{}] {} 超出范围 {}..={}", $sec, $key, $min, $max),
                    )
                    .into_response();
                }
                patches.push(config_file::FieldPatch {
                    section: $sec.to_string(),
                    key: $key.to_string(),
                    value: v.to_string(),
                });
                updated.push(format!("{}.{}", $sec, $key));
            }
        };
    }

    // helper to emit a quoted-string patch. `$val` is Option<&Value>; an empty
    // string is written as `""`, which the engine reads back as "no override"
    // — that is how the console clears a previously saved value.
    macro_rules! push_str {
        ($sec:expr, $key:expr, $val:expr) => {
            if let Some(raw) = $val {
                let s = match raw.as_str() {
                    Some(s) => s.replace(['\r', '\n'], " ").trim().to_string(),
                    None => {
                        return ApiResponse::<Value>::error_with_status(
                            StatusCode::BAD_REQUEST,
                            format!("[{}] {} 必须是字符串", $sec, $key),
                        )
                        .into_response()
                    }
                };
                if s.len() > 512 {
                    return ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_REQUEST,
                        format!("[{}] {} 过长（最多 512 字符）", $sec, $key),
                    )
                    .into_response();
                }
                patches.push(config_file::FieldPatch {
                    section: $sec.to_string(),
                    key: $key.to_string(),
                    value: config_file::quoted(&s),
                });
                updated.push(format!("{}.{}", $sec, $key));
            }
        };
    }

    if let Some(srv) = fields.get("server").and_then(|v| v.as_object()) {
        if let Some(b) = srv.get("bind_address").and_then(|x| x.as_str()) {
            let b = b.trim();
            if b.is_empty() {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "[server] bind_address 不能为空",
                )
                .into_response();
            }
            patches.push(config_file::FieldPatch {
                section: "server".into(),
                key: "bind_address".into(),
                value: config_file::quoted(b),
            });
            updated.push("server.bind_address".into());
        }
        push_num!("server", "port", srv.get("port"), 1, 65535);
        // Unicast / catch-up session retention. Runtime-hot (applied to the live
        // registry below), so no restart is needed for a timing tweak.
        live_unicast_idle_secs = srv
            .get("unicast_session_idle_secs")
            .and_then(|v| v.as_u64());
        push_num!(
            "server",
            "unicast_session_idle_secs",
            srv.get("unicast_session_idle_secs"),
            5,
            3600
        );
        // Admin gate: mode and token are resolved as a pair, against the value
        // already on disk so that flipping the mode alone never leaves a
        // token-less config behind (which the next boot would refuse).
        if srv.contains_key("admin_token_mode") || srv.contains_key("admin_token") {
            let file = config_file::read(&state.config_path)
                .ok()
                .and_then(|text| Settings::parse(&text).ok());
            let mode_raw = srv
                .get("admin_token_mode")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| file.as_ref().map(|s| s.server.admin_token_mode.clone()))
                .unwrap_or_default();
            let file_token = file.as_ref().and_then(|s| s.server.admin_token.as_deref());
            match resolve_admin_token(
                &mode_raw,
                srv.get("admin_token").and_then(|v| v.as_str()),
                file_token,
            ) {
                Ok((mode, token)) => {
                    patches.push(config_file::FieldPatch {
                        section: "server".into(),
                        key: "admin_token_mode".into(),
                        value: config_file::quoted(mode),
                    });
                    updated.push("server.admin_token_mode".into());
                    // `None` = keep the token already in the file untouched.
                    if let Some(t) = token {
                        patches.push(config_file::FieldPatch {
                            section: "server".into(),
                            key: "admin_token".into(),
                            value: config_file::quoted(&t),
                        });
                        updated.push("server.admin_token".into());
                    }
                }
                Err(e) => {
                    return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                        .into_response()
                }
            }
        }
    }

    // igmp_leave_delay_ms is runtime-hot: captured below and applied to the
    // live registry knob right after a successful save (no restart needed).
    let mut live_leave_ms: Option<u64> = None;

    if let Some(net) = fields.get("network").and_then(|v| v.as_object()) {
        live_leave_ms = net.get("igmp_leave_delay_ms").and_then(|v| v.as_u64());
        push_num!("network", "multicast_ttl", net.get("multicast_ttl"), 1, 255);
        push_num!(
            "network",
            "multicast_recv_buffer_mb",
            net.get("multicast_recv_buffer_mb"),
            1,
            512
        );
        push_num!(
            "network",
            "igmp_leave_delay_ms",
            net.get("igmp_leave_delay_ms"),
            100,
            3_600_000
        );
        push_num!(
            "network",
            "max_channels",
            net.get("max_channels"),
            1,
            100_000
        );
        push_num!(
            "network",
            "max_subscriptions",
            net.get("max_subscriptions"),
            1,
            100_000
        );
        push_num!(
            "network",
            "stream_idle_timeout_secs",
            net.get("stream_idle_timeout_secs"),
            0,
            86_400
        );
        push_num!(
            "network",
            "stream_slow_min_kbps",
            net.get("stream_slow_min_kbps"),
            0,
            1_000_000
        );
        push_num!(
            "network",
            "stream_slow_grace_secs",
            net.get("stream_slow_grace_secs"),
            0,
            3_600
        );
        // Interface keys share one existence guard: saving is fine only when the
        // device actually has this interface (the engine, the IGMP join, the
        // unicast sockets and the FCC socket all live in the same netns). A
        // typo would silently send traffic out the wrong NIC — for unicast that
        // means the operator never answers at all. Empty string = leave as-is.
        for (key, label) in [
            ("multicast_interface", "组播接口"),
            ("unicast_interface", "单播接口"),
            ("fcc_interface", "FCC 接口"),
        ] {
            let Some(i) = net.get(key).and_then(|x| x.as_str()) else {
                continue;
            };
            let iface = i.trim();
            if iface.is_empty() {
                continue;
            }
            if !net_ifaces::exists(iface) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "{} \"{}\" 在本机不存在（可用 GET /api/network/interfaces 查看可用接口）",
                        label, iface
                    ),
                )
                .into_response();
            }
            patches.push(config_file::FieldPatch {
                section: "network".into(),
                key: key.into(),
                value: config_file::quoted(iface),
            });
            updated.push(format!("network.{}", key));
        }
        // Upstream request-header overrides (M1-10). An empty string is stored
        // as `""` and read back as "no override" (see NetworkSettings docs).
        push_str!(
            "network",
            "upstream_user_agent",
            net.get("upstream_user_agent")
        );
        push_str!("network", "upstream_referer", net.get("upstream_referer"));
        // SPS quality probe (core_network::quality_probe). Enabling it lets the
        // probe endpoints pull real traffic, so it is an explicit opt-in.
        if let Some(raw) = net.get("quality_probe_enabled") {
            let on = match raw.as_bool() {
                Some(b) => b,
                None => {
                    return ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_REQUEST,
                        "[network] quality_probe_enabled 必须是 true/false",
                    )
                    .into_response()
                }
            };
            patches.push(config_file::FieldPatch {
                section: "network".into(),
                key: "quality_probe_enabled".into(),
                value: if on { "true".into() } else { "false".into() },
            });
            updated.push("network.quality_probe_enabled".into());
        }
        push_num!(
            "network",
            "quality_probe_timeout_ms",
            net.get("quality_probe_timeout_ms"),
            200,
            30_000
        );
        push_num!(
            "network",
            "quality_probe_concurrency",
            net.get("quality_probe_concurrency"),
            1,
            16
        );
    }

    // Channel snapshot (`[snapshot]`). The switch is applied live right after a
    // successful save; the decoder path/args/timeout/cache/concurrency are read
    // per snapshot, so they take effect immediately as well.
    if let Some(snap) = fields.get("snapshot").and_then(|v| v.as_object()) {
        if let Some(raw) = snap.get("enabled") {
            let on = match raw.as_bool() {
                Some(b) => b,
                None => {
                    return ApiResponse::<Value>::error_with_status(
                        StatusCode::BAD_REQUEST,
                        "[snapshot] enabled 必须是 true/false",
                    )
                    .into_response()
                }
            };
            patches.push(config_file::FieldPatch {
                section: "snapshot".into(),
                key: "enabled".into(),
                value: if on { "true".into() } else { "false".into() },
            });
            updated.push("snapshot.enabled".into());
        }
        push_num!(
            "snapshot",
            "timeout_ms",
            snap.get("timeout_ms"),
            200,
            30_000
        );
        push_num!(
            "snapshot",
            "cache_ttl_ms",
            snap.get("cache_ttl_ms"),
            0,
            600_000
        );
        push_num!(
            "snapshot",
            "max_concurrent",
            snap.get("max_concurrent"),
            1,
            16
        );
        push_num!("snapshot", "max_width", snap.get("max_width"), 0, 4096);
        push_num!(
            "snapshot",
            "gop_cache_kb",
            snap.get("gop_cache_kb"),
            0,
            65_536
        );
        push_str!("snapshot", "ffmpeg_path", snap.get("ffmpeg_path"));
        push_str!("snapshot", "ffmpeg_args", snap.get("ffmpeg_args"));
        if let Some(raw) = snap.get("prefer") {
            let p = raw.as_str().unwrap_or("").trim().to_ascii_lowercase();
            if !matches!(p.as_str(), "auto" | "channel" | "fcc") {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "[snapshot] prefer 只能是 auto / channel / fcc",
                )
                .into_response();
            }
            patches.push(config_file::FieldPatch {
                section: "snapshot".into(),
                key: "prefer".into(),
                value: config_file::quoted(&p),
            });
            updated.push("snapshot.prefer".into());
        }
    }

    if patches.is_empty() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "没有可写入的字段（结构化表单只接受：server.bind_address/port/unicast_session_idle_secs/admin_token_mode/admin_token、network.multicast_ttl/multicast_recv_buffer_mb/multicast_interface/unicast_interface/fcc_interface/igmp_leave_delay_ms/max_channels/max_subscriptions/stream_idle_timeout_secs/stream_slow_min_kbps/stream_slow_grace_secs/upstream_user_agent/upstream_referer/quality_probe_enabled/quality_probe_timeout_ms/quality_probe_concurrency、snapshot.enabled/ffmpeg_path/ffmpeg_args/timeout_ms/cache_ttl_ms/max_concurrent/max_width/prefer/gop_cache_kb）",
        )
        .into_response();
    }

    let path = state.config_path.clone();
    match config_file::update_fields(&path, &patches) {
        Ok(backup) => {
            // The leave delay and the unicast session retention are runtime-hot:
            // apply them immediately so the very next viewer leave / session
            // refresh uses the new value (no restart).
            if let Some(v) = live_leave_ms {
                state.streaming_registry.set_leave_delay_ms(v);
            }
            if let Some(v) = live_unicast_idle_secs {
                state.unicast_sessions.set_idle_secs(v);
            }
            // Snapshot settings are live too: re-read what just landed on disk
            // and push it into the running front server, so the settings page
            // toggle (and the decoder path/args/timeout) work without a restart.
            let snapshot_touched = updated.iter().any(|f| f.starts_with("snapshot."));
            let probe_touched = updated
                .iter()
                .any(|f| f.starts_with("network.quality_probe_"));
            if snapshot_touched || probe_touched {
                if let Ok(text) = config_file::read(&path) {
                    if let Ok(s) = Settings::parse(&text) {
                        if snapshot_touched {
                            state
                                .streaming_registry
                                .set_snapshot_cfg(s.snapshot.to_snapshot_cfg());
                        }
                        if probe_touched {
                            state.set_probe_runtime_cfg(super::state::ProbeRuntimeCfg::clamped(
                                s.network.quality_probe_enabled,
                                s.network.quality_probe_timeout_ms,
                                s.network.quality_probe_concurrency,
                            ));
                        }
                    }
                }
            }
            let hot = live_leave_ms.is_some()
                || live_unicast_idle_secs.is_some()
                || snapshot_touched
                || probe_touched;
            let note = if probe_touched && snapshot_touched {
                "已写入磁盘；[snapshot] 与质量探测参数已即时生效，其余字段请重启进程使其生效"
            } else if probe_touched {
                "已写入磁盘；质量探测参数已即时生效（下一次探测即使用新值），其余字段请重启进程使其生效"
            } else if snapshot_touched {
                "已写入磁盘；[snapshot] 已即时生效（开关与解码参数立即生效，gop_cache_kb 对已存在的频道需重启），其余字段请重启进程使其生效"
            } else if hot {
                "已写入磁盘；网络.igmp_leave_delay_ms 与 server.unicast_session_idle_secs 已即时生效，其余字段请重启进程使其生效"
            } else {
                "已写入磁盘；请重启进程使其生效"
            };
            ApiResponse::success(json!({
                "path": path,
                "saved": true,
                "backup": backup,
                "fields_updated": updated,
                "note": note,
            }))
            .into_response()
        }
        Err(e) => {
            let status = if e.starts_with("配置校验失败") || e.contains("没有 [") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ApiResponse::<Value>::error_with_status(status, e).into_response()
        }
    }
}

/// Apply the opt-in automatic-failover policy flags. Wrong JSON types are
/// ignored consistently with the existing numeric failover tunables.
fn apply_failover_policy_flags(
    next: &mut FailoverConfig,
    obj: &serde_json::Map<String, Value>,
) -> bool {
    let mut touched = false;
    if let Some(v) = obj
        .get("allow_supplement_failover")
        .and_then(|x| x.as_bool())
    {
        next.allow_supplement_failover = v;
        touched = true;
    }
    if let Some(v) = obj
        .get("allow_cross_operator_failover")
        .and_then(|x| x.as_bool())
    {
        next.allow_cross_operator_failover = v;
        touched = true;
    }
    touched
}

/// GET /api/settings - Current runtime settings
pub async fn get_settings(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    ApiResponse::success(settings_json(&state).await)
}

/// PUT /api/settings - Update runtime settings.
///
/// Accepts a JSON object with any of the supported keys, e.g.
/// `{"source_policy_enabled": false}`, `{"import_group_enabled": true}`,
/// a watchdog tunables update `{"watchdog":{"poll_interval_ms":1000,...}}`,
/// a failover tunables update
/// `{"failover":{"switch_cooldown_ms":500,"circuit_breaker_max_failures":5,...}}`,
/// an EPG/logos update
/// `{"epg":{"enabled":true,"fetch_times":["04:00","16:00"],"retention_days":10,...}}`
/// or a log-level change `{"logging":{"level":"debug"}}`.
/// The three boolean toggles and the `epg` config are persisted to the DB
/// (survive restarts); the `watchdog`, `failover` and `logging` tunables are
/// **process-local** — they take effect immediately but a restart reverts them
/// to the config file values.
pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let mut changed = false;

    if let Some(v) = payload
        .get("source_policy_enabled")
        .and_then(|x| x.as_bool())
    {
        // Mirrors into the hot path used by the front server on every join.
        state.source_policy.set_enabled(v);
        state.app_settings.set_source_policy_enabled(v);
        super::state::persist_setting(
            &state.db,
            super::state::KEY_SOURCE_POLICY_ENABLED,
            if v { "1" } else { "0" },
        )
        .await;
        changed = true;
    }

    if let Some(v) = payload
        .get("import_group_enabled")
        .and_then(|x| x.as_bool())
    {
        state.app_settings.set_import_group_enabled(v);
        super::state::persist_setting(
            &state.db,
            super::state::KEY_IMPORT_GROUP_ENABLED,
            if v { "1" } else { "0" },
        )
        .await;
        changed = true;
    }

    if let Some(v) = payload
        .get("source_follow_enabled")
        .and_then(|x| x.as_bool())
    {
        // Follow mode mirrors into the front-server join hot path.
        state.source_policy.set_follow_enabled(v);
        state.app_settings.set_source_follow_enabled(v);
        super::state::persist_setting(
            &state.db,
            super::state::KEY_SOURCE_FOLLOW_ENABLED,
            if v { "1" } else { "0" },
        )
        .await;
        changed = true;
    }

    // Outward playlist-export toggles (console 对外接口): persisted key-value
    // switches, read from the `settings` table by the export handlers
    // themselves (not hot-path mirrors). Default = enabled (absent row).
    let export_keys = [
        ("export_m3u_enabled", super::state::KEY_EXPORT_M3U_ENABLED),
        (
            "export_m3u_play_enabled",
            super::state::KEY_EXPORT_M3U_PLAY_ENABLED,
        ),
        ("export_json_enabled", super::state::KEY_EXPORT_JSON_ENABLED),
        (
            "export_json_play_enabled",
            super::state::KEY_EXPORT_JSON_PLAY_ENABLED,
        ),
        ("export_txt_enabled", super::state::KEY_EXPORT_TXT_ENABLED),
        (
            "export_txt_play_enabled",
            super::state::KEY_EXPORT_TXT_PLAY_ENABLED,
        ),
    ];
    for (json_key, db_key) in export_keys {
        if let Some(v) = payload.get(json_key).and_then(|x| x.as_bool()) {
            super::state::persist_setting(&state.db, db_key, if v { "1" } else { "0" }).await;
            changed = true;
        }
    }

    // Export quality-label rule (console 对外接口 → 频道播放列表): persisted
    // in the settings table and read on every playlist export, so a change
    // applies to the next request without a restart.
    if let Some(v) = payload
        .get("export_label_enabled")
        .and_then(|x| x.as_bool())
    {
        super::state::persist_setting(
            &state.db,
            super::state::KEY_EXPORT_LABEL_ENABLED,
            if v { "1" } else { "0" },
        )
        .await;
        changed = true;
    }
    if payload.get("export_label_template").is_some() {
        let raw = match payload
            .get("export_label_template")
            .and_then(|x| x.as_str())
        {
            Some(v) => v,
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "export_label_template 必须是字符串",
                )
                .into_response()
            }
        };
        match super::playlist_export::normalize_export_label_template(raw) {
            Ok(tpl) => {
                super::state::persist_setting(
                    &state.db,
                    super::state::KEY_EXPORT_LABEL_TEMPLATE,
                    &tpl,
                )
                .await;
                changed = true;
            }
            Err(e) => {
                return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                    .into_response()
            }
        }
    }

    // Runtime-adjustable no-data watchdog tunables (ephemeral on purpose: not
    // persisted to the DB, so there is no "DB override vs config file"
    // precedence ambiguity — a restart reverts to [failover.watchdog]).
    if let Some(w) = payload.get("watchdog") {
        let obj = match w.as_object() {
            Some(o) => o,
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "\"watchdog\" must be an object with poll_interval_ms / no_data_polls / switch_cooldown_ms",
                )
                .into_response();
            }
        };
        let cur = state.watchdog_tunables.read().await.clone();
        let mut next = WatchdogTunables {
            poll_interval_ms: cur.poll_interval_ms,
            no_data_polls: cur.no_data_polls,
            switch_cooldown_ms: cur.switch_cooldown_ms,
        };
        let mut touched = false;

        if let Some(v) = obj.get("poll_interval_ms").and_then(|x| x.as_u64()) {
            if v < 100 {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "watchdog.poll_interval_ms must be >= 100 (ms)",
                )
                .into_response();
            }
            next.poll_interval_ms = v;
            touched = true;
        }
        if let Some(v) = obj.get("no_data_polls").and_then(|x| x.as_u64()) {
            if !(1..=100).contains(&v) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "watchdog.no_data_polls must be between 1 and 100",
                )
                .into_response();
            }
            next.no_data_polls = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("switch_cooldown_ms").and_then(|x| x.as_u64()) {
            if v < 1000 {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "watchdog.switch_cooldown_ms must be >= 1000 (ms)",
                )
                .into_response();
            }
            next.switch_cooldown_ms = v;
            touched = true;
        }

        if touched {
            *state.watchdog_tunables.write().await = next;
            changed = true;
        } else {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "watchdog object provided without any supported field",
            )
            .into_response();
        }
    }

    // Runtime-adjustable failover tunables (switch cooldown + circuit breaker).
    // Process-local like watchdog: takes effect immediately (including on
    // already-registered channels via refresh_breaker_params) and a restart
    // reverts to the [failover] config file values.
    if let Some(f) = payload.get("failover") {
        let obj = match f.as_object() {
            Some(o) => o,
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "\"failover\" must be an object with switch_cooldown_ms / circuit_breaker_max_failures / circuit_breaker_cooldown_secs",
                )
                .into_response();
            }
        };
        let mut next = state
            .failover_runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut touched = false;

        if let Some(v) = obj.get("switch_cooldown_ms").and_then(|x| x.as_u64()) {
            if !(100..=3_600_000).contains(&v) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "failover.switch_cooldown_ms must be between 100 and 3600000 (ms)",
                )
                .into_response();
            }
            next.switch_cooldown_ms = v;
            touched = true;
        }
        if let Some(v) = obj
            .get("circuit_breaker_max_failures")
            .and_then(|x| x.as_u64())
        {
            if !(1..=100).contains(&v) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "failover.circuit_breaker_max_failures must be between 1 and 100",
                )
                .into_response();
            }
            next.circuit_breaker_max_failures = v as u32;
            touched = true;
        }
        if let Some(v) = obj
            .get("circuit_breaker_cooldown_secs")
            .and_then(|x| x.as_u64())
        {
            if !(1..=86400).contains(&v) {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "failover.circuit_breaker_cooldown_secs must be between 1 and 86400",
                )
                .into_response();
            }
            next.circuit_breaker_cooldown_secs = v;
            touched = true;
        }
        touched |= apply_failover_policy_flags(&mut next, obj);

        if touched {
            *state
                .failover_runtime
                .write()
                .unwrap_or_else(|e| e.into_inner()) = next;
            // Existing per-channel breakers pick up the new parameters too.
            state
                .channel_manager
                .write()
                .await
                .refresh_breaker_params()
                .await;
            changed = true;
        } else {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "failover object provided without any supported field",
            )
            .into_response();
        }
    }

    // Runtime EPG/logos settings (console settings-page "EPG / 台标" panel):
    // persisted as one JSON blob in the `settings` table (`epg_cfg`) which
    // overrides `[epg]` / `[epg.logo]` on boot. Applied live — the scheduler,
    // matcher, retention/export and the logo worker all read the runtime
    // config, so no restart is needed. Turning the feature off cancels any
    // running fetch round.
    if let Some(e) = payload.get("epg") {
        let obj = match e.as_object() {
            Some(o) => o,
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "\"epg\" must be an object (enabled / fetch_times / prefetch_days / retention_days / past_days / failure_cooldown_min / max_levenshtein_distance / fts5_tokenizer / logo)",
                )
                .into_response();
            }
        };
        let mut next = state.epg_runtime_cfg();
        let mut touched = false;

        if let Some(v) = obj.get("enabled").and_then(|x| x.as_bool()) {
            next.enabled = v;
            touched = true;
        }
        if let Some(arr) = obj.get("fetch_times").and_then(|x| x.as_array()) {
            let mut times: Vec<String> = Vec::new();
            for t in arr {
                match t.as_str() {
                    Some(s) => times.push(s.trim().to_string()),
                    None => {
                        return ApiResponse::<Value>::error_with_status(
                            StatusCode::BAD_REQUEST,
                            "epg.fetch_times must be an array of \"HH:MM\" strings",
                        )
                        .into_response();
                    }
                }
            }
            next.fetch_times = times;
            touched = true;
        }
        if let Some(v) = obj.get("prefetch_days").and_then(|x| x.as_u64()) {
            next.prefetch_days = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("retention_days").and_then(|x| x.as_u64()) {
            next.retention_days = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("past_days").and_then(|x| x.as_u64()) {
            next.past_days = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("failure_cooldown_min").and_then(|x| x.as_u64()) {
            next.failure_cooldown_min = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("max_levenshtein_distance").and_then(|x| x.as_u64()) {
            next.max_levenshtein_distance = v as u32;
            touched = true;
        }
        if let Some(v) = obj.get("fts5_tokenizer").and_then(|x| x.as_str()) {
            next.fts5_tokenizer = v.trim().to_ascii_lowercase();
            touched = true;
        }
        if let Some(lo) = obj.get("logo").and_then(|x| x.as_object()) {
            if let Some(v) = lo.get("enabled").and_then(|x| x.as_bool()) {
                next.logo.enabled = v;
                touched = true;
            }
            if let Some(v) = lo.get("mode").and_then(|x| x.as_str()) {
                next.logo.mode = v.trim().to_ascii_lowercase();
                touched = true;
            }
            if let Some(v) = lo.get("dir").and_then(|x| x.as_str()) {
                next.logo.dir = v.trim().to_string();
                touched = true;
            }
            if let Some(v) = lo.get("batch_concurrency").and_then(|x| x.as_u64()) {
                next.logo.batch_concurrency = v as u32;
                touched = true;
            }
            if let Some(v) = lo.get("request_timeout_ms").and_then(|x| x.as_u64()) {
                next.logo.request_timeout_ms = v;
                touched = true;
            }
            if let Some(v) = lo.get("retry_times").and_then(|x| x.as_u64()) {
                next.logo.retry_times = v as u32;
                touched = true;
            }
            if let Some(v) = lo.get("max_bytes").and_then(|x| x.as_u64()) {
                next.logo.max_bytes = v;
                touched = true;
            }
        }
        if !touched {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "epg object provided without any supported field",
            )
            .into_response();
        }

        next.normalize_fetch_times();
        if let Err(e) = next.validate() {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }

        let prev = state.epg_runtime_cfg();
        // Turning the feature off cancels any running fetch round.
        if !next.enabled {
            super::epg_scheduler::cancel_fetch(&state).await;
        }
        // Rebuild the matcher when its knobs changed (atomic replacement).
        if prev.max_levenshtein_distance != next.max_levenshtein_distance
            || prev.fts5_tokenizer != next.fts5_tokenizer
        {
            let mut m = state.epg_matcher.write().await;
            *m = omni_core_logic::epg_matcher::EpgMatcher::new(next.to_epg_matcher_config());
            drop(m);
        }
        // The export window / gating changed -> export B rebuilds once.
        if prev.enabled != next.enabled
            || prev.prefetch_days != next.prefetch_days
            || prev.past_days != next.past_days
        {
            super::epg_xmltv_export::mark_dirty();
        }

        super::state::persist_setting(
            &state.db,
            super::state::KEY_EPG_CFG,
            &serde_json::to_string(&next).unwrap_or_default(),
        )
        .await;
        state.set_epg_runtime_cfg(next);
        changed = true;
    }

    // Runtime log-level switch through the process-local DynLevelFilter.
    // Process-local like watchdog/failover: immediate, not persisted (restart
    // reverts to config / RUST_LOG); format and output targets are fixed at
    // startup.
    if let Some(l) = payload.get("logging") {
        let obj = match l.as_object() {
            Some(o) => o,
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "\"logging\" must be an object with a \"level\" field",
                )
                .into_response();
            }
        };
        let level = match obj.get("level").and_then(|x| x.as_str()) {
            Some(s) => s.trim().to_ascii_lowercase(),
            None => {
                return ApiResponse::<Value>::error_with_status(
                    StatusCode::BAD_REQUEST,
                    "\"logging.level\" (string) is required",
                )
                .into_response();
            }
        };
        if let Err(e) = state.log_filter.set(&level) {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        changed = true;
    }

    if !changed {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "No supported setting provided (source_policy_enabled / import_group_enabled / source_follow_enabled / export_m3u_enabled / export_m3u_play_enabled / export_json_enabled / export_json_play_enabled / export_txt_enabled / export_txt_play_enabled / export_label_enabled / export_label_template / epg / watchdog / failover / logging)",
        )
        .into_response();
    }

    ApiResponse::success(settings_json(&state).await).into_response()
}

/// Build the current settings payload.
async fn settings_json(state: &Arc<AppState>) -> Value {
    // Snapshot the live tunables first and drop their lock guards before the
    // DB reads below: holding a std `RwLockReadGuard` across `.await` makes the
    // handler future non-`Send` and breaks axum's `Handler` bound.
    let (wd_poll, wd_polls, wd_cool) = {
        let g = state.watchdog_tunables.read().await;
        (g.poll_interval_ms, g.no_data_polls, g.switch_cooldown_ms)
    };
    let (fb_switch, fb_max, fb_cool, fb_allow_supplement, fb_allow_cross_operator) = {
        let g = state
            .failover_runtime
            .read()
            .unwrap_or_else(|e| e.into_inner());
        (
            g.switch_cooldown_ms,
            g.circuit_breaker_max_failures,
            g.circuit_breaker_cooldown_secs,
            g.allow_supplement_failover,
            g.allow_cross_operator_failover,
        )
    };
    let lv = state.log_filter.name();
    let export_m3u =
        super::state::runtime_bool_setting(&state.db, super::state::KEY_EXPORT_M3U_ENABLED, true)
            .await;
    let export_m3u_play = super::state::runtime_bool_setting(
        &state.db,
        super::state::KEY_EXPORT_M3U_PLAY_ENABLED,
        true,
    )
    .await;
    let export_json =
        super::state::runtime_bool_setting(&state.db, super::state::KEY_EXPORT_JSON_ENABLED, true)
            .await;
    let export_json_play = super::state::runtime_bool_setting(
        &state.db,
        super::state::KEY_EXPORT_JSON_PLAY_ENABLED,
        true,
    )
    .await;
    let export_txt =
        super::state::runtime_bool_setting(&state.db, super::state::KEY_EXPORT_TXT_ENABLED, true)
            .await;
    let export_txt_play = super::state::runtime_bool_setting(
        &state.db,
        super::state::KEY_EXPORT_TXT_PLAY_ENABLED,
        true,
    )
    .await;
    let export_label_enabled =
        super::state::runtime_bool_setting(&state.db, super::state::KEY_EXPORT_LABEL_ENABLED, true)
            .await;
    let export_label_template =
        super::state::runtime_string_setting(&state.db, super::state::KEY_EXPORT_LABEL_TEMPLATE)
            .await
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| super::state::DEFAULT_EXPORT_LABEL_TEMPLATE.to_string());
    // EPG/logos runtime config + next scheduled fetch preview.
    let epg_cfg = state.epg_runtime_cfg();
    let epg_next_run = crate::epg_scheduler::next_run_ms(&epg_cfg);
    json!({
        "source_policy_enabled": state.app_settings.is_source_policy_enabled(),
        "import_group_enabled": state.app_settings.is_import_group_enabled(),
        "source_follow_enabled": state.app_settings.is_source_follow_enabled(),
        "export_m3u_enabled": export_m3u,
        "export_m3u_play_enabled": export_m3u_play,
        "export_json_enabled": export_json,
        "export_json_play_enabled": export_json_play,
        "export_txt_enabled": export_txt,
        "export_txt_play_enabled": export_txt_play,
        "export_label_enabled": export_label_enabled,
        "export_label_template": export_label_template,
        "watchdog": {
            "poll_interval_ms": wd_poll,
            "no_data_polls": wd_polls,
            "switch_cooldown_ms": wd_cool,
        },
        "failover": {
            "switch_cooldown_ms": fb_switch,
            "circuit_breaker_max_failures": fb_max,
            "circuit_breaker_cooldown_secs": fb_cool,
            "allow_supplement_failover": fb_allow_supplement,
            "allow_cross_operator_failover": fb_allow_cross_operator,
        },
        "epg": {
            "enabled": epg_cfg.enabled,
            "fetch_times": epg_cfg.fetch_times,
            "next_run_ms": epg_next_run,
            "prefetch_days": epg_cfg.prefetch_days,
            "retention_days": epg_cfg.retention_days,
            "past_days": epg_cfg.past_days,
            "failure_cooldown_min": epg_cfg.failure_cooldown_min,
            "max_levenshtein_distance": epg_cfg.max_levenshtein_distance,
            "fts5_tokenizer": epg_cfg.fts5_tokenizer,
            "logo": {
                // Independent from `enabled`: the console shows two switches.
                "enabled": epg_cfg.logo.enabled,
                "mode": epg_cfg.logo.mode,
                "dir": epg_cfg.logo.dir,
                "batch_concurrency": epg_cfg.logo.batch_concurrency,
                "request_timeout_ms": epg_cfg.logo.request_timeout_ms,
                "retry_times": epg_cfg.logo.retry_times,
                "max_bytes": epg_cfg.logo.max_bytes,
            },
        },
        "logging": {
            "level": lv,
        },
    })
}

#[cfg(test)]
mod admin_token_pair_tests {
    use super::resolve_admin_token;

    /// `off` is the default and needs no token; a blank mode normalises to it.
    #[test]
    fn off_needs_no_token() {
        let (mode, token) = resolve_admin_token("off", None, None).expect("off is always valid");
        assert_eq!(mode, "off");
        assert!(token.is_none());
        let (mode, _) = resolve_admin_token("", None, None).expect("blank means off");
        assert_eq!(mode, "off");
    }

    /// Switching the gate on with no token anywhere is exactly the state that
    /// makes the next boot fail, so it must be refused — but a token already in
    /// the file is enough for a mode-only change.
    #[test]
    fn switching_on_needs_a_token_from_somewhere() {
        assert!(resolve_admin_token("write", None, None).is_err());
        assert!(resolve_admin_token("all", Some("   "), None).is_err());
        let (mode, token) =
            resolve_admin_token("write", None, Some("s3cret-1")).expect("file token counts");
        assert_eq!(mode, "write");
        assert!(token.is_none(), "an unchanged token must not be rewritten");
        let (mode, token) =
            resolve_admin_token("all", Some("newtoken1"), None).expect("presented token counts");
        assert_eq!(mode, "all");
        assert_eq!(token.as_deref(), Some("newtoken1"));
    }

    /// The token is range-checked and trimmed, and must stay free of whitespace
    /// because the `OMNITOKEN/<token>` carrier ends at the first blank.
    #[test]
    fn presented_token_is_checked_and_trimmed() {
        assert!(resolve_admin_token("write", Some("short"), None).is_err());
        assert!(resolve_admin_token("write", Some("has space"), None).is_err());
        let long = "x".repeat(129);
        assert!(resolve_admin_token("write", Some(&long), None).is_err());
        let (_, token) = resolve_admin_token("write", Some("  padded-token  "), None)
            .expect("twelve characters after trimming is fine");
        assert_eq!(token.as_deref(), Some("padded-token"));
    }

    #[test]
    fn unknown_mode_is_rejected() {
        assert!(resolve_admin_token("sometimes", None, Some("s3cret-1")).is_err());
    }
}

#[cfg(test)]
mod unicast_source_match_tests {
    use super::*;
    use omni_core_logic::channel_manager::Channel;

    fn channel_with(url: &str) -> Channel {
        let mut c = Channel::new(1, "Test".into());
        c.add_source("src".into(), url.into(), 0);
        c
    }

    #[test]
    fn http_source_without_explicit_port_matches_normalized_authority() {
        let c = channel_with("http://Example.COM/live/stream.ts");
        // The proxy normalizes its authority to `host:80`; the matcher does the
        // same for the library URL, so the source is recognised at connect time.
        assert_eq!(
            match_unicast_source_in(std::slice::from_ref(&c), "example.com:80", "/live/stream.ts")
                .map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
        // An un-normalized request authority is accepted as well.
        assert_eq!(
            match_unicast_source_in(&[c], "EXAMPLE.com", "/live/stream.ts")
                .map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
    }

    #[test]
    fn userinfo_and_quality_suffix_do_not_break_source_matching() {
        let c = channel_with("http://user:pass@10.0.0.1:8080/a.ts$单播HD");
        assert_eq!(
            match_unicast_source_in(&[c], "10.0.0.1:8080", "/a.ts").map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
    }

    #[test]
    fn rtsp_source_matches_implicit_554_and_longest_path_wins() {
        let mut c = Channel::new(1, "Test".into());
        c.add_source("short".into(), "rtsp://10.0.0.2/ch".into(), 0);
        c.add_source("long".into(), "rtsp://10.0.0.2/ch/sub".into(), 1);
        assert_eq!(
            match_unicast_source_in(&[c], "10.0.0.2:554", "/ch/sub").map(|(a, b, _)| (a, b)),
            Some((1, 1))
        );
    }
}

#[cfg(test)]
mod upstream_query_token_tests {
    use super::*;

    fn cfg() -> seek::SeekConfig<'static> {
        seek::SeekConfig {
            enabled: false,
            name: None,
            end_name: None,
            offset: None,
            default_timezone: None,
        }
    }

    #[test]
    fn stripped_admin_token_keeps_the_question_mark() {
        let (q, _) = upstream_query(Some("foo=1&admin_token=s3cret"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "?foo=1");
        let (q, _) = upstream_query(Some("admin_token=s3cret"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "");
        let (q, _) = upstream_query(Some("foo=1"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "?foo=1");
        let (q, _) = upstream_query(None, &cfg(), &HeaderMap::new());
        assert_eq!(q, "");
    }
}

#[cfg(test)]
mod upstream_forward_headers_tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).expect("header name"),
                axum::http::HeaderValue::from_str(v).expect("header value"),
            );
        }
        h
    }

    fn get<'a>(hs: &'a [(String, String)], name: &str) -> Option<&'a str> {
        hs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn count(hs: &[(String, String)], name: &str) -> usize {
        hs.iter().filter(|(k, _)| k == name).count()
    }

    #[test]
    fn session_credentials_are_not_forwarded() {
        let hs = upstream_forward_headers(
            &hm(&[
                ("referer", "http://portal/"),
                ("range", "npt=0-"),
                ("cookie", "token=abc"),
                ("authorization", "Basic c2VjcmV0"),
                ("proxy-authorization", "Basic cHJveHk="),
            ]),
            None,
            None,
        );
        assert_eq!(get(&hs, "referer"), Some("http://portal/"));
        assert_eq!(get(&hs, "range"), Some("npt=0-"));
        assert_eq!(get(&hs, "cookie"), None);
        assert_eq!(get(&hs, "authorization"), None);
        assert_eq!(get(&hs, "proxy-authorization"), None);
        // No UA from the player => engine default, plus a plain Accept.
        assert_eq!(get(&hs, "user-agent"), Some(upstream::DEFAULT_USER_AGENT));
        assert_eq!(get(&hs, "accept"), Some("*/*"));
    }

    #[test]
    fn player_ua_beats_engine_default() {
        let hs = upstream_forward_headers(&hm(&[("user-agent", "VLC/3.0")]), None, None);
        assert_eq!(get(&hs, "user-agent"), Some("VLC/3.0"));
        assert_eq!(count(&hs, "user-agent"), 1);
    }

    #[test]
    fn overrides_replace_instead_of_duplicating() {
        let hs = upstream_forward_headers(
            &hm(&[("user-agent", "VLC/3.0"), ("referer", "http://portal/")]),
            Some("Custom/9"),
            Some("http://forced/"),
        );
        assert_eq!(count(&hs, "user-agent"), 1);
        assert_eq!(get(&hs, "user-agent"), Some("Custom/9"));
        assert_eq!(count(&hs, "referer"), 1);
        assert_eq!(get(&hs, "referer"), Some("http://forced/"));
    }

    #[test]
    fn blank_overrides_count_as_unset() {
        let hs = upstream_forward_headers(&hm(&[("user-agent", "VLC/3.0")]), Some("   "), Some(""));
        assert_eq!(get(&hs, "user-agent"), Some("VLC/3.0"));
        assert!(get(&hs, "referer").is_none());
    }

    #[test]
    fn hop_by_hop_and_internal_headers_never_reach_upstream() {
        let hs = upstream_forward_headers(
            &hm(&[
                ("host", "origin.example.com"),
                ("connection", "keep-alive"),
                ("accept-encoding", "gzip, br"),
                ("content-length", "42"),
                ("x-omni-peer", "10.0.0.1"),
            ]),
            None,
            None,
        );
        for key in [
            "host",
            "connection",
            "accept-encoding",
            "content-length",
            "x-omni-peer",
        ] {
            assert!(get(&hs, key).is_none(), "{key} must not be forwarded");
        }
    }

    #[test]
    fn header_values_cannot_inject_a_new_line() {
        assert_eq!(sanitize_header_value("a\r\nX-Evil: 1"), "a  X-Evil: 1");
        assert_eq!(sanitize_header_value("  v  "), "v");
    }

    #[test]
    fn upstream_redirects_come_back_through_the_proxy() {
        // Absolute operator URL → engine path (the player cannot reach the
        // operator's network, so handing this out verbatim breaks the channel).
        assert_eq!(
            rewrite_redirect_location(
                "http://124.232.231.172:8089/000000002000/index.m3u8?x=1",
                "124.232.231.172:8089"
            ),
            "/http/124.232.231.172:8089/000000002000/index.m3u8?x=1"
        );
        // Root-relative Location keeps the upstream authority.
        assert_eq!(
            rewrite_redirect_location("/other/index.m3u8", "10.0.0.5:8080"),
            "/http/10.0.0.5:8080/other/index.m3u8"
        );
        // https:// and odd shapes are handed through (no TLS proxy exists).
        assert_eq!(
            rewrite_redirect_location("https://cdn.example/x.ts", "10.0.0.5:8080"),
            "https://cdn.example/x.ts"
        );
        assert_eq!(
            rewrite_redirect_location("segment1.ts", "10.0.0.5:8080"),
            "segment1.ts"
        );
    }
}

#[cfg(test)]
#[cfg(test)]
mod seek_profile_tests {
    use super::interface_id_from_owner;

    /// P1-2: only `interface:<id>` owners map to an interface profile; manual
    /// and malformed owner labels fall back to the global settings.
    #[test]
    fn interface_owner_maps_to_interface_id() {
        assert_eq!(interface_id_from_owner("interface:3"), Some(3));
        assert_eq!(interface_id_from_owner(" Interface:12 "), Some(12));
        assert_eq!(interface_id_from_owner("interface:0"), None);
        assert_eq!(interface_id_from_owner("interface:abc"), None);
        assert_eq!(interface_id_from_owner("manual:abc"), None);
        assert_eq!(interface_id_from_owner(""), None);
    }
}

mod import_scope_tests {
    use super::*;

    #[test]
    fn supplement_aliases_are_conservative_and_never_guess_similar_names() {
        let canonical = |raw: &str| supplement_name_aliases(raw).into_iter().next().unwrap();
        for raw in [
            "惠州综合",
            "惠州综合高清",
            "惠州电视台综合频道",
            "惠州广播电视台综合频道高清",
        ] {
            assert_eq!(canonical(raw), "惠州综合", "{raw}");
        }
        assert_eq!(canonical("惠州公共频道"), "惠州公共");
        assert_eq!(canonical("惠州新闻综合频道"), "惠州新闻综合");
        // Spelling noise already understood by the engine does not merge a
        // different city or a different station.
        assert_eq!(canonical("惠州市综合"), "惠州市综合");
        assert_eq!(canonical("深圳公共频道"), "深圳公共");
        // CCTV keys retain their established family/episode identity.
        assert_eq!(
            supplement_name_aliases("CCTV-1综合高清"),
            vec!["CCTV1".to_string()]
        );
        assert_eq!(
            supplement_name_aliases("CCTV-5高清"),
            vec!["CCTV5".to_string()]
        );
        assert_eq!(
            supplement_name_aliases("CCTV-5+高清"),
            vec!["CCTV5+".to_string()]
        );
        assert!(!supplement_name_aliases("CCTV-5+高清").contains(&"CCTV5".to_string()));
        assert_eq!(canonical("CCTV-16 4K"), "CCTV164K");

        // Display-only differences are folded for comparison with the official
        // list, without removing meaningful variant qualifiers.
        assert_eq!(canonical("深圳卫视 4K"), "深圳卫视4k");
        assert_eq!(canonical("深圳卫视4k超高清"), "深圳卫视4k");
        assert_eq!(canonical("北京卫视 4K"), "北京卫视4k");
        for raw in [
            "广东卫视时移专用(广东卫视)",
            "IPTV魅力时尚",
            "CETV-4高清",
            "山东教育卫视",
            "金鹰纪实超清测试",
        ] {
            assert!(supplement_name_aliases(raw).len() > 1, "{raw}");
        }
        assert!(!supplement_name_aliases("IPTV1高清").contains(&"1".to_string()));
        // 4K descriptor variants fold to one 4K family, while 广东4K and
        // 广东卫视4K stay separate channels.
        assert_eq!(canonical("广东4K 宽色域AVS2(4k)"), "广东4k");
        assert_eq!(canonical("广东4K超高清 窄色域 30"), "广东4k");
        assert_eq!(canonical("广东卫视 25p 4K"), "广东卫视4k");
        assert_eq!(canonical("广东卫视4k超高清25p"), "广东卫视4k");
        assert_ne!(canonical("广东4K"), canonical("广东卫视4K"));
        // Non-4K quality variants share the base station alias.
        assert_eq!(canonical("湖南卫视超清"), "湖南卫视");
        assert_eq!(canonical("广东体育超清"), "广东体育");
        assert!(
            supplement_name_aliases("广东体育（深圳）").contains(&"广东体育（深圳）".to_string())
        );
        assert!(!supplement_name_aliases("广东体育（深圳）").contains(&"广东体育".to_string()));
    }

    #[test]
    fn supplement_clustering_merges_alias_variants_and_keeps_4k_stations_apart() {
        let text = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-name=\"IPTV魅力时尚\",魅力时尚\nhttp://a\n",
            "#EXTINF:-1 tvg-name=\"IPTV魅力时尚\",IPTV魅力时尚\nhttp://b\n",
            "#EXTINF:-1 tvg-name=\"CETV-4\",CETV-4高清\nhttp://c\n",
            "#EXTINF:-1 tvg-name=\"CETV4\",CETV4\nhttp://d\n",
            "#EXTINF:-1 tvg-name=\"山东教育\",山东教育\nhttp://e\n",
            "#EXTINF:-1 tvg-name=\"山东教育\",山东教育卫视\nhttp://f\n",
            "#EXTINF:-1,广东4K\nhttp://g\n",
            "#EXTINF:-1,广东4K超高清 窄色域 30\nhttp://h\n",
            "#EXTINF:-1,广东卫视 25p 4K\nhttp://i\n",
            "#EXTINF:-1,广东卫视4k超高清25p\nhttp://j\n",
            "#EXTINF:-1,湖南卫视超清\nhttp://k\n",
            "#EXTINF:-1,湖南卫视\nhttp://l\n",
            "#EXTINF:-1 tvg-name=\"睛彩\",睛彩篮球高清\nhttp://m\n",
            "#EXTINF:-1 tvg-name=\"睛彩\",睛彩竞技高清\nhttp://n\n",
            "#EXTINF:-1 tvg-name=\"CCTV-16\",CCTV-16 4K\nhttp://o\n",
            "#EXTINF:-1 tvg-name=\"CCTV-16\",CCTV-16高清\nhttp://p\n",
            "#EXTINF:-1,广东体育\nhttp://q\n",
            "#EXTINF:-1,广东体育超清\nhttp://r\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5体育\nhttp://s\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5+高清\nhttp://t\n",
            "#EXTINF:-1,CCTV-14少儿\nhttp://u\n",
            "#EXTINF:-1,CCTV-14高清\nhttp://v\n",
            "#EXTINF:-1,CCTV-14少儿频道\nhttp://w\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5＋体育高清-测试\nhttp://x\n"
        );
        let entries = crate::m3u_exporter::parse_m3u(text).unwrap();
        let keys = super::supplement_cluster_keys(&entries);
        assert_eq!(keys[0], keys[1], "IPTV prefix alias");
        assert_eq!(keys[2], keys[3], "CETV punctuation/quality variant");
        assert_eq!(keys[4], keys[5], "山东教育卫视 alias");
        assert_eq!(keys[6], keys[7], "广东4K descriptor variants");
        assert_eq!(keys[8], keys[9], "广东卫视4K descriptor variants");
        assert_eq!(keys[10], keys[11], "超清 merges into base channel");
        assert_ne!(keys[6], keys[8], "广东4K != 广东卫视4K");
        // Deterministic shortest alias keys match existing import_key values.
        assert_eq!(keys[0].as_deref(), Some("魅力时尚"));
        assert_eq!(keys[2].as_deref(), Some("cetv4"));
        assert_eq!(keys[6].as_deref(), Some("广东4k"));
        assert_eq!(keys[8].as_deref(), Some("广东卫视4k"));
        // A generic `tvg-name` (睛彩 / CCTV-16) must not fold distinct channels.
        assert_ne!(keys[12], keys[13], "睛彩篮球 != 睛彩竞技");
        assert_ne!(keys[14], keys[15], "CCTV-16 4K != CCTV-16");
        // 广东体育 quality variants fold into one channel.
        assert_eq!(keys[16], keys[17], "广东体育超清 merges into 广东体育");
        assert_eq!(keys[16].as_deref(), Some("广东体育"));
        // CCTV-5 and CCTV-5+ never merge, even when the playlist gives both a
        // generic `tvg-name="CCTV-5"`; the plus sign stays part of the key.
        assert_ne!(keys[18], keys[19], "CCTV-5 != CCTV-5+");
        assert_eq!(keys[18].as_deref(), Some("CCTV5"));
        assert_eq!(keys[19].as_deref(), Some("CCTV5+"));
        // All CCTV-14 spellings reduce to one identity.
        assert_eq!(keys[20], keys[21]);
        assert_eq!(keys[20], keys[22]);
        assert_eq!(keys[20].as_deref(), Some("CCTV14"));
        // The operator portal's full-width plus must stay on the 5+ identity.
        assert_eq!(keys[23], keys[19]);
        assert_eq!(keys[23].as_deref(), Some("CCTV5+"));
        assert_ne!(keys[23], keys[18]);
    }

    #[test]
    fn canonical_channel_key_handles_fetch_variants() {
        assert_eq!(canonical_channel_key("广东体育"), "广东体育");
        assert_eq!(canonical_channel_key("广东体育超清"), "广东体育");
        assert_ne!(canonical_channel_key("广东体育（深圳）"), "广东体育");
        assert_eq!(canonical_channel_key("广东4K"), "广东4k");
        assert_eq!(canonical_channel_key("广东4K超高清 窄色域 30"), "广东4k");
        assert_eq!(canonical_channel_key("广东卫视4k"), "广东卫视4k");
        assert_eq!(canonical_channel_key("广东卫视4k超高清25p"), "广东卫视4k");
        assert_ne!(
            canonical_channel_key("广东4K"),
            canonical_channel_key("广东卫视4k")
        );
        assert_eq!(canonical_channel_key("CCTV-5体育"), "CCTV5");
        assert_eq!(canonical_channel_key("CCTV-5高清"), "CCTV5");
        assert_eq!(canonical_channel_key("CCTV-5+高清"), "CCTV5+");
        assert_eq!(canonical_channel_key("CCTV-5+体育高清-测试"), "CCTV5+");
        assert_eq!(canonical_channel_key("CCTV-5＋体育高清-测试"), "CCTV5+");
        assert_ne!(
            canonical_channel_key("CCTV-5体育"),
            canonical_channel_key("CCTV-5+体育")
        );
        assert_eq!(canonical_channel_key("CCTV-14少儿"), "CCTV14");
        assert_eq!(canonical_channel_key("CCTV-14高清"), "CCTV14");
        assert_eq!(canonical_channel_key("CCTV-14少儿频道"), "CCTV14");
    }

    #[tokio::test]
    async fn official_refresh_normalizes_variants_and_collapses_old_duplicate_rows() {
        use omni_core_logic::settings::Settings;
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!(
            "omni-import-norm-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" group-title=\"体育频道\",广东体育\n",
                "rtp://239.8.0.1:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV-14少儿\" group-title=\"少儿频道\",CCTV-14少儿\n",
                "rtp://239.8.0.2:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        // Reproduce the duplicate rows a pre-fix official capture left behind:
        // same station under a variant spelling, with only official sources.
        for (channel_id, name, number, tvg) in [
            ("ch_100", "广东体育超清", 100, "广东体育超清"),
            ("ch_101", "CCTV-14高清", 101, "CCTV-14高清"),
        ] {
            let source: String =
                sqlx::query_scalar("SELECT sources FROM logical_channels WHERE name = ?")
                    .bind(if name.starts_with("广东") {
                        "广东体育"
                    } else {
                        "CCTV-14少儿"
                    })
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
            sqlx::query(
                "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source, group_name, import_key)
                 VALUES (?, ?, ?, ?, ?, 0, '旧分组', ?)",
            )
            .bind(channel_id)
            .bind(name)
            .bind(number)
            .bind(tvg)
            .bind(&source)
            .bind(tvg)
            .execute(&state.db)
            .await
            .unwrap();
        }

        // Next official capture: canonical tvg-id for each alias family.
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" tvg-name=\"广东体育\" group-title=\"体育频道\",广东体育\n",
                "rtp://239.8.0.3:5140\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" tvg-name=\"广东体育超清\" group-title=\"体育频道\",广东体育超清\n",
                "rtp://239.8.0.4:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV14\" tvg-name=\"CCTV-14少儿\" group-title=\"央视\",CCTV-14少儿\n",
                "rtp://239.8.0.5:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV14\" tvg-name=\"CCTV-14高清\" group-title=\"央视\",CCTV-14高清\n",
                "rtp://239.8.0.6:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();

        let rows: Vec<(String, String, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT name, COALESCE(group_name,''), epg_channel_id, sources, active_source
             FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "old variant rows collapse into their base channel"
        );
        let gd = rows.iter().find(|r| r.0 == "广东体育").unwrap();
        let gd_sources: Vec<Value> = serde_json::from_str(&gd.3).unwrap();
        assert_eq!(gd_sources.len(), 2, "both variant sources stay on 广东体育");
        assert_eq!(gd.1, "体育频道");
        assert!(!rows.iter().any(|r| r.0 == "广东体育超清"));
        let cctv = rows.iter().find(|r| r.0 == "CCTV-14少儿").unwrap();
        let cctv_sources: Vec<Value> = serde_json::from_str(&cctv.3).unwrap();
        assert_eq!(cctv_sources.len(), 2);
        assert_eq!(
            cctv.1, "央视",
            "CCTV-14 belongs to 央视 after the official refresh"
        );
        assert!(!rows.iter().any(|r| r.0 == "CCTV-14高清"));

        // Portal spellings: the clean descriptive name wins over bare
        // abbreviations (`CCTV-1综合` not `CCTV-1`, `CCTV-5+体育` not
        // `CCTV-5+`), and supplement display labels are normalized too.
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1\n",
                "rtp://239.8.0.7:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1综合\n",
                "rtp://239.8.0.8:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1高清4M\n",
                "rtp://239.8.0.9:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV5+\" group-title=\"央视\",CCTV-5+高清\n",
                "rtp://239.8.0.10:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV5+\" group-title=\"央视\",CCTV-5＋体育高清-测试\n",
                "rtp://239.8.0.11:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let names: Vec<String> = sqlx::query_scalar("SELECT name FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert!(names.iter().any(|n| n == "CCTV-1综合"), "{names:?}");
        assert!(names.iter().any(|n| n == "CCTV-5+体育"), "{names:?}");
        assert!(!names.iter().any(|n| n == "CCTV-1" || n == "CCTV-5+"));
        assert!(!names
            .iter()
            .any(|n| n.contains("高清") || n.contains("测试")));

        let supp_sz = manual_import_scope(Some("supplement"), Some("sz-list"), Some("sz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视4k超高清\n",
                "rtp://239.8.0.12:5140\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视 25p 4K\n",
                "http://cdn.example/live/sz4k\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视 4K\n",
                "rtsp://cdn.example/live/sz4k-rtsp\n"
            ))
            .unwrap(),
            Some("sz-list"),
            true,
            true,
            Some(&supp_sz),
        )
        .await
        .unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, COALESCE(sources,'[]') FROM logical_channels WHERE name LIKE '深圳卫视%'",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "all three 4K spellings converge: {rows:?}");
        assert_eq!(rows[0].0, "深圳卫视4K");
        let sz_sources: Vec<Value> = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(sz_sources.len(), 3);
        assert!(sz_sources
            .iter()
            .any(|s| s["url"] == "http://cdn.example/live/sz4k"));
        assert!(sz_sources
            .iter()
            .any(|s| s["url"] == "rtsp://cdn.example/live/sz4k-rtsp"));

        // Paid CCTV-network channels are 付费频道 after a normalize pass.
        for (name, group) in [
            ("快乐垂钓", "付费频道"),
            ("求索纪录", "付费频道"),
            ("天元围棋", "付费频道"),
            ("国学", "付费频道"),
        ] {
            assert_eq!(crate::iptv_interface::auto_group(name), group);
        }

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn supplement_row_matching_checks_name_epg_and_import_key() {
        assert!(supplement_row_matches(
            "惠州综合",
            Some("hzzh"),
            Some("hzzh"),
            "惠州电视台综合频道"
        ));
        assert!(supplement_row_matches(
            "广电地方台",
            Some("惠州综合高清"),
            None,
            "惠州电视台综合频道"
        ));
        assert!(supplement_row_matches(
            "广电地方台",
            None,
            Some("惠州公共频道"),
            "惠州公共"
        ));
        assert!(!supplement_row_matches(
            "深圳综合",
            Some("szzh"),
            Some("szzh"),
            "惠州综合"
        ));
        assert!(!supplement_row_matches("惠州教育", None, None, "惠州综合"));

        // Official rows with concise names match the community list's display
        // variants, while plus-numbered CCTV channels always stay separate.
        assert!(supplement_row_matches(
            "北京卫视4K",
            None,
            Some("北京卫视4k"),
            "北京卫视 4k"
        ));
        assert!(supplement_row_matches(
            "广东卫视时移专用",
            None,
            Some("广东卫视时移专用"),
            "广东卫视时移专用(广东卫视)"
        ));
        assert!(supplement_row_matches(
            "魅力时尚",
            None,
            Some("魅力时尚"),
            "iptv魅力时尚"
        ));
        assert!(supplement_row_matches(
            "CETV4",
            None,
            Some("cetv4"),
            "cetv-4"
        ));
        assert!(supplement_row_matches(
            "山东教育",
            None,
            Some("山东教育"),
            "山东教育卫视"
        ));
        assert!(supplement_row_matches(
            "金鹰纪实",
            None,
            Some("金鹰纪实"),
            "金鹰纪实超清测试"
        ));
        assert!(!supplement_row_matches(
            "CCTV-5体育",
            Some("CCTV5"),
            Some("CCTV5"),
            "CCTV5+"
        ));
        assert!(!supplement_row_matches(
            "CCTV-5+",
            Some("CCTV5+"),
            Some("CCTV5+"),
            "CCTV5"
        ));
        assert!(!supplement_row_matches(
            "广东体育",
            None,
            Some("广东体育"),
            "广东体育（深圳）"
        ));
        assert!(supplement_row_matches(
            "广东4K",
            None,
            Some("广东4k"),
            "广东4K 宽色域AVS2(4k)"
        ));
        assert!(!supplement_row_matches(
            "广东4K",
            None,
            Some("广东4k"),
            "广东卫视4K"
        ));
        assert!(supplement_row_matches(
            "湖南卫视",
            None,
            Some("湖南卫视"),
            "湖南卫视超清"
        ));
    }

    #[test]
    fn supplement_region_gate_excludes_another_regions_exclusive_source() {
        let json = |items: Vec<Value>| serde_json::to_string(&items).unwrap();
        assert!(supplement_row_region_compatible(
            &json(vec![json!({})]),
            "HZ"
        ));
        assert!(supplement_row_region_compatible(
            &json(vec![json!({"region": "global"}), json!({"region": "hz"})]),
            "HZ"
        ));
        assert!(!supplement_row_region_compatible(
            &json(vec![json!({"region": "FS"}), json!({"region": "GZ"})]),
            "HZ"
        ));
        assert!(!supplement_row_region_compatible("not-json", "HZ"));
    }

    #[test]
    fn only_the_owning_snapshot_may_refresh_a_source() {
        let official = ImportScope::normalized("Official", "Interface:One", "sz");
        let source = |domain: &str, role: &str, owner: &str| json!({"id": 1, "url": "rtp://239.253.43.71:5146", "domain": domain, "role": role, "owner": owner});
        let owned = source("iptv-one", "official", "interface:one");
        assert!(owned_by_scope(&owned, &official, "iptv-one"));
        // Same owner survives a domain rename: ownership is the stable
        // interface snapshot, not the mutable display label.
        assert!(owned_by_scope(&owned, &official, "iptv-two"));
        assert!(!owned_by_scope(
            &source("iptv-one", "supplement", "region-sz"),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(
            &source("iptv-one", "official", "interface:two"),
            &official,
            "iptv-one"
        ));
        // Untagged captures from older releases are adopted only by the
        // official importer on the very same non-empty domain.
        assert!(owned_by_scope(
            &json!({"domain": "iptv-one"}),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(
            &json!({"domain": "iptv-two"}),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(&json!({}), &official, ""));
    }

    #[test]
    fn durable_interface_owner_survives_label_changes_and_adopts_legacy_domain_owner() {
        let official = interface_import_scope(7, "hz");
        assert_eq!(official.owner, "interface:7");
        let canonical = json!({
            "domain": "old-label", "role": "official", "owner": "interface:7"
        });
        assert!(owned_by_scope(&canonical, &official, "renamed-label"));

        // Rows written before owners became stable used the mutable domain.
        let legacy = json!({
            "domain": "renamed-label", "role": "official", "owner": "interface:renamed-label"
        });
        assert!(owned_by_scope(&legacy, &official, "renamed-label"));
        assert!(!owned_by_scope(
            &legacy,
            &interface_import_scope(8, "hz"),
            "other-label"
        ));
        assert!(!owned_by_scope(
            &json!({"domain": "renamed-label", "role": "official", "owner": "interface:other"}),
            &official,
            "renamed-label"
        ));
        assert!(!owned_by_scope(
            &legacy,
            &ImportScope::normalized("supplement", "manual:legacy", "HZ"),
            "renamed-label"
        ));
    }

    #[tokio::test]
    async fn releasing_an_interface_prunes_only_its_sources_and_migrants_health() {
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-interface-release-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope_for_service(7, "official", "DG", "DG");
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
            "rtp://239.1.1.1:5140\n",
            "#EXTINF:-1 tvg-id=\"gdtv\" tvg-name=\"广东卫视\",广东卫视\n",
            "rtp://239.1.1.2:5140\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("dg-list"), Some("dg"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
                "rtp://239.9.9.9:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        // The same interface id in the supplement role owns a separate source
        // on the same channel. It must survive an official release, and its own
        // release must leave the foreign manual source untouched.
        let own_supplement = interface_import_scope_for_service(7, "supplement", "GZ", "DG");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
                "rtp://239.9.9.8:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&own_supplement),
        )
        .await
        .unwrap();
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT number, sources FROM logical_channels ORDER BY number")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(rows.len(), 2);
        let shared: Vec<Value> = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(shared.len(), 3);
        assert_eq!(shared[0]["owner"], "interface:7");
        assert_eq!(shared[0]["region"], "DG");
        assert_eq!(shared[0]["service_region"], "DG");
        assert_eq!(shared[1]["region"], "DG");
        assert_eq!(shared[1]["service_region"], "DG");
        let own_supplement_id = shared[2]["id"].as_u64().unwrap() as i64;
        let supplement_id = shared[1]["id"].as_u64().unwrap() as i64;
        assert_eq!(shared[2]["role"], "supplement");
        assert_eq!(shared[2]["owner"], "interface:7");
        assert_eq!(shared[2]["region"], "GZ");
        assert_eq!(
            shared[2]["service_region"], "DG",
            "a regional supplement records its origin separately from the account's service region"
        );
        sqlx::query(
            "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, 0, 0, 'old failure', 10, 'healthy', 20)",
        )
        .bind(rows[0].0)
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, 1, 1, NULL, 30, 'stale', 40)",
        )
        .bind(rows[0].0)
        .execute(&state.db)
        .await
        .unwrap();

        release_interface_sources(&state, 7, "iptv-7")
            .await
            .unwrap();
        let remaining: Vec<(i64, String, i64)> =
            sqlx::query_as("SELECT number, sources, active_source FROM logical_channels")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(remaining.len(), 1, "the interface-only channel is removed");
        let kept: Vec<Value> = serde_json::from_str(&remaining[0].1).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["url"], "rtp://239.9.9.9:5140");
        assert_eq!(kept[0]["role"], "supplement");
        assert_eq!(kept[0]["id"].as_i64().unwrap(), supplement_id);
        assert_eq!(kept[1]["url"], "rtp://239.9.9.8:5140");
        assert_eq!(kept[1]["role"], "supplement");
        assert_eq!(kept[1]["owner"], "interface:7");
        assert_eq!(kept[1]["id"].as_i64().unwrap(), own_supplement_id);
        assert_eq!(remaining[0].2, 0, "the surviving supplement becomes active");
        let health: Vec<(i64, i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT channel_id, source_index, ok, err, data_state FROM channel_source_status",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].0, rows[0].0);
        assert_eq!(health[0].1, 0, "health follows the surviving source id");
        assert_eq!(
            health[0].2, 1,
            "the removed interface failure is not inherited"
        );
        assert!(health[0].3.is_none());
        assert_eq!(health[0].4.as_deref(), Some("stale"));

        // Repeating release is harmless; re-enabling can never revive old rows.
        release_interface_sources(&state, 7, "iptv-7")
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(count, 1);
        release_interface_sources_for_role(&state, 7, "supplement", "iptv-7")
            .await
            .unwrap();
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        let kept: Vec<Value> = serde_json::from_str(&remaining[0].0).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["id"].as_i64().unwrap(), supplement_id);
        assert_eq!(kept[0]["url"], "rtp://239.9.9.9:5140");
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn supplement_matching_folds_aliases_but_respects_sources_regions_and_ambiguity() {
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-supplement-match-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official_hz = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"hzzh\" tvg-name=\"惠州综合\",惠州综合\n",
                "rtp://239.1.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"gdtv\" tvg-name=\"广东卫视\",广东卫视\n",
                "rtp://239.1.1.2:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official_hz),
        )
        .await
        .unwrap();
        let official_fs = interface_import_scope(8, "FS");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"fs-public\",公共频道\n",
                "rtp://239.1.1.3:5140\n"
            ))
            .unwrap(),
            Some("iptv-8"),
            true,
            true,
            Some(&official_fs),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1001\" tvg-name=\"惠州综合高清\",惠州综合高清\n",
                "rtp://239.2.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1002\" tvg-name=\"惠州电视台综合频道\",惠州电视台综合频道\n",
                "rtp://239.2.1.2:5140\n",
                "#EXTINF:-1 tvg-id=\"1003\",惠州公共频道\n",
                "rtp://239.2.1.3:5140\n"
            ))
            .unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let rows: Vec<(String, Option<String>, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT name, import_key, epg_channel_id, sources, active_source FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        // Two HZ official channels, one FS-only generic name, and one new HZ
        // supplement. The FS channel must not absorb the HZ supplement.
        assert_eq!(rows.len(), 4);
        let (_, _, _, mixed_json, active) = rows.iter().find(|row| row.0 == "惠州综合").unwrap();
        let mixed: Vec<Value> = serde_json::from_str(mixed_json).unwrap();
        assert_eq!(
            mixed.len(),
            3,
            "two supplement variants merge into one official channel"
        );
        assert_eq!(mixed[0]["role"], "official");
        assert_eq!(mixed[0]["url"], "rtp://239.1.1.1:5140");
        assert!(mixed[1..]
            .iter()
            .all(|source| source["role"] == "supplement"
                && source["region"] == "HZ"
                && source["owner"] == "manual:hz-list"));
        assert_eq!(
            *active, 0,
            "a supplement never displaces the official source"
        );
        let (_, import_key, epg, _, _) = rows.iter().find(|row| row.0 == "惠州公共频道").unwrap();
        assert_eq!(import_key.as_deref(), Some("惠州公共"));
        assert_eq!(
            epg.as_deref(),
            Some("惠州公共"),
            "new supplements use the canonical identity, not tvg-id 1003"
        );
        let (_, _, _, fs_json, _) = rows.iter().find(|row| row.0 == "公共频道").unwrap();
        let fs: Vec<Value> = serde_json::from_str(fs_json).unwrap();
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0]["region"], "FS");

        // Ordinary unscoped imports still group by tvg-id/name exactly as
        // before. Two deliberately different spellings remain two rows.
        let plain = ImportScope::normalized("manual", "manual:ambiguous", "");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1101\",惠州教育综合频道\n",
                "rtp://239.3.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1102\",惠州教育综合\n",
                "rtp://239.3.1.2:5140\n"
            ))
            .unwrap(),
            Some("plain-list"),
            true,
            true,
            Some(&plain),
        )
        .await
        .unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(before, 6);
        let ambiguous = manual_import_scope(Some("supplement"), Some("hz-ambiguous"), Some("hz"))
            .unwrap()
            .unwrap();
        let error = run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1201\",惠州少儿高清\n",
                "rtp://239.4.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1202\",惠州教育综合高清\n",
                "rtp://239.4.1.2:5140\n"
            ))
            .unwrap(),
            Some("hz-ambiguous"),
            true,
            true,
            Some(&ambiguous),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("Ambiguous supplement channel '惠州教育综合'"),
            "{error}"
        );
        assert!(error.contains("resolve the ambiguity"), "{error}");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            after, before,
            "ambiguity rejects the whole import before writing any channel"
        );
        let leaked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logical_channels WHERE sources LIKE '%239.4.%'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(leaked, 0);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn provenance_is_emitted_and_official_precedes_supplement_and_manual() {
        let scope = ImportScope::normalized("official", "interface:one", "sz");
        let value = source_json(
            1,
            "source".into(),
            "rtp://239.1.1.1:5140",
            1,
            "IPTV-One",
            None,
            Some(&scope),
        );
        assert_eq!(value["domain"], "iptv-one");
        assert_eq!(value["role"], "official");
        assert_eq!(value["owner"], "interface:one");
        assert_eq!(value["region"], "SZ");
        assert_eq!(value["service_region"], "SZ");
        let account = interface_import_scope_for_service(9, "official", "gz", "dg");
        let value = source_json(
            1,
            "source".into(),
            "rtp://239.1.1.2:5140",
            1,
            "IPTV-One",
            None,
            Some(&account),
        );
        assert_eq!(value["region"], "GZ");
        assert_eq!(value["service_region"], "DG");
        let mut list = vec![
            json!({"role": "manual"}),
            json!({"role": "supplement"}),
            value,
        ];
        list.sort_by_key(|v| source_role_rank(v));
        assert_eq!(source_role_rank(&list[0]), 0);
        assert_eq!(source_role_rank(&list[1]), 1);
        assert_eq!(source_role_rank(&list[2]), 2);
    }

    #[test]
    fn manual_regional_imports_are_supplements_and_cannot_claim_official() {
        assert!(manual_import_scope(None, Some("iptv"), None)
            .unwrap()
            .is_none());
        let s = manual_import_scope(Some("supplement"), Some("sz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (s.role.as_str(), s.owner.as_str(), s.region.as_str()),
            ("supplement", "manual:sz-list", "HZ")
        );
        assert_eq!(
            s.service_region, "HZ",
            "manual supplements default to their own origin region"
        );
        assert_eq!(
            manual_import_scope(None, None, Some("sz"))
                .unwrap()
                .unwrap()
                .owner,
            "manual:default"
        );
        assert!(manual_import_scope(Some("official"), Some("iptv"), Some("hz")).is_err());
        assert!(manual_import_scope(Some("supplement"), None, None).is_err());
        assert!(manual_import_scope(None, None, Some("bad region")).is_err());
    }

    #[test]
    fn duplicate_cleanup_never_deletes_foreign_or_legacy_sources() {
        let scope = ImportScope::normalized("official", "interface:one", "hz");
        let own =
            json!({"url": "rtp://239.1.1.1:5140", "role": "official", "owner": "interface:one"});
        let manual = json!({"url": "rtp://239.1.1.2:5140"});
        let other =
            json!({"url": "rtp://239.1.1.3:5140", "role": "official", "owner": "interface:two"});
        let json = |items: Vec<Value>| serde_json::to_string(&items).unwrap();
        assert!(surplus_is_owned_by_scope(
            &json(vec![own.clone()]),
            &scope,
            "iptv-one"
        ));
        assert!(surplus_is_owned_by_scope("[]", &scope, "iptv-one"));
        assert!(!surplus_is_owned_by_scope(
            &json(vec![own.clone(), manual]),
            &scope,
            "iptv-one"
        ));
        assert!(!surplus_is_owned_by_scope(
            &json(vec![other]),
            &scope,
            "iptv-one"
        ));
        assert!(!surplus_is_owned_by_scope("not-json", &scope, "iptv-one"));
    }
}

#[cfg(test)]
mod failover_policy_settings_tests {
    use super::{apply_failover_policy_flags, FailoverConfig, Value};

    #[test]
    fn policy_flags_default_off_and_round_trip_independently() {
        let mut cfg = FailoverConfig::default();
        assert!(!cfg.allow_supplement_failover);
        assert!(!cfg.allow_cross_operator_failover);

        let only_supplement: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":true}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            only_supplement.as_object().unwrap()
        ));
        assert!(cfg.allow_supplement_failover);
        assert!(!cfg.allow_cross_operator_failover);

        let only_cross: Value =
            serde_json::from_str(r#"{"allow_cross_operator_failover":true}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            only_cross.as_object().unwrap()
        ));
        assert!(cfg.allow_supplement_failover);
        assert!(cfg.allow_cross_operator_failover);

        let disabled: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":false}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            disabled.as_object().unwrap()
        ));
        assert!(!cfg.allow_supplement_failover);
        assert!(cfg.allow_cross_operator_failover);

        let invalid: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":"yes"}"#).unwrap();
        assert!(!apply_failover_policy_flags(
            &mut cfg,
            invalid.as_object().unwrap()
        ));
    }
}

#[cfg(test)]
mod source_rewrite_identity_tests {
    use super::*;
    use omni_core_logic::channel_manager::ChannelSource;

    fn source(id: u32, url: &str, role: &str, owner: &str, region: &str) -> ChannelSource {
        let mut s = ChannelSource::new(id, format!("source-{id}"), url.into(), id as u8);
        s.role = role.into();
        s.owner = owner.into();
        s.region = region.into();
        s
    }

    #[test]
    fn surviving_urls_keep_ids_and_active_identity_when_reordered() {
        let old = vec![
            source(7, "rtp://239.1.1.1:5140", "official", "interface:one", "HZ"),
            source(4, "rtp://239.1.1.2:5140", "supplement", "manual:hz", "HZ"),
        ];
        let urls = vec![
            "rtp://239.1.1.2:5140".to_string(),
            "rtp://239.1.1.9:5140".to_string(),
            "rtp://239.1.1.1:5140".to_string(),
        ];
        let (ids, active) = plan_rewritten_source_identity(&old, 0, &urls);
        assert_eq!(
            ids,
            vec![4, 8, 7],
            "fresh ids never collide with surviving ids"
        );
        assert_eq!(active, 2, "the active URL moved to position two");
    }

    #[test]
    fn removed_active_falls_back_without_inheriting_another_sources_health() {
        let old = vec![
            source(7, "rtp://239.1.1.1:5140", "official", "interface:one", "HZ"),
            source(4, "rtp://239.1.1.2:5140", "manual", "manual", ""),
        ];
        let (ids, active) =
            plan_rewritten_source_identity(&old, 1, &["rtp://239.1.1.1:5140".to_string()]);
        assert_eq!(ids, vec![7]);
        assert_eq!(active, 0);

        let (duplicate_ids, _) = plan_rewritten_source_identity(
            &old,
            0,
            &[
                "rtp://239.1.1.1:5140".to_string(),
                "rtp://239.1.1.1:5140".to_string(),
            ],
        );
        assert_eq!(
            duplicate_ids,
            vec![7, 8],
            "duplicate URLs are distinct sources"
        );
    }

    #[test]
    fn editorial_rewrite_preserves_provenance_and_labels_only_new_entries_manual() {
        let official = source(
            1,
            "rtp://239.1.1.1:5140",
            "official",
            "interface:iptv-1",
            "HZ",
        );
        let mut official = official;
        official.service_region = "DG".into();
        let scope = rewritten_source_scope(Some(&official)).unwrap();
        assert_eq!(
            (
                scope.role.as_str(),
                scope.owner.as_str(),
                scope.region.as_str()
            ),
            ("official", "interface:iptv-1", "HZ")
        );
        assert_eq!(scope.service_region, "DG");
        let mut legacy_region =
            ChannelSource::new(3, "legacy-region".into(), "rtp://239.1.1.3:5140".into(), 3);
        legacy_region.service_region = "DG".into();
        assert_eq!(
            rewritten_source_scope(Some(&legacy_region))
                .unwrap()
                .service_region,
            "DG"
        );

        let legacy = ChannelSource::new(2, "legacy".into(), "rtp://239.1.1.2:5140".into(), 2);
        assert!(
            rewritten_source_scope(Some(&legacy)).is_none(),
            "legacy remains untagged instead of being reassigned"
        );
        let added = rewritten_source_scope(None).unwrap();
        assert_eq!(
            (
                added.role.as_str(),
                added.owner.as_str(),
                added.region.as_str()
            ),
            ("manual", "manual", "")
        );
    }

    #[tokio::test]
    async fn metadata_locks_survive_official_refresh_until_explicitly_released() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-meta-locks-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        let import = |playlist: String| {
            let state = state.clone();
            let official = official.clone();
            async move {
                run_m3u_import(
                    &state,
                    parse_m3u(&playlist).unwrap(),
                    Some("iptv-7"),
                    true,
                    true,
                    Some(&official),
                )
                .await
                .unwrap();
            }
        };
        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/old.png\" group-title=\"官方组\",官方频道\n",
            "rtp://239.1.1.1:5140\n"
        ).to_string()).await;
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '官方频道'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        sqlx::query(
            "UPDATE logical_channels SET name = '我的频道', group_name = '旧分组', logo = 'http://custom/logo.png', epg_channel_id = 'custom.epg', meta_locks = '[\"logo\",\"name\",\"tvg_id\"]' WHERE number = ?",
        )
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();

        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/new.png\" group-title=\"新官方组\",新官方名\n",
            "rtp://239.1.1.2:5140\n"
        ).to_string()).await;
        let row: (String, Option<String>, Option<String>, Option<String>, String, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks, sources FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row.0, "我的频道");
        assert_eq!(
            row.1.as_deref(),
            Some("新官方组"),
            "an unlocked group is still refreshed"
        );
        assert_eq!(row.2.as_deref(), Some("http://custom/logo.png"));
        assert_eq!(row.3.as_deref(), Some("custom.epg"));
        assert_eq!(row.4, "[\"logo\",\"name\",\"tvg_id\"]");
        let sources: Vec<Value> = serde_json::from_str(&row.5).unwrap();
        assert_eq!(
            sources[0]["url"], "rtp://239.1.1.2:5140",
            "official source transport still refreshes"
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "unlock_meta": ["name"] })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/newer.png\" group-title=\"更新官方组\",更新官方名\n",
            "rtp://239.1.1.3:5140\n"
        ).to_string()).await;
        let row: (String, Option<String>, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row.0, "更新官方名",
            "released name follows the official snapshot again"
        );
        assert_eq!(row.1.as_deref(), Some("更新官方组"));
        assert_eq!(row.2.as_deref(), Some("http://custom/logo.png"));
        assert_eq!(row.3.as_deref(), Some("custom.epg"));
        assert_eq!(row.4, "[\"logo\",\"tvg_id\"]");

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn supplement_respects_metadata_locks_even_when_fields_are_empty() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-supplement-meta-locks-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-name=\"惠州综合\" tvg-logo=\"http://official/hz.png\" group-title=\"官方组\",惠州综合\n",
                "rtp://239.1.1.1:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '惠州综合'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        // The user deliberately cleared optional fields and locked them. An
        // explicit lock must protect the empty value just like a custom value.
        sqlx::query(
            "UPDATE logical_channels SET group_name = NULL, logo = NULL, epg_channel_id = NULL, meta_locks = '[\"group\",\"logo\",\"tvg_id\"]' WHERE number = ?",
        )
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"1001\" tvg-logo=\"http://supp/logo.png\" group-title=\"补全组\",惠州综合高清\n",
            "rtp://239.9.1.1:5140\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let row: (String, Option<String>, Option<String>, Option<String>, String, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks, sources FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row.0, "惠州综合",
            "the official name was non-empty and stays"
        );
        assert_eq!(
            row.1, None,
            "a locked empty group is not filled by a supplement"
        );
        assert_eq!(
            row.2, None,
            "a locked empty logo is not filled by a supplement"
        );
        assert_eq!(
            row.3, None,
            "a locked empty EPG id is not filled by a supplement"
        );
        let sources: Vec<Value> = serde_json::from_str(&row.5).unwrap();
        assert_eq!(
            sources.len(),
            2,
            "the supplement still contributes its stream"
        );
        assert_eq!(sources[1]["role"], "supplement");
        assert_eq!(sources[1]["url"], "rtp://239.9.1.1:5140");

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "unlock_meta": ["group", "logo", "tvg_id"] })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let row: (String, Option<String>, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row.0, "惠州综合");
        assert_eq!(
            row.1.as_deref(),
            Some("补全组"),
            "released empty fields can be filled"
        );
        assert_eq!(row.2.as_deref(), Some("http://supp/logo.png"));
        assert_eq!(
            row.3.as_deref(),
            Some("惠州综合"),
            "a supplement still uses its canonical EPG identity"
        );
        assert_eq!(row.4, "[]");

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn metadata_lock_wire_format_accepts_only_known_fields() {
        assert_eq!(
            decode_meta_locks("[\"tvg_id\",\"bogus\",\"name\",\"name\"]"),
            vec!["name", "tvg_id"]
        );
        assert!(
            decode_meta_locks("[42]").is_empty(),
            "a malformed old value must not block refreshes"
        );
        assert!(decode_meta_locks("not json").is_empty());
        assert_eq!(
            encode_meta_locks(&["tvg_id".into(), "name".into(), "tvg_id".into()]),
            "[\"name\",\"tvg_id\"]"
        );
    }

    #[test]
    fn fcc_summary_and_legacy_owner_are_scoped_per_source() {
        let a = "rtp://239.1.1.1:5140?fcc=183.59.168.166:8027";
        let b = "rtp://239.2.1.1:5140?fcc=183.59.174.45:8128";
        let plain = "rtp://239.3.1.1:5140";
        assert_eq!(shared_multicast_fcc_label([a, a]), "183.59.168.166:8027");
        assert_eq!(
            shared_multicast_fcc_label([a, b]),
            "",
            "different servers have no shared summary"
        );
        assert_eq!(
            shared_multicast_fcc_label([a, plain]),
            "183.59.168.166:8027"
        );
        assert_eq!(shared_multicast_fcc_label([plain]), "");
        assert_eq!(
            shared_multicast_fcc_label(["http://example/a?fcc=1.2.3.4:5140"]),
            "",
            "a unicast HTTP query is not a multicast FCC summary"
        );
        let source = |role: &str, owner: &str, region: &str| {
            let mut source =
                omni_core_logic::channel_manager::ChannelSource::new(1, "x".into(), a.into(), 0);
            source.role = role.into();
            source.owner = owner.into();
            source.region = region.into();
            source
        };
        assert_eq!(
            source_fcc_owner_scope(&source("official", "interface:7", "HZ")),
            ("official".into(), "interface:7".into(), "hz".into())
        );
        assert_eq!(
            source_fcc_owner_scope(&source("supplement", "manual:hz-list", "HZ")),
            ("supplement".into(), "manual:hz-list".into(), "hz".into())
        );
        assert_eq!(
            source_fcc_owner_scope(&source("", "", "")),
            ("manual".into(), "manual".into(), String::new()),
            "legacy untagged manual sources share the explicit manual owner"
        );
    }

    #[tokio::test]
    async fn fcc_stays_on_each_source_and_legacy_restamp_rejects_mixed_owners() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-fcc-sources-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let fcc_a = "183.59.168.166:8027";
        let fcc_b = "183.59.174.45:8128";
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(&format!(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"hzzh\",惠州综合\nrtp://239.1.1.1:5140?fcc={fcc_a}\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(&format!(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"1001\",惠州综合高清\nrtp://239.2.1.1:5140?fcc={fcc_b}\n"
            ))
            .unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '惠州综合'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let stored = || async {
            sqlx::query_as::<_, (Option<String>, String)>(
                "SELECT fcc_server, sources FROM logical_channels WHERE number = ?",
            )
            .bind(id)
            .fetch_one(&state.db)
            .await
            .unwrap()
        };
        let source_urls = |raw: &str| -> Vec<String> {
            serde_json::from_str::<Vec<Value>>(raw)
                .unwrap()
                .into_iter()
                .map(|v| v["url"].as_str().unwrap().to_string())
                .collect()
        };
        let (summary, raw) = stored().await;
        assert_eq!(
            summary.as_deref(),
            Some(""),
            "different source FCCs cannot share a channel summary"
        );
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| super::super::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b]
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "group": "刷新后的分组" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let (summary, raw) = stored().await;
        assert_eq!(summary.as_deref(), Some(""));
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| super::super::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b],
            "an ordinary PATCH must leave each source's own FCC untouched"
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "fcc_server": "203.0.113.9:8027" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (summary, raw) = stored().await;
        assert_eq!(
            summary.as_deref(),
            Some(""),
            "a rejected legacy write must not change the summary"
        );
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| super::super::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b],
            "a rejected legacy write must not restamp either owner"
        );

        // Legacy single-owner manual channels keep the explicit write contract,
        // including clearing every multicast fcc when the user sends "".
        let plain = ImportScope::normalized("manual", "manual:single", "");
        run_m3u_import(
            &state,
            parse_m3u(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"manual-one\",单来源频道\nrtp://239.3.1.1:5140\n",
            )
            .unwrap(),
            Some("manual-one"),
            true,
            true,
            Some(&plain),
        )
        .await
        .unwrap();
        let plain_id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '单来源频道'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let response = update_channel_meta(
            State(state.clone()),
            Path(plain_id as u32),
            Json(json!({ "fcc_server": "203.0.113.10:8027" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let plain_row: (Option<String>, String) =
            sqlx::query_as("SELECT fcc_server, sources FROM logical_channels WHERE number = ?")
                .bind(plain_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(plain_row.0.as_deref(), Some("203.0.113.10:8027"));
        assert_eq!(
            source_urls(&plain_row.1),
            vec!["rtp://239.3.1.1:5140?fcc=203.0.113.10:8027"]
        );
        let response = update_channel_meta(
            State(state.clone()),
            Path(plain_id as u32),
            Json(json!({ "fcc_server": "" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let plain_row: (Option<String>, String) =
            sqlx::query_as("SELECT fcc_server, sources FROM logical_channels WHERE number = ?")
                .bind(plain_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(plain_row.0.as_deref().unwrap_or(""), "");
        assert_eq!(source_urls(&plain_row.1), vec!["rtp://239.3.1.1:5140"]);

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn manual_logo_edit_invalidates_only_a_changed_logo_registry_row() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-logo-edit-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let id = 42_i64;
        let old_logo = "http://provider.example/old.png";
        let new_logo = "http://manual.example/new.png";
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, logo) VALUES ('ch_42', '测试频道', ?, ?)",
        )
        .bind(id)
        .bind(old_logo)
        .execute(&state.db)
        .await
        .unwrap();

        let seed_registry = || async {
            sqlx::query(
                "INSERT OR REPLACE INTO logo_registry (channel_pk, std_key, status, src_url, bytes) \
                 VALUES (?, '测试频道', 'ok', ?, 123)",
            )
            .bind(id)
            .bind(old_logo)
            .execute(&state.db)
            .await
            .unwrap();
        };
        let registry_rows = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM logo_registry WHERE channel_pk = ?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap()
        };
        let logo_column = || async {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT logo FROM logical_channels WHERE number = ?",
            )
            .bind(id)
            .fetch_one(&state.db)
            .await
            .unwrap()
        };

        // Editing another field must not throw away a healthy registry row.
        seed_registry().await;
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "group": "测试分组" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(registry_rows().await, 1);

        // Resending the same logo (as the full metadata form does) is not a change.
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": old_logo })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(registry_rows().await, 1);
        assert_eq!(logo_column().await.as_deref(), Some(old_logo));

        // A real logo edit clears the stale derived row so the next logo pass
        // re-evaluates the new URL (even when the old row said "ok").
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": new_logo })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(logo_column().await.as_deref(), Some(new_logo));
        assert_eq!(registry_rows().await, 0);

        // Clearing a previously healthy logo also drops its registry row.
        seed_registry().await;
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": "" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(logo_column().await, None);
        assert_eq!(registry_rows().await, 0);

        drop(state);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod keyed_hls_tests {
    use super::*;
    use crate::playback_catalog::{keyed_target, merge_keyed_query, merge_keyed_query_for_subpath};
    use axum::http::HeaderMap;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn spawn_mock_hls() -> (u16, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let seen2 = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen2);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    seen.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or("/");
                    let (status, ctype, body): (&str, &str, Vec<u8>) = match path {
                        "/hls/index.m3u8" => (
                            "200 OK",
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nseg1.ts?token=SEGTOKEN\n"
                                .to_vec(),
                        ),
                        "/hls/seg1.ts" => ("200 OK", "video/mp2t", vec![0x47u8; 1880]),
                        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                    };
                    let head = format!(
                        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        status,
                        ctype,
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (port, seen)
    }

    async fn build_state_with_hls(port: u16) -> (Arc<AppState>, String, String) {
        use crate::state::AppState;
        use omni_core_logic::settings::Settings;
        use omni_core_network::{ChannelCfg, ChannelRegistry, PlaybackLookup, SourcePolicy};
        let path = std::env::temp_dir().join(format!(
            "omni-keyed-hls-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let url = format!(
            "http://127.0.0.1:{}/hls/index.m3u8?accountinfo=UPSTREAMACCOUNT",
            port
        );
        let catchup = format!(
            "{}&playseek=${{(b)yyyyMMddHHmmss}}-${{(e)yyyyMMddHHmmss}}",
            url
        );
        let sources = serde_json::json!([{
            "id": 1,
            "name": "单播-高清-50fps",
            "url": url,
            "priority": 1,
            "role": "official",
            "catchup": "default",
            "catchup_source": catchup,
            "catchup_days": 7,
            "extra": {"tag": "单播-高清-50fps"}
        }])
        .to_string();
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source)
             VALUES ('hls', 'HLS测试', 42, 'HLSTEST', ?, 0)",
        )
        .bind(&sources)
        .execute(&pool)
        .await
        .unwrap();
        let mut settings = Settings::default();
        settings.playback.symbolic_enabled = true;
        settings.network.unicast_interface = None;
        // The fixture deliberately uses a loopback HTTP upstream.
        settings.network.upstream_private_allowlist = vec!["127.0.0.1/32".into()];
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(settings),
                "127.0.0.1:0".into(),
                Arc::new(ChannelRegistry::new(ChannelCfg::new(None, 0, 0, 0))),
                Arc::new(SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                PlaybackLookup::new(),
            )
            .await,
        );
        let snap = state.playback_catalog.snapshot();
        let routes = snap.channels.get("HLSTEST").expect("channel routes");
        let sk = routes.default_source.clone().expect("source key");
        (state, url, sk)
    }

    #[tokio::test]
    async fn keyed_hls_proxies_playlist_and_segments_with_credentials_and_replay_marker() {
        let (port, seen) = spawn_mock_hls().await;
        let (state, url, source_key) = build_state_with_hls(port).await;
        let snap = state.playback_catalog.snapshot();
        let src = snap.source_for_url(42, &url).expect("source record");
        let proof = src.effective_profile(&state.settings);
        let cfg = proof.as_config(state.settings.timeshift.enabled);
        let prefix = format!("/play/HLSTEST/{}", source_key);

        // ---- live playlist request ----
        let target = keyed_target(&src, Some(""), &cfg);
        assert!(!target.replay);
        let upstream_path = keyed_subpath_to_upstream("index.m3u8", &target.path);
        assert_eq!(upstream_path, "/hls/index.m3u8");
        let merged = merge_keyed_query_for_subpath(&target.fixed_query, Some(""), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_path.clone(),
            replay: false,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_path.clone(),
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("playlist response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&format!("{}/seg1.ts?token=SEGTOKEN", prefix)),
            "segment must stay under the key prefix: {text}"
        );

        // ---- segment request with per-segment token ----
        let target = keyed_target(&src, Some(""), &cfg);
        let upstream_seg = keyed_subpath_to_upstream("seg1.ts", &target.path);
        assert_eq!(upstream_seg, "/hls/seg1.ts");
        let merged =
            merge_keyed_query_for_subpath(&target.fixed_query, Some("token=SEGTOKEN"), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_seg.clone(),
            replay: false,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_seg,
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("segment response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let seg = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        assert_eq!(seg.len(), 1880);
        {
            let seen = seen.lock().unwrap();
            let idx = seen.iter().find(|s| s.starts_with("/hls/index.m3u8"));
            let idx = idx.expect("playlist upstream request");
            assert!(idx.contains("accountinfo=UPSTREAMACCOUNT"), "{idx}");
            let seg_req = seen
                .iter()
                .find(|s| s.starts_with("/hls/seg1.ts"))
                .expect("segment upstream request");
            assert!(seg_req.contains("accountinfo=UPSTREAMACCOUNT"), "{seg_req}");
            assert!(seg_req.contains("token=SEGTOKEN"), "{seg_req}");
        }

        // ---- catch-up playlist request (replay base) ----
        let client_q = "playseek=20261223200000-20261223200500";
        let target = keyed_target(&src, Some(client_q), &cfg);
        assert!(target.replay, "seek query must select the replay base");
        let merged = merge_keyed_query(&target.fixed_query, Some(client_q), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: target.path.clone(),
            replay: true,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: target.path.clone(),
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("catch-up playlist response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&format!("{}/seg1.ts?__r=1&token=SEGTOKEN", prefix)),
            "replay playlist children keep the marker: {text}"
        );

        // ---- catch-up segment request (`__r=1` keeps the replay base) ----
        let client_q = "__r=1&token=SEGTOKEN";
        let target = effective_target_for(&src, client_q, &cfg);
        assert!(target.replay);
        let merged = merge_keyed_query_for_subpath(&target.fixed_query, Some(client_q), &cfg);
        assert!(
            !merged.contains("__r"),
            "marker must stay internal: {merged}"
        );
        let upstream_seg = keyed_subpath_to_upstream("seg1.ts", &target.path);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_seg.clone(),
            replay: target.replay,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_seg,
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("catch-up segment response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
    }
    #[test]
    fn proxy_log_redaction_masks_operator_credentials() {
        assert_eq!(
            redact_query_for_log("?rrsip=1.2.3.4&accountinfo=SECRET&tenantId=8601"),
            "?rrsip=1.2.3.4&accountinfo=***&tenantId=8601"
        );
        assert_eq!(
            redact_url_for_log("rtsp://gw:554/live.smil?accountinfo=SECRET&playseek=1"),
            "rtsp://gw:554/live.smil?accountinfo=***&playseek=1"
        );
        assert_eq!(
            redact_url_for_log("http://gw/live.ts?token=abc&sign=xyz&foo=1"),
            "http://gw/live.ts?token=***&sign=***&foo=1"
        );
        assert_eq!(redact_query_for_log(""), "");
        assert_eq!(
            redact_url_for_log("http://gw/no-query"),
            "http://gw/no-query"
        );
    }
}

#[cfg(test)]
mod config_field_keys_tests {
    use super::*;

    /// The console's network form sends every stream-guard field that
    /// `GET /api/config/file/fields` exposes; they must be accepted by the
    /// PUT whitelist or saving settings fails with "不支持键".
    #[test]
    fn network_whitelist_accepts_stream_guard_fields() {
        for key in [
            "stream_idle_timeout_secs",
            "stream_slow_min_kbps",
            "stream_slow_grace_secs",
            "multicast_ttl",
            "igmp_leave_delay_ms",
            "upstream_referer",
        ] {
            assert!(
                NETWORK_FIELD_KEYS.contains(&key),
                "network field whitelist is missing {key}"
            );
        }
    }
}

#[cfg(test)]
mod m3u_twin_merge_tests {
    use super::*;
    use omni_core_logic::settings::Settings;

    async fn test_state(tag: &str) -> Arc<AppState> {
        let path = std::env::temp_dir().join(format!(
            "omni-twin-{}-{}-{}.db",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        )
    }

    /// A manual M3U whose unicast twin carries a `-u` tvg-id suffix must group
    /// into ONE channel with both sources (same as an operator capture whose
    /// sources share one tvg-id), not two separate multicast/unicast channels.
    #[tokio::test]
    async fn manual_m3u_merges_multicast_and_unicast_twin_into_one_channel() {
        let state = test_state("merge").await;
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"201500000063\" tvg-name=\"CCTV1\" group-title=\"央视\" tvg-source=\"组播\",CCTV1\n",
            "rtp://239.76.253.151:9000?fcc=124.232.149.47:15970\n",
            "#EXTINF:-1 tvg-id=\"201500000063-u\" tvg-name=\"CCTV1\" group-title=\"央视\" tvg-source=\"单播\",CCTV1\n",
            "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8?zte_offset=30&ispcode=2\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let rows: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
            "SELECT number, name, epg_channel_id, sources FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "multicast and unicast twin must merge");
        assert_eq!(rows[0].1, "CCTV1");
        assert_eq!(
            rows[0].2.as_deref(),
            Some("201500000063"),
            "the merged channel keeps the base tvg-id, not the -u twin"
        );
        let sources: Vec<Value> = serde_json::from_str(&rows[0].3).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(sources[0]["url"].as_str().unwrap().starts_with("rtp://"));
        assert!(sources[1]["url"].as_str().unwrap().starts_with("http://"));

        // Re-importing the same list is idempotent: still one channel, two sources.
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let (n, src): (i64, String) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(MAX(sources), '[]') FROM logical_channels")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(n, 1);
        assert_eq!(serde_json::from_str::<Vec<Value>>(&src).unwrap().len(), 2);
    }

    /// A unicast line listed first still yields the base tvg-id after the
    /// multicast line joins it.
    #[tokio::test]
    async fn unicast_first_still_uses_the_base_tvg_id() {
        let state = test_state("order").await;
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"201500000063-u\" tvg-name=\"CCTV1\",CCTV1\n",
            "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8\n",
            "#EXTINF:-1 tvg-id=\"201500000063\" tvg-name=\"CCTV1\",CCTV1\n",
            "rtp://239.76.253.151:9000\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let rows: Vec<(String, Option<String>, String)> =
            sqlx::query_as("SELECT name, epg_channel_id, sources FROM logical_channels")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.as_deref(), Some("201500000063"));
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&rows[0].2)
                .unwrap()
                .len(),
            2
        );
    }
}

#[cfg(test)]
mod source_meta_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn manual_label_edits_and_numeric_probe_extras_round_trip() {
        let mut meta = SourceMeta {
            extra: BTreeMap::from([
                ("width".to_string(), "1920".to_string()),
                ("height".to_string(), "1080".to_string()),
                ("fps".to_string(), "25.0".to_string()),
                ("codec".to_string(), "h264".to_string()),
            ]),
            ..Default::default()
        };
        apply_label_override(&mut meta, "单播-HD-50fps");
        assert_eq!(
            meta.extra.get("tag").map(String::as_str),
            Some("单播-HD-50fps")
        );
        assert_eq!(meta.extra.get("quality").map(String::as_str), Some("HD"));

        let mut obj = json!({});
        meta.write_into(&mut obj);
        // Known numeric probe fields stay JSON numbers after a PATCH rewrite;
        // the retired legacy fps metric is never written back.
        assert_eq!(obj["extra"]["width"], json!(1920));
        assert_eq!(obj["extra"]["height"], json!(1080));
        assert!(obj["extra"].get("fps").is_none(), "{obj}");
        assert_eq!(obj["extra"]["tag"], json!("单播-HD-50fps"));
        assert_eq!(obj["extra"]["quality"], json!("HD"));

        apply_label_override(&mut meta, "  ");
        assert!(!meta.extra.contains_key("tag"));
        assert!(!meta.extra.contains_key("quality"));
        assert_eq!(meta.extra.get("width").map(String::as_str), Some("1920"));
    }
}
