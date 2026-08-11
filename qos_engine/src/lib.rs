//! OmniIPTV Engine - QoS Layer
//!
//! This module provides quality of service features including:
//! - RTP Jitter Buffer for packet reordering
//! - SMPTE 2022-1 FEC for forward error correction
//! - FCC burst engine for fast channel change

pub mod jitter_buffer;
pub mod fec;
pub mod fcc_burst;
pub mod error;

pub use error::{Error, Result};
