//! API routes configuration
//!
//! Defines all REST and WebSocket endpoints.

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use super::handlers;
use super::state::AppState;
use super::ws_console::ws_handler;

/// Request logger middleware
async fn log_requests<B>(req: axum::extract::Request<B>, next: middleware::Next) -> impl axum::response::IntoResponse {
    let path = req.uri().path().to_string();
    let method = req.method().to_string();
    tracing::debug!("{} {}", method, path);
    next.run(req).await
}

/// Create API router with all routes
pub fn create_router(state: Arc<AppState>) -> Router {
    let api_routes = Router::new()
        // Health & Status
        .route("/health", get(handlers::health_check))
        .route("/status", get(handlers::get_status))
        // Channels
        .route("/channels", get(handlers::list_channels))
        .route("/channels/:id", get(handlers::get_channel))
        .route("/channels/:id/stream", get(handlers::get_stream_url))
        .route("/channels/:id/switch", post(handlers::switch_source))
        // EPG
        .route("/epg/match", get(handlers::match_epg))
        // WebSocket
        .route("/ws", get(ws_handler))
        .with_state(state)
        .layer(middleware::from_fn(log_requests));

    Router::new()
        .nest("/api", api_routes)
        .fallback(fallback_handler)
}

/// Fallback handler for unknown routes
async fn fallback_handler() -> impl axum::response::IntoResponse {
    (StatusCode::NOT_FOUND, "{\"error\":\"Not found\"}").into_response()
}

use axum::http::StatusCode;
