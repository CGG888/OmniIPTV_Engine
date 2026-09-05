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

use std::net::SocketAddr;
use std::sync::Arc;
use clap::Parser;
use tracing::info;
use tracing_subscriber::{
    fmt::format::FmtSpan,
    layer::SubscriberExt,
    util::SubscriberInitExt,
    EnvFilter,
};

use omni_core_logic::database::{create_pool, run_migrations};
use omni_core_logic::settings::Settings;
use omni_core_network::start_splice_server;
use omni_web_api::routes::create_router;
use omni_web_api::state::AppState;

/// CLI arguments
#[derive(Parser, Debug)]
#[command(name = "omni-iptv-engine")]
#[command(about = "OmniIPTV Engine - Next Generation IPTV Gateway", long_about = None)]
struct Args {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// Server bind address, e.g. "0.0.0.0:8080" (overrides `[server]` in config)
    #[arg(short, long)]
    bind: Option<String>,

    /// Enable debug logging
    #[arg(short, long)]
    debug: bool,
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

/// Initialize tracing/logging from `[logging]` settings.
///
/// Returns a `WorkerGuard` that the caller must hold for the program's lifetime
/// when file logging is enabled. `None` means stderr-only.
fn init_tracing(settings: &Settings, debug: bool) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let logging = &settings.logging;

    // RUST_LOG always wins; fall back to [logging].level.
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(logging.level.clone()));

    // Build the fmt layer with appropriate span configuration
    let span_events = if debug { FmtSpan::CLOSE } else { FmtSpan::NONE };

    if let Some(dir) = &logging.dir {
        if !dir.is_empty() {
            // File logging with daily rotation
            let file_appender = tracing_appender::rolling::daily(dir, "omniiptv.log");
            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

            tracing_subscriber::fmt()
                .with_target(true)
                .with_thread_ids(debug)
                .with_file(debug)
                .with_line_number(debug)
                .with_writer(non_blocking)
                .with_span_events(span_events)
                .with_ansi(false)
                .with_env_filter(env_filter)
                .init();

            return Some(guard);
        }
    }

    // Stderr logging (default)
    tracing_subscriber::fmt()
        .with_target(true)
        .with_thread_ids(debug)
        .with_file(debug)
        .with_line_number(debug)
        .with_span_events(span_events)
        .with_ansi(true)
        .with_env_filter(env_filter)
        .init();

    None
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse CLI arguments
    let args = Args::parse();

    // Load configuration (missing file => documented defaults + warning)
    let settings = load_settings(&args.config)?;

    // Initialize logging from [logging]; hold the guard for the process lifetime
    let _log_guard = init_tracing(&settings, args.debug);

    info!("OmniIPTV Engine v{}", env!("CARGO_PKG_VERSION"));

    // Resolve bind address: --bind overrides [server] bind_address:port.
    let bind_addr: SocketAddr = match args.bind {
        Some(b) => b
            .parse()
            .map_err(|e| format!("Invalid --bind address '{}': {}", b, e))?,
        None => settings.server_socket_addr()?,
    };

    let settings = Arc::new(settings);
    info!("Starting web API server on {}", bind_addr);

    // Start the splice zero-copy streaming server on port 8081 (hardcoded for now)
    // This handles /rtp/:addr requests with kernel-level splice forwarding
    let splice_addr: SocketAddr = format!("0.0.0.0:8081")
        .parse()
        .expect("hardcoded splice addr is valid");
    let _splice_handle = start_splice_server(splice_addr)
        .map_err(|e| format!("Failed to start splice server: {}", e))?;
    info!("Splice zero-copy server listening on {}", splice_addr);

    run_server(bind_addr, settings.clone()).await?;

    Ok(())
}

/// Run full server mode with web API + streaming proxy.
async fn run_server(
    bind_addr: SocketAddr,
    settings: Arc<Settings>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Build the DB config from [database]; this fails fast on a non-sqlite backend.
    let db_config = settings.database.to_database_config()?;
    info!("Connecting to database: {}", db_config.to_url());

    let pool = create_pool(&db_config)
        .await
        .map_err(|e| format!("Database error: {}", e))?;

    run_migrations(&pool)
        .await
        .map_err(|e| format!("Migration error: {}", e))?;

    let state = Arc::new(AppState::new(pool, settings.clone()).await);
    let app = create_router(state.clone());

    info!("Server listening on {}", bind_addr);

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("Server stopped");
    Ok(())
}

/// Wait for shutdown signal
async fn shutdown_signal() {
    tokio::signal::ctrl_c().await.ok();
}
