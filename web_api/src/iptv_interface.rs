//! IPTV interface capture (operator portal → standard M3U → channel library).
//!
//! Chinese telecom IPTV portals expose the account's channel inventory through a
//! private page (the `iptv` account page, e.g. `/iptvepg/frame205/...`) whose
//! body carries `CTCSetConfig('Channel', 'ChannelID="…",ChannelName="…",…')`
//! lines. Every line holds the multicast URL, the unicast/RTSP URL, the
//! timeshift parameters (7-day catch-up) and the HD flag. This module turns one
//! such page into an ordinary M3U playlist (tvg-id / tvg-name / tvg-logo /
//! group-title / catchup / catchup-source / catchup-days) and feeds it through
//! the same `run_m3u_import` path the manual import uses — so an interface and
//! a hand-imported playlist converge on the same channel rows, the same source
//! list and the same EPG/logo wiring.
//!
//! Design rules:
//! - Capture is read-only: no channel row is deleted and no hand-edited
//!   metadata is overwritten beyond what a normal import already does.
//! - The generated playlist always groups lines by channel identity
//!   (`tvg-id`/`tvg-name`), regardless of the global `import_group_enabled`
//!   knob: one logical channel per portal channel, multicast first, then
//!   unicast.
//! - `tvg-id` defaults to the channel **name** because the operator EPG feed
//!   (XMLTV from the IPTV EPG gateway) keys channels by name; it is configurable
//!   (`name` / `channel_id` / `user_channel_id`) for operators that key by id.
//! - Optional auto-refresh: `interval_min` > 0 makes a background loop re-fetch
//!   and re-apply the interface, so a rotated account/channel list keeps flowing.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;

use super::handlers::ApiResponse;
use super::m3u_exporter::parse_m3u;
use super::state::AppState;

/// Background loop poll interval (cheap: one SQLite query).
const SCHED_POLL_MS: u64 = 60_000;
/// Catch-up window in days. The operator's TimeShiftLength is usually 3 days,
/// but the catch-up list should cover a full week (user requirement), so the
/// shorter portal window never wins.
const DEFAULT_CATCHUP_DAYS: i64 = 7;
/// Catch-up placeholder understood by the engine (`seek.rs`).
const SEEK_TEMPLATE: &str = "${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}";
/// Default quality label stamped on every captured source: the source's mode
/// plus the quality class the portal announced for its channel, e.g.
/// `组播-UHD` / `单播-HD` — the same shape the probe writes for sources that
/// carry no label. The captured data has no frame rate, so the default tail has
/// none; `{fps}` (from the interface's `fps_hd` / `fps_sd`) and the legacy
/// `{qname}` alias still expand for a custom template.
const DEFAULT_LABEL_TEMPLATE: &str = "{mode}-{quality}";
/// The default this engine shipped before 2026-12-27. It is treated as "unset"
/// so a stored interface picks up the current default without a migration.
const LEGACY_LABEL_TEMPLATE: &str = "{mode}-{quality}-{fps}fps";

// ============================================================================
// Data model
// ============================================================================

/// One configured IPTV interface (operator portal capture endpoint).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(Default))]
pub struct IptvInterface {
    pub id: i64,
    pub name: String,
    /// Portal page URL that returns the `CTCSetConfig` channel inventory.
    pub url: String,
    /// Extra request headers, one `Name: value` per line.
    pub headers: String,
    /// `auto` | `utf-8` | `gbk`.
    pub encoding: String,
    pub timeout_secs: i64,
    /// Auto-refresh interval; `0` = manual only.
    pub interval_min: i64,
    pub enabled: bool,
    /// Operator label stamped on every imported source (`""` = default domain).
    pub import_domain: String,
    /// `name` | `channel_id` | `user_channel_id` → `tvg-id`.
    pub tvg_id_field: String,
    /// `auto` (heuristic 央视/卫视/广东本地/其他/4K) | `fixed`.
    pub group_rule: String,
    /// Group used when `group_rule = "fixed"`.
    pub group_title: String,
    /// Optional logo template; `{name}` is replaced by the channel name.
    pub logo_template: String,
    /// Optional catch-up template; `{url}` = live URL, `{b}`/`{e}` time
    /// placeholders; empty = derive from the portal's `TimeShiftURL`.
    pub catchup_template: String,
    /// Optional operator FCC server (`ip:port`), appended to multicast URLs.
    pub fcc_server: String,
    /// Optional region of this interface's lineup (uppercase code, empty = global).
    pub region: String,
    /// Optional service region of the account (uppercase code). Blank inherits
    /// `region`; this is what decides which regional playlist exports receive
    /// the captured sources, regardless of the lineup's origin region.
    #[serde(default)]
    pub service_region: String,
    /// Official portal profile: `gd` (Guangdong Telecom Huawei CTC EDS/OAuth,
    /// the historical default) or `hn` (Hunan Telecom Changde ZTE/Mango
    /// private-network JSON portal). Unrelated to the export-scoping `region`.
    pub portal_region: String,
    /// Province / city / operator resolved from the data-driven region catalog.
    /// Empty on legacy rows; derived from `portal_region` at capture time.
    pub province_code: String,
    pub city_code: String,
    pub operator: String,
    /// Optional explicit line binding id; 0 = resolve by province/city/operator.
    pub line_id: i64,
    /// `official` (operator portal account) | `supplement` (regional M3U snapshot).
    pub role: String,
    /// Quality label template stamped on every generated URL line.
    pub label_template: String,
    /// Frame rate used for HD/UHD sources (Guangdong Telecom: 1080i/4K → 50).
    pub fps_hd: i64,
    /// Frame rate used for SD sources.
    pub fps_sd: i64,
    /// Replace this interface's previously imported sources instead of appending
    /// (mandatory for expiring unicast `accountinfo` URLs; multicast is refreshed
    /// in place too).
    pub replace_sources: bool,
    /// `simple` (direct portal page GET) | `eds` (China Telecom EDS/OAuth chain).
    pub auth_mode: String,
    /// IPTV account (the operator `UserID` / PPPoE account name).
    pub account: String,
    /// IPTV account password; never serialized back to the console.
    #[serde(skip)]
    pub password: String,
    /// STB MAC the portal binds the session to (`50:01:6B:DC:AB:7E`).
    pub stb_mac: String,
    /// STB serial number (Shanghai SMG portal binds the session to it).
    pub stb_sn: String,
    /// STB private-network IP (Shanghai SMG portal).
    pub stb_ip: String,
    /// STB model/type (`B860A` Shanghai / `Z86` Hainan; profile default when empty).
    pub stb_type: String,
    /// Captured hexadecimal Authenticator (Hainan ZTE iptvepg; sensitive).
    #[serde(skip)]
    pub stb_authenticator: String,
    /// EDS entry URL (empty = the Guangdong Telecom default in `auth.rs`).
    pub eds_url: String,
    /// Optional egress interface for portal traffic (`pppoe-IPTV`, …).
    pub bind_interface: String,
    /// Optional resolver for the portal hostnames (`ip` / `ip:port`); empty =
    /// the router's own `/etc/resolv.conf`.
    pub dns_server: String,
    /// Per-interface catch-up rewrite profile (P1-2); empty = inherit the
    /// global `[timeshift]` value field by field.
    pub seek_name: String,
    pub seek_end_name: String,
    pub seek_offset: String,
    pub default_timezone: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_fetch_at_ms: Option<i64>,
    pub last_fetch_ok: Option<bool>,
    pub last_fetch_error: String,
    pub last_fetch_summary: String,
    pub last_fetch_channels: i64,
    /// When an applied refresh last committed successfully. Failed attempts and
    /// successful previews must not move this timestamp.
    pub last_success_at_ms: Option<i64>,
    pub last_success_summary: String,
    pub last_success_channels: i64,
}

impl IptvInterface {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, String> {
        Ok(Self {
            id: row.try_get("id").map_err(|e| e.to_string())?,
            name: row.try_get("name").map_err(|e| e.to_string())?,
            url: row.try_get("url").map_err(|e| e.to_string())?,
            headers: row.try_get("headers").map_err(|e| e.to_string())?,
            encoding: row.try_get("encoding").map_err(|e| e.to_string())?,
            timeout_secs: row.try_get("timeout_secs").map_err(|e| e.to_string())?,
            interval_min: row.try_get("interval_min").map_err(|e| e.to_string())?,
            enabled: row
                .try_get::<i64, _>("enabled")
                .map_err(|e| e.to_string())?
                != 0,
            import_domain: row.try_get("import_domain").map_err(|e| e.to_string())?,
            tvg_id_field: row.try_get("tvg_id_field").map_err(|e| e.to_string())?,
            group_rule: row.try_get("group_rule").map_err(|e| e.to_string())?,
            group_title: row.try_get("group_title").map_err(|e| e.to_string())?,
            logo_template: row.try_get("logo_template").map_err(|e| e.to_string())?,
            catchup_template: row.try_get("catchup_template").map_err(|e| e.to_string())?,
            fcc_server: row.try_get("fcc_server").map_err(|e| e.to_string())?,
            region: row.try_get::<String, _>("region").unwrap_or_default(),
            service_region: row
                .try_get::<String, _>("service_region")
                .unwrap_or_default(),
            portal_region: normalize_portal_region(
                &row.try_get::<String, _>("portal_region")
                    .unwrap_or_default(),
            ),
            province_code: row.try_get::<String, _>("province_code").unwrap_or_default(),
            city_code: row.try_get::<String, _>("city_code").unwrap_or_default(),
            operator: row.try_get::<String, _>("operator").unwrap_or_default(),
            line_id: row.try_get::<i64, _>("line_id").unwrap_or(0),
            role: {
                let role = row.try_get::<String, _>("role").unwrap_or_default();
                if role.eq_ignore_ascii_case("supplement") {
                    "supplement".to_string()
                } else {
                    "official".to_string()
                }
            },
            label_template: row
                .try_get::<String, _>("label_template")
                .unwrap_or_else(|_| DEFAULT_LABEL_TEMPLATE.to_string()),
            fps_hd: row.try_get::<i64, _>("fps_hd").unwrap_or(50),
            fps_sd: row.try_get::<i64, _>("fps_sd").unwrap_or(25),
            replace_sources: row
                .try_get::<i64, _>("replace_sources")
                .map(|v| v != 0)
                .unwrap_or(true),
            auth_mode: row
                .try_get::<String, _>("auth_mode")
                .unwrap_or_else(|_| "simple".to_string()),
            account: row.try_get::<String, _>("account").unwrap_or_default(),
            password: row.try_get::<String, _>("password").unwrap_or_default(),
            stb_mac: row.try_get::<String, _>("stb_mac").unwrap_or_default(),
            stb_sn: row.try_get::<String, _>("stb_sn").unwrap_or_default(),
            stb_ip: row.try_get::<String, _>("stb_ip").unwrap_or_default(),
            stb_type: row.try_get::<String, _>("stb_type").unwrap_or_default(),
            stb_authenticator: row
                .try_get::<String, _>("stb_authenticator")
                .unwrap_or_default(),
            eds_url: row.try_get::<String, _>("eds_url").unwrap_or_default(),
            bind_interface: row
                .try_get::<String, _>("bind_interface")
                .unwrap_or_default(),
            dns_server: row.try_get::<String, _>("dns_server").unwrap_or_default(),
            seek_name: row.try_get::<String, _>("seek_name").unwrap_or_default(),
            seek_end_name: row
                .try_get::<String, _>("seek_end_name")
                .unwrap_or_default(),
            seek_offset: row.try_get::<String, _>("seek_offset").unwrap_or_default(),
            default_timezone: row
                .try_get::<String, _>("default_timezone")
                .unwrap_or_default(),
            created_at_ms: row.try_get("created_at_ms").map_err(|e| e.to_string())?,
            updated_at_ms: row.try_get("updated_at_ms").map_err(|e| e.to_string())?,
            last_fetch_at_ms: row.try_get("last_fetch_at_ms").map_err(|e| e.to_string())?,
            last_fetch_ok: row
                .try_get::<Option<i64>, _>("last_fetch_ok")
                .map_err(|e| e.to_string())?
                .map(|v| v != 0),
            last_fetch_error: row.try_get("last_fetch_error").map_err(|e| e.to_string())?,
            last_fetch_summary: row
                .try_get("last_fetch_summary")
                .map_err(|e| e.to_string())?,
            last_fetch_channels: row
                .try_get("last_fetch_channels")
                .map_err(|e| e.to_string())?,
            last_success_at_ms: row
                .try_get("last_success_at_ms")
                .map_err(|e| e.to_string())?,
            last_success_summary: row
                .try_get("last_success_summary")
                .map_err(|e| e.to_string())?,
            last_success_channels: row
                .try_get("last_success_channels")
                .map_err(|e| e.to_string())?,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "url": self.url,
            "headers": self.headers,
            "encoding": self.encoding,
            "timeout_secs": self.timeout_secs,
            "interval_min": self.interval_min,
            "enabled": self.enabled,
            "import_domain": self.import_domain,
            "tvg_id_field": self.tvg_id_field,
            "group_rule": self.group_rule,
            "group_title": self.group_title,
            "logo_template": self.logo_template,
            "catchup_template": self.catchup_template,
            "fcc_server": self.fcc_server,
            "region": self.region,
            "service_region": self.service_region,
            "portal_region": self.portal_region,
            "province_code": self.province_code,
            "city_code": self.city_code,
            "operator": self.operator,
            "line_id": self.line_id,
            "role": self.role,
            "label_template": self.label_template,
            "fps_hd": self.fps_hd,
            "fps_sd": self.fps_sd,
            "replace_sources": self.replace_sources,
            "auth_mode": self.auth_mode,
            "account": self.account,
            "has_password": !self.password.is_empty(),
            "stb_mac": self.stb_mac,
            "stb_sn": self.stb_sn,
            "stb_ip": self.stb_ip,
            "stb_type": self.stb_type,
            "has_stb_authenticator": !self.stb_authenticator.is_empty(),
            "eds_url": self.eds_url,
            "bind_interface": self.bind_interface,
            "dns_server": self.dns_server,
            "seek_name": self.seek_name,
            "seek_end_name": self.seek_end_name,
            "seek_offset": self.seek_offset,
            "default_timezone": self.default_timezone,
            "created_at_ms": self.created_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "last_fetch_at_ms": self.last_fetch_at_ms,
            "last_fetch_ok": self.last_fetch_ok,
            "last_fetch_error": self.last_fetch_error,
            "last_fetch_summary": self.last_fetch_summary,
            "last_fetch_channels": self.last_fetch_channels,
            "last_success_at_ms": self.last_success_at_ms,
            "last_success_summary": self.last_success_summary,
            "last_success_channels": self.last_success_channels,
        })
    }

    /// API representation with the effective FCC for the console. `fcc_server`
    /// remains the stored/manual value; a supplement's inherited operator value
    /// is computed on every read so it follows the official interface instead
    /// of being frozen into its own row.
    fn to_api_json(&self, items: &[IptvInterface]) -> Value {
        let mut value = self.to_json();
        let mut redacted: Vec<&str> = Vec::new();
        // Credentials never leave the server once stored. The edit form shows
        // an empty protected field; leaving it empty keeps the stored value,
        // while entering a new value replaces it. This also hides values on
        // read-only list responses consumed by other browser tabs.
        if mask_url(&self.url) != self.url {
            value["url"] = json!(REDACTED_FIELD);
            redacted.push("url");
        }
        for (key, field, present) in [
            ("headers", "headers", !self.headers.is_empty()),
            ("account", "account", !self.account.is_empty()),
            ("stb_mac", "stb_mac", !self.stb_mac.is_empty()),
            ("stb_sn", "stb_sn", !self.stb_sn.is_empty()),
            ("stb_authenticator", "stb_authenticator", !self.stb_authenticator.is_empty()),
            ("eds_url", "eds_url", !self.eds_url.is_empty()),
        ] {
            if present {
                value[field] = json!(REDACTED_FIELD);
                redacted.push(key);
            }
        }
        value["redacted_fields"] = json!(redacted);
        let (effective, source) = if self.role.eq_ignore_ascii_case("supplement") {
            supplement_fcc(&Draft::from_model(self), items)
        } else {
            (
                (!self.fcc_server.trim().is_empty()).then(|| self.fcc_server.trim().to_string()),
                "",
            )
        };
        value["effective_fcc_server"] = json!(effective.unwrap_or_default());
        value["fcc_server_source"] = json!(source);
        value
    }
}

/// Partial body accepted by create/update/preview (all optional).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InterfaceInput {
    pub name: Option<String>,
    pub url: Option<String>,
    pub headers: Option<String>,
    pub encoding: Option<String>,
    pub timeout_secs: Option<i64>,
    pub interval_min: Option<i64>,
    pub enabled: Option<bool>,
    pub import_domain: Option<String>,
    pub tvg_id_field: Option<String>,
    pub group_rule: Option<String>,
    pub group_title: Option<String>,
    pub logo_template: Option<String>,
    pub catchup_template: Option<String>,
    pub fcc_server: Option<String>,
    pub region: Option<String>,
    pub service_region: Option<String>,
    pub portal_region: Option<String>,
    pub province_code: Option<String>,
    pub city_code: Option<String>,
    pub operator: Option<String>,
    pub line_id: Option<i64>,
    pub role: Option<String>,
    pub label_template: Option<String>,
    pub fps_hd: Option<i64>,
    pub fps_sd: Option<i64>,
    pub replace_sources: Option<bool>,
    pub auth_mode: Option<String>,
    pub account: Option<String>,
    pub password: Option<String>,
    pub stb_mac: Option<String>,
    pub stb_sn: Option<String>,
    pub stb_ip: Option<String>,
    pub stb_type: Option<String>,
    pub stb_authenticator: Option<String>,
    pub eds_url: Option<String>,
    pub bind_interface: Option<String>,
    pub dns_server: Option<String>,
    /// Per-interface catch-up rewrite profile (P1-2); empty string = inherit.
    pub seek_name: Option<String>,
    pub seek_end_name: Option<String>,
    pub seek_offset: Option<String>,
    pub default_timezone: Option<String>,
    /// Existing row used to supply protected fields during preview/auth-test.
    pub id: Option<i64>,
}

const REDACTED_FIELD: &str = "••••••••";

/// `true` for a plausible STB MAC: six two-digit hex groups separated by `:`
/// or `-` (`50:01:6B:DC:AB:7E`). Anything else — a bare number such as a
/// password, a masked placeholder, a truncated address — is rejected so a bad
/// console round-trip can never replace the stored MAC and break every capture
/// with `invalid_mac`.
pub(crate) fn is_valid_stb_mac(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s == REDACTED_FIELD {
        return false;
    }
    let groups: Vec<&str> = if s.contains(':') {
        s.split(':').collect()
    } else if s.contains('-') {
        s.split('-').collect()
    } else {
        return false;
    };
    groups.len() == 6
        && groups
            .iter()
            .all(|g| g.len() == 2 && g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Canonical official portal profile: empty/unknown legacy values fall back to
/// the historical Guangdong profile so existing rows keep working unchanged.
fn normalize_portal_region(raw: &str) -> String {
    let v = raw.trim().to_ascii_lowercase();
    if v.is_empty() {
        super::hunan_portal::PORTAL_REGION_GD.to_string()
    } else {
        v
    }
}

/// Resolve the data-driven portal profile + province/city/operator for one
/// official interface draft. Fills the resolved fields back into the draft so
/// validation and capture use the catalog's canonical profile id, location and
/// generic auth primitive (`auth_kind`).
async fn resolve_draft_portal(
    db: &sqlx::sqlite::SqlitePool,
    draft: &mut Draft,
) -> Result<super::portal_profiles::ResolvedPortal, String> {
    let service_hint = draft.effective_service_region();
    let resolved = super::portal_profiles::resolve_portal(
        db,
        &draft.portal_region,
        &draft.province_code,
        &draft.city_code,
        &draft.operator,
        &service_hint,
    )
    .await?;
    draft.portal_region = resolved.profile.id.clone();
    draft.province_code = resolved.province_code.clone();
    draft.city_code = resolved.city_code.clone();
    draft.operator = resolved.operator.clone();
    draft.auth_kind = resolved.profile.auth_kind.clone();
    draft.profile_config = resolved.profile.config.clone();
    if let Some(line) = super::portal_profiles::resolve_line_for_location(
        db,
        &draft.province_code,
        &draft.city_code,
        &draft.operator,
        draft.line_id,
    )
    .await?
    {
        if !line.profile_id.trim().is_empty()
            && !line.profile_id.eq_ignore_ascii_case(&resolved.profile.id)
        {
            return Err(format!(
                "线路绑定 `{}` 指向档案 `{}`，与当前解析的档案 `{}` 不一致，请修正线路或接口档案",
                line.line_key, line.profile_id, resolved.profile.id
            ));
        }
        draft.line_id = line.id;
        let base = line.interface.trim().to_string();
        let pick = |role: &str| {
            let r = role.trim();
            if r.is_empty() { base.clone() } else { r.to_string() }
        };
        let portal = pick(&line.portal_interface);
        let multicast = pick(&line.multicast_interface);
        let unicast = pick(&line.unicast_interface);
        let fcc = pick(&line.fcc_interface);
        if line.fallback_policy == "strict" {
            for (label, value) in [
                ("抓取", &portal),
                ("组播", &multicast),
                ("单播", &unicast),
                ("FCC", &fcc),
            ] {
                if value.is_empty() {
                    return Err(format!(
                        "线路 `{}` 为 strict 模式，但缺少 {label} 网卡配置",
                        line.line_key
                    ));
                }
            }
        }
        if !portal.is_empty() {
            draft.bind_interface = portal;
        }
        draft.multicast_interface = multicast;
        draft.fcc_interface = fcc;
    }
    if draft.region.trim().is_empty() {
        draft.region = resolved.city_alias.clone();
    }
    if draft.service_region.trim().is_empty() {
        draft.service_region = resolved.city_alias.clone();
    }
    Ok(resolved)
}

/// Persist the resolved location/profile/line metadata back to the interface
/// row so exports and diagnostics see it without waiting for a full re-save.
async fn persist_resolved_location(
    db: &sqlx::sqlite::SqlitePool,
    id: i64,
    draft: &Draft,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE iptv_interfaces SET portal_region = ?, province_code = ?, city_code = ?,
           operator = ?, line_id = ?, bind_interface = ?, updated_at_ms = ? WHERE id = ?",
    )
    .bind(&draft.portal_region)
    .bind(draft.province_code.trim().to_ascii_uppercase())
    .bind(draft.city_code.trim().to_ascii_uppercase())
    .bind(draft.operator.trim().to_ascii_lowercase())
    .bind(draft.line_id)
    .bind(&draft.bind_interface)
    .bind(now_ms())
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Draft used to build a playlist before (or without) persisting it.
#[derive(Debug, Clone)]
struct Draft {
    name: String,
    url: String,
    headers: String,
    encoding: String,
    timeout_secs: i64,
    interval_min: i64,
    enabled: bool,
    import_domain: String,
    tvg_id_field: String,
    group_rule: String,
    group_title: String,
    logo_template: String,
    catchup_template: String,
    fcc_server: String,
    region: String,
    service_region: String,
    portal_region: String,
    province_code: String,
    city_code: String,
    operator: String,
    line_id: i64,
    /// Resolved per-line egress overrides (empty = global `[network]` fallback).
    multicast_interface: String,
    fcc_interface: String,
    /// Generic auth primitive selected by the resolved portal profile.
    auth_kind: String,
    /// Resolved profile config (endpoints/parameters); not persisted here.
    profile_config: Value,
    role: String,
    label_template: String,
    fps_hd: i64,
    fps_sd: i64,
    replace_sources: bool,
    auth_mode: String,
    account: String,
    password: String,
    stb_mac: String,
    stb_sn: String,
    stb_ip: String,
    stb_type: String,
    stb_authenticator: String,
    eds_url: String,
    bind_interface: String,
    dns_server: String,
    seek_name: String,
    seek_end_name: String,
    seek_offset: String,
    default_timezone: String,
}

impl Draft {
    fn from_input(input: &InterfaceInput) -> Self {
        Self {
            name: input.name.clone().unwrap_or_default(),
            url: input.url.clone().unwrap_or_default(),
            headers: input.headers.clone().unwrap_or_default(),
            encoding: input.encoding.clone().unwrap_or_else(|| "auto".into()),
            timeout_secs: input.timeout_secs.unwrap_or(30),
            interval_min: input.interval_min.unwrap_or(0),
            enabled: input.enabled.unwrap_or(true),
            import_domain: input.import_domain.clone().unwrap_or_default(),
            tvg_id_field: input.tvg_id_field.clone().unwrap_or_else(|| "auto".into()),
            group_rule: input.group_rule.clone().unwrap_or_else(|| "auto".into()),
            group_title: input.group_title.clone().unwrap_or_default(),
            logo_template: input.logo_template.clone().unwrap_or_default(),
            catchup_template: input.catchup_template.clone().unwrap_or_default(),
            fcc_server: input.fcc_server.clone().unwrap_or_default(),
            region: input
                .region
                .clone()
                .unwrap_or_default()
                .trim()
                .to_ascii_uppercase(),
            service_region: input
                .service_region
                .clone()
                .unwrap_or_default()
                .trim()
                .to_ascii_uppercase(),
            portal_region: normalize_portal_region(input.portal_region.as_deref().unwrap_or("")),
            province_code: input.province_code.clone().unwrap_or_default().trim().to_ascii_uppercase(),
            city_code: input.city_code.clone().unwrap_or_default().trim().to_ascii_uppercase(),
            operator: input.operator.clone().unwrap_or_default().trim().to_ascii_lowercase(),
            line_id: input.line_id.unwrap_or(0),
            multicast_interface: String::new(),
            fcc_interface: String::new(),
            // Left empty until the data-driven profile is resolved; legacy
            // direct callers fall back to the portal_region heuristic in validate().
            auth_kind: String::new(),
            profile_config: json!({}),
            role: input
                .role
                .as_deref()
                .unwrap_or("official")
                .trim()
                .to_ascii_lowercase(),
            label_template: input
                .label_template
                .clone()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_LABEL_TEMPLATE.to_string()),
            fps_hd: input.fps_hd.unwrap_or(50),
            fps_sd: input.fps_sd.unwrap_or(25),
            replace_sources: input.replace_sources.unwrap_or(true),
            auth_mode: input.auth_mode.clone().unwrap_or_else(|| "simple".into()),
            account: input.account.clone().unwrap_or_default(),
            password: input.password.clone().unwrap_or_default(),
            stb_mac: input.stb_mac.clone().unwrap_or_default(),
            stb_sn: input.stb_sn.clone().unwrap_or_default(),
            stb_ip: input.stb_ip.clone().unwrap_or_default(),
            stb_type: input.stb_type.clone().unwrap_or_default(),
            stb_authenticator: input.stb_authenticator.clone().unwrap_or_default(),
            eds_url: input.eds_url.clone().unwrap_or_default(),
            bind_interface: input.bind_interface.clone().unwrap_or_default(),
            dns_server: input.dns_server.clone().unwrap_or_default(),
            seek_name: input.seek_name.clone().unwrap_or_default(),
            seek_end_name: input.seek_end_name.clone().unwrap_or_default(),
            seek_offset: input.seek_offset.clone().unwrap_or_default(),
            default_timezone: input.default_timezone.clone().unwrap_or_default(),
        }
    }

    fn from_model(m: &IptvInterface) -> Self {
        Self {
            name: m.name.clone(),
            url: m.url.clone(),
            headers: m.headers.clone(),
            encoding: m.encoding.clone(),
            timeout_secs: m.timeout_secs,
            interval_min: m.interval_min,
            enabled: m.enabled,
            import_domain: m.import_domain.clone(),
            tvg_id_field: m.tvg_id_field.clone(),
            group_rule: m.group_rule.clone(),
            group_title: m.group_title.clone(),
            logo_template: m.logo_template.clone(),
            catchup_template: m.catchup_template.clone(),
            fcc_server: m.fcc_server.clone(),
            region: m.region.trim().to_ascii_uppercase(),
            service_region: m.service_region.trim().to_ascii_uppercase(),
            portal_region: normalize_portal_region(&m.portal_region),
            province_code: m.province_code.trim().to_ascii_uppercase(),
            city_code: m.city_code.trim().to_ascii_uppercase(),
            operator: m.operator.trim().to_ascii_lowercase(),
            line_id: m.line_id,
            multicast_interface: String::new(),
            fcc_interface: String::new(),
            auth_kind: String::new(),
            profile_config: json!({}),
            role: if m.role.eq_ignore_ascii_case("supplement") {
                "supplement".to_string()
            } else {
                "official".to_string()
            },
            label_template: if m.label_template.trim().is_empty() {
                DEFAULT_LABEL_TEMPLATE.to_string()
            } else {
                m.label_template.clone()
            },
            fps_hd: if m.fps_hd > 0 { m.fps_hd } else { 50 },
            fps_sd: if m.fps_sd > 0 { m.fps_sd } else { 25 },
            replace_sources: m.replace_sources,
            auth_mode: m.auth_mode.clone(),
            account: m.account.clone(),
            password: m.password.clone(),
            stb_mac: m.stb_mac.clone(),
            stb_sn: m.stb_sn.clone(),
            stb_ip: m.stb_ip.clone(),
            stb_type: m.stb_type.clone(),
            stb_authenticator: m.stb_authenticator.clone(),
            eds_url: m.eds_url.clone(),
            bind_interface: m.bind_interface.clone(),
            dns_server: m.dns_server.clone(),
            seek_name: m.seek_name.clone(),
            seek_end_name: m.seek_end_name.clone(),
            seek_offset: m.seek_offset.clone(),
            default_timezone: m.default_timezone.clone(),
        }
    }

    /// Effective service region for exports/imports: explicit account value,
    /// otherwise inherit the lineup's origin region.
    fn effective_service_region(&self) -> String {
        let explicit = self.service_region.trim().to_ascii_uppercase();
        if explicit.is_empty() {
            self.region.trim().to_ascii_uppercase()
        } else {
            explicit
        }
    }

    /// Handshake configuration for the EDS auth chain (`capture` uses this when
    /// `auth_mode = "eds"`).
    fn auth_config(&self) -> super::auth::EdsAuthConfig {
        let cfg_str = |key: &str| -> String {
            self.profile_config
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let eds_url = {
            let own = self.eds_url.trim().to_string();
            if own.is_empty() {
                cfg_str("eds_url")
            } else {
                own
            }
        };
        super::auth::EdsAuthConfig {
            eds_url,
            account: self.account.trim().to_string(),
            password: self.password.clone(),
            stb_mac: self.stb_mac.trim().to_string(),
            bind_interface: self.bind_interface.trim().to_string(),
            dns_server: self.dns_server.trim().to_string(),
            headers: self.headers.clone(),
            timeout_secs: self.timeout_secs.clamp(1, 300) as u64,
            authorize_path: cfg_str("authorize_path"),
            token_path: cfg_str("token_path"),
            channel_path: cfg_str("channel_list_path"),
        }
    }

    fn validate(&self) -> Result<(), String> {
        if !matches!(self.role.as_str(), "official" | "supplement") {
            return Err("role must be official | supplement".into());
        }
        if !matches!(self.auth_mode.as_str(), "simple" | "eds") {
            return Err("auth_mode must be simple | eds".into());
        }
        if self.portal_region.is_empty()
            || self.portal_region.len() > 48
            || !self
                .portal_region
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err("portal_region 必须是合法的门户档案 id（小写字母/数字/_/-）".into());
        }
        let effective_auth_kind = if self.auth_kind.trim().is_empty() {
            // Legacy direct callers that have not gone through the async
            // profile resolver: keep the historical `hn` -> JSON mapping.
            if self.portal_region == "hn" {
                super::portal_profiles::AUTH_KIND_JSON_INVENTORY
            } else {
                super::portal_profiles::AUTH_KIND_EDS_OAUTH_DES3
            }
        } else {
            self.auth_kind.trim()
        };
        if !matches!(
            effective_auth_kind,
            super::portal_profiles::AUTH_KIND_EDS_OAUTH_DES3
                | super::portal_profiles::AUTH_KIND_JSON_INVENTORY
                | super::portal_profiles::AUTH_KIND_ZTE_IPTVEPG_DES
                | super::portal_profiles::AUTH_KIND_ZTE_SH_SMG
                | super::portal_profiles::AUTH_KIND_HWCTC_3DES
                | super::portal_profiles::AUTH_KIND_NOAUTH_JSON
                | super::portal_profiles::AUTH_KIND_PORTAL_LOGIN
                | super::portal_profiles::AUTH_KIND_EPG_ONLY
        ) {
            return Err(format!("不支持的鉴权类型：{}", effective_auth_kind));
        }
        if self.role == "supplement" && self.auth_mode != "simple" {
            return Err("supplement interface requires auth_mode = simple and an M3U URL".into());
        }
        if self.role == "supplement" {
            if !self.bind_interface.trim().is_empty() {
                return Err(
                    "补全源清单必须走外部公网拉取，不能绑定抓取网卡（bind_interface 必须为空）"
                        .into(),
                );
            }
            if !self.dns_server.trim().is_empty() {
                return Err(
                    "补全源清单必须走外部公网拉取，不能绑定门户 DNS（dns_server 必须为空）"
                        .into(),
                );
            }
            if self.line_id <= 0 {
                return Err("补全源必须绑定运营商线路（line_id）".into());
            }
        }
        if self.auth_mode == "eds" {
            // The Guangdong EDS/OAuth profile binds the session to an STB
            // account; the Hunan ZTE/Mango profile uses private-network JSON
            // endpoints without an account handshake, so those credentials are
            // optional there (kept on the row for a region switch back).
            if effective_auth_kind == super::portal_profiles::AUTH_KIND_EDS_OAUTH_DES3 {
                if self.account.trim().is_empty() {
                    return Err("IPTV 账号必填（运营商鉴权模式）".into());
                }
                if self.password.is_empty() {
                    return Err("IPTV 密码必填（运营商鉴权模式）".into());
                }
                if self.stb_mac.trim().is_empty() {
                    return Err("STB MAC 必填（运营商鉴权模式）".into());
                }
                if !is_valid_stb_mac(&self.stb_mac) {
                    return Err(
                        "STB MAC 格式无效（应为 6 组十六进制，如 50:01:6B:DC:AB:7E）".into(),
                    );
                }
            }
            if effective_auth_kind == super::portal_profiles::AUTH_KIND_ZTE_IPTVEPG_DES {
                if self.account.trim().is_empty() {
                    return Err("海南 IPTV 账号（UserID）必填".into());
                }
                if self.password.is_empty() {
                    return Err("海南 IPTV 密码（6 位）必填".into());
                }
                if self.stb_mac.trim().is_empty() {
                    return Err("海南 STB MAC 必填".into());
                }
                let auth = self.stb_authenticator.trim();
                if auth.is_empty()
                    || auth.len() < 16
                    || auth.len() > 4096
                    || auth.len() % 16 != 0
                    || !auth.chars().all(|c| c.is_ascii_hexdigit())
                {
                    return Err("海南 Authenticator 必填且须为十六进制（长度为 16 的倍数）".into());
                }
            }
            if effective_auth_kind == super::portal_profiles::AUTH_KIND_ZTE_SH_SMG {
                if self.account.trim().is_empty() {
                    return Err("上海 IPTV UID 必填（如 12345678@etv1）".into());
                }
                if self.stb_mac.trim().is_empty() || !is_valid_stb_mac(&self.stb_mac) {
                    return Err("上海 STB MAC 必填且格式无效".into());
                }
                if self.stb_sn.trim().is_empty() {
                    return Err("上海 STB SN 必填".into());
                }
                if self.stb_ip.trim().parse::<std::net::Ipv4Addr>().is_err() {
                    return Err("上海专网 IP 必填且须为合法 IPv4".into());
                }
            }
            if effective_auth_kind == super::portal_profiles::AUTH_KIND_HWCTC_3DES {
                if self.account.trim().is_empty() {
                    return Err("HWCTC IPTV 账号必填".into());
                }
                if self.stb_mac.trim().is_empty() || !is_valid_stb_mac(&self.stb_mac) {
                    return Err("HWCTC STB MAC 必填且格式无效".into());
                }
                if self.stb_sn.trim().is_empty() {
                    return Err("HWCTC STBID（机顶盒序列号）必填".into());
                }
                let key_source = self
                    .profile_config
                    .get("key_source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("password");
                if key_source == "password" && self.password.is_empty() {
                    return Err("HWCTC 密钥来自 IPTV 密码，密码必填".into());
                }
                if key_source == "fixed" {
                    let fixed = self
                        .profile_config
                        .get("fixed_key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if fixed.is_empty() {
                        return Err("HWCTC 档案 key_source=fixed 但未配置 fixed_key".into());
                    }
                }
            }
            if !self.eds_url.trim().is_empty()
                && !(self.eds_url.trim().starts_with("http://")
                    || self.eds_url.trim().starts_with("https://"))
            {
                return Err("EDS 地址必须以 http:// 或 https:// 开头".into());
            }
            if !self.bind_interface.trim().is_empty()
                && !self
                    .bind_interface
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':'))
            {
                return Err("绑定网卡名称包含非法字符".into());
            }
        } else {
            if self.url.trim().is_empty() {
                return Err("url is required".into());
            }
            if !(self.url.trim().starts_with("http://") || self.url.trim().starts_with("https://"))
            {
                return Err("url must start with http:// or https://".into());
            }
        }
        validate_catchup_template(&self.catchup_template)?;
        super::seek::validate_seek_param_name(&self.seek_name)?;
        super::seek::validate_seek_param_name(&self.seek_end_name)?;
        super::seek::validate_seek_offset_spec(&self.seek_offset)?;
        super::seek::validate_default_timezone(&self.default_timezone)?;
        if !self.dns_server.trim().is_empty() {
            super::portal_dns::parse_server(self.dns_server.trim())?;
        }
        if self.region.chars().count() > 64
            || self
                .region
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("region must be at most 64 non-whitespace characters".into());
        }
        if self.service_region.chars().count() > 64
            || self
                .service_region
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("service_region must be at most 64 non-whitespace characters".into());
        }
        if self.role == "supplement" {
            if !self.replace_sources {
                return Err("supplement interface must replace its own sources on refresh".into());
            }
        }
        if self.timeout_secs < 1 || self.timeout_secs > 300 {
            return Err("timeout_secs must be within 1..=300".into());
        }
        if !matches!(self.encoding.as_str(), "auto" | "utf-8" | "gbk") {
            return Err("encoding must be auto | utf-8 | gbk".into());
        }
        if !matches!(
            self.tvg_id_field.as_str(),
            "auto" | "name" | "channel_id" | "user_channel_id"
        ) {
            return Err("tvg_id_field must be auto | name | channel_id | user_channel_id".into());
        }
        if !matches!(self.group_rule.as_str(), "auto" | "fixed") {
            return Err("group_rule must be auto | fixed".into());
        }
        if self.group_rule == "fixed" && self.group_title.trim().is_empty() {
            return Err("group_title is required when group_rule = fixed".into());
        }
        if !(1..=240).contains(&self.fps_hd) || !(1..=240).contains(&self.fps_sd) {
            return Err("fps_hd / fps_sd must be within 1..=240".into());
        }
        if !self.label_template.trim().is_empty() && !self.label_template.contains("{quality}") {
            return Err("label_template 必须包含 {quality} 占位符".into());
        }
        Ok(())
    }
}

// ============================================================================
// Storage
// ============================================================================

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn list_interfaces(db: &sqlx::SqlitePool) -> Result<Vec<IptvInterface>, String> {
    let rows = sqlx::query("SELECT * FROM iptv_interfaces ORDER BY id ASC")
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
    rows.iter().map(IptvInterface::from_row).collect()
}

async fn get_interface(db: &sqlx::SqlitePool, id: i64) -> Result<IptvInterface, String> {
    let row = sqlx::query("SELECT * FROM iptv_interfaces WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("IPTV interface {} not found", id))?;
    IptvInterface::from_row(&row)
}

/// Resolved official interface used by the linked operator EPG provider.
pub(crate) struct OperatorPortalConfig {
    pub name: String,
    /// Resolved portal profile id (legacy `gd` / `hn` or a console profile).
    pub portal_region: String,
    /// Generic auth primitive selected by the profile.
    pub auth_kind: String,
    /// Profile endpoint/parameter config (JSON object).
    pub profile_config: Value,
    pub auth: super::auth::EdsAuthConfig,
    pub encoding: String,
    pub stb_sn: String,
    pub stb_ip: String,
    pub stb_type: String,
    pub stb_authenticator: String,
}

/// Resolve an official interface into the portal profile + client config used
/// by both portal capture and the linked operator EPG provider.
pub(crate) async fn operator_auth_config(
    db: &sqlx::SqlitePool,
    interface_id: i64,
) -> Result<OperatorPortalConfig, String> {
    let model = get_interface(db, interface_id).await?;
    if model.role != "official" {
        return Err(format!(
            "interface {} is not an official IPTV account",
            interface_id
        ));
    }
    if model.auth_mode != "eds" {
        return Err(format!(
            "interface {} auth_mode is '{}', operator EPG requires 'eds'",
            interface_id, model.auth_mode
        ));
    }
    let mut draft = Draft::from_model(&model);
    resolve_draft_portal(db, &mut draft).await?;
    Ok(OperatorPortalConfig {
        name: model.name.clone(),
        portal_region: draft.portal_region.clone(),
        auth_kind: draft.auth_kind.clone(),
        profile_config: draft.profile_config.clone(),
        auth: draft.auth_config(),
        encoding: model.encoding.clone(),
        stb_sn: draft.stb_sn.clone(),
        stb_ip: draft.stb_ip.clone(),
        stb_type: draft.stb_type.clone(),
        stb_authenticator: draft.stb_authenticator.clone(),
    })
}

/// Public wrapper around the portal channel parser for the operator EPG
/// provider (same parser as source capture, so ChannelID/ChannelName agree).
pub(crate) fn parse_portal_channels_public(body: &str) -> Vec<HashMap<String, String>> {
    parse_portal_channels(body)
}

/// Public wrapper around the portal body decoder (encoding-aware).
pub(crate) fn decode_body_public(
    bytes: &[u8],
    content_type: Option<&str>,
    forced: &str,
) -> (String, String) {
    decode_body(bytes, content_type, forced)
}

/// Serialize one interface after resolving values that follow other rows (the
/// supplementary FCC policy). Reads and write responses must use the same view.
async fn interface_api_json(db: &sqlx::SqlitePool, id: i64) -> Result<Value, String> {
    let items = list_interfaces(db).await?;
    items
        .iter()
        .find(|item| item.id == id)
        .map(|item| item.to_api_json(&items))
        .ok_or_else(|| format!("IPTV interface {} not found", id))
}

async fn insert_interface(db: &sqlx::SqlitePool, d: &Draft) -> Result<i64, String> {
    let ts = now_ms();
    let region = d.region.trim().to_ascii_uppercase();
    let service_region = d.service_region.trim().to_ascii_uppercase();
    let res = sqlx::query(
        "INSERT INTO iptv_interfaces
           (name, url, headers, encoding, timeout_secs, interval_min, enabled,
            import_domain, tvg_id_field, group_rule, group_title, logo_template,
            catchup_template, fcc_server, region, service_region, portal_region, province_code, city_code, operator, line_id, role, label_template, fps_hd, fps_sd,
            replace_sources, auth_mode, account, password, stb_mac,
            stb_sn, stb_ip, stb_type, stb_authenticator,
            eds_url, bind_interface, dns_server, seek_name, seek_end_name, seek_offset,
            default_timezone, created_at_ms, updated_at_ms,
            last_fetch_error, last_fetch_summary, last_fetch_channels)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', '', 0)",
    )
    .bind(d.name.trim())
    .bind(d.url.trim())
    .bind(&d.headers)
    .bind(&d.encoding)
    .bind(d.timeout_secs)
    .bind(d.interval_min)
    .bind(if d.enabled { 1i64 } else { 0i64 })
    .bind(&d.import_domain)
    .bind(&d.tvg_id_field)
    .bind(&d.group_rule)
    .bind(&d.group_title)
    .bind(&d.logo_template)
    .bind(&d.catchup_template)
    .bind(&d.fcc_server)
    .bind(&region)
    .bind(&service_region)
    .bind(&d.portal_region)
    .bind(d.province_code.trim().to_ascii_uppercase())
    .bind(d.city_code.trim().to_ascii_uppercase())
    .bind(d.operator.trim().to_ascii_lowercase())
    .bind(d.line_id)
    .bind(&d.role)
    .bind(&d.label_template)
    .bind(d.fps_hd)
    .bind(d.fps_sd)
    .bind(if d.replace_sources { 1i64 } else { 0i64 })
    .bind(&d.auth_mode)
    .bind(&d.account)
    .bind(&d.password)
    .bind(&d.stb_mac)
    .bind(&d.stb_sn)
    .bind(&d.stb_ip)
    .bind(&d.stb_type)
    .bind(&d.stb_authenticator)
    .bind(&d.eds_url)
    .bind(&d.bind_interface)
    .bind(&d.dns_server)
    .bind(&d.seek_name)
    .bind(&d.seek_end_name)
    .bind(&d.seek_offset)
    .bind(&d.default_timezone)
    .bind(ts)
    .bind(ts)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(res.last_insert_rowid())
}

async fn update_interface(db: &sqlx::SqlitePool, id: i64, d: &Draft) -> Result<(), String> {
    let region = d.region.trim().to_ascii_uppercase();
    let service_region = d.service_region.trim().to_ascii_uppercase();
    sqlx::query(
        "UPDATE iptv_interfaces SET
           name = ?, url = ?, headers = ?, encoding = ?, timeout_secs = ?,
           interval_min = ?, import_domain = ?, tvg_id_field = ?, group_rule = ?,
           group_title = ?, logo_template = ?, catchup_template = ?, fcc_server = ?, region = ?, service_region = ?, portal_region = ?, province_code = ?, city_code = ?, operator = ?, line_id = ?, role = ?,
           label_template = ?, fps_hd = ?, fps_sd = ?, replace_sources = ?,
           auth_mode = ?, account = ?, password = ?, stb_mac = ?,
           stb_sn = ?, stb_ip = ?, stb_type = ?, stb_authenticator = ?, eds_url = ?,
           bind_interface = ?, dns_server = ?, seek_name = ?, seek_end_name = ?,
           seek_offset = ?, default_timezone = ?, updated_at_ms = ?
         WHERE id = ?",
    )
    .bind(d.name.trim())
    .bind(d.url.trim())
    .bind(&d.headers)
    .bind(&d.encoding)
    .bind(d.timeout_secs)
    .bind(d.interval_min)
    .bind(&d.import_domain)
    .bind(&d.tvg_id_field)
    .bind(&d.group_rule)
    .bind(&d.group_title)
    .bind(&d.logo_template)
    .bind(&d.catchup_template)
    .bind(&d.fcc_server)
    .bind(&region)
    .bind(&service_region)
    .bind(&d.portal_region)
    .bind(d.province_code.trim().to_ascii_uppercase())
    .bind(d.city_code.trim().to_ascii_uppercase())
    .bind(d.operator.trim().to_ascii_lowercase())
    .bind(d.line_id)
    .bind(&d.role)
    .bind(&d.label_template)
    .bind(d.fps_hd)
    .bind(d.fps_sd)
    .bind(if d.replace_sources { 1i64 } else { 0i64 })
    .bind(&d.auth_mode)
    .bind(&d.account)
    .bind(&d.password)
    .bind(&d.stb_mac)
    .bind(&d.stb_sn)
    .bind(&d.stb_ip)
    .bind(&d.stb_type)
    .bind(&d.stb_authenticator)
    .bind(&d.eds_url)
    .bind(&d.bind_interface)
    .bind(&d.dns_server)
    .bind(&d.seek_name)
    .bind(&d.seek_end_name)
    .bind(&d.seek_offset)
    .bind(&d.default_timezone)
    .bind(now_ms())
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn update_fetch_result(
    db: &sqlx::SqlitePool,
    id: i64,
    ok: bool,
    applied: bool,
    error: &str,
    summary: &str,
    channels: i64,
) -> Result<(), String> {
    debug_assert!(!applied || ok, "an applied result must be successful");
    let now = now_ms();
    let publish = ok && applied;
    let error = truncate(error, 1000);
    let summary = truncate(summary, 4000);
    sqlx::query(
        "UPDATE iptv_interfaces SET last_fetch_at_ms = ?, last_fetch_ok = ?,
           last_fetch_error = ?, last_fetch_summary = ?, last_fetch_channels = ?,
           last_success_at_ms = CASE WHEN ? THEN ? ELSE last_success_at_ms END,
           last_success_summary = CASE WHEN ? THEN ? ELSE last_success_summary END,
           last_success_channels = CASE WHEN ? THEN ? ELSE last_success_channels END
         WHERE id = ?",
    )
    .bind(now)
    .bind(if ok { 1i64 } else { 0i64 })
    .bind(&error)
    .bind(&summary)
    .bind(channels)
    .bind(publish)
    .bind(now)
    .bind(publish)
    .bind(&summary)
    .bind(publish)
    .bind(channels)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

// ============================================================================
// Portal parsing: CTCSetConfig('Channel', 'K="v",K="v",…')
// ============================================================================

/// One portal channel entry: attribute name → value.
type ChannelAttrs = HashMap<String, String>;

/// Find where the single-quoted payload of a `CTCSetConfig(...)` call ends.
///
/// The payload itself may contain `')` (attribute values such as
/// `"http://…/index.m3u8')"`), so a plain `rfind("')")` would overshoot into the
/// next channel. Scan forward instead, skipping double-quoted spans: the payload
/// terminates at the first single quote immediately followed by `)`.
fn block_end(after: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = after.char_indices().collect();
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        match ch {
            '\\' => {
                i += 2;
                continue;
            }
            '"' => in_double = !in_double,
            '\'' if !in_double => {
                if let Some((_, next)) = chars.get(i + 1) {
                    if *next == ')' {
                        return Some(idx);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extract the raw argument of every `CTCSetConfig('Channel', …)` call.
fn portal_channel_blocks(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    let mut after_names: Vec<String> = Vec::new();
    for needle in ["'Channel'", "'FCCServer'"] {
        let mut r = rest;
        while let Some(pos) = r.find(needle) {
            r = &r[pos + needle.len()..];
            let after = r.trim_start();
            let after = after.strip_prefix(',').unwrap_or(after).trim_start();
            let Some(after) = after.strip_prefix('\'') else {
                continue;
            };
            let end = block_end(after).unwrap_or(after.len());
            after_names.push(after[..end].to_string());
            r = &after[end..];
        }
    }
    out.extend(after_names);
    let _ = rest;
    out
}

/// Parse one `K="v",K="v",…` argument into an attribute map.
///
/// Values may be quoted (quotes removed, `\"` unescaped) or bare up to the next
/// comma; unknown shapes are skipped instead of failing the whole capture.
fn parse_attrs(block: &str) -> ChannelAttrs {
    let mut map = HashMap::new();
    let chars: Vec<char> = block.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && !(chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let key_start = i;
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        if i == key_start {
            break;
        }
        let key: String = chars[key_start..i].iter().collect();
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        let mut value = String::new();
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            while i < chars.len() {
                match chars[i] {
                    '\\' if i + 1 < chars.len() => {
                        value.push(chars[i + 1]);
                        i += 2;
                    }
                    '"' => {
                        i += 1;
                        break;
                    }
                    c => {
                        value.push(c);
                        i += 1;
                    }
                }
            }
        } else {
            while i < chars.len() && chars[i] != ',' {
                value.push(chars[i]);
                i += 1;
            }
            value = value.trim().to_string();
        }
        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

/// Parse a portal page body into per-channel attribute maps (portal order kept).
fn parse_portal_channels(body: &str) -> Vec<ChannelAttrs> {
    portal_channel_blocks(body)
        .into_iter()
        .map(|b| parse_attrs(&b))
        .filter(|a| a.contains_key("ChannelName") || a.contains_key("ChannelURL"))
        .collect()
}

/// Default FCC port for Guangdong Telecom's media servers (`183.59.x.x:8027`).
/// Used only by the media-host derivation below; a portal announcement always
/// wins.
const FALLBACK_FCC_PORT: u16 = 8027;

/// Normalize a channel/interface FCC label. Empty means "FCC disabled" and is
/// accepted; anything else must be `ip:port`.
pub fn normalize_fcc_label(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if s.chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '&' | '#'))
    {
        return Err(format!("fcc_server must be ip:port (got \"{}\")", s));
    }
    let Some((ip, port)) = s.rsplit_once(':') else {
        return Err(format!("fcc_server must be ip:port (got \"{}\")", s));
    };
    let port_ok = !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
        && port.parse::<u16>().map(|p| p > 0).unwrap_or(false);
    if ip.trim().is_empty() || !port_ok {
        return Err(format!("fcc_server must be ip:port (got \"{}\")", s));
    }
    Ok(format!("{}:{}", ip.trim(), port))
}

/// `fcc` value carried by one source URL (`None` when absent or blank).
pub fn fcc_from_url(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "fcc" && !v.trim().is_empty()).then(|| v.trim().to_string())
    })
}

/// Stamp `fcc=<label>` onto a multicast URL: an existing value is replaced, a
/// missing parameter is added, and an empty label drops the parameter. Unicast
/// URLs (`rtsp://`, `http://`) are returned untouched — FCC is multicast-only.
pub fn stamp_fcc_in_url(url: &str, label: &str) -> String {
    let label = label.trim();
    if !(url.starts_with("rtp://") || url.starts_with("udp://") || url.starts_with("igmp://")) {
        return url.to_string();
    }
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (path, query) = match base.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (base, None),
    };
    let mut pairs: Vec<&str> = Vec::new();
    if let Some(q) = query {
        pairs = q
            .split('&')
            .filter(|p| !p.is_empty())
            .filter(|p| !matches!(p.split_once('='), Some((k, _)) if k == "fcc"))
            .collect();
    }
    let mut out = path.to_string();
    let keep: Vec<String> = pairs
        .iter()
        .map(|p| p.to_string())
        .chain(if label.is_empty() {
            None
        } else {
            Some(format!("fcc={}", label))
        })
        .collect();
    if !keep.is_empty() {
        out.push('?');
        out.push_str(&keep.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Look up `key=value` anywhere in a portal body (`=`/quotes/spaces tolerated)
/// and return the first non-empty value. The left boundary is enforced so
/// `FCCIP` does not match inside `ChannelFCCIP`.
fn find_portal_value(body: &str, key: &str) -> Option<String> {
    let mut from = 0usize;
    while let Some(pos) = body[from..].find(key) {
        let abs = from + pos;
        let boundary = abs == 0
            || !(body.as_bytes()[abs - 1].is_ascii_alphanumeric()
                || body.as_bytes()[abs - 1] == b'_');
        from = abs + key.len();
        if !boundary {
            continue;
        }
        let Some(rest) = body[abs + key.len()..].trim_start().strip_prefix('=') else {
            continue;
        };
        let value: String = rest
            .trim_start()
            .trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| !matches!(c, ',' | ';' | '&' | '"' | '\'' | ')' | '\n' | '\r' | ' '))
            .collect();
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// Values of `CTCSetConfig('<key>', '<value>')` calls for one config key.
fn ctc_config_values(body: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in body.split("CTCSetConfig(").skip(1) {
        let Some(close) = part.find(')') else {
            continue;
        };
        let mut args = part[..close].split(',');
        let Some(name) = args.next() else { continue };
        let name = name.trim().trim_matches(['\'', '"']).trim();
        if name != key {
            continue;
        }
        let Some(value) = args.next() else { continue };
        let value = value.trim().trim_matches(['\'', '"']).trim();
        if !value.is_empty() {
            out.push(value.to_string());
        }
    }
    out
}

/// Look for the operator FCC server announced by `CTCSetConfig('FCCServer', …)`
/// (or a bare `FCCServerIP=`/`FCCServerPort=` pair) anywhere in the body.
///
/// Guangdong-class portals publish the pair as STB inventory attributes
/// (`ChannelFCCIP`/`ChannelFCCPort`) or portal-wide (`FCCServerIP`/
/// `FCCServerPort`, sometimes as one `FCCServer` value). Quoted and unquoted
/// spellings are both accepted.
fn parse_portal_fcc_server(body: &str) -> Option<String> {
    let pairs: [(&str, &str); 3] = [
        ("FCCServerIP", "FCCServerPort"),
        ("ChannelFCCIP", "ChannelFCCPort"),
        ("FCCIP", "FCCPort"),
    ];
    for (ip_key, port_key) in pairs {
        if let (Some(ip), Some(port)) = (
            find_portal_value(body, ip_key),
            find_portal_value(body, port_key),
        ) {
            if let Ok(fcc) = normalize_fcc_label(&format!("{}:{}", ip, port)) {
                if !fcc.is_empty() {
                    return Some(fcc);
                }
            }
        }
    }
    for value in ctc_config_values(body, "FCCServer") {
        if value.contains('=') {
            continue; // `FCCServerIP=…` is covered by the key scan above.
        }
        if let Ok(fcc) = normalize_fcc_label(&value) {
            if !fcc.is_empty() {
                return Some(fcc);
            }
        }
    }
    None
}

/// Host part of one `scheme://host[:port]/path` URL.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?.trim();
    if host.is_empty() {
        return None;
    }
    Some(match host.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    })
}

/// Derive an FCC server when the portal announces none: every Guangdong
/// Telecom `ChannelURL` points at the same media server (`rtsp://183.59.168.166/
/// PLTV/…`) and the FCC service listens on that host at [`FALLBACK_FCC_PORT`].
/// The dialect is a fallback only — an announcement always wins, and the
/// operator/console can override the stored value.
fn derive_fcc_from_media_host(channels: &[ChannelAttrs]) -> Option<String> {
    for attrs in channels {
        let urls = attrs.get("ChannelURL").map(|s| s.as_str()).unwrap_or("");
        for url in urls.split('|') {
            let url = url.trim();
            if !url.starts_with("rtsp://") {
                continue;
            }
            if let Some(host) = url_host(url) {
                if !host.is_empty() {
                    return Some(format!("{}:{}", host, FALLBACK_FCC_PORT));
                }
            }
        }
    }
    None
}

// ============================================================================
// HTTP fetch + charset decode
// ============================================================================

fn build_client(d: &Draft) -> Result<reqwest::Client, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    for line in d.headers.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!(
                "invalid header line (expected `Name: value`): {}",
                line
            ));
        };
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|e| format!("invalid header name `{}`: {}", name.trim(), e))?;
        let value = reqwest::header::HeaderValue::from_str(value.trim())
            .map_err(|e| format!("invalid header value for `{}`: {}", name, e))?;
        headers.insert(name, value);
    }
    // Operator portals (eds) stay proxy-free and bind the private operator
    // NIC; supplement playlists are external sources and must always leave via
    // the public/default route, never a private portal NIC or portal DNS.
    let supplement = d.role.trim().eq_ignore_ascii_case("supplement");
    let operator = d.auth_mode.trim().eq_ignore_ascii_case("eds");
    let policy = super::fetch_http::FetchPolicy {
        timeout: Duration::from_secs(d.timeout_secs.clamp(1, 300) as u64),
        connect_timeout: super::fetch_http::env_connect_timeout(),
        retries: super::fetch_http::env_retries().unwrap_or(2),
        retry_backoff: super::fetch_http::env_retry_backoff().unwrap_or(Duration::from_millis(500)),
        proxy: if operator {
            super::fetch_http::ProxyMode::Direct
        } else {
            super::fetch_http::env_proxy_mode()
        },
        fallback_direct: !operator,
        tls: super::fetch_http::env_tls_policy(),
        bind_interface: if supplement {
            None
        } else {
            Some(d.bind_interface.trim().to_string()).filter(|s| !s.is_empty())
        },
        dns_server: if supplement {
            None
        } else {
            Some(d.dns_server.trim().to_string()).filter(|s| !s.is_empty())
        },
        redirect: Some(super::fetch_http::RedirectMode::Limited(5)),
        user_agent: Some(format!(
            "OmniIPTV/{} (IPTV interface capture)",
            env!("CARGO_PKG_VERSION")
        )),
        headers,
    };
    super::fetch_http::build_client(&policy)
}

/// Decode the portal body honouring (in order): forced encoding, the
/// `Content-Type` charset, a `<meta charset>`/`charset=` declaration in the
/// first 2 KiB, then UTF-8 validity with a GBK fallback.
fn decode_body(bytes: &[u8], content_type: Option<&str>, forced: &str) -> (String, String) {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut charset = String::new();
    if forced == "utf-8" {
        charset = "utf-8".into();
    } else if forced == "gbk" {
        charset = "gbk".into();
    }
    if charset.is_empty() {
        if let Some(ct) = content_type {
            for part in ct.split(';') {
                let part = part.trim();
                if let Some(v) = part
                    .strip_prefix("charset=")
                    .or_else(|| part.strip_prefix("Charset="))
                {
                    charset = v.trim_matches('"').trim().to_ascii_lowercase();
                    break;
                }
            }
        }
    }
    if charset.is_empty() {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
        if let Some(pos) = head.find("charset=") {
            let rest = &head[pos + 8..];
            let v: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !v.is_empty() {
                charset = v;
            }
        }
    }
    let gbk_like = |c: &str| matches!(c, "gbk" | "gb2312" | "gb18030" | "gb-2312" | "x-gbk");
    if charset.is_empty() {
        if std::str::from_utf8(bytes).is_ok() {
            charset = "utf-8".into();
        } else {
            charset = "gbk".into();
        }
    }
    if gbk_like(&charset) {
        let (text, _, _) = encoding_rs::GBK.decode(bytes);
        (text.into_owned(), "gbk".into())
    } else {
        let (text, _, had_errors) = encoding_rs::UTF_8.decode(bytes);
        if had_errors {
            // Declared UTF-8 but the bytes are not: fall back to GBK rather than
            // emitting replacement characters into channel names.
            let (text, _, _) = encoding_rs::GBK.decode(bytes);
            (text.into_owned(), "gbk".into())
        } else {
            (text.into_owned(), "utf-8".into())
        }
    }
}

/// Fetch a portal page and decode it. Returns `(text, codec, final_url)`.
async fn fetch_portal(d: &Draft) -> Result<(String, String, String), String> {
    let client = build_client(d)?;
    let resp = client
        .get(d.url.trim())
        .send()
        .await
        .map_err(|e| format!("request failed: {}", super::auth::describe_http_error(&e)))?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let final_url = resp.url().to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read body failed: {}", e))?;
    if !status.is_success() {
        return Err(format!(
            "portal returned HTTP {} ({} bytes)",
            status.as_u16(),
            bytes.len()
        ));
    }
    if bytes.is_empty() {
        return Err("portal returned an empty body".into());
    }
    let (text, codec) = decode_body(&bytes, content_type.as_deref(), &d.encoding);
    Ok((text, codec, final_url))
}

// ============================================================================
// M3U generation
// ============================================================================

/// Whether a channel name belongs to the operator's paid/value-added lineup.
/// Names are compared case-insensitively; every entry is a full distinctive
/// word so ordinary local stations never get caught by a one-character match.
fn is_paid_channel(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const PAID: &[&str] = &[
        // IPTV interactive / value-added channels.
        "爱大剧",
        "爱电影",
        "爱体育",
        "爱综艺",
        "爱动漫",
        "谍战剧场",
        "相声小品",
        "魅力时尚",
        "经典电影",
        "热播剧场",
        "野外",
        "iptv法治",
        "收视指南",
        "百视通",
        "pptv-",
        "精选频道",
        "九频同播",
        // Paid digital channels, including the CCTV.com subscription lineup.
        "cetv",
        "早期教育",
        "山东教育",
        "财富天下",
        "中国天气",
        "快乐垂钓",
        "金鹰纪实",
        "环球奇观",
        "书画频道",
        "求索纪录",
        "国学",
        "汽摩",
        "天元围棋",
        "睛彩",
        "中学生",
        "发现之旅",
        "兵器科技",
        "电视指南",
        "风云足球",
        "风云剧场",
        "风云音乐",
        "央视台球",
        "央视精品",
        "高尔夫网球",
        "第一剧场",
        "怀旧剧场",
        "卫生健康",
        "女性时尚",
        "世界地理",
        "老故事",
    ];
    PAID.iter().any(|keyword| lower.contains(keyword))
}

/// Heuristic group used when `group_rule = "auto"`. The nine canonical groups
/// (ordered for export): 央视, 卫视, 4K频道, 央视网台, 付费频道, 少儿频道,
/// 教育频道, 体育频道, 地方台. Regional buckets (广州频道/深圳频道/地方频道)
/// are intentionally gone — every local station lands in 地方台.
///
/// Precedence: 4K → 央视主频道(CCTV/CGTN，含 CCTV-5/5+ 与 CCTV-14) → 少儿 →
/// 教育 → 体育 → 央视网台 → 付费 → 卫视 → 地方台。CCTV 之外的少儿频道才归
/// 少儿频道；付费央视网台频道（央视台球/精品/风云…）中体育类归体育频道，
/// 其余归央视网台。
pub fn auto_group(name: &str) -> String {
    let n = name.trim();
    let lower = n.to_ascii_lowercase();
    if lower.contains("4k") || n.contains("超高清") || n.contains("2160") {
        return "4K频道".into();
    }
    // CCTV main family (CCTV-5/5+ and CCTV-14少儿 included) always stays in
    // 央视; only non-CCTV kids channels belong to 少儿频道.
    if lower.starts_with("cctv") || lower.starts_with("cgtn") || lower.contains("cgtn") {
        return "央视".into();
    }
    const KIDS: [&str; 8] = [
        "少儿", "卡通", "动漫", "儿童", "亲子", "动画", "青少", "炫动",
    ];
    if KIDS.iter().any(|k| n.contains(k)) {
        return "少儿频道".into();
    }
    const EDU: [&str; 7] = [
        "教育",
        "cetv",
        "中教",
        "中学生",
        "早期教育",
        "公开课",
        "学堂",
    ];
    if EDU.iter().any(|k| lower.contains(k)) {
        return "教育频道".into();
    }
    const SPORTS: [&str; 11] = [
        "体育",
        "足球",
        "篮球",
        "网球",
        "台球",
        "高尔夫",
        "汽摩",
        "搏击",
        "武术",
        "赛事",
        "竞技",
    ];
    if SPORTS.iter().any(|k| lower.contains(k)) {
        return "体育频道".into();
    }
    // CCTV-network pay channels (IPTV-央视网台 lineup + 央视 brand).
    // Red-telecom value-added channels (快乐垂钓/求索纪录/天元围棋/国学) are
    // paid channels, not 央视网台.
    const CCTV_PAY: [&str; 13] = [
        "央视",
        "风云",
        "第一剧场",
        "怀旧剧场",
        "世界地理",
        "老故事",
        "兵器科技",
        "卫生健康",
        "女性时尚",
        "电视指南",
        "发现之旅",
        "书画",
        "中国天气",
    ];
    if CCTV_PAY.iter().any(|k| n.contains(k)) {
        return "央视网台".into();
    }
    const CCTV_PAY_MORE: [&str; 2] = ["财富天下", "环球奇观"];
    if CCTV_PAY_MORE.iter().any(|k| n.contains(k)) {
        return "央视网台".into();
    }
    // Digital pay channels such as 睛彩 / IPTV interactive / 爱系列 / PPTV.
    if is_paid_channel(n) {
        return "付费频道".into();
    }
    // Satellite stations stay in 卫视 even when their city is 广州/深圳.
    if n.contains("卫视") {
        return "卫视".into();
    }
    "地方台".into()
}

/// Quality class of one portal channel. The console inventory only carries
/// `IsHDChannel` (no resolution / frame rate), so a 4K marker in the name wins,
/// then HD, then SD; frame rates come from the interface config (Guangdong
/// Telecom: 1080i and 4K are 50 fps, SD is 25 fps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quality {
    Uhd,
    Hd,
    Sd,
}

fn portal_quality(attrs: &ChannelAttrs) -> Quality {
    let name = attrs.get("ChannelName").map(|s| s.as_str()).unwrap_or("");
    let lower = name.to_ascii_lowercase();
    let uhd_marked = attrs
        .get("IsUHDChannel")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    if uhd_marked || lower.contains("4k") || name.contains("超高清") || name.contains("2160") {
        Quality::Uhd
    } else if attrs
        .get("IsHDChannel")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
        // Operators are inconsistent with `IsHDChannel` (the Guangdong portal
        // reports 0 for channels whose names clearly say 高清), so the name is
        // a fallback signal rather than a tiebreaker.
        || lower.contains("hd")
        || name.contains("高清")
        || name.contains("超清")
        || name.contains("1080")
    {
        Quality::Hd
    } else {
        Quality::Sd
    }
}

fn quality_label(q: Quality) -> &'static str {
    match q {
        Quality::Uhd => "UHD",
        Quality::Hd => "HD",
        Quality::Sd => "SD",
    }
}

fn quality_zh(q: Quality) -> &'static str {
    match q {
        Quality::Uhd => "超高清",
        Quality::Hd => "高清",
        Quality::Sd => "标清",
    }
}

/// Render the per-source quality tag (e.g. `组播-UHD`). Placeholders:
/// `{mode}` 组播/单播, `{quality}` UHD/HD/SD, `{qname}` 超高清/高清/标清,
/// `{fps}` the configured frame rate for that quality class.
///
/// An empty template — and the pre-2026-12-27 default `{mode}-{quality}-{fps}fps`
/// — render the current default, so an interface stored before the frame rate
/// was dropped keeps working without a data migration. Any other template is
/// honoured verbatim.
fn render_quality_tag(draft: &Draft, unicast: bool, quality: Quality) -> String {
    let stored = draft.label_template.trim();
    let tpl = if stored.is_empty() || stored == LEGACY_LABEL_TEMPLATE {
        DEFAULT_LABEL_TEMPLATE
    } else {
        stored
    };
    let fps = if quality == Quality::Sd {
        draft.fps_sd
    } else {
        draft.fps_hd
    };
    let operator_label = match draft.operator.trim().to_ascii_lowercase().as_str() {
        "telecom" => "电信",
        "unicast" => "联通",
        "mobile" => "移动",
        "cable" => "广电",
        "other" => "其他",
        _ => "",
    };
    let rendered = tpl
        .replace("{operator}", operator_label)
        .replace("{mode}", if unicast { "单播" } else { "组播" })
        .replace("{quality}", quality_label(quality))
        .replace("{qname}", quality_zh(quality))
        .replace("{fps}", &fps.to_string());
    // Empty placeholders (e.g. no operator on legacy/manual sources) must not
    // leave dangling separators such as "-组播-HD" or "组播--HD".
    let cleaned = rendered
        .split('-')
        .filter(|seg| !seg.trim().is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if cleaned.is_empty() {
        DEFAULT_LABEL_TEMPLATE
            .replace("{mode}", if unicast { "单播" } else { "组播" })
            .replace("{quality}", quality_label(quality))
    } else {
        cleaned
    }
}

/// Normalise one portal URL for the engine export path:
/// `igmp://ip:port` → `rtp://ip:port`, and append the operator FCC server when
/// the interface configures one (the engine keeps that query parameter when it
/// rewrites `rtp://` to `/rtp/…`, which is what enables FCC fast start).
///
/// Per-line egress NICs are **not** embedded here any more: the source's
/// `line_id` / `interface_id` metadata is persisted alongside it and the
/// playback catalog resolves the multicast/FCC NIC from `line_bindings`.
/// Legacy URLs that already carry `iface@` / `fcc_iface=` are still accepted
/// (the explicit prefix wins over metadata).
fn normalize_source_url(raw: &str, fcc_server: &str) -> String {
    let mut url = raw.trim().to_string();
    if url.to_ascii_lowercase().starts_with("igmp://") {
        url = format!("rtp://{}", &url[7..]);
    }
    if !url.to_ascii_lowercase().starts_with("rtp://") {
        return url;
    }
    if !fcc_server.trim().is_empty() && !url.contains("fcc=") {
        if url.contains('?') {
            url.push('&');
        } else {
            url.push('?');
        }
        url.push_str(&format!("fcc={}", fcc_server.trim()));
    }
    url
}

/// Placeholders a sample catch-up window is rendered with in previews (P1-3).
const SAMPLE_WINDOW_FROM: &str = "20261223080000";
const SAMPLE_WINDOW_TO: &str = "20261224080000";

/// Validate an interface catch-up template before it is saved (P1-3).
///
/// Accepted syntax:
/// - our placeholders: `{url}` (live URL), `{b}` / `{e}` (begin / end time);
/// - operator placeholders already written by the portal: `${(b)…}` /
///   `${(e)…}`, which must appear as a pair and are passed to the player
///   untouched;
/// - the rendered template must be an absolute `http://` / `https://` /
///   `rtsp://` URL or a parameter segment (`?key=…` / `&key=…` / bare
///   `key=…`).
///
/// Empty = feature off (valid). Rejecting bad syntax here turns a typo that
/// would only surface as "回看点了不播" at the player into one save error.
fn validate_catchup_template(tpl: &str) -> Result<(), String> {
    let t = tpl.trim();
    if t.is_empty() {
        return Ok(());
    }
    if t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("回看模板不能包含空白或控制字符".into());
    }
    // `${(b)…}` / `${(e)…}` spans plus our `{url}` / `{b}` / `{e}`.
    let mut begin_spans = 0usize;
    let mut end_spans = 0usize;
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let Some(rel_end) = t[i + 2..].find('}') else {
                return Err("回看模板里的 ${ 占位符没有闭合".into());
            };
            let body = &t[i + 2..i + 2 + rel_end];
            let has_b = body.contains("(b)");
            let has_e = body.contains("(e)");
            if has_b == has_e {
                return Err(format!(
                    "回看模板占位符 ${{{body}}} 无法识别（只支持 ${{(b)…}} / ${{(e)…}}）"
                ));
            }
            if has_b {
                begin_spans += 1;
            } else {
                end_spans += 1;
            }
            i += 2 + rel_end + 1;
            continue;
        }
        if bytes[i] == b'{' {
            let Some(rel_end) = t[i + 1..].find('}') else {
                return Err("回看模板里的 { 占位符没有闭合".into());
            };
            let name = &t[i + 1..i + 1 + rel_end];
            if !matches!(name, "url" | "b" | "e") {
                return Err(format!(
                    "回看模板占位符 {{{name}}} 不支持（只支持 {{url}} / {{b}} / {{e}}）"
                ));
            }
            i += 1 + rel_end + 1;
            continue;
        }
        if bytes[i] == b'}' {
            return Err("回看模板里有未配对的 }".into());
        }
        i += 1;
    }
    if (begin_spans == 0) != (end_spans == 0) {
        return Err("回看模板的 ${(b)…} 与 ${(e)…} 必须成对出现".into());
    }
    // Rendered shape, with a sample live URL / timestamp placeholders.
    let rendered = t
        .replace("{url}", "http://10.0.0.5:8080/live.smil")
        .replace("{b}", "${(b)yyyyMMddHHmmss}")
        .replace("{e}", "${(e)yyyyMMddHHmmss}");
    let lower = rendered.to_ascii_lowercase();
    let is_absolute = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("rtsp://");
    if is_absolute {
        let after_scheme = &rendered[rendered.find("://").map(|p| p + 3).unwrap_or(0)..];
        let auth_end = after_scheme
            .find(|c| c == '/' || c == '?')
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..auth_end];
        if authority.is_empty() || authority.contains('&') || authority.contains('=') {
            return Err("回看模板渲染后不是有效的绝对 URL（主机名缺失或参数拼接错误）".into());
        }
        if let Some(amp) = after_scheme.find('&') {
            let query_before = after_scheme.find('?').map(|q| q < amp).unwrap_or(false);
            if !query_before {
                return Err(
                    "回看模板里 {url} 后面接参数请用 ? 开头（如 {url}?playseek={b}-{e}），当前渲染出 “&…” 会拼坏直播地址"
                        .into(),
                );
            }
        }
        return Ok(());
    }
    if rendered.starts_with('?')
        || rendered.starts_with('&')
        || (rendered.contains('=') && !rendered.contains("://"))
    {
        return Ok(());
    }
    Err("回看模板渲染后必须是绝对 URL（http/https/rtsp）或以 ? / & 开头的参数段".into())
}

/// Fill the player-side `${(b)…}` / `${(e)…}` placeholders with a sample
/// window so a preview shows concrete values (P1-3).
fn fill_sample_window(tpl: &str) -> String {
    fn fill(s: &str, marker: &str, value: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(pos) = rest.find(marker) {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + marker.len()..];
            match after.find('}') {
                Some(end) => {
                    out.push_str(value);
                    rest = &after[end + 1..];
                }
                None => {
                    out.push_str(&rest[pos..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        out
    }
    let s = fill(tpl, "${(b)", SAMPLE_WINDOW_FROM);
    let s = fill(&s, "${(e)", SAMPLE_WINDOW_TO);
    // Single-brace forms should already be expanded by then; handle leftovers.
    s.replace("{b}", SAMPLE_WINDOW_FROM)
        .replace("{e}", SAMPLE_WINDOW_TO)
}

/// Is this query parameter name likely to carry a credential?
pub(crate) fn is_sensitive_query_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    SENSITIVE_QUERY_NEEDLES
        .iter()
        .any(|n| k == *n || k.contains(n))
}

/// Mask credentials in a URL / template before it is returned by a preview
/// (P1-3 red line: the preview endpoint must not become a credential leak).
///
/// Masks the whole value of sensitive query parameters (`accountinfo=***`) and
/// any `user:pass@` userinfo. Everything else is kept so the operator template
/// stays readable.
fn mask_url(raw: &str) -> String {
    let (base, query) = match raw.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (raw, None),
    };
    let base = match base.find("://") {
        Some(pos) => {
            let (scheme, rest) = base.split_at(pos + 3);
            match rest.find('@') {
                Some(at) if !rest[..at].contains('/') => {
                    format!("{}***@{}", scheme, &rest[at + 1..])
                }
                _ => base.to_string(),
            }
        }
        None => base.to_string(),
    };
    let Some(q) = query else {
        return base;
    };
    let masked: Vec<String> = q
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) if !v.is_empty() && is_sensitive_query_key(k) => format!("{}=***", k),
            _ => pair.to_string(),
        })
        .collect();
    format!("{}?{}", base, masked.join("&"))
}

/// Sensitive query / parameter key fragments masked in previews (P1-3).
const SENSITIVE_QUERY_NEEDLES: [&str; 14] = [
    "accountinfo",
    "token",
    "password",
    "passwd",
    "pwd",
    "secret",
    "sign",
    "auth",
    "session",
    "key",
    "userid",
    "username",
    "account",
    "credential",
];

/// Mask credentials inside arbitrary text (an M3U body, a row string): any
/// `key=value` pair whose key looks sensitive gets `***` as its value, and
/// `scheme://user:pass@host` userinfo is masked as `scheme://***@host`.
///
/// The capture preview returns operator playlists verbatim, and those URLs
/// carry the operator session token (`accountinfo=…`, `token=…`). Without this
/// pass the preview endpoint (and the console's "raw M3U" view built from it)
/// would hand out live credentials (P1-3 red line).
fn mask_credentials_in_text(text: &str) -> String {
    let is_key_char =
        |b: u8| (b as char).is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    let is_value_end = |b: u8| {
        matches!(
            b,
            b'&' | b';'
                | b'"'
                | b'\''
                | b'<'
                | b'>'
                | b' '
                | b'\t'
                | b'\r'
                | b'\n'
                | b')'
                | b'}'
                | b']'
                | b'#'
        )
    };
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut last = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            let mut ks = i;
            while ks > 0 && is_key_char(bytes[ks - 1]) {
                ks -= 1;
            }
            if ks < i {
                let key = text[ks..i].to_ascii_lowercase();
                let sensitive = SENSITIVE_QUERY_NEEDLES
                    .iter()
                    .any(|n| key == *n || key.contains(n));
                let boundary = ks == 0 || !is_key_char(bytes[ks - 1]);
                let mut ve = i + 1;
                while ve < bytes.len() && !is_value_end(bytes[ve]) {
                    ve += 1;
                }
                if sensitive && boundary && ve > i + 1 {
                    out.push_str(&text[last..=i]);
                    out.push_str("***");
                    last = ve;
                    i = ve;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    MaskUserinfo::apply(&out)
}

/// Small namespace so the userinfo pass stays separate/testable.
struct MaskUserinfo;

impl MaskUserinfo {
    fn apply(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(pos) = rest.find("://") {
            out.push_str(&rest[..pos + 3]);
            let after = &rest[pos + 3..];
            let stop = after
                .find(|c: char| {
                    c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\''
                })
                .unwrap_or(after.len());
            let auth = &after[..stop];
            match auth.rfind('@') {
                Some(at) => {
                    out.push_str("***@");
                    out.push_str(&auth[at + 1..]);
                }
                None => out.push_str(auth),
            }
            rest = &after[stop..];
        }
        out.push_str(rest);
        out
    }
}

/// Recursively mask credentials in one captured preview row value.
fn mask_json_value(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let masked = if s.contains("://") {
                if s.trim_start().starts_with('?') || s.trim_start().starts_with('&') {
                    mask_credentials_in_text(s)
                } else {
                    mask_url(s)
                }
            } else {
                mask_credentials_in_text(s)
            };
            Value::String(masked)
        }
        Value::Array(a) => Value::Array(a.iter().map(mask_json_value).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), mask_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// First 200 captured rows with credentials masked — what preview/fetch APIs return.
fn mask_preview_rows(rows: &[Value]) -> Vec<Value> {
    rows.iter().take(200).map(mask_json_value).collect()
}

/// Preview of what a catch-up template produces for players and upstream
/// (P1-3): the operator template, the engine-mapped export URL and the
/// upstream request, all with a sample window and **masked credentials**.
///
/// Built from the first captured row that carries a `catchup_source` (the same
/// value `catchup_source_for` would store on its sources). `null` when the
/// capture produced no catch-up template.
fn catchup_preview(rows: &[Value]) -> Value {
    let Some(row) = rows.iter().find(|r| {
        r.get("catchup_source")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }) else {
        return Value::Null;
    };
    let tpl = row
        .get("catchup_source")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let parameter_only = crate::playlist_export::is_parameter_only(tpl);
    let engine_mapped = crate::playlist_export::engine_catchup_url(tpl, "http://<engine>");
    json!({
        "channel": row.get("name").cloned().unwrap_or(Value::Null),
        "days": row.get("catchup_days").and_then(|v| v.as_u64()),
        "parameter_only": parameter_only,
        "mode": if parameter_only {
            "append（单播条目）；组播/https 条目导出为绝对模板"
        } else {
            "default"
        },
        "template": mask_url(tpl),
        "exported": mask_url(&fill_sample_window(&engine_mapped)),
        "upstream": mask_url(&fill_sample_window(tpl)),
        "sample_window": {"from": SAMPLE_WINDOW_FROM, "to": SAMPLE_WINDOW_TO},
        "note": "示例时间窗仅用于展示；<engine> 为播放器访问引擎的实际地址；敏感参数已脱敏。",
    })
}

/// Catch-up rewrite profile of one IPTV interface (P1-2).
///
/// `None` = no such interface (deleted/stale owner) or lookup failed → callers
/// fall back to the global `[timeshift]` settings. Empty columns mean "inherit"
/// and come back as `None` fields (see `seek::SeekProfile::overlay`).
pub(crate) async fn seek_profile_for_interface(
    db: &sqlx::SqlitePool,
    id: i64,
) -> Option<super::seek::SeekProfile> {
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT seek_name, seek_end_name, seek_offset, default_timezone
           FROM iptv_interfaces WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()?;
    let col = |name: &str| row.try_get::<String, _>(name).unwrap_or_default();
    Some(super::seek::SeekProfile::from_parts(
        &col("seek_name"),
        &col("seek_end_name"),
        &col("seek_offset"),
        &col("default_timezone"),
    ))
}

/// Explicit catch-up capability declaration of one portal channel (P1-4):
/// `(supported, portal_window_days)`. `supported` is `Some(false)` only when
/// the portal states `TimeShift="0"`; it becomes `Some(true)` when TimeShift
/// is on, a window length is given, or a TimeShiftURL exists; `None` (portal
/// silent) keeps the legacy template/fallback rule. `portal_window_days` is
/// the operator's own `TimeShiftLength/86400` (before the 7-day export floor).
fn catchup_declaration(attrs: &ChannelAttrs) -> (Option<bool>, Option<u32>) {
    let timeshift = attrs.get("TimeShift").map(|v| v.trim());
    let portal_days = attrs
        .get("TimeShiftLength")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|secs| secs / 86400)
        .filter(|d| *d > 0)
        .map(|d| d as u32);
    let has_url = attrs
        .get("TimeShiftURL")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let supported = if timeshift == Some("1") || portal_days.is_some() || has_url {
        Some(true)
    } else if timeshift == Some("0") {
        Some(false)
    } else {
        None
    };
    (supported, portal_days)
}

/// Build the catch-up template for a channel (only meaningful on unicast).
fn catchup_source_for(
    attrs: &ChannelAttrs,
    draft: &Draft,
    live_url: &str,
) -> Option<(String, i64)> {
    let timeshift = attrs
        .get("TimeShift")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let portal_days = attrs
        .get("TimeShiftLength")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|secs| secs / 86400)
        .filter(|d| *d > 0)
        .or_else(|| {
            if timeshift {
                Some(DEFAULT_CATCHUP_DAYS)
            } else {
                None
            }
        })?;
    // The list must offer a full week of catch-up: keep the operator's window
    // when it is longer, never let its usual 3 days shorten ours.
    let days = portal_days.max(DEFAULT_CATCHUP_DAYS);
    let template = if !draft.catchup_template.trim().is_empty() {
        draft
            .catchup_template
            .replace("{url}", live_url)
            .replace("{b}", "${(b)yyyyMMddHHmmss}")
            .replace("{e}", "${(e)yyyyMMddHHmmss}")
    } else if let Some(ts) = attrs
        .get("TimeShiftURL")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        ts.to_string()
    } else {
        return None;
    };
    // The engine's `[timeshift]` router appends `?playseek=` / `&playseek=` for
    // parameter-only templates; a full-URL template needs the placeholder to be
    // present, so add it when the operator did not supply one.
    let out = if template.contains("playseek=") || template.contains("${") {
        template
    } else {
        let sep = if template.contains('?') { '&' } else { '?' };
        format!("{}{}playseek={}", template, sep, SEEK_TEMPLATE)
    };
    Some((out, days))
}

/// Canonicalize a portal channel name for stable identity matching.
///
/// The operator portal spells channels like `CCTV -1综合高清`, while an imported
/// list may call the same channel `CCTV-1综合`. Stripping the quality suffix and
/// normalizing the `CCTV` prefix gives both spellings one identity key, so a
/// capture merges into the existing channel instead of duplicating it.
fn normalize_channel_name(raw: &str) -> String {
    // The operator portal sometimes uses a full-width plus (`CCTV-5＋…`);
    // fold it to ASCII `+` before identity parsing so CCTV-5+ never collapses
    // into CCTV-5.
    let mut name = raw.trim().replace('＋', "+");
    // `CCTV -1…` / `cctv 1…` -> `CCTV-1…` (keep the rest untouched).
    if let Some(prefix) = name.get(..4) {
        if prefix.eq_ignore_ascii_case("cctv") {
            let rest = name[4..].trim_start_matches(|c: char| c == '-' || c == ' ' || c == '\t');
            name = format!("CCTV-{}", rest);
        }
    }
    // Drop quality suffixes twice: `…超高清` -> `…` and `…高清测试` -> `…`.
    for _ in 0..2 {
        let mut hit = false;
        for sfx in [
            "超高清",
            "超清",
            "高清测试",
            "高清",
            "标清",
            "HD",
            "hd",
            "SD",
            "sd",
        ] {
            if let Some(stripped) = name.strip_suffix(sfx) {
                let stripped = stripped.trim_end().to_string();
                if !stripped.is_empty() {
                    name = stripped;
                    hit = true;
                    break;
                }
            }
        }
        if !hit {
            break;
        }
    }
    name.trim().to_string()
}

/// Canonical human-readable display name shared by official captures and
/// supplementary lists.  Identity matching keeps its conservative aliases;
/// this only cleans the label an operator or player sees:
///
/// * folds full-width `＋` and lower-case `4k` to `4K`;
/// * drops quality / frame-rate / colour-gamut / test noise that the portal
///   appends (`广东4K超高清 窄色域 30`, `CCTV-5+体育高清-测试`,
///   `深圳卫视 25p 4K`, `CCTV-1高清4M`, `CCTV-1-1M开机`);
/// * keeps real descriptors (`CCTV-1综合`, `CCTV-5+体育`, `CCTV-14少儿`);
/// * removes a redundant or noise trailing parenthetical.
pub(crate) fn normalize_display_name(raw: &str) -> String {
    let original = raw.trim().replace('＋', "+");
    if original.is_empty() {
        return original;
    }
    let mut s = original.clone();
    // Drop a trailing parenthetical that is pure noise or repeats the prefix
    // (`广东卫视时移专用(广东卫视)`, `CCTV-1高清(CCTV -1综合高清)`), while
    // keeping meaningful suffixes such as `广东体育（深圳）`.
    if let Some((outer, inner)) = split_trailing_paren(&s) {
        let outer_c: String = outer.chars().filter(|c| !c.is_whitespace()).collect();
        let inner_c: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
        if contains_display_noise(inner) || (!inner_c.is_empty() && outer_c.starts_with(&inner_c)) {
            s = outer.trim().to_string();
        }
    }
    // Normalize the CCTV prefix so `CCTV -1` / `cctv 1` share one spelling.
    if s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cctv")) {
        let rest = s[4..].trim_start();
        let rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
        if !rest.is_empty() {
            s = format!("CCTV-{}", rest);
        }
    }
    let mut tokens: Vec<String> = Vec::new();
    for tok in s.split_whitespace() {
        if !is_pure_4k(tok) && is_noise_only_token(tok) {
            continue;
        }
        let cleaned = strip_display_noise_suffixes(tok.to_string());
        if cleaned.is_empty() || (!is_pure_4k(&cleaned) && is_noise_only_token(&cleaned)) {
            continue;
        }
        if tokens.last().is_some_and(|prev| ends_with_4k(prev)) && is_pure_4k(&cleaned) {
            continue;
        }
        tokens.push(cleaned);
    }
    let mut out = tokens.join(" ").replace("4k", "4K");
    if !out.to_ascii_uppercase().starts_with("CCTV") {
        // `深圳卫视 4K` -> `深圳卫视4K`; keep `CCTV-16 4K` spaced.
        out = out.replace(" 4K", "4K").replace("4K ", "4K");
    }
    if out.to_ascii_uppercase().starts_with("CCTV-") {
        if let Some(stripped) = out.strip_suffix("频道") {
            if stripped.chars().count() > 7 {
                out = stripped.to_string();
            }
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        original
    } else {
        out
    }
}

fn split_trailing_paren(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_end();
    let (close, open) = if trimmed.ends_with(')') {
        (')', '(')
    } else if trimmed.ends_with('）') {
        ('）', '（')
    } else {
        return None;
    };
    let trimmed = &trimmed[..trimmed.len() - close.len_utf8()];
    let idx = trimmed.rfind(open)?;
    Some((&trimmed[..idx], &trimmed[idx + open.len_utf8()..]))
}

fn contains_display_noise(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [
        "超高清",
        "超清",
        "高清",
        "标清",
        "测试",
        "窄色域",
        "宽色域",
        "avs",
        "hdr",
        "25p",
        "30p",
        "50p",
        "60p",
        "2160",
        "4k",
        "4m",
        "1m",
        "开机",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn is_pure_4k(tok: &str) -> bool {
    tok.trim().eq_ignore_ascii_case("4k")
}

fn ends_with_4k(tok: &str) -> bool {
    tok.trim().to_ascii_lowercase().ends_with("4k")
}

fn is_noise_only_token(tok: &str) -> bool {
    let lower = tok.trim().to_ascii_lowercase();
    let mut rest = lower.clone();
    for n in [
        "超高清",
        "超清",
        "高清",
        "标清",
        "测试",
        "窄色域",
        "宽色域",
        "avs2+",
        "avs2",
        "avs+",
        "avs",
        "hdr10",
        "hdr",
        "2160p",
        "2160",
        "25p",
        "30p",
        "50p",
        "60p",
        "25帧",
        "30帧",
        "50帧",
        "60帧",
        "4k",
        "4m",
        "1m",
        "开机",
    ] {
        rest = rest.replace(n, "");
    }
    let rest: String = rest.chars().filter(|c| c.is_alphanumeric()).collect();
    rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit())
}

fn strip_display_noise_suffixes(mut s: String) -> String {
    loop {
        let trimmed = s.trim_end().to_string();
        if trimmed.is_empty() {
            return trimmed;
        }
        let mut changed = false;
        for sfx in [
            "超高清",
            "超清",
            "高清测试",
            "高清4M",
            "高清",
            "标清",
            "-测试",
            "测试",
            "-1M开机",
            "1M开机",
            "4M",
            "HD",
            "hd",
            "SD",
            "sd",
            "25p",
            "30p",
            "50p",
            "60p",
            "25帧",
            "30帧",
            "50帧",
            "60帧",
            "2160p",
        ] {
            if trimmed.len() > sfx.len() && trimmed.ends_with(sfx) {
                s = trimmed[..trimmed.len() - sfx.len()].trim_end().to_string();
                changed = true;
                break;
            }
        }
        if !changed {
            return trimmed;
        }
    }
}

/// Compact identity key used to match captured channels against the library.
///
/// `CCTV1`, `CCTV-1综合`, `cctv 1 高清` all collapse to `CCTV1`; variants that
/// are separate channels keep a marker (`CCTV5+`, `CCTV4K`, `CCTV4欧洲`, …).
/// The upper-case form is deliberate: the operator EPG publishes channel ids as
/// `CCTV1` / `CCTV5+` / `CCTV4K`, so the emitted tvg-id matches the EPG feed
/// without an alias table. Non-CCTV names fall back to the lowercase name.
pub(crate) fn channel_match_key(raw: &str) -> String {
    let norm = normalize_channel_name(raw);
    let lower = norm.to_lowercase();
    let Some(rest) = lower.strip_prefix("cctv") else {
        return lower;
    };
    let rest = rest.trim_start_matches('-');
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return lower;
    }
    let tail = &rest[digits.len()..];
    let mut key = format!("CCTV{}", digits);
    if tail.starts_with('+') {
        key.push('+');
    } else if tail.starts_with('k') {
        // `CCTV4K` / `CCTV8K`: the digit is part of the UHD channel's name.
        key.push('K');
    } else {
        for (needle, suffix) in [
            ("4k", "4K"),
            ("8k", "8K"),
            ("欧洲", "欧洲"),
            ("美洲", "美洲"),
        ] {
            if tail.contains(needle) {
                key.push_str(suffix);
            }
        }
    }
    key
}

/// Short canonical key used by public icon sets (e.g. `taksssss/tv`).
///
/// The operator portal names channels verbosely (`广东4K超高清 窄色域 30`,
/// `广东卫视4k超高清25p`, `广东卫视时移专用`) while icon sets are keyed by short
/// canonical names (`广东4K`, `广东卫视4K`, `广东卫视`).  Only the noise that the
/// operator list actually carries is stripped here; everything else is left to
/// the template, so a future icon set with a different naming scheme only needs
/// a different template.
fn logo_key(tvg_id: &str, raw_name: &str) -> String {
    let id = tvg_id.trim();
    let mut key = id.to_string();
    if id.is_empty() {
        key = normalize_channel_name(raw_name);
    } else if id.chars().all(|c| c.is_ascii_digit()) {
        // Operators that key channels by a numeric importId (Hunan) cannot
        // drive a name-based icon set: `{key}` would expand to `201500000063`
        // and 404. Derive the canonical short name from the portal name
        // instead (`CCTV1`, `湖南卫视`, `CETV1`).
        let canonical = channel_match_key(raw_name);
        key = if canonical.is_empty() {
            raw_name.trim().to_string()
        } else {
            canonical
        };
    }
    if key.is_empty() {
        return key;
    }
    // UHD variants: keep the stem up to the marker, normalize the marker case and
    // drop the quality / colour-gamut noise the portal appends after it.
    let lower = key.to_lowercase();
    if let Some(idx) = lower.find("4k") {
        let mut stem = key[..idx].to_string();
        stem.push_str("4K");
        key = stem;
    }
    for suffix in ["时移专用", "超高清", "超清", "高清测试", "高清", "标清"] {
        while key.ends_with(suffix) {
            key.truncate(key.len() - suffix.len());
        }
    }
    let lower = key.to_lowercase();
    if lower.starts_with("cgtn") {
        return "CGTN".to_string();
    }
    // The icon set spells the operator's IPTV-only channels with an uppercase
    // prefix (`IPTV法治.png`), while identity keys are lowercased.
    if lower.starts_with("iptv") {
        if let Some(rest) = key.get(4..) {
            if !rest.is_empty() {
                return format!("IPTV{}", rest);
            }
        }
    }
    if lower.starts_with("cetv") {
        let digits: String = lower.chars().filter(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return format!("CETV{}", digits);
        }
    }
    for (from, to) in [
        ("东莞综合", "东莞新闻综合"),
        ("经济科教", "广东经济科教"),
        ("南方购物-精选", "南方购物精选"),
    ] {
        if key == from {
            return to.to_string();
        }
    }
    key
}

/// Identity + artwork of an already stored channel, reused by a capture.
struct ExistingChannel {
    tvg_id: String,
    logo: String,
}

/// Map normalized channel name → stored identity key (+ logo URL).
///
/// The emitted id must make the import hit the existing row: prefer its
/// `epg_channel_id` (keeps the EPG binding intact), then its `import_key`
/// (what a previous import used as identity), then the compact match key.
/// The stored logo is carried over so a re-capture does not throw away artwork
/// that the EPG/logo pipeline already resolved.
async fn existing_identity_index(
    db: &sqlx::SqlitePool,
) -> Result<HashMap<String, ExistingChannel>, String> {
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT name, import_key, epg_channel_id, logo FROM logical_channels")
            .fetch_all(db)
            .await
            .map_err(|e| format!("Failed to read channels: {}", e))?;
    let mut map: HashMap<String, ExistingChannel> = HashMap::new();
    for (name, import_key, epg, logo) in rows {
        let key = crate::handlers::canonical_channel_key(&name);
        if key.is_empty() {
            continue;
        }
        let tvg_id = epg
            .filter(|e| !e.trim().is_empty())
            .or_else(|| import_key.filter(|k| !k.trim().is_empty()))
            .unwrap_or_else(|| key.clone());
        map.entry(key).or_insert(ExistingChannel {
            tvg_id,
            logo: logo.unwrap_or_default(),
        });
    }
    Ok(map)
}

/// Convert portal channels into a standard M3U body + preview rows.
///
/// Every source becomes its own EXTINF+URL pair sharing one tvg-id, which the
/// import groups into one logical channel with one source per address (the
/// catch-up attributes are emitted on the unicast pair only).
///
/// `existing` maps normalized names to stored identity keys: in the default
/// `auto` mode a captured channel reuses that key, so captures and manual
/// imports converge on the same logical channels.
fn build_playlist(
    channels: &[ChannelAttrs],
    draft: &Draft,
    existing: &HashMap<String, ExistingChannel>,
) -> (String, Vec<Value>) {
    let mut out =
        String::from("#EXTM3U\n# Generated by OmniIPTV Engine — IPTV interface capture\n");
    let mut rows: Vec<Value> = Vec::new();
    for attrs in channels {
        let name = attrs.get("ChannelName").map(|s| s.trim()).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        // FCC server resolution: the configured value wins; otherwise the
        // portal-wide `CTCSetConfig('FCCServer', …)`; finally the per-channel
        // FCCIP/FCCPort pair (only when the channel marks FCC as enabled).
        let mut fcc = draft.fcc_server.trim().to_string();
        if fcc.is_empty()
            && attrs
                .get("FCCEnable")
                .map(|v| v.trim() == "1")
                .unwrap_or(false)
        {
            let ip = attrs.get("FCCIP").map(|s| s.trim()).unwrap_or("");
            let port = attrs.get("FCCPort").map(|s| s.trim()).unwrap_or("");
            if !ip.is_empty() && !port.is_empty() {
                fcc = format!("{}:{}", ip, port);
            }
        }
        let sources: Vec<String> = attrs
            .get("ChannelURL")
            .map(|s| s.as_str())
            .unwrap_or("")
            .split('|')
            .map(|u| u.trim())
            .filter(|u| !u.is_empty())
            .map(|u| {
                normalize_source_url(u, &fcc)
            })
            .collect();
        if sources.is_empty() {
            continue;
        }
        let display_name = {
            let norm = normalize_display_name(name);
            if norm.is_empty() {
                name.to_string()
            } else {
                norm
            }
        };
        let mut reused_logo = String::new();
        let tvg_id = match draft.tvg_id_field.as_str() {
            "auto" => {
                let key = crate::handlers::canonical_channel_key(name);
                match existing.get(&key) {
                    Some(found) => {
                        reused_logo = found.logo.trim().to_string();
                        found.tvg_id.clone()
                    }
                    None => key,
                }
            }
            "channel_id" => attrs.get("ChannelID").cloned().unwrap_or_default(),
            "user_channel_id" => attrs.get("UserChannelID").cloned().unwrap_or_default(),
            _ => name.to_string(),
        };
        let group = if draft.group_rule == "fixed" {
            draft.group_title.trim().to_string()
        } else {
            auto_group(&display_name)
        };
        // Artwork priority:
        // 1. an explicitly configured `logo_template` (third-party icon library;
        //    existing Guangdong setups that point at jsDelivr keep working
        //    unchanged and override the official artwork);
        // 2. the official logo announced by the portal (`LogoURL`/`LogoImg`,
        //    e.g. Hunan's `logoImg`), the default when no template is set;
        // 3. the logo already stored for this channel (historical fallback for
        //    portals that publish no artwork, such as Guangdong's CTC page).
        let official_logo = attrs
            .get("LogoURL")
            .or_else(|| attrs.get("LogoImg"))
            .or_else(|| attrs.get("ChannelLogo"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let logo = if !draft.logo_template.trim().is_empty() {
            // `{key}` expands to the canonical icon key (`CCTV1`, `北京卫视4K`, …),
            // `{id}` to the emitted tvg-id (the operator/EPG channel id) and
            // `{name}` to the normalized display name.
            let key = logo_key(&tvg_id, name);
            draft
                .logo_template
                .trim()
                .replace("{key}", &key)
                .replace("{id}", &tvg_id)
                .replace("{name}", &display_name)
        } else if !official_logo.is_empty() {
            official_logo.to_string()
        } else {
            reused_logo
        };
        let mut row_sources: Vec<String> = Vec::new();
        let mut row_tags: Vec<String> = Vec::new();
        let mut catchup_days: Option<i64> = None;
        let mut catchup_source: Option<String> = None;
        let quality = portal_quality(attrs);
        let (decl_supported, decl_window) = catchup_declaration(attrs);
        for url in &sources {
            let unicast = !url.to_ascii_lowercase().starts_with("rtp://");
            let mut extra = String::new();
            if unicast {
                // P1-4: declare capability + the portal's own window on the
                // source, independently of whether a template exists.
                if let Some(supported) = decl_supported {
                    extra.push_str(&format!(
                        " catchup-supported=\"{}\"",
                        if supported { "1" } else { "0" }
                    ));
                }
                if let Some(days) = decl_window {
                    extra.push_str(&format!(" catchup-window-days=\"{}\"", days));
                }
                if let Some((tmpl, days)) = catchup_source_for(attrs, draft, url) {
                    extra.push_str(&format!(
                        " catchup=\"default\" catchup-days=\"{}\" catchup-source=\"{}\"",
                        days,
                        attr_escape(&tmpl)
                    ));
                    catchup_days = Some(days);
                    catchup_source = Some(tmpl);
                }
            }
            // The quality tag rides along as an EXTINF attribute so the importer
            // keeps it on the source (`extra.tag`) and the exporter can stamp it
            // back onto the URL line as `$组播-HD-50fps`.
            let tag = render_quality_tag(draft, unicast, quality);
            out.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\" tag=\"{}\"{},{}\n{}\n",
                attr_escape(&tvg_id),
                attr_escape(&display_name),
                attr_escape(&logo),
                attr_escape(&group),
                attr_escape(&tag),
                extra,
                display_name,
                url
            ));
            row_sources.push(url.clone());
            row_tags.push(tag);
        }
        rows.push(json!({
            "name": display_name,
            "raw_name": name,
            "tvg_id": tvg_id,
            "group": group,
            "logo": logo,
            "quality": quality_label(quality),
            "sources": row_sources,
            "source_tags": row_tags,
            "operator": draft.operator,
            "profile_id": draft.portal_region,
            "province_code": draft.province_code,
            "city_code": draft.city_code,
            "catchup_days": catchup_days,
            "catchup_source": catchup_source,
            "catchup_supported": decl_supported,
            "catchup_window_days": decl_window,
        }));
    }
    (out, rows)
}

/// Escape one attribute value for the `key="value"` EXTINF syntax.
fn attr_escape(v: &str) -> String {
    v.replace('"', "'")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

// ============================================================================
// Capture pipeline
// ============================================================================

#[derive(Debug)]
struct CaptureResult {
    m3u: String,
    rows: Vec<Value>,
    codec: String,
    final_url: String,
    fcc_server: Option<String>,
    /// Where `fcc_server` came from: `manual` | `portal` | `derived` | `official`
    /// (empty when nothing was found). `official` is a supplementary interface
    /// following the operator interface in the same service region.
    fcc_source: &'static str,
}

/// Replace only the quoted `group-title` value on an original `#EXTINF` line.
/// All other bytes (vendor attributes, spacing, title) stay untouched.
/// Replace the display-name part (after the last comma outside quotes) of an
/// `#EXTINF` line while preserving every attribute verbatim.
fn rewrite_extinf_name(line: &str, name: &str) -> String {
    if !line.starts_with("#EXTINF:") {
        return line.to_string();
    }
    let mut in_quote = false;
    let mut last_comma = None;
    for (i, b) in line.bytes().enumerate() {
        match b {
            b'"' => in_quote = !in_quote,
            b',' if !in_quote => last_comma = Some(i),
            _ => {}
        }
    }
    match last_comma {
        Some(i) => format!("{}{}", &line[..=i], name),
        None => format!("{},{}", line, name),
    }
}

fn rewrite_group_title(line: &str, group: &str) -> Result<String, String> {
    let needle = "group-title=\"";
    let value_start = line
        .find(needle)
        .map(|start| start + needle.len())
        .ok_or_else(|| format!("补全条目缺少可改写的 group-title：{line}"))?;
    let value_len = line[value_start..]
        .find('"')
        .ok_or_else(|| format!("补全条目的 group-title 未闭合：{line}"))?;
    let mut out = String::with_capacity(line.len() + group.len());
    out.push_str(&line[..value_start]);
    out.push_str(group);
    out.push('"');
    out.push_str(&line[value_start + value_len + 1..]);
    Ok(out)
}

/// Regroup an entire grouped supplementary URL playlist with [`auto_group`].
/// Every entry with a non-empty `group-title` is kept, regardless of its
/// original group (including CCTV and other Guangdong city feeds). Entries
/// without a group are ignored, along with group-less seed/ad lines. Selected
/// entries keep their vendor attributes (catchup, archive, private keys), and
/// URLs that already carry `fcc=` stay untouched. When `fcc_server` is
/// available (explicitly configured or inherited from an operator interface),
/// only multicast URLs without an FCC parameter receive `fcc=<server>`.
/// Provenance is added by the importer at apply time.
/// Strip legacy egress hints from a supplement playlist URL. Playback egress
/// for supplement sources comes from the bound operator line (multicast /
/// unicast / FCC NICs), so an `iface@` host prefix or `fcc_iface=` query from
/// an old playlist must never override the binding.
fn normalize_supplement_source_url(raw: &str) -> String {
    let url = raw.trim();
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("rtp://") || lower.starts_with("udp://")) {
        return url.to_string();
    }
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let head = &url[..scheme_end + 3];
    let rest = &url[scheme_end + 3..];
    let (authority, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let authority = match authority.rsplit_once('@') {
        Some((iface, tail)) if !iface.trim().is_empty() => tail,
        _ => authority,
    };
    let kept: Vec<&str> = query
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.is_empty())
                .filter(|pair| {
                    let key = pair.split('=').next().unwrap_or("");
                    !key.eq_ignore_ascii_case("fcc_iface")
                })
                .collect()
        })
        .unwrap_or_default();
    if kept.is_empty() {
        format!("{}{}", head, authority)
    } else {
        format!("{}{}?{}", head, authority, kept.join("&"))
    }
}

fn supplement_capture(
    body: String,
    codec: String,
    final_url: String,
    fcc_server: &str,
    fcc_source: &'static str,
) -> Result<CaptureResult, String> {
    supplement_capture_with_logos(body, codec, final_url, fcc_server, fcc_source, "", "")
}

/// Same capture with the supplement artwork policy applied: a `logo_template`
/// set on the supplement itself wins, then the playlist's own `tvg-logo`, then
/// the template inherited from the official account of the same service
/// region. Empty templates keep the previous behaviour (playlist logo only).
#[allow(clippy::too_many_arguments)]
fn supplement_capture_with_logos(
    body: String,
    codec: String,
    final_url: String,
    fcc_server: &str,
    fcc_source: &'static str,
    manual_logo_template: &str,
    inherited_logo_template: &str,
) -> Result<CaptureResult, String> {
    let fcc_server = normalize_fcc_label(fcc_server)?;
    let m3u = body.trim_start_matches('\u{feff}').to_string();
    if !m3u.trim_start().starts_with("#EXTM3U") {
        return Err("supplement playlist does not start with #EXTM3U".into());
    }
    let entries = parse_m3u(&m3u)?;
    if entries.is_empty() {
        return Err("supplement playlist has no playable entries".into());
    }
    let lines: Vec<&str> = m3u.lines().collect();
    let mut out = String::new();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].trim_start().starts_with("#EXTINF:") {
            // Keep the header/preamble, but drop loose directives outside a
            // selected entry so excluded channels cannot leave trailing state.
            if rows.is_empty() && out.is_empty() {
                out.push_str(lines[i]);
                out.push('\n');
            }
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() && !lines[end].trim_start().starts_with("#EXTINF:") {
            end += 1;
        }
        let block = &lines[i..end];
        let parsed = parse_m3u(&block.join("\n"))?;
        if let Some(entry) = parsed.into_iter().next() {
            if entry
                .group
                .as_deref()
                .is_some_and(|group| !group.trim().is_empty())
            {
                let display_name = normalize_display_name(&entry.name);
                let display_name = if display_name.is_empty() {
                    entry.name.clone()
                } else {
                    display_name
                };
                let group = auto_group(&display_name);
                let extinf =
                    rewrite_group_title(&rewrite_extinf_name(block[0], &display_name), &group)?;
                // The raw M3U is usually an ordinary `rtp://` list without an
                // FCC query. Only fill that missing parameter: an explicit
                // source-specific server always wins, and unicast URLs are
                // never modified by `stamp_fcc_in_url`.
                let normalized_url = normalize_supplement_source_url(&entry.url);
                let source_url = if fcc_server.is_empty() || fcc_from_url(&normalized_url).is_some() {
                    normalized_url
                } else {
                    stamp_fcc_in_url(&normalized_url, &fcc_server)
                };
                out.push_str(&extinf);
                out.push('\n');
                for line in &block[1..] {
                    if source_url != entry.url && line.trim() == entry.url {
                        if let Some(pos) = line.find(entry.url.as_str()) {
                            out.push_str(&line[..pos]);
                            out.push_str(&source_url);
                            out.push_str(&line[pos + entry.url.len()..]);
                        } else {
                            out.push_str(&source_url);
                        }
                    } else {
                        out.push_str(line);
                    }
                    out.push('\n');
                }
                let logo = {
                    let tvg_id = entry.tvg_id.clone().unwrap_or_default();
                    let expand = |template: &str| {
                        let key = logo_key(&tvg_id, &entry.name);
                        template
                            .trim()
                            .replace("{key}", &key)
                            .replace("{id}", &tvg_id)
                            .replace("{name}", &display_name)
                    };
                    let manual = manual_logo_template.trim();
                    let inherited = inherited_logo_template.trim();
                    if !manual.is_empty() {
                        Some(expand(manual))
                    } else if entry.logo.is_some() {
                        entry.logo.clone()
                    } else if !inherited.is_empty() {
                        Some(expand(inherited))
                    } else {
                        None
                    }
                };
                rows.push(json!({
                    "name": display_name,
                    "raw_name": entry.name,
                    "tvg_id": entry.tvg_id,
                    "group": group,
                    "logo": logo,
                    "quality": "",
                    "sources": [source_url],
                    "source_tags": [],
                    "catchup_days": entry.catchup_days,
                    "catchup_source": entry.catchup_source,
                }));
            }
        }
        i = end;
    }
    if rows.is_empty() {
        return Err(format!(
            "supplement playlist has no entries with a non-empty group-title"
        ));
    }
    Ok(CaptureResult {
        m3u: out,
        rows,
        codec,
        final_url,
        fcc_server: (!fcc_server.is_empty()).then_some(fcc_server),
        fcc_source: if fcc_source.is_empty() {
            ""
        } else {
            fcc_source
        },
    })
}

fn hainan_input(d: &Draft) -> super::hainan_portal::HainanInput {
    super::hainan_portal::HainanInput {
        account: d.account.trim().to_string(),
        password: d.password.clone(),
        stb_mac: d.stb_mac.trim().to_string(),
        stb_authenticator: d.stb_authenticator.trim().to_string(),
        stb_type: d.stb_type.trim().to_string(),
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: super::hainan_portal::HainanPortalConfig::from_value(&d.profile_config),
    }
}

fn shanghai_input(d: &Draft) -> super::shanghai_portal::ShanghaiInput {
    super::shanghai_portal::ShanghaiInput {
        account: d.account.trim().to_string(),
        stb_mac: d.stb_mac.trim().to_string(),
        stb_sn: d.stb_sn.trim().to_string(),
        stb_ip: d.stb_ip.trim().to_string(),
        stb_type: d.stb_type.trim().to_string(),
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: super::shanghai_portal::ShanghaiPortalConfig::from_value(&d.profile_config),
    }
}

fn hwctc_input(d: &Draft) -> super::hwctc_portal::HwctcInput {
    super::hwctc_portal::HwctcInput {
        account: d.account.trim().to_string(),
        password: d.password.clone(),
        stb_mac: d.stb_mac.trim().to_string(),
        stb_id: d.stb_sn.trim().to_string(),
        stb_ip: d.stb_ip.trim().to_string(),
        stb_authenticator: d.stb_authenticator.trim().to_string(),
        stb_type: d.stb_type.trim().to_string(),
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: super::hwctc_portal::HwctcConfig::from_value(&d.profile_config),
    }
}

fn noauth_input(d: &Draft) -> super::noauth_portal::NoauthInput {
    super::noauth_portal::NoauthInput {
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: super::noauth_portal::NoauthConfig::from_value(&d.profile_config),
    }
}

fn flow_input(d: &Draft) -> super::declarative_flow::FlowInput {
    let cfg_str = |key: &str| {
        d.profile_config
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let eds_url = if !d.eds_url.trim().is_empty() {
        d.eds_url.trim().to_string()
    } else {
        cfg_str("eds_url")
    };
    let base_url = cfg_str("base_url");
    super::declarative_flow::FlowInput {
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: d.profile_config.clone(),
        account: d.account.trim().to_string(),
        password: d.password.clone(),
        stb_mac: d.stb_mac.trim().to_string(),
        stb_id: d.stb_sn.trim().to_string(),
        stb_ip: d.stb_ip.trim().to_string(),
        stb_authenticator: d.stb_authenticator.trim().to_string(),
        stb_type: d.stb_type.trim().to_string(),
        eds_url,
        base_url,
    }
}

fn portal_login_input(d: &Draft) -> super::portal_login::PortalLoginInput {
    super::portal_login::PortalLoginInput {
        account: d.account.trim().to_string(),
        password: d.password.clone(),
        stb_mac: d.stb_mac.trim().to_string(),
        stb_id: d.stb_sn.trim().to_string(),
        stb_ip: d.stb_ip.trim().to_string(),
        stb_type: d.stb_type.trim().to_string(),
        stb_authenticator: d.stb_authenticator.trim().to_string(),
        bind_interface: d.bind_interface.trim().to_string(),
        dns_server: d.dns_server.trim().to_string(),
        headers: d.headers.clone(),
        timeout_secs: d.timeout_secs.clamp(1, 300) as u64,
        config: super::portal_login::PortalLoginConfig::from_value(&d.profile_config),
    }
}

/// Fetch + parse + generate: no database writes, no channel mutation.
async fn capture(state: &Arc<AppState>, draft: &Draft) -> Result<CaptureResult, String> {
    draft.validate()?;
    if draft.role == "supplement" {
        let items = list_interfaces(&state.db).await?;
        let (fcc_server, fcc_source) = supplement_fcc(draft, &items);
        let (manual_logo, inherited_logo) = supplement_logo_templates(draft, &items);
        let (body, codec, final_url) = fetch_portal(draft).await?;
        return supplement_capture_with_logos(
            body,
            codec,
            final_url,
            fcc_server.as_deref().unwrap_or(""),
            fcc_source,
            &manual_logo,
            &inherited_logo,
        );
    }
    // Official capture dispatches by portal profile:
    // - `hn`: Hunan Telecom Changde ZTE/Mango private-network JSON inventory;
    // - `gd` (and legacy/simple): Guangdong Huawei CTC portal page / EDS/OAuth.
    let (channels, body, codec, final_url, portal_fcc) = if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_JSON_INVENTORY
    {
        let portal_cfg = super::hunan_portal::HunanPortalConfig::from_value(&draft.profile_config);
        let page =
            super::hunan_portal::fetch_channels_with(&draft.auth_config(), &portal_cfg).await?;
        let attrs: Vec<ChannelAttrs> = page
            .channels
            .iter()
            .map(|ch| super::hunan_portal::to_portal_attrs_with(ch, &portal_cfg))
            .collect();
        if attrs.is_empty() {
            return Err("运营商 JSON 频道清单为空（未解析到任何频道）".into());
        }
        let fcc = super::hunan_portal::detect_fcc(&attrs);
        (
            attrs,
            String::new(),
            "utf-8".to_string(),
            portal_cfg.channels_url(),
            fcc,
        )
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_IPTVEPG_DES
    {
        let input = hainan_input(draft);
        let mut session = super::hainan_portal::HainanSession::open(&input).await?;
        let channels = session.fetch_channels(&input).await?;
        let fcc = super::hainan_portal::detect_fcc(&channels);
        (channels, String::new(), "gbk".to_string(), input.config.epg_url.clone(), fcc)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_SH_SMG
    {
        let input = shanghai_input(draft);
        let mut session = super::shanghai_portal::ShanghaiSession::open(&input).await?;
        let channels = session.fetch_channels(&input).await?;
        (channels, String::new(), "utf-8".to_string(), session.epg_base.clone(), None)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_HWCTC_3DES
    {
        let input = hwctc_input(draft);
        let mut session = super::hwctc_portal::HwctcSession::open(&input).await?;
        let channels = session.fetch_channels(&input).await?;
        (channels, String::new(), "utf-8".to_string(), session.base_url.clone(), None)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_NOAUTH_JSON
    {
        let input = noauth_input(draft);
        let result = super::noauth_portal::fetch_channels(&input).await?;
        (result.rows, String::new(), "utf-8".to_string(), result.final_url.clone(), None)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_DECLARATIVE_FLOW
    {
        let input = flow_input(draft);
        let result = super::declarative_flow::fetch_channels(&input).await?;
        (result.rows, String::new(), "utf-8".to_string(), result.final_url.clone(), None)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_PORTAL_LOGIN
    {
        let input = portal_login_input(draft);
        let mut session = super::portal_login::PortalLoginSession::open(&input).await?;
        let channels = session.fetch_channels(&input).await?;
        let base = if session.base_url.is_empty() {
            input.config.base_url.clone()
        } else {
            session.base_url.clone()
        };
        (channels, String::new(), "utf-8".to_string(), base, None)
    } else if draft.auth_mode == "eds"
        && draft.auth_kind == super::portal_profiles::AUTH_KIND_EPG_ONLY
    {
        return Err(
            "EPG-only 档案不支持频道抓取；请在 EPG provider 中配置该源的 XMLTV 地址（或作为外部 XMLTV/DIYP provider 接入）"
                .into(),
        );
    } else {
        let (body, codec, final_url) = if draft.auth_mode == "eds" {
            // Operator mode: replay the EDS/OAuth handshake, then treat the
            // returned inventory page exactly like a directly fetched portal page.
            let page = super::auth::fetch_channel_page(&draft.auth_config()).await?;
            let (text, codec) =
                decode_body(&page.body, page.content_type.as_deref(), &draft.encoding);
            (text, codec, page.final_url)
        } else {
            fetch_portal(draft).await?
        };
        let channels = parse_portal_channels(&body);
        if channels.is_empty() {
            return Err(format!(
                "no CTCSetConfig('Channel') rows found in the portal page ({} bytes, {}); \
                 check the URL / request headers / account login",
                body.len(),
                codec
            ));
        }
        (channels, body, codec, final_url, None)
    };
    let mut effective = draft.clone();
    let stored_fcc = effective.fcc_server.clone();
    let announced_fcc = portal_fcc.or_else(|| parse_portal_fcc_server(&body));
    let derived_fcc = derive_fcc_from_media_host(&channels);
    let (picked_fcc, picked_source) =
        pick_capture_fcc(&effective.role, &stored_fcc, announced_fcc, derived_fcc);
    let mut fcc_server = None;
    let mut fcc_source = "";
    if let Some(f) = picked_fcc {
        effective.fcc_server = f.clone();
        fcc_server = Some(f);
        fcc_source = picked_source;
    }
    if fcc_source == "derived" {
        tracing::info!(
            "iptv interface FCC server not announced by the portal; derived {} from the media server host",
            effective.fcc_server
        );
    }
    let existing = existing_identity_index(&state.db).await?;
    let (m3u, rows) = build_playlist(&channels, &effective, &existing);
    Ok(CaptureResult {
        m3u,
        rows,
        codec,
        final_url,
        fcc_server,
        fcc_source,
    })
}

/// Choose the FCC server for one capture.
///
/// * A supplement keeps its explicit `fcc_server` as a manual override;
/// * An official interface always follows the portal announcement (and
///   persists it on fetch), so a rotated FCC address/port updates itself;
/// * Stored values are only fallbacks when the portal announces nothing, and
///   the media-host derivation only fills an otherwise empty value.
fn pick_capture_fcc(
    role: &str,
    stored: &str,
    announced: Option<String>,
    derived: Option<String>,
) -> (Option<String>, &'static str) {
    let stored = stored.trim();
    let supplement = role.trim().eq_ignore_ascii_case("supplement");
    if supplement && !stored.is_empty() {
        return (Some(stored.to_string()), "manual");
    }
    if let Some(f) = announced {
        return (Some(f), "portal");
    }
    if !stored.is_empty() {
        return (Some(stored.to_string()), "manual");
    }
    if let Some(f) = derived {
        return (Some(f), "derived");
    }
    (None, "")
}

/// Persist a captured FCC server. Portal announcements are authoritative for
/// official interfaces (even when a previous value is stored, so a changed FCC
/// address/port auto-updates); derived values only fill an empty field, and
/// manual/official-inherited values are never written.
async fn persist_detected_fcc(
    db: &sqlx::SqlitePool,
    id: i64,
    fcc: &Option<String>,
    source: &str,
) -> bool {
    if source == "manual" || source == "official" {
        return false;
    }
    let Some(fcc) = fcc.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let result = if source == "portal" {
        sqlx::query(
            "UPDATE iptv_interfaces SET fcc_server = ?, updated_at_ms = ? \
             WHERE id = ? AND TRIM(fcc_server) <> ?",
        )
        .bind(fcc)
        .bind(now_ms())
        .bind(id)
        .bind(fcc)
        .execute(db)
        .await
    } else {
        sqlx::query(
            "UPDATE iptv_interfaces SET fcc_server = ?, updated_at_ms = ? \
             WHERE id = ? AND trim(fcc_server) = ''",
        )
        .bind(fcc)
        .bind(now_ms())
        .bind(id)
        .execute(db)
        .await
    };
    match result {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!("iptv interface {} stored detected FCC server {}", id, fcc);
            true
        }
        Ok(_) => false,
        Err(e) => {
            tracing::warn!("iptv interface {} FCC server persistence failed: {}", id, e);
            false
        }
    }
}

/// Domain stamped on every source of one interface capture. It tags the origin
/// of each captured URL (so a manual import and a capture never dedupe into
/// each other); with `replace_sources` on, the whole source list of every
/// channel listed by the capture is rebuilt from it, so expiring unicast
/// `accountinfo` URLs never pile up. Falls back to the interface id, which
/// stays stable when the interface is renamed.
fn effective_domain(draft: &Draft, interface_id: i64) -> String {
    let custom = draft.import_domain.trim();
    if custom.is_empty() {
        format!("iptv-{}", interface_id)
    } else {
        custom.to_string()
    }
}

/// URL-only supplements belong to the account that already serves this
/// deployment. When all official interfaces agree on one effective service
/// region, inherit it; no official account or conflicting regions leave the
/// supplement untagged (global), never guessing one customer's region.
fn inherited_official_service_region(items: &[IptvInterface]) -> Option<String> {
    let mut inherited: Option<String> = None;
    for item in items
        .iter()
        .filter(|item| item.role.eq_ignore_ascii_case("official"))
    {
        let region = Draft::from_model(item).effective_service_region();
        if region.is_empty() {
            continue;
        }
        match &inherited {
            Some(existing) if existing != &region => return None,
            _ => inherited = Some(region),
        }
    }
    inherited
}

/// FCC policy for a supplementary interface. An explicitly configured server
/// wins; otherwise follow the enabled official interface(s) serving the same
/// non-empty service region. Several official accounts announcing the same
/// server are unambiguous; conflicting servers or a global supplement yield no
/// inherited value rather than crossing account boundaries or guessing.
fn supplement_fcc(draft: &Draft, items: &[IptvInterface]) -> (Option<String>, &'static str) {
    let manual = draft.fcc_server.trim();
    if !manual.is_empty() {
        return (Some(manual.to_string()), "manual");
    }
    let region = draft.effective_service_region();
    if region.is_empty() {
        return (None, "");
    }
    let mut inherited: Option<String> = None;
    for item in items
        .iter()
        .filter(|item| item.enabled && item.role.eq_ignore_ascii_case("official"))
    {
        let official = Draft::from_model(item);
        if official.effective_service_region() != region {
            continue;
        }
        if !draft.operator.trim().is_empty()
            && !official.operator.eq_ignore_ascii_case(draft.operator.trim())
        {
            continue;
        }
        if draft.line_id > 0 && official.line_id != draft.line_id {
            continue;
        }
        let Ok(fcc) = normalize_fcc_label(&official.fcc_server) else {
            continue;
        };
        if fcc.is_empty() {
            continue;
        }
        match &inherited {
            Some(existing) if existing != &fcc => return (None, ""),
            Some(_) => {}
            None => inherited = Some(fcc),
        }
    }
    match inherited {
        Some(fcc) => (Some(fcc), "official"),
        None => (None, ""),
    }
}

/// Supplement artwork policy, mirroring [`supplement_fcc`]: a template set on
/// the supplement itself is authoritative; otherwise the sole unambiguous
/// official template of the same service region is inherited. Two officials
/// with different templates inherit nothing rather than guessing.
///
/// Returns `(manual, inherited)` so the caller can rank them differently: the
/// manual template overrides the playlist's own `tvg-logo`, while the
/// inherited one only fills a gap.
fn supplement_logo_templates(draft: &Draft, items: &[IptvInterface]) -> (String, String) {
    let manual = draft.logo_template.trim();
    if !manual.is_empty() {
        return (manual.to_string(), String::new());
    }
    let region = draft.effective_service_region();
    if region.is_empty() {
        return (String::new(), String::new());
    }
    let mut inherited: Option<String> = None;
    for item in items
        .iter()
        .filter(|item| item.enabled && item.role.eq_ignore_ascii_case("official"))
    {
        let official = Draft::from_model(item);
        if official.effective_service_region() != region {
            continue;
        }
        if !draft.operator.trim().is_empty()
            && !official.operator.eq_ignore_ascii_case(draft.operator.trim())
        {
            continue;
        }
        if draft.line_id > 0 && official.line_id != draft.line_id {
            continue;
        }
        let template = official.logo_template.trim();
        if template.is_empty() {
            continue;
        }
        match &inherited {
            Some(existing) if existing != template => return (String::new(), String::new()),
            Some(_) => {}
            None => inherited = Some(template.to_string()),
        }
    }
    (String::new(), inherited.unwrap_or_default())
}

/// Resolve a supplementary interface's operator / line / location association.
///
/// A supplement is always scoped to one operator line (the same operator and
/// line whose official channels it fills). Resolution order:
/// 1. explicit `line_id` → fill operator/province/city/profile from the line;
/// 2. otherwise inherit from the enabled official interface(s) in the same
///    effective service region (filtered by explicit operator/line); a single
///    unambiguous operator/line wins, conflicting candidates require an
///    explicit choice instead of guessing;
/// 3. fall back to `resolve_line_for_location` for the resolved operator/city.
///
/// URL-only legacy supplements created before this association existed keep
/// working: when no official account is configured yet they remain global
/// (untagged), matching the previous inheritance behaviour.
async fn resolve_supplement_scope(
    db: &sqlx::SqlitePool,
    draft: &mut Draft,
) -> Result<(), String> {
    if draft.role != "supplement" {
        return Ok(());
    }
    // A supplement is always an external source: its playlist is fetched over
    // the public/default route. It never carries a private capture NIC or a
    // portal DNS override; only the operator line binding below is retained
    // for playback egress.
    draft.bind_interface.clear();
    draft.dns_server.clear();

    let items = list_interfaces(db).await?;

    let apply_line =
        |draft: &mut Draft, line: super::portal_profiles::LineBinding| -> Result<(), String> {
            if !line.enabled {
                return Err(format!("线路绑定 `{}` 已停用", line.line_key));
            }
            let explicit_op = draft.operator.trim().to_ascii_lowercase();
            if !explicit_op.is_empty()
                && !line.operator.trim().is_empty()
                && !line.operator.trim().eq_ignore_ascii_case(&explicit_op)
            {
                return Err(format!(
                    "补全源运营商 `{}` 与线路 `{}` 的运营商 `{}` 不一致",
                    draft.operator, line.line_key, line.operator
                ));
            }
            draft.line_id = line.id;
            if draft.operator.trim().is_empty() {
                draft.operator = line.operator.trim().to_ascii_lowercase();
            }
            if draft.province_code.trim().is_empty() {
                draft.province_code = line.province_code.trim().to_ascii_uppercase();
            }
            if draft.city_code.trim().is_empty() {
                draft.city_code = line.city_code.trim().to_ascii_uppercase();
            }
            if !line.profile_id.trim().is_empty()
                && (draft.portal_region.trim().is_empty() || draft.portal_region == "gd")
            {
                draft.portal_region = line.profile_id.trim().to_ascii_lowercase();
            }
            if draft.operator.trim().is_empty() && draft.line_id > 0 {
                return Err("补全源缺少运营商归属，请指定运营商或线路绑定".to_string());
            }
            // Playback resolves per-line multicast / unicast / FCC NICs; a line
            // without any playback egress would silently fall back to the global
            // NIC and could cross operators in a multi-line deployment.
            let base = line.interface.trim();
            let pick = |role: &str| {
                let r = role.trim();
                if r.is_empty() {
                    base.to_string()
                } else {
                    r.to_string()
                }
            };
            let mcast = pick(&line.multicast_interface);
            let unicast = pick(&line.unicast_interface);
            let fcc = pick(&line.fcc_interface);
            for (label, value) in [("组播", &mcast), ("单播", &unicast), ("FCC", &fcc)] {
                if value.is_empty() {
                    return Err(format!(
                        "线路绑定 `{}` 缺少播放用{label}网卡配置，无法用于补全源播放",
                        line.line_key
                    ));
                }
            }
            draft.bind_interface.clear();
            draft.dns_server.clear();
            Ok(())
        };

    if draft.region.trim().is_empty() && draft.service_region.trim().is_empty() {
        if let Some(region) = inherited_official_service_region(&items) {
            draft.service_region = region;
        }
    }
    let region = draft.effective_service_region();
    let mut cands: Vec<Draft> = items
        .iter()
        .filter(|it| it.enabled && it.role.eq_ignore_ascii_case("official"))
        .map(Draft::from_model)
        .filter(|o| region.is_empty() || o.effective_service_region() == region)
        .filter(|o| {
            draft.operator.trim().is_empty()
                || o.operator.eq_ignore_ascii_case(draft.operator.trim())
        })
        .filter(|o| draft.line_id <= 0 || o.line_id == draft.line_id)
        .collect();

    if draft.line_id <= 0 {
        if draft.operator.trim().is_empty() {
            let mut ops: Vec<String> = cands
                .iter()
                .map(|o| o.operator.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
                .collect();
            ops.sort();
            ops.dedup();
            if ops.len() > 1 {
                return Err(format!(
                    "补全源匹配到多个运营商（{}），请指定运营商或线路绑定",
                    ops.join(" / ")
                ));
            }
            if ops.len() == 1 {
                draft.operator = ops[0].clone();
            }
        }
        if !draft.operator.trim().is_empty() {
            cands.retain(|o| o.operator.eq_ignore_ascii_case(draft.operator.trim()));
        }
        let mut lines: Vec<i64> = cands
            .iter()
            .map(|o| o.line_id)
            .filter(|id| *id > 0)
            .collect();
        lines.sort_unstable();
        lines.dedup();
        if lines.len() > 1 {
            let prov = if !draft.province_code.trim().is_empty() {
                draft.province_code.clone()
            } else {
                cands
                    .first()
                    .map(|o| o.province_code.clone())
                    .unwrap_or_default()
            };
            let city = if !draft.city_code.trim().is_empty() {
                draft.city_code.clone()
            } else {
                cands
                    .first()
                    .map(|o| o.city_code.clone())
                    .unwrap_or_default()
            };
            let picked = super::portal_profiles::resolve_line_for_location(
                db,
                &prov,
                &city,
                &draft.operator,
                0,
            )
            .await?
            .filter(|line| lines.contains(&line.id));
            if let Some(line) = picked {
                draft.line_id = line.id;
            } else {
                return Err(format!(
                    "补全源匹配到多个线路（{}），请指定线路绑定",
                    lines
                        .iter()
                        .map(|id| format!("#{}", id))
                        .collect::<Vec<_>>()
                        .join(" / ")
                ));
            }
        } else if lines.len() == 1 {
            draft.line_id = lines[0];
        }
    }

    if draft.line_id <= 0 {
        return Err("补全源必须绑定运营商线路：请选择线路绑定（line_id）".to_string());
    }
    let line = super::portal_profiles::get_line(db, draft.line_id)
        .await?
        .ok_or_else(|| format!("线路绑定 #{} 不存在", draft.line_id))?;
    apply_line(draft, line)?;
    Ok(())
}

/// Import a generated M3U through the same path as a manual import.
async fn apply_playlist(
    state: &Arc<AppState>,
    m3u: &str,
    interface_id: i64,
    domain: &str,
    replace: bool,
    draft: &Draft,
) -> Result<Value, String> {
    let parsed = parse_m3u(m3u)?;
    if parsed.is_empty() {
        return Err("generated playlist has no playable entries".into());
    }
    let service_region = draft.effective_service_region();
    let line_key: String = if draft.line_id > 0 {
        sqlx::query_scalar("SELECT COALESCE(line_key,'') FROM line_bindings WHERE id = ?")
            .bind(draft.line_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    } else {
        String::new()
    };
    let scope = super::handlers::interface_import_scope_with_meta(
        interface_id,
        &draft.role,
        &draft.region,
        &service_region,
        &draft.operator,
        &draft.portal_region,
        &draft.province_code,
        &draft.city_code,
        draft.line_id,
        &line_key,
    );
    super::handlers::run_m3u_import(state, parsed, Some(domain), true, replace, Some(&scope)).await
}

// ============================================================================
// HTTP handlers
// ============================================================================

/// GET /api/iptv/interfaces — list configured interfaces + scheduler state.
pub async fn list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match list_interfaces(&state.db).await {
        Ok(items) => ApiResponse::success(json!({
            "interfaces": items.iter().map(|i| i.to_api_json(&items)).collect::<Vec<_>>(),
            "poll_secs": SCHED_POLL_MS / 1000,
            "now_ms": now_ms(),
        }))
        .into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// POST /api/iptv/interfaces — create one interface.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Json(input): Json<InterfaceInput>,
) -> impl IntoResponse {
    let mut draft = Draft::from_input(&input);
    draft.name = if draft.name.trim().is_empty() {
        draft.url.trim().to_string()
    } else {
        draft.name.trim().to_string()
    };
    // A supplement URL no longer asks for a region: inherit the sole official
    // account's service region so its sources stay inside that account's
    // exports. Explicit region/service_region values remain supported by the API.
    if draft.role == "supplement" {
        if !draft.bind_interface.trim().is_empty() {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "补全源清单必须走外部公网拉取，不能绑定抓取网卡（bind_interface 必须为空）"
                    .to_string(),
            )
            .into_response();
        }
        if !draft.dns_server.trim().is_empty() {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "补全源清单必须走外部公网拉取，不能绑定门户 DNS（dns_server 必须为空）".to_string(),
            )
            .into_response();
        }
    }
    if let Err(e) = resolve_supplement_scope(&state.db, &mut draft).await {
        return ApiResponse::<Value>::error(e).into_response();
    }
    if draft.role != "supplement" {
        if let Err(e) = resolve_draft_portal(&state.db, &mut draft).await {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
    }
    if let Err(e) = draft.validate() {
        return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response();
    }
    match insert_interface(&state.db, &draft).await {
        Ok(id) => {
            state.refresh_playback_catalog().await;
            match interface_api_json(&state.db, id).await {
                Ok(item) => ApiResponse::success(item).into_response(),
                Err(e) => ApiResponse::<Value>::error(e).into_response(),
            }
        }
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// PATCH /api/iptv/interfaces/:id — update one interface (partial body).
pub async fn update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<InterfaceInput>,
) -> impl IntoResponse {
    let current = match get_interface(&state.db, id).await {
        Ok(v) => v,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, e)
                .into_response()
        }
    };
    let before = Draft::from_model(&current);
    let old_domain = effective_domain(&before, id);
    let mut merged = Draft::from_model(&current);
    if let Some(v) = input.name.as_ref() {
        merged.name = v.clone();
    }
    if let Some(v) = input.url.as_ref() {
        // Never write a masked placeholder back over the stored value.
        if v.trim() != REDACTED_FIELD {
            merged.url = v.clone();
        }
    }
    if let Some(v) = input.headers.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.headers = v.clone();
        }
    }
    if let Some(v) = input.encoding.as_ref() {
        merged.encoding = v.clone();
    }
    if let Some(v) = input.timeout_secs {
        merged.timeout_secs = v;
    }
    if let Some(v) = input.interval_min {
        merged.interval_min = v;
    }
    if let Some(v) = input.import_domain.as_ref() {
        merged.import_domain = v.clone();
    }
    if let Some(v) = input.tvg_id_field.as_ref() {
        merged.tvg_id_field = v.clone();
    }
    if let Some(v) = input.group_rule.as_ref() {
        merged.group_rule = v.clone();
    }
    if let Some(v) = input.group_title.as_ref() {
        merged.group_title = v.clone();
    }
    if let Some(v) = input.logo_template.as_ref() {
        merged.logo_template = v.clone();
    }
    if let Some(v) = input.catchup_template.as_ref() {
        merged.catchup_template = v.clone();
    }
    if let Some(v) = input.fcc_server.as_ref() {
        merged.fcc_server = v.clone();
    }
    if let Some(v) = input.region.as_ref() {
        merged.region = v.trim().to_ascii_uppercase();
    }
    if let Some(v) = input.service_region.as_ref() {
        merged.service_region = v.trim().to_ascii_uppercase();
    }
    if let Some(v) = input.portal_region.as_ref() {
        merged.portal_region = normalize_portal_region(v);
    }
    if let Some(v) = input.province_code.as_ref() {
        merged.province_code = v.trim().to_ascii_uppercase();
    }
    if let Some(v) = input.city_code.as_ref() {
        merged.city_code = v.trim().to_ascii_uppercase();
    }
    if let Some(v) = input.operator.as_ref() {
        merged.operator = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = input.line_id {
        merged.line_id = v;
    }
    if let Some(v) = input.role.as_ref() {
        merged.role = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = input.label_template.as_ref() {
        merged.label_template = v.clone();
    }
    if let Some(v) = input.fps_hd {
        merged.fps_hd = v;
    }
    if let Some(v) = input.fps_sd {
        merged.fps_sd = v;
    }
    if let Some(v) = input.replace_sources {
        merged.replace_sources = v;
    }
    if let Some(v) = input.auth_mode.as_ref() {
        merged.auth_mode = v.clone();
    }
    if let Some(v) = input.account.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.account = v.clone();
        }
    }
    // An empty password means "keep the stored one" so the console never has to
    // echo the secret back to the browser.
    if let Some(v) = input.password.as_ref() {
        if !v.is_empty() {
            merged.password = v.clone();
        }
    }
    if let Some(v) = input.stb_mac.as_ref() {
        // A masked placeholder or a malformed value must never replace the
        // stored MAC: an older console could echo back `••••••••` or a value
        // that belongs to another field (a password was observed in the wild),
        // which then broke every capture with `invalid_mac`. Keep the stored
        // value instead of writing the bad one.
        let v = v.trim();
        if !v.is_empty() && v != REDACTED_FIELD && is_valid_stb_mac(v) {
            merged.stb_mac = v.to_string();
        }
    }
    if let Some(v) = input.stb_sn.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.stb_sn = v.trim().to_string();
        }
    }
    if let Some(v) = input.stb_ip.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.stb_ip = v.trim().to_string();
        }
    }
    if let Some(v) = input.stb_type.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.stb_type = v.trim().to_string();
        }
    }
    if let Some(v) = input.stb_authenticator.as_ref() {
        if !v.trim().is_empty() && v.trim() != REDACTED_FIELD {
            merged.stb_authenticator = v.trim().to_string();
        }
    }
    if let Some(v) = input.eds_url.as_ref() {
        if v.trim() != REDACTED_FIELD {
            merged.eds_url = v.clone();
        }
    }
    if let Some(v) = input.bind_interface.as_ref() {
        merged.bind_interface = v.clone();
    }
    if let Some(v) = input.dns_server.as_ref() {
        merged.dns_server = v.clone();
    }
    if let Some(v) = input.seek_name.as_ref() {
        merged.seek_name = v.clone();
    }
    if let Some(v) = input.seek_end_name.as_ref() {
        merged.seek_end_name = v.clone();
    }
    if let Some(v) = input.seek_offset.as_ref() {
        merged.seek_offset = v.clone();
    }
    if let Some(v) = input.default_timezone.as_ref() {
        merged.default_timezone = v.clone();
    }
    // Older URL-only supplements may still have a blank service region. Treat
    // an update the same as creation so they join the account before FCC and
    // export selection are evaluated.
    if merged.role == "supplement" {
        if input
            .bind_interface
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "补全源清单必须走外部公网拉取，不能绑定抓取网卡（bind_interface 必须为空）"
                    .to_string(),
            )
            .into_response();
        }
        if input
            .dns_server
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "补全源清单必须走外部公网拉取，不能绑定门户 DNS（dns_server 必须为空）".to_string(),
            )
            .into_response();
        }
        // Legacy rows may still carry an inherited private NIC; never write it
        // back on save and let scope resolution refill only the line binding.
        merged.bind_interface.clear();
        merged.dns_server.clear();
    }
    if let Err(e) = resolve_supplement_scope(&state.db, &mut merged).await {
        return ApiResponse::<Value>::error(e).into_response();
    }
    if merged.role != "supplement" {
        if let Err(e) = resolve_draft_portal(&state.db, &mut merged).await {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
    }
    if let Err(e) = merged.validate() {
        return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response();
    }
    if let Err(e) = update_interface(&state.db, id, &merged).await {
        return ApiResponse::<Value>::error(e).into_response();
    }
    if let Some(enabled) = input.enabled {
        let _ =
            sqlx::query("UPDATE iptv_interfaces SET enabled = ?, updated_at_ms = ? WHERE id = ?")
                .bind(if enabled { 1i64 } else { 0i64 })
                .bind(now_ms())
                .bind(id)
                .execute(&state.db)
                .await;
    }
    let enabled_now = input.enabled.unwrap_or(current.enabled);
    let domain_changed = old_domain.trim().to_ascii_lowercase()
        != effective_domain(&merged, id).trim().to_ascii_lowercase();
    let region_changed = !before
        .region
        .trim()
        .eq_ignore_ascii_case(merged.region.trim());
    let service_region_changed =
        before.effective_service_region() != merged.effective_service_region();
    let role_changed = !before.role.eq_ignore_ascii_case(&merged.role);
    if (current.enabled && !enabled_now)
        || domain_changed
        || region_changed
        || service_region_changed
        || role_changed
    {
        if let Err(e) = super::handlers::release_interface_sources_for_role(
            &state,
            id,
            &before.role,
            &old_domain,
        )
        .await
        {
            return ApiResponse::<Value>::error(format!(
                "Interface updated but releasing its previous sources failed: {}",
                e
            ))
            .into_response();
        }
    }
    state.refresh_playback_catalog().await;
    match interface_api_json(&state.db, id).await {
        Ok(item) => ApiResponse::success(item).into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// DELETE /api/iptv/interfaces/:id
pub async fn delete(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> impl IntoResponse {
    let current = match get_interface(&state.db, id).await {
        Ok(v) => v,
        Err(_) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::NOT_FOUND,
                format!("IPTV interface {} not found", id),
            )
            .into_response()
        }
    };
    let domain = effective_domain(&Draft::from_model(&current), id);
    match sqlx::query("DELETE FROM iptv_interfaces WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
    {
        Ok(_) => {
            if let Err(e) = super::handlers::release_interface_sources_for_role(
                &state,
                id,
                &current.role,
                &domain,
            )
            .await
            {
                return ApiResponse::<Value>::error(format!(
                    "Interface deleted but releasing its sources failed: {}",
                    e
                ))
                .into_response();
            }
            state.refresh_playback_catalog().await;
            ApiResponse::success(json!({"deleted": id})).into_response()
        }
        Err(e) => ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
}

/// POST /api/iptv/interfaces/preview — capture without saving/binding.
async fn draft_for_preview(db: &sqlx::SqlitePool, input: &InterfaceInput) -> Result<Draft, String> {
    let mut draft = Draft::from_input(input);
    if let Some(id) = input.id.filter(|id| *id > 0) {
        let saved = Draft::from_model(&get_interface(db, id).await?);
        // A preview/auth-test request from an older client may omit the portal
        // profile; keep the stored region instead of silently reverting to gd.
        if input.portal_region.is_none() {
            draft.portal_region = saved.portal_region.clone();
        }
        if input.province_code.is_none() {
            draft.province_code = saved.province_code.clone();
        }
        if input.city_code.is_none() {
            draft.city_code = saved.city_code.clone();
        }
        if input.operator.is_none() {
            draft.operator = saved.operator.clone();
        }
        if input.line_id.is_none() {
            draft.line_id = saved.line_id;
        }
        for (field, stored) in [
            (&mut draft.url, saved.url),
            (&mut draft.account, saved.account),
            (&mut draft.password, saved.password),
            (&mut draft.stb_mac, saved.stb_mac),
            (&mut draft.stb_sn, saved.stb_sn),
            (&mut draft.stb_ip, saved.stb_ip),
            (&mut draft.stb_type, saved.stb_type),
            (&mut draft.stb_authenticator, saved.stb_authenticator),
            (&mut draft.eds_url, saved.eds_url),
            (&mut draft.headers, saved.headers),
        ] {
            if field.is_empty() {
                *field = stored;
            }
        }
    }
    Ok(draft)
}

pub async fn preview_draft(
    State(state): State<Arc<AppState>>,
    Json(input): Json<InterfaceInput>,
) -> impl IntoResponse {
    let mut draft = match draft_for_preview(&state.db, &input).await {
        Ok(d) => d,
        Err(e) => return ApiResponse::<Value>::error(e).into_response(),
    };
    if let Err(e) = resolve_supplement_scope(&state.db, &mut draft).await {
        return ApiResponse::<Value>::error(e).into_response();
    }
    if draft.role != "supplement" {
        if let Err(e) = resolve_draft_portal(&state.db, &mut draft).await {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
    }
    match capture(&state, &draft).await {
        Ok(cap) => ApiResponse::success(json!({
            "codec": cap.codec,
            "final_url": mask_url(&cap.final_url),
            "fcc_server": cap.fcc_server,
            "fcc_server_source": cap.fcc_source,
            "channels": cap.rows.len(),
            "preview": mask_preview_rows(&cap.rows),
            "m3u_text": mask_credentials_in_text(&cap.m3u),
            "catchup_preview": catchup_preview(&cap.rows),
        }))
        .into_response(),
        Err(e) => {
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

/// POST /api/iptv/interfaces/auth-test — run only the operator EDS handshake.
///
/// The console "测试鉴权" button uses this to verify account/password/MAC, the
/// EDS address and the egress interface before saving the interface: it returns
/// the handshake trace, the discovered EPG node and a channel sample.
pub async fn auth_test(
    State(state): State<Arc<AppState>>,
    Json(input): Json<InterfaceInput>,
) -> impl IntoResponse {
    let mut draft = match draft_for_preview(&state.db, &input).await {
        Ok(d) => d,
        Err(e) => return ApiResponse::<Value>::error(e).into_response(),
    };
    if draft.auth_mode != "eds" {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "auth-test 只适用于运营商鉴权（auth_mode = eds）",
        )
        .into_response();
    }
    if draft.role != "supplement" {
        if let Err(e) = resolve_draft_portal(&state.db, &mut draft).await {
            tracing::warn!(interface = %draft.name, error = %super::fetch_http::redact_query_in_text(&e), "iptv interface auth-test portal resolve failed");
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
    }
    tracing::info!(
        interface = %draft.name,
        role = %draft.role,
        auth_kind = %draft.auth_kind,
        portal_region = %draft.portal_region,
        "iptv interface auth-test start"
    );
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_JSON_INVENTORY {
        // Generic JSON inventory adapter: no account handshake; probe the
        // official channel inventory, one EPG pull and one official logo.
        if let Err(e) = draft.validate() {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        let portal_cfg = super::hunan_portal::HunanPortalConfig::from_value(&draft.profile_config);
        let started = std::time::Instant::now();
        return match super::hunan_portal::probe_with(&draft.auth_config(), &portal_cfg).await {
            Ok(p) => {
                let sample: Vec<Value> = p
                    .sample
                    .iter()
                    .map(|(name, channel_id, urls)| {
                        json!({"name": name, "channel_id": channel_id, "urls": urls})
                    })
                    .collect();
                ApiResponse::success(json!({
                    "ok": true,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "base_url": portal_cfg.base_url,
                    "final_url": portal_cfg.channels_url(),
                    "codec": "utf-8",
                    "bytes": p.bytes,
                    "channels": p.channels,
                    "sample": sample,
                    "notes": p.notes,
                    "epg_items": p.epg_items,
                    "epg_days": p.epg_days,
                    "logo_ok": p.logo_ok,
                }))
                .into_response()
            }
            Err(e) => {
                tracing::warn!("iptv interface auth-test failed (json inventory): {}", e);
                ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
            }
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_IPTVEPG_DES {
        if let Err(e) = draft.validate() {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        let started = std::time::Instant::now();
        let input = hainan_input(&draft);
        return match super::hainan_portal::HainanSession::open(&input).await {
            Ok(mut session) => match session.fetch_channels(&input).await {
                Ok(channels) => {
                    let sample: Vec<Value> = channels
                        .iter()
                        .take(10)
                        .map(|a| json!({"name": a.get("ChannelName"), "channel_id": a.get("ChannelID"), "urls": 1}))
                        .collect();
                    ApiResponse::success(json!({
                        "ok": true,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "base_url": input.config.epg_url,
                        "final_url": input.config.epg_url,
                        "codec": "utf-8",
                        "bytes": 0,
                        "channels": channels.len(),
                        "sample": sample,
                        "notes": ["海南 iptvepg 认证成功"],
                    }))
                    .into_response()
                }
                Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
            },
            Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_SH_SMG {
        if let Err(e) = draft.validate() {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        let started = std::time::Instant::now();
        let input = shanghai_input(&draft);
        return match super::shanghai_portal::ShanghaiSession::open(&input).await {
            Ok(mut session) => match session.fetch_channels(&input).await {
                Ok(channels) => {
                    let sample: Vec<Value> = channels
                        .iter()
                        .take(10)
                        .map(|a| json!({"name": a.get("ChannelName"), "channel_id": a.get("ChannelID"), "urls": 1}))
                        .collect();
                    ApiResponse::success(json!({
                        "ok": true,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "base_url": session.epg_base,
                        "final_url": session.epg_base,
                        "codec": "utf-8",
                        "bytes": 0,
                        "channels": channels.len(),
                        "sample": sample,
                        "notes": ["上海 SMG 两段认证成功"],
                    }))
                    .into_response()
                }
                Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
            },
            Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_HWCTC_3DES {
        if let Err(e) = draft.validate() {
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        let started = std::time::Instant::now();
        let input = hwctc_input(&draft);
        return match super::hwctc_portal::HwctcSession::open(&input).await {
            Ok(mut session) => match session.fetch_channels(&input).await {
                Ok(channels) => {
                    let sample: Vec<Value> = channels
                        .iter()
                        .take(10)
                        .map(|a| {
                            json!({
                                "name": a.get("ChannelName"),
                                "channel_id": a.get("ChannelID"),
                                "urls": a.get("ChannelURL").map(|u| u.split('|').count()).unwrap_or(0)
                            })
                        })
                        .collect();
                    ApiResponse::success(json!({
                        "ok": true,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "base_url": session.base_url,
                        "final_url": session.base_url,
                        "codec": "utf-8",
                        "bytes": 0,
                        "channels": channels.len(),
                        "sample": sample,
                        "notes": session.notes,
                    }))
                    .into_response()
                }
                Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
            },
            Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_DECLARATIVE_FLOW {
        let started = std::time::Instant::now();
        let input = flow_input(&draft);
        return match super::declarative_flow::fetch_channels(&input).await {
            Ok(result) => {
                let sample: Vec<Value> = result
                    .rows
                    .iter()
                    .take(10)
                    .map(|a| {
                        json!({
                            "name": a.get("ChannelName"),
                            "channel_id": a.get("ChannelID"),
                            "urls": a.get("ChannelURL").map(|u| u.split('|').count()).unwrap_or(0)
                        })
                    })
                    .collect();
                tracing::info!(
                    interface = %draft.name,
                    channels = result.rows.len(),
                    bytes = result.bytes,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "iptv interface auth-test succeeded (declarative_flow)"
                );
                ApiResponse::success(json!({
                    "ok": true,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "base_url": result.final_url,
                    "final_url": result.final_url,
                    "codec": "utf-8",
                    "bytes": result.bytes,
                    "channels": result.rows.len(),
                    "sample": sample,
                    "notes": result.notes,
                }))
                .into_response()
            }
            Err(e) => {
                tracing::warn!(interface = %draft.name, error = %super::fetch_http::redact_query_in_text(&e), "iptv interface auth-test failed (declarative_flow)");
                ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
            }
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_NOAUTH_JSON {
        let started = std::time::Instant::now();
        let input = noauth_input(&draft);
        return match super::noauth_portal::fetch_channels(&input).await {
            Ok(result) => {
                let sample: Vec<Value> = result
                    .rows
                    .iter()
                    .take(10)
                    .map(|a| {
                        json!({
                            "name": a.get("ChannelName"),
                            "channel_id": a.get("ChannelID"),
                            "urls": a.get("ChannelURL").map(|u| u.split('|').count()).unwrap_or(0)
                        })
                    })
                    .collect();
                ApiResponse::success(json!({
                    "ok": true,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "base_url": result.final_url,
                    "final_url": result.final_url,
                    "codec": "utf-8",
                    "bytes": result.bytes,
                    "channels": result.rows.len(),
                    "sample": sample,
                    "notes": result.notes,
                }))
                .into_response()
            }
            Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_PORTAL_LOGIN {
        let started = std::time::Instant::now();
        let input = portal_login_input(&draft);
        return match super::portal_login::PortalLoginSession::open(&input).await {
            Ok(mut session) => match session.fetch_channels(&input).await {
                Ok(channels) => {
                    let sample: Vec<Value> = channels
                        .iter()
                        .take(10)
                        .map(|a| {
                            json!({
                                "name": a.get("ChannelName"),
                                "channel_id": a.get("ChannelID"),
                                "urls": a.get("ChannelURL").map(|u| u.split('|').count()).unwrap_or(0)
                            })
                        })
                        .collect();
                    ApiResponse::success(json!({
                        "ok": true,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "base_url": session.base_url,
                        "final_url": session.base_url,
                        "codec": "utf-8",
                        "bytes": 0,
                        "channels": channels.len(),
                        "sample": sample,
                        "notes": session.notes,
                    }))
                    .into_response()
                }
                Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
            },
            Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
        };
    }
    if draft.auth_kind == super::portal_profiles::AUTH_KIND_EPG_ONLY {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "EPG-only 档案不支持频道抓取/鉴权测试；请在 EPG provider 中配置 XMLTV 地址",
        )
        .into_response();
    }
    if draft.account.trim().is_empty()
        || draft.password.is_empty()
        || draft.stb_mac.trim().is_empty()
    {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::BAD_REQUEST,
            "IPTV 账号 / 密码 / STB MAC 均必填",
        )
        .into_response();
    }
    let started = std::time::Instant::now();
    match super::auth::fetch_channel_page(&draft.auth_config()).await {
        Ok(page) => {
            let (text, codec) =
                decode_body(&page.body, page.content_type.as_deref(), &draft.encoding);
            let channels = parse_portal_channels(&text);
            let sample: Vec<Value> = channels
                .iter()
                .take(10)
                .map(|attrs| {
                    json!({
                        "name": attrs.get("ChannelName"),
                        "channel_id": attrs.get("ChannelID"),
                        "urls": attrs
                            .get("ChannelURL")
                            .map(|u| u.split('|').filter(|s| !s.trim().is_empty()).count())
                            .unwrap_or(0),
                    })
                })
                .collect();
            tracing::info!(
                interface = %draft.name,
                auth_kind = %draft.auth_kind,
                channels = channels.len(),
                bytes = page.body.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "iptv interface auth-test succeeded"
            );
            ApiResponse::success(json!({
                "ok": true,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "base_url": page.base_url,
                "final_url": page.final_url,
                "codec": codec,
                "bytes": page.body.len(),
                "channels": channels.len(),
                "sample": sample,
                "notes": page.notes,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::warn!(interface = %draft.name, auth_kind = %draft.auth_kind, error = %super::fetch_http::redact_query_in_text(&e), "iptv interface auth-test failed");
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

/// Manual capture/preview and the scheduler share this per-interface claim so
/// two snapshots for one owner can never interleave their apply/status writes.
static REFRESHES_IN_FLIGHT: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();

struct RefreshClaim {
    id: i64,
}

impl Drop for RefreshClaim {
    fn drop(&mut self) {
        if let Some(active) = REFRESHES_IN_FLIGHT.get() {
            if let Ok(mut active) = active.lock() {
                active.remove(&self.id);
            }
        }
    }
}

fn claim_refresh(id: i64) -> Option<RefreshClaim> {
    let active = REFRESHES_IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()));
    let mut active = active.lock().ok()?;
    if active.insert(id) {
        Some(RefreshClaim { id })
    } else {
        None
    }
}

/// POST /api/iptv/interfaces/:id/fetch?apply=1 — capture (and optionally import).
pub async fn fetch_one(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let model = match get_interface(&state.db, id).await {
        Ok(v) => v,
        Err(e) => {
            return ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, e)
                .into_response()
        }
    };
    let _refresh_claim = match claim_refresh(id) {
        Some(claim) => claim,
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::CONFLICT,
                "interface refresh already in progress".to_string(),
            )
            .into_response()
        }
    };
    let apply = matches!(q.get("apply").map(|s| s.as_str()), Some("1") | Some("true"));
    // `replace=0` keeps the legacy append-only merge (useful for debugging);
    // the default follows the interface setting.
    let replace = match q.get("replace").map(|s| s.as_str()) {
        Some("1") | Some("true") => true,
        Some("0") | Some("false") => false,
        _ => model.replace_sources,
    };
    let mut draft = Draft::from_model(&model);
    if draft.role != "supplement" {
        if let Err(e) = resolve_draft_portal(&state.db, &mut draft).await {
            let _ = update_fetch_result(&state.db, id, false, false, &e, "", 0).await;
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
        let _ = persist_resolved_location(&state.db, id, &draft).await;
    } else if let Err(e) = resolve_supplement_scope(&state.db, &mut draft).await {
        let _ = update_fetch_result(&state.db, id, false, false, &e, "", 0).await;
        return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
            .into_response();
    } else {
        let _ = persist_resolved_location(&state.db, id, &draft).await;
    }
    // A supplementary snapshot is always replaced as a unit on apply; the
    // debugging `replace=0` override belongs to generated official playlists.
    let replace = replace || draft.role == "supplement";
    let cap = match capture(&state, &draft).await {
        Ok(c) => c,
        Err(e) => {
            // The console shows the error inline, but a failure that only ever
            // lived in a 5-minute API response cannot be reconstructed later.
            tracing::warn!(
                "iptv interface {} ({}) capture failed: {}",
                id,
                model.name,
                e
            );
            let _ = update_fetch_result(&state.db, id, false, false, &e, "", 0).await;
            return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e)
                .into_response();
        }
    };
    // Persist the detected FCC server so the console can show/edit it and the
    // next playback needs no re-detection. `manual` interfaces keep their value.
    let stored_fcc = persist_detected_fcc(&state.db, id, &cap.fcc_server, cap.fcc_source).await;
    if !apply {
        let summary = format!("captured {} channels", cap.rows.len());
        let _ = update_fetch_result(
            &state.db,
            id,
            true,
            false,
            "",
            &summary,
            cap.rows.len() as i64,
        )
        .await;
        return ApiResponse::success(json!({
            "applied": false,
            "codec": cap.codec,
            "final_url": mask_url(&cap.final_url),
            "fcc_server": cap.fcc_server,
            "fcc_server_source": cap.fcc_source,
            "fcc_server_stored": stored_fcc,
            "channels": cap.rows.len(),
            "preview": mask_preview_rows(&cap.rows),
            "m3u_text": mask_credentials_in_text(&cap.m3u),
        }))
        .into_response();
    }
    let domain = effective_domain(&draft, id);
    match apply_playlist(&state, &cap.m3u, id, &domain, replace, &draft).await
    {
        Ok(import_result) => {
            let summary = truncate(&format!("import: {}", import_result), 2000);
            let _ = update_fetch_result(
                &state.db,
                id,
                true,
                true,
                "",
                &summary,
                cap.rows.len() as i64,
            )
            .await;
            // Source capture and operator EPG are one sync unit: after an
            // official portal refresh applies, immediately queue the operator
            // EPG provider in the background (third-party XMLTV stays as the
            // fallback pass in the same EPG round order).
            let epg_sync = if draft.role == "official" && draft.auth_mode == "eds" {
                super::epg_operator::sync_after_source_update(&state, id).await
            } else {
                json!({"started": false, "reason": "not an official EDS interface"})
            };
            ApiResponse::success(json!({
                "applied": true,
                "replace": replace,
                "domain": domain,
                "codec": cap.codec,
                "final_url": mask_url(&cap.final_url),
                "fcc_server": cap.fcc_server,
                "fcc_server_source": cap.fcc_source,
                "fcc_server_stored": stored_fcc,
                "channels": cap.rows.len(),
                "preview": mask_preview_rows(&cap.rows),
                "import": import_result,
                "epg_sync": epg_sync,
            }))
            .into_response()
        }
        Err(e) => {
            let _ = update_fetch_result(&state.db, id, false, false, &e, "", 0).await;
            ApiResponse::<Value>::error(e).into_response()
        }
    }
}

// ============================================================================
// Background auto-refresh
// ============================================================================

static SCHED_RUNNING: AtomicBool = AtomicBool::new(false);

/// Spawn the auto-refresh loop (called once from `main.rs`, like the EPG
/// scheduler). Every poll it checks each enabled interface whose
/// `interval_min` has elapsed and re-captures + re-imports it.
pub fn start(state: Arc<AppState>) {
    tokio::spawn(async move {
        tracing::info!(
            "iptv interface capture scheduler started (poll {}s)",
            SCHED_POLL_MS / 1000
        );
        loop {
            sleep_ms(SCHED_POLL_MS).await;
            if SCHED_RUNNING.swap(true, Ordering::Relaxed) {
                continue;
            }
            let result = run_due(&state).await;
            SCHED_RUNNING.store(false, Ordering::Relaxed);
            if let Err(e) = result {
                tracing::warn!("iptv interface capture poll failed: {}", e);
            }
        }
    });
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn run_due(state: &Arc<AppState>) -> Result<(), String> {
    let items = list_interfaces(&state.db).await?;
    for item in items {
        if !item.enabled || item.interval_min <= 0 {
            continue;
        }
        let due = match item.last_fetch_at_ms {
            None => true,
            Some(last) => now_ms() - last >= item.interval_min.saturating_mul(60_000),
        };
        if !due {
            continue;
        }
        let Some(_refresh_claim) = claim_refresh(item.id) else {
            tracing::info!(
                "iptv interface {} refresh already in progress; skipping",
                item.id
            );
            continue;
        };
        let mut draft = Draft::from_model(&item);
        if draft.role != "supplement" {
            if let Err(e) = resolve_draft_portal(&state.db, &mut draft).await {
                tracing::warn!("iptv interface {} portal profile unavailable: {}", item.id, e);
                let _ = update_fetch_result(&state.db, item.id, false, false, &e, "", 0).await;
                continue;
            }
            let _ = persist_resolved_location(&state.db, item.id, &draft).await;
        } else if let Err(e) = resolve_supplement_scope(&state.db, &mut draft).await {
            tracing::warn!("iptv interface {} supplement scope unavailable: {}", item.id, e);
            let _ = update_fetch_result(&state.db, item.id, false, false, &e, "", 0).await;
            continue;
        } else {
            let _ = persist_resolved_location(&state.db, item.id, &draft).await;
        }
        tracing::info!("iptv interface {} ({}) auto-refresh", item.id, item.name);
        let cap = match capture(&state, &draft).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("iptv interface {} capture failed: {}", item.id, e);
                let _ = update_fetch_result(&state.db, item.id, false, false, &e, "", 0).await;
                continue;
            }
        };
        let domain = effective_domain(&draft, item.id);
        let _ = persist_detected_fcc(&state.db, item.id, &cap.fcc_server, cap.fcc_source).await;
        match apply_playlist(state, &cap.m3u, item.id, &domain, draft.replace_sources, &draft).await
        {
            Ok(import_result) => {
                let summary = truncate(&format!("auto: {}", import_result), 2000);
                let _ = update_fetch_result(
                    &state.db,
                    item.id,
                    true,
                    true,
                    "",
                    &summary,
                    cap.rows.len() as i64,
                )
                .await;
                if draft.role == "official" && draft.auth_mode == "eds" {
                    let _ = super::epg_operator::sync_after_source_update(state, item.id).await;
                }
            }
            Err(e) => {
                tracing::warn!("iptv interface {} import failed: {}", item.id, e);
                let _ = update_fetch_result(&state.db, item.id, false, false, &e, "", 0).await;
            }
        }
    }
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// P1-4: portal fields map to the explicit catch-up declaration and keep
    /// the operator's own window (before the 7-day export floor).
    #[test]
    fn catchup_declaration_reads_portal_fields() {
        let attrs = |pairs: &[(&str, &str)]| -> ChannelAttrs {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(catchup_declaration(&attrs(&[])), (None, None));
        assert_eq!(
            catchup_declaration(&attrs(&[("TimeShift", "0")])),
            (Some(false), None)
        );
        assert_eq!(
            catchup_declaration(&attrs(&[("TimeShift", "1")])),
            (Some(true), None)
        );
        assert_eq!(
            catchup_declaration(&attrs(&[("TimeShift", "1"), ("TimeShiftLength", "259200")])),
            (Some(true), Some(3))
        );
        // A TimeShiftURL or a positive length proves capability even without TimeShift.
        assert_eq!(
            catchup_declaration(&attrs(&[(
                "TimeShiftURL",
                "rtsp://gw/replay?playseek=${(b)}-${(e)}"
            )])),
            (Some(true), None)
        );
        assert_eq!(
            catchup_declaration(&attrs(&[("TimeShiftLength", "604800")])),
            (Some(true), Some(7))
        );
        // Garbage length is ignored, not a capability.
        assert_eq!(
            catchup_declaration(&attrs(&[("TimeShiftLength", "abc")])),
            (None, None)
        );
    }

    /// P1-3: a bad template must fail on save instead of at playback time.
    #[test]
    fn catchup_template_validation_accepts_and_rejects() {
        for ok in [
            "",
            "{url}?playseek={b}-{e}",
            "{url}",
            "?playseek={b}-{e}",
            "&starttime={b}&endtime={e}",
            "playseek={b}-{e}",
            "http://gw/play?start={b}&end={e}",
            "http://gw/http/10.0.0.5:8080/live?accountinfo=abc&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}",
            "rtsp://gw/live?playseek=${(b)YYYYMMDDHHmmss}-${(e)YYYYMMDDHHmmss}",
        ] {
            assert!(validate_catchup_template(ok).is_ok(), "should accept: {ok}");
        }
        // `{url}&…` would render `http://host/live&playseek=…` (no query): the
        // console hint used to suggest this; it is now rejected with that hint.
        for bad in [
            "{url}&playseek={b}-{e}",
            "{url}?seek={x}",
            "{url}?playseek=${(b)yyyyMMddHHmmss}",
            "${(e)yyyyMMddHHmmss}",
            "{b}",
            "http://",
            "http://gw/a x?playseek={b}",
            "http://gw/a?playseek={\n}",
            "ftp://gw/play?seek={b}{e}",
            "{url",
        ] {
            assert!(
                validate_catchup_template(bad).is_err(),
                "should reject: {bad:?}"
            );
        }
        let msg = validate_catchup_template("{url}&playseek={b}-{e}").unwrap_err();
        assert!(msg.contains("? 开头"), "{msg}");
    }

    /// P1-3 red line: previews must never leak credentials from upstream URLs.
    #[test]
    fn catchup_preview_masks_credentials_and_fills_the_sample_window() {
        assert_eq!(
            mask_url(
                "http://10.0.0.5:8080/a.m3u8?accountinfo=SECRET&x=1&token=abc&playseek=${(b)yyyy}"
            ),
            "http://10.0.0.5:8080/a.m3u8?accountinfo=***&x=1&token=***&playseek=${(b)yyyy}"
        );
        assert_eq!(
            mask_url("http://user:pass@10.0.0.5:8080/a?Password=p&PWD=q&keep=2"),
            "http://***@10.0.0.5:8080/a?Password=***&PWD=***&keep=2"
        );
        assert_eq!(mask_url("http://10.0.0.5:8080/a"), "http://10.0.0.5:8080/a");

        let rows = vec![json!({
            "name": "CCTV-1",
            "catchup_source": "http://gw/http/10.0.0.5:8080/live.smil?accountinfo=TOPSECRET&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}",
            "catchup_days": 7,
        })];
        let p = catchup_preview(&rows);
        let json_text = p.to_string();
        assert!(
            !json_text.contains("TOPSECRET"),
            "credential leaked: {json_text}"
        );
        assert_eq!(p["days"], 7);
        assert_eq!(p["parameter_only"], false);
        assert_eq!(
            p["template"],
            "http://gw/http/10.0.0.5:8080/live.smil?accountinfo=***&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}"
        );
        assert_eq!(
            p["exported"],
            "http://<engine>/http/gw:80/http/10.0.0.5:8080/live.smil?accountinfo=***&playseek=20261223080000-20261224080000"
        );
        assert_eq!(
            p["upstream"],
            "http://gw/http/10.0.0.5:8080/live.smil?accountinfo=***&playseek=20261223080000-20261224080000"
        );

        // A parameter-only template reports append mode; no catchup source = null.
        let rows = vec![
            json!({"name": "x", "catchup_source": "?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}"}),
        ];
        let p = catchup_preview(&rows);
        assert_eq!(p["parameter_only"], true);
        assert!(p["exported"]
            .as_str()
            .unwrap()
            .starts_with("?playseek=20261223080000-20261224080000"));
        assert!(catchup_preview(&[json!({"name": "no-timeshift"})]).is_null());
    }

    /// P1-3 red line: every preview surface (rows, M3U text, final URL) masks
    /// operator credentials, not only the catchup_preview object.
    #[test]
    fn preview_rows_and_m3u_text_mask_credentials() {
        let m3u = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"CCTV1\" catchup=\"default\" catchup-source=\"http://gw/http/10.0.0.5:8080/live?accountinfo=SECRET123&playseek=${(b)yyyy}\",CCTV-1\n",
            "http://10.0.0.5:8080/live?accountinfo=SECRET123&mode=1\n",
            "http://user:pass@10.0.0.6/secret.m3u8?token=ABC\n"
        );
        let masked = mask_credentials_in_text(m3u);
        assert!(!masked.contains("SECRET123"), "{masked}");
        assert!(!masked.contains("pass@"), "{masked}");
        assert!(!masked.contains("ABC"), "{masked}");
        assert!(
            masked.contains("accountinfo=***&playseek=${(b)yyyy}"),
            "{masked}"
        );
        assert!(
            masked.contains("http://***@10.0.0.6/secret.m3u8?token=***"),
            "{masked}"
        );

        let rows = vec![json!({
            "name": "CCTV-1",
            "sources": ["rtp://239.1.1.1:5146", "http://10.0.0.5:8080/live?accountinfo=SECRET123"],
            "catchup_source": "http://10.0.0.5:8080/live?accountinfo=SECRET123&playseek=${(b)yyyy}",
            "source_tags": ["组播-HD-50fps"],
        })];
        let out = serde_json::to_string(&mask_preview_rows(&rows)).unwrap();
        assert!(!out.contains("SECRET123"), "{out}");
        assert!(out.contains("accountinfo=***&playseek=${(b)yyyy}"), "{out}");
        assert!(out.contains("组播-HD-50fps"), "{out}");
    }

    const SAMPLE: &str = concat!(
        "Authentication.CTCSetConfig('Channel','ChannelID=\"1\",ChannelName=\"CCTV-1综合\",",
        "UserChannelID=\"1\",ChannelURL=\"igmp://239.77.0.86:5146|rtsp://183.59.168.166/PLTV/88/1.smil\",",
        "TimeShift=\"1\",TimeShiftLength=\"259200\",TimeShiftURL=\"rtsp://183.59.168.166/PLTV/88/1.smil?mode=1\",",
        "ChannelType=\"1\",IsHDChannel=\"1\",FCCEnable=\"0\",FCCIP=\"\",FCCPort=\"\",FCCType=\"\"');\n",
        "Authentication.CTCSetConfig('Channel','ChannelID=\"2\",ChannelName=\"广东卫视\",",
        "ChannelURL=\"igmp://239.77.0.90:5146\",TimeShift=\"0\",IsHDChannel=\"1\"');\n",
        "Authentication.CTCSetConfig('FCCServer','FCCServerIP=\"183.59.168.166\",FCCServerPort=\"8027\"');\n"
    );

    fn draft() -> Draft {
        Draft {
            name: "test".into(),
            url: "http://portal.example/getchannellist".into(),
            headers: String::new(),
            encoding: "auto".into(),
            timeout_secs: 10,
            interval_min: 0,
            enabled: true,
            import_domain: String::new(),
            tvg_id_field: "name".into(),
            group_rule: "auto".into(),
            group_title: String::new(),
            logo_template: String::new(),
            catchup_template: String::new(),
            fcc_server: String::new(),
            region: String::new(),
            service_region: String::new(),
            portal_region: "gd".into(),
            province_code: String::new(),
            city_code: String::new(),
            operator: String::new(),
            line_id: 0,
            multicast_interface: String::new(),
            fcc_interface: String::new(),
            auth_kind: "eds_oauth_des3".into(),
            profile_config: json!({}),
            role: "official".into(),
            auth_mode: "simple".into(),
            account: String::new(),
            password: String::new(),
            stb_mac: String::new(),
            stb_sn: String::new(),
            stb_ip: String::new(),
            stb_type: String::new(),
            stb_authenticator: String::new(),
            eds_url: String::new(),
            bind_interface: String::new(),
            dns_server: String::new(),
            seek_name: String::new(),
            seek_end_name: String::new(),
            seek_offset: String::new(),
            default_timezone: String::new(),
            label_template: DEFAULT_LABEL_TEMPLATE.into(),
            fps_hd: 50,
            fps_sd: 25,
            replace_sources: true,
        }
    }

    #[tokio::test]
    async fn regional_interface_roundtrips_through_additive_schema() {
        let path = std::env::temp_dir().join(format!(
            "omni-region-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let mut d = draft();
        d.region = "hz".into();
        d.service_region = "dg".into();
        let id = insert_interface(&pool, &d).await.unwrap();
        let stored = get_interface(&pool, id).await.unwrap();
        assert_eq!(stored.region, "HZ");
        assert_eq!(stored.service_region, "DG");
        assert_eq!(stored.role, "official");
        // Default portal profile for an existing/legacy row stays Guangdong.
        assert_eq!(stored.portal_region, "gd");
        assert_eq!(stored.to_json()["portal_region"], "gd");
        d.portal_region = "hn".into();
        update_interface(&pool, id, &d).await.unwrap();
        let stored = get_interface(&pool, id).await.unwrap();
        assert_eq!(stored.portal_region, "hn");
        assert_eq!(stored.to_json()["portal_region"], "hn");
        d.portal_region = "gd".into();
        assert_eq!(stored.to_json()["region"], "HZ");
        assert_eq!(stored.to_json()["service_region"], "DG");
        assert_eq!(stored.to_json()["role"], "official");
        d.role = "supplement".into();
        d.region = "sz".into();
        d.service_region = String::new();
        update_interface(&pool, id, &d).await.unwrap();
        let stored = get_interface(&pool, id).await.unwrap();
        assert_eq!(stored.region, "SZ");
        assert_eq!(stored.service_region, "");
        assert_eq!(stored.to_json()["service_region"], "");
        assert_eq!(Draft::from_model(&stored).effective_service_region(), "SZ");
        assert_eq!(stored.role, "supplement");
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    /// P1-2: interface seek profile columns round-trip through create/update,
    /// empty values mean inherit (None in SeekProfile), and bad values are
    /// rejected before anything is stored.
    #[tokio::test]
    async fn interface_seek_profile_roundtrips_and_validates() {
        let path = std::env::temp_dir().join(format!(
            "omni-seek-profile-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let mut d = draft();
        d.enabled = false;
        d.seek_name = "starttime".into();
        d.seek_end_name = "endtime".into();
        d.seek_offset = "-60".into();
        d.default_timezone = "UTC+8".into();
        assert!(d.validate().is_ok(), "{:?}", d.validate());
        let id = insert_interface(&pool, &d).await.unwrap();
        let stored = get_interface(&pool, id).await.unwrap();
        assert_eq!(stored.seek_name, "starttime");
        assert_eq!(stored.seek_end_name, "endtime");
        assert_eq!(stored.seek_offset, "-60");
        assert_eq!(stored.default_timezone, "UTC+8");
        let j = stored.to_json();
        assert_eq!(j["seek_name"], "starttime");
        assert_eq!(j["default_timezone"], "UTC+8");
        let p = seek_profile_for_interface(&pool, id)
            .await
            .expect("profile");
        assert_eq!(p.name.as_deref(), Some("starttime"));
        assert_eq!(p.end_name.as_deref(), Some("endtime"));
        assert_eq!(p.offset.as_deref(), Some("-60"));
        assert_eq!(p.default_timezone.as_deref(), Some("UTC+8"));

        // Clearing a column = inherit it again.
        d.seek_name = String::new();
        d.seek_offset = String::new();
        update_interface(&pool, id, &d).await.unwrap();
        let p = seek_profile_for_interface(&pool, id)
            .await
            .expect("profile");
        assert_eq!(p.name, None);
        assert_eq!(p.offset, None);
        assert_eq!(p.end_name.as_deref(), Some("endtime"));
        assert!(seek_profile_for_interface(&pool, 999_999).await.is_none());

        for (name, end, offset, tz) in [
            ("bad name", "endtime", "", ""),
            ("starttime", "bad end", "", ""),
            ("starttime", "", "abc", ""),
            ("starttime", "", "1,2,3", ""),
            ("starttime", "", "", "Asia/Shanghai"),
        ] {
            let mut bad = draft();
            bad.seek_name = name.into();
            bad.seek_end_name = end.into();
            bad.seek_offset = offset.into();
            bad.default_timezone = tz.into();
            assert!(
                bad.validate().is_err(),
                "{name}/{end}/{offset}/{tz} accepted"
            );
        }
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn url_only_supplement_inherits_only_an_unambiguous_official_service_region() {
        let path = std::env::temp_dir().join(format!(
            "omni-inherit-region-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();

        let mut official = draft();
        official.service_region = "dg".into();
        let official_id = insert_interface(&pool, &official).await.unwrap();
        let official = get_interface(&pool, official_id).await.unwrap();

        let mut supplement = draft();
        supplement.role = "supplement".into();
        supplement.url = "http://lists.example/guangdong-local.m3u".into();
        insert_interface(&pool, &supplement).await.unwrap();
        // A supplement must bind a line; validate() rejects an unbound one.
        assert!(supplement.validate().is_err());
        supplement.line_id = 1;
        assert!(supplement.validate().is_ok());
        assert_eq!(supplement.effective_service_region(), "");

        let items = list_interfaces(&pool).await.unwrap();
        assert_eq!(
            inherited_official_service_region(&items).as_deref(),
            Some("DG")
        );

        // A second account with a different service region makes inheritance
        // ambiguous; a global/untagged official account is simply ignored.
        let mut other = draft();
        other.service_region = "SZ".into();
        let other_id = insert_interface(&pool, &other).await.unwrap();
        let mut items = list_interfaces(&pool).await.unwrap();
        assert_eq!(inherited_official_service_region(&items), None);
        let mut untagged = draft();
        untagged.service_region.clear();
        insert_interface(&pool, &untagged).await.unwrap();
        items = list_interfaces(&pool).await.unwrap();
        assert_eq!(inherited_official_service_region(&items), None);
        // Keep the official account in the check above relevant to this test.
        assert!(items.iter().any(|i| i.id == other_id));
        assert!(items.iter().any(|i| i.id == official_id));

        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn changing_service_region_releases_account_sources() {
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-service-region-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        crate::portal_profiles::seed_builtins(&state.db).await.unwrap();
        let line = crate::portal_profiles::upsert_line(
            &state.db,
            crate::portal_profiles::LineInput {
                line_key: Some("GD-441900-telecom-city".into()),
                name: Some("东莞电信".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                profile_id: Some("gd".into()),
                interface: Some("pppoe-IPTV".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let mut account = draft();
        account.role = "supplement".into();
        account.region = "hz".into();
        account.service_region = "dg".into();
        account.operator = "telecom".into();
        account.portal_region = "gd".into();
        account.province_code = "GD".into();
        account.city_code = "441900".into();
        account.line_id = line.id;
        let id = insert_interface(&state.db, &account).await.unwrap();
        let playlist =
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\nrtp://239.1.1.1:5140\n";
        apply_playlist(
            &state,
            playlist,
            id,
            &effective_domain(&account, id),
            true,
            &account,
        )
        .await
        .unwrap();
        let sources: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        let saved: Value = serde_json::from_str(&sources[0].0).unwrap();
        assert_eq!(saved[0]["owner"], format!("interface:{id}"));
        assert_eq!(saved[0]["region"], "HZ");
        assert_eq!(saved[0]["service_region"], "DG");
        assert_eq!(saved[0]["operator"], "telecom");
        assert_eq!(saved[0]["profile_id"], "gd");
        assert_eq!(saved[0]["province_code"], "GD");
        assert_eq!(saved[0]["city_code"], "441900");
        assert_eq!(saved[0]["interface_id"], id);

        let response = update(
            State(state.clone()),
            Path(id),
            Json(InterfaceInput {
                service_region: Some("fs".into()),
                ..InterfaceInput::default()
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let stored = get_interface(&state.db, id).await.unwrap();
        assert_eq!(stored.service_region, "FS");
        assert_eq!(stored.region, "HZ");
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert!(
            remaining
                .iter()
                .all(|(json,)| serde_json::from_str::<Vec<Value>>(json).unwrap().is_empty()),
            "changing the account's exports retracts its old sources until the next import"
        );

        let updated = Draft::from_model(&stored);
        apply_playlist(
            &state,
            playlist,
            id,
            &effective_domain(&updated, id),
            true,
            &updated,
        )
        .await
        .unwrap();
        let sources: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        let saved: Value = serde_json::from_str(&sources[0].0).unwrap();
        assert_eq!(saved[0]["region"], "HZ");
        assert_eq!(saved[0]["service_region"], "FS");

        let response = update(
            State(state.clone()),
            Path(id),
            Json(InterfaceInput {
                name: Some("renamed".into()),
                ..InterfaceInput::default()
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let stored = get_interface(&state.db, id).await.unwrap();
        assert_eq!(stored.service_region, "FS");
        assert_eq!(stored.name, "renamed");
        let sources: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&sources[0].0)
                .unwrap()
                .len(),
            1,
            "an unrelated PATCH keeps the account's imported sources"
        );

        state.db.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn supplement_resolves_operator_and_line_from_official_or_explicit_line() {
        let path = std::env::temp_dir().join(format!(
            "omni-supp-scope-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        crate::portal_profiles::seed_builtins(&pool).await.unwrap();
        let line = crate::portal_profiles::upsert_line(
            &pool,
            crate::portal_profiles::LineInput {
                line_key: Some("GD-441900-telecom-city".into()),
                name: Some("东莞电信".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                profile_id: Some("gd".into()),
                interface: Some("pppoe-IPTV".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let mut official = draft();
        official.operator = "telecom".into();
        official.portal_region = "gd".into();
        official.province_code = "GD".into();
        official.city_code = "441900".into();
        official.service_region = "DG".into();
        official.line_id = line.id;
        insert_interface(&pool, &official).await.unwrap();

        // URL-only supplement inherits operator/line/location from the sole official.
        let mut supp = draft();
        supp.role = "supplement".into();
        supp.url = "http://lists.example/local.m3u".into();
        supp.service_region = "DG".into();
        resolve_supplement_scope(&pool, &mut supp).await.unwrap();
        assert_eq!(supp.operator, "telecom");
        assert_eq!(supp.line_id, line.id);
        assert_eq!(supp.province_code, "GD");
        assert_eq!(supp.city_code, "441900");
        assert_eq!(supp.portal_region, "gd");
        // External fetch: never inherit the line's private portal NIC/DNS.
        assert!(supp.bind_interface.is_empty());
        assert!(supp.dns_server.is_empty());

        // Explicit line works even without an official account.
        let mut explicit = draft();
        explicit.role = "supplement".into();
        explicit.url = "http://lists.example/local2.m3u".into();
        explicit.line_id = line.id;
        resolve_supplement_scope(&pool, &mut explicit).await.unwrap();
        assert_eq!(explicit.operator, "telecom");
        assert_eq!(explicit.line_id, line.id);
        assert!(explicit.bind_interface.is_empty());
        assert!(explicit.dns_server.is_empty());

        // No resolvable line -> the supplement is rejected instead of becoming
        // an unbound source that could fall back to the global NIC.
        let mut unbound = draft();
        unbound.role = "supplement".into();
        unbound.url = "http://lists.example/unbound.m3u".into();
        unbound.service_region = "ZZ".into();
        assert!(resolve_supplement_scope(&pool, &mut unbound)
            .await
            .unwrap_err()
            .contains("必须绑定运营商线路"));

        // A bound line without any playback egress NIC is rejected too.
        let empty_line = crate::portal_profiles::upsert_line(
            &pool,
            crate::portal_profiles::LineInput {
                line_key: Some("GD-441900-mobile-city".into()),
                name: Some("东莞移动".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("mobile".into()),
                level: Some("city".into()),
                profile_id: Some("gd".into()),
                portal_interface: Some("pppoe-IPTV".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let mut no_nic = draft();
        no_nic.role = "supplement".into();
        no_nic.url = "http://lists.example/nonic.m3u".into();
        no_nic.line_id = empty_line.id;
        assert!(resolve_supplement_scope(&pool, &mut no_nic)
            .await
            .unwrap_err()
            .contains("缺少播放用"));

        // Explicit operator conflicting with the line is rejected.
        let mut bad = draft();
        bad.role = "supplement".into();
        bad.url = "http://lists.example/local3.m3u".into();
        bad.operator = "mobile".into();
        bad.line_id = line.id;
        assert!(resolve_supplement_scope(&pool, &mut bad)
            .await
            .unwrap_err()
            .contains("不一致"));

        // Two operators in the same service region require an explicit choice.
        let mut mobile_official = draft();
        mobile_official.operator = "mobile".into();
        mobile_official.portal_region = "gd".into();
        mobile_official.province_code = "GD".into();
        mobile_official.city_code = "441900".into();
        mobile_official.service_region = "DG".into();
        insert_interface(&pool, &mobile_official).await.unwrap();
        let mut ambiguous = draft();
        ambiguous.role = "supplement".into();
        ambiguous.url = "http://lists.example/local4.m3u".into();
        ambiguous.service_region = "DG".into();
        assert!(resolve_supplement_scope(&pool, &mut ambiguous)
            .await
            .unwrap_err()
            .contains("多个运营商"));

        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn supplement_interface_is_a_regional_m3u_snapshot() {
        let default = Draft::from_input(&InterfaceInput::default());
        assert_eq!(default.role, "official");

        let input: InterfaceInput = serde_json::from_value(json!({
            "role": " Supplement ",
            "region": "hz",
            "service_region": "dg",
            "url": "http://lists.example/huizhou.m3u",
            "auth_mode": "simple",
            "replace_sources": true,
            "line_id": 1
        }))
        .unwrap();
        let draft = Draft::from_input(&input);
        assert_eq!(draft.role, "supplement");
        assert_eq!(draft.region, "HZ");
        assert_eq!(draft.service_region, "DG");
        assert_eq!(draft.effective_service_region(), "DG");
        assert!(draft.validate().is_ok());
        let mut inherited = draft.clone();
        inherited.service_region.clear();
        assert_eq!(inherited.effective_service_region(), "HZ");
        let mut bad_service_region = draft.clone();
        bad_service_region.service_region = "bad region".into();
        assert!(bad_service_region
            .validate()
            .unwrap_err()
            .contains("service_region"));

        let mut eds = draft.clone();
        eds.auth_mode = "eds".into();
        assert!(eds.validate().unwrap_err().contains("simple"));
        let mut global = draft.clone();
        global.region.clear();
        global.service_region.clear();
        // URL-only supplements need no region: they inherit a sole official
        // account's service region on create, or stay global when ambiguous.
        assert!(global.validate().is_ok());
        assert_eq!(global.effective_service_region(), "");
        let mut append = draft.clone();
        append.replace_sources = false;
        assert!(append.validate().unwrap_err().contains("replace"));
        let unknown = Draft::from_input(&InterfaceInput {
            role: Some("admin".into()),
            ..InterfaceInput::default()
        });
        assert!(unknown.validate().unwrap_err().contains("role"));
    }

    #[test]
    fn supplement_source_urls_drop_legacy_egress_hints() {
        assert_eq!(
            normalize_supplement_source_url("rtp://pppoe-IPTV@239.1.2.3:5146?fcc=203.0.113.1:8027&fcc_iface=pppoe-IPTV"),
            "rtp://239.1.2.3:5146?fcc=203.0.113.1:8027"
        );
        assert_eq!(
            normalize_supplement_source_url("udp://eth9@239.1.2.3:5146?fcc_iface=eth9"),
            "udp://239.1.2.3:5146"
        );
        assert_eq!(
            normalize_supplement_source_url("rtp://239.1.2.3:5146?fcc=203.0.113.1:8027"),
            "rtp://239.1.2.3:5146?fcc=203.0.113.1:8027"
        );
        // Non-multicast URLs are untouched.
        assert_eq!(
            normalize_supplement_source_url("http://user@example/live.m3u8"),
            "http://user@example/live.m3u8"
        );
    }

    #[test]
    fn supplement_capture_preserves_original_urls_attributes_and_fcc() {
        let raw = concat!(
            "\u{feff}#EXTM3U x-tvg-url=\"http://epg.example/e.xml\"\n",
            "#EXTINF:-1 tvg-id=\"gz\" tvg-name=\"广州综合\" group-title=\"广州\" ",
            "tvg-logo=\"http://logo.example/gz.png\" catchup=\"append\" ",
            "catchup-source=\"http://cdn.example/play?start={b},end={e}\" catchup-days=\"7\" ",
            "vendor-private=\"keep me\",广州综合\n",
            "http://cdn.example/live/gz?token=a%20b&quality=hd\n",
            "#EXTINF:-1 tvg-id=\"hz\" tvg-name=\"惠州综合\" group-title=\"IPTV-广东地方台\" ",
            "tvg-logo=\"http://logo.example/hz.png\" catchup=\"append\" ",
            "catchup-source=\"http://cdn.example/play?start={b},end={e}\" catchup-days=\"7\" ",
            "vendor-private=\"keep me\",惠州综合\n",
            "rtp://239.1.2.3:5146?fcc=203.0.113.9:8027\n",
            "#EXTINF:-1 tvg-id=\"dg\" group-title=\"IPTV-广东地方台\",东莞新闻综合高清\n",
            "http://cdn.example/live/dg?token=x%20y\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" group-title=\"IPTV-央视\",CCTV-1综合\n",
            "rtp://239.1.2.4:5146\n"
        );
        let expected = concat!(
            "#EXTM3U x-tvg-url=\"http://epg.example/e.xml\"\n",
            "#EXTINF:-1 tvg-id=\"gz\" tvg-name=\"广州综合\" group-title=\"地方台\" ",
            "tvg-logo=\"http://logo.example/gz.png\" catchup=\"append\" ",
            "catchup-source=\"http://cdn.example/play?start={b},end={e}\" catchup-days=\"7\" ",
            "vendor-private=\"keep me\",广州综合\n",
            "http://cdn.example/live/gz?token=a%20b&quality=hd\n",
            "#EXTINF:-1 tvg-id=\"hz\" tvg-name=\"惠州综合\" group-title=\"地方台\" ",
            "tvg-logo=\"http://logo.example/hz.png\" catchup=\"append\" ",
            "catchup-source=\"http://cdn.example/play?start={b},end={e}\" catchup-days=\"7\" ",
            "vendor-private=\"keep me\",惠州综合\n",
            "rtp://239.1.2.3:5146?fcc=203.0.113.9:8027\n",
            "#EXTINF:-1 tvg-id=\"dg\" group-title=\"地方台\",东莞新闻综合\n",
            "http://cdn.example/live/dg?token=x%20y\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" group-title=\"央视\",CCTV-1综合\n",
            "rtp://239.1.2.4:5146\n"
        );
        let captured = supplement_capture(
            raw.to_string(),
            "utf-8".into(),
            "http://lists.example/hz.m3u".into(),
            "",
            "",
        )
        .unwrap();
        assert_eq!(captured.m3u, expected);
        assert!(captured.m3u.contains("vendor-private=\"keep me\""));
        assert_eq!(captured.rows.len(), 4);
        assert_eq!(captured.rows[0]["name"], "广州综合");
        assert_eq!(captured.rows[0]["tvg_id"], "gz");
        assert_eq!(captured.rows[0]["group"], "地方台");
        assert_eq!(captured.rows[0]["logo"], "http://logo.example/gz.png");
        assert_eq!(
            captured.rows[0]["sources"][0],
            "http://cdn.example/live/gz?token=a%20b&quality=hd"
        );
        assert_eq!(captured.rows[1]["name"], "惠州综合");
        assert_eq!(captured.rows[1]["tvg_id"], "hz");
        assert_eq!(captured.rows[1]["group"], "地方台");
        assert_eq!(captured.rows[1]["logo"], "http://logo.example/hz.png");
        assert_eq!(
            captured.rows[1]["sources"][0],
            "rtp://239.1.2.3:5146?fcc=203.0.113.9:8027"
        );
        assert_eq!(
            captured.rows[1]["catchup_source"],
            "http://cdn.example/play?start={b},end={e}"
        );
        assert_eq!(captured.rows[1]["catchup_days"], 7);
        assert_eq!(captured.rows[2]["name"], "东莞新闻综合");
        assert_eq!(captured.rows[2]["group"], "地方台");
        assert_eq!(
            captured.rows[2]["sources"][0],
            "http://cdn.example/live/dg?token=x%20y"
        );
        assert_eq!(captured.rows[3]["name"], "CCTV-1综合");
        assert_eq!(captured.rows[3]["group"], "央视");
        assert_eq!(captured.rows[3]["sources"][0], "rtp://239.1.2.4:5146");
        assert!(captured.m3u.contains("广州综合"));
        assert!(captured.m3u.contains("CCTV-1综合"));
        assert!(captured.m3u.contains("vendor-private=\"keep me\""));
        assert!(captured.fcc_server.is_none());
        assert!(captured.fcc_source.is_empty());

        let html = supplement_capture(
            "<html>not a playlist</html>".into(),
            "utf-8".into(),
            String::new(),
            "",
            "",
        );
        assert!(html.unwrap_err().contains("#EXTM3U"));
        let empty = supplement_capture("#EXTM3U\n".into(), "utf-8".into(), String::new(), "", "");
        assert!(empty.unwrap_err().contains("no playable entries"));
        let only_ungrouped = supplement_capture(
            "#EXTM3U\n#EXTINF:-1 group-title=\"\",广东IPTV广告\nhttp://example/ad\n#EXTINF:-1,无分组推广\nhttp://example/promo\n".into(),
            "utf-8".into(),
            String::new(),
            "",
            "",
        );
        assert!(only_ungrouped
            .unwrap_err()
            .contains("non-empty group-title"));
    }

    #[test]
    fn supplement_capture_regroups_all_categorized_sources_without_a_group_whitelist() {
        let raw = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 group-title=\"IPTV-广州电视台\",广州综合高清\nhttp://example/gz\n",
            "#EXTINF:-1 group-title=\"IPTV-深圳电视台\",深圳都市频道高清\nrtp://239.1.2.5:5146\n",
            "#EXTINF:-1 group-title=\"IPTV-卫视\",湖南卫视\nhttp://example/hn\n",
            "#EXTINF:-1 group-title=\"IPTV-央视\",CCTV-5\nhttp://example/cctv5\n",
            "#EXTINF:-1 group-title=\"IPTV-央视\",CCTV-5+\nhttp://example/cctv5plus\n",
            "#EXTINF:-1 group-title=\"IPTV-付费频道\",睛彩竞技高清\nhttp://example/sports\n",
            "#EXTINF:-1 group-title=\"IPTV-高清频道\",广东4K宽色域\nhttp://example/4k\n",
            "#EXTINF:-1 group-title=\"\",广东IPTV广告\nhttp://example/ad\n",
            "#EXTINF:-1,无分组推广\nhttp://example/promo\n"
        );
        let captured =
            supplement_capture(raw.into(), "utf-8".into(), String::new(), "", "").unwrap();
        let groups: Vec<&str> = captured
            .rows
            .iter()
            .map(|row| row["group"].as_str().unwrap())
            .collect();
        assert_eq!(
            groups,
            [
                "地方台",
                "地方台",
                "卫视",
                "央视",
                "央视",
                "体育频道",
                "4K频道"
            ]
        );
        assert_eq!(captured.rows.len(), 7);
        assert!(captured.rows.iter().any(|row| row["name"] == "CCTV-5"));
        assert!(captured.rows.iter().any(|row| row["name"] == "CCTV-5+"));
        assert!(!captured.m3u.contains("广东IPTV广告"));
        assert!(!captured.m3u.contains("无分组推广"));
    }

    #[test]
    fn supplement_capture_stamps_only_multicast_urls_without_an_explicit_fcc() {
        let raw = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 group-title=\"IPTV-广东地方台\",惠州综合\n",
            "rtp://239.1.2.3:5146\n",
            "#EXTINF:-1 group-title=\"IPTV-广东地方台\",广州综合\n",
            "rtp://239.1.2.4:5146?fcc=203.0.113.9:8027&quality=hd\n",
            "#EXTINF:-1 group-title=\"IPTV-广东地方台\",东莞综合\n",
            "http://cdn.example/live/dg?token=x%20y&quality=hd\n",
            "#EXTINF:-1 group-title=\"IPTV-广东地方台\",深圳都市\n",
            "http://cdn.example/live/sz?fcc=198.51.100.7:8027&token=z\n"
        );
        let inherited = supplement_capture(
            raw.to_string(),
            "utf-8".into(),
            String::new(),
            "183.59.168.166:8027",
            "official",
        )
        .unwrap();
        assert_eq!(inherited.fcc_server.as_deref(), Some("183.59.168.166:8027"));
        assert_eq!(inherited.fcc_source, "official");
        assert_eq!(
            inherited.rows[0]["sources"][0],
            "rtp://239.1.2.3:5146?fcc=183.59.168.166:8027"
        );
        // A source-specific FCC parameter wins over the inherited operator one.
        assert_eq!(
            inherited.rows[1]["sources"][0],
            "rtp://239.1.2.4:5146?fcc=203.0.113.9:8027&quality=hd"
        );
        // HTTP unicast URLs never get an FCC parameter, even when they already
        // contain an fcc query item and were therefore also not rewritten.
        assert_eq!(
            inherited.rows[2]["sources"][0],
            "http://cdn.example/live/dg?token=x%20y&quality=hd"
        );
        assert_eq!(
            inherited.rows[3]["sources"][0],
            "http://cdn.example/live/sz?fcc=198.51.100.7:8027&token=z"
        );
        assert!(inherited
            .m3u
            .contains("rtp://239.1.2.3:5146?fcc=183.59.168.166:8027"));
        assert!(inherited
            .m3u
            .contains("http://cdn.example/live/dg?token=x%20y&quality=hd"));

        // An explicitly configured supplement server is stamped as manual, not
        // labelled as inherited from the operator source.
        let manual = supplement_capture(
            "#EXTM3U\n#EXTINF:-1 group-title=\"IPTV-广东地方台\",惠州综合\nrtp://239.1.2.3:5146\n"
                .into(),
            "utf-8".into(),
            String::new(),
            "203.0.113.1:8027",
            "manual",
        )
        .unwrap();
        assert_eq!(manual.fcc_server.as_deref(), Some("203.0.113.1:8027"));
        assert_eq!(manual.fcc_source, "manual");
        assert_eq!(
            manual.rows[0]["sources"][0],
            "rtp://239.1.2.3:5146?fcc=203.0.113.1:8027"
        );
    }

    #[test]
    fn capture_fcc_policy_lets_official_follow_portal_announcements() {
        // Official: portal announcement wins over a stale stored value.
        let (fcc, src) = pick_capture_fcc(
            "official",
            "124.232.149.47:15970",
            Some("203.0.113.9:8027".into()),
            Some("198.51.100.1:8027".into()),
        );
        assert_eq!(fcc.as_deref(), Some("203.0.113.9:8027"));
        assert_eq!(src, "portal");
        // Official without an announcement keeps the stored value, then derived.
        let (fcc, src) = pick_capture_fcc(
            "official",
            "124.232.149.47:15970",
            None,
            Some("198.51.100.1:8027".into()),
        );
        assert_eq!(fcc.as_deref(), Some("124.232.149.47:15970"));
        assert_eq!(src, "manual");
        let (fcc, src) = pick_capture_fcc("official", "", None, Some("198.51.100.1:8027".into()));
        assert_eq!(fcc.as_deref(), Some("198.51.100.1:8027"));
        assert_eq!(src, "derived");
        // Supplement: explicit manual value still wins over an announcement.
        let (fcc, src) = pick_capture_fcc(
            "supplement",
            "203.0.113.1:8027",
            Some("203.0.113.9:8027".into()),
            None,
        );
        assert_eq!(fcc.as_deref(), Some("203.0.113.1:8027"));
        assert_eq!(src, "manual");
    }

    #[tokio::test]
    async fn portal_fcc_update_overwrites_stored_value_but_derived_only_fills_empty() {
        let pool = omni_core_logic::database::create_pool(
            &omni_core_logic::database::DatabaseConfig::sqlite(":memory:"),
        )
        .await
        .unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO iptv_interfaces (name, role, fcc_server, updated_at_ms)
             VALUES ('off', 'official', '124.232.149.47:15970', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let id = 1i64;
        // A portal announcement replaces the stored value (auto-update).
        assert!(
            persist_detected_fcc(&pool, id, &Some("203.0.113.9:8027".into()), "portal").await
        );
        let stored: String = sqlx::query_scalar("SELECT fcc_server FROM iptv_interfaces WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "203.0.113.9:8027");
        // Same value again is a no-op; derived never overwrites a stored value.
        assert!(
            !persist_detected_fcc(&pool, id, &Some("203.0.113.9:8027".into()), "portal").await
        );
        assert!(
            !persist_detected_fcc(&pool, id, &Some("198.51.100.1:8027".into()), "derived").await
        );
        assert!(!persist_detected_fcc(&pool, id, &Some("198.51.100.1:8027".into()), "manual").await);
        let stored: String = sqlx::query_scalar("SELECT fcc_server FROM iptv_interfaces WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "203.0.113.9:8027");
        pool.close().await;
    }

    #[test]
    fn supplement_fcc_follows_only_unambiguous_enabled_officials_in_the_same_service_region() {
        let official = |enabled: bool, service_region: &str, fcc: &str| IptvInterface {
            enabled,
            role: "official".into(),
            service_region: service_region.into(),
            fcc_server: fcc.into(),
            ..Default::default()
        };
        let draft = |fcc: &str, service_region: &str| Draft {
            role: "supplement".into(),
            fcc_server: fcc.into(),
            service_region: service_region.into(),
            ..Draft::from_model(&IptvInterface::default())
        };
        let dg = official(true, "DG", "183.59.168.166:8027");
        let other_region = official(true, "SZ", "198.51.100.7:8027");
        let disabled = official(false, "DG", "203.0.113.9:8027");

        let (fcc, source) = supplement_fcc(
            &draft("", "DG"),
            &[dg.clone(), other_region.clone(), disabled.clone()],
        );
        assert_eq!(fcc.as_deref(), Some("183.59.168.166:8027"));
        assert_eq!(source, "official");

        // Explicit manual configuration wins without consulting another account.
        let (fcc, source) = supplement_fcc(&draft("203.0.113.1:8027", "DG"), &[dg.clone()]);
        assert_eq!(fcc.as_deref(), Some("203.0.113.1:8027"));
        assert_eq!(source, "manual");

        // Missing/global region, no matching official, and conflicting operator
        // announcements never guess an FCC endpoint.
        for (manual, region, items) in [
            ("", "", vec![dg.clone()]),
            ("", "HZ", vec![dg.clone(), other_region.clone()]),
            ("", "DG", vec![disabled, other_region.clone()]),
            (
                "",
                "DG",
                vec![dg.clone(), official(true, "DG", "203.0.113.9:8027")],
            ),
        ] {
            let (fcc, source) = supplement_fcc(&draft(manual, region), &items);
            assert_eq!(fcc, None, "region={region}, manual={manual}");
            assert!(source.is_empty());
        }
    }

    #[test]
    fn supplement_logo_templates_follow_manual_then_unambiguous_official() {
        let official = |enabled: bool, service_region: &str, template: &str| IptvInterface {
            enabled,
            role: "official".into(),
            service_region: service_region.into(),
            logo_template: template.into(),
            ..Default::default()
        };
        let draft = |template: &str, service_region: &str| Draft {
            role: "supplement".into(),
            logo_template: template.into(),
            service_region: service_region.into(),
            ..Draft::from_model(&IptvInterface::default())
        };
        let dg = official(true, "DG", "https://icons.example/{id}.png");
        let other_region = official(true, "SZ", "https://other.example/{id}.png");
        let disabled = official(false, "DG", "https://disabled.example/{id}.png");

        // The sole enabled official template of the same service region is inherited.
        let (manual, inherited) = supplement_logo_templates(
            &draft("", "DG"),
            &[dg.clone(), other_region.clone(), disabled.clone()],
        );
        assert!(manual.is_empty());
        assert_eq!(inherited, "https://icons.example/{id}.png");

        // An explicit template on the supplement wins without consulting others.
        let (manual, inherited) =
            supplement_logo_templates(&draft("https://own.example/{id}.png", "DG"), &[dg.clone()]);
        assert_eq!(manual, "https://own.example/{id}.png");
        assert!(inherited.is_empty());

        // Missing/global region, no matching official and conflicting templates
        // never guess an artwork library.
        for (template, region, items) in [
            ("", "", vec![dg.clone()]),
            ("", "HZ", vec![dg.clone(), other_region.clone()]),
            ("", "DG", vec![disabled, other_region.clone()]),
            (
                "",
                "DG",
                vec![
                    dg.clone(),
                    official(true, "DG", "https://second.example/{id}.png"),
                ],
            ),
        ] {
            let (manual, inherited) = supplement_logo_templates(&draft(template, region), &items);
            assert!(manual.is_empty(), "region={region}, template={template}");
            assert!(inherited.is_empty(), "region={region}, template={template}");
        }
    }

    #[test]
    fn supplement_capture_logos_rank_manual_then_playlist_then_inherited() {
        let playlist = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"CCTV1\" tvg-logo=\"http://playlist/cctv1.png\" group-title=\"央视\",CCTV-1\n\
rtp://239.1.1.1:9000\n\
#EXTINF:-1 tvg-id=\"HUNAN1\" group-title=\"地方\",湖南卫视\n\
rtp://239.1.1.2:9000\n";
        let logos = |manual: &str, inherited: &str| {
            let captured = supplement_capture_with_logos(
                playlist.into(),
                "utf-8".into(),
                String::new(),
                "",
                "",
                manual,
                inherited,
            )
            .unwrap();
            captured
                .rows
                .iter()
                .map(|row| {
                    row.get("logo")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect::<Vec<_>>()
        };

        // Nothing configured: only the playlist's own tvg-logo survives.
        assert_eq!(logos("", ""), vec!["http://playlist/cctv1.png", ""]);
        // An inherited template only fills the entry that carries no tvg-logo.
        assert_eq!(
            logos("", "https://icons.example/{id}.png"),
            vec![
                "http://playlist/cctv1.png".to_string(),
                "https://icons.example/HUNAN1.png".to_string(),
            ]
        );
        // An explicit template overrides the playlist artwork as well.
        assert_eq!(
            logos(
                "https://own.example/{id}.png",
                "https://icons.example/{id}.png"
            ),
            vec![
                "https://own.example/CCTV1.png".to_string(),
                "https://own.example/HUNAN1.png".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn refresh_status_keeps_last_applied_snapshot_across_failures_and_previews() {
        let path = std::env::temp_dir().join(format!(
            "omni-refresh-status-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let id = insert_interface(&pool, &draft()).await.unwrap();

        // A preview updates only the latest-attempt fields.
        update_fetch_result(&pool, id, true, false, "", "captured 2 channels", 2)
            .await
            .unwrap();
        let preview = get_interface(&pool, id).await.unwrap();
        assert_eq!(preview.last_fetch_ok, Some(true));
        assert_eq!(preview.last_fetch_summary, "captured 2 channels");
        assert_eq!(preview.last_fetch_channels, 2);
        assert_eq!(preview.last_success_at_ms, None);
        assert!(preview.last_success_summary.is_empty());
        assert_eq!(preview.last_success_channels, 0);

        update_fetch_result(&pool, id, true, true, "", "import: added 2 channels", 2)
            .await
            .unwrap();
        let applied = get_interface(&pool, id).await.unwrap();
        let published_at = applied
            .last_success_at_ms
            .expect("applied import timestamp");
        assert_eq!(applied.last_fetch_ok, Some(true));
        assert_eq!(applied.last_success_summary, "import: added 2 channels");
        assert_eq!(applied.last_success_channels, 2);

        // A later failure is visible as the latest attempt, but the committed
        // snapshot metadata remains intact.
        update_fetch_result(&pool, id, false, false, "portal unavailable", "", 0)
            .await
            .unwrap();
        let failed = get_interface(&pool, id).await.unwrap();
        assert_eq!(failed.last_fetch_ok, Some(false));
        assert_eq!(failed.last_fetch_error, "portal unavailable");
        assert_eq!(failed.last_fetch_channels, 0);
        assert_eq!(failed.last_success_at_ms, Some(published_at));
        assert_eq!(failed.last_success_summary, "import: added 2 channels");
        assert_eq!(failed.last_success_channels, 2);
        assert_eq!(
            failed.to_json()["last_success_at_ms"],
            serde_json::json!(published_at)
        );

        // A successful preview after a failure still must not rewrite the
        // last-applied snapshot.
        update_fetch_result(&pool, id, true, false, "", "captured 5 channels", 5)
            .await
            .unwrap();
        let preview_again = get_interface(&pool, id).await.unwrap();
        assert_eq!(preview_again.last_fetch_summary, "captured 5 channels");
        assert_eq!(preview_again.last_success_at_ms, Some(published_at));
        assert_eq!(preview_again.last_success_channels, 2);

        tokio::time::sleep(Duration::from_millis(2)).await;
        update_fetch_result(&pool, id, true, true, "", "auto: replaced channels", 5)
            .await
            .unwrap();
        let applied_again = get_interface(&pool, id).await.unwrap();
        assert!(applied_again.last_success_at_ms.unwrap() > published_at);
        assert_eq!(
            applied_again.last_success_summary,
            "auto: replaced channels"
        );
        assert_eq!(applied_again.last_success_channels, 5);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn refresh_claim_is_exclusive_per_interface_and_released_on_drop() {
        let id = i64::MAX - 7;
        let first = claim_refresh(id).expect("first refresh should start");
        assert!(claim_refresh(id).is_none());
        let other = claim_refresh(id - 1).expect("another interface is independent");
        drop(first);
        let again = claim_refresh(id).expect("claim should be released with its guard");
        drop(other);
        drop(again);
    }

    #[test]
    fn parses_portal_channels_and_fcc() {
        let channels = parse_portal_channels(SAMPLE);
        assert_eq!(channels.len(), 2);
        assert_eq!(
            channels[0].get("ChannelName").map(|s| s.as_str()),
            Some("CCTV-1综合")
        );
        assert_eq!(
            channels[0].get("IsHDChannel").map(|s| s.as_str()),
            Some("1")
        );
        assert_eq!(
            parse_portal_fcc_server(SAMPLE).as_deref(),
            Some("183.59.168.166:8027")
        );
    }

    /// Guangdong-class portals spell the FCC server three different ways; all
    /// of them must be recognised, and an empty pair must not produce ":".
    #[test]
    fn detects_fcc_server_in_every_portal_dialect() {
        // Huawei STB inventory: per-channel `ChannelFCCIP`/`ChannelFCCPort`.
        let inventory = "Authentication.CTCSetConfig('Channel','ChannelName=\"x\",\
             ChannelURL=\"igmp://239.1.1.1:1\",ChannelFCCIP=\"10.1.1.1\",ChannelFCCPort=\"9000\"');";
        assert_eq!(
            parse_portal_fcc_server(inventory).as_deref(),
            Some("10.1.1.1:9000")
        );
        // Portal-wide pair, quoted with spaces around `=`.
        assert_eq!(
            parse_portal_fcc_server(r#"x.FCCServerIP = "1.2.3.4"; x.FCCServerPort="8027";"#)
                .as_deref(),
            Some("1.2.3.4:8027")
        );
        // Whole thing as one CTCSetConfig value.
        assert_eq!(
            parse_portal_fcc_server("CTCSetConfig('FCCServer','183.59.168.166:8027');").as_deref(),
            Some("183.59.168.166:8027")
        );
        // Nothing announced / blank pairs.
        assert_eq!(parse_portal_fcc_server("no fcc here"), None);
        assert_eq!(
            parse_portal_fcc_server("FCCServerIP=\"\";FCCServerPort=\"\";"),
            None
        );
        // The real Guangdong dialect: FCC fields exist but are all empty.
        let guangdong = SAMPLE.replace(
            "FCCEnable=\"0\",FCCIP=\"\",FCCPort=\"\"",
            "FCCEnable=\"\",FCCIP=\"\",FCCPort=\"\"",
        );
        assert_eq!(
            parse_portal_fcc_server(&guangdong).as_deref(),
            Some("183.59.168.166:8027")
        );
    }

    /// No announcement at all: derive the FCC host from the unicast media
    /// server (`rtsp://183.59.168.166/…` → `183.59.168.166:8027`), which is the
    /// fallback that makes Guangdong capture produce FCC URLs.
    #[test]
    fn derives_fcc_from_the_media_host_when_not_announced() {
        let channels = vec![
            HashMap::from([
                ("ChannelName".to_string(), "A".to_string()),
                (
                    "ChannelURL".to_string(),
                    "igmp://239.1.1.1:5146|rtsp://183.59.168.166/PLTV/1.smil".to_string(),
                ),
            ]),
            HashMap::from([
                ("ChannelName".to_string(), "B".to_string()),
                (
                    "ChannelURL".to_string(),
                    "rtsp://10.2.3.4:5548/PLTV/2.smil".to_string(),
                ),
            ]),
        ];
        assert_eq!(
            derive_fcc_from_media_host(&channels).as_deref(),
            Some("183.59.168.166:8027")
        );
        // No rtsp source at all → nothing to derive.
        let multicast_only = vec![HashMap::from([(
            "ChannelURL".to_string(),
            "igmp://239.1.1.1:5146".to_string(),
        )])];
        assert_eq!(derive_fcc_from_media_host(&multicast_only), None);
    }

    #[test]
    fn fcc_labels_are_validated_and_stamped_onto_multicast_urls() {
        assert_eq!(
            normalize_fcc_label(" 183.59.168.166:8027 ").unwrap(),
            "183.59.168.166:8027"
        );
        assert_eq!(normalize_fcc_label("").unwrap(), "");
        assert!(normalize_fcc_label("183.59.168.166").is_err());
        assert!(normalize_fcc_label("183.59.168.166:0").is_err());
        assert!(normalize_fcc_label("183.59.168.166:8027/x").is_err());

        // Append when missing, replace when present, drop when cleared.
        assert_eq!(
            stamp_fcc_in_url("rtp://239.77.0.86:5146", "183.59.168.166:8027"),
            "rtp://239.77.0.86:5146?fcc=183.59.168.166:8027"
        );
        assert_eq!(
            stamp_fcc_in_url(
                "rtp://239.77.0.86:5146?fcc=1.2.3.4:8027&x=1",
                "183.59.168.166:8027"
            ),
            "rtp://239.77.0.86:5146?x=1&fcc=183.59.168.166:8027"
        );
        assert_eq!(
            stamp_fcc_in_url("rtp://239.77.0.86:5146?fcc=1.2.3.4:8027", ""),
            "rtp://239.77.0.86:5146"
        );
        // Unicast URLs are never touched.
        assert_eq!(
            stamp_fcc_in_url("rtsp://183.59.168.166/PLTV/1.smil", "1.2.3.4:8027"),
            "rtsp://183.59.168.166/PLTV/1.smil"
        );
        assert_eq!(
            fcc_from_url("rtp://239.77.0.86:5146?fcc=183.59.168.166:8027").as_deref(),
            Some("183.59.168.166:8027")
        );
        assert_eq!(fcc_from_url("rtp://239.77.0.86:5146"), None);
    }

    #[test]
    fn builds_grouped_playlist_with_catchup() {
        let channels = parse_portal_channels(SAMPLE);
        let (m3u, rows) = build_playlist(&channels, &draft(), &HashMap::new());
        assert_eq!(rows.len(), 2);
        assert!(m3u.starts_with("#EXTM3U"));
        assert!(m3u.contains("group-title=\"央视\""));
        assert!(m3u.contains("group-title=\"卫视\""));
        assert!(m3u.contains("catchup=\"default\""));
        assert!(m3u.contains("catchup-days=\"7\""));
        assert!(m3u.contains("rtp://239.77.0.86:5146"));
        // CCTV-1 has two sources, 广东卫视 one.
        assert_eq!(m3u.matches("#EXTINF").count(), 3);
    }

    #[test]
    fn catchup_goes_on_unicast_and_fcc_is_appended() {
        let channels = parse_portal_channels(SAMPLE);
        let mut d = draft();
        d.fcc_server = "183.59.168.166:8027".into();
        let (m3u, _) = build_playlist(&channels, &d, &HashMap::new());
        let rtp_line = m3u
            .lines()
            .find(|l| l.contains("rtp://239.77.0.86:5146"))
            .unwrap();
        assert!(rtp_line.ends_with("?fcc=183.59.168.166:8027"));
        let extinf_with_catchup = m3u
            .lines()
            .filter(|l| l.starts_with("#EXTINF") && l.contains("catchup"));
        assert_eq!(extinf_with_catchup.count(), 1);
    }

    /// Every generated line carries a quality tag: `组播-HD` for the multicast
    /// source of an HD channel, `单播-HD` for its unicast twin; 4K names
    /// classify as UHD. The tail is mode + class only — the captured data has
    /// no frame rate.
    #[test]
    fn quality_tags_ride_on_every_generated_line() {
        let channels = parse_portal_channels(SAMPLE);
        let (m3u, rows) = build_playlist(&channels, &draft(), &HashMap::new());
        // CCTV-1综合: multicast + unicast, both HD.
        assert!(m3u.contains("tag=\"组播-HD\""), "{m3u}");
        assert!(m3u.contains("tag=\"单播-HD\""), "{m3u}");
        assert_eq!(rows[0]["quality"], "HD");
        assert_eq!(rows[0]["source_tags"][0], "组播-HD");
        assert_eq!(rows[0]["source_tags"][1], "单播-HD");
        // Two source rows: every source line is tagged.
        assert_eq!(m3u.matches(" tag=\"").count(), 3);

        // 4K → UHD; a custom template and fps values are honoured.
        let mut d = draft();
        d.label_template = "{qname}-{fps}".into();
        d.fps_hd = 60;
        d.fps_sd = 30;
        let mut ch = ChannelAttrs::new();
        ch.insert("ChannelName".into(), "CCTV-4K超高清".into());
        ch.insert("ChannelURL".into(), "igmp://239.77.0.174:5146".into());
        ch.insert("IsHDChannel".into(), "1".into());
        let (m3u, rows) = build_playlist(&[ch], &d, &HashMap::new());
        assert!(m3u.contains("tag=\"超高清-60\""), "{m3u}");
        assert_eq!(rows[0]["quality"], "UHD");

        let mut sd = ChannelAttrs::new();
        sd.insert("ChannelName".into(), "CCTV-7军事农业".into());
        sd.insert("ChannelURL".into(), "igmp://239.0.1.7:5146".into());
        sd.insert("IsHDChannel".into(), "0".into());
        let (m3u, _) = build_playlist(&[sd], &d, &HashMap::new());
        assert!(m3u.contains("tag=\"标清-30\""), "{m3u}");
    }

    /// An interface stored before the frame rate was dropped still carries the
    /// legacy default template; it must render the current default tail.
    #[test]
    fn a_legacy_default_template_renders_the_current_default() {
        let channels = parse_portal_channels(SAMPLE);
        let mut d = draft();
        d.label_template = LEGACY_LABEL_TEMPLATE.into();
        let (m3u, rows) = build_playlist(&channels, &d, &HashMap::new());
        assert!(m3u.contains("tag=\"组播-HD\""), "{m3u}");
        assert!(!m3u.contains("fps\""), "{m3u}");
        assert_eq!(rows[0]["source_tags"][0], "组播-HD");
    }

    #[test]
    fn decodes_gbk_body() {
        // "频道" in GBK.
        let bytes = [0xC6, 0xB5, 0xB5, 0xC0];
        let (text, codec) = decode_body(&bytes, None, "gbk");
        assert_eq!(text, "频道");
        assert_eq!(codec, "gbk");
        let (utf8, _) = decode_body("频道".as_bytes(), Some("text/html; charset=UTF-8"), "auto");
        assert_eq!(utf8, "频道");
    }

    #[test]
    fn auto_group_heuristic() {
        assert_eq!(auto_group("CCTV-1综合"), "央视");
        // CGTN joins the 央视 block and `sort_channels` appends it after CCTV.
        assert_eq!(auto_group("CGTN"), "央视");
        assert_eq!(auto_group("CGTN英语"), "央视");
        assert_eq!(auto_group("湖南卫视"), "卫视");
        assert_eq!(auto_group("广东卫视4K"), "4K频道");
        assert_eq!(auto_group("CCTV-16 4K"), "4K频道");
        assert_eq!(auto_group("CCTV-4K"), "4K频道");
        // All CCTV channels (including CCTV-14少儿) belong to 央视; only
        // non-CCTV kids channels stay in 少儿频道.
        assert_eq!(auto_group("CCTV-14少儿"), "央视");
        assert_eq!(auto_group("CCTV-14少儿频道"), "央视");
        assert_eq!(auto_group("CCTV-5+体育高清-测试"), "央视");
        assert_eq!(auto_group("CCTV-5＋体育高清-测试"), "央视");
        assert_eq!(auto_group("卡酷少儿"), "少儿频道");
        assert_eq!(auto_group("嘉佳卡通"), "少儿频道");
        assert_eq!(auto_group("优漫卡通"), "少儿频道");
        assert_eq!(auto_group("少儿动画"), "少儿频道");
        assert_eq!(auto_group("广州综合"), "地方台");
        assert_eq!(auto_group("深圳都市"), "地方台");
        assert_eq!(auto_group("深圳卫视"), "卫视");
        assert_eq!(auto_group("广东珠江"), "地方台");
        assert_eq!(auto_group("HZTV-1高清"), "地方台");
        assert_eq!(auto_group("东莞新闻综合高清"), "地方台");
        assert_eq!(auto_group("CETV-1"), "教育频道");
        assert_eq!(auto_group("山东教育"), "教育频道");
        assert_eq!(auto_group("山东教育卫视"), "教育频道");
        assert_eq!(auto_group("中学生"), "教育频道");
        assert_eq!(auto_group("早期教育"), "教育频道");
        assert_eq!(auto_group("现代教育"), "教育频道");
        assert_eq!(auto_group("PPTV-1"), "付费频道");
        assert_eq!(auto_group("百视通体育直播室1"), "体育频道");
        assert_eq!(auto_group("爱体育"), "体育频道");
        assert_eq!(auto_group("广东体育"), "体育频道");
        assert_eq!(auto_group("广东体育超清"), "体育频道");
        assert_eq!(auto_group("深圳体育健康高清"), "体育频道");
        assert_eq!(auto_group("风云足球"), "体育频道");
        assert_eq!(auto_group("高尔夫网球"), "体育频道");
        assert_eq!(auto_group("睛彩竞技高清"), "体育频道");
        assert_eq!(auto_group("睛彩篮球高清"), "体育频道");
        assert_eq!(auto_group("睛彩广场舞高清"), "付费频道");
        assert_eq!(auto_group("兵器科技"), "央视网台");
        // Red-telecom value-added channels are paid, not 央视网台.
        assert_eq!(auto_group("快乐垂钓"), "付费频道");
        assert_eq!(auto_group("求索纪录"), "付费频道");
        assert_eq!(auto_group("天元围棋"), "付费频道");
        assert_eq!(auto_group("国学"), "付费频道");
        assert_eq!(auto_group("世界地理"), "央视网台");
        assert_eq!(auto_group("第一剧场"), "央视网台");
        assert_eq!(auto_group("风云剧场"), "央视网台");
        // Paid CCTV-network channels land in 央视网台 / 体育, not 央视 or 付费.
        assert_eq!(auto_group("央视台球"), "体育频道");
        assert_eq!(auto_group("央视精品"), "央视网台");
        assert_eq!(auto_group("央视文化精品高清"), "央视网台");
        assert_eq!(auto_group("经济科教"), "地方台");
        assert_eq!(auto_group("南方购物"), "地方台");
        assert_eq!(auto_group("北京卫视4K"), "4K频道");
        assert_eq!(auto_group("广东4K"), "4K频道");
        assert_eq!(auto_group("广东卫视4K"), "4K频道");
        // Two distinct channels: the plus sign must never be normalized away.
        assert_eq!(auto_group("CCTV-5体育"), "央视");
        assert_eq!(auto_group("CCTV-5+体育"), "央视");
    }

    #[test]
    fn stb_mac_format_is_validated() {
        assert!(is_valid_stb_mac("50:01:6B:DC:AB:7E"));
        assert!(is_valid_stb_mac("50-01-6b-dc-ab-7e"));
        // A password, a masked placeholder or a truncated address must never be
        // accepted: writing one broke every capture with `invalid_mac`.
        assert!(!is_valid_stb_mac("13145200"));
        assert!(!is_valid_stb_mac(REDACTED_FIELD));
        assert!(!is_valid_stb_mac("50:01:6B:DC:AB"));
        assert!(!is_valid_stb_mac("GG:01:6B:DC:AB:7E"));
        assert!(!is_valid_stb_mac(""));
    }

    #[test]
    fn draft_validation_rejects_a_malformed_stb_mac() {
        let mut d = draft();
        d.auth_mode = "eds".into();
        d.portal_region = "gd".into();
        d.account = "076944638117".into();
        d.password = "13145200".into();
        d.stb_mac = "50:01:6B:DC:AB:7E".into();
        assert!(d.validate().is_ok());
        d.stb_mac = "13145200".into();
        assert!(d.validate().is_err());
        d.stb_mac = REDACTED_FIELD.into();
        assert!(d.validate().is_err());
    }

    #[test]
    fn draft_validation_rejects_bad_values() {
        let mut d = draft();
        d.url = "ftp://x".into();
        assert!(d.validate().is_err());
        d.url = "http://x".into();
        d.encoding = "big5".into();
        assert!(d.validate().is_err());
        d.encoding = "auto".into();
        d.group_rule = "fixed".into();
        assert!(d.validate().is_err());
        d.group_title = "自定".into();
        assert!(d.validate().is_ok());
    }

    #[test]
    fn normalizes_portal_names_for_stable_identity() {
        assert_eq!(normalize_channel_name("CCTV -1综合高清"), "CCTV-1综合");
        assert_eq!(normalize_channel_name("CCTV-1超高清"), "CCTV-1");
        assert_eq!(normalize_channel_name("广东卫视高清"), "广东卫视");
        assert_eq!(normalize_channel_name("北京卫视4K超高清"), "北京卫视4K");
        assert_eq!(normalize_channel_name(" 湖南卫视 HD "), "湖南卫视");
        assert_eq!(normalize_channel_name("广州综合"), "广州综合");
    }

    #[test]
    fn auto_mode_reuses_existing_identity() {
        let channels = parse_portal_channels(SAMPLE);
        let mut d = draft();
        d.tvg_id_field = "auto".into();
        let mut existing = HashMap::new();
        // The library already knows the channel under the id its previous
        // import stored; a capture must reuse that key instead of duplicating.
        existing.insert(
            "CCTV1".to_string(),
            ExistingChannel {
                tvg_id: "CCTV1".to_string(),
                logo: "http://192.168.88.254:8089/logos/cctv1.png".to_string(),
            },
        );
        let (m3u, rows) = build_playlist(&channels, &d, &existing);
        assert_eq!(rows[0]["name"], "CCTV-1综合");
        assert_eq!(rows[0]["raw_name"], "CCTV-1综合");
        assert_eq!(rows[0]["tvg_id"], "CCTV1");
        // Artwork already resolved for the library is carried over.
        assert_eq!(
            rows[0]["logo"],
            "http://192.168.88.254:8089/logos/cctv1.png"
        );
        assert!(m3u.contains("tvg-id=\"CCTV1\""));
        // Unmatched channels get the compact match key as identity.
        assert_eq!(rows[1]["tvg_id"], "广东卫视");
    }

    #[test]
    fn auto_capture_emits_canonical_identities_and_groups_for_variants() {
        let mut draft = draft();
        draft.tvg_id_field = "auto".into();
        let names = [
            "广东体育",
            "广东体育超清",
            "广东4K",
            "广东4K超高清 窄色域 30",
            "广东卫视4k",
            "广东卫视4k超高清25p",
            "CCTV-5体育",
            "CCTV-5+高清",
            "CCTV-14少儿",
            "CCTV-14高清",
        ];
        let channels: Vec<ChannelAttrs> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut ch = ChannelAttrs::new();
                ch.insert("ChannelName".into(), (*name).into());
                ch.insert("ChannelURL".into(), format!("rtp://239.9.0.{}:5146", i + 1));
                ch
            })
            .collect();
        let (_, rows) = build_playlist(&channels, &draft, &HashMap::new());
        let ids: Vec<&str> = rows.iter().map(|r| r["tvg_id"].as_str().unwrap()).collect();
        assert_eq!(ids[0], "广东体育");
        assert_eq!(ids[0], ids[1], "超清 variant reuses the base identity");
        assert_eq!(ids[2], "广东4k");
        assert_eq!(ids[2], ids[3], "4K descriptor variant reuses 广东4K");
        assert_eq!(ids[4], "广东卫视4k");
        assert_eq!(ids[4], ids[5], "4K variant reuses 广东卫视4k");
        assert_ne!(ids[2], ids[4], "广东4K and 广东卫视4K stay distinct");
        assert_eq!(ids[6], "CCTV5");
        assert_eq!(ids[7], "CCTV5+", "5+ keeps its plus identity");
        assert_ne!(ids[6], ids[7], "CCTV-5 and CCTV-5+ stay distinct");
        assert_eq!(ids[8], "CCTV14");
        assert_eq!(ids[8], ids[9], "CCTV-14 variants share one identity");
        let groups: Vec<&str> = rows.iter().map(|r| r["group"].as_str().unwrap()).collect();
        assert_eq!(groups[0], "体育频道");
        assert_eq!(groups[1], "体育频道");
        assert_eq!(groups[2], "4K频道");
        assert_eq!(groups[4], "4K频道");
        assert_eq!(groups[6], "央视");
        assert_eq!(groups[7], "央视");
        assert_eq!(groups[8], "央视", "CCTV-14 belongs to 央视");
        assert_eq!(groups[9], "央视", "CCTV-14高清 belongs to 央视");

        // The canonical key also finds the stored identity/logo for variants.
        let mut existing = HashMap::new();
        existing.insert(
            "广东体育".to_string(),
            ExistingChannel {
                tvg_id: "legacy-gdty".to_string(),
                logo: "http://logo.example/gdty.png".to_string(),
            },
        );
        let (_, rows) = build_playlist(&channels[..2], &draft, &existing);
        assert_eq!(rows[0]["tvg_id"], "legacy-gdty");
        assert_eq!(rows[1]["tvg_id"], "legacy-gdty");
        assert_eq!(rows[1]["logo"], "http://logo.example/gdty.png");
    }

    #[test]
    fn display_name_normalization_cleans_noise_but_keeps_descriptors() {
        assert_eq!(normalize_display_name("深圳卫视4k超高清"), "深圳卫视4K");
        assert_eq!(normalize_display_name("深圳卫视 25p 4K"), "深圳卫视4K");
        assert_eq!(normalize_display_name("深圳卫视 4K"), "深圳卫视4K");
        assert_eq!(normalize_display_name("广东4K超高清 窄色域 30"), "广东4K");
        assert_eq!(normalize_display_name("广东卫视4k超高清25p"), "广东卫视4K");
        assert_eq!(normalize_display_name("广东4K 宽色域AVS2(4k)"), "广东4K");
        assert_eq!(normalize_display_name("广东4K 4K"), "广东4K");
        assert_eq!(normalize_display_name("广东体育超清"), "广东体育");
        assert_eq!(normalize_display_name("CCTV -1综合高清"), "CCTV-1综合");
        assert_eq!(normalize_display_name("CCTV-1高清4M"), "CCTV-1");
        assert_eq!(normalize_display_name("CCTV-1-1M开机"), "CCTV-1");
        assert_eq!(
            normalize_display_name("CCTV-5＋体育高清-测试"),
            "CCTV-5+体育"
        );
        assert_eq!(normalize_display_name("CCTV-5+高清"), "CCTV-5+");
        assert_eq!(normalize_display_name("CCTV-14少儿频道"), "CCTV-14少儿");
        assert_eq!(normalize_display_name("CCTV-16 4K"), "CCTV-16 4K");
        assert_eq!(normalize_display_name("CCTV-4K超高清"), "CCTV-4K");
        assert_eq!(
            normalize_display_name("广东卫视时移专用(广东卫视)"),
            "广东卫视时移专用"
        );
        assert_eq!(
            normalize_display_name("广东体育（深圳）"),
            "广东体育（深圳）"
        );
    }

    #[test]
    fn match_key_collapses_cctv_variants() {
        assert_eq!(channel_match_key("CCTV1"), "CCTV1");
        assert_eq!(channel_match_key("CCTV -1综合高清"), "CCTV1");
        assert_eq!(channel_match_key("CCTV-5+体育"), "CCTV5+");
        assert_eq!(channel_match_key("CCTV-5＋体育高清-测试"), "CCTV5+");
        assert_ne!(
            channel_match_key("CCTV-5＋体育高清-测试"),
            channel_match_key("CCTV-5体育")
        );
        assert_eq!(channel_match_key("CCTV-4K超高清"), "CCTV4K");
        assert_eq!(channel_match_key("CCTV-4欧洲"), "CCTV4欧洲");
        assert_eq!(channel_match_key("CCTV-16奥林匹克4K"), "CCTV164K");
        assert_eq!(channel_match_key("广东卫视高清"), "广东卫视");
    }

    #[test]
    fn logo_template_expands_id_and_name() {
        let channels = parse_portal_channels(SAMPLE);
        let mut d = draft();
        d.tvg_id_field = "auto".into();
        d.logo_template = "https://icons.example/{id}.png".into();
        let (_, rows) = build_playlist(&channels, &d, &HashMap::new());
        assert_eq!(rows[0]["logo"], "https://icons.example/CCTV1.png");
        assert_eq!(rows[1]["logo"], "https://icons.example/广东卫视.png");
        d.logo_template = "https://icons.example/{key}.png".into();
        let (_, rows) = build_playlist(&channels, &d, &HashMap::new());
        assert_eq!(rows[0]["logo"], "https://icons.example/CCTV1.png");
        assert_eq!(rows[1]["logo"], "https://icons.example/广东卫视.png");
        d.logo_template = "https://icons.example/{name}.png".into();
        let (_, rows) = build_playlist(&channels, &d, &HashMap::new());
        assert_eq!(rows[0]["logo"], "https://icons.example/CCTV-1综合.png");
    }

    #[test]
    fn logo_key_maps_operator_names_to_icon_set_keys() {
        assert_eq!(logo_key("CCTV1", "CCTV -1综合高清"), "CCTV1");
        assert_eq!(logo_key("CCTV4K", "CCTV-4K超高清"), "CCTV4K");
        assert_eq!(logo_key("北京卫视4k", "北京卫视4k超高清"), "北京卫视4K");
        assert_eq!(
            logo_key("广东4k超高清 窄色域 30", "广东4K超高清 窄色域 30"),
            "广东4K"
        );
        assert_eq!(
            logo_key("广东卫视4k超高清25p", "广东卫视4k超高清25p"),
            "广东卫视4K"
        );
        assert_eq!(logo_key("广东卫视时移专用", "广东卫视时移专用"), "广东卫视");
        assert_eq!(logo_key("广东体育超清", "广东体育超清"), "广东体育");
        assert_eq!(logo_key("cetv-1", "CETV-1"), "CETV1");
        assert_eq!(logo_key("cgtn英语", "CGTN英语"), "CGTN");
        assert_eq!(logo_key("东莞综合", "东莞综合"), "东莞新闻综合");
        assert_eq!(logo_key("经济科教", "经济科教"), "广东经济科教");
        assert_eq!(logo_key("南方购物-精选", "南方购物-精选"), "南方购物精选");
        assert_eq!(logo_key("iptv法治", "IPTV法治"), "IPTV法治");
        assert_eq!(logo_key("IPTV谍战剧场", "IPTV谍战剧场"), "IPTV谍战剧场");
    }

    #[test]
    fn logo_key_falls_back_to_the_portal_name_for_numeric_import_ids() {
        // Hunan keys channels by importId; public icon sets are keyed by name.
        assert_eq!(logo_key("201500000063", "CCTV1"), "CCTV1");
        assert_eq!(logo_key("201500000219", "湖南卫视高清"), "湖南卫视");
        assert_eq!(logo_key("201500000342", "CETV-1高清"), "CETV1");
        assert_eq!(logo_key("201500000019", "CGTN"), "CGTN");
        // Name-keyed identities (Guangdong) keep using the id.
        assert_eq!(logo_key("CCTV1", "CCTV -1综合高清"), "CCTV1");
        // An empty id keeps the previous normalized-name fallback.
        assert_eq!(logo_key("", "CCTV -1综合高清"), "CCTV-1综合");
    }

    fn hunan_cctv1_channel() -> crate::hunan_portal::HunanChannel {
        serde_json::from_str(
            r#"{"channelId":"cid-cctv1","channelName":"CCTV1","channelNumber":"1",
                "importId":"201500000063",
                "playUrl":"rtp://239.76.253.151:9000?ChannelFCCIP=124.232.149.47&ChannelFCCPort=15970",
                "backupPlayUrl":"http://124.232.231.172:8089/000000002000/201500000063/index.m3u8",
                "logoImg":"http://10.255.9.207/nn_img/cctv1.jpg",
                "isHaveRecord":"1","maxShiftTime":"14400",
                "categoryId":"1000202|1000221|1000003"}"#,
        )
        .unwrap()
    }

    #[test]
    fn hunan_channel_maps_to_dual_source_row_with_fcc_catchup_and_official_logo() {
        let ch = hunan_cctv1_channel();
        let attrs = vec![crate::hunan_portal::to_portal_attrs(&ch)];
        let mut d = draft();
        d.auth_mode = "eds".into();
        d.portal_region = "hn".into();
        d.tvg_id_field = "auto".into();
        d.fcc_server = "124.232.149.47:15970".into();
        let (m3u, rows) = build_playlist(&attrs, &d, &HashMap::new());
        assert_eq!(rows.len(), 1);
        let srcs = rows[0]["sources"].as_array().unwrap();
        assert_eq!(srcs.len(), 2);
        assert_eq!(
            srcs[0].as_str().unwrap(),
            "rtp://239.76.253.151:9000?fcc=124.232.149.47:15970"
        );
        assert_eq!(
            srcs[1].as_str().unwrap(),
            "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8?zte_offset=30&ispcode=2"
        );
        // Default logo (no third-party template) is the portal's official logoImg.
        assert_eq!(rows[0]["logo"], "http://10.255.9.207/nn_img/cctv1.jpg");
        assert_eq!(rows[0]["tvg_id"], "CCTV1");
        assert_eq!(rows[0]["catchup_days"], 7);
        let unicast_line = m3u
            .lines()
            .find(|l| l.contains("tvg-id=\"CCTV1\"") && l.contains("catchup-source="))
            .expect("unicast EXTINF carries catchup");
        assert!(unicast_line.contains("catchup=\"default\""));
        assert!(unicast_line.contains("starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}"));
        assert!(unicast_line.contains("endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}"));
        // Only the unicast line carries catchup; the multicast line stays plain.
        let multicast_line = m3u
            .lines()
            .find(|l| l.contains("tvg-id=\"CCTV1\"") && !l.contains("catchup-source="))
            .expect("multicast EXTINF exists");
        assert!(multicast_line.contains("tvg-source") || multicast_line.contains("tag=\"组播"));
    }

    #[test]
    fn third_party_logo_template_overrides_official_logo_and_legacy_falls_back() {
        let ch = hunan_cctv1_channel();
        let attrs = vec![crate::hunan_portal::to_portal_attrs(&ch)];
        let mut d = draft();
        d.auth_mode = "eds".into();
        d.portal_region = "hn".into();
        d.tvg_id_field = "auto".into();
        d.logo_template = "https://icons.example/{key}.png".into();
        let (_, rows) = build_playlist(&attrs, &d, &HashMap::new());
        assert_eq!(rows[0]["logo"], "https://icons.example/CCTV1.png");

        // Portal without official artwork (Guangdong CTC page) keeps reusing the
        // channel library's stored logo exactly as before.
        let mut legacy_attrs = attrs.clone();
        if let Some(a) = legacy_attrs.first_mut() {
            a.remove("LogoURL");
        }
        let mut gd = draft();
        gd.auth_mode = "eds".into();
        gd.portal_region = "gd".into();
        gd.tvg_id_field = "auto".into();
        let mut existing = HashMap::new();
        existing.insert(
            crate::handlers::canonical_channel_key("CCTV1"),
            ExistingChannel {
                tvg_id: "CCTV1".into(),
                logo: "http://old.example/cctv1.png".into(),
            },
        );
        let (_, rows) = build_playlist(&legacy_attrs, &gd, &existing);
        assert_eq!(rows[0]["logo"], "http://old.example/cctv1.png");

        // Official logo still wins over the reused logo when present.
        let mut hn_no_template = draft();
        hn_no_template.auth_mode = "eds".into();
        hn_no_template.portal_region = "hn".into();
        hn_no_template.tvg_id_field = "auto".into();
        let (_, rows) = build_playlist(&attrs, &hn_no_template, &existing);
        assert_eq!(rows[0]["logo"], "http://10.255.9.207/nn_img/cctv1.jpg");
    }

    #[test]
    fn portal_region_defaults_to_gd_and_hn_skips_eds_credentials() {
        let mut input = InterfaceInput::default();
        input.auth_mode = Some("eds".into());
        input.account = Some("076944638117@iptv.gd".into());
        input.password = Some("secret".into());
        input.stb_mac = Some("50:01:6B:DC:AB:7E".into());
        let mut gd = Draft::from_input(&input);
        assert_eq!(gd.portal_region, "gd");
        assert!(gd.validate().is_ok());

        // Missing credentials fail on Guangdong (unchanged behaviour).
        let mut missing = gd.clone();
        missing.account = String::new();
        assert!(missing.validate().is_err());

        // Hunan profile needs no account/password/MAC.
        let mut hn = Draft::from_input(&input);
        hn.portal_region = "hn".into();
        hn.account = String::new();
        hn.password = String::new();
        hn.stb_mac = String::new();
        hn.bind_interface = "pppoe-IPTV".into();
        assert!(hn.validate().is_ok());
        hn.portal_region = "xx".into();
        assert!(hn.validate().is_err());
    }
    #[test]
    fn quality_tag_supports_operator_placeholder_and_omits_empty_segment() {
        let mut d = draft();
        d.operator = "telecom".into();
        d.label_template = "{operator}-{mode}-{quality}".into();
        assert_eq!(
            render_quality_tag(&d, false, Quality::Hd),
            "电信-组播-HD"
        );
        d.operator = String::new();
        assert_eq!(render_quality_tag(&d, true, Quality::Sd), "单播-SD");
    }

    #[test]
    fn multicast_source_url_keeps_only_the_fcc_server() {
        // Per-line egress NICs live in source metadata / line_bindings now;
        // the URL stays a plain multicast address plus the operator FCC server.
        let u = normalize_source_url("rtp://239.1.1.1:5146", "10.0.0.1:8027");
        assert_eq!(u, "rtp://239.1.1.1:5146?fcc=10.0.0.1:8027");
        let igmp = normalize_source_url("igmp://239.1.1.1:5146", "");
        assert_eq!(igmp, "rtp://239.1.1.1:5146");
        // Legacy explicit prefixes in an already-stored URL are left alone.
        let legacy = normalize_source_url("rtp://eth9@239.1.1.1:5146", "");
        assert_eq!(legacy, "rtp://eth9@239.1.1.1:5146");
    }

}
