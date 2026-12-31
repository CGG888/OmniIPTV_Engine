//! Configuration loading for OmniIPTV Engine.
//!
//! The root [`Settings`] struct mirrors the `config.toml` contract (see
//! `config.toml.example`) field-for-field, with no `#[serde(rename)]` surprises.
//! Sub-structs adapt to the existing runtime types ([`DatabaseConfig`],
//! [`EpgMatcherConfig`], [`TimeshiftConfig`]) via conversion methods, so the
//! rest of the engine keeps its in-memory shapes unchanged.
//!
//! ## Loading philosophy
//! - A *missing section* is tolerated: every top-level field carries
//!   `#[serde(default)]`, so an absent section falls back to that section's
//!   `Default` (which mirrors the example values). A minimal config still boots.
//! - A *present-but-partial* section fails fast: leaf fields inside a present
//!   section have no per-field default (the few intentional exceptions are
//!   `network.multicast_interface` and `logging.dir`, both `Option`). Typos
//!   surface immediately rather than silently coercing.
//! - Semantic validation (IGMP version, DB backend, timeshift mode, bind
//!   address) runs at the end of [`Settings::parse`], so an invalid config
//!   aborts startup loudly instead of degrading at runtime.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::channel_manager::FailoverConfig;
use crate::database::DatabaseConfig;
use crate::epg_matcher::EpgMatcherConfig;
use crate::timeshift::{TimeshiftConfig, TimeshiftMode};

/// Errors that can occur while loading or validating configuration.
///
/// Derives `thiserror::Error` so it satisfies `sqlx::Error::Configuration`'s
/// `Box<dyn std::error::Error + Send + Sync>` requirement.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// `[database] backend` is something other than `sqlite`.
    #[error("unsupported database backend: {0} (only 'sqlite' is supported)")]
    UnsupportedDatabaseBackend(String),

    /// A `[database]` key has an unusable value (`journal_mode`, `synchronous`).
    #[error("invalid [database] setting: {0}")]
    InvalidDatabaseSetting(String),

    /// `[network] igmp_version` is not `v2`/`2` or `v3`/`3`.
    #[error("invalid igmp_version: {0} (expected 'v2' or 'v3')")]
    InvalidIgmpVersion(String),

    /// `[timeshift] default_mode` is not a known mode.
    #[error("invalid timeshift default_mode: {0} (expected 'http_template', 'rtsp_bridge', or 'local_rolling')")]
    InvalidTimeshiftMode(String),

    /// `[server] admin_token_mode` is not `off`/`write`/`all`.
    #[error("invalid admin_token_mode: {0} (expected 'off', 'write', or 'all')")]
    InvalidAdminTokenMode(String),

    /// Legacy validation error retained for API compatibility. Current startup
    /// allows an empty token and rejects protected requests fail-closed.
    #[error("admin_token must not be empty when admin_token_mode = \"{0}\"")]
    MissingAdminToken(String),

    /// `[server] bind_address:port` is not a valid `SocketAddr`.
    #[error("invalid bind address: {0}")]
    InvalidBindAddress(String),

    /// `[playback] export_style` is not `legacy`/`play`.
    #[error("invalid [playback] export_style: {0} (expected 'legacy' or 'play')")]
    InvalidPlaybackExportStyle(String),

    /// The TOML itself is malformed.
    #[error(transparent)]
    Parse(#[from] toml::de::Error),

    /// The config file could not be read (e.g. permission denied).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

// =========================================================================
// [meta] — configuration schema version
// =========================================================================

/// Current schema version of `config.toml`.
///
/// Bump this when a key is added, removed or re-typed, and add the matching
/// upgrade step to `config_tools::migrate` so that old files keep working.
pub const SCHEMA_VERSION: u32 = 2;

/// `[meta]` section: engine-owned bookkeeping (written, never edited by hand).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MetaSettings {
    /// Schema version this file targets; absent/0 means "before versioning".
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for MetaSettings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
        }
    }
}

// =========================================================================
// Root settings
// =========================================================================

/// `[portal]` section: data-driven multi-operator / line-binding switches.
///
/// Portal profiles, province/city support rows and line bindings live in the
/// SQLite tables (`portal_profiles`, `portal_regions`, `line_bindings`) and are
/// edited from the console. The config file only controls the one-time legacy
/// single-line migration performed at startup.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PortalSettings {
    /// Backfill `line_bindings` from legacy official interfaces + `[network]`
    /// NIC keys at startup (idempotent; existing lines are never overwritten).
    #[serde(default = "default_portal_legacy_migration")]
    pub legacy_migration: bool,
}

fn default_portal_legacy_migration() -> bool {
    true
}

impl Default for PortalSettings {
    fn default() -> Self {
        Self {
            legacy_migration: true,
        }
    }
}

/// Root configuration, mirroring `config.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Settings {
    #[serde(default)]
    pub meta: MetaSettings,
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub network: NetworkSettings,
    #[serde(default)]
    pub splice: SpliceSettings,
    #[serde(default)]
    pub qos: QosSettings,
    #[serde(default)]
    pub timeshift: TimeshiftSettings,
    #[serde(default)]
    pub failover: FailoverConfig,
    #[serde(default)]
    pub database: DatabaseSettings,
    #[serde(default)]
    pub epg: EpgSettings,
    #[serde(default)]
    pub logging: LoggingSettings,
    #[serde(default)]
    pub snapshot: SnapshotSettings,
    /// Symbolic playback entry (`/play/<channelKey>[/<sourceKey>]`) and keyed
    /// playlist export. Off / legacy by default so existing lists stay
    /// byte-identical until the feature is switched on deliberately.
    #[serde(default)]
    pub playback: PlaybackSettings,
    /// Data-driven multi-operator / line binding switches.
    #[serde(default)]
    pub portal: PortalSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            meta: MetaSettings::default(),
            server: ServerSettings::default(),
            network: NetworkSettings::default(),
            splice: SpliceSettings::default(),
            qos: QosSettings::default(),
            timeshift: TimeshiftSettings::default(),
            failover: FailoverConfig::default(),
            database: DatabaseSettings::default(),
            epg: EpgSettings::default(),
            logging: LoggingSettings::default(),
            snapshot: SnapshotSettings::default(),
            playback: PlaybackSettings::default(),
            portal: PortalSettings::default(),
        }
    }
}

impl Settings {
    /// Compose the server bind `SocketAddr` from `[server]`.
    pub fn server_socket_addr(&self) -> Result<SocketAddr, ConfigError> {
        let addr = format!("{}:{}", self.server.bind_address, self.server.port);
        addr.parse()
            .map_err(|_| ConfigError::InvalidBindAddress(addr))
    }

    /// Validate the cross-field / semantic constraints.
    ///
    /// Called at the end of [`Settings::parse`] so that an invalid config
    /// aborts startup instead of producing a half-working server.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.network.igmp_version_u8()?;
        self.database.to_database_config()?;
        self.timeshift.to_timeshift_config()?;
        self.server_socket_addr()?;
        self.server.admin_token_mode()?;
        self.playback.validate()?;
        Ok(())
    }

    /// Keys that are parsed and validated but have no runtime effect.
    ///
    /// Startup logs these once so an operator who sets `[server.security]`
    /// knobs does not walk away believing CORS or rate limiting is active.
    /// Keep this list in sync with the NOTE blocks in `config.toml.example`.
    pub fn unwired_runtime_warnings(&self) -> Vec<&'static str> {
        vec![
            "[server.security] cors_enabled / allowed_origins / rate_limit_rpm 仅解析未生效（CORS / 限流中间件未接线）",
        ]
    }

    /// Parse a TOML string into `Settings`, then validate.
    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        let settings: Settings = toml::from_str(content)?;
        settings.validate()?;
        Ok(settings)
    }

    /// Load `Settings` from a file path.
    ///
    /// Returns `(settings, true)` when the file is read and validated. A
    /// **missing** file is not an error: it returns `(Settings::default(),
    /// false)` so the engine still boots with documented defaults (and the
    /// caller can log a warning). Parse/validation errors are **propagated** —
    /// a malformed or semantically invalid config must never silently fall
    /// back, per the fail-fast philosophy.
    pub fn load(path: &str) -> Result<(Self, bool), ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                let settings = Self::parse(&content)?;
                Ok((settings, true))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), false)),
            Err(e) => Err(e.into()),
        }
    }
}

// =========================================================================
// [playback] — symbolic playback entry / keyed export
// =========================================================================

/// `[playback]` section.
///
/// `symbolic_enabled` gates the `/play/<channelKey>[/<sourceKey>]` routes and
/// the keyed export (`?style=play`). `export_style` picks the default playlist
/// style served by `/iptv.m3u` / `/iptv.json` (`legacy` keeps the pre-existing
/// addresses byte-for-byte). All values have defaults so an existing config
/// boots unchanged.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PlaybackSettings {
    /// Enable `/play/*` symbolic playback routes and keyed export.
    #[serde(default = "default_symbolic_enabled")]
    pub symbolic_enabled: bool,
    /// Default export style: `legacy` (raw operator-derived paths) or `play`
    /// (`/play/<key>` addresses). `play` still requires `symbolic_enabled`.
    #[serde(default = "default_export_style")]
    pub export_style: String,
    /// Keep `https://` sources as direct URLs in keyed exports (the engine has
    /// no TLS proxy, so it cannot hide them). When false, they are skipped.
    #[serde(default)]
    pub include_https: bool,
}

fn default_export_style() -> String {
    // Default export keeps the classic engine-proxied operator URLs (HTTP and
    // RTSP unicast stay distinct under /http/ and /rtsp/). The /play key mode
    // is an explicit opt-in (`?style=play` or export_style = "play").
    "legacy".to_string()
}

fn default_symbolic_enabled() -> bool {
    true
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            symbolic_enabled: default_symbolic_enabled(),
            export_style: default_export_style(),
            include_https: false,
        }
    }
}

impl PlaybackSettings {
    /// Normalised export style (`legacy` when symbolic entry is disabled).
    pub fn effective_export_style(&self) -> &'static str {
        if !self.symbolic_enabled {
            return "legacy";
        }
        match self.export_style.trim().to_ascii_lowercase().as_str() {
            "play" => "play",
            _ => "legacy",
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        match self.export_style.trim().to_ascii_lowercase().as_str() {
            "legacy" | "play" | "" => Ok(()),
            other => Err(ConfigError::InvalidPlaybackExportStyle(other.to_string())),
        }
    }
}

// =========================================================================
// [server] / [server.security]
// =========================================================================

/// `[server]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerSettings {
    pub bind_address: String,
    pub port: u16,
    /// Admin gate: `write` (default) / `off` / `all`. The scope of each mode is
    /// implemented by `web_api::admin_token` (playback and export routes are
    /// never gated, so M3U players keep working).
    #[serde(default = "default_admin_token_mode")]
    pub admin_token_mode: String,
    /// Shared secret for the mode above. When the gate is enabled and this is
    /// absent/empty, protected requests fail closed until an operator sets it.
    #[serde(default)]
    pub admin_token: Option<String>,
    /// How long a unicast / catch-up (HTTP, RTSP) session stays on `/status`
    /// after its last request, in seconds.
    ///
    /// HLS segments arrive every few seconds, so 30 s already separates "still
    /// playing" from "the player left". It is configurable because some players
    /// pause for longer between segments (or between playlist refreshes) and
    /// operators want the panel — and the kick button — to keep showing the
    /// session meanwhile.
    #[serde(default = "default_unicast_session_idle_secs")]
    pub unicast_session_idle_secs: u64,
    #[serde(default)]
    pub security: ServerSecuritySettings,
}

impl ServerSettings {
    /// Parse and validate `admin_token_mode`, returning the normalised name.
    pub fn admin_token_mode(&self) -> Result<&'static str, ConfigError> {
        let mode = match self.admin_token_mode.trim().to_ascii_lowercase().as_str() {
            "off" | "" => "off",
            "write" => "write",
            "all" => "all",
            other => return Err(ConfigError::InvalidAdminTokenMode(other.to_string())),
        };
        let has_token = self
            .admin_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());
        // An enabled gate without a secret fails closed in `AdminToken::authorize`.
        // Do not reject the whole configuration: old configs without the new
        // defaults must still boot, but they must not expose the admin surface.
        let _ = has_token;
        Ok(mode)
    }
}

/// `[server] admin_token_mode` default: protect sensitive reads and mutations.
fn default_admin_token_mode() -> String {
    "write".to_string()
}

/// `[server] unicast_session_idle_secs` default — the value the panel used
/// before it became configurable.
fn default_unicast_session_idle_secs() -> u64 {
    30
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            bind_address: "0.0.0.0".to_string(),
            port: 8080,
            admin_token_mode: default_admin_token_mode(),
            admin_token: None,
            unicast_session_idle_secs: default_unicast_session_idle_secs(),
            security: ServerSecuritySettings::default(),
        }
    }
}

/// `[server.security]` section.
///
/// Mirrored only; CORS/rate-limit middleware is not wired in this task
/// (it isn't wired today either).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerSecuritySettings {
    pub cors_enabled: bool,
    pub allowed_origins: Vec<String>,
    pub rate_limit_rpm: u32,
}

impl Default for ServerSecuritySettings {
    fn default() -> Self {
        Self {
            cors_enabled: true,
            allowed_origins: vec!["*".to_string()],
            rate_limit_rpm: 100,
        }
    }
}

// =========================================================================
// [network] / [network.igmp]
// =========================================================================

/// `[network]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkSettings {
    /// Master switch for the SPS quality probe. Off by default: probing pulls
    /// real traffic (a 4K source is ~24 Mbps), so it must be an explicit opt-in
    /// rather than something an import triggers silently.
    #[serde(default)]
    pub quality_probe_enabled: bool,
    /// Upper bound for one source probe. A plain IGMP join lands mid-GOP, so
    /// the SPS only arrives with the next IDR (measured 0.23 s on a 4K source,
    /// 0.69 s on an HD source); the probe returns as soon as an SPS parses.
    #[serde(default = "default_quality_probe_timeout_ms")]
    pub quality_probe_timeout_ms: u32,
    /// How many sources may be probed at once. Each probe holds a socket and
    /// an IGMP membership, so this caps the bandwidth a batch can pull.
    #[serde(default = "default_quality_probe_concurrency")]
    pub quality_probe_concurrency: u32,
    pub multicast_ttl: u32,
    pub multicast_recv_buffer_mb: u32,
    /// Default multicast interface for channels whose `rtp://` URL has no
    /// `rtp://<iface>@...` prefix. `None` lets the OS choose.
    #[serde(default)]
    pub multicast_interface: Option<String>,
    /// Interface that **unicast** upstream requests (`/http/*`, `/rtsp/*`, and
    /// the `/stream/:id` redirect that feeds them) are sent from — the unicast
    /// counterpart of `multicast_interface`. `None` (default) lets the kernel
    /// pick the egress interface from the routing table, which is wrong on a
    /// multi-homed IPTV gateway: a request to an operator's unicast server then
    /// leaves through the default route (WAN) instead of the IPTV NIC, and the
    /// operator only answers clients inside its own network. Catch-up/回看 uses
    /// the same `/http/*` path, so both live unicast and catch-up depend on it.
    #[serde(default)]
    pub unicast_interface: Option<String>,
    /// Interface for **FCC** (`/rtp/<ip:port>?fcc=<server>`): the UDP socket
    /// that carries the RTCP request/termination and receives the operator's
    /// unicast fast-start burst. `None` falls back to `multicast_interface`
    /// (single-IPTV setups use one NIC for both) and then to the OS default.
    #[serde(default)]
    pub fcc_interface: Option<String>,
    /// Optional hard cap on concurrent multicast channels (each costs a UDP
    /// fd + rx thread). `None` derives a cap from the process fd limit at
    /// startup (see `core_network::capacity`).
    #[serde(default)]
    pub max_channels: Option<u32>,
    /// Optional hard cap on concurrent subscriptions (each costs a TCP fd +
    /// a 2-fd pipe). `None` derives a cap from the process fd limit.
    #[serde(default)]
    pub max_subscriptions: Option<u32>,
    /// Override for the `User-Agent` sent **upstream** (playback relay only:
    /// `/http/*` and `/rtsp/*`). `None` (default) forwards the player's own UA
    /// on the HTTP path and uses `OmniIPTV-Engine/1.0` on RTSP. Set it when a
    /// source rejects the player's UA or expects a specific client string.
    #[serde(default)]
    pub upstream_user_agent: Option<String>,
    /// Override for the `Referer` sent upstream on the HTTP path. `None`
    /// (default) forwards the player's own `Referer` when it sends one.
    #[serde(default)]
    pub upstream_referer: Option<String>,
    /// Explicit IP/CIDR allowlist for private, loopback, or link-local unicast
    /// upstreams. Empty by default: the proxy only connects to globally
    /// routable addresses. Add only the operator's trusted LAN ranges here.
    #[serde(default)]
    pub upstream_private_allowlist: Vec<String>,
    /// Maximum number of concurrently active unicast upstream transfers
    /// (`/http/*` streams and RTSP sessions). Excess requests receive 429.
    #[serde(default = "default_max_concurrent_upstreams")]
    pub max_concurrent_upstreams: usize,
    /// Public media stream idle cutoff (seconds). When no payload byte moves
    /// to a client for this long (stalled upstream or a client that stopped
    /// reading), the connection is closed. `0` disables the check. Only
    /// progress is measured — total session duration is never limited.
    #[serde(default = "default_stream_idle_timeout_secs")]
    pub stream_idle_timeout_secs: u64,
    /// Minimum average client throughput in kbit/s, evaluated over a 5-second
    /// sliding window after the startup grace period. `0` disables the check.
    #[serde(default = "default_stream_slow_min_kbps")]
    pub stream_slow_min_kbps: u32,
    /// Startup grace (seconds) before the minimum-throughput check applies;
    /// lets players fill their initial buffer without being cut off.
    #[serde(default = "default_stream_slow_grace_secs")]
    pub stream_slow_grace_secs: u64,
    pub igmp_version: String,
    pub igmp_join_delay_ms: u64,
    pub igmp_leave_delay_ms: u64,
    /// Mode-probe hardening (T-05, default **on**): the RTP/bare-TS decision is
    /// provisional for the first datagrams and can be re-decided when they
    /// contradict each other, and datagrams that do not look like MPEG-TS are
    /// dropped instead of being spliced into the client stream. Set `false` to
    /// restore the historical behaviour (first datagram wins, forward
    /// everything) for streams that need it.
    #[serde(default = "default_strict_ts_probe")]
    pub strict_ts_probe: bool,
    #[serde(default)]
    pub igmp: IgmpSettings,
}

fn default_quality_probe_timeout_ms() -> u32 {
    2000
}

fn default_quality_probe_concurrency() -> u32 {
    2
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            quality_probe_enabled: false,
            quality_probe_timeout_ms: default_quality_probe_timeout_ms(),
            quality_probe_concurrency: default_quality_probe_concurrency(),
            multicast_ttl: 64,
            multicast_recv_buffer_mb: 16,
            // None => no explicit interface override (OS picks). The example
            // sets "eth2"; a missing config file stays None for zero regression.
            multicast_interface: None,
            // None => unicast egress follows the routing table (historical
            // behaviour); see the field docs.
            unicast_interface: None,
            fcc_interface: None,
            max_channels: None,
            max_subscriptions: None,
            upstream_user_agent: None,
            upstream_referer: None,
            upstream_private_allowlist: Vec::new(),
            max_concurrent_upstreams: default_max_concurrent_upstreams(),
            stream_idle_timeout_secs: default_stream_idle_timeout_secs(),
            stream_slow_min_kbps: default_stream_slow_min_kbps(),
            stream_slow_grace_secs: default_stream_slow_grace_secs(),
            igmp_version: "v3".to_string(),
            igmp_join_delay_ms: 10000,
            igmp_leave_delay_ms: 10000,
            strict_ts_probe: default_strict_ts_probe(),
            igmp: IgmpSettings::default(),
        }
    }
}

/// `[network] strict_ts_probe` default (see the field docs).
fn default_strict_ts_probe() -> bool {
    true
}

fn default_max_concurrent_upstreams() -> usize {
    128
}

fn default_stream_idle_timeout_secs() -> u64 {
    30
}

fn default_stream_slow_min_kbps() -> u32 {
    32
}

fn default_stream_slow_grace_secs() -> u64 {
    15
}

// =========================================================================
// [snapshot]
// =========================================================================

/// `[snapshot]` section — channel snapshots (player preview images).
///
/// rtp2httpd-compatible protocol: a player asks for a picture on the **same URL
/// it plays** (`X-Request-Snapshot: 1`, `Accept: image/jpeg` or `?snapshot=1`)
/// and decides what it got from the response `Content-Type`. **Off by default**:
/// producing the JPEG needs an external `ffmpeg`, and decoding a 1080p stream in
/// software is only comfortable on a fast CPU. A hardware-accelerated `ffmpeg`
/// (`-hwaccel vaapi|qsv|v4l2m2m`) is the recommended setup; the engine does not
/// branch on the device model, it only reports what the decoder managed to do.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SnapshotSettings {
    /// Master switch, **off** by default. Applied live on settings save.
    #[serde(default)]
    pub enabled: bool,
    /// Decoder executable (`ffmpeg` from `PATH` by default). OpenWrt's official
    /// `ffmpeg` package is built without h264/hevc — point this at a static
    /// build or one that carries the codecs you need.
    #[serde(default = "default_snapshot_ffmpeg_path")]
    pub ffmpeg_path: String,
    /// Extra decoder arguments, inserted **before** `-i` (where global flags such
    /// as `-hwaccel none|auto|vaapi|qsv|v4l2m2m` belong).
    #[serde(default = "default_snapshot_ffmpeg_args")]
    pub ffmpeg_args: String,
    /// Total budget for one snapshot in ms (source + decode). On expiry the
    /// decoder is killed and the request falls back to the media stream.
    #[serde(default = "default_snapshot_timeout_ms")]
    pub timeout_ms: u64,
    /// How long a produced JPEG may be reused (ms; `0` = no cache).
    #[serde(default = "default_snapshot_cache_ttl_ms")]
    pub cache_ttl_ms: u64,
    /// Maximum decoders running at the same time (hardware decoders are usually
    /// the binding limit, not the CPU).
    #[serde(default = "default_snapshot_max_concurrent")]
    pub max_concurrent: usize,
    /// Downscale the picture to this width (`0` = source resolution). A channel
    /// list only needs a thumbnail, and a smaller JPEG encodes faster.
    #[serde(default)]
    pub max_width: u32,
    /// Source preference: `auto` (**reuse an active channel**, else the operator's
    /// FCC burst, else a multicast join) / `channel` / `fcc`.
    #[serde(default = "default_snapshot_prefer")]
    pub prefer: String,
    /// Per-channel I-frame cache budget in KB for **active** channels (`0` =
    /// disabled, which turns the reuse path back into "wait for the next IDR").
    #[serde(default = "default_snapshot_gop_cache_kb")]
    pub gop_cache_kb: usize,
}

fn default_snapshot_ffmpeg_path() -> String {
    "ffmpeg".to_string()
}
fn default_snapshot_ffmpeg_args() -> String {
    "-hwaccel none".to_string()
}
fn default_snapshot_timeout_ms() -> u64 {
    3500
}
fn default_snapshot_cache_ttl_ms() -> u64 {
    30_000
}
fn default_snapshot_max_concurrent() -> usize {
    6
}
fn default_snapshot_prefer() -> String {
    "auto".to_string()
}
fn default_snapshot_gop_cache_kb() -> usize {
    2048
}

impl SnapshotSettings {
    /// Convert to the front server's snapshot configuration (ranges are clamped
    /// so a typo in the file can never produce an unbounded decoder run).
    pub fn to_snapshot_cfg(&self) -> omni_core_network::SnapshotCfg {
        omni_core_network::SnapshotCfg {
            enabled: self.enabled,
            ffmpeg_path: self.ffmpeg_path.clone(),
            ffmpeg_args: self.ffmpeg_args.clone(),
            timeout_ms: self.timeout_ms.clamp(200, 30_000),
            cache_ttl_ms: self.cache_ttl_ms.min(600_000),
            max_concurrent: self.max_concurrent.clamp(1, 16),
            max_width: self.max_width.min(4096),
            prefer: omni_core_network::Prefer::parse(&self.prefer),
            gop_cache_kb: self.gop_cache_kb.min(64 * 1024),
        }
    }
}

impl Default for SnapshotSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            ffmpeg_path: default_snapshot_ffmpeg_path(),
            ffmpeg_args: default_snapshot_ffmpeg_args(),
            timeout_ms: default_snapshot_timeout_ms(),
            cache_ttl_ms: default_snapshot_cache_ttl_ms(),
            max_concurrent: default_snapshot_max_concurrent(),
            max_width: 0,
            prefer: default_snapshot_prefer(),
            gop_cache_kb: default_snapshot_gop_cache_kb(),
        }
    }
}

impl NetworkSettings {
    /// Convert `multicast_recv_buffer_mb` to a byte count (`mb * 1024 * 1024`).
    pub fn recv_buffer_size_bytes(&self) -> u32 {
        self.multicast_recv_buffer_mb * 1024 * 1024
    }

    /// Parse `igmp_version` into a `u8` (2 or 3). Fails fast on unknown values.
    pub fn igmp_version_u8(&self) -> Result<u8, ConfigError> {
        parse_igmp_version(&self.igmp_version)
    }
}

/// `[network.igmp]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IgmpSettings {
    pub auto_fallback: bool,
}

impl Default for IgmpSettings {
    fn default() -> Self {
        Self {
            auto_fallback: true,
        }
    }
}

/// Parse an IGMP version string into a `u8` (2 or 3).
fn parse_igmp_version(v: &str) -> Result<u8, ConfigError> {
    match v.trim().to_ascii_lowercase().as_str() {
        "v3" | "3" => Ok(3),
        "v2" | "2" => Ok(2),
        _ => Err(ConfigError::InvalidIgmpVersion(v.to_string())),
    }
}

// =========================================================================
// [splice] (mirrored; zero-copy splice() path not wired in this task)
// =========================================================================

/// `[splice]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpliceSettings {
    pub pipe_capacity_kb: u32,
    pub write_buffer_size_kb: u32,
}

impl Default for SpliceSettings {
    fn default() -> Self {
        Self {
            pipe_capacity_kb: 1024,
            write_buffer_size_kb: 4096,
        }
    }
}

// =========================================================================
// [qos] — wired into the live playback paths (jitter buffer on RTSP,
// SMPTE 2022-1 FEC side channel on multicast; see web_api::qos)
// =========================================================================

/// `[qos]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QosSettings {
    pub jitter_buffer_max: u32,
    pub jitter_buffer_watchdog_ms: u64,
    pub fec_enabled: bool,
    pub fec_primary_port: u16,
    pub fec_secondary_port: u16,
    pub fec_matrix_rows: u32,
    pub fec_matrix_cols: u32,
    pub fec_window_ms: u32,
}

impl Default for QosSettings {
    fn default() -> Self {
        Self {
            jitter_buffer_max: 32,
            jitter_buffer_watchdog_ms: 40,
            // Opt-in: enables two extra IGMP joins per active multicast channel.
            fec_enabled: false,
            fec_primary_port: 8002,
            fec_secondary_port: 8004,
            fec_matrix_rows: 4,
            fec_matrix_cols: 20,
            fec_window_ms: 30,
        }
    }
}

// =========================================================================
// [timeshift] / [timeshift.local_rolling] / [timeshift.http_template]
// =========================================================================

/// `[timeshift]` section.
///
/// Only the **seek/catch-up side** of this section is wired today: the proxy
/// path (`/http/*`, `/rtsp/*`) rewrites the catch-up time value the player sent
/// before forwarding it upstream (`web_api::seek`). `default_mode` and the
/// sub-sections still only describe the (unwired) `TimeshiftRouter`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TimeshiftSettings {
    /// Master switch for catch-up seek handling on the proxy path. `false`
    /// forwards the player's query byte-for-byte, which is also what happens
    /// when `seek_name` / `seek_offset` / `default_timezone` are all unset.
    pub enabled: bool,
    pub default_mode: String,
    /// Explicit catch-up seek parameter name in the player's query. `None`
    /// (default) auto-detects `playseek` first, then `tvdr`.
    #[serde(default)]
    pub seek_name: Option<String>,
    /// End parameter for operators that use **two** parameters
    /// (`starttime` + `endtime`, as ZTE/电信 lists do) instead of one
    /// `begin-end` value. `None` auto-derives `endtime` when `seek_name` is
    /// `starttime`.
    #[serde(default)]
    pub seek_end_name: Option<String>,
    /// Seconds to add to the catch-up time before forwarding: a single value
    /// shifts both bounds, `a,b` shifts the begin and the end separately.
    /// `None` (default) = no shift. Always applied, also to times that already
    /// carry their own timezone.
    #[serde(default)]
    pub seek_offset: Option<String>,
    /// Timezone of catch-up times that do **not** carry one, used when the
    /// player's `User-Agent` has no `TZ/` marker. Accepts `UTC`, `UTC+8`,
    /// `UTC-5`, `UTC+5:30`. `None` (default) = UTC, i.e. no conversion.
    #[serde(default)]
    pub default_timezone: Option<String>,
    /// Synthesize a catch-up template for **unicast** sources that carry none, so
    /// a playlist without `catchup-source` still exports replay tags (and the
    /// console shows the 回看 badge). The template is derived from
    /// `seek_name` / `seek_end_name` / `default_timezone` above, which keeps the
    /// guess consistent with what the proxy path already does.
    ///
    /// Off by default: the engine cannot know whether the operator accepts that
    /// parameter, and a badge that cannot play is worse than no badge. Multicast
    /// sources are never touched (a multicast live stream has no past window).
    #[serde(default)]
    pub catchup_fallback: bool,
    #[serde(default)]
    pub local_rolling: LocalRollingSettings,
    #[serde(default)]
    pub http_template: HttpTemplateSettings,
    /// `[timeshift.rtsp_bridge]` — replay base URL for the RTSP bridge mode.
    #[serde(default)]
    pub rtsp_bridge: RtspBridgeSettings,
}

impl Default for TimeshiftSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            default_mode: "local_rolling".to_string(),
            seek_name: None,
            seek_end_name: None,
            seek_offset: None,
            default_timezone: None,
            catchup_fallback: false,
            local_rolling: LocalRollingSettings::default(),
            http_template: HttpTemplateSettings::default(),
            rtsp_bridge: RtspBridgeSettings::default(),
        }
    }
}

impl TimeshiftSettings {
    /// Convert to the runtime [`TimeshiftConfig`].
    pub fn to_timeshift_config(&self) -> Result<TimeshiftConfig, ConfigError> {
        let default_mode = match self.default_mode.trim() {
            "http_template" => TimeshiftMode::HttpTemplate {
                template: self.http_template.template.clone(),
            },
            "rtsp_bridge" => TimeshiftMode::RtspBridge {
                // `[timeshift.rtsp_bridge] rtsp_url` (empty = not configured →
                // the router refuses to produce a route).
                rtsp_url: self.rtsp_bridge.rtsp_url.trim().to_string(),
            },
            "local_rolling" => TimeshiftMode::LocalRolling {
                storage_path: self.local_rolling.storage_path.clone(),
                chunk_size_mb: self.local_rolling.chunk_size_mb,
                retention_hours: self.local_rolling.retention_hours,
                write_buffer_kb: self.local_rolling.write_buffer_kb,
                max_storage_gb: self.local_rolling.max_storage_gb.max(1),
            },
            other => return Err(ConfigError::InvalidTimeshiftMode(other.to_string())),
        };
        Ok(TimeshiftConfig {
            enabled: self.enabled,
            default_mode,
        })
    }
}

/// `[timeshift.local_rolling]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LocalRollingSettings {
    pub storage_path: String,
    pub chunk_size_mb: u32,
    pub retention_hours: u32,
    pub write_buffer_kb: u32,
    /// Storage quota in GB for the local rolling recorder (default 20). Was
    /// hard-coded to 20 before P2-2.
    #[serde(default = "default_max_storage_gb")]
    pub max_storage_gb: u32,
}

fn default_max_storage_gb() -> u32 {
    20
}

impl Default for LocalRollingSettings {
    fn default() -> Self {
        Self {
            storage_path: "/var/lib/omniiptv/timeshift".to_string(),
            chunk_size_mb: 128,
            retention_hours: 72,
            write_buffer_kb: 4096,
            max_storage_gb: default_max_storage_gb(),
        }
    }
}

/// `[timeshift.rtsp_bridge]` section — replay base URL for the RTSP bridge
/// mode (`rtsp_bridge` stays unwired like the rest of the Router).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RtspBridgeSettings {
    #[serde(default)]
    pub rtsp_url: String,
}

impl Default for RtspBridgeSettings {
    fn default() -> Self {
        Self {
            rtsp_url: String::new(),
        }
    }
}

/// `[timeshift.http_template]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HttpTemplateSettings {
    pub template: String,
}

impl Default for HttpTemplateSettings {
    fn default() -> Self {
        Self {
            template: "http://replay.example.com/channel/{channel}?btime={btime}&etime={etime}"
                .to_string(),
        }
    }
}

// =========================================================================
// [database]
// =========================================================================

/// `[database]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DatabaseSettings {
    pub backend: String,
    pub path: String,
    pub max_connections: u32,
    /// SQLite journal mode (`wal` default). WAL needs a shared-memory `-shm`
    /// file; on **JFFS2 / some overlay filesystems** (common for `/root` and
    /// `/var/lib` on OpenWrt routers) that can corrupt the database, so use
    /// `truncate` there. See `DatabaseConfig::journal_mode`.
    #[serde(default = "crate::database::default_journal_mode")]
    pub journal_mode: String,
    /// SQLite `synchronous` level (`normal` default; `full` is safer on flash).
    #[serde(default = "crate::database::default_synchronous")]
    pub synchronous: String,
}

impl Default for DatabaseSettings {
    fn default() -> Self {
        Self {
            backend: "sqlite".to_string(),
            path: "/var/lib/omniiptv/omniiptv.db".to_string(),
            max_connections: 10,
            journal_mode: crate::database::default_journal_mode(),
            synchronous: crate::database::default_synchronous(),
        }
    }
}

impl DatabaseSettings {
    /// Convert to the runtime [`DatabaseConfig`]. Validates the backend.
    pub fn to_database_config(&self) -> Result<DatabaseConfig, ConfigError> {
        let config = DatabaseConfig {
            backend: self.backend.clone(),
            path: self.path.clone(),
            max_connections: self.max_connections,
            journal_mode: self.journal_mode.clone(),
            synchronous: self.synchronous.clone(),
        };
        config.validate()?;
        Ok(config)
    }
}

// =========================================================================
// [epg]
// =========================================================================

/// `[epg]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EpgSettings {
    /// Master switch for the EPG/logos pipeline (additive feature gate from the
    /// EPG-localization plan). Defaults to `false` so new tables/tasks/routes
    /// stay dormant until explicitly enabled. Boot-time seed for the runtime
    /// EPG overlay (`epg_cfg` settings row overrides it when present); parsed
    /// with a per-field default on purpose — existing `[epg]` sections without
    /// the key must keep parsing.
    #[serde(default)]
    pub enabled: bool,
    pub max_levenshtein_distance: u32,
    pub fts5_tokenizer: String,
    /// Daily fetch hour (0-23, engine-local time); used by the EPG scheduler.
    /// Per-field defaults keep existing `[epg]` sections parsing.
    #[serde(default = "default_fetch_hour")]
    pub fetch_hour: u32,
    /// Days fetched ahead per provider round (parsed; consumed with the
    /// scheduler's date windowing).
    #[serde(default = "default_prefetch_days")]
    pub prefetch_days: u32,
    /// Retention window for epg_cache rows (parsed; consumed by the cleanup
    /// task in iteration 3).
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Past window exported to `/epg.xml` (days before today, floor 7) so
    /// players can list catch-up/timeshift programmes; must stay below
    /// `retention_days` so the rows still exist in `epg_cache`.
    #[serde(default = "default_past_days")]
    pub past_days: u32,
    /// Logo download/store settings (`[epg.logo]`).
    #[serde(default)]
    pub logo: EpgLogoSettings,
}

fn default_fetch_hour() -> u32 {
    4
}

fn default_prefetch_days() -> u32 {
    3
}

fn default_retention_days() -> u32 {
    10
}

fn default_past_days() -> u32 {
    7
}

fn logo_enabled_default() -> bool {
    true
}

fn logo_mode_default() -> String {
    "local".to_string()
}

fn logo_dir_default() -> String {
    "/var/lib/omniiptv/logos".to_string()
}

/// `[epg.logo]` section: local hosting of channel logos.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EpgLogoSettings {
    /// Independent master switch for the logo pipeline (download worker +
    /// `/logos/*` hosting + admin logo routes). Separate from `[epg].enabled`
    /// so an operator can keep the EPG timeline while turning logo downloads
    /// off (or the other way round).
    #[serde(default = "logo_enabled_default")]
    pub enabled: bool,
    /// `local` = download into `dir` and serve from `/logos/...` (default);
    /// `url` = compliance switch: keep URLs only, never download/store files.
    #[serde(default = "logo_mode_default")]
    pub mode: String,
    /// On-disk logo directory (keep off NAND flash; data root preferred).
    #[serde(default = "logo_dir_default")]
    pub dir: String,
    #[serde(default = "logo_concurrency_default")]
    pub batch_concurrency: u32,
    #[serde(default = "logo_timeout_default")]
    pub request_timeout_ms: u64,
    #[serde(default = "logo_retry_default")]
    pub retry_times: u32,
    /// Per-file byte cap after download.
    #[serde(default = "logo_max_bytes_default")]
    pub max_bytes: u64,
}

fn logo_concurrency_default() -> u32 {
    4
}

fn logo_timeout_default() -> u64 {
    8000
}

fn logo_retry_default() -> u32 {
    2
}

fn logo_max_bytes_default() -> u64 {
    256 * 1024
}

impl Default for EpgLogoSettings {
    fn default() -> Self {
        Self {
            enabled: logo_enabled_default(),
            mode: logo_mode_default(),
            dir: logo_dir_default(),
            batch_concurrency: logo_concurrency_default(),
            request_timeout_ms: logo_timeout_default(),
            retry_times: logo_retry_default(),
            max_bytes: logo_max_bytes_default(),
        }
    }
}

impl Default for EpgSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_levenshtein_distance: 5,
            fts5_tokenizer: "trigram".to_string(),
            fetch_hour: default_fetch_hour(),
            prefetch_days: default_prefetch_days(),
            retention_days: default_retention_days(),
            past_days: default_past_days(),
            logo: EpgLogoSettings::default(),
        }
    }
}

impl EpgSettings {
    /// Convert to the runtime [`EpgMatcherConfig`].
    ///
    /// FTS5 is enabled unless the tokenizer is explicitly `"off"`.
    pub fn to_epg_matcher_config(&self) -> EpgMatcherConfig {
        EpgMatcherConfig {
            max_levenshtein_distance: self.max_levenshtein_distance as usize,
            enable_fts5: !self.fts5_tokenizer.eq_ignore_ascii_case("off"),
        }
    }
}

// =========================================================================
// [logging]
// =========================================================================

/// `[logging]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LoggingSettings {
    pub level: String,
    pub format: String,
    /// Log directory; when set, enables daily file rotation. `None`/absent
    /// means stderr only (preserves the pre-config runtime behaviour).
    #[serde(default)]
    pub dir: Option<String>,
    pub max_file_size_mb: u32,
    pub max_files: u32,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        // Intentional divergence from config.toml.example: when no config file
        // is present we keep the *previous* runtime behaviour (stderr, "full"
        // format) for zero regression. The example opts into JSON + file
        // rotation; a present [logging] section overrides these.
        Self {
            level: "info".to_string(),
            format: "full".to_string(),
            dir: None,
            max_file_size_mb: 100,
            max_files: 5,
        }
    }
}

/// Embedded copy of `config.toml.example` — single source for the web console's
/// "restore default template" operation (kept identical to the shipped example).
pub const EXAMPLE_CONFIG: &str = include_str!("../../config.toml.example");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwired_runtime_warnings_name_server_security() {
        let warnings = Settings::default().unwired_runtime_warnings();
        assert!(warnings.iter().any(|w| w.contains("[server.security]")));
    }

    /// The shipped example is the configuration contract. It must round-trip
    /// cleanly through `Settings::parse`, and the documented key values must
    /// survive — this guards against silent contract drift.
    #[test]
    fn example_parses_and_key_values_hold() {
        let settings = Settings::parse(include_str!("../../config.toml.example"))
            .expect("config.toml.example must parse and validate");

        // [server]
        assert_eq!(settings.server.bind_address, "0.0.0.0");
        assert_eq!(settings.server.port, 8080);
        assert_eq!(settings.server.security.rate_limit_rpm, 100);

        // [network]
        assert_eq!(settings.network.multicast_ttl, 64);
        assert_eq!(settings.network.multicast_recv_buffer_mb, 16);
        assert_eq!(settings.network.recv_buffer_size_bytes(), 16 * 1024 * 1024);
        assert_eq!(
            settings.network.multicast_interface.as_deref(),
            Some("eth2")
        );
        assert_eq!(settings.network.igmp_version_u8().unwrap(), 3);

        // [database]
        assert_eq!(settings.database.backend, "sqlite");
        assert_eq!(settings.database.path, "/var/lib/omniiptv/omniiptv.db");
        assert_eq!(settings.database.max_connections, 10);

        // [logging]
        assert_eq!(settings.logging.level, "info");
        assert_eq!(settings.logging.format, "json");
        assert_eq!(settings.logging.dir.as_deref(), Some("/var/log/omniiptv"));

        // [failover]
        assert_eq!(settings.failover.circuit_breaker_max_failures, 3);
        assert_eq!(settings.failover.switch_cooldown_ms, 200);
        // [failover.watchdog] (running no-data watchdog tunables)
        assert_eq!(settings.failover.watchdog.poll_interval_ms, 2000);
        assert_eq!(settings.failover.watchdog.no_data_polls, 3);
        assert_eq!(settings.failover.watchdog.switch_cooldown_ms, 30000);

        // [epg]
        assert_eq!(settings.epg.enabled, false); // additive gate default OFF
        assert_eq!(settings.epg.max_levenshtein_distance, 5);
        assert_eq!(settings.epg.fetch_hour, 4);
        assert_eq!(settings.epg.logo.mode, "local");
        assert_eq!(settings.epg.logo.dir, "/var/lib/omniiptv/logos");
        assert!(settings.epg.to_epg_matcher_config().enable_fts5);

        // [timeshift]
        assert_eq!(settings.timeshift.default_mode, "local_rolling");
        // [portal]
        assert!(settings.portal.legacy_migration);
    }

    #[test]
    fn igmp_version_parses_v2_and_v3() {
        assert_eq!(parse_igmp_version("v3").unwrap(), 3);
        assert_eq!(parse_igmp_version("3").unwrap(), 3);
        assert_eq!(parse_igmp_version("V2").unwrap(), 2);
        assert_eq!(parse_igmp_version("2").unwrap(), 2);
        assert!(parse_igmp_version("vX").is_err());
    }

    #[test]
    fn database_rejects_non_sqlite() {
        let mut settings = Settings::default();
        settings.database.backend = "postgres".to_string();
        assert!(matches!(
            settings.database.to_database_config().unwrap_err(),
            ConfigError::UnsupportedDatabaseBackend(_)
        ));
        // sqlite still validates cleanly.
        assert!(Settings::default().database.to_database_config().is_ok());
    }

    #[test]
    fn timeshift_rejects_unknown_mode() {
        let mut settings = Settings::default();
        settings.timeshift.default_mode = "teleport".to_string();
        assert!(matches!(
            settings.timeshift.to_timeshift_config().unwrap_err(),
            ConfigError::InvalidTimeshiftMode(_)
        ));
        // http_template reads the template into the variant.
        let mut s = Settings::default();
        s.timeshift.default_mode = "http_template".to_string();
        s.timeshift.http_template.template = "http://x/{channel}".to_string();
        let cfg = s.timeshift.to_timeshift_config().unwrap();
        assert!(matches!(
            cfg.default_mode,
            TimeshiftMode::HttpTemplate { .. }
        ));
    }

    #[test]
    fn missing_sections_fall_back_to_defaults() {
        // Empty config => every section takes its Default; still validates.
        let settings = Settings::parse("").expect("empty config should default everything");
        assert_eq!(settings.server.port, 8080);
        assert_eq!(settings.database.backend, "sqlite");
        // logging diverges by design: stderr + "full" when no file.
        assert_eq!(settings.logging.format, "full");
        assert!(settings.logging.dir.is_none());
        // epg gate stays off without a section / key.
        assert!(!settings.epg.enabled);
        assert_eq!(settings.epg.fetch_hour, 4);
        assert_eq!(settings.epg.retention_days, 10);
    }

    #[test]
    fn load_missing_file_yields_defaults() {
        let (settings, loaded) = Settings::load("/nonexistent/omniiptv-no-such-file.toml")
            .expect("missing file is not an error");
        assert!(!loaded);
        assert_eq!(settings.server.port, 8080);
        assert!(settings.logging.dir.is_none());
    }

    #[test]
    fn malformed_toml_propagates() {
        assert!(Settings::parse("this is = = not toml = =").is_err());
    }
}
