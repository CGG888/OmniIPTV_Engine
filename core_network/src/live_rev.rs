//! Monotonic revision counter for live streaming state changes (WS-LIVE2
//! phase 2: event-driven diag).
//!
//! `core_network` bumps this counter whenever an observable registry/stream
//! state changes (subscriber join/leave, kicks, channel eviction). The web diag
//! pump reads it cheaply on its fast tick and only rebuilds/pushes a Diag frame
//! when the value moved — so client count / channel list changes reach the
//! dashboard in ~100ms instead of waiting for the 1s sampling tick.

use omni_compat::AtomicU64;
use std::sync::atomic::Ordering;

static REV: AtomicU64 = AtomicU64::new(0);

/// Record one streaming-state change.
pub fn bump() {
    REV.fetch_add(1, Ordering::Relaxed);
}

/// Current revision (cheap atomic read).
pub fn get() -> u64 {
    REV.load(Ordering::Relaxed)
}
