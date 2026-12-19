//! Runtime-adjustable EPG/logos configuration (settings-page overlay).
//!
//! The console settings page edits these values at runtime and they are
//! persisted as one JSON row in the `settings` table (`epg_cfg`). While a row
//! exists it overrides the boot-time `[epg]` / `[epg.logo]` config values; the
//! process seeds from config on first boot and applies the DB row afterwards,
//! so a restart keeps the runtime choice (same pattern as the runtime toggles).
//!
//! Everything here is serde-friendly and `Clone`; callers snapshot the whole
//! struct out of the shared lock instead of holding a guard across `.await`.

use serde::{Deserialize, Serialize};

use crate::epg_matcher::EpgMatcherConfig;
use crate::settings::{EpgLogoSettings, EpgSettings};

/// `[epg.logo]` equivalent held by the runtime overlay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EpgLogoCfg {
    /// Independent master switch for the logo pipeline (download worker,
    /// `/logos/*` hosting and the admin logo routes), so operators can keep the
    /// EPG timeline while logos are off.
    pub enabled: bool,
    /// `local` = download into `dir` and serve from `/logos/...`;
    /// `url` = keep URLs only (compliance switch, worker inert).
    pub mode: String,
    /// On-disk logo directory.
    pub dir: String,
    /// Logo download pass concurrency / timeout / retries / byte cap.
    pub batch_concurrency: u32,
    pub request_timeout_ms: u64,
    pub retry_times: u32,
    pub max_bytes: u64,
}

impl Default for EpgLogoCfg {
    fn default() -> Self {
        Self::from(&EpgLogoSettings::default())
    }
}

impl From<&EpgLogoSettings> for EpgLogoCfg {
    fn from(s: &EpgLogoSettings) -> Self {
        Self {
            enabled: s.enabled,
            mode: s.mode.clone(),
            dir: s.dir.clone(),
            batch_concurrency: s.batch_concurrency,
            request_timeout_ms: s.request_timeout_ms,
            retry_times: s.retry_times,
            max_bytes: s.max_bytes,
        }
    }
}

fn default_fetch_times() -> Vec<String> {
    vec!["04:00".to_string()]
}

/// Full runtime EPG/logos settings exposed by `PUT /api/settings` → `epg`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EpgRuntimeCfg {
    /// Master switch for the whole EPG/logos pipeline.
    pub enabled: bool,
    /// Daily auto-fetch times in engine-local time, `"HH:MM"` (multiple
    /// allowed; deduped and sorted by [`Self::normalize_fetch_times`]).
    pub fetch_times: Vec<String>,
    /// Export B (`/epg.xml[.gz]`) forward window in days (today + N).
    pub prefetch_days: u32,
    /// `epg_cache` retention window in days.
    pub retention_days: u32,
    /// Past window exported to `/epg.xml` in days (≥ 7 by validation) so
    /// players can list catch-up/timeshift programmes for a full week.
    pub past_days: u32,
    /// Failure cooldown applied between auto rounds (minutes; manual
    /// single-provider requests always ignore the cooldown).
    pub failure_cooldown_min: u32,
    /// EPG matcher tuning (mirrors `[epg]`).
    pub max_levenshtein_distance: u32,
    /// FTS5 tokenizer name; `"off"` disables FTS5 (kept for round-trip, only
    /// the enable flag reaches the matcher).
    pub fts5_tokenizer: String,
    /// Logo download/hosting settings.
    pub logo: EpgLogoCfg,
}

impl Default for EpgRuntimeCfg {
    fn default() -> Self {
        Self::from(&EpgSettings::default())
    }
}

impl From<&EpgSettings> for EpgRuntimeCfg {
    fn from(s: &EpgSettings) -> Self {
        let times = if s.fetch_hour <= 23 {
            vec![format!("{:02}:00", s.fetch_hour)]
        } else {
            default_fetch_times()
        };
        Self {
            enabled: s.enabled,
            fetch_times: times,
            prefetch_days: s.prefetch_days,
            retention_days: s.retention_days,
            past_days: s.past_days,
            failure_cooldown_min: 5,
            max_levenshtein_distance: s.max_levenshtein_distance,
            fts5_tokenizer: s.fts5_tokenizer.clone(),
            logo: EpgLogoCfg::from(&s.logo),
        }
    }
}

impl EpgRuntimeCfg {
    /// Convert to the runtime [`EpgMatcherConfig`] (FTS5 disabled only when
    /// the tokenizer is explicitly `"off"`).
    pub fn to_epg_matcher_config(&self) -> EpgMatcherConfig {
        EpgMatcherConfig {
            max_levenshtein_distance: self.max_levenshtein_distance as usize,
            enable_fts5: !self.fts5_tokenizer.eq_ignore_ascii_case("off"),
        }
    }

    /// Sort + dedupe `fetch_times`, dropping malformed entries.
    pub fn normalize_fetch_times(&mut self) {
        self.fetch_times = Self::minutes_to_hhmm(&self.fetch_times_minutes());
    }

    /// Parse `fetch_times` into minutes-of-day (0..1440), sorted & deduped.
    pub fn fetch_times_minutes(&self) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        for t in &self.fetch_times {
            if let Some(m) = parse_hhmm(t) {
                if !out.contains(&m) {
                    out.push(m);
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// Render minute-of-day values as sorted `"HH:MM"` strings.
    pub fn minutes_to_hhmm(minutes: &[u32]) -> Vec<String> {
        minutes
            .iter()
            .map(|m| format!("{:02}:{:02}", m / 60, m % 60))
            .collect()
    }

    /// Validate the fields a settings-page save can touch. Returns the first
    /// problem as an English message (API layer maps it to HTTP 400).
    pub fn validate(&self) -> Result<(), String> {
        for t in &self.fetch_times {
            if parse_hhmm(t).is_none() {
                return Err(format!("epg.fetch_times entry {:?} must be HH:MM", t));
            }
        }
        if self.prefetch_days > 30 {
            return Err("epg.prefetch_days must be between 0 and 30".to_string());
        }
        if !(1..=365).contains(&self.retention_days) {
            return Err("epg.retention_days must be between 1 and 365".to_string());
        }
        // Catch-up needs the past week in the export, so 7 is a floor, not a
        // suggestion: players list replay programmes from `/epg.xml`.
        if !(7..=180).contains(&self.past_days) {
            return Err("epg.past_days must be between 7 and 180".to_string());
        }
        if self.retention_days <= self.past_days {
            return Err(
                "epg.retention_days must be greater than epg.past_days (the past window must still exist in epg_cache)"
                    .to_string(),
            );
        }
        if !(1..=120).contains(&self.failure_cooldown_min) {
            return Err("epg.failure_cooldown_min must be between 1 and 120".to_string());
        }
        if self.max_levenshtein_distance > 20 {
            return Err("epg.max_levenshtein_distance must be between 0 and 20".to_string());
        }
        if !self.logo.mode.eq_ignore_ascii_case("local")
            && !self.logo.mode.eq_ignore_ascii_case("url")
        {
            return Err("epg.logo.mode must be \"local\" or \"url\"".to_string());
        }
        if self.logo.dir.trim().is_empty() {
            return Err("epg.logo.dir must not be empty".to_string());
        }
        if self.logo.batch_concurrency == 0 || self.logo.batch_concurrency > 32 {
            return Err("epg.logo.batch_concurrency must be between 1 and 32".to_string());
        }
        if !(1000..=120_000).contains(&self.logo.request_timeout_ms) {
            return Err("epg.logo.request_timeout_ms must be between 1000 and 120000".to_string());
        }
        if self.logo.retry_times > 10 {
            return Err("epg.logo.retry_times must be between 0 and 10".to_string());
        }
        if !(1024..=64 * 1024 * 1024).contains(&self.logo.max_bytes) {
            return Err("epg.logo.max_bytes must be between 1024 and 67108864".to_string());
        }
        Ok(())
    }
}

/// Parse `"HH:MM"` (24h) into minutes-of-day; `None` when malformed.
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let s = s.trim();
    let (h, m) = s.split_once(':')?;
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_from_settings() {
        let cfg = EpgRuntimeCfg::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.fetch_times, vec!["04:00".to_string()]);
        assert_eq!(cfg.prefetch_days, 3);
        assert_eq!(cfg.retention_days, 10);
        assert_eq!(cfg.past_days, 7);
        assert_eq!(cfg.failure_cooldown_min, 5);
        assert_eq!(cfg.logo.mode, "local");
        assert_eq!(cfg.logo.dir, "/var/lib/omniiptv/logos");
        assert!(cfg.to_epg_matcher_config().enable_fts5);
    }

    #[test]
    fn normalize_and_dedupe_times() {
        let mut cfg = EpgRuntimeCfg {
            fetch_times: vec![
                "16:00".to_string(),
                "04:00".to_string(),
                "bad".to_string(),
                "04:00".to_string(),
            ],
            ..Default::default()
        };
        cfg.normalize_fetch_times();
        assert_eq!(
            cfg.fetch_times,
            vec!["04:00".to_string(), "16:00".to_string()]
        );
        assert_eq!(cfg.fetch_times_minutes(), vec![240, 960]);
    }

    #[test]
    fn fts5_off_disables_matcher_flag() {
        let mut cfg = EpgRuntimeCfg::default();
        cfg.fts5_tokenizer = "off".to_string();
        assert!(!cfg.to_epg_matcher_config().enable_fts5);
    }

    #[test]
    fn serde_round_trip() {
        let cfg = EpgRuntimeCfg::default();
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: EpgRuntimeCfg = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(cfg.fetch_times, back.fetch_times);
        assert_eq!(cfg.logo.dir, back.logo.dir);
        assert!(back.validate().is_ok());
    }

    #[test]
    fn validation_rejects_bad_input() {
        let mut cfg = EpgRuntimeCfg::default();
        cfg.fetch_times = vec!["25:00".to_string()];
        assert!(cfg.validate().is_err());
        cfg.fetch_times = default_fetch_times();
        cfg.retention_days = 0;
        assert!(cfg.validate().is_err());
        cfg.retention_days = 10;
        cfg.logo.mode = "proxy".to_string();
        assert!(cfg.validate().is_err());
        cfg.logo.mode = "local".to_string();
        // Catch-up demands at least a full past week in the export.
        cfg.past_days = 3;
        assert!(cfg.validate().is_err());
        cfg.past_days = 7;
        cfg.retention_days = 7;
        assert!(
            cfg.validate().is_err(),
            "retention must exceed the past window"
        );
    }
}
