//! OmniIPTV Engine - Web API Layer
//!
//! This module provides the HTTP API layer including:
//! - RESTful endpoints for channel management
//! - WebSocket for real-time monitoring
//! - M3U and XMLTV export

pub mod routes;
pub mod handlers;
pub mod epg_admin;
pub mod epg_audit;
pub mod epg_capacity;
pub mod epg_cleanup;
pub mod epg_retention;
pub mod epg_scheduler;
pub mod epg_xmltv_export;
pub mod logo_download;
pub mod m3u_exporter;
pub mod playlist_export;
pub mod ws_console;
pub mod config;
pub mod diag_push;
pub mod error;
pub mod state;
pub mod web_assets;
pub mod host_stats;
pub mod log_stream;
pub mod log_tail;
pub mod auto_failover;
pub mod log_filter;
pub mod config_file;
pub mod net_ifaces;
pub mod seek;
pub mod admin_token;
pub mod upstream;
pub mod unicast_sessions;

pub use error::{Error, Result};
pub use state::AppState;

// Re-export database from core_logic
pub use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};
