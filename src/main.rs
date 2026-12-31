//! OmniIPTV Engine - Main Binary Entry Point
//!
//! This binary orchestrates all components:
//! - core_network: IGMP + splice() zero-copy streaming
//! - qos_engine: Jitter Buffer + FEC + FCC
//! - core_logic: Failover + EPG + Timeshift + config loading
//! - web_api: Axum REST API + WebSocket
//!
//! Startup order: parse CLI → load `config.toml` → init tracing from `[logging]`
//! → resolve bind address (`--bind` overrides `[server]`) → run server.

use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{info, warn};
use tracing_subscriber::{
    fmt, fmt::format::FmtSpan, layer::SubscriberExt, util::SubscriberInitExt, Layer as _,
};

use omni_web_api::log_filter::DynLevelFilter;

use omni_core_logic::database::{create_pool, recover_corrupt_file, run_migrations, Recovery};
use omni_core_logic::settings::Settings;
use omni_core_network::{start_front_server, FrontServerConfig, PlaybackLookup, SourcePolicy};
use omni_web_api::routes::create_router;
use omni_web_api::state::AppState;

mod log_fan;
mod log_local;

/// CLI arguments
#[derive(Parser, Debug)]
#[command(name = "omniiptv-engine", version)]
#[command(about = "OmniIPTV Engine - IPTV gateway turning operator multicast and unicast into HTTP streams", long_about = None)]
struct Args {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// Print a schema/drift report for the config file, then exit (0 = clean).
    #[arg(long = "config-check")]
    config_check: bool,

    /// Upgrade the config file to the current schema version in place, then exit.
    #[arg(long = "config-migrate")]
    config_migrate: bool,

    /// Write the canonical default config to PATH, then exit.
    #[arg(long = "config-export", value_name = "PATH")]
    config_export: Option<String>,

    /// Do not keep a `.bak-*` copy when --config-migrate rewrites the file.
    #[arg(long = "no-backup")]
    no_backup: bool,

    /// Server bind address, e.g. "0.0.0.0:8080" (overrides `[server]` in config)
    #[arg(short, long)]
    bind: Option<String>,

    /// Enable debug logging
    #[arg(short, long)]
    debug: bool,

    /// Repair a corrupt SQLite database before starting.
    ///
    /// Run once after a `database disk image is malformed` (SQLITE_CORRUPT,
    /// code 11) startup failure: the damaged file is kept as
    /// `<path>.corrupt-<timestamp>` and every readable page is copied into a
    /// fresh database with `VACUUM INTO`. If SQLite cannot read the file at all
    /// an empty database is created instead (channels/EPG must be re-imported);
    /// a PC with the `sqlite3` CLI can often salvage more from the kept copy
    /// (`sqlite3 <path>.corrupt-… .recover | sqlite3 fixed.db`).
    #[arg(long)]
    db_repair: bool,
}

/// Load settings from the given path.
///
/// A missing file is **not** fatal: it prints a warning and falls back to
/// `Settings::default()` (documented defaults, stderr logging) so a fresh
/// checkout still boots. Parse/validation errors are fatal — a malformed or
/// semantically invalid config must never silently boot with partial values.
fn load_settings(path: &str) -> Result<Settings, Box<dyn std::error::Error>> {
    match Settings::load(path) {
        Ok((settings, true)) => Ok(settings),
        Ok((settings, false)) => {
            eprintln!(
                "omniiptv: config file '{}' not found; starting with default settings",
                path
            );
            Ok(settings)
        }
        Err(e) => Err(format!("Failed to load config '{}': {}", path, e).into()),
    }
}

/// Report config-file drift (old schema / missing keys / unknown keys) once at
/// startup. The file is **never** rewritten here: an operator may have added
/// keys on purpose, so upgrading stays an explicit action
/// (`--config-migrate`, the console, or the package postinst).
fn warn_on_config_drift(path: &str) {
    if !std::path::Path::new(path).is_file() {
        return;
    }
    let report = omni_core_logic::config_tools::check_file(path);
    if report.drifted() {
        warn!(
            "config '{}' drifted from schema v{}: {}; upgrade with `omniiptv-engine -c {} --config-migrate`",
            path,
            report.expected_version,
            report.summary(),
            path
        );
    }
}

/// Initialize tracing/logging from `[logging]` settings.
///
/// Honors `[logging].format` (`json` / `pretty` / `full`) and, when
/// `[logging].dir` is set, writes to the rotating file **and** stderr so the
/// process stays observable through systemd/journalctl or the OpenWrt console.
///
/// The level is enforced by a [`DynLevelFilter`] (atomic-backed, no tracing
/// reload handles), so it can be changed at runtime
/// (`PUT /api/settings` → `logging.level`); formatting and output targets stay
/// fixed for the process lifetime.
///
/// Returns the `WorkerGuard` (must be held while file logging is enabled) and
/// the shared level filter.
fn init_tracing(
    settings: &Settings,
    debug: bool,
) -> (
    Option<tracing_appender::non_blocking::WorkerGuard>,
    DynLevelFilter,
) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;

    let logging = &settings.logging;

    // Effective startup level: RUST_LOG (first level token) wins, otherwise
    // [logging].level. Runtime changes go through the returned filter.
    let level_filter = DynLevelFilter::from_config(&logging.level);

    let span_events = if debug { FmtSpan::CLOSE } else { FmtSpan::NONE };
    let fmt_name = logging.format.trim().to_ascii_lowercase();
    let json_fmt = fmt_name == "json";
    let pretty_fmt = fmt_name == "pretty";

    if let Some(dir) = &logging.dir {
        if !dir.is_empty() {
            // File logging with local-midnight rotation (local date in file
            // name), mirrored to stderr. Timestamps below use local time too.
            let file_appender = log_local::DailyLocal::new(dir);
            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
            // Mirror every completed log line to the /ws log bus as well
            // (write-side push; file/stderr bytes are unchanged).
            let writer = log_fan::FanOut::new(non_blocking.and(std::io::stderr));

            if json_fmt {
                tracing_subscriber::registry()
                    .with(
                        fmt::layer()
                            .json()
                            .with_target(true)
                            .with_thread_ids(debug)
                            .with_file(debug)
                            .with_line_number(debug)
                            .with_timer(log_local::LocalTimer)
                            .with_writer(writer)
                            .with_span_events(span_events)
                            .with_ansi(false)
                            .with_filter(level_filter.clone()),
                    )
                    .init();
            } else if pretty_fmt {
                tracing_subscriber::registry()
                    .with(
                        fmt::layer()
                            .pretty()
                            .with_target(true)
                            .with_thread_ids(debug)
                            .with_timer(log_local::LocalTimer)
                            .with_writer(writer)
                            .with_span_events(span_events)
                            .with_ansi(false)
                            .with_filter(level_filter.clone()),
                    )
                    .init();
            } else {
                tracing_subscriber::registry()
                    .with(
                        fmt::layer()
                            .with_target(true)
                            .with_thread_ids(debug)
                            .with_file(debug)
                            .with_line_number(debug)
                            .with_timer(log_local::LocalTimer)
                            .with_writer(writer)
                            .with_span_events(span_events)
                            .with_ansi(false)
                            .with_filter(level_filter.clone()),
                    )
                    .init();
            }
            return (Some(guard), level_filter);
        }
    }

    // Stderr/stdout logging (default). ANSI on for human-readable full/pretty output.
    if json_fmt {
        tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .json()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .with_timer(log_local::LocalTimer)
                    .with_span_events(span_events)
                    .with_ansi(false)
                    .with_filter(level_filter.clone()),
            )
            .init();
    } else if pretty_fmt {
        tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .pretty()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_timer(log_local::LocalTimer)
                    .with_span_events(span_events)
                    .with_ansi(true)
                    .with_filter(level_filter.clone()),
            )
            .init();
    } else {
        tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .with_timer(log_local::LocalTimer)
                    .with_span_events(span_events)
                    .with_ansi(true)
                    .with_filter(level_filter.clone()),
            )
            .init();
    }

    (None, level_filter)
}

/// Read the OpenWrt timezone string from `/etc/config/system`
/// (`option timezone '…'`), if present.
fn read_openwrt_timezone() -> Option<String> {
    let text = std::fs::read_to_string("/etc/config/system").ok()?;
    for raw in text.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("option timezone") else {
            continue;
        };
        let rest = rest.trim();
        if rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2 {
            let value = &rest[1..rest.len() - 1];
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Make sure the process reports the local timezone.
///
/// `chrono::Local` follows the libc timezone, which is **UTC** when the process
/// has no `TZ` and (musl static builds) cannot consult `/etc/localtime`. OpenWrt
/// keeps its timezone in `/etc/config/system`. This runs **before** any chrono
/// use so the libc tz state initialises from the exported `TZ` on first call —
/// no explicit `tzset()` (not exported by `libc` on Linux) is required.
fn ensure_local_timezone() {
    if std::env::var_os("TZ").is_some() {
        return;
    }
    let Some(tz) = read_openwrt_timezone() else {
        return;
    };
    if tz.trim().is_empty() || tz.eq_ignore_ascii_case("UTC") {
        return;
    }
    std::env::set_var("TZ", tz);
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse CLI arguments
    let args = Args::parse();

    // Schema tooling exits before the server starts. The package postinst, ops
    // scripts and the LuCI shell all call these modes.
    if args.config_check {
        let report = omni_core_logic::config_tools::check_file(&args.config);
        println!("config: {}", args.config);
        println!("{}", report.summary());
        for key in &report.missing {
            println!("missing: {}", key);
        }
        for key in &report.unknown {
            println!("unknown: {}", key);
        }
        if report.drifted() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.config_migrate {
        let report =
            omni_core_logic::config_tools::migrate_file(&args.config, None, !args.no_backup)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        println!("{}", report.summary());
        if let Some(backup) = &report.backup {
            println!("backup: {}", backup);
        }
        return Ok(());
    }
    if let Some(out) = &args.config_export {
        let text = omni_core_logic::config_tools::canonical_toml(&Settings::default())
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        std::fs::write(out, text)?;
        println!("wrote canonical defaults to {}", out);
        return Ok(());
    }

    // Load configuration (missing file => documented defaults + warning)
    let config_path = args.config.clone();
    let settings = load_settings(&args.config)?;

    // Apply OpenWrt timezone before any tracing/chrono use (log timestamps and
    // the daily file split must follow device-local time).
    ensure_local_timezone();

    // Initialize logging from [logging]; hold the guard for the process lifetime
    // and keep the shared level filter for runtime changes.
    let (_log_guard, log_filter) = init_tracing(&settings, args.debug);

    info!("OmniIPTV Engine v{}", env!("CARGO_PKG_VERSION"));
    warn_on_config_drift(&args.config);
    for warning in settings.unwired_runtime_warnings() {
        warn!("config: {}（配置仅解析，不改变运行行为）", warning);
    }

    // Resolve bind address: --bind overrides [server] bind_address:port.
    let bind_addr: SocketAddr = match args.bind {
        Some(b) => b
            .parse()
            .map_err(|e| format!("Invalid --bind address '{}': {}", b, e))?,
        None => settings.server_socket_addr()?,
    };

    let settings = Arc::new(settings);
    info!("Starting web API server on {}", bind_addr);

    run_server(
        bind_addr,
        settings.clone(),
        log_filter,
        config_path,
        args.db_repair,
    )
    .await?;

    Ok(())
}

/// Run full server mode with web API + streaming proxy.
///
/// The **front server** owns the public `bind_addr` (config `[server]` port)
/// and handles `/rtp/:addr` with Linux splice() zero-copy. The axum API
/// server runs on an internal 127.0.0.1 listener (ephemeral port) behind the
/// front server's byte tunnel, so there is exactly one public port.
async fn run_server(
    bind_addr: SocketAddr,
    settings: Arc<Settings>,
    log_filter: DynLevelFilter,
    config_path: String,
    db_repair: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Build the DB config from [database]; this fails fast on a non-sqlite backend.
    let db_config = settings.database.to_database_config()?;
    info!("Connecting to database: {}", db_config.to_url());

    // `--db-repair`: salvage what is readable and keep the damaged file aside.
    if db_repair {
        match recover_corrupt_file(&db_config.path).await {
            Ok(Recovery::Salvaged { quarantined, bytes }) => info!(
                "数据库抢救完成：{} 字节有效数据写入 {}；原文件保留在 {}",
                bytes, db_config.path, quarantined
            ),
            Ok(Recovery::Quarantined { quarantined }) => warn!(
                "数据库无任何可读数据：原文件保留在 {}，将新建空库（频道/EPG 需重新导入）",
                quarantined
            ),
            Err(e) => warn!("数据库修复未完成（{}），继续按原文件启动", e),
        }
    }

    let pool = create_pool(&db_config)
        .await
        .map_err(|e| omni_core_logic::database::startup_error_message(&e, &db_config.path))?;

    run_migrations(&pool)
        .await
        .map_err(|e| omni_core_logic::database::startup_error_message(&e, &db_config.path))?;

    // axum binds on loopback with an OS-assigned port (internal only).
    let internal_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let internal_addr = internal_listener.local_addr()?;
    info!("Internal axum API listening on {}", internal_addr);

    // Start the front server on the public port (blocking thread).
    let net = &settings.network;
    // Admission caps: derive from the process fd limit (raising RLIMIT_NOFILE
    // when permitted) unless the operator pins them in `[network]`. The old
    // fixed caps (64 chans / 256 subs) saturated under full channel-list
    // scans and silently refused live zaps with 503s.
    let (auto_channels, auto_subs, nofile) = omni_core_network::resolved_channel_caps();
    let max_channels = net
        .max_channels
        .map(|v| v as usize)
        .unwrap_or(auto_channels);
    let max_subscriptions = net
        .max_subscriptions
        .map(|v| v as usize)
        .unwrap_or(auto_subs);
    info!(
        "Admission caps: nofile={} channels={} subscriptions={}",
        nofile, max_channels, max_subscriptions
    );
    // Shared symbolic playback lookup: the front server resolves multicast
    // `/play` keys through it; `AppState` publishes the catalog snapshot.
    let playback_lookup = PlaybackLookup::new();
    let front_cfg = FrontServerConfig {
        public_addr: bind_addr,
        backend_addr: internal_addr,
        multicast_interface: net.multicast_interface.clone(),
        fcc_interface: net.fcc_interface.clone(),
        recv_buffer_size: net.recv_buffer_size_bytes(),
        multicast_ttl: net.multicast_ttl,
        igmp_leave_delay_ms: net.igmp_leave_delay_ms,
        max_channels,
        max_subscriptions,
        strict_ts_probe: net.strict_ts_probe,
        snapshot: settings.snapshot.to_snapshot_cfg(),
        // The unicast proxy's catch-up detection also accepts the configured
        // `[timeshift] seek_name` / `seek_end_name`; hand the same names to the
        // front server so a replay request on a multicast URL is refused with
        // an explicit 409 instead of silently playing live.
        seek_params: [
            settings.timeshift.seek_name.as_deref(),
            settings.timeshift.seek_end_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect(),
        playback: playback_lookup.clone(),
        stream_guard: omni_core_network::StreamGuardCfg::from_settings(
            net.stream_idle_timeout_secs,
            net.stream_slow_min_kbps,
            net.stream_slow_grace_secs,
        ),
        // SMPTE 2022-1 FEC side channel is opt-in (`[qos] fec_enabled`): it
        // joins two extra multicast groups per active channel.
        qos_fec: settings.qos.fec_enabled.then(|| omni_core_network::QosFecCfg {
            rows: (settings.qos.fec_matrix_rows as usize).clamp(1, 32),
            cols: (settings.qos.fec_matrix_cols as usize).clamp(1, 64),
            window_ms: settings.qos.fec_window_ms as u64,
            primary_port: settings.qos.fec_primary_port,
            secondary_port: settings.qos.fec_secondary_port,
        }),
    };
    if !net.strict_ts_probe {
        info!("strict_ts_probe disabled: stream mode is decided by the first datagram only");
    }
    info!("Starting front server on public address {}", bind_addr);
    // Join-admission policy shared by the front server and the web API: the
    // API rebuilds it on channel load/import/switch, the front server
    // enforces it on every /rtp/ request.
    let source_policy = Arc::new(SourcePolicy::new());
    // The accept loop runs on a detached thread; the shared registry handle is
    // kept alive below through AppState so REST handlers can report live
    // channel/subscription diagnostics.
    let (front_handle, streaming_registry) =
        start_front_server(front_cfg, Arc::clone(&source_policy))
            .map_err(|e| format!("Failed to start front server on {}: {}", bind_addr, e))?;
    drop(front_handle);

    info!("Server listening on {}", bind_addr);

    let state = Arc::new(
        AppState::new(
            pool,
            settings.clone(),
            bind_addr.to_string(),
            streaming_registry,
            source_policy,
            log_filter,
            config_path,
            playback_lookup,
        )
        .await,
    );
    omni_web_api::playback_catalog::spawn_reconciler(state.clone());
    // Resident EPG scheduler (dormant while the runtime switch is off; runs
    // rounds at the configured daily times once enabled at runtime).
    omni_web_api::epg_scheduler::start(state.clone());
    // IPTV interface capture scheduler: re-captures enabled interfaces whose
    // `interval_min` elapsed (no-op when none is configured).
    omni_web_api::iptv_interface::start(state.clone());
    let app = create_router(state.clone())
        // Handlers that stream from the shared ChannelRegistry resolve the
        // viewer's real address from the front-injected X-Omni-Peer header and
        // fall back to the connection peer (the loopback relay endpoint) here.
        .into_make_service_with_connect_info::<SocketAddr>();

    axum::serve(internal_listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("Server stopped");
    Ok(())
}

/// Wait for shutdown signal
async fn shutdown_signal() {
    tokio::signal::ctrl_c().await.ok();
}
