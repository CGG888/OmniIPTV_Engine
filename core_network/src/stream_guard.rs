//! Stream resource guard for the public media data plane.
//!
//! Anonymous players can hold TCP connections open while never reading (or
//! reading far too slowly), which would otherwise pin a per-client thread and
//! upstream resources indefinitely. The guard deliberately measures only
//! *progress* — time since the last byte and average throughput over short
//! sliding windows after a startup grace period. Total session duration is
//! never a criterion, so a healthy live stream can run for days.

use std::time::{Duration, Instant};

/// Why a stream was stopped by the guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// No byte reached the client for `idle_timeout`.
    Idle { idle: Duration },
    /// Average throughput over the last window fell below `min_kbps`.
    Slow { kbps: u64, min_kbps: u32 },
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Idle { idle } => write!(f, "idle for {:.1}s", idle.as_secs_f64()),
            StopReason::Slow { kbps, min_kbps } => {
                write!(f, "throughput {} kbit/s < {} kbit/s", kbps, min_kbps)
            }
        }
    }
}

/// Tunables for [`StreamGuard`]. Zero disables the corresponding check.
#[derive(Debug, Clone, Copy)]
pub struct StreamGuardCfg {
    pub idle_timeout: Duration,
    /// Minimum average throughput in kbit/s (0 = disabled).
    pub min_kbps: u32,
    /// Startup grace before the throughput check starts.
    pub grace: Duration,
    /// Evaluation window for the throughput average.
    pub window: Duration,
}

impl Default for StreamGuardCfg {
    fn default() -> Self {
        Self::from_settings(30, 32, 15)
    }
}

impl StreamGuardCfg {
    /// Build from `[network] stream_idle_timeout_secs / stream_slow_min_kbps /
    /// stream_slow_grace_secs`. The evaluation window is fixed at 5 seconds.
    pub fn from_settings(idle_secs: u64, min_kbps: u32, grace_secs: u64) -> Self {
        Self {
            idle_timeout: Duration::from_secs(idle_secs),
            min_kbps,
            grace: Duration::from_secs(grace_secs),
            window: Duration::from_secs(5),
        }
    }

    pub fn disabled() -> Self {
        Self {
            idle_timeout: Duration::ZERO,
            min_kbps: 0,
            grace: Duration::ZERO,
            window: Duration::from_secs(5),
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.idle_timeout.is_zero() && self.min_kbps == 0
    }
}

/// Progress tracker for one outbound media stream.
#[derive(Debug, Clone)]
pub struct StreamGuard {
    cfg: StreamGuardCfg,
    started: Instant,
    last_progress: Instant,
    window_start: Instant,
    window_bytes: u64,
    total_bytes: u64,
}

impl StreamGuard {
    pub fn new(cfg: StreamGuardCfg, now: Instant) -> Self {
        Self {
            cfg,
            started: now,
            last_progress: now,
            window_start: now,
            window_bytes: 0,
            total_bytes: 0,
        }
    }

    /// Record `bytes` delivered to the client at `now` (use 0 for a periodic
    /// tick when no data moved) and return `Err` when the client must be
    /// disconnected.
    pub fn observe(&mut self, bytes: u64, now: Instant) -> Result<(), StopReason> {
        if bytes > 0 {
            self.last_progress = now;
            self.total_bytes = self.total_bytes.saturating_add(bytes);
        }
        if !self.cfg.idle_timeout.is_zero() {
            let idle = now.saturating_duration_since(self.last_progress);
            if idle >= self.cfg.idle_timeout {
                return Err(StopReason::Idle { idle });
            }
        }
        if self.cfg.min_kbps > 0 {
            // The throughput measurement starts at the end of the grace
            // period: bytes buffered while starting up must not bias a later
            // window, and the first verdict needs a whole window after grace.
            let enforce_from = self.started + self.cfg.grace;
            if now >= enforce_from {
                if self.window_start < enforce_from {
                    self.window_start = enforce_from;
                    self.window_bytes = 0;
                }
                // A tick that straddles the grace boundary (or the first tick
                // arrives more than one window late) must still credit the
                // bytes it brings to the new window — otherwise the verdict
                // would be computed from zero bytes and kill a healthy stream.
                self.window_bytes = self.window_bytes.saturating_add(bytes);
                let elapsed = now.saturating_duration_since(self.window_start);
                if elapsed >= self.cfg.window {
                    let elapsed_ms = elapsed.as_millis().max(1) as u128;
                    // bits / ms == kbit/s
                    let kbps = ((self.window_bytes as u128) * 8 / elapsed_ms) as u64;
                    self.window_start = now;
                    self.window_bytes = 0;
                    if kbps < self.cfg.min_kbps as u64 {
                        return Err(StopReason::Slow {
                            kbps,
                            min_kbps: self.cfg.min_kbps,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn cfg(&self) -> &StreamGuardCfg {
        &self.cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(idle_secs: u64, min_kbps: u32, grace_secs: u64, window_secs: u64) -> StreamGuardCfg {
        StreamGuardCfg {
            idle_timeout: Duration::from_secs(idle_secs),
            min_kbps,
            grace: Duration::from_secs(grace_secs),
            window: Duration::from_secs(window_secs),
        }
    }

    #[test]
    fn idle_timeout_triggers_only_without_progress() {
        let start = Instant::now();
        let mut guard = StreamGuard::new(cfg(10, 0, 0, 5), start);
        assert!(guard.observe(188, start + Duration::from_secs(5)).is_ok());
        // 4 more seconds without data: last progress was at +5s, so not idle yet.
        assert!(guard.observe(0, start + Duration::from_secs(9)).is_ok());
        // Crossing last_progress + 10s triggers Idle.
        assert!(matches!(
            guard.observe(0, start + Duration::from_secs(15)),
            Err(StopReason::Idle { .. })
        ));
    }

    #[test]
    fn slow_client_is_stopped_after_grace_and_window() {
        let start = Instant::now();
        let mut guard = StreamGuard::new(cfg(60, 100, 10, 5), start);
        // Grace period: low throughput is tolerated.
        assert!(guard.observe(1, start + Duration::from_secs(5)).is_ok());
        assert!(guard.observe(1, start + Duration::from_secs(10)).is_ok());
        // After grace, a 5s window with only 100 bytes (~0.16 kbit/s) fails.
        assert!(guard.observe(100, start + Duration::from_secs(16)).is_err());
    }

    #[test]
    fn first_sparse_tick_after_grace_is_not_zero_throughput() {
        let start = Instant::now();
        let mut guard = StreamGuard::new(cfg(60, 64, 10, 5), start);
        // Pre-grace traffic.
        assert!(guard.observe(1, start + Duration::from_secs(5)).is_ok());
        // First call after grace arrives past grace+window (e.g. a 5s poll
        // tick lands late). With 1 MB over the 6s span the average is well
        // above 64 kbit/s; the reset must not discard these bytes and report 0.
        assert!(guard
            .observe(1_000_000, start + Duration::from_secs(16))
            .is_ok());
    }

    #[test]
    fn healthy_stream_is_never_stopped_for_total_duration() {
        let start = Instant::now();
        let mut guard = StreamGuard::new(cfg(10, 64, 5, 5), start);
        // 2 Mbit/s for 2 hours: well above thresholds, must never trip.
        let bytes_per_5s = 2_000_000u64 / 8 * 5;
        for step in 1..=(2 * 3600 / 5) {
            let t = start + Duration::from_secs(step * 5);
            assert!(guard.observe(bytes_per_5s, t).is_ok(), "step {step}");
        }
        assert_eq!(guard.total_bytes(), bytes_per_5s * (2 * 3600 / 5));
    }

    #[test]
    fn disabled_guard_never_stops() {
        let start = Instant::now();
        let mut guard = StreamGuard::new(StreamGuardCfg::disabled(), start);
        assert!(guard.observe(0, start + Duration::from_secs(3600)).is_ok());
        assert!(guard.cfg().is_disabled());
    }
}
