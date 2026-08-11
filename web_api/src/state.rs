//! Application state shared across handlers
//!
//! Uses Arc<RwLock<>> for thread-safe concurrent access.

use std::sync::Arc;
use tokio::sync::RwLock;
use omni_core_logic::channel_manager::FailoverOrchestrator;
use omni_core_logic::epg_matcher::EpgMatcher;
use omni_core_logic::timeshift::TimeshiftRouter;
use sqlx::{Sqlite, Pool};

/// Application shared state
pub struct AppState {
    /// Database connection pool (SQLite)
    pub db: Pool<Sqlite>,
    /// Channel manager with failover
    pub channel_manager: Arc<RwLock<FailoverOrchestrator>>,
    /// EPG matcher
    pub epg_matcher: Arc<RwLock<EpgMatcher>>,
    /// Timeshift router
    pub timeshift_router: Arc<RwLock<TimeshiftRouter>>,
    /// Server start time (for uptime calculation)
    pub start_time: std::time::Instant,
}

impl AppState {
    pub fn new(db: Pool<Sqlite>) -> Self {
        Self {
            db,
            channel_manager: Arc::new(RwLock::new(FailoverOrchestrator::new(omni_core_logic::channel_manager::FailoverConfig::default()))),
            epg_matcher: Arc::new(RwLock::new(EpgMatcher::default())),
            timeshift_router: Arc::new(RwLock::new(TimeshiftRouter::default())),
            start_time: std::time::Instant::now(),
        }
    }

    /// Get server uptime in seconds
    pub fn uptime_secs(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }
}
