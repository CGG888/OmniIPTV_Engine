//! OmniIPTV Engine - Web API Layer
//!
//! This module provides the HTTP API layer including:
//! - RESTful endpoints for channel management
//! - WebSocket for real-time monitoring
//! - M3U and XMLTV export

// The `/api/diag` payload is built as one `serde_json::json!` literal and has
// grown to the point where the macro's default expansion depth (128) is not
// enough — adding a single field aborted the build with
// "recursion limit reached while expanding `json_internal!`". Raising the limit
// for the whole crate is the small, local fix; splitting the literal into a
// struct with `Serialize` would be the bigger refactor.
#![recursion_limit = "256"]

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
pub mod playback_traffic;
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
pub mod iptv_interface;
pub mod auth;
pub mod restart;
pub mod portal_dns;

pub use error::{Error, Result};
pub use state::AppState;

// Re-export database from core_logic
pub use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};
