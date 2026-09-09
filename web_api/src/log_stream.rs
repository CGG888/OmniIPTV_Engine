//! Process-wide log-line bus bridging the tracing file writer to `/ws`
//! `LogLines` frames (WS-LIVE2 phase 1: write-side log push).
//!
//! The engine's fmt layer emits one formatted event per line; the fan-out
//! writer in the binary crate calls [`emit`] for each completed line. Log
//! subscribers get a bounded replay of the most recent lines plus a live
//! broadcast receiver. Sending is fire-and-forget (`try_send` semantics via
//! `broadcast`) so a slow subscriber can never back-pressure log writing.

use std::sync::{Mutex, OnceLock};
use tokio::sync::broadcast;

/// Replay depth handed to a freshly subscribing console.
const RING_CAP: usize = 200;
/// Broadcast capacity; when a subscriber lags past this it receives a
/// `Lagged` error and continues from the newest line (never blocks the writer).
const CHAN_CAP: usize = 1024;

struct Bus {
    ring: Mutex<Vec<String>>,
    tx: broadcast::Sender<String>,
}

fn bus() -> &'static Bus {
    static BUS: OnceLock<Bus> = OnceLock::new();
    BUS.get_or_init(|| Bus {
        ring: Mutex::new(Vec::with_capacity(RING_CAP)),
        tx: broadcast::channel(CHAN_CAP).0,
    })
}

/// Name of the log file the engine writes today (matches `log_local::DailyLocal`).
pub fn current_file() -> String {
    let today = chrono::Local::now().format("%Y-%m-%d");
    format!("omniiptv.log.{}", today)
}

/// Record one completed log line (no trailing newline). Never blocks.
pub fn emit(line: &str) {
    let b = bus();
    {
        let mut ring = b.ring.lock().unwrap();
        ring.push(line.to_string());
        if ring.len() > RING_CAP {
            ring.remove(0);
        }
    }
    // If no subscriber exists yet the send is a cheap no-op.
    let _ = b.tx.send(line.to_string());
}

/// Subscribe: returns the recent-line replay plus a live receiver. The live
/// receiver is created first so no line between the snapshot and the first
/// broadcast can be lost (a line mirrored into both would be a harmless dup).
pub fn subscribe() -> (broadcast::Receiver<String>, Vec<String>) {
    let b = bus();
    let rx = b.tx.subscribe();
    let backlog = b.ring.lock().unwrap().clone();
    (rx, backlog)
}
