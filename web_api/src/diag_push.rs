//! One-second shared diag snapshot feeding `/ws` Diag frames (WS-LIVE task).
//!
//! Builds the aggregated diagnostics via [`crate::handlers::build_diag`] at
//! most once per second **while at least one console/status WebSocket is
//! attached** (idle otherwise), and hands every connection the same immutable
//! frame. Connections compare a monotonically increasing `seq` to decide
//! whether to push — unchanged frames are never re-sent.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::handlers::build_diag;
use crate::state::AppState;

struct DiagFrame {
    seq: u64,
    /// Full frame text: `{"type":"Diag","seq":N,"data":{...}}`.
    text: String,
}

static LAST_SEQ: AtomicU64 = AtomicU64::new(0);
static FRAME: OnceLock<Mutex<Option<Arc<DiagFrame>>>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

/// Start the shared pump once per process (first `/ws` connection triggers it).
pub fn ensure_running(state: Arc<AppState>) {
    STARTED.get_or_init(|| {
        tokio::spawn(pump(state));
        ()
    });
}

async fn pump(state: Arc<AppState>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(1000));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        // No attached console/status WS: skip the build entirely.
        if state.ws_connections.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let data = build_diag(&state).await;
        let seq = LAST_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let json = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
        let text = format!("{{\"type\":\"Diag\",\"seq\":{},\"data\":{}}}", seq, json);
        let cell = FRAME.get_or_init(|| Mutex::new(None));
        *cell.lock().unwrap() = Some(Arc::new(DiagFrame { seq, text }));
    }
}

/// Latest shared frame `(seq, text)`; `None` until the first build ran.
pub fn current() -> Option<(u64, String)> {
    FRAME
        .get()
        .and_then(|c| c.lock().unwrap().clone())
        .map(|f| (f.seq, f.text.clone()))
}
