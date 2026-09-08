//! EPG fetch job runtime (EPG localization iteration 1).
//!
//! Owns the single-flight job state machine shared by the daily scheduler, the
//! manual `fetch`/`fetch/cancel` REST endpoints and the console status panel.
//! The state itself lives in a shared `RwLock` snapshot; actual fetching /
//! parsing / writing is driven by callers (web API scheduler) between
//! [`EpgRuntime::begin`] and [`EpgRuntime::finish`] so the module stays free of
//! HTTP concerns. Dormant until wired under `[epg].enabled`.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Result of one provider round inside a fetch job (newest-first list kept).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgRunResult {
    pub provider_id: i64,
    pub provider_name: String,
    pub kind: String,
    pub ok: bool,
    pub read: usize,
    pub kept: usize,
    pub changed: usize,
    pub error: Option<String>,
    pub at_ms: i64,
}

/// Point-in-time job state exposed to REST/WS (serialize-friendly).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgJobSnapshot {
    /// `idle` | `running` (single-flight guard).
    pub state: String,
    /// Provider filter of the running job (`None` = all providers).
    pub running_provider_id: Option<i64>,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    /// Cooperative cancel requested.
    pub cancelled: bool,
    /// Provider outcomes, newest first (capped at 20).
    pub last_results: Vec<EpgRunResult>,
    /// End of the last daily scheduler pass (epoch ms).
    pub daily_last_ms: Option<i64>,
}

impl EpgJobSnapshot {
    fn idle() -> Self {
        Self {
            state: "idle".to_string(),
            running_provider_id: None,
            started_ms: None,
            finished_ms: None,
            cancelled: false,
            last_results: Vec::new(),
            daily_last_ms: None,
        }
    }
}

/// Single-flight EPG fetch job state machine.
#[derive(Debug)]
pub struct EpgRuntime {
    state: RwLock<EpgJobSnapshot>,
    /// Copied from `[epg].enabled` at construction (feature gate; not a live
    /// runtime toggle today).
    enabled: Arc<AtomicBool>,
}

/// Keep the last N per-provider outcomes in the snapshot.
const MAX_RESULTS: usize = 20;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl EpgRuntime {
    pub fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(EpgJobSnapshot::idle()),
            enabled: Arc::new(AtomicBool::new(enabled)),
        })
    }

    /// Feature gate mirror (`[epg].enabled`).
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub async fn snapshot(&self) -> EpgJobSnapshot {
        self.state.read().await.clone()
    }

    /// Claim the single job slot. Fails while another job is running.
    pub async fn begin(&self, provider_id: Option<i64>) -> Result<(), String> {
        let mut s = self.state.write().await;
        if s.state != "idle" {
            return Err("an EPG fetch job is already running".to_string());
        }
        s.state = "running".to_string();
        s.running_provider_id = provider_id;
        s.started_ms = Some(now_ms());
        s.finished_ms = None;
        s.cancelled = false;
        Ok(())
    }

    /// Release the job slot with the provider outcomes. `cancelled=true` marks
    /// an aborted run (kept so UIs can show it explicitly).
    pub async fn finish(&self, results: Vec<EpgRunResult>, cancelled: bool) {
        let mut s = self.state.write().await;
        let mut merged = results;
        merged.extend(s.last_results.iter().cloned());
        merged.truncate(MAX_RESULTS);
        s.last_results = merged;
        s.state = "idle".to_string();
        s.running_provider_id = None;
        s.started_ms = None;
        s.finished_ms = Some(now_ms());
        s.cancelled = cancelled;
    }

    /// Cooperative cancel: the running worker checks `cancelled()` between
    /// providers and aborts the rest of the round.
    pub async fn cancel(&self) -> bool {
        let mut s = self.state.write().await;
        if s.state != "running" {
            return false;
        }
        s.cancelled = true;
        true
    }

    pub async fn is_cancelled(&self) -> bool {
        self.state.read().await.cancelled
    }

    /// Record the end of a daily scheduler pass (not a manual run).
    pub async fn touch_daily(&self) {
        let mut s = self.state.write().await;
        s.daily_last_ms = Some(now_ms());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn single_flight_and_finish() {
        let rt = EpgRuntime::new(false);
        assert_eq!(rt.snapshot().await.state, "idle");
        assert!(!rt.enabled());

        assert!(rt.begin(Some(3)).await.is_ok());
        assert_eq!(rt.snapshot().await.state, "running");
        // Second begin must fail while running.
        assert!(rt.begin(None).await.is_err());

        assert!(rt.cancel().await);
        assert!(rt.is_cancelled().await);

        rt.finish(
            vec![EpgRunResult {
                provider_id: 3,
                provider_name: "t".to_string(),
                kind: "xmltv".to_string(),
                ok: true,
                read: 5,
                kept: 2,
                changed: 2,
                error: None,
                at_ms: 1,
            }],
            true,
        )
        .await;
        let snap = rt.snapshot().await;
        assert_eq!(snap.state, "idle");
        assert!(snap.cancelled);
        assert_eq!(snap.last_results.len(), 1);
        // Idle again: a new run may start.
        assert!(rt.begin(None).await.is_ok());
    }
}
