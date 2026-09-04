//! HTTP request handlers
//!
//! Implements REST API endpoints for channels, streams, and admin.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashMap, net::Ipv4Addr, sync::Arc};

use super::state::AppState;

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
    let channel_count = state.channel_manager.read().await.get_channels().await.len() as u32;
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

    let channel_count =
        state.channel_manager.read().await.get_channels().await.len() as u64;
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

/// GET /api/channels - List all channels
pub async fn list_channels(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let channels = state.channel_manager.read().await.get_channels().await;
    let channel_list: Vec<HashMap<String, Value>> = channels
        .iter()
        .map(|c| {
            let mut map = HashMap::new();
            map.insert("id".to_string(), json!(c.id));
            map.insert("name".to_string(), json!(c.name));
            map.insert("active_source".to_string(), json!(c.active_source));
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
) -> impl IntoResponse {
    let channels = state.channel_manager.read().await.get_channels().await;
    if let Some(channel) = channels.iter().find(|c| c.id == channel_id) {
        let active_url = channel.get_active_source().map(|s| s.url.clone());
        ApiResponse::success(json!({
            "id": channel.id,
            "name": channel.name,
            "sources": channel.sources,
            "active_source": channel.active_source,
            "active_url": active_url,
        }))
    } else {
        ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found")
    }
}

/// GET /api/channels/:id/stream - Get stream URL for channel
pub async fn get_stream_url(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    let url = state.channel_manager.read().await.get_active_url(channel_id).await;
    match url {
        Some(url) => ApiResponse::success(json!({ "url": url })),
        None => ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "Channel not found or no active source",
        ),
    }
}

/// GET /stream/:id - Stream channel via HTTP
pub async fn stream_channel(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    use axum::body::Body;
    use bytes::Bytes;
    use futures_util::stream;
    use omni_core_network::igmp::create_multicast_socket;

    // Get multicast config (parsed from the channel's rtp:// URL), then apply
    // network-level overrides from [network] settings: recv buffer, TTL, and the
    // default interface when the URL did not specify `rtp://<iface>@...`.
    let mut multicast_cfg = {
        let channels = state.channel_manager.read().await.get_channels().await;
        let channel = channels.iter().find(|c| c.id == channel_id)
            .ok_or_else(|| ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Channel not found"))?;
        channel.get_multicast_config()
            .ok_or_else(|| ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "Failed to get multicast config"))?
    };

    let net = &state.settings.network;
    multicast_cfg.recv_buffer_size = net.recv_buffer_size_bytes();
    multicast_cfg.multicast_ttl = net.multicast_ttl;
    if multicast_cfg.interface_name.is_none() {
        multicast_cfg.interface_name = net.multicast_interface.clone();
    }

    let udp_socket = create_multicast_socket(&multicast_cfg)
        .map_err(|e| ApiResponse::<Value>::error(format!("Failed to join multicast: {}", e)))?;

    tracing::info!("Streaming channel {} from {}", channel_id, multicast_cfg.multicast_ip);

    let body = Body::from_stream(stream::unfold(udp_socket, |mut socket| async move {
        let mut buf = vec![0u8; 65536];
        loop {
            match socket.recv_from(&mut buf).await {
                // Empty packet (0 bytes) - UDP allows this, skip and wait for real data
                Ok((0, _)) => {
                    continue;
                }
                // Error (e.g. EWOULDBLOCK) - skip and retry
                Err(_) => {
                    continue;
                }
                // Data packet (n >= 1) - auto-detect RTP header
                Ok((n, _)) => {
                    let header_len = if n >= 12 && (buf[0] & 0xC0) == 0x80 { 12 } else { 0 };
                    let data = &buf[header_len..n];
                    break Some((Ok::<_, std::io::Error>(Bytes::copy_from_slice(data)), socket));
                }
            }
        }
    }));

    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// GET /rtp/:addr - Direct RTP proxy without database (e.g. /rtp/239.77.0.119:5146)
pub async fn rtp_proxy(
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
) -> Result<axum::response::Response, ApiResponse<Value>> {
    use axum::body::Body;
    use bytes::Bytes;
    use futures_util::stream;
    use omni_core_network::igmp::create_multicast_socket;

    // Parse addr like "239.77.0.119:5146"
    let (ip_str, port_str) = addr.split_once(':')
        .ok_or_else(|| ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid format, use IP:PORT"))?;
    let multicast_ip: Ipv4Addr = ip_str.parse()
        .map_err(|_| ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid IP address"))?;
    let port: u16 = port_str.parse()
        .map_err(|_| ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "Invalid port"))?;

    // Build multicast config from [network] settings (replaces the former
    // hardcoded eth2 / 16MB / TTL 64).
    let net = &state.settings.network;
    let config = omni_core_network::MulticastConfig {
        multicast_ip,
        port,
        interface_ip: Ipv4Addr::new(0, 0, 0, 0),
        interface_name: net.multicast_interface.clone(),
        recv_buffer_size: net.recv_buffer_size_bytes(),
        multicast_ttl: net.multicast_ttl,
    };

    let udp_socket = create_multicast_socket(&config)
        .map_err(|e| ApiResponse::<Value>::error(format!("Failed to join multicast: {}", e)))?;

    tracing::info!("RTP proxy streaming {}:{}", multicast_ip, port);

    let body = Body::from_stream(stream::unfold(udp_socket, |mut socket| async move {
        let mut buf = vec![0u8; 65536];
        loop {
            match socket.recv_from(&mut buf).await {
                // Empty packet - skip and wait for real data
                Ok((0, _)) => {
                    continue;
                }
                // Error (e.g. EWOULDBLOCK) - skip and retry
                Err(_) => {
                    continue;
                }
                // Data packet (n >= 1) - auto-detect RTP header
                Ok((n, _)) => {
                    let header_len = if n >= 12 && (buf[0] & 0xC0) == 0x80 { 12 } else { 0 };
                    let data = &buf[header_len..n];
                    break Some((Ok::<_, std::io::Error>(Bytes::copy_from_slice(data)), socket));
                }
            }
        }
    }));

    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// POST /api/channels/:id/switch - Switch to next source
pub async fn switch_source(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    let switched = state.channel_manager.write().await.switch_to_next_backup(channel_id).await;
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
        ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "Missing 'name' parameter",
        )
    }
}
