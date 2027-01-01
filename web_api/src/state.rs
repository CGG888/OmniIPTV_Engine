//! Application state shared across handlers
//!
//! Uses Arc<RwLock<>> for thread-safe concurrent access.

use omni_core_logic::channel_manager::{
    Channel, ChannelSource, FailoverConfig, FailoverOrchestrator, SourceHealth, SourceType,
    WatchdogTunables,
};
use omni_core_logic::epg_cfg::EpgRuntimeCfg;
use omni_core_logic::epg_jobs::EpgRuntime;
use omni_core_logic::epg_matcher::EpgMatcher;
use omni_core_logic::settings::Settings;
use omni_core_logic::timeshift::TimeshiftRouter;
use omni_core_network::{
    parse_multicast_addr, ChannelRegistry, PolicyChannel, SourceAddr, SourcePolicy,
};
use sqlx::{Pool, Sqlite};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::host_stats::HostStats;
use crate::log_filter::DynLevelFilter;
use crate::playback_catalog::PlaybackCatalog;
use omni_core_network::PlaybackLookup;

/// Runtime-settings keys persisted in the `settings` table.
pub const KEY_SOURCE_POLICY_ENABLED: &str = "source_policy_enabled";
pub const KEY_IMPORT_GROUP_ENABLED: &str = "import_group_enabled";
pub const KEY_SOURCE_FOLLOW_ENABLED: &str = "source_follow_enabled";
/// Outward playlist-export toggles (console 对外接口 page). Read from the
/// `settings` table on every request (playlist generation is not a hot path),
/// defaulting to ON when the row is absent.
pub const KEY_EXPORT_M3U_ENABLED: &str = "export_m3u_enabled";
pub const KEY_EXPORT_JSON_ENABLED: &str = "export_json_enabled";
/// Per-entry switches for the keyed (`?style=play`) variants and TXT exports.
/// Each export endpoint is gated by the switch of the style it resolves to.
pub const KEY_EXPORT_M3U_PLAY_ENABLED: &str = "export_m3u_play_enabled";
pub const KEY_EXPORT_JSON_PLAY_ENABLED: &str = "export_json_play_enabled";
pub const KEY_EXPORT_TXT_ENABLED: &str = "export_txt_enabled";
pub const KEY_EXPORT_TXT_PLAY_ENABLED: &str = "export_txt_play_enabled";
/// Export quality-label rule (console 对外接口 → 频道播放列表). Persisted in
/// the `settings` table and read on each export request, so edits apply to the
/// next playlist download without a restart. Defaults preserve the stored
/// `extra.tag` byte-for-byte.
pub const KEY_EXPORT_LABEL_ENABLED: &str = "export_label_enabled";
pub const KEY_EXPORT_LABEL_TEMPLATE: &str = "export_label_template";
pub const DEFAULT_EXPORT_LABEL_TEMPLATE: &str = "{operator}-{mode}-{quality}";
/// Runtime EPG/logos configuration (one JSON blob; overrides `[epg]` /
/// `[epg.logo]` while present — the settings-page "EPG / 台标" panel).
pub const KEY_EPG_CFG: &str = "epg_cfg";
/// Legacy `/logos/<old-key>` -> canonical `<new-key>` map maintained by logo
/// migration so old external URLs keep resolving after the `std_key` switch.
pub const KEY_LOGO_LEGACY_KEYS: &str = "logo_legacy_keys";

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

/// Read a persisted runtime boolean setting; `dflt` applies when the row is
/// absent or unreadable. "0" is the only false value (any other content = true).
pub async fn runtime_bool_setting(pool: &Pool<Sqlite>, key: &str, dflt: bool) -> bool {
    db_setting(pool, key)
        .await
        .map(|v| v != "0")
        .unwrap_or(dflt)
}

/// Read a persisted runtime string setting; `None` when the row is absent.
pub async fn runtime_string_setting(pool: &Pool<Sqlite>, key: &str) -> Option<String> {
    db_setting(pool, key).await
}

/// Live quality-probe parameters. Config-file saves overlay these so enabling
/// the probe or changing its timeout/concurrency takes effect immediately
/// instead of waiting for a process restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeRuntimeCfg {
    pub enabled: bool,
    pub timeout_ms: u32,
    pub concurrency: u32,
}

impl ProbeRuntimeCfg {
    pub fn clamped(enabled: bool, timeout_ms: u32, concurrency: u32) -> Self {
        Self {
            enabled,
            timeout_ms: timeout_ms.clamp(200, 30_000),
            concurrency: concurrency.clamp(1, 16),
        }
    }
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
    /// Single-flight EPG fetch job runtime (additive; gated by the runtime
    /// EPG switch).
    pub epg_runtime: Arc<EpgRuntime>,
    /// Runtime EPG/logos configuration overlay (`settings` table JSON blob;
    /// seeded from `[epg]`/`[epg.logo]` at boot). Sync lock on purpose — every
    /// consumer snapshots the small struct and never holds the guard across an
    /// `.await`.
    pub epg_cfg: Arc<std::sync::RwLock<EpgRuntimeCfg>>,
    /// Logo download pass single-flight flag (fire-and-forget worker).
    pub logo_busy: Arc<AtomicBool>,
    /// Another logo pass was requested while `logo_busy` was held (for example
    /// right after a channel logo edit). The running pass loops once more so
    /// the edited URL is picked up even if its candidate query already ran.
    pub logo_refetch_pending: Arc<AtomicBool>,
    /// The next queued pass should also refresh already-healthy logos.
    pub logo_refetch_all: Arc<AtomicBool>,
    /// Timeshift router
    pub timeshift_router: Arc<RwLock<TimeshiftRouter>>,
    /// Live multicast channel registry owned by the front streaming server
    /// (shared so REST handlers can expose connection diagnostics).
    pub streaming_registry: Arc<ChannelRegistry>,
    /// Join-admission policy (one active multicast source per logical channel)
    /// shared with the front server; rebuilt on channel load/import/switch.
    pub source_policy: Arc<SourcePolicy>,
    /// Active **unicast** proxy sessions (HTTP/HLS/RTSP live + catch-up). The
    /// channel registry only knows multicast joins, so without this the status
    /// page showed nothing at all for unicast/回看 playback.
    pub unicast_sessions: Arc<crate::unicast_sessions::Registry>,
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
    /// Effective log-level filter (atomic-backed, no tracing reload types),
    /// adjustable via `PUT /api/settings` → `logging.level` (not persisted).
    pub log_filter: DynLevelFilter,
    /// Connected WebSocket console clients.
    pub ws_connections: Arc<AtomicUsize>,
    /// Public address the engine is listening on.
    pub public_addr: String,
    /// Path of the config file the engine loaded at startup (managed by the
    /// config-file endpoints; never client-supplied).
    pub config_path: String,
    /// Server start time (for uptime calculation)
    pub start_time: std::time::Instant,
    /// Host-level CPU/memory/network metrics (1 s background sampler).
    ///
    /// Network = the **IPTV interfaces from `[network]` only** (line total), not
    /// the whole host — see `host_stats`' module docs.
    pub host_stats: Arc<HostStats>,
    /// Playback-scoped RX/TX ledger (1 s background sampler, see
    /// [`crate::playback_traffic`]): the numbers `/status` leads with, matched by
    /// multicast `ip:port` / unicast upstream `host:port`.
    pub playback_traffic: Arc<crate::playback_traffic::PlaybackTraffic>,
    /// Symbolic playback catalog (`/play` keys -> source records). Shared with
    /// the front server through [`PlaybackCatalog::lookup`].
    pub playback_catalog: Arc<PlaybackCatalog>,
    /// Destination policy for anonymous unicast proxy requests.
    pub upstream_policy: Arc<crate::upstream_policy::UpstreamPolicy>,
    /// Bounds simultaneous upstream transfers; held for the response body's lifetime.
    pub upstream_slots: Arc<tokio::sync::Semaphore>,
    /// Live quality-probe parameters (seeded from `[network]` at boot, updated
    /// immediately by `PUT /api/config/file/fields`).
    pub probe_runtime: Arc<std::sync::RwLock<ProbeRuntimeCfg>>,
    /// Unified source plane: per-source health for unicast sources, shared
    /// HTTP-TS / RTSP upstreams, HLS manifest coalescing and QoS counters.
    pub source_plane: Arc<crate::source_plane::SourcePlane>,
}

/// Interface names `[network]` declares as the engine's IPTV line(s).
///
/// Order is the declaration order (multicast → unicast → FCC) so the panel's
/// "IPTV 线路 eth2,eth3" reads the way the file does; blanks are dropped (an
/// unset key is `None`, and an empty string means "not set" everywhere else in
/// that section).
fn iptv_ifaces(settings: &Settings) -> Vec<String> {
    [
        settings.network.multicast_interface.as_deref(),
        settings.network.unicast_interface.as_deref(),
        settings.network.fcc_interface.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .collect()
}

impl AppState {
    pub async fn new(
        db: Pool<Sqlite>,
        settings: Arc<Settings>,
        public_addr: String,
        streaming_registry: Arc<ChannelRegistry>,
        source_policy: Arc<SourcePolicy>,
        log_filter: DynLevelFilter,
        config_path: String,
        playback_lookup: PlaybackLookup,
    ) -> Self {
        // Seed the data-driven portal profile / region catalog once. Existing
        // rows (including console edits) are preserved by INSERT OR IGNORE.
        if let Err(e) = crate::portal_profiles::seed_builtins(&db).await {
            tracing::warn!("portal profile seed failed: {}", e);
        }
        // Optional external operator data directory (OMNI_PORTAL_DATA_DIR or
        // /etc/omni-iptv/portals): applied on top of builtin seeds; failures
        // keep the builtin data and never block startup.
        match crate::portal_profiles::load_portal_data_dir(&db).await {
            Ok(Some(_)) => tracing::info!("external portal data directory loaded"),
            Ok(None) => {}
            Err(e) => tracing::warn!("external portal data load failed (builtin data kept): {}", e),
        }
        if settings.portal.legacy_migration {
            if let Err(e) =
                crate::portal_profiles::migrate_legacy_line_bindings(&db, &settings).await
            {
                tracing::warn!("legacy line binding migration failed: {}", e);
            }
        }
        if let Err(e) = crate::handlers::migrate_legacy_source_url_egress(&db).await {
            tracing::warn!("legacy source URL egress cleanup failed: {}", e);
        }
        let _ = crate::handlers::migrate_legacy_groups(&db).await;
        // Wire [failover] / [epg] / [timeshift] from the loaded settings instead
        // of each subsystem's Default. The EPG/logos values come from the
        // runtime overlay first: a saved `epg_cfg` row overrides [epg]/[epg.logo]
        // (matcher + job gate + every consumer read it at runtime).
        let saved_epg_cfg = db_setting(&db, KEY_EPG_CFG).await;
        let epg_cfg_loaded: EpgRuntimeCfg = saved_epg_cfg
            .as_deref()
            .and_then(|raw| serde_json::from_str::<EpgRuntimeCfg>(raw).ok())
            .unwrap_or_else(|| EpgRuntimeCfg::from(&settings.epg));
        let logo_index_dir = crate::logo_index::data_dir(&epg_cfg_loaded.logo.dir);
        match crate::logo_index::load_from_dir(&logo_index_dir) {
            Ok(true) => tracing::info!(
                dir = %logo_index_dir.display(),
                "logo index loaded from runtime data directory"
            ),
            Ok(false) => tracing::info!(
                dir = %logo_index_dir.display(),
                "logo index uses embedded baseline (no runtime index on disk)"
            ),
            Err(e) => tracing::warn!(
                dir = %logo_index_dir.display(),
                error = %e,
                "runtime logo index invalid; embedded baseline kept"
            ),
        }
        if saved_epg_cfg.is_some() && epg_cfg_loaded.logo.dir != settings.epg.logo.dir {
            tracing::warn!(
                runtime_dir = %epg_cfg_loaded.logo.dir,
                config_dir = %settings.epg.logo.dir,
                "runtime setting epg_cfg overrides [epg.logo].dir from config.toml; /logos/* serves the runtime directory"
            );
        }
        if epg_cfg_loaded.logo.enabled
            && epg_cfg_loaded.logo.mode.eq_ignore_ascii_case("local")
            && !std::path::Path::new(&epg_cfg_loaded.logo.dir).is_dir()
        {
            tracing::warn!(
                dir = %epg_cfg_loaded.logo.dir,
                "logo directory does not exist; /logos/* requests will return 404 until it is created or epg.logo.dir is corrected"
            );
        }
        let channel_manager = Arc::new(RwLock::new(FailoverOrchestrator::new(
            settings.failover.clone(),
        )));
        let epg_matcher = Arc::new(RwLock::new(EpgMatcher::new(
            epg_cfg_loaded.to_epg_matcher_config(),
        )));
        // EPG fetch job state machine; enabled flag mirrors the runtime switch.
        let epg_runtime = EpgRuntime::new(epg_cfg_loaded.enabled);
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

        // Unicast / catch-up session bookkeeping, seeded from `[server]
        // unicast_session_idle_secs` (was hard-coded to 30 s) and runtime-hot:
        // saving the setting applies to the live registry.
        let unicast_sessions = crate::unicast_sessions::Registry::new();
        unicast_sessions.set_idle_secs(settings.server.unicast_session_idle_secs);

        // Resolved before the struct literal: both handles are moved into `Self`
        // below, and the interface list needs `settings`, which is moved too.
        //
        // ① The IPTV interfaces the host line total covers. `[network]` needs a
        //    restart to change, so resolving once here is exact, not a cache.
        // ② The playback-scoped traffic ledger (the numbers /status leads with):
        //    it samples the channel registry + the unicast-session registry, so it
        //    can only ever see traffic that belongs to a play.
        // Line-bound NICs may differ from the global [network] defaults; include
        // every enabled line's portal/multicast/unicast/FCC interface so the
        // host line total covers all IPTV lines instead of only the defaults.
        let mut iptv_ifaces = iptv_ifaces(&settings);
        if let Ok(rows) = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT COALESCE(portal_interface,''), COALESCE(multicast_interface,''),
                    COALESCE(unicast_interface,''), COALESCE(fcc_interface,'')
               FROM line_bindings WHERE COALESCE(enabled,1)=1",
        )
        .fetch_all(&db)
        .await
        {
            for (portal, mcast, unicast, fcc) in rows {
                for name in [portal, mcast, unicast, fcc] {
                    let name = name.trim();
                    if !name.is_empty() && !iptv_ifaces.iter().any(|n| n == name) {
                        iptv_ifaces.push(name.to_string());
                    }
                }
            }
        }
        let playback_traffic = crate::playback_traffic::PlaybackTraffic::start(
            Arc::clone(&streaming_registry),
            Arc::clone(&unicast_sessions),
        );

        // Symbolic playback catalog: build the first snapshot before serving
        // (the front server shares the same lookup so multicast `/play` keys
        // resolve to IGMP + splice).
        let playback_catalog = Arc::new(PlaybackCatalog::new(playback_lookup));
        {
            let channels = channel_manager.read().await.get_channels().await;
            playback_catalog.rebuild(&db, &settings, &channels).await;
        }

        let upstream_policy = Arc::new(crate::upstream_policy::UpstreamPolicy::from_allowlist(
            &settings.network.upstream_private_allowlist,
        ));
        let upstream_slots = Arc::new(tokio::sync::Semaphore::new(
            settings.network.max_concurrent_upstreams.clamp(1, 4096),
        ));
        let probe_runtime = Arc::new(std::sync::RwLock::new(ProbeRuntimeCfg::clamped(
            settings.network.quality_probe_enabled,
            settings.network.quality_probe_timeout_ms,
            settings.network.quality_probe_concurrency,
        )));
        let source_plane = crate::source_plane::SourcePlane::new(
            crate::qos::QosRuntime::from_settings(&settings.qos),
        );
        let state = Self {
            db,
            settings,
            channel_manager,
            epg_matcher,
            epg_runtime,
            epg_cfg: Arc::new(std::sync::RwLock::new(epg_cfg_loaded)),
            logo_busy: Arc::new(AtomicBool::new(false)),
            logo_refetch_pending: Arc::new(AtomicBool::new(false)),
            logo_refetch_all: Arc::new(AtomicBool::new(false)),
            timeshift_router,
            streaming_registry,
            source_policy,
            unicast_sessions,
            app_settings,
            watchdog_tunables: Arc::clone(&watchdog_tunables),
            failover_runtime,
            log_filter,
            ws_connections: Arc::new(AtomicUsize::new(0)),
            public_addr,
            config_path,
            start_time: std::time::Instant::now(),
            host_stats: HostStats::start(iptv_ifaces),
            playback_traffic,
            playback_catalog,
            upstream_policy,
            upstream_slots,
            probe_runtime,
            source_plane,
        };

        // Start the no-data watchdog (auto source switch + persistence of the
        // verdict); it reads the shared tunables every poll round so runtime
        // adjustments take effect immediately.
        crate::auto_failover::spawn(
            wd_db,
            wd_cm,
            wd_reg,
            wd_pol,
            watchdog_tunables,
            Arc::clone(&state.source_plane),
        );
        state
    }

    /// Current live quality-probe parameters.
    pub fn probe_runtime_cfg(&self) -> ProbeRuntimeCfg {
        *self.probe_runtime.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Replace live quality-probe parameters (clamped to the same bounds as
    /// the config-file validator).
    pub fn set_probe_runtime_cfg(&self, cfg: ProbeRuntimeCfg) {
        *self
            .probe_runtime
            .write()
            .unwrap_or_else(|e| e.into_inner()) =
            ProbeRuntimeCfg::clamped(cfg.enabled, cfg.timeout_ms, cfg.concurrency);
    }

    /// Rebuild the join-admission policy from the current channel manager
    /// state (call after channel import / active-source switch).
    pub async fn refresh_policy(&self) {
        refresh_policy_from(&self.channel_manager, &self.source_policy).await;
        // Channel/source mutations funnel through here; keep key/catalog routes
        // in sync immediately (keys are persistent, so unchanged sources keep
        // their existing source_key).
        crate::playback_catalog::refresh_playback_catalog(self).await;
    }

    /// Rebuild the symbolic playback catalog explicitly (interface profile /
    /// key changes that do not go through `refresh_policy`).
    pub async fn refresh_playback_catalog(&self) {
        crate::playback_catalog::refresh_playback_catalog(self).await;
    }

    /// Rebuild the in-memory channel manager from the persisted rows. A
    /// full-sync import may update / add / remove arbitrary channels, so after
    /// it commits we reload everything to keep memory == DB (this also drops
    /// stale duplicate entries the old append importer could leave behind).
    pub async fn reload_channels(&self) {
        let channels = fetch_channels_from_db(&self.db).await;
        self.channel_manager
            .write()
            .await
            .replace_channels(channels)
            .await;
    }

    /// Connected WebSocket console clients (diagnostics).
    pub fn ws_connection_count(&self) -> usize {
        self.ws_connections.load(Ordering::Relaxed)
    }

    /// Snapshot the runtime EPG/logos configuration (clone; no guard held).
    pub fn epg_runtime_cfg(&self) -> EpgRuntimeCfg {
        self.epg_cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Runtime EPG/logos master switch (single source for every gate check).
    pub fn epg_enabled(&self) -> bool {
        self.epg_runtime_cfg().enabled
    }

    /// Runtime logo-pipeline switch. Independent from [`Self::epg_enabled`]: the
    /// settings page exposes both separately, so the EPG timeline can stay on
    /// while logo download/hosting is off (and the other way round). Nothing in
    /// the logo pipeline depends on the EPG timeline being enabled.
    pub fn logos_enabled(&self) -> bool {
        self.epg_runtime_cfg().logo.enabled
    }

    /// Replace the runtime EPG/logos configuration (settings-page save).
    pub fn set_epg_runtime_cfg(&self, cfg: EpgRuntimeCfg) {
        *self.epg_cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg;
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

/// Read every logical channel row (channel id == number) into `Channel`
/// objects with sources parsed; ordered by number for deterministic reloads.
async fn fetch_channels_from_db(db: &Pool<Sqlite>) -> Vec<Channel> {
    // `active_source` is persisted by every writer (import / manual switch /
    // equivalent-source dedupe) — it must be read back here too, otherwise a
    // restart silently resets each channel to its first source.
    let rows: Vec<(String, String, Option<i64>, String, i64)> = sqlx::query_as(
        "SELECT channel_id, name, number, sources, COALESCE(active_source, 0)
         FROM logical_channels ORDER BY number",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .map(|(_channel_id, name, number, sources_json, active_source)| {
            let sources = parse_sources_from_json(&sources_json);
            let clamped = clamp_active_source(active_source, sources.len());
            if clamped != active_source.max(0) as usize {
                tracing::warn!(
                    "channel {} stored active_source {} is out of range for {} source(s); using {}",
                    number.unwrap_or(0),
                    active_source,
                    sources.len(),
                    clamped
                );
            }
            Channel {
                id: number.unwrap_or(0) as u32,
                name,
                sources,
                active_source: clamped,
                last_switch: std::time::Instant::now(),
            }
        })
        .collect()
}

/// Clamp a persisted `active_source` to a valid index into `len` sources.
///
/// `Channel::get_active_source()` is `sources.get(active_source)`, so an
/// out-of-range value makes the channel look like it has no playable source at
/// all — which is exactly what happens when sources were removed after the
/// index was written. Empty list → 0 (nothing to point at).
fn clamp_active_source(stored: i64, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (stored.max(0) as usize).min(len - 1)
    }
}

/// Load channels from database into channel manager (boot path).
async fn load_channels_from_db(
    db: &Pool<Sqlite>,
    channel_manager: &Arc<RwLock<FailoverOrchestrator>>,
) {
    let channels = fetch_channels_from_db(db).await;
    let count = channels.len();
    for channel in channels {
        channel_manager.write().await.add_channel(channel).await;
    }

    tracing::info!("Loaded {} channels from database", count);
}

/// Parse sources from JSON without needing ChannelSource to implement Deserialize.
///
/// **Only `url` is mandatory** (a source without one cannot be played, so it is
/// dropped — with a warning). `id` / `name` / `priority` fall back to
/// deterministic defaults; previously a missing `name`, `priority` or `id` made
/// the whole element disappear **silently**, which presented as "the channel
/// lost sources after a restart" while the DB row still listed them.
fn parse_sources_from_json(json: &str) -> Vec<ChannelSource> {
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        let trimmed = json.trim();
        if !trimmed.is_empty() && trimmed != "[]" {
            let snippet: String = trimmed.chars().take(120).collect();
            tracing::warn!("sources JSON is not an array (ignored): {}", snippet);
        }
        return Vec::new();
    };

    let mut dropped = 0usize;
    let mut defaulted = 0usize;
    let parsed: Vec<ChannelSource> = values
        .into_iter()
        .enumerate()
        .filter_map(|(index, v)| {
            let Some(url) = v
                .get("url")
                .and_then(|u| u.as_str())
                .map(str::trim)
                .filter(|u| !u.is_empty())
            else {
                dropped += 1;
                return None;
            };
            let id = v
                .get("id")
                .and_then(|x| x.as_u64())
                .map(|x| x as u32)
                .unwrap_or(index as u32 + 1); // import writes 1-based ids
            let name = match v
                .get("name")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                Some(n) => n.to_string(),
                None => {
                    defaulted += 1;
                    url.to_string()
                }
            };
            let priority = match v.get("priority").and_then(|x| x.as_u64()) {
                Some(p) => p as u8,
                None => {
                    defaulted += 1;
                    1
                }
            };
            // Operator/domain label (M3 #34). Absent/blank = the default domain,
            // which is what every pre-domain row means.
            let domain = v
                .get("domain")
                .and_then(|x| x.as_str())
                .map(|d| d.trim().to_ascii_lowercase())
                .unwrap_or_default();
            // Catch-up (回看) metadata, as written by the importer. Absent on
            // every row stored before this landed, which is exactly "no catch-up".
            let catchup = v
                .get("catchup")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let catchup_source = v
                .get("catchup_source")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let catchup_days = v
                .get("catchup_days")
                .and_then(|x| x.as_u64())
                .map(|d| d.min(u32::MAX as u64) as u32);
            let catchup_supported = v.get("catchup_supported").and_then(|x| x.as_bool());
            let catchup_window_days = v
                .get("catchup_window_days")
                .and_then(|x| x.as_u64())
                .map(|d| d.min(u32::MAX as u64) as u32);
            // Explicit source family (P1). Legacy rows omit it and fall back
            // to the historical URL-shape inference.
            let source_type = v
                .get("source_type")
                .and_then(|x| x.as_str())
                .and_then(SourceType::parse)
                .unwrap_or_else(|| SourceType::infer(url));
            // Attributes this engine does not interpret yet (round-trip safety).
            // Numeric values from the quality probe (width/height) are kept as
            // text so the runtime view and PATCH writes do not drop them.
            // `fps` is a retired legacy quality metric: drop it on read so it
            // is never exposed or written back as part of quality metadata.
            let extra = v
                .get("extra")
                .and_then(|x| x.as_object())
                .map(|o| {
                    o.iter()
                        .filter(|(k, _)| k.as_str() != "fps")
                        .filter_map(|(k, val)| match val {
                            serde_json::Value::String(s) => Some((k.clone(), s.to_string())),
                            serde_json::Value::Number(n) => Some((k.clone(), n.to_string())),
                            serde_json::Value::Bool(b) => Some((k.clone(), b.to_string())),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();

            Some(ChannelSource {
                id,
                name,
                url: url.to_string(),
                priority,
                source_type,
                domain,
                role: v
                    .get("role")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                owner: v
                    .get("owner")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                region: v
                    .get("region")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                service_region: v
                    .get("service_region")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                line_id: v.get("line_id").and_then(|x| x.as_i64()).unwrap_or(0),
                interface_id: v.get("interface_id").and_then(|x| x.as_i64()).unwrap_or(0),
                catchup,
                catchup_source,
                catchup_days,
                catchup_supported,
                catchup_window_days,
                extra,
                health: SourceHealth::Healthy,
                last_check: std::time::Instant::now(),
                consecutive_failures: 0,
            })
        })
        .collect();

    if dropped > 0 {
        tracing::warn!(
            "{} source(s) dropped: no usable `url` in the stored sources JSON",
            dropped
        );
    }
    if defaulted > 0 {
        tracing::info!(
            "{} source field(s) missing name/priority — filled with defaults (source kept)",
            defaulted
        );
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_source_is_clamped_to_the_source_list() {
        // In range: untouched.
        assert_eq!(clamp_active_source(2, 3), 2);
        assert_eq!(clamp_active_source(0, 3), 0);
        // Sources shrank after the index was written: clamp instead of pointing
        // past the end (which `get_active_source()` would report as "no source").
        assert_eq!(clamp_active_source(5, 3), 2);
        // Negative / empty are safe.
        assert_eq!(clamp_active_source(-1, 3), 0);
        assert_eq!(clamp_active_source(0, 0), 0);
        assert_eq!(clamp_active_source(7, 0), 0);
    }

    #[test]
    fn sources_missing_optional_fields_are_kept() {
        // `name` and `priority` absent (the reported silent-loss case).
        let parsed = parse_sources_from_json(r#"[{"id":1,"url":"rtp://239.1.1.1:5146"}]"#);
        assert_eq!(
            parsed.len(),
            1,
            "a source without name/priority must survive"
        );
        assert_eq!(parsed[0].name, "rtp://239.1.1.1:5146");
        assert_eq!(parsed[0].priority, 1);
        assert_eq!(parsed[0].id, 1);

        // `id` absent → 1-based position.
        let parsed = parse_sources_from_json(
            r#"[{"url":"rtp://239.1.1.1:5146"},{"url":"rtp://239.1.1.2:5146"}]"#,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, 1);
        assert_eq!(parsed[1].id, 2);
    }

    #[test]
    fn sources_read_the_catchup_declaration() {
        let parsed = parse_sources_from_json(
            r#"[{"id":1,"url":"http://10.0.0.5:8080/a","catchup":"default","catchup_source":"?playseek=${(b)}","catchup_days":7,"catchup_supported":false,"catchup_window_days":3},{"id":2,"url":"http://10.0.0.6:8080/b","catchup_supported":true}]"#,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].catchup_supported, Some(false));
        assert_eq!(parsed[0].catchup_window_days, Some(3));
        assert_eq!(parsed[1].catchup_supported, Some(true));
        assert_eq!(parsed[1].catchup_window_days, None);
        // Old rows without the keys stay None.
        let legacy = parse_sources_from_json(r#"[{"id":1,"url":"http://10.0.0.5:8080/a"}]"#);
        assert_eq!(legacy[0].catchup_supported, None);
        assert_eq!(legacy[0].catchup_window_days, None);
    }

    #[test]
    fn sources_read_explicit_source_type_and_keep_numeric_extra() {
        let parsed = parse_sources_from_json(
            r#"[{"id":1,"url":"http://gateway/udp/239.1.1.1:5140"},{"id":2,"url":"http://h/a.m3u8","source_type":"unicast"},{"id":3,"url":"http://h/b.m3u8","source_type":"multicast","extra":{"width":1920,"height":1080,"fps":50.0,"quality":"HD"}}]"#,
        );
        assert_eq!(parsed.len(), 3);
        // Legacy row without the field still infers the gateway multicast shape.
        assert_eq!(parsed[0].source_type, SourceType::Multicast);
        assert_eq!(parsed[1].source_type, SourceType::Unicast);
        // An explicit value wins over URL inference, and numeric extras survive;
        // the retired legacy `fps` metric is dropped on read.
        assert_eq!(parsed[2].source_type, SourceType::Multicast);
        assert_eq!(parsed[2].extra.get("width"), Some(&"1920".to_string()));
        assert_eq!(parsed[2].extra.get("height"), Some(&"1080".to_string()));
        assert_eq!(parsed[2].extra.get("quality"), Some(&"HD".to_string()));
        assert!(!parsed[2].extra.contains_key("fps"));
    }

    #[test]
    fn sources_without_url_are_dropped_not_kept_broken() {
        let parsed = parse_sources_from_json(
            r#"[{"id":1,"name":"a","priority":1},{"id":2,"name":"b","url":"","priority":2},{"id":3,"url":"rtp://239.1.1.3:5146","priority":3}]"#,
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].url, "rtp://239.1.1.3:5146");
    }

    #[test]
    fn malformed_sources_json_is_empty_not_a_panic() {
        assert!(parse_sources_from_json("not json").is_empty());
        assert!(parse_sources_from_json(r#"{"a":1}"#).is_empty());
        assert!(parse_sources_from_json("").is_empty());
    }
}
