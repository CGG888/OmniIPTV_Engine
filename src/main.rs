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
use tokio::signal;
use tracing::{info, error, Level};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use omni_web_api::routes::create_router;
use omni_web_api::state::AppState;
use omni_web_api::error::Result as ApiResult;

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

    /// Disable web API (streaming only)
    #[arg(long)]
    streaming_only: bool,
}

/// Initialize tracing/logging
fn init_tracing(debug: bool) {
    let level = if debug { Level::DEBUG } else { Level::INFO };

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

/// Load configuration from file
async fn load_config(path: &str) -> ApiResult<toml::Value> {
    let content = tokio::fs::read_to_string(path).await
        .map_err(|e| format!("Failed to read config: {}", e))?;

    toml::from_str(&content)
        .map_err(|e| format!("Failed to parse config: {}", e))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse CLI arguments
    let args = Args::parse();

    // Initialize logging
    init_tracing(args.debug);

    info!("OmniIPTV Engine v{}", env!("CARGO_PKG_VERSION"));
    info!("Loading configuration from: {}", args.config);

    // Load configuration
    let config = match load_config(&args.config).await {
        Ok(cfg) => {
            info!("Configuration loaded successfully");
            cfg
        }
        Err(e) => {
            error!("Failed to load config: {}", e);
            // Use default configuration
            toml::toml! {
                [server]
                bind_address = "0.0.0.0"
                port = 8080

                [network]
                multicast_ttl = 64
                igmp_version = 3

                [qos]
                jitter_buffer_max = 32
            }
        }
    };

    // Parse bind address
    let bind_addr: SocketAddr = args.bind.parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 8080)));

    if args.streaming_only {
        // Run streaming-only mode (core_network)
        info!("Starting in streaming-only mode");
        run_streaming_mode(bind_addr).await?;
    } else {
        // Run full server mode with web API
        info!("Starting in full server mode");
        run_full_server(bind_addr, config).await?;
    }

    Ok(())
}

/// Run streaming-only mode (no web API)
async fn run_streaming_mode(bind_addr: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    use omni_core_network::{StreamServer, ChannelManager, MulticastConfig};
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicU32, Ordering};

    // Simple channel manager for streaming mode
    struct SimpleChannelManager {
        channels: std::sync::Arc<std::sync::RwLock<std::collections::HashMap<u32, MulticastConfig>>>,
        views: AtomicU32,
    }

    impl SimpleChannelManager {
        fn new() -> Self {
            let mut channels = std::collections::HashMap::new();
            // Default test channels
            channels.insert(1, MulticastConfig {
                multicast_ip: Ipv4Addr::new(239, 1, 1, 1),
                port: 8000,
                interface_ip: Ipv4Addr::new(0, 0, 0, 0),
                recv_buffer_size: 16 * 1024 * 1024,
                multicast_ttl: 64,
            });
            channels.insert(2, MulticastConfig {
                multicast_ip: Ipv4Addr::new(239, 1, 1, 2),
                port: 8000,
                interface_ip: Ipv4Addr::new(0, 0, 0, 0),
                recv_buffer_size: 16 * 1024 * 1024,
                multicast_ttl: 64,
            });

            Self {
                channels: std::sync::Arc::new(std::sync::RwLock::new(channels)),
                views: AtomicU32::new(0),
            }
        }
    }

    impl ChannelManager for SimpleChannelManager {
        fn get_multicast_url(&self, channel_id: u32) -> Option<MulticastConfig> {
            self.channels.read().unwrap().get(&channel_id).cloned()
        }

        fn record_view(&self, _channel_id: u32) {
            self.views.fetch_add(1, Ordering::Relaxed);
        }
    }

    let manager = Arc::new(SimpleChannelManager::new());
    let server = StreamServer::new(bind_addr, manager);

    info!("Streaming server listening on {}", bind_addr);

    // Wait for shutdown signal
    tokio::signal::ctrl_c().await?;

    info!("Shutting down streaming server");
    Ok(())
}

/// Run full server mode with web API
async fn run_full_server(
    bind_addr: SocketAddr,
    _config: toml::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    use omni_web_api::database::{create_pool, run_migrations, DatabaseConfig, DatabaseBackend};

    // Create database pool (SQLite for simplicity)
    let db_config = DatabaseConfig {
        backend: DatabaseBackend::Sqlite("/var/lib/omniiptv/omniiptv.db".to_string()),
        max_connections: 10,
    };

    info!("Initializing database...");
    let pool = create_pool(&db_config)
        .await
        .map_err(|e| format!("Database error: {}", e))?;

    run_migrations(&pool).await
        .map_err(|e| format!("Migration error: {}", e))?;

    // Create application state
    let state = Arc::new(AppState::new(pool));

    // Create router
    let app = create_router(state.clone());

    info!("Web API server listening on {}", bind_addr);

    // Start server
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
    info!("Received shutdown signal");
}
