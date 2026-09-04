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
    fmt,
    layer::{Layer, SubscriberExt},
    util::SubscriberInitExt,
    EnvFilter,
};

use omni_core_logic::database::{create_pool, run_migrations};
use omni_core_logic::settings::Settings;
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
/// when file logging is enabled (dropping it prematurely flushes and stops the
/// non-blocking writer, losing log lines). `None` means stderr-only.
///
/// Implementation notes:
/// - `RUST_LOG` always wins; `[logging].level` is the fallback.
/// - `format` selects `json`/`compact`/`pretty`/full. `fmt::Layer::json()` /
///   `compact()` / `pretty()` each return a *different concrete type*, so each
///   match arm constructs the layer fully and boxes it as `dyn Layer<Registry>`.
/// - The writer (stderr or a non-blocking file appender) is erased with
///   `BoxMakeWriter` (Writer = `Box<dyn Write>`) so both branches share one
///   concrete `MakeWriter` type before reaching the format match.
/// - `tracing-appender` 0.2 supports daily *time-based* rotation only;
///   `max_file_size_mb` is parsed/stored but not honored, and `max_files`
///   retention is not applied by this version. Known gap, documented here.
fn init_tracing(
    settings: &Settings,
    debug: bool,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let logging = &settings.logging;

    // RUST_LOG always wins; fall back to [logging].level.
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(logging.level.clone()));

    // Choose format based on settings
    let fmt_layer = match logging.format.trim().to_ascii_lowercase().as_str() {
        "json" => {
            if logging.dir.is_some() && !logging.dir.as_ref().unwrap().is_empty() {
                // File logging with JSON format
                let file_appender = tracing_appender::rolling::daily(&logging.dir.clone().unwrap(), "omniiptv.log");
                let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
                let layer = fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .with_writer(non_blocking)
                    .json();
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(layer)
                    .init();
                return Some(guard);
            } else {
                // Stderr with JSON format
                fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .json()
            }
        }
        "compact" => {
            if logging.dir.is_some() && !logging.dir.as_ref().unwrap().is_empty() {
                let file_appender = tracing_appender::rolling::daily(&logging.dir.clone().unwrap(), "omniiptv.log");
                let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
                let layer = fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .with_writer(non_blocking)
                    .compact();
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(layer)
                    .init();
                return Some(guard);
            } else {
                fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .compact()
            }
        }
        _ => {
            // Default or "pretty" - use default formatting
            if logging.dir.is_some() && !logging.dir.as_ref().unwrap().is_empty() {
                let file_appender = tracing_appender::rolling::daily(&logging.dir.clone().unwrap(), "omniiptv.log");
                let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
                let layer = fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
                    .with_writer(non_blocking);
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(layer)
                    .init();
                return Some(guard);
            } else {
                fmt::layer()
                    .with_target(true)
                    .with_thread_ids(debug)
                    .with_file(debug)
                    .with_line_number(debug)
            }
        }
    };

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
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
