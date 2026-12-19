//! OmniIPTV Engine - Core Logic Layer
//!
//! This module provides core business logic including:
//! - Channel management and failover orchestration
//! - EPG matching with FTS5 and Levenshtein distance
//! - Timeshift routing (HTTP template, RTSP bridge, local recording)

pub mod channel_manager;
pub mod config_hot_reload;
pub mod config_tools;
pub mod database;
pub mod epg_cfg;
pub mod epg_export;
pub mod epg_jobs;
pub mod epg_matcher;
pub mod epg_store;
pub mod epg_xmltv;
pub mod error;
pub mod logo_store;
pub mod monitoring;
pub mod settings;
pub mod timeshift;

pub use error::{Error, Result};
pub use monitoring::METRICS;
