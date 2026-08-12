//! HTTP request handlers
//!
//! Implements REST API endpoints for channels, streams, and admin.

use axum::{
    body::StreamBody,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Json},
};
use bytes::Bytes;
use futures_util::stream;
use serde::{Serialize, Serializer};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

use super::state::AppState;
use omni_core_network::igmp::create_multicast_socket;
use omni_core_network::MulticastConfig;

/// API response wrapper
#[derive(Serialize)]
pub struct ApiResponse<T> {
    pub success: bool,
    pub data: Option<T>,
    pub error: Option<String>,
}

impl<T: Serialize> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

impl<T: Serialize> IntoResponse for ApiResponse<T> {
    fn into_response(self) -> axum::response::Response {
        let status = if self.success {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };

        let json_string = serde_json::to_string(&self).unwrap();
        let body = axum::body::Body::from(json_string);

        axum::response::Response::builder()
            .status(status)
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
        ApiResponse::<Value>::error("Channel not found")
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
        None => ApiResponse::<Value>::error("Channel not found or no active source"),
    }
}

/// GET /stream/:id - Stream channel via HTTP (bypasses API prefix)
pub async fn stream_channel(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> axum::response::Response {
    use std::net::Ipv4Addr;

    // Get multicast config for channel
    let multicast_cfg = {
        let cm = state.channel_manager.read().await;
        let interface_ip = Ipv4Addr::new(192, 168, 88, 254);
        let channels = cm.get_channels().await;
        let channel = channels.iter().find(|c| c.id == channel_id)?;
        channel.get_multicast_config(interface_ip)?
    };

    // Create IGMP multicast socket
    let udp_socket = match create_multicast_socket(&multicast_cfg) {
        Ok(socket) => socket,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("Failed to join multicast: {}", e)).into_response();
        }
    };

    tracing::info!("Streaming channel {} from {}", channel_id, multicast_cfg.multicast_ip);

    // Create streaming body using tokio-util codec stream
    let stream = stream::unfold(udp_socket, |mut socket| async move {
        let mut buf = vec![0u8; 65536];
        match socket.recv_from(&mut buf).await {
            Ok((n, _)) if n > 0 => Some((Ok(Bytes::copy_from_slice(&buf[..n])), socket)),
            _ => None,
        }
    });

    let body = StreamBody::new(stream);

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Cache-Control", "no-cache")
        .header("X-Forwarded-By", "OmniIPTV-Engine/1.0")
        .body(body)
        .unwrap()
}

/// POST /api/channels/:id/switch - Switch to next source
pub async fn switch_source(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> impl IntoResponse {
    let switched = state.channel_manager.write().await.switch_to_next_backup(channel_id).await;
    match switched {
        Some(true) => ApiResponse::success(json!({ "switched": true })),
        _ => ApiResponse::<Value>::error("No more backup sources available"),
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
        ApiResponse::<Value>::error("Missing 'name' parameter")
    }
}
