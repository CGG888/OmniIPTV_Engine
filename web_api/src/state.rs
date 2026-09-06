//! Application state shared across handlers
//!
//! Uses Arc<RwLock<>> for thread-safe concurrent access.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use omni_core_logic::channel_manager::{
    Channel, ChannelSource, FailoverConfig, FailoverOrchestrator, SourceHealth, WatchdogTunables,
};
use omni_core_logic::epg_matcher::EpgMatcher;
use omni_core_logic::settings::Settings;
use omni_core_logic::timeshift::TimeshiftRouter;
use omni_core_network::{
    ChannelRegistry, PolicyChannel, SourceAddr, SourcePolicy, parse_multicast_addr,
};
use sqlx::{Sqlite, Pool};
use tracing_subscriber::{reload, EnvFilter, Registry};

use crate::host_stats::HostStats;

/// Runtime-settings keys persisted in the `settings` table.
pub const KEY_SOURCE_POLICY_ENABLED: &str = "source_policy_enabled";
pub const KEY_IMPORT_GROUP_ENABLED: &str = "import_group_enabled";
pub const KEY_SOURCE_FOLLOW_ENABLED: &str = "source_follow_enabled";

/// Runtime toggles exposed by the console settings page.
///
/// Held in memory for hot paths (every `/rtp/` join reads the policy switch;
/// every import reads the grouping switch); every change is also persisted to
/// the `settings` table so it survives restarts.
pub struct RuntimeSettings {
    source_policy_enabled: AtomicBool,
    import_group_enabled: AtomicBool,
    /// Follow mode: a viewer connecting to a channel backup source promotes it
    /// to the channel's active source instead of being redirected.
    source_follow_enabled: AtomicBool,
}

impl RuntimeSettings {
    pub fn new(
        source_policy_enabled: bool,
        import_group_enabled: bool,
        source_follow_enabled: bool,
    ) -> Self {
        Self {
            source_policy_enabled: AtomicBool::new(source_policy_enabled),
            import_group_enabled: AtomicBool::new(import_group_enabled),
            source_follow_enabled: AtomicBool::new(source_follow_enabled),
        }
    }

    pub fn is_source_policy_enabled(&self) -> bool {
        self.source_policy_enabled.load(Ordering::Relaxed)
    }

    pub fn set_source_policy_enabled(&self, v: bool) {
        self.source_policy_enabled.store(v, Ordering::Relaxed);
    }

    pub fn is_import_group_enabled(&self) -> bool {
        self.import_group_enabled.load(Ordering::Relaxed)
    }

    pub fn set_import_group_enabled(&self, v: bool) {
        self.import_group_enabled.store(v, Ordering::Relaxed);
    }

    pub fn is_source_follow_enabled(&self) -> bool {
        self.source_follow_enabled.load(Ordering::Relaxed)
    }

    pub fn set_source_follow_enabled(&self, v: bool) {
        self.source_follow_enabled.store(v, Ordering::Relaxed);
    }
}

/// Read one runtime setting from the `settings` table.
async fn db_setting(pool: &Pool<Sqlite>, key: &str) -> Option<String> {
    sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

/// Upsert one runtime setting into the `settings` table.
pub async fn persist_setting(pool: &Pool<Sqlite>, key: &str, value: &str) {
    let _ = sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await;
}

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
    /// Runtime toggles persisted in the DB and mirrored to hot paths.
    pub app_settings: Arc<RuntimeSettings>,
    /// Live no-data watchdog tunables (adjustable at runtime via
    /// `PUT /api/settings` with a `watchdog` object; *not* persisted — a
    /// restart reverts to the `[failover.watchdog]` config values).
    pub watchdog_tunables: Arc<RwLock<WatchdogTunables>>,
    /// Live failover tunables (switch cooldown + circuit breaker params),
    /// shared with the channel manager; runtime-adjustable via
    /// `PUT /api/settings` with a `failover` object (not persisted).
    pub failover_runtime: Arc<std::sync::RwLock<FailoverConfig>>,
    /// Current effective log level (mirrors the reload filter), adjustable via
    /// `PUT /api/settings` → `logging.level` (not persisted).
    pub log_level: Arc<RwLock<String>>,
    /// Reload handle for the tracing level filter (set up in `src/main.rs`).
    pub log_reload: reload::Handle<EnvFilter, Registry>,
    /// Connected WebSocket console clients.
    pub ws_connections: Arc<AtomicUsize>,
    /// Public address the engine is listening on.
    pub public_addr: String,
    /// Server start time (for uptime calculation)
    pub start_time: std::time::Instant,
    /// Host-level CPU/memory/network metrics (1 s background sampler).
    pub host_stats: Arc<HostStats>,
}

impl AppState {
    pub async fn new(
        db: Pool<Sqlite>,
        settings: Arc<Settings>,
        public_addr: String,
        streaming_registry: Arc<ChannelRegistry>,
        source_policy: Arc<SourcePolicy>,
        log_reload: reload::Handle<EnvFilter, Registry>,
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

        // Runtime settings (persisted toggles) — defaults on first boot.
        let source_policy_enabled =
            db_setting(&db, KEY_SOURCE_POLICY_ENABLED).await.as_deref() != Some("0");
        let import_group_enabled =
            db_setting(&db, KEY_IMPORT_GROUP_ENABLED).await.as_deref() != Some("0");
        let source_follow_enabled =
            db_setting(&db, KEY_SOURCE_FOLLOW_ENABLED).await.as_deref() != Some("0");
        let app_settings = Arc::new(RuntimeSettings::new(
            source_policy_enabled,
            import_group_enabled,
            source_follow_enabled,
        ));
        source_policy.set_enabled(source_policy_enabled);
        source_policy.set_follow_enabled(source_follow_enabled);

        // Clones handed to the background no-data watchdog (started below,
        // after AppState is built — its handles must outlive the move).
        let wd_db = db.clone();
        let wd_cm = Arc::clone(&channel_manager);
        let wd_reg = Arc::clone(&streaming_registry);
        let wd_pol = Arc::clone(&source_policy);

        // Runtime-adjustable watchdog tunables, seeded from `[failover.watchdog]`
        // (defaults equal the previously hard-coded 2000 ms / 3 polls / 30 s).
        let watchdog_tunables = Arc::new(RwLock::new(settings.failover.watchdog.clone()));

        // Shared handle to the channel manager's live failover configuration
        // (breaker params + switch cooldown), used by PUT /api/settings.
        let failover_runtime = channel_manager.read().await.runtime_handle();

        // Effective log level (initial = [logging].level; runtime changes only).
        let log_level = Arc::new(RwLock::new(settings.logging.level.clone()));

        let state = Self {
            db,
            settings,
            channel_manager,
            epg_matcher,
            timeshift_router,
            streaming_registry,
            source_policy,
            app_settings,
            watchdog_tunables: Arc::clone(&watchdog_tunables),
            failover_runtime,
            log_level,
            log_reload,
            ws_connections: Arc::new(AtomicUsize::new(0)),
            public_addr,
            start_time: std::time::Instant::now(),
            host_stats: HostStats::start(),
        };

        // Start the no-data watchdog (auto source switch + persistence of the
        // verdict); it reads the shared tunables every poll round so runtime
        // adjustments take effect immediately.
        crate::auto_failover::spawn(wd_db, wd_cm, wd_reg, wd_pol, watchdog_tunables);
        state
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
/// snapshot → synchronous table replacement). Shared with the no-data
/// watchdog (auto_failover) after it switches a channel's active source.
pub(crate) async fn refresh_policy_from(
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
