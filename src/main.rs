//! OmniIPTV Engine - Main Binary Entry Point
//!
//! This binary orchestrates all components:
//! - core_network: IGMP + splice() zero-copy streaming
//! - qos_engine: Jitter Buffer + FEC + FCC
//! - core_logic: Failover + EPG + Timeshift
//! - web_api: Axum REST API + WebSocket

use std::net::SocketAddr;
use std::sync::Arc;
use clap::Parser;
use tokio::sync::RwLock;
use tracing::info;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use omni_web_api::routes::create_router;
use omni_web_api::state::AppState;
use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};
use omni_core_network::stream_server::ChannelManager;
use omni_core_network::StreamServer;

/// CLI arguments
#[derive(Parser, Debug)]
#[command(name = "omni-iptv-engine")]
#[command(about = "OmniIPTV Engine - Next Generation IPTV Gateway", long_about = None)]
struct Args {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// Server bind address
    #[arg(short, long, default_value = "0.0.0.0:8080")]
    bind: String,

    /// Enable debug logging
    #[arg(short, long)]
    debug: bool,
}

/// Initialize tracing/logging
fn init_tracing(debug: bool) {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let fmt_layer = fmt::layer()
        .with_target(true)
        .with_thread_ids(debug)
        .with_file(debug)
        .with_line_number(debug);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .init();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse CLI arguments
    let args = Args::parse();

    // Initialize logging
    init_tracing(args.debug);

    info!("OmniIPTV Engine v{}", env!("CARGO_PKG_VERSION"));

    // Parse bind address
    let bind_addr: SocketAddr = args.bind.parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 8080)));

    // Run full server mode with web API
    info!("Starting web API server on {}", bind_addr);
    run_server(bind_addr).await?;

    Ok(())
}

/// Run full server mode with web API + streaming proxy
async fn run_server(bind_addr: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    // Create database pool (SQLite for simplicity)
    info!("Connecting to database...");

    let pool = create_pool(&DatabaseConfig::sqlite("/var/lib/omniiptv/omniiptv.db"))
        .await
        .map_err(|e| format!("Database error: {}", e))?;

    run_migrations(&pool).await
        .map_err(|e| format!("Migration error: {}", e))?;

    // Create application state (loads channels from DB)
    let state = Arc::new(AppState::new(pool).await);

    // Clone channel_manager for streaming server
    let channel_manager = Arc::clone(&state.channel_manager);

    // Create router
    let app = create_router(state.clone());

    info!("Web API server listening on {}", bind_addr);

    // Spawn web API server
    let api_handle = tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(bind_addr).await
            .expect("Failed to bind API port");
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
    });

    // Start streaming server on port 8081
    let stream_addr: SocketAddr = "0.0.0.0:8081".parse().unwrap();
    info!("Streaming proxy listening on {}", stream_addr);

    let stream_handle = tokio::spawn(async move {
        let server = StreamServer::new(stream_addr, channel_manager);
        server.serve().await
    });

    // Wait for both servers
    tokio::select! {
        r = api_handle => { r?.ok(); }
        r = stream_handle => { r?? }
    }

    info!("Server stopped");
    Ok(())
}

/// Wait for shutdown signal
async fn shutdown_signal() {
    tokio::signal::ctrl_c().await.ok();
}
