//! WebSocket console for real-time monitoring
//!
//! Provides bidirectional communication for live dashboard updates.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::time::{interval, Duration};

use super::state::AppState;

/// WebSocket message types
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WsMessage {
    /// Server stats update
    Stats {
        uptime_secs: u64,
        channel_count: u32,
        memory_mb: u64,
    },
    /// Channel status change
    ChannelUpdate {
        channel_id: u32,
        name: String,
        status: String,
    },
    /// Stream health alert
    Alert {
        level: String,
        message: String,
    },
    /// Pong response
    Pong,
}

/// Handle WebSocket upgrade
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| ws_console(socket, state))
}

/// WebSocket console handler
///
/// Tracks the connected-client count on `AppState` so the connection status
/// page can report how many consoles are attached.
async fn ws_console(socket: WebSocket, state: Arc<AppState>) {
    state.ws_connections.fetch_add(1, Ordering::Relaxed);
    ws_console_inner(socket, state.clone()).await;
    state.ws_connections.fetch_sub(1, Ordering::Relaxed);
}

/// WebSocket console body (runs for the lifetime of one connection).
async fn ws_console_inner(socket: WebSocket, state: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    let mut interval_timer = interval(Duration::from_secs(5));

    // Send initial stats
    let initial_stats = WsMessage::Stats {
        uptime_secs: state.uptime_secs(),
        channel_count: state.channel_manager.read().await.get_channels().await.len() as u32,
        memory_mb: 0, // Would get from sysinfo
    };

    if sender
        .send(Message::Text(serde_json::to_string(&initial_stats).unwrap()))
        .await
        .is_err()
    {
        return;
    }

    // Main event loop
    loop {
        tokio::select! {
            // Handle incoming messages
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if text == "ping" {
                            let _ = sender.send(Message::Text(serde_json::to_string(&WsMessage::Pong).unwrap())).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    _ => {}
                }
            }
            // Periodic stats broadcast
            _ = interval_timer.tick() => {
                let stats = WsMessage::Stats {
                    uptime_secs: state.uptime_secs(),
                    channel_count: state.channel_manager.read().await.get_channels().await.len() as u32,
                    memory_mb: 0,
                };
                if sender.send(Message::Text(serde_json::to_string(&stats).unwrap())).await.is_err() {
                    break;
                }
            }
        }
    }
}
