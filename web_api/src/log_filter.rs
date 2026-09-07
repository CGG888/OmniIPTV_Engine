//! Process-local dynamic log-level filter.
//!
//! A tiny [`Filter`] that reads a configurable threshold from an atomic and
//! decides per-event `enabled()`. Unlike `tracing_subscriber::reload`, it is a
//! plain `Arc<AtomicU8>`-backed type with no generic handle, so it is trivially
//! `Send + Sync` and can live in `AppState`/axum handlers without affecting
//! axum's `Handler` trait bounds.
//!
//! Semantics: the filter keeps the *highest* verbosity level (threshold).
//! An event is enabled when its level index >= the stored index
//! (trace=1 … error=5). Changing the value at runtime takes effect on the next
//! event, process-locally (a restart re-seeds from config / RUST_LOG).
//!
//! Noise gating: certain high-frequency instrumentation targets (sqlx's
//! per-statement tracing) are suppressed unless the stored level is `trace`,
//! so `debug` stays readable while full SQL/request forensics remain one
//! level up. WARN/ERROR records from those targets are never suppressed.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Filter};

/// Canonical level names in ascending verbosity (index = position + 1).
pub const LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

/// Map a `tracing::Level` to its severity index (trace=1 … error=5).
fn level_index(level: &Level) -> u8 {
    match *level {
        Level::TRACE => 1,
        Level::DEBUG => 2,
        Level::INFO => 3,
        Level::WARN => 4,
        Level::ERROR => 5,
        _ => 5,
    }
}

/// Normalise a level name; returns the canonical lower-case name or `None`.
pub fn canonical_level(name: &str) -> Option<&'static str> {
    LEVELS
        .iter()
        .copied()
        .find(|l| name.trim().eq_ignore_ascii_case(l))
}

/// Index (1..=5) for a canonical level name, or 3 (info) when unknown.
fn index_of(name: &str) -> u8 {
    canonical_level(name)
        .and_then(|c| LEVELS.iter().position(|l| *l == c))
        .map(|i| i as u8 + 1)
        .unwrap_or(3)
}

/// Resolve the effective level name at startup: an explicit `RUST_LOG` value
/// wins (first level token), otherwise the configured default is kept.
pub fn initial_level(default: &str) -> String {
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        for part in rust_log.split([',', ':']) {
            if let Some(c) = canonical_level(part.trim()) {
                return c.to_string();
            }
        }
    }
    default.to_string()
}

/// Dynamic severity filter, cloneable and `Send + Sync`.
#[derive(Clone, Debug)]
pub struct DynLevelFilter {
    state: Arc<AtomicU8>,
}

impl DynLevelFilter {
    /// Build from the effective startup level (config default, RUST_LOG aware).
    pub fn from_config(default_level: &str) -> Self {
        Self::new(&initial_level(default_level))
    }

    /// Build from an explicit level name.
    pub fn new(level: &str) -> Self {
        Self {
            state: Arc::new(AtomicU8::new(index_of(level))),
        }
    }

    /// Current canonical level name.
    pub fn name(&self) -> String {
        let idx = self.state.load(Ordering::Relaxed).clamp(1, 5) as usize - 1;
        LEVELS[idx].to_string()
    }

    /// Update the threshold. Returns an error for unknown names.
    pub fn set(&self, name: &str) -> Result<(), String> {
        match canonical_level(name) {
            Some(c) => {
                self.state
                    .store(index_of(c), Ordering::Relaxed);
                Ok(())
            }
            None => Err(format!(
                "logging.level must be one of trace/debug/info/warn/error (got '{}')",
                name
            )),
        }
    }
}

impl<S: Subscriber> Filter<S> for DynLevelFilter {
    fn enabled(&self, meta: &Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        let stored = self.state.load(Ordering::Relaxed);
        let event = level_index(meta.level());
        // High-frequency instrumentation (sqlx emits one DEBUG event per
        // executed statement, SQL text included) is gated one notch stricter
        // than the global level: at DEBUG it would otherwise flood the log
        // file on every dashboard poll. Such events surface only at TRACE;
        // sqlx WARN/ERROR records (event > DEBUG) are never affected.
        if event <= 2 && is_verbose_noise_target(meta.target()) {
            return stored == 1; // TRACE
        }
        event >= stored
    }
}

/// Targets whose per-event DEBUG/TRACE output is pure instrumentation noise
/// below TRACE. Prefix matching keeps future sqlx targets covered too.
fn is_verbose_noise_target(target: &str) -> bool {
    target.starts_with("sqlx")
}
