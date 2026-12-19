//! Portability shims, currently the atomic types MIPS32 (and other 32-bit
//! targets without 64-bit atomics) do not provide.
//!
//! `ramips/mt7621` (MediaTek MT7621, `mipsel-unknown-linux-musl`) has no 64-bit
//! atomic instructions, so `target_has_atomic = "64"` is false and
//! `core::sync::atomic` does not define `AtomicU64` / `AtomicI64` at all — the
//! mipsel build failed with `error[E0433]: cannot find AtomicU64 in atomic`.
//!
//! [`AtomicU64`] is therefore either the real `std` type (any target with 64-bit
//! atomics — x86_64, aarch64, armv7, …: a plain re-export, zero cost) or a
//! mutex-backed fallback with the same API surface. The consumers are counters,
//! byte totals and knobs that are read/written once per channel or per second,
//! never on a per-packet path, so the fallback's lock costs nothing measurable.
//!
//! Falling back to `AtomicU32` instead was rejected on purpose: the byte
//! counters would wrap after 4 GiB, which an IPTV stream reaches in hours.

#[cfg(target_has_atomic = "64")]
pub use std::sync::atomic::{AtomicI64, AtomicU64};

/// Mutex-backed `AtomicU64` for targets without 64-bit atomics.
#[cfg(not(target_has_atomic = "64"))]
#[derive(Debug, Default)]
pub struct AtomicU64(std::sync::Mutex<u64>);

#[cfg(not(target_has_atomic = "64"))]
impl AtomicU64 {
    /// `const` so `static REV: AtomicU64 = AtomicU64::new(0);` keeps working
    /// (`Mutex::new` has been const since Rust 1.63).
    pub const fn new(value: u64) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    pub fn load(&self, _order: std::sync::atomic::Ordering) -> u64 {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn store(&self, value: u64, _order: std::sync::atomic::Ordering) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn swap(&self, value: u64, _order: std::sync::atomic::Ordering) -> u64 {
        std::mem::replace(
            &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()),
            value,
        )
    }

    pub fn fetch_add(&self, value: u64, _order: std::sync::atomic::Ordering) -> u64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.wrapping_add(value);
        previous
    }

    pub fn fetch_sub(&self, value: u64, _order: std::sync::atomic::Ordering) -> u64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.wrapping_sub(value);
        previous
    }

    pub fn fetch_max(&self, value: u64, _order: std::sync::atomic::Ordering) -> u64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.max(value);
        previous
    }

    pub fn fetch_min(&self, value: u64, _order: std::sync::atomic::Ordering) -> u64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.min(value);
        previous
    }

    pub fn compare_exchange(
        &self,
        current: u64,
        new: u64,
        _success: std::sync::atomic::Ordering,
        _failure: std::sync::atomic::Ordering,
    ) -> Result<u64, u64> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == current {
            *guard = new;
            Ok(current)
        } else {
            Err(*guard)
        }
    }

    pub fn compare_exchange_weak(
        &self,
        current: u64,
        new: u64,
        success: std::sync::atomic::Ordering,
        failure: std::sync::atomic::Ordering,
    ) -> Result<u64, u64> {
        self.compare_exchange(current, new, success, failure)
    }
}

/// Mutex-backed `AtomicI64` for targets without 64-bit atomics.
#[cfg(not(target_has_atomic = "64"))]
#[derive(Debug, Default)]
pub struct AtomicI64(std::sync::Mutex<i64>);

#[cfg(not(target_has_atomic = "64"))]
impl AtomicI64 {
    /// See [`AtomicU64::new`] — const for the same reason.
    pub const fn new(value: i64) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    pub fn load(&self, _order: std::sync::atomic::Ordering) -> i64 {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn store(&self, value: i64, _order: std::sync::atomic::Ordering) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn swap(&self, value: i64, _order: std::sync::atomic::Ordering) -> i64 {
        std::mem::replace(
            &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()),
            value,
        )
    }

    pub fn fetch_add(&self, value: i64, _order: std::sync::atomic::Ordering) -> i64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.wrapping_add(value);
        previous
    }

    pub fn fetch_sub(&self, value: i64, _order: std::sync::atomic::Ordering) -> i64 {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *guard;
        *guard = previous.wrapping_sub(value);
        previous
    }
}
