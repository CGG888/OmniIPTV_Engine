//! Shared diag snapshot feeding `/ws` Diag frames (WS-LIVE, phase 2:
//! event-driven pushes).
//!
//! Builds the aggregated diagnostics via [`crate::handlers::build_diag`] while
//! at least one console/status WebSocket is attached and hands every
//! connection the same immutable frame. A 250 ms fast tick watches the
//! streaming revision counter (`omni_core_network::live_rev`) and the local
//! [`poke`] flag; a frame is rebuilt only when something actually changed —
//! discrete events (join/leave/kick/channel edits) surface in ~100–250 ms,
//! while a 1 s forced tick still refreshes the sampled counters. Frames carry
//! a monotonic `seq` so unchanged content is never re-sent.

use omni_compat::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::handlers::build_diag;
use crate::state::AppState;

/// Fast tick that watches for change signals.
const FAST_TICK_MS: u64 = 100;
/// Minimum gap between two event-driven builds (coalescing window).
const COALESCE_MS: u64 = 120;
/// Forced rebuild cadence that keeps sampled counters fresh.
const FALLBACK_MS: u64 = 1000;

struct DiagFrame {
    seq: u64,
    /// Full frame text: `{"type":"Diag","seq":N,"data":{...}}`.
    text: String,
}

static LAST_SEQ: AtomicU64 = AtomicU64::new(0);
static FRAME: OnceLock<Mutex<Option<Arc<DiagFrame>>>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();
/// Raised by [`poke`] when a web-layer state change happened (cheap atomic).
static DIRTY: AtomicBool = AtomicBool::new(false);

/// Mark that dashboard-relevant state changed (called from handlers after
/// switches / channel edits / verdict commits).
pub fn poke() {
    DIRTY.store(true, Ordering::Relaxed);
}

/// Start the shared pump once per process (first `/ws` connection triggers it).
pub fn ensure_running(state: Arc<AppState>) {
    STARTED.get_or_init(|| {
        tokio::spawn(pump(state));
        ()
    });
}

async fn pump(state: Arc<AppState>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(FAST_TICK_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_core = omni_core_network::live_rev::get();
    let mut last_build = Instant::now();
    loop {
        ticker.tick().await;
        // No attached console/status WS: idle (clear signals, keep in sync).
        if state.ws_connections.load(Ordering::Relaxed) == 0 {
            DIRTY.store(false, Ordering::Relaxed);
            last_core = omni_core_network::live_rev::get();
            continue;
        }
        let now = Instant::now();
        let forced = now.duration_since(last_build) >= Duration::from_millis(FALLBACK_MS);
        let core = omni_core_network::live_rev::get();
        let dirty = DIRTY.load(Ordering::Relaxed);
        if !forced && core == last_core && !dirty {
            continue; // nothing observable changed
        }
        if !forced && now.duration_since(last_build) < Duration::from_millis(COALESCE_MS) {
            continue; // burst guard: wait out the coalescing window
        }
        last_build = now;
        last_core = core;
        DIRTY.store(false, Ordering::Relaxed);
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
