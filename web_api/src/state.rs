//! Application state shared across handlers
//!
//! Uses Arc<RwLock<>> for thread-safe concurrent access.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use omni_core_logic::channel_manager::{FailoverOrchestrator, Channel, ChannelSource, SourceHealth};
use omni_core_logic::epg_matcher::EpgMatcher;
use omni_core_logic::settings::Settings;
use omni_core_logic::timeshift::TimeshiftRouter;
use omni_core_network::{
    ChannelRegistry, PolicyChannel, SourceAddr, SourcePolicy, parse_multicast_addr,
};
use sqlx::{Sqlite, Pool};

/// Application shared state
pub struct AppState {
    /// Database connection pool (SQLite)
    pub db: Pool<Sqlite>,
    /// Loaded configuration (shared, read-only at runtime)
    pub settings: Arc<Settings>,
    /// Channel manager with failover
    pub channel_manager: Arc<RwLock<FailoverOrchestrator>>,
    /// EPG matcher
    pub epg_matcher: Arc<RwLock<EpgMatcher>>,
    /// Timeshift router
    pub timeshift_router: Arc<RwLock<TimeshiftRouter>>,
    /// Live multicast channel registry owned by the front streaming server
    /// (shared so REST handlers can expose connection diagnostics).
    pub streaming_registry: Arc<ChannelRegistry>,
    /// Join-admission policy (one active multicast source per logical channel)
    /// shared with the front server; rebuilt on channel load/import/switch.
    pub source_policy: Arc<SourcePolicy>,
    /// Connected WebSocket console clients.
    pub ws_connections: Arc<AtomicUsize>,
    /// Public address the engine is listening on.
    pub public_addr: String,
    /// Server start time (for uptime calculation)
    pub start_time: std::time::Instant,
}

impl AppState {
    pub async fn new(
        db: Pool<Sqlite>,
        settings: Arc<Settings>,
        public_addr: String,
        streaming_registry: Arc<ChannelRegistry>,
        source_policy: Arc<SourcePolicy>,
    ) -> Self {
        // Wire [failover] / [epg] / [timeshift] from the loaded settings instead
        // of each subsystem's Default.
        let channel_manager = Arc::new(RwLock::new(FailoverOrchestrator::new(
            settings.failover.clone(),
        )));
        let epg_matcher = Arc::new(RwLock::new(EpgMatcher::new(
            settings.epg.to_epg_matcher_config(),
        )));
        // validate() already ran during Settings::parse, so this is Ok in
        // practice; unwrap_or_default() is a defensive fallback.
        let timeshift_router = Arc::new(RwLock::new(TimeshiftRouter::new(
            settings.timeshift.to_timeshift_config().unwrap_or_default(),
        )));

        // Load channels from database into memory
        load_channels_from_db(&db, &channel_manager).await;

        // Build the join-admission policy from the loaded channels so the
        // front server can enforce one-active-source-per-channel immediately.
        refresh_policy_from(&channel_manager, &source_policy).await;

        Self {
            db,
            settings,
            channel_manager,
            epg_matcher,
            timeshift_router,
            streaming_registry,
            source_policy,
            ws_connections: Arc::new(AtomicUsize::new(0)),
            public_addr,
            start_time: std::time::Instant::now(),
        }
    }

    /// Rebuild the join-admission policy from the current channel manager
    /// state (call after channel import / active-source switch).
    pub async fn refresh_policy(&self) {
        refresh_policy_from(&self.channel_manager, &self.source_policy).await;
    }

    /// Connected WebSocket console clients (diagnostics).
    pub fn ws_connection_count(&self) -> usize {
        self.ws_connections.load(Ordering::Relaxed)
    }

    /// Get server uptime in seconds
    pub fn uptime_secs(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }
}

/// Rebuild `policy` from every logical channel's sources (async channel
/// snapshot → synchronous table replacement).
async fn refresh_policy_from(
    channel_manager: &Arc<RwLock<FailoverOrchestrator>>,
    policy: &Arc<SourcePolicy>,
) {
    let channels = channel_manager.read().await.get_channels().await;
    policy.replace_all(collect_policy_channels(&channels));
}

/// Map logical channels to their multicast source inventory for the policy
/// table. The active multicast source is the one the engine is allowed to
/// join for this channel; non-multicast (http/rtsp) active sources yield
/// `active_multicast: None`.
fn collect_policy_channels(channels: &[Channel]) -> Vec<PolicyChannel> {
    channels
        .iter()
        .map(|c| {
            let sources: Vec<SourceAddr> = c
                .sources
                .iter()
                .filter_map(|s| parse_multicast_addr(&s.url))
                .collect();
            let active_multicast = c
                .get_active_source()
                .and_then(|s| parse_multicast_addr(&s.url));
            PolicyChannel {
                channel_id: c.id,
                sources,
                active_multicast,
            }
        })
        .collect()
}

/// Simple source parsed from JSON
#[derive(Debug)]
struct ParsedSource {
    id: u32,
    name: String,
    url: String,
    priority: u8,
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

    let count = channels.len();
    for (channel_id, name, number, sources_json) in channels {
        // Parse sources JSON manually
        let sources: Vec<ChannelSource> = parse_sources_from_json(&sources_json);

        let channel = Channel {
            id: number.unwrap_or(0) as u32,
            name,
            sources,
            active_source: 0,
            last_switch: std::time::Instant::now(),
        };

        channel_manager.write().await.add_channel(channel).await;
    }

    tracing::info!("Loaded {} channels from database", count);
}

/// Parse sources from JSON without needing ChannelSource to implement Deserialize
fn parse_sources_from_json(json: &str) -> Vec<ChannelSource> {
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };

    values
        .into_iter()
        .filter_map(|v| {
            let id = v.get("id")?.as_u64()? as u32;
            let name = v.get("name")?.as_str()?.to_string();
            // Require an explicit source URL; never fall back to a hardcoded
            // multicast address (a missing URL means the source is unusable,
            // not that it should silently point at some fixed IP).
            let url = v.get("url")?.as_str()?.to_string();
            let priority = v.get("priority")?.as_u64().unwrap_or(1) as u8;

            Some(ChannelSource {
                id,
                name,
                url,
                priority,
                health: SourceHealth::Healthy,
                last_check: std::time::Instant::now(),
                consecutive_failures: 0,
            })
        })
        .collect()
}
