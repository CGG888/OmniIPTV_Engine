//! Application state shared across handlers
//!
//! Uses Arc<RwLock<>> for thread-safe concurrent access.

use std::sync::Arc;
use tokio::sync::RwLock;
use omni_core_logic::channel_manager::{FailoverOrchestrator, Channel};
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
    pub async fn new(db: Pool<Sqlite>) -> Self {
        let channel_manager = Arc::new(RwLock::new(FailoverOrchestrator::new(omni_core_logic::channel_manager::FailoverConfig::default())));

        // Load channels from database into memory
        load_channels_from_db(&db, &channel_manager).await;

        Self {
            db,
            channel_manager,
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

/// Load channels from database into channel manager
async fn load_channels_from_db(db: &Pool<Sqlite>, channel_manager: &Arc<RwLock<FailoverOrchestrator>>) {
    // Load logical channels
    let channels: Vec<(String, String, Option<i64>, String)> = sqlx::query_as(
        "SELECT channel_id, name, number, sources FROM logical_channels"
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();

    for (channel_id, name, number, sources_json) in channels {
        // Parse sources JSON
        let sources: Vec<omni_core_logic::channel_manager::ChannelSource> =
            serde_json::from_str(&sources_json).unwrap_or_default();

        let channel = Channel {
            id: number.unwrap_or(0) as u32,
            name,
            sources,
            active_source: 1,
            last_switch: std::time::Instant::now(),
        };

        channel_manager.write().await.add_channel(channel).await;
    }

    tracing::info!("Loaded {} channels from database", channels.len());
}
