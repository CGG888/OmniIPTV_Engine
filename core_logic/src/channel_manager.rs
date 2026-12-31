//! Channel manager with failover orchestration
//!
//! Implements multi-source failover with circuit breaker protection.
//!
//! **Key Features from Documentation:**
//! - Primary → Backup1 → Backup2 主备源链
//! - 500ms watchdog monitoring interval
//! - 200ms switch cooldown (debounce)
//! - Circuit breaker: 3 failures / 5 minutes cooldown

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{watch, RwLock};
use tracing::{error, info, warn};

/// Source health status
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SourceHealth {
    Healthy,
    Degraded(f32), // Packet loss percentage
    Failed,
}

/// Delivery family of a channel source. Persisted explicitly as
/// `sources[].source_type`; legacy rows without the field fall back to the URL
/// shape ([`SourceType::infer`]). The console edits multicast and unicast
/// sources in separate boxes and catch-up only ever hangs off unicast sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceType {
    Multicast,
    Unicast,
}

impl Default for SourceType {
    fn default() -> Self {
        Self::Unicast
    }
}

impl SourceType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Multicast => "multicast",
            Self::Unicast => "unicast",
        }
    }

    /// Parse an API/storage value (`multicast` / `unicast`, plus Chinese labels).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "multicast" | "mcast" | "组播" => Some(Self::Multicast),
            "unicast" | "单播" => Some(Self::Unicast),
            _ => None,
        }
    }

    /// Legacy URL-based inference: native/HTTP-gateway multicast spellings are
    /// multicast, everything else is unicast.
    pub fn infer(url: &str) -> Self {
        let t = url.trim();
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("rtp://")
            || lower.starts_with("udp://")
            || lower.starts_with("igmp://")
            || omni_core_network::parse_multicast_addr(t).is_some()
        {
            Self::Multicast
        } else {
            Self::Unicast
        }
    }

    pub fn is_multicast(self) -> bool {
        matches!(self, Self::Multicast)
    }
}

/// Channel source (primary or backup)
fn is_zero_i64(v: &i64) -> bool { *v == 0 }

#[derive(Debug, Clone, Serialize)]
pub struct ChannelSource {
    pub id: u32,
    pub name: String,
    pub url: String,
    pub priority: u8,
    /// Explicit source family (multicast vs unicast). Written on every new
    /// import/edit; legacy rows without the key infer it from [`Self::url`].
    #[serde(default)]
    pub source_type: SourceType,
    /// Operator/domain label (`sources[].domain` in the DB). Empty = the single
    /// default domain — also what every pre-domain row means. It is part of the
    /// source identity, so the same address from two operators stays two
    /// sources on a single-interface box (M3 #34).
    pub domain: String,
    /// Ownership of this source. Legacy untagged rows are manual. Portal
    /// captures use `official` and separately supplied regional lists use
    /// `supplement`; an import may refresh only sources of its own role.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// Stable identity of the importer/interface snapshot that owns the source.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// Origin region of this source's playlist/lineup, if known. Kept for
    /// provenance; selection falls back to it only when `service_region` is
    /// empty on legacy rows.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub region: String,
    /// Service region of the account that supplied this source (empty = global).
    /// Supplement matching and playlist exports use it; legacy rows fall back
    /// to `region`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub service_region: String,
    /// Line binding id this source belongs to (0 = unbound). Playback resolves
    /// the per-line multicast/FCC egress NIC from `line_bindings` via this id
    /// instead of embedding it in the source URL.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub line_id: i64,
    /// IPTV interface that captured/owns this source (0 = none). Used as a
    /// fallback to find the line when `line_id` is absent.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub interface_id: i64,
    /// Catch-up (回看) capability of **this source**, from the playlist's
    /// `catchup=` attribute (`default` / `append` / `shift`). It lives on the
    /// source, not on the channel, because only unicast (HTTP/RTSP) sources can
    /// replay an operator's past window: one channel may combine a multicast
    /// live source with a unicast archive one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup: Option<String>,
    /// The playlist's `catchup-source=` URL template, `${(b)…}`/`${(e)…}`
    /// placeholders and query kept verbatim. The export maps only its origin
    /// onto this engine (see `playlist_export::engine_catchup_url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_source: Option<String>,
    /// `catchup-days=` — how far back the operator allows replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_days: Option<u32>,
    /// Explicit catch-up capability declaration (P1-4): `Some(false)` suppresses
    /// catch-up export/badge even when a template/fallback exists; `Some(true)`
    /// or `None` keep the template rule. Written from `catchup-supported=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_supported: Option<bool>,
    /// The operator's own catch-up window in days (portal `TimeShiftLength/86400`)
    /// before the 7-day export floor — informational (P1-4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_window_days: Option<u32>,
    /// `#EXTINF` attributes this engine does not interpret yet, kept so an
    /// import/export round-trip cannot silently drop them. Empty for every list
    /// that carries none (so stored JSON stays byte-identical).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra: std::collections::BTreeMap<String, String>,
    pub health: SourceHealth,
    #[serde(skip)]
    pub last_check: Instant,
    #[serde(skip)]
    pub consecutive_failures: u32,
}

impl ChannelSource {
    pub fn new(id: u32, name: String, url: String, priority: u8) -> Self {
        Self {
            id,
            name,
            url: url.clone(),
            priority,
            source_type: SourceType::infer(&url),
            domain: String::new(),
            role: String::new(),
            owner: String::new(),
            region: String::new(),
            service_region: String::new(),
            line_id: 0,
            interface_id: 0,
            catchup: None,
            catchup_source: None,
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
            extra: std::collections::BTreeMap::new(),
            health: SourceHealth::Healthy,
            last_check: Instant::now(),
            consecutive_failures: 0,
        }
    }

    /// Attach the operator/domain label (see [`Self::domain`]).
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }

    /// Attach the explicit source family (see [`SourceType`]).
    pub fn with_source_type(mut self, source_type: SourceType) -> Self {
        self.source_type = source_type;
        self
    }

    /// Attach catch-up metadata (see [`Self::catchup_source`]). Blank values are
    /// ignored, so a playlist that carries no attributes changes nothing.
    pub fn with_catchup(
        mut self,
        mode: Option<String>,
        source: Option<String>,
        days: Option<u32>,
    ) -> Self {
        self.catchup = mode.filter(|m| !m.trim().is_empty());
        self.catchup_source = source.filter(|s| !s.trim().is_empty());
        self.catchup_days = days;
        self
    }

    /// Attach the catch-up capability declaration (P1-4).
    pub fn with_catchup_decl(mut self, supported: Option<bool>, window_days: Option<u32>) -> Self {
        self.catchup_supported = supported;
        self.catchup_window_days = window_days;
        self
    }

    /// Attach the unrecognised `#EXTINF` attributes of this source's line.
    pub fn with_extra(mut self, extra: std::collections::BTreeMap<String, String>) -> Self {
        self.extra = extra;
        self
    }

    /// Does this source declare an operator catch-up URL template?
    pub fn has_catchup(&self) -> bool {
        self.catchup_source
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn mark_healthy(&mut self) {
        self.health = SourceHealth::Healthy;
        self.consecutive_failures = 0;
        self.last_check = Instant::now();
    }

    pub fn mark_degraded(&mut self, loss_rate: f32) {
        self.health = SourceHealth::Degraded(loss_rate);
        self.last_check = Instant::now();
    }

    pub fn mark_failed(&mut self) {
        self.health = SourceHealth::Failed;
        self.consecutive_failures += 1;
        self.last_check = Instant::now();
    }

    pub fn is_available(&self) -> bool {
        !matches!(self.health, SourceHealth::Failed) || self.consecutive_failures < 3
    }
}

/// Channel with multiple sources
#[derive(Debug, Clone)]
pub struct Channel {
    pub id: u32,
    pub name: String,
    pub sources: Vec<ChannelSource>,
    pub active_source: usize,
    pub last_switch: Instant,
}

impl Channel {
    pub fn new(id: u32, name: String) -> Self {
        Self {
            id,
            name,
            sources: Vec::new(),
            active_source: 0,
            last_switch: Instant::now(),
        }
    }

    pub fn add_source(&mut self, name: String, url: String, priority: u8) {
        let id = self.sources.len() as u32 + 1;
        self.sources
            .push(ChannelSource::new(id, name, url, priority));
        self.sources.sort_by_key(|s| s.priority);
    }

    pub fn get_active_source(&self) -> Option<&ChannelSource> {
        self.sources.get(self.active_source)
    }

    pub fn get_active_url(&self) -> Option<String> {
        self.get_active_source().map(|s| s.url.clone())
    }

    /// Get multicast config from active source URL (e.g. "rtp://eth2@239.77.0.119:5146")
    pub fn get_multicast_config(&self) -> Option<omni_core_network::MulticastConfig> {
        let url = self.get_active_url()?;
        parse_rtp_url(&url)
    }

    pub fn switch_to_source(&mut self, index: usize) -> bool {
        if index < self.sources.len() && index != self.active_source {
            let old_source = self.active_source;
            self.active_source = index;
            self.last_switch = Instant::now();
            info!(
                "Channel {} switched from source {} to {}",
                self.id, old_source, index
            );
            true
        } else {
            false
        }
    }

    pub fn switch_to_next_available(&mut self) -> bool {
        let start = self.active_source;
        let mut next = (start + 1) % self.sources.len();

        // Find next available source
        while next != start {
            if self.sources[next].is_available() {
                return self.switch_to_source(next);
            }
            next = (next + 1) % self.sources.len();
        }

        // If we get here, check if current source is still available
        if self.sources[start].is_available() {
            false // Stay on current source
        } else if self.sources[next].is_available() {
            self.switch_to_source(next)
        } else {
            false
        }
    }

    /// Automatic failover with source-ownership guard rails.
    ///
    /// Candidates are ranked by role (official, supplement, manual), then by
    /// their stored order instead of blindly walking array positions. A
    /// supplement is never entered unless explicitly allowed. Official sources
    /// from another operator/interface are only eligible with the cross-operator
    /// opt-in; legacy rows without an owner remain usable as manual backups.
    /// Recovery *towards* an official source is always allowed.
    pub fn switch_to_policy_backup(
        &mut self,
        allow_supplement_failover: bool,
        allow_cross_operator_failover: bool,
    ) -> bool {
        let Some(active) = self.sources.get(self.active_source) else {
            return false;
        };
        let active_role = source_role(active).to_string();
        let active_owner = active.owner.trim().to_ascii_lowercase();
        let mut best: Option<(u8, usize)> = None;

        for (index, candidate) in self.sources.iter().enumerate() {
            if index == self.active_source || !candidate.is_available() {
                continue;
            }
            let role = source_role(candidate);
            if role == "supplement" && !allow_supplement_failover {
                continue;
            }
            if role == "official" && active_role == "official" && !allow_cross_operator_failover {
                let owner = candidate.owner.trim().to_ascii_lowercase();
                if owner.is_empty() || owner != active_owner {
                    continue;
                }
            }
            let rank = match role {
                "official" => 0,
                _ if role == "supplement" => 1,
                _ => 2,
            };
            if best.map(|(r, _)| rank < r).unwrap_or(true) {
                best = Some((rank, index));
            }
        }
        let Some((_, index)) = best else {
            return false;
        };
        let to_role = source_role(&self.sources[index]).to_string();
        let to_owner = self.sources[index].owner.clone();
        let from_name = self.sources[self.active_source].name.clone();
        let to_name = self.sources[index].name.clone();
        if self.switch_to_source(index) {
            info!(
                "Channel {} policy failover: '{}' ({}/{}) -> '{}' ({}/{}); allow_supplement={}, allow_cross_operator={}",
                self.id,
                from_name,
                active_role,
                active_owner,
                to_name,
                to_role,
                to_owner,
                allow_supplement_failover,
                allow_cross_operator_failover
            );
            true
        } else {
            false
        }
    }
}

fn source_role(source: &ChannelSource) -> &'static str {
    let role = source.role.trim();
    if role.eq_ignore_ascii_case("official") {
        "official"
    } else if role.eq_ignore_ascii_case("supplement") {
        "supplement"
    } else {
        "manual"
    }
}

/// Circuit breaker state
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    /// Number of consecutive failures
    failure_count: u32,
    /// Last failure timestamp
    last_failure_time: Option<Instant>,
    /// Cooldown duration
    cooldown: Duration,
    /// Max failures before opening
    max_failures: u32,
    /// Is circuit open?
    is_open: bool,
}

impl CircuitBreaker {
    pub fn new(cooldown_secs: u64, max_failures: u32) -> Self {
        Self {
            failure_count: 0,
            last_failure_time: None,
            cooldown: Duration::from_secs(cooldown_secs),
            max_failures,
            is_open: false,
        }
    }

    pub fn record_failure(&mut self) {
        self.failure_count += 1;
        self.last_failure_time = Some(Instant::now());

        if self.failure_count >= self.max_failures {
            self.is_open = true;
            warn!(
                "Circuit breaker opened after {} failures",
                self.failure_count
            );
        }
    }

    pub fn record_success(&mut self) {
        self.failure_count = 0;
        self.is_open = false;
    }

    /// Update cooldown/threshold parameters in place (runtime adjustable via
    /// `PUT /api/settings`). Failure count and last-failure time are kept; an
    /// already-open breaker stays open until its (new) cooldown elapses.
    pub fn set_params(&mut self, cooldown_secs: u64, max_failures: u32) {
        self.cooldown = Duration::from_secs(cooldown_secs);
        self.max_failures = max_failures;
    }

    pub fn is_open(&self) -> bool {
        if self.is_open {
            if let Some(last_failure) = self.last_failure_time {
                if last_failure.elapsed() > self.cooldown {
                    // Cooldown passed, allow retry
                    return false;
                }
            }
            true
        } else {
            false
        }
    }

    pub fn should_allow_request(&self) -> bool {
        !self.is_open()
    }
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(300, 3) // 5 minutes, 3 failures
    }
}

/// Diagnostics state of a circuit breaker.
#[derive(Debug, Clone)]
pub struct CircuitState {
    /// Whether the breaker currently rejects requests.
    pub open: bool,
    /// Consecutive failures recorded.
    pub failures: u32,
    /// Cooldown duration in seconds before an open breaker allows retries.
    pub cooldown_secs: u64,
}

impl CircuitBreaker {
    /// Read-only state snapshot for diagnostics.
    pub fn state(&self) -> CircuitState {
        CircuitState {
            open: self.is_open(),
            failures: self.failure_count,
            cooldown_secs: self.cooldown.as_secs(),
        }
    }
}

/// Failover configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FailoverConfig {
    /// Watchdog monitoring interval (ms)
    pub watchdog_interval_ms: u64,
    /// Switch cooldown (ms) - prevents flapping
    pub switch_cooldown_ms: u64,
    /// Circuit breaker max failures
    pub circuit_breaker_max_failures: u32,
    /// Circuit breaker cooldown (seconds)
    pub circuit_breaker_cooldown_secs: u64,
    /// Let the no-data watchdog fall back from an official source to a
    /// `supplement` source. Defaults to false: a regional list is a gap filler,
    /// not an operator-equivalent replacement for the official stream.
    #[serde(default)]
    pub allow_supplement_failover: bool,
    /// Let automatic failover move between official sources owned by different
    /// operators/interfaces. Defaults to false so distinct operator profiles
    /// are never silently mixed; an explicit console switch is still allowed.
    #[serde(default)]
    pub allow_cross_operator_failover: bool,
    /// Tunables for the *running* no-data watchdog (`web_api::auto_failover`).
    /// Absent `[failover.watchdog]` subsection => [`WatchdogTunables::default`]
    /// (which equals the previously hard-coded 2000 ms / 3 polls / 30 s).
    #[serde(default)]
    pub watchdog: WatchdogTunables,
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            watchdog_interval_ms: 500,
            switch_cooldown_ms: 200,
            circuit_breaker_max_failures: 3,
            circuit_breaker_cooldown_secs: 300,
            allow_supplement_failover: false,
            allow_cross_operator_failover: false,
            watchdog: WatchdogTunables::default(),
        }
    }
}

/// Tunables of the server-side no-data watchdog (`web_api/auto_failover.rs`).
///
/// These are the parameters that are actually applied at runtime, replacing
/// the previously hard-coded constants. Defaults preserve current behaviour:
/// poll every 2000 ms, declare no-data after 3 consecutive no-growth polls
/// (≈6 s), and keep 30 s between automatic source switches.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WatchdogTunables {
    /// Poll interval (ms)
    pub poll_interval_ms: u64,
    /// Consecutive no-growth polls before a watched group is declared no-data
    pub no_data_polls: u32,
    /// Cooldown between automatic switches (ms), avoids flapping
    pub switch_cooldown_ms: u64,
}

impl Default for WatchdogTunables {
    fn default() -> Self {
        Self {
            poll_interval_ms: 2000,
            no_data_polls: 3,
            switch_cooldown_ms: 30000,
        }
    }
}

/// Failover orchestrator with watchdog monitoring
pub struct FailoverOrchestrator {
    channels: RwLock<Vec<Channel>>,
    circuit_breakers: RwLock<std::collections::HashMap<u32, CircuitBreaker>>,
    /// Shared, runtime-adjustable failover configuration (breaker params and
    /// switch cooldown can be changed online via `PUT /api/settings`; the
    /// handle is exposed through [`Self::runtime_handle`]).
    config: Arc<StdRwLock<FailoverConfig>>,
    shutdown_tx: watch::Sender<()>,
}

impl FailoverOrchestrator {
    pub fn new(config: FailoverConfig) -> Self {
        let (shutdown_tx, _) = watch::channel(());
        Self {
            channels: RwLock::new(Vec::new()),
            circuit_breakers: RwLock::new(std::collections::HashMap::new()),
            config: Arc::new(StdRwLock::new(config)),
            shutdown_tx,
        }
    }

    /// Shared handle to the live failover configuration (used by the web API
    /// to adjust breaker/switch parameters at runtime).
    pub fn runtime_handle(&self) -> Arc<StdRwLock<FailoverConfig>> {
        Arc::clone(&self.config)
    }

    pub async fn add_channel(&self, channel: Channel) {
        let channel_id = channel.id;
        // Read current breaker tunables up-front (never hold the std lock
        // across an await).
        let (breaker_cooldown_secs, breaker_max_failures) = {
            let g = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                g.circuit_breaker_cooldown_secs,
                g.circuit_breaker_max_failures,
            )
        };
        self.channels.write().await.push(channel);
        self.circuit_breakers.write().await.insert(
            channel_id,
            CircuitBreaker::new(breaker_cooldown_secs, breaker_max_failures),
        );
    }

    pub async fn remove_channel(&self, channel_id: u32) {
        self.channels.write().await.retain(|c| c.id != channel_id);
        self.circuit_breakers.write().await.remove(&channel_id);
    }

    /// Atomically replace every channel and rebuild breaker state so memory
    /// mirrors the DB exactly. Used after an import (which can update / add /
    /// remove arbitrary channels at once) and keeps the list free of stale
    /// duplicates.
    pub async fn replace_channels(&self, channels: Vec<Channel>) {
        let (breaker_cooldown_secs, breaker_max_failures) = {
            let g = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                g.circuit_breaker_cooldown_secs,
                g.circuit_breaker_max_failures,
            )
        };
        let ids: Vec<u32> = {
            let mut chans = self.channels.write().await;
            *chans = channels;
            chans.iter().map(|c| c.id).collect()
        };
        let mut breakers = self.circuit_breakers.write().await;
        breakers.clear();
        for id in ids {
            breakers.insert(
                id,
                CircuitBreaker::new(breaker_cooldown_secs, breaker_max_failures),
            );
        }
    }

    /// Get active URL for a channel
    pub async fn get_active_url(&self, channel_id: u32) -> Option<String> {
        let channels = self.channels.read().await;
        channels
            .iter()
            .find(|c| c.id == channel_id)
            .and_then(|c| c.get_active_url())
    }

    /// Get all channels (for web API)
    pub async fn get_channels(&self) -> Vec<Channel> {
        self.channels.read().await.clone()
    }

    /// Diagnostics snapshot: every logical channel paired with its circuit
    /// breaker state (open flag + failure count).
    pub async fn status_snapshot(&self) -> Vec<(Channel, CircuitState)> {
        let channels = self.channels.read().await.clone();
        let breakers = self.circuit_breakers.read().await;
        channels
            .into_iter()
            .map(|c| {
                let cb = breakers
                    .get(&c.id)
                    .map(|b| b.state())
                    .unwrap_or(CircuitState {
                        open: false,
                        failures: 0,
                        cooldown_secs: 0,
                    });
                (c, cb)
            })
            .collect()
    }

    /// Rename a channel (console metadata edit). Returns whether it existed.
    pub async fn rename_channel(&self, channel_id: u32, name: String) -> bool {
        let mut channels = self.channels.write().await;
        match channels.iter_mut().find(|c| c.id == channel_id) {
            Some(c) => {
                c.name = name;
                true
            }
            None => false,
        }
    }

    /// Replace a channel's full source list (console source editor). The
    /// active index is clamped to the new list length. Returns whether it
    /// existed.
    pub async fn replace_channel_sources(
        &self,
        channel_id: u32,
        sources: Vec<ChannelSource>,
        active: usize,
    ) -> bool {
        let mut channels = self.channels.write().await;
        match channels.iter_mut().find(|c| c.id == channel_id) {
            Some(c) => {
                c.sources = sources;
                c.active_source = if c.sources.is_empty() {
                    0
                } else {
                    active.min(c.sources.len() - 1)
                };
                true
            }
            None => false,
        }
    }

    /// Switch to next available source
    pub async fn switch_to_next_backup(&self, channel_id: u32) -> Option<bool> {
        self.switch_with_policy(channel_id, false).await
    }

    /// No-data watchdog entry point: select an eligible backup according to
    /// source role/ownership policy, not merely the next array position.
    pub async fn switch_to_next_fallback(&self, channel_id: u32) -> Option<bool> {
        self.switch_with_policy(channel_id, true).await
    }

    async fn switch_with_policy(&self, channel_id: u32, use_role_policy: bool) -> Option<bool> {
        // Live switch-cooldown (runtime adjustable, not held across awaits).
        let (switch_cooldown_ms, allow_supplement_failover, allow_cross_operator_failover) = {
            let g = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                g.switch_cooldown_ms,
                g.allow_supplement_failover,
                g.allow_cross_operator_failover,
            )
        };

        // Check circuit breaker
        {
            let cbs = self.circuit_breakers.read().await;
            if let Some(cb) = cbs.get(&channel_id) {
                if cb.is_open() {
                    warn!(
                        "Channel {} circuit breaker is open, skipping switch",
                        channel_id
                    );
                    return None;
                }
            }
        }

        let switched = {
            let mut channels = self.channels.write().await;
            if let Some(channel) = channels.iter_mut().find(|c| c.id == channel_id) {
                // Check cooldown
                if channel.last_switch.elapsed() < Duration::from_millis(switch_cooldown_ms) {
                    return None;
                }
                Some(if use_role_policy {
                    channel.switch_to_policy_backup(
                        allow_supplement_failover,
                        allow_cross_operator_failover,
                    )
                } else {
                    channel.switch_to_next_available()
                })
            } else {
                return None;
            }
        };

        if switched == Some(true) {
            // Record success in circuit breaker
            let mut cbs = self.circuit_breakers.write().await;
            if let Some(cb) = cbs.get_mut(&channel_id) {
                cb.record_success();
            }
        }

        switched
    }

    /// Record a failure for a channel
    pub async fn record_failure(&self, channel_id: u32) {
        let mut cbs = self.circuit_breakers.write().await;
        if let Some(cb) = cbs.get_mut(&channel_id) {
            cb.record_failure();
        }
    }

    /// Record success for a channel
    pub async fn record_success(&self, channel_id: u32) {
        let mut cbs = self.circuit_breakers.write().await;
        if let Some(cb) = cbs.get_mut(&channel_id) {
            cb.record_success();
        }
    }

    /// Re-apply the current breaker tunables (cooldown + max failures) to every
    /// existing per-channel circuit breaker. Called after a runtime `failover`
    /// settings update so new parameters affect channels that are already
    /// registered, not only future `add_channel` calls.
    pub async fn refresh_breaker_params(&self) {
        let (breaker_cooldown_secs, breaker_max_failures) = {
            let g = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                g.circuit_breaker_cooldown_secs,
                g.circuit_breaker_max_failures,
            )
        };
        let mut cbs = self.circuit_breakers.write().await;
        for cb in cbs.values_mut() {
            cb.set_params(breaker_cooldown_secs, breaker_max_failures);
        }
    }

    /// Get channel by ID
    pub async fn get_channel(&self, channel_id: u32) -> Option<Channel> {
        self.channels
            .read()
            .await
            .iter()
            .find(|c| c.id == channel_id)
            .cloned()
    }

    /// Start watchdog monitoring task
    pub fn start_watchdog(&self) -> tokio::task::JoinHandle<()> {
        let channels = Arc::new(RwLock::new(Vec::<Channel>::new()));
        let config = self.config.clone();

        // Note: In real implementation, would spawn a background task
        // that monitors source health and triggers failover
        tokio::spawn(async move {
            let interval_ms = {
                let g = config.read().unwrap_or_else(|e| e.into_inner());
                g.watchdog_interval_ms
            };
            let interval = Duration::from_millis(interval_ms);
            loop {
                tokio::time::sleep(interval).await;
                // Watchdog logic would go here
            }
        })
    }

    /// Trigger graceful shutdown
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
    }
}

impl Default for FailoverOrchestrator {
    fn default() -> Self {
        Self::new(FailoverConfig::default())
    }
}

/// Parse rtp://[interface@]multicast_ip:port into MulticastConfig
/// Supports formats:
///   - "rtp://239.77.0.119:5146" (default interface)
///   - "rtp://eth2@239.77.0.119:5146" (specific interface)
fn parse_rtp_url(url: &str) -> Option<omni_core_network::MulticastConfig> {
    let url = url.trim_start_matches("rtp://");

    // Check for interface prefix (e.g. "eth2@239.77.0.119:5146")
    let (interface_name, addr_part) = if let Some(idx) = url.find('@') {
        (Some(url[..idx].to_string()), &url[idx + 1..])
    } else {
        (None, url)
    };

    let parts: Vec<&str> = addr_part.split(':').collect();
    if parts.len() != 2 {
        return None;
    }
    let multicast_ip: Ipv4Addr = parts[0].parse().ok()?;
    let port: u16 = parts[1].parse().ok()?;

    Some(omni_core_network::MulticastConfig {
        multicast_ip,
        port,
        interface_ip: Ipv4Addr::new(0, 0, 0, 0),
        interface_name,
        recv_buffer_size: 16 * 1024 * 1024,
        multicast_ttl: 64,
    })
}

// ============ ChannelManager trait for StreamServer integration ============

#[async_trait::async_trait]
impl omni_core_network::stream_server::ChannelManager for FailoverOrchestrator {
    fn get_multicast_url(&self, channel_id: u32) -> Option<omni_core_network::MulticastConfig> {
        let channels = self.channels.blocking_read();
        channels
            .iter()
            .find(|c| c.id == channel_id)
            .and_then(|c| c.get_multicast_config())
    }

    fn record_view(&self, channel_id: u32) {
        // Record view statistics (could be expanded with per-channel counters)
        tracing::debug!("Channel {} viewed", channel_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_channel_switch() {
        let mut channel = Channel::new(1, "Test Channel".to_string());
        channel.add_source("Primary".to_string(), "udp://239.1.1.1:8000".to_string(), 1);
        channel.add_source("Backup1".to_string(), "udp://239.1.1.2:8000".to_string(), 2);

        assert_eq!(channel.active_source, 0);
        assert!(channel.get_active_url().is_some());

        // Switch to next
        assert!(channel.switch_to_next_available());
        assert_eq!(channel.active_source, 1);

        // Mark source as failed
        channel.sources[0].mark_failed();
        channel.sources[0].consecutive_failures = 3;
        assert!(!channel.sources[0].is_available());
    }

    #[test]
    fn test_circuit_breaker() {
        let mut cb = CircuitBreaker::new(1, 3); // 1 second cooldown, 3 max failures

        // Record failures
        cb.record_failure();
        assert!(!cb.is_open());

        cb.record_failure();
        assert!(!cb.is_open());

        cb.record_failure(); // Third failure opens circuit
        assert!(cb.is_open());

        // Wait for cooldown
        std::thread::sleep(Duration::from_secs(2));
        assert!(!cb.is_open()); // Should close after cooldown
    }

    #[test]
    fn test_failover_config() {
        let config = FailoverConfig::default();
        assert_eq!(config.watchdog_interval_ms, 500);
        assert_eq!(config.switch_cooldown_ms, 200);
        assert_eq!(config.circuit_breaker_max_failures, 3);
        assert_eq!(config.circuit_breaker_cooldown_secs, 300);
        assert!(!config.allow_supplement_failover);
        assert!(!config.allow_cross_operator_failover);
    }

    fn tagged_channel(active: usize, tagged: &[(&str, &str)]) -> Channel {
        let mut channel = Channel::new(7, "本地综合".to_string());
        for (index, (role, owner)) in tagged.iter().enumerate() {
            let mut source = ChannelSource::new(
                index as u32 + 1,
                format!("source-{}", index),
                format!("rtp://239.0.0.{}:5140", index + 1),
                index as u8 + 1,
            );
            source.role = (*role).to_string();
            source.owner = (*owner).to_string();
            channel.sources.push(source);
        }
        channel.active_source = active;
        channel
    }

    #[test]
    fn automatic_failover_does_not_enter_supplement_by_default() {
        let mut channel = tagged_channel(
            0,
            &[
                ("official", "interface:a"),
                ("supplement", "manual:list"),
                ("", ""),
            ],
        );
        assert!(channel.switch_to_policy_backup(false, false));
        assert_eq!(channel.active_source, 2);

        let mut allowed = tagged_channel(
            0,
            &[
                ("official", "interface:a"),
                ("supplement", "manual:list"),
                ("", ""),
            ],
        );
        assert!(allowed.switch_to_policy_backup(true, false));
        assert_eq!(allowed.active_source, 1);
    }

    #[test]
    fn automatic_failover_stays_with_same_operator_official_by_default() {
        let mut channel = tagged_channel(
            0,
            &[
                ("official", "interface:a"),
                ("official", "interface:b"),
                ("official", "interface:a"),
            ],
        );
        assert!(channel.switch_to_policy_backup(false, false));
        assert_eq!(channel.active_source, 2);
        channel.sources[0].health = SourceHealth::Failed;
        channel.sources[0].consecutive_failures = 3;
        assert!(!channel.switch_to_policy_backup(false, false));
        assert_eq!(channel.active_source, 2);

        let mut cross = tagged_channel(
            0,
            &[("official", "interface:a"), ("official", "interface:b")],
        );
        assert!(cross.switch_to_policy_backup(false, true));
        assert_eq!(cross.active_source, 1);
    }

    #[test]
    fn automatic_failover_prefers_official_over_manual_and_supplement() {
        let mut channel = tagged_channel(
            2,
            &[("manual", ""), ("official", "interface:a"), ("manual", "")],
        );
        assert!(channel.switch_to_policy_backup(false, false));
        assert_eq!(channel.active_source, 1);

        let mut all_unavailable = tagged_channel(
            0,
            &[("official", "interface:a"), ("supplement", "manual:list")],
        );
        assert!(!all_unavailable.switch_to_policy_backup(false, false));
        assert_eq!(all_unavailable.active_source, 0);
    }
}
