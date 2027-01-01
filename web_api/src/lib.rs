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

pub mod admin_token;
pub mod auth;
pub mod auto_failover;
pub mod config;
pub mod config_file;
pub mod diag_push;
pub mod epg_admin;
pub mod epg_audit;
pub mod epg_capacity;
pub mod epg_cleanup;
pub mod epg_match;
pub mod epg_operator;
pub mod epg_retention;
pub mod epg_scheduler;
pub mod epg_xmltv_export;
pub mod error;
pub mod fetch_http;
pub mod hainan_portal;
pub mod handlers;
pub mod host_stats;
pub mod hwctc_portal;
pub mod hunan_portal;
pub mod iptv_interface;
pub mod log_filter;
pub mod logo_index;
pub mod log_stream;
pub mod log_tail;
pub mod logo_download;
pub mod m3u_exporter;
pub mod net_ifaces;
pub mod declarative_flow;
pub mod noauth_portal;
pub mod playback_catalog;
pub mod playback_traffic;
pub mod portal_login;
pub mod playlist_export;
pub mod portal_dns;
pub mod portal_profiles;
pub mod quality_probe;
pub mod region_catalog;
pub mod qos;
pub mod restart;
pub mod routes;
pub mod seek;
pub mod shanghai_portal;
pub mod source_plane;
pub mod state;
pub mod unicast_sessions;
pub mod upstream;
pub mod upstream_policy;
pub mod web_assets;
pub mod ws_console;

pub use error::{Error, Result};
pub use state::AppState;

// Re-export database from core_logic
pub use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};
