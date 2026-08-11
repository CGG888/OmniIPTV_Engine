//! HTTP request handlers
//!
//! Implements REST API endpoints for channels, streams, and admin.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json},
};
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};

use super::state::AppState;

/// API response wrapper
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

        (status, Json(self)).into_response()
    }
}

/// Stream health info
#[derive(Debug, Serialize)]
pub struct StreamHealth {
    pub channel_id: u32,
    pub name: String,
    pub status: String,
    pub source_active: u32,
    pub failover_count: u32,
}

/// GET /api/health - Health check endpoint
pub async fn health_check() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// GET /api/status - Server status
pub async fn get_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let channel_count = state.channel_manager.read().await.channels.len() as u32;
    let uptime = state.uptime_secs();

    ApiResponse::success(serde_json::json!({
        "uptime_seconds": uptime,
        "channel_count": channel_count,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// GET /api/channels - List all channels
pub async fn list_channels(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let channels = state.channel_manager.read().await.channels.clone();
    let channel_list: Vec<HashMap<String, serde_json::Value>> = channels
        .iter()
        .map(|c| {
            let mut map = HashMap::new();
            map.insert("id".to_string(), serde_json::json!(c.id));
            map.insert("name".to_string(), serde_json::json!(c.name));
            map.insert("active_source".to_string(), serde_json::json!(c.active_source));
            map
        })
        .collect();

    ApiResponse::success(channel_list)
}

/// GET /api/channels/:id - Get specific channel
pub async fn get_channel(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> Box<dyn IntoResponse> {
    let channels = state.channel_manager.read().await.channels.clone();
    if let Some(channel) = channels.iter().find(|c| c.id == channel_id) {
        let active_url = channel.get_active_source().map(|s| s.url.clone());
        Box::new(ApiResponse::success(serde_json::json!({
            "id": channel.id,
            "name": channel.name,
            "sources": channel.sources,
            "active_source": channel.active_source,
            "active_url": active_url,
        })))
    } else {
        Box::new(ApiResponse::<()>::error("Channel not found"))
    }
}

/// GET /api/channels/:id/stream - Get stream URL for channel
pub async fn get_stream_url(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> Box<dyn IntoResponse> {
    let url = state.channel_manager.read().await.get_active_url(channel_id).await;
    match url {
        Some(url) => Box::new(ApiResponse::success(serde_json::json!({ "url": url }))),
        None => Box::new(ApiResponse::<()>::error("Channel not found or no active source")),
    }
}

/// POST /api/channels/:id/switch - Switch to next source
pub async fn switch_source(
    State(state): State<Arc<AppState>>,
    Path(channel_id): Path<u32>,
) -> Box<dyn IntoResponse> {
    let switched = state.channel_manager.write().await.switch_to_next_backup(channel_id).await;
    match switched {
        Some(true) => Box::new(ApiResponse::success(serde_json::json!({ "switched": true }))),
        _ => Box::new(ApiResponse::<()>::error("No more backup sources available")),
    }
}

/// GET /api/epg/match?name=xxx - Match channel name to EPG
pub async fn match_epg(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Box<dyn IntoResponse> {
    if let Some(name) = params.get("name") {
        let mut matcher = state.epg_matcher.write().await;
        let normalized = matcher.normalize(name);
        Box::new(ApiResponse::success(serde_json::json!({
            "original": name,
            "normalized": normalized,
        })))
    } else {
        Box::new(ApiResponse::<()>::error("Missing 'name' parameter"))
    }
}
