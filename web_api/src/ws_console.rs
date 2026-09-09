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
use omni_core_logic::epg_jobs::EpgJobSnapshot;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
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
    /// EPG fetch job state change (change-granularity push; additive type).
    EpgJob {
        snapshot: EpgJobSnapshot,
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

/// Client → server control frames (additive; raw `"ping"` text stays valid).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum WsIn {
    /// `{"type":"sub","diag":true|false,"paused":true|false}`.
    Sub { diag: Option<bool>, paused: Option<bool> },
}

/// WebSocket console body (runs for the lifetime of one connection).
async fn ws_console_inner(socket: WebSocket, state: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    // Start the shared 1s diag pump (no-op after the first connection) and
    // track a per-connection push cursor so unchanged diag is never re-sent.
    crate::diag_push::ensure_running(state.clone());
    let mut paused = false;
    let mut want_diag = true;
    let mut last_diag_seq: u64 = 0;

    let mut ticker = interval(Duration::from_secs(1));
    let mut tick_n: u64 = 0;
    // Idle guard: drop connections whose client vanished without a FIN (a
    // hidden/closed tab would otherwise leave a ghost keeping the diag pump
    // busy). Any inbound frame (ping/sub) refreshes the contact time.
    let mut last_contact = Instant::now();

    // Send initial stats (legacy message type kept).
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

    // EPG fetch job state, pushed only when something changed (change-granularity).
    let mut last_epg_key: Option<EpgChangeKey> = None;
    if let Some((key, msg)) = epg_change_message(&state).await {
        last_epg_key = Some(key);
        if sender
            .send(Message::Text(serde_json::to_string(&msg).unwrap()))
            .await
            .is_err()
        {
            return;
        }
    }

    // Main event loop
    loop {
        tokio::select! {
            // Handle incoming messages
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        last_contact = Instant::now();
                        if text == "ping" {
                            let _ = sender.send(Message::Text(serde_json::to_string(&WsMessage::Pong).unwrap())).await;
                        } else if let Ok(inp) = serde_json::from_str::<WsIn>(&text) {
                            match inp {
                                WsIn::Sub { diag, paused: p } => {
                                    if let Some(d) = diag { want_diag = d; }
                                    if let Some(ps) = p { paused = ps; }
                                    if want_diag && !paused {
                                        // Resume (or first sub) → push the
                                        // current frame right away.
                                        last_diag_seq = 0;
                                    }
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    _ => {}
                }
            }
            // 1s heartbeat: diag change push + 5s stats + EPG change push
            _ = ticker.tick() => {
                tick_n += 1;
                if last_contact.elapsed() > Duration::from_secs(120) {
                    break; // ghost connection — no inbound frame for 2 min
                }
                if want_diag && !paused {
                    if let Some((seq, text)) = crate::diag_push::current() {
                        if seq != last_diag_seq {
                            last_diag_seq = seq;
                            if sender.send(Message::Text(text)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                if tick_n % 5 == 0 {
                    let stats = WsMessage::Stats {
                        uptime_secs: state.uptime_secs(),
                        channel_count: state.channel_manager.read().await.get_channels().await.len() as u32,
                        memory_mb: 0,
                    };
                    if sender.send(Message::Text(serde_json::to_string(&stats).unwrap())).await.is_err() {
                        break;
                    }
                }
                if let Some((key, msg)) = epg_change_message(&state).await {
                    if last_epg_key.as_ref() != Some(&key) {
                        last_epg_key = Some(key);
                        if sender.send(Message::Text(serde_json::to_string(&msg).unwrap())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Compact identity of the EPG job snapshot for change detection.
type EpgChangeKey = (String, Option<i64>, i64, bool, usize);

/// Snapshot the EPG runtime; `Some((key, message))` when there is state to
/// push (initial connect included).
async fn epg_change_message(
    state: &Arc<AppState>,
) -> Option<(EpgChangeKey, WsMessage)> {
    let snap = state.epg_runtime.snapshot().await;
    let key: EpgChangeKey = (
        snap.state.clone(),
        snap.running_provider_id,
        snap.finished_ms.unwrap_or(0),
        snap.cancelled,
        snap.last_results.len(),
    );
    Some((key, WsMessage::EpgJob { snapshot: snap }))
}
