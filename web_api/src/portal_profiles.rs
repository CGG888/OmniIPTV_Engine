//! Data-driven portal profiles and the province/city/operator support catalog.
//!
//! The engine only implements generic portal transport/auth primitives
//! (`auth_kind`); every concrete operator lives in `portal_profiles` and its
//! supported cities in `portal_regions`. Both tables are seeded with the
//! built-in Guangdong, Hunan and Sichuan telecom entries on first boot and can
//! be extended or edited from the console without rebuilding the binary.
//!
//! Unsupported cities deliberately return an actionable message asking the
//! user to test the suggested existing city template and report the result on
//! the GitHub tracking issue.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use omni_core_logic::settings::Settings;
use sqlx::SqlitePool;

use crate::handlers::ApiResponse;
use crate::state::AppState;

/// Where users are asked to report a tested city template.
pub const ISSUE_FEEDBACK_URL: &str = "https://github.com/CGG888/OmniIPTV_Engine/issues/4";

/// Auth implementations compiled into this binary. Profiles select one and
/// supply the endpoint/parameter data; the code never branches on operator
/// names.
pub const AUTH_KIND_EDS_OAUTH_DES3: &str = "eds_oauth_des3";
pub const AUTH_KIND_JSON_INVENTORY: &str = "json_inventory_v1";
pub const AUTH_KIND_ZTE_IPTVEPG_DES: &str = "zte_iptvepg_des";
pub const AUTH_KIND_ZTE_SH_SMG: &str = "zte_sh_smg";
pub const AUTH_KIND_HWCTC_3DES: &str = "hwctc_3des";
pub const AUTH_KIND_NOAUTH_JSON: &str = "noauth_json";
pub const AUTH_KIND_PORTAL_LOGIN: &str = "portal_login";
pub const AUTH_KIND_EPG_ONLY: &str = "epg_only";
pub const AUTH_KIND_DECLARATIVE_FLOW: &str = "declarative_flow";
pub const AUTH_KINDS: [&str; 9] = [
    AUTH_KIND_EDS_OAUTH_DES3,
    AUTH_KIND_JSON_INVENTORY,
    AUTH_KIND_ZTE_IPTVEPG_DES,
    AUTH_KIND_ZTE_SH_SMG,
    AUTH_KIND_HWCTC_3DES,
    AUTH_KIND_NOAUTH_JSON,
    AUTH_KIND_PORTAL_LOGIN,
    AUTH_KIND_EPG_ONLY,
    AUTH_KIND_DECLARATIVE_FLOW,
];
pub const OPERATORS: [&str; 5] = ["telecom", "unicast", "mobile", "cable", "other"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalProfile {
    pub id: String,
    pub name: String,
    pub operator: String,
    pub platform: String,
    pub auth_kind: String,
    pub province_code: String,
    pub config: Value,
    pub enabled: bool,
    pub builtin: bool,
    /// True once a console edit changed a built-in row; future seed updates
    /// then leave the user's version untouched.
    pub customized: bool,
    pub notes: String,
    pub revision: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub canonical_id: String,
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub protocol_code: String,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub config_ready: bool,
    #[serde(default)]
    pub auth_kind_override: bool,
    #[serde(default)]
    pub override_reason: String,
    #[serde(default)]
    pub default_city_code: String,
    #[serde(default)]
    pub seed_version: i64,
    #[serde(default)]
    pub source_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalRegion {
    pub province_code: String,
    pub province_name: String,
    pub city_code: String,
    pub city_alias: String,
    pub city_name: String,
    pub operator: String,
    pub profile_id: String,
    pub supported: bool,
    /// True once edited from the console; built-in seed refreshes leave it alone.
    pub customized: bool,
    pub notes: String,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub protocol_code: String,
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub placeholder: bool,
    #[serde(default)]
    pub suggested_profile_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineBinding {
    pub id: i64,
    pub line_key: String,
    pub name: String,
    pub province_code: String,
    pub city_code: String,
    pub operator: String,
    pub level: String,
    pub profile_id: String,
    pub interface: String,
    pub portal_interface: String,
    pub multicast_interface: String,
    pub unicast_interface: String,
    pub fcc_interface: String,
    pub priority: i64,
    pub enabled: bool,
    pub fallback_policy: String,
    pub notes: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Resolved location + profile for one official interface capture.
#[derive(Debug, Clone)]
pub struct ResolvedPortal {
    pub profile: PortalProfile,
    pub province_code: String,
    pub province_name: String,
    pub city_code: String,
    pub city_alias: String,
    pub city_name: String,
    pub operator: String,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn normalize_code(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn normalize_operator(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctcc" => "telecom".to_string(),
        "cucc" | "unicom" => "unicast".to_string(),
        "cmcc" => "mobile".to_string(),
        "cbn" => "cable".to_string(),
        other => other.to_string(),
    }
}

fn row_to_profile(row: &sqlx::sqlite::SqliteRow) -> Result<PortalProfile, String> {
    use sqlx::Row;
    let config_raw: String = row.try_get("config").map_err(|e| e.to_string())?;
    let config: Value = serde_json::from_str(&config_raw).unwrap_or_else(|_| json!({}));
    Ok(PortalProfile {
        id: row.try_get("id").map_err(|e| e.to_string())?,
        name: row.try_get("name").map_err(|e| e.to_string())?,
        operator: row.try_get("operator").map_err(|e| e.to_string())?,
        platform: row.try_get("platform").map_err(|e| e.to_string())?,
        auth_kind: row.try_get("auth_kind").map_err(|e| e.to_string())?,
        province_code: row.try_get("province_code").map_err(|e| e.to_string())?,
        config,
        enabled: row.try_get::<i64, _>("enabled").map_err(|e| e.to_string())? != 0,
        builtin: row.try_get::<i64, _>("builtin").map_err(|e| e.to_string())? != 0,
        customized: row.try_get::<i64, _>("customized").unwrap_or(0) != 0,
        notes: row.try_get("notes").map_err(|e| e.to_string())?,
        revision: row.try_get("revision").map_err(|e| e.to_string())?,
        updated_at_ms: row.try_get("updated_at_ms").map_err(|e| e.to_string())?,
        canonical_id: row.try_get("canonical_id").unwrap_or_default(),
        variant: row.try_get("variant").unwrap_or_default(),
        protocol_code: row.try_get("protocol_code").unwrap_or_default(),
        brand: row.try_get("brand").unwrap_or_default(),
        status: row.try_get("status").unwrap_or_default(),
        config_ready: row.try_get::<i64, _>("config_ready").unwrap_or(1) != 0,
        auth_kind_override: row.try_get::<i64, _>("auth_kind_override").unwrap_or(0) != 0,
        override_reason: row.try_get("override_reason").unwrap_or_default(),
        default_city_code: row.try_get("default_city_code").unwrap_or_default(),
        seed_version: row.try_get("seed_version").unwrap_or(0),
        source_hash: row.try_get("source_hash").unwrap_or_default(),
    })
}

fn row_to_region(row: &sqlx::sqlite::SqliteRow) -> Result<PortalRegion, String> {
    use sqlx::Row;
    Ok(PortalRegion {
        province_code: row.try_get("province_code").map_err(|e| e.to_string())?,
        province_name: row.try_get("province_name").map_err(|e| e.to_string())?,
        city_code: row.try_get("city_code").map_err(|e| e.to_string())?,
        city_alias: row.try_get("city_alias").map_err(|e| e.to_string())?,
        city_name: row.try_get("city_name").map_err(|e| e.to_string())?,
        operator: row.try_get("operator").map_err(|e| e.to_string())?,
        profile_id: row.try_get("profile_id").map_err(|e| e.to_string())?,
        supported: row.try_get::<i64, _>("supported").map_err(|e| e.to_string())? != 0,
        customized: row.try_get::<i64, _>("customized").unwrap_or(0) != 0,
        notes: row.try_get("notes").map_err(|e| e.to_string())?,
        updated_at_ms: row.try_get("updated_at_ms").map_err(|e| e.to_string())?,
        brand: row.try_get("brand").unwrap_or_default(),
        protocol_code: row.try_get("protocol_code").unwrap_or_default(),
        variant: row.try_get("variant").unwrap_or_default(),
        placeholder: row.try_get::<i64, _>("placeholder").unwrap_or(0) != 0,
        suggested_profile_id: row.try_get("suggested_profile_id").unwrap_or_default(),
    })
}

pub async fn list_profiles(db: &SqlitePool) -> Result<Vec<PortalProfile>, String> {
    let rows = sqlx::query("SELECT * FROM portal_profiles ORDER BY builtin DESC, id ASC")
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
    rows.iter().map(row_to_profile).collect()
}

pub async fn get_profile(db: &SqlitePool, id: &str) -> Result<Option<PortalProfile>, String> {
    let row = sqlx::query("SELECT * FROM portal_profiles WHERE id = ?")
        .bind(id.trim().to_ascii_lowercase())
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_profile).transpose()
}

pub async fn list_regions(db: &SqlitePool) -> Result<Vec<PortalRegion>, String> {
    let rows = sqlx::query(
        "SELECT * FROM portal_regions ORDER BY province_code ASC, city_code ASC, operator ASC",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    rows.iter().map(row_to_region).collect()
}

pub async fn get_region(
    db: &SqlitePool,
    province_code: &str,
    city_code: &str,
    operator: &str,
) -> Result<Option<PortalRegion>, String> {
    let row = sqlx::query(
        "SELECT * FROM portal_regions WHERE province_code = ? AND city_code = ? AND operator = ?
         ORDER BY CASE WHEN variant = '' THEN 0 ELSE 1 END, protocol_code ASC, brand ASC LIMIT 1",
    )
    .bind(normalize_code(province_code))
    .bind(normalize_code(city_code))
    .bind(normalize_operator(operator))
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_region).transpose()
}

fn row_to_line(row: &sqlx::sqlite::SqliteRow) -> Result<LineBinding, String> {
    use sqlx::Row;
    Ok(LineBinding {
        id: row.try_get("id").map_err(|e| e.to_string())?,
        line_key: row.try_get("line_key").unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        province_code: row.try_get("province_code").map_err(|e| e.to_string())?,
        city_code: row.try_get("city_code").map_err(|e| e.to_string())?,
        operator: row.try_get("operator").map_err(|e| e.to_string())?,
        level: row.try_get("level").map_err(|e| e.to_string())?,
        profile_id: row.try_get("profile_id").map_err(|e| e.to_string())?,
        interface: row.try_get("interface").map_err(|e| e.to_string())?,
        portal_interface: row.try_get("portal_interface").map_err(|e| e.to_string())?,
        multicast_interface: row.try_get("multicast_interface").map_err(|e| e.to_string())?,
        unicast_interface: row.try_get("unicast_interface").map_err(|e| e.to_string())?,
        fcc_interface: row.try_get("fcc_interface").map_err(|e| e.to_string())?,
        priority: row.try_get("priority").map_err(|e| e.to_string())?,
        enabled: row.try_get::<i64, _>("enabled").map_err(|e| e.to_string())? != 0,
        fallback_policy: row
            .try_get::<String, _>("fallback_policy")
            .unwrap_or_else(|_| "global".to_string()),
        notes: row.try_get("notes").map_err(|e| e.to_string())?,
        created_at_ms: row.try_get("created_at_ms").map_err(|e| e.to_string())?,
        updated_at_ms: row.try_get("updated_at_ms").map_err(|e| e.to_string())?,
    })
}

pub async fn list_lines(db: &SqlitePool) -> Result<Vec<LineBinding>, String> {
    let rows = sqlx::query(
        "SELECT * FROM line_bindings ORDER BY priority ASC, province_code ASC, city_code ASC, operator ASC",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    rows.iter().map(row_to_line).collect()
}

pub async fn get_line(db: &SqlitePool, id: i64) -> Result<Option<LineBinding>, String> {
    let row = sqlx::query("SELECT * FROM line_bindings WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_line).transpose()
}

/// Resolve the active line binding for an interface location. Explicit
/// `line_id` wins; otherwise city-level exact match, then province default.
pub async fn resolve_line_for_location(
    db: &SqlitePool,
    province_code: &str,
    city_code: &str,
    operator: &str,
    line_id: i64,
) -> Result<Option<LineBinding>, String> {
    if line_id > 0 {
        // An explicit line binding is authoritative: a missing or disabled line
        // must fail closed instead of silently falling back to another line by
        // location (which could cross operators in a multi-line deployment).
        return match get_line(db, line_id).await? {
            Some(line) if line.enabled => Ok(Some(line)),
            _ => Ok(None),
        };
    }
    let province = normalize_code(province_code);
    let city = normalize_code(city_code);
    let op = normalize_operator(operator);
    if province.is_empty() {
        return Ok(None);
    }
    // Exact city match first.
    if !city.is_empty() {
        let row = sqlx::query(
            "SELECT * FROM line_bindings
             WHERE enabled = 1 AND province_code = ? AND operator = ? AND level = 'city'
               AND (city_code = ? OR city_code IN (SELECT city_code FROM portal_regions WHERE province_code = ? AND operator = ? AND (city_code = ? OR city_alias = ?)))
             ORDER BY priority ASC, id ASC LIMIT 1",
        )
        .bind(&province)
        .bind(&op)
        .bind(&city)
        .bind(&province)
        .bind(&op)
        .bind(&city)
        .bind(&city)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(row) = row {
            return Ok(Some(row_to_line(&row)?));
        }
    }
    let row = sqlx::query(
        "SELECT * FROM line_bindings
         WHERE enabled = 1 AND province_code = ? AND operator = ? AND level = 'province'
         ORDER BY priority ASC, id ASC LIMIT 1",
    )
    .bind(&province)
    .bind(&op)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_line).transpose()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LineInput {
    pub line_key: Option<String>,
    pub name: Option<String>,
    pub province_code: Option<String>,
    pub city_code: Option<String>,
    pub operator: Option<String>,
    pub level: Option<String>,
    pub profile_id: Option<String>,
    pub interface: Option<String>,
    pub portal_interface: Option<String>,
    pub multicast_interface: Option<String>,
    pub unicast_interface: Option<String>,
    pub fcc_interface: Option<String>,
    pub priority: Option<i64>,
    pub enabled: Option<bool>,
    pub fallback_policy: Option<String>,
    pub notes: Option<String>,
}

fn validate_iface_name(name: &str, label: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(());
    }
    if name.len() > 32
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':'))
    {
        return Err(format!("{label} 网卡名称非法：{name}"));
    }
    Ok(())
}

pub async fn upsert_line(db: &SqlitePool, input: LineInput, forced_id: Option<i64>) -> Result<LineBinding, String> {
    let existing = match forced_id {
        Some(id) if id > 0 => get_line(db, id).await?,
        _ => None,
    };
    let province_code = normalize_code(
        input
            .province_code
            .as_deref()
            .or_else(|| existing.as_ref().map(|l| l.province_code.as_str()))
            .unwrap_or(""),
    );
    let level = input
        .level
        .as_deref()
        .or_else(|| existing.as_ref().map(|l| l.level.as_str()))
        .unwrap_or("city")
        .trim()
        .to_ascii_lowercase();
    if !matches!(level.as_str(), "city" | "province") {
        return Err("level 必须是 city 或 province".into());
    }
    let city_code = normalize_code(
        input
            .city_code
            .as_deref()
            .or_else(|| existing.as_ref().map(|l| l.city_code.as_str()))
            .unwrap_or(""),
    );
    if province_code.is_empty() {
        return Err("省份代码必填".into());
    }
    if level == "city" && city_code.is_empty() {
        return Err("市级线路必须填写城市代码".into());
    }
    let operator = normalize_operator(
        input
            .operator
            .as_deref()
            .or_else(|| existing.as_ref().map(|l| l.operator.as_str()))
            .unwrap_or("telecom"),
    );
    if !OPERATORS.contains(&operator.as_str()) {
        return Err(format!("不支持的运营商类型：{operator}"));
    }
    let line_key = input
        .line_key
        .as_deref()
        .or_else(|| existing.as_ref().map(|l| l.line_key.as_str()))
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let line_key = if line_key.is_empty() {
        let city_part = if city_code.is_empty() {
            "prov".to_string()
        } else {
            city_code.to_ascii_lowercase()
        };
        format!(
            "{}-{}-{}-{}",
            province_code.to_ascii_lowercase(),
            city_part,
            operator,
            level
        )
    } else {
        line_key
    };
    if line_key.len() > 64
        || !line_key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err("line_key 只能包含小写字母、数字、_ 或 -（最长 64）".into());
    }
    let name = input
        .name
        .as_deref()
        .or_else(|| existing.as_ref().map(|l| l.name.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    let profile_id = input
        .profile_id
        .as_deref()
        .or_else(|| existing.as_ref().map(|l| l.profile_id.as_str()))
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !profile_id.is_empty() && get_profile(db, &profile_id).await?.is_none() {
        return Err(format!("门户档案 `{profile_id}` 不存在"));
    }
    let pick = |input: Option<&str>, old: Option<&str>, label: &str| -> Result<String, String> {
        let v = input.or(old).unwrap_or("").trim().to_string();
        validate_iface_name(&v, label)?;
        Ok(v)
    };
    let interface = pick(input.interface.as_deref(), existing.as_ref().map(|l| l.interface.as_str()), "主")?;
    let portal_interface = pick(input.portal_interface.as_deref(), existing.as_ref().map(|l| l.portal_interface.as_str()), "抓取")?;
    let multicast_interface = pick(input.multicast_interface.as_deref(), existing.as_ref().map(|l| l.multicast_interface.as_str()), "组播")?;
    let unicast_interface = pick(input.unicast_interface.as_deref(), existing.as_ref().map(|l| l.unicast_interface.as_str()), "单播")?;
    let fcc_interface = pick(input.fcc_interface.as_deref(), existing.as_ref().map(|l| l.fcc_interface.as_str()), "FCC")?;
    if interface.is_empty()
        && portal_interface.is_empty()
        && multicast_interface.is_empty()
        && unicast_interface.is_empty()
        && fcc_interface.is_empty()
    {
        return Err("至少填写主网卡或一个分角色网卡".into());
    }
    let fallback_policy = input
        .fallback_policy
        .as_deref()
        .or_else(|| existing.as_ref().map(|l| l.fallback_policy.as_str()))
        .unwrap_or("global")
        .trim()
        .to_ascii_lowercase();
    if !matches!(fallback_policy.as_str(), "global" | "strict") {
        return Err("fallback_policy 必须是 global 或 strict".into());
    }
    if fallback_policy == "strict" {
        // Strict multi-line mode: each role must resolve to an explicit port
        // (per-role override or the primary `interface`), never the global one.
        let has = |role: &str| !role.trim().is_empty();
        let base = interface.trim();
        for (label, role) in [
            ("抓取", portal_interface.as_str()),
            ("组播", multicast_interface.as_str()),
            ("单播", unicast_interface.as_str()),
            ("FCC", fcc_interface.as_str()),
        ] {
            if !has(role) && !has(base) {
                return Err(format!("strict 模式要求线路配置 {label} 网卡或主网卡"));
            }
        }
    }
    let priority = input
        .priority
        .or_else(|| existing.as_ref().map(|l| l.priority))
        .unwrap_or(100);
    let enabled = input
        .enabled
        .or_else(|| existing.as_ref().map(|l| l.enabled))
        .unwrap_or(true);
    let notes = input
        .notes
        .or_else(|| existing.as_ref().map(|l| l.notes.clone()))
        .unwrap_or_default();
    let now = now_ms();
    let dup: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM line_bindings WHERE line_key = ? AND level = ? AND id != ?",
    )
    .bind(&line_key)
    .bind(&level)
    .bind(forced_id.unwrap_or(0))
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    if let Some(other) = dup {
        return Err(format!("同省市/运营商的线路绑定已存在（#{other}）"));
    }
    let id = if let Some(id) = forced_id.filter(|id| *id > 0) {
        sqlx::query(
            "UPDATE line_bindings SET line_key=?, name=?, province_code=?, city_code=?, operator=?, level=?, profile_id=?,
               interface=?, portal_interface=?, multicast_interface=?, unicast_interface=?, fcc_interface=?,
               priority=?, enabled=?, fallback_policy=?, notes=?, updated_at_ms=? WHERE id=?",
        )
        .bind(&line_key)
        .bind(&name)
        .bind(&province_code)
        .bind(&city_code)
        .bind(&operator)
        .bind(&level)
        .bind(&profile_id)
        .bind(&interface)
        .bind(&portal_interface)
        .bind(&multicast_interface)
        .bind(&unicast_interface)
        .bind(&fcc_interface)
        .bind(priority)
        .bind(if enabled { 1 } else { 0 })
        .bind(&fallback_policy)
        .bind(&notes)
        .bind(now)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
        id
    } else {
        sqlx::query(
            "INSERT INTO line_bindings
             (line_key, name, province_code, city_code, operator, level, profile_id, interface, portal_interface,
              multicast_interface, unicast_interface, fcc_interface, priority, enabled, fallback_policy, notes, created_at_ms, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&line_key)
        .bind(&name)
        .bind(&province_code)
        .bind(&city_code)
        .bind(&operator)
        .bind(&level)
        .bind(&profile_id)
        .bind(&interface)
        .bind(&portal_interface)
        .bind(&multicast_interface)
        .bind(&unicast_interface)
        .bind(&fcc_interface)
        .bind(priority)
        .bind(if enabled { 1 } else { 0 })
        .bind(&fallback_policy)
        .bind(&notes)
        .bind(now)
        .bind(now)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?
        .last_insert_rowid()
    };
    get_line(db, id)
        .await?
        .ok_or_else(|| "保存线路后读取失败".to_string())
}

pub async fn delete_line(db: &SqlitePool, id: i64) -> Result<(), String> {
    let n = sqlx::query("DELETE FROM line_bindings WHERE id = ?")
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
    if n == 0 {
        return Err("线路绑定不存在".into());
    }
    Ok(())
}

/// Effective portal egress interface for one resolved location.
pub async fn portal_egress_for(
    db: &SqlitePool,
    province_code: &str,
    city_code: &str,
    operator: &str,
    line_id: i64,
) -> Result<Option<String>, String> {
    let Some(line) = resolve_line_for_location(db, province_code, city_code, operator, line_id).await? else {
        return Ok(None);
    };
    let pick = if !line.portal_interface.trim().is_empty() {
        line.portal_interface.trim().to_string()
    } else {
        line.interface.trim().to_string()
    };
    Ok((!pick.is_empty()).then_some(pick))
}

/// Effective unicast egress interface for a channel source. Resolves the
/// source's owning interface -> line binding; `None` means use the global
/// `[network] unicast_interface`.
pub async fn egress_for_channel_source(
    db: &SqlitePool,
    channel_number: i64,
    source_index: usize,
) -> Option<String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT COALESCE(sources,'[]') FROM logical_channels WHERE number = ?")
        .bind(channel_number)
        .fetch_optional(db)
        .await
        .ok()?;
    let (sources,) = row?;
    let arr: Vec<Value> = serde_json::from_str(&sources).unwrap_or_default();
    let item = arr.get(source_index)?;
    let owner = item.get("owner").and_then(|v| v.as_str()).unwrap_or("");
    let iface_id = owner.strip_prefix("interface:").and_then(|s| s.parse::<i64>().ok());
    let (province, city, operator, line_id) = if let Some(id) = iface_id {
        let r: Option<(String, String, String, i64)> = sqlx::query_as(
            "SELECT COALESCE(province_code,''), COALESCE(city_code,''), COALESCE(operator,''), COALESCE(line_id,0) FROM iptv_interfaces WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(db)
        .await
        .ok()?;
        r?
    } else {
        (
            item.get("province_code").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            item.get("city_code").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            item.get("operator").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            0,
        )
    };
    let line = if line_id > 0 {
        match get_line(db, line_id).await.ok().flatten() {
            Some(line) if line.enabled => line,
            _ => return None,
        }
    } else {
        resolve_line_for_location(db, &province, &city, &operator, 0)
            .await
            .ok()??
    };
    let pick = if !line.unicast_interface.trim().is_empty() {
        line.unicast_interface.trim().to_string()
    } else {
        line.interface.trim().to_string()
    };
    (!pick.is_empty()).then_some(pick)
}

/// Find a region row by city code or its short alias (e.g. `DG` / `441900`).
async fn find_region_by_city(
    db: &SqlitePool,
    province_code: &str,
    city_code: &str,
    operator: &str,
) -> Result<Option<PortalRegion>, String> {
    let province = normalize_code(province_code);
    let city = normalize_code(city_code);
    let op = normalize_operator(operator);
    let rows = sqlx::query(
        "SELECT * FROM portal_regions WHERE province_code = ? AND operator = ?",
    )
    .bind(&province)
    .bind(&op)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    for row in rows {
        let region = row_to_region(&row)?;
        if region.city_code.eq_ignore_ascii_case(&city)
            || (!region.city_alias.is_empty() && region.city_alias.eq_ignore_ascii_case(&city))
        {
            return Ok(Some(region));
        }
    }
    Ok(None)
}

/// Seed built-in profiles and the Guangdong/Hunan/Sichuan city catalog once.
/// Existing rows (including console edits) are never overwritten.
pub async fn seed_builtins(db: &SqlitePool) -> Result<(), String> {
    let now = now_ms();
    let gd_config = json!({
        "eds_url": "http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL",
        "authorize_path": "/EPG/oauth/v2/authorize",
        "token_path": "/EPG/oauth/v2/token",
        "channel_list_path": "/EPG/jsp/getchannellistHWCTC.jsp"
    });
    let hi_config = json!({
        "eas_url": "http://zteepg.iptv.hk.hi.cn:8080/iptvepg/",
        "epg_url": "http://10.255.79.11:8080/iptvepg/",
        "eas_ip": "10.255.75.70",
        "ua": "Mozilla/5.0 (X11; Linux x86_64; ChromiumBrowser) AppleWebKit/534.24 (KHTML, like Gecko) Safari/534.24 SkWebKit-HA-CU",
        "stbtype": "Z86",
        "challenge_path": "platform/getencrypttoken.jsp",
        "auth_path": "platform/auth.jsp",
        "portal_auth_path": "function/funcportalauth.jsp",
        "channel_path": "function/frameset_builder.jsp",
        "epg_prevue_path": "frame80/channel/ztedatajsp/prevueList.jsp",
        "cipher": "des-ecb-pkcs5",
        "password_pad": "0",
        "epg_window_past_days": 7,
        "epg_window_future_days": 2,
        "epg_request_delay_ms": 250,
        "epg_concurrency": 2
    });
    let sh_config = json!({
        "auth_host": "222.68.208.73:7001",
        "log_auth_path": "/iptv3a/4kLogAuth.do",
        "ott_auth_path": "/iptv3a/ottauth",
        "epg_index_path": "/iptvepg/function/index.jsp",
        "epg_portal_auth_path": "/iptvepg/function/funcportalauth.jsp",
        "channel_ajax_path": "/function/ajax/epg7getChannelByAjax.jsp",
        "channel_cate_id": "000406",
        "stb_type": "B860A",
        "ua": "webkit;Resolution(PAL,720P,1080P,2106P,4K)",
        "aes_key_plain": "123456",
        "magic_code": "CTC",
        "update_time": "20230301175307",
        "token_insert_index": 7,
        "token_insert_str": "37AE",
        "rsa_private_key_pem": "",
        "epg_window_past_days": 7,
        "epg_window_future_days": 3,
        "epg_page_limit": 2000,
        "epg_request_delay_ms": 500,
        "epg_concurrency": 1,
        "uid_pattern": "^[0-9]{8}@etv[0-9]$",
        "sn_pattern": "^000[34][0-9A-Za-z]{20}$"
    });
    let sc_config = json!({
        "eds_url": "http://182.138.3.142:8082/EDS/jsp/AuthenticationURL",
        "authorize_path": "/EPG/oauth/v2/authorize",
        "token_path": "/EPG/oauth/v2/token",
        "channel_list_path": "/EPG/jsp/getchannellistHWCTC.jsp"
    });
    let hn_config = json!({
        "base_url": "http://10.255.9.200",
        "channels_path": "/IPTV_EPG/Channel/GetChannelsList",
        "playbill_path": "/IPTV_EPG/Channel/GetPlaybillsByChannelId",
        "version": "YYS.5.4.1.266.6.HNDXIPTV.0.0_Release_ZTE_4K",
        "area_codes": [
            "430700000000", "430702000000", "430703000000", "430721000000",
            "430722000000", "430723000000", "430724000000", "430725000000",
            "430726000000", "430781000000"
        ],
        "live_query": "zte_offset=30&ispcode=2",
        "catchup_query": "starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}",
        "playbill_max_day": 14,
        "playbill_max_span": 15
    });
    let gdcm_config = json!({
        "channels_url": "http://183.235.16.92:8082/epg/api/custom/getAllChannel2.json",
        "fallback_urls": [
            "http://183.235.16.92:8082/epg/api/custom/getAllChannel.json",
            "http://183.235.11.39:8082/epg/api/custom/getAllChannel2.json",
            "http://183.235.11.39:8082/epg/api/custom/getAllChannel.json"
        ],
        "channels_key": "channels",
        "name_field": "title",
        "id_field": "code",
        "logo_field": "icon",
        "url_fields": ["params.zteurl", "params.hwurl"],
        "epg_url_template": "http://183.235.16.92:8082/epg/api/channel/{code}"
    });
    let bj_config = json!({
        "base_url": "",
        "login_path": "/login",
        "login_content_type": "form",
        "login_fields": {"account": "{account}", "password": "{password}", "stbid": "{stb_id}", "mac": "{stb_mac}"},
        "channels_path": "/channelAcquire",
        "channels_method": "POST",
        "channels_content_type": "form",
        "channels_fields": {"UserID": "{account}", "stbid": "{stb_id}", "UserToken": "{token}"},
        "channels_format": "json",
        "channels_key": "channels",
        "name_field": "name",
        "id_field": "id",
        "url_field": "url",
        "note": "北京联通 channelAcquire：路径/字段名需按当地抓包校准"
    });
    let sd_config = json!({
        "eds_url": "http://27.223.126.136:8082/EDS/jsp/AuthenticationURL",
        "auth_login_path": "/EPG/jsp/authLoginHWCU.jsp",
        "valid_auth_path": "/EPG/jsp/ValidAuthenticationHWCU.jsp",
        "channel_list_path": "/EPG/jsp/getchannellistHWCU.jsp",
        "key_source": "fixed",
        "key_mode": "des8",
        "fixed_key": "",
        "stb_type": "B862AV3.2-U"
    });
    let sdepg_config = json!({
        "epg_xmltv_url": "",
        "note": "山东多源 EPG 聚合（移动/广电/联通/海南移动）；可先作为外部 XMLTV provider 接入"
    });
    let he_config = json!({
        "eds_url": "",
        "key_source": "fixed",
        "key_mode": "3des24",
        "fixed_key": "000000",
        "stb_type": "EC6108V9"
    });
    let hb_config = json!({
        "base_url": "http://121.60.255.6:8080",
        "login_path": "/login",
        "login_content_type": "form",
        "login_fields": {"user_id": "{account}", "password": "{password}", "stbid": "{stb_id}", "mac": "{stb_mac}"},
        "channels_path": "/channels",
        "channels_method": "GET",
        "channels_format": "json",
        "channels_key": "channels",
        "name_field": "name",
        "id_field": "id",
        "url_field": "url",
        "session_ttl_seconds": 3600,
        "note": "湖北电信 Portal 登录：platform_base 已按仓库给出，login/channels 路径与字段名按当地抓包校准"
    });
    let js_config = json!({
        "base_url": "",
        "login_path": "/login",
        "login_content_type": "form",
        "login_fields": {"user_id": "{account}", "password": "{password}", "stbid": "{stb_id}", "mac": "{stb_mac}"},
        "channels_path": "/channels",
        "channels_method": "GET",
        "channels_format": "json",
        "channels_key": "channels",
        "name_field": "name",
        "id_field": "id",
        "url_field": "url",
        "dynamic_portal": true,
        "note": "江苏电信动态 Portal/Session：base_url 由认证后动态发现，路径/字段名按当地抓包校准"
    });
    let jsm_config = json!({
        "channels_url": "",
        "channels_key": "channels",
        "name_field": "title",
        "id_field": "code",
        "url_fields": ["url", "params.url"]
    });
    let cq_config = json!({
        "eds_url": "",
        "key_source": "fixed",
        "key_mode": "3des24",
        "fixed_key": "",
        "stb_type": "EC6108V9U"
    });
    let gz_config = json!({
        "base_url": "",
        "login_path": "",
        "channels_path": "/frameset_builder.jsp",
        "channels_method": "GET",
        "channels_fields": {"user_id": "{account}", "authenticator": "{stb_authenticator}", "stbinfo": "{stb_id}", "stbtype": "{stb_type}", "stbmac": "{stb_mac}"},
        "channels_format": "ctc_setconfig",
        "frameset_variant": true,
        "note": "贵州电信 frameset 门户：直接用抓包参数请求 frameset_builder.jsp 并解析 jsSetConfig/CTCSetConfig"
    });
    let jx_config = json!({
        "eds_url": "",
        "key_source": "password",
        "key_mode": "3des24",
        "stb_type": "EC6108V9"
    });
    let jl_config = json!({
        "eds_url": "",
        "key_source": "password",
        "key_mode": "3des24",
        "stb_type": "EC6108V9"
    });
    let builtins: &[(&str, &str, &str, &str, &str, &str, &Value, &str)] = &[
        (
            "gd",
            "广东电信（中兴 EDS/OAuth）",
            "telecom",
            "中兴",
            AUTH_KIND_EDS_OAUTH_DES3,
            "GD",
            &gd_config,
            "广东全省（21 个地市）已开放电信支持。",
        ),
        (
            "hn",
            "湖南电信（中兴/芒果 JSON 门户）",
            "telecom",
            "中兴/芒果",
            AUTH_KIND_JSON_INVENTORY,
            "HN",
            &hn_config,
            "湖南全省（14 个市州）已开放电信支持。",
        ),
        (
            "sc",
            "四川电信（华为 HWCTC/EDS）",
            "telecom",
            "华为",
            AUTH_KIND_EDS_OAUTH_DES3,
            "SC",
            &sc_config,
            "四川全省（21 个地市州）已开放电信支持；HWCTC 专用认证适配待后续接入。",
        ),
        (
            "hi",
            "海南电信（中兴 iptvepg）",
            "telecom",
            "中兴",
            AUTH_KIND_ZTE_IPTVEPG_DES,
            "HI",
            &hi_config,
            "海南全省 19 个市县已开放电信支持并统一使用本档案；适配器已由贡献者在海南电信专网实机验证。",
        ),
        (
            "sh",
            "上海电信（SMG/4K 两段认证）",
            "telecom",
            "中兴/SMG",
            AUTH_KIND_ZTE_SH_SMG,
            "SH",
            &sh_config,
            "待上海电信专网实测验证后开放城市；平台常量/页面脚本可能随版本变化。",
        ),
        (
            "gdcm",
            "广东移动（免认证 JSON）",
            "mobile",
            "移动/JSON",
            AUTH_KIND_NOAUTH_JSON,
            "GD",
            &gdcm_config,
            "广东移动 21 地市默认启用（免认证 JSON）；EPG 走 /epg/api/channel/<code>。",
        ),
        (
            "bj-unicom",
            "北京联通（Portal 登录）",
            "unicast",
            "联通",
            AUTH_KIND_PORTAL_LOGIN,
            "BJ",
            &bj_config,
            "北京 1 市默认启用；portal_login 适配器待接入。",
        ),
        (
            "sd-unicom",
            "山东联通（华为 HWCTC/HWCU）",
            "unicast",
            "华为",
            AUTH_KIND_HWCTC_3DES,
            "SD",
            &sd_config,
            "山东 16 市默认启用；HWCTC 适配器已实现，按地市填 EDS 地址与 key。",
        ),
        (
            "sd-epg",
            "山东多源 EPG（EPG-only）",
            "cable",
            "聚合",
            AUTH_KIND_EPG_ONLY,
            "SD",
            &sdepg_config,
            "山东 EPG-only 聚合默认启用；频道抓取不适用。",
        ),
        (
            "he-telecom",
            "河北电信（华为 HWCTC）",
            "telecom",
            "华为",
            AUTH_KIND_HWCTC_3DES,
            "HE",
            &he_config,
            "河北 11 市默认启用；HWCTC 3DES（固定 key 000000/999999）。",
        ),
        (
            "hb-telecom",
            "湖北电信（Portal 登录）",
            "telecom",
            "Portal",
            AUTH_KIND_PORTAL_LOGIN,
            "HB",
            &hb_config,
            "湖北 13 市州默认启用；portal_login 适配器待接入。",
        ),
        (
            "js-telecom",
            "江苏电信（动态 Portal）",
            "telecom",
            "动态 Portal",
            AUTH_KIND_PORTAL_LOGIN,
            "JS",
            &js_config,
            "江苏 13 市默认启用；portal_login 适配器待接入。",
        ),
        (
            "js-mobile",
            "江苏移动（免认证 JSON）",
            "mobile",
            "移动/JSON",
            AUTH_KIND_NOAUTH_JSON,
            "JS",
            &jsm_config,
            "江苏 13 市默认启用；需补 channels_url。",
        ),
        (
            "cq-telecom",
            "重庆电信（华为 HWCTC）",
            "telecom",
            "华为",
            AUTH_KIND_HWCTC_3DES,
            "CQ",
            &cq_config,
            "重庆 1 市默认启用；HWCTC 3DES。",
        ),
        (
            "gz-telecom",
            "贵州电信（Portal/frameset）",
            "telecom",
            "Portal",
            AUTH_KIND_PORTAL_LOGIN,
            "GZ",
            &gz_config,
            "贵州 9 市州默认启用；portal_login 适配器待接入。",
        ),
        (
            "jx-telecom",
            "江西电信（华为 HWCTC）",
            "telecom",
            "华为",
            AUTH_KIND_HWCTC_3DES,
            "JX",
            &jx_config,
            "江西 11 市默认启用；HWCTC 3DES（key=ITV 密码）。",
        ),
        (
            "jl-telecom",
            "吉林电信（华为 HWCTC）",
            "telecom",
            "华为",
            AUTH_KIND_HWCTC_3DES,
            "JL",
            &jl_config,
            "吉林 9 市州默认启用；接口待补。",
        ),
    ];
    for &(id, name, operator, platform, auth_kind, province, config, notes) in builtins {
        sqlx::query(
            "INSERT INTO portal_profiles
             (id, name, operator, platform, auth_kind, province_code, config, enabled, builtin, customized, notes, revision, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, 1, 0, ?, 1, ?)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name, operator=excluded.operator, platform=excluded.platform,
               auth_kind=excluded.auth_kind, province_code=excluded.province_code,
               config=excluded.config, notes=excluded.notes, updated_at_ms=excluded.updated_at_ms
             WHERE portal_profiles.builtin = 1 AND portal_profiles.customized = 0",
        )
        .bind(id)
        .bind(name)
        .bind(operator)
        .bind(platform)
        .bind(auth_kind)
        .bind(province)
        .bind(config.to_string())
        .bind(notes)
        .bind(now)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    }

    // (province_code, province_name, city_code, city_alias, city_name, profile, supported)
    let gd_cities: [(&str, &str, bool); 21] = [
        ("440100", "GZ", true),
        ("440200", "SG", true),
        ("440300", "SZ", true),
        ("440400", "ZH", true),
        ("440500", "ST", true),
        ("440600", "FS", true),
        ("440700", "JM", true),
        ("440800", "ZJ", true),
        ("440900", "MM", true),
        ("441200", "ZQ", true),
        ("441300", "HZ", true),
        ("441400", "MZ", true),
        ("441500", "SW", true),
        ("441600", "HY", true),
        ("441700", "YJ", true),
        ("441800", "QY", true),
        ("441900", "DG", true),
        ("442000", "ZS", true),
        ("445100", "CZ", true),
        ("445200", "JY", true),
        ("445300", "YF", true),
    ];
    let gd_names = [
        "广州", "韶关", "深圳", "珠海", "汕头", "佛山", "江门", "湛江", "茂名", "肇庆", "惠州",
        "梅州", "汕尾", "河源", "阳江", "清远", "东莞", "中山", "潮州", "揭阳", "云浮",
    ];
    for (i, (code, alias, supported)) in gd_cities.iter().enumerate() {
        seed_region(db, "GD", "广东", code, alias, gd_names[i], "telecom", "gd", *supported, now)
            .await?;
    }
    let hn_cities: [(&str, &str, bool); 14] = [
        ("430100", "CS", true),
        ("430200", "ZZ", true),
        ("430300", "XT", true),
        ("430400", "HY", true),
        ("430500", "SY", true),
        ("430600", "YY", true),
        ("430700", "CD", true),
        ("430800", "ZJJ", true),
        ("430900", "YYI", true),
        ("431000", "CZ", true),
        ("431100", "YZ", true),
        ("431200", "HH", true),
        ("431300", "LD", true),
        ("433100", "XX", true),
    ];
    let hn_names = [
        "长沙", "株洲", "湘潭", "衡阳", "邵阳", "岳阳", "常德", "张家界", "益阳", "郴州",
        "永州", "怀化", "娄底", "湘西土家族苗族自治州",
    ];
    for (i, (code, alias, supported)) in hn_cities.iter().enumerate() {
        seed_region(db, "HN", "湖南", code, alias, hn_names[i], "telecom", "hn", *supported, now)
            .await?;
    }
    let sc_cities: [(&str, &str, bool); 21] = [
        ("510100", "CD", true),
        ("510300", "ZG", true),
        ("510400", "PZH", true),
        ("510500", "LZ", true),
        ("510600", "DY", true),
        ("510700", "MY", true),
        ("510800", "GY", true),
        ("510900", "SN", true),
        ("511000", "NJ", true),
        ("511100", "LS", true),
        ("511300", "NC", true),
        ("511400", "MS", true),
        ("511500", "YB", true),
        ("511600", "GA", true),
        ("511700", "DZ", true),
        ("511800", "YA", true),
        ("511900", "BZ", true),
        ("512000", "ZY", true),
        ("513200", "AB", true),
        ("513300", "GZ", true),
        ("513400", "LSH", true),
    ];
    let sc_names = [
        "成都", "自贡", "攀枝花", "泸州", "德阳", "绵阳", "广元", "遂宁", "内江", "乐山",
        "南充", "眉山", "宜宾", "广安", "达州", "雅安", "巴中", "资阳", "阿坝", "甘孜", "凉山",
    ];
    for (i, (code, alias, supported)) in sc_cities.iter().enumerate() {
        seed_region(db, "SC", "四川", code, alias, sc_names[i], "telecom", "sc", *supported, now)
            .await?;
    }
    // Hainan: all 19 catalog cities/counties use the single current `hi`
    // portal profile (the 4 prefecture cities plus 15 county-level cities /
    // counties). Aliases are unique within HI + telecom and match the short
    // names used by the region rows.
    for (code, alias, name) in [
        ("460100", "HK", "海口"),
        ("460200", "SY", "三亚"),
        ("460300", "SS", "三沙"),
        ("460400", "DZ", "儋州"),
        ("469001", "WZS", "五指山"),
        ("469002", "QH", "琼海"),
        ("469005", "WC", "文昌"),
        ("469006", "WN", "万宁"),
        ("469007", "DF", "东方"),
        ("469021", "DA", "定安"),
        ("469022", "TC", "屯昌"),
        ("469023", "CM", "澄迈"),
        ("469024", "LG", "临高"),
        ("469025", "BS", "白沙"),
        ("469026", "CJ", "昌江"),
        ("469027", "LD", "乐东"),
        ("469028", "LS", "陵水"),
        ("469029", "BT", "保亭"),
        ("469030", "QZ", "琼中"),
    ] {
        seed_region(db, "HI", "海南", code, alias, name, "telecom", "hi", true, now)
            .await?;
    }
    // Any legacy/custom Hainan telecom row bound to an old profile is moved
    // onto the current `hi` profile so the whole province references one
    // consistent portal definition.
    sqlx::query(
        "UPDATE portal_regions SET profile_id = 'hi', updated_at_ms = ?
          WHERE province_code = 'HI' AND operator = 'telecom' AND profile_id != 'hi'",
    )
    .bind(now)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    seed_region(db, "SH", "上海", "310100", "SH", "上海", "telecom", "sh", true, now)
        .await?;
    // Upgraded profiles: every catalog city of the province defaults to open
    // (`supported = 1`) so the operator data loads visible/selected by default.
    for (province, operator, profile) in [
        ("GD", "mobile", "gdcm"),
        ("BJ", "unicast", "bj-unicom"),
        ("SD", "unicast", "sd-unicom"),
        ("SD", "cable", "sd-epg"),
        ("HE", "telecom", "he-telecom"),
        ("HB", "telecom", "hb-telecom"),
        ("JS", "telecom", "js-telecom"),
        ("JS", "mobile", "js-mobile"),
        ("CQ", "telecom", "cq-telecom"),
        ("GZ", "telecom", "gz-telecom"),
        ("JX", "telecom", "jx-telecom"),
        ("JL", "telecom", "jl-telecom"),
    ] {
        seed_province_regions(db, province, operator, profile, true, now).await?;
    }
    crate::region_catalog::seed(db).await?;
    // The three-line home setup also needs rows for the other operators. They
    // start unsupported until a real line is tested and its profile is added;
    // the console can flip them to supported without rebuilding.
    for (province, pname, code, alias, cname, profile) in [
        ("GD", "广东", "441900", "DG", "东莞", "gd"),
        ("GD", "广东", "440100", "GZ", "广州", "gd"),
        ("HN", "湖南", "430700", "CD", "常德", "hn"),
    ] {
        for op in ["mobile", "unicast"] {
            sqlx::query(
                "INSERT INTO portal_regions
                 (province_code, province_name, city_code, city_alias, city_name, operator, profile_id, supported, customized, notes, updated_at_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?)
                 ON CONFLICT(province_code, city_code, operator, brand, protocol_code, variant) DO UPDATE SET
                   province_name=excluded.province_name, city_alias=excluded.city_alias,
                   city_name=excluded.city_name, profile_id=excluded.profile_id,
                   supported=excluded.supported, notes=excluded.notes, updated_at_ms=excluded.updated_at_ms
                 WHERE portal_regions.customized = 0 AND portal_regions.supported = 0",
            )
            .bind(province)
            .bind(pname)
            .bind(code)
            .bind(alias)
            .bind(cname)
            .bind(op)
            .bind(profile)
            .bind("该运营商暂不支持：请先参考现有城市模板自测线路，并将结果反馈到 GitHub Issue #4，验证后再在控制台升级支持。")
            .bind(now)
            .execute(db)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    invalidate_portal_snapshot();
    Ok(())
}

async fn seed_region(
    db: &SqlitePool,
    province_code: &str,
    province_name: &str,
    city_code: &str,
    city_alias: &str,
    city_name: &str,
    operator: &str,
    profile_id: &str,
    supported: bool,
    now: i64,
) -> Result<(), String> {
    let notes = if supported {
        ""
    } else {
        "暂不支持：可先参考现有城市模板自行测试，并将结果反馈到 GitHub Issue #4"
    };
    sqlx::query(
        "INSERT INTO portal_regions
         (province_code, province_name, city_code, city_alias, city_name, operator, profile_id, supported, customized, notes, updated_at_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)
         ON CONFLICT(province_code, city_code, operator, brand, protocol_code, variant) DO UPDATE SET
           province_name=excluded.province_name, city_alias=excluded.city_alias,
           city_name=excluded.city_name, profile_id=excluded.profile_id,
           supported=excluded.supported, notes=excluded.notes, updated_at_ms=excluded.updated_at_ms
         WHERE portal_regions.customized = 0",
    )
    .bind(province_code)
    .bind(province_name)
    .bind(city_code)
    .bind(city_alias)
    .bind(city_name)
    .bind(operator)
    .bind(profile_id)
    .bind(if supported { 1 } else { 0 })
    .bind(notes)
    .bind(now)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Seed every catalog city of one province for `(operator, profile_id)`.
async fn seed_province_regions(
    db: &SqlitePool,
    province_code: &str,
    operator: &str,
    profile_id: &str,
    supported: bool,
    now: i64,
) -> Result<(), String> {
    let Some((_, province_name, cities)) = crate::region_catalog::PROVINCES
        .iter()
        .find(|entry| entry.0 == province_code)
    else {
        return Ok(());
    };
    for &(city_code, city_name) in cities.iter() {
        seed_region(
            db,
            province_code,
            province_name,
            city_code,
            "",
            city_name,
            operator,
            profile_id,
            supported,
            now,
        )
        .await?;
    }
    Ok(())
}

fn unsupported_message(province: &str, city: &str, operator: &str, suggested: &str) -> String {
    let label = if city.is_empty() {
        format!("{}（{}）", province, operator)
    } else {
        format!("{}{}（{}）", province, city, operator)
    };
    let template = if suggested.is_empty() {
        "现有城市模板".to_string()
    } else {
        format!("现有城市模板 `{}` ", suggested)
    };
    format!(
        "暂不支持 {label}。建议先参考{template}自行测试线路是否可用，并将测试结果提交到 {}，验证后再升级支持。",
        ISSUE_FEEDBACK_URL
    )
}

/// Resolve the effective portal profile and location for an official interface.
///
/// Legacy rows without province/city inherit them from the profile: `gd` keeps
/// the historical Dongguan default (or uses `service_region` when it names a
/// supported city), `hn` resolves to Changde. A city whose catalog row is
/// missing or not yet supported returns an actionable message.
/// Immutable in-memory snapshot of profiles + regions for hot-path resolution
/// (M3 / P0-2). Rebuilt lazily and invalidated on every write/reload.
struct PortalSnapshot {
    profiles: HashMap<String, PortalProfile>,
    regions: Vec<PortalRegion>,
}

static PORTAL_SNAPSHOT: std::sync::OnceLock<
    std::sync::Mutex<Option<(usize, u32, std::sync::Arc<PortalSnapshot>)>>,
> = std::sync::OnceLock::new();
static PORTAL_SNAPSHOT_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn invalidate_portal_snapshot() {
    PORTAL_SNAPSHOT_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(lock) = PORTAL_SNAPSHOT.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

async fn portal_snapshot(db: &SqlitePool) -> Result<std::sync::Arc<PortalSnapshot>, String> {
    let key = db as *const SqlitePool as usize;
    let gen = PORTAL_SNAPSHOT_GEN.load(std::sync::atomic::Ordering::SeqCst);
    let lock = PORTAL_SNAPSHOT.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some((k, g, snap)) = guard.as_ref() {
            if *k == key && *g == gen {
                return Ok(snap.clone());
            }
        }
    }
    let profiles = list_profiles(db).await?;
    let regions = list_regions(db).await?;
    let snap = std::sync::Arc::new(PortalSnapshot {
        profiles: profiles.into_iter().map(|p| (p.id.clone(), p)).collect(),
        regions,
    });
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((key, gen, snap.clone()));
    }
    Ok(snap)
}

fn snapshot_profile(snap: &PortalSnapshot, id: &str) -> Option<PortalProfile> {
    snap.profiles.get(&id.trim().to_ascii_lowercase()).cloned()
}

fn snapshot_region(
    snap: &PortalSnapshot,
    province_code: &str,
    city_code: &str,
    operator: &str,
) -> Option<PortalRegion> {
    let province = normalize_code(province_code);
    let city = normalize_code(city_code);
    let op = normalize_operator(operator);
    snap.regions
        .iter()
        .filter(|r| {
            r.province_code.eq_ignore_ascii_case(&province)
                && r.operator.eq_ignore_ascii_case(&op)
                && (r.city_code.eq_ignore_ascii_case(&city)
                    || (!r.city_alias.is_empty() && r.city_alias.eq_ignore_ascii_case(&city)))
        })
        .min_by_key(|r| if r.variant.is_empty() { 0 } else { 1 })
        .cloned()
}

pub async fn resolve_portal(
    db: &SqlitePool,
    profile_id: &str,
    province_code: &str,
    city_code: &str,
    operator: &str,
    service_region: &str,
) -> Result<ResolvedPortal, String> {
    let profile_id = {
        let v = profile_id.trim().to_ascii_lowercase();
        if v.is_empty() {
            "gd".to_string()
        } else {
            v
        }
    };
    let snap = portal_snapshot(db).await?;
    let profile = snapshot_profile(&snap, &profile_id)
        .ok_or_else(|| {
            format!(
                "未找到门户档案 `{}`；请先在「设置 → 多运营商支持」中配置该档案，或参考现有城市模板测试后反馈到 {}",
                profile_id, ISSUE_FEEDBACK_URL
            )
        })?;
    if !profile.enabled {
        return Err(format!("门户档案 `{}` 已停用", profile.id));
    }

    let mut province = normalize_code(province_code);
    if province.is_empty() {
        province = profile.province_code.trim().to_ascii_uppercase();
    }
    let mut city = normalize_code(city_code);
    let op = {
        let v = normalize_operator(operator);
        if v.is_empty() {
            profile.operator.clone()
        } else {
            v
        }
    };

    // Legacy rows: derive the city from service_region (DG/GZ/CD/...) or the
    // historical default when the profile covers a single/known city.
    if city.is_empty() {
        let hint = normalize_code(service_region);
        if !hint.is_empty() {
            match snapshot_region(&snap, &province, &hint, &op) {
                Some(found) => city = found.city_code,
                None => {
                    return Err(format!(
                        "无法解析地区短名 `{}`（省 {} / 运营商 {}）；请填写完整 city_code，或参考 {} 核对地区",
                        service_region.trim(),
                        province,
                        op,
                        ISSUE_FEEDBACK_URL
                    ))
                }
            }
        }
        if city.is_empty() {
            city = match profile.id.as_str() {
                "gd" => "441900".to_string(), // historical Dongguan default
                "hn" => "430700".to_string(), // Changde
                "sc" => "510100".to_string(), // Chengdu
                "hi" => "460100".to_string(), // Haikou
                "sh" => "310100".to_string(), // Shanghai
                _ => {
                    let supported: Vec<_> = snap
                        .regions
                        .iter()
                        .filter(|r| r.profile_id == profile.id && r.supported)
                        .cloned()
                        .collect();
                    if supported.len() == 1 {
                        supported[0].city_code.clone()
                    } else {
                        return Err(format!(
                            "档案 `{}` 覆盖多个城市，请选择省份与城市",
                            profile.id
                        ));
                    }
                }
            };
        }
    }

    let region = snapshot_region(&snap, &province, &city, &op)
        .ok_or_else(|| unsupported_message(&province, &city, &op, &profile.id))?;
    if !region.supported {
        let suggested = if region.profile_id.is_empty() {
            profile.id.clone()
        } else {
            region.profile_id.clone()
        };
        return Err(unsupported_message(
            &region.province_name,
            &region.city_name,
            &region.operator,
            &suggested,
        ));
    }
    let effective_profile_id = if region.profile_id.is_empty() {
        profile.id.clone()
    } else {
        region.profile_id.clone()
    };
    let effective_profile = snapshot_profile(&snap, &effective_profile_id)
        .ok_or_else(|| format!("地区绑定的门户档案 `{}` 不存在", effective_profile_id))?;
    if !effective_profile.enabled {
        return Err(format!("门户档案 `{}` 已停用", effective_profile.id));
    }
    Ok(ResolvedPortal {
        profile: effective_profile,
        province_code: region.province_code.clone(),
        province_name: region.province_name.clone(),
        city_code: region.city_code.clone(),
        city_alias: region.city_alias.clone(),
        city_name: region.city_name.clone(),
        operator: region.operator.clone(),
    })
}

/// Idempotently backfill the new `line_bindings` model from the legacy
/// single-line configuration:
/// - official `eds` interfaces carry `portal_region` / `service_region` /
///   `bind_interface`;
/// - playback NICs lived in `[network] multicast_interface/unicast_interface/
///   fcc_interface` (single global set).
///
/// One line is created per legacy official interface unless a line for the
/// same province/city/operator already exists (then the interface is linked to
/// it). Existing user-created lines and already-migrated interfaces are never
/// overwritten.
pub async fn migrate_legacy_line_bindings(
    db: &SqlitePool,
    settings: &Settings,
) -> Result<usize, String> {
    let rows: Vec<(
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
    )> = sqlx::query_as(
        "SELECT id, COALESCE(name,''), COALESCE(portal_region,''), COALESCE(region,''),
                COALESCE(service_region,''), COALESCE(bind_interface,''),
                COALESCE(province_code,''), COALESCE(city_code,''), COALESCE(operator,''),
                COALESCE(line_id,0)
           FROM iptv_interfaces
          WHERE role = 'official' AND auth_mode = 'eds'",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(0);
    }
    let g_mcast = settings
        .network
        .multicast_interface
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let g_unicast = settings
        .network
        .unicast_interface
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let g_fcc = settings
        .network
        .fcc_interface
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let now = now_ms();
    let mut migrated = 0usize;
    for (
        id,
        name,
        portal_region,
        region,
        service_region,
        bind_interface,
        province_code,
        city_code,
        operator,
        line_id,
    ) in rows
    {
        if line_id > 0 {
            if let Some(existing) = get_line(db, line_id).await? {
                if existing.enabled || !existing.line_key.is_empty() {
                    continue;
                }
            }
        }
        let profile_id = {
            let v = portal_region.trim().to_ascii_lowercase();
            if v.is_empty() { "gd".to_string() } else { v }
        };
        let Some(profile) = get_profile(db, &profile_id).await? else {
            continue;
        };
        let province = {
            let v = normalize_code(&province_code);
            if v.is_empty() { normalize_code(&profile.province_code) } else { v }
        };
        if province.is_empty() {
            continue;
        }
        let op = {
            let v = normalize_operator(&operator);
            if v.is_empty() { profile.operator.clone() } else { v }
        };
        let mut city = normalize_code(&city_code);
        if city.is_empty() {
            let hint = {
                let s = normalize_code(&service_region);
                if s.is_empty() { normalize_code(&region) } else { s }
            };
            if !hint.is_empty() {
                if let Some(found) = find_region_by_city(db, &province, &hint, &op).await? {
                    city = found.city_code;
                }
            }
            if city.is_empty() {
                city = match profile.id.as_str() {
                    "gd" => "441900".to_string(),
                    "hn" => "430700".to_string(),
                    "sc" => "510100".to_string(),
                    "hi" => "460100".to_string(),
                    "sh" => "310100".to_string(),
                    _ => String::new(),
                };
            }
        }
        if city.is_empty() {
            continue;
        }
        // Reuse an existing line for the same location/operator, if any.
        let lines = list_lines(db).await?;
        let existing = lines.iter().find(|l| {
            l.province_code.eq_ignore_ascii_case(&province)
                && l.city_code.eq_ignore_ascii_case(&city)
                && l.operator.eq_ignore_ascii_case(&op)
                && l.level == "city"
        });
        let line_id = if let Some(line) = existing {
            line.id
        } else {
            let primary = {
                let b = bind_interface.trim();
                if !b.is_empty() {
                    b.to_string()
                } else if !g_mcast.is_empty() {
                    g_mcast.clone()
                } else if !g_unicast.is_empty() {
                    g_unicast.clone()
                } else if !g_fcc.is_empty() {
                    g_fcc.clone()
                } else {
                    String::new()
                }
            };
            if primary.is_empty() {
                continue;
            }
            let portal_iface = {
                let b = bind_interface.trim();
                if b.is_empty() { primary.clone() } else { b.to_string() }
            };
            let mcast = if g_mcast.is_empty() { primary.clone() } else { g_mcast.clone() };
            let unicast = if g_unicast.is_empty() { primary.clone() } else { g_unicast.clone() };
            let fcc = if g_fcc.is_empty() { primary.clone() } else { g_fcc.clone() };
            let line_name = {
                let n = name.trim();
                if n.is_empty() {
                    format!("{}（旧单线路迁移）", profile.name)
                } else {
                    format!("{}（旧单线路迁移）", n)
                }
            };
            match upsert_line(
                db,
                LineInput {
                    line_key: Some(format!("legacy-{}", id)),
                    name: Some(line_name),
                    province_code: Some(province.clone()),
                    city_code: Some(city.clone()),
                    operator: Some(op.clone()),
                    level: Some("city".into()),
                    profile_id: Some(profile.id.clone()),
                    interface: Some(primary),
                    portal_interface: Some(portal_iface),
                    multicast_interface: Some(mcast),
                    unicast_interface: Some(unicast),
                    fcc_interface: Some(fcc),
                    priority: Some(100),
                    enabled: Some(true),
                    fallback_policy: Some("global".into()),
                    notes: Some(format!("由旧单线路接口 #{} 自动迁移", id)),
                },
                None,
            )
            .await
            {
                Ok(line) => line.id,
                Err(e) => {
                    tracing::warn!("legacy line migration for interface {} failed: {}", id, e);
                    continue;
                }
            }
        };
        sqlx::query(
            "UPDATE iptv_interfaces SET line_id = ?, province_code = ?, city_code = ?, operator = ?,
               portal_region = ?, bind_interface = CASE WHEN TRIM(bind_interface) = '' THEN ? ELSE bind_interface END,
               updated_at_ms = ? WHERE id = ?",
        )
        .bind(line_id)
        .bind(&province)
        .bind(&city)
        .bind(&op)
        .bind(&profile.id)
        .bind(&bind_interface)
        .bind(now)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
        migrated += 1;
    }
    if migrated > 0 {
        tracing::info!(
            "migrated {} legacy official interface(s) into line_bindings",
            migrated
        );
    }
    Ok(migrated)
}

/// Per-operator NIC candidates for the line-binding editor.
///
/// The mapping is data-driven: interfaces already bound to this operator's
/// lines are the operator's available NICs (so the editor only offers those).
/// Before a role has ever been bound for the operator, compatible host NICs
/// are returned as candidates so the first line can be configured; the UI
/// labels this fallback explicitly.
pub async fn operator_interfaces(
    db: &SqlitePool,
    operator: &str,
) -> Result<Value, String> {
    let op = normalize_operator(operator);
    if !OPERATORS.contains(&op.as_str()) {
        return Err(format!("不支持的运营商类型：{op}"));
    }
    let lines = list_lines(db).await?;
    let mut assigned = serde_json::Map::new();
    for role in ["portal", "multicast", "unicast", "fcc"] {
        let mut vals: Vec<String> = Vec::new();
        for line in &lines {
            if !line.operator.eq_ignore_ascii_case(&op) {
                continue;
            }
            let specific = match role {
                "portal" => &line.portal_interface,
                "multicast" => &line.multicast_interface,
                "unicast" => &line.unicast_interface,
                _ => &line.fcc_interface,
            };
            // A role with no explicit override inherits the line's primary
            // interface; expose that effective NIC as the operator's bound NIC.
            let v = if specific.trim().is_empty() {
                &line.interface
            } else {
                specific
            };
            let v = v.trim();
            if !v.is_empty() && !vals.iter().any(|x| x == v) {
                vals.push(v.to_string());
            }
        }
        assigned.insert(role.to_string(), json!(vals));
    }
    let host = crate::net_ifaces::list();
    // Free selection: every non-loopback host interface is offered for every
    // role; interfaces already bound to this operator are listed first and
    // remain discoverable through `assigned`.
    let host_names: Vec<String> = host
        .iter()
        .filter(|i| !i.loopback)
        .map(|i| i.name.clone())
        .collect();
    let candidates_for = |role: &str| -> Vec<String> {
        let mut vals: Vec<String> = Vec::new();
        if let Some(arr) = assigned.get(role).and_then(|v| v.as_array()) {
            for v in arr.iter().filter_map(|x| x.as_str()) {
                if !vals.iter().any(|x| x == v) {
                    vals.push(v.to_string());
                }
            }
        }
        for name in &host_names {
            if !vals.iter().any(|x| x == name) {
                vals.push(name.clone());
            }
        }
        vals
    };
    let candidates = json!({
        "portal": candidates_for("portal"),
        "multicast": candidates_for("multicast"),
        "unicast": candidates_for("unicast"),
        "fcc": candidates_for("fcc"),
    });
    Ok(json!({
        "operator": op,
        "assigned": Value::Object(assigned),
        "candidates": candidates,
        "host": host,
        "host_names": host_names,
    }))
}

/// GET /api/portal/operator-interfaces?operator=telecom
pub async fn api_operator_interfaces(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let operator = q.get("operator").map(String::as_str).unwrap_or("telecom");
    match operator_interfaces(&state.db, operator).await {
        Ok(v) => ApiResponse::success(v).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// Runtime operator mode: single-operator vs multi-operator.
///
/// Derived from enabled line bindings first (distinct operators), then falls
/// back to enabled official interfaces (legacy/migrated rows). Zero or one
/// distinct operator = single; two or more = multi.
pub async fn operator_mode(db: &SqlitePool) -> Value {
    let lines = list_lines(db).await.unwrap_or_default();
    let mut ops: Vec<String> = Vec::new();
    let mut enabled_lines = 0usize;
    for l in &lines {
        if !l.enabled {
            continue;
        }
        enabled_lines += 1;
        let op = l.operator.trim().to_ascii_lowercase();
        if !op.is_empty() && !ops.contains(&op) {
            ops.push(op);
        }
    }
    if ops.is_empty() {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT COALESCE(operator,''), COALESCE(portal_region,'') FROM iptv_interfaces
             WHERE enabled = 1 AND role = 'official'",
        )
        .fetch_all(db)
        .await
        .unwrap_or_default();
        for (op, profile_id) in rows {
            let mut op = op.trim().to_ascii_lowercase();
            if op.is_empty() {
                if let Ok(Some(p)) = get_profile(db, &profile_id).await {
                    op = p.operator;
                }
            }
            if !op.is_empty() && !ops.contains(&op) {
                ops.push(op);
            }
        }
    }
    ops.sort();
    let mode = if ops.len() >= 2 { "multi" } else { "single" };
    let op_label = |code: &str| match code.trim().to_ascii_lowercase().as_str() {
        "telecom" => "电信",
        "mobile" => "移动",
        "unicast" | "unicom" => "联通",
        "cable" => "广电",
        "other" => "其他",
        _ => "",
    };
    // Per-operator summary: enabled interfaces / lines so the overview page can
    // show exactly which operator and interface is configured (without secrets).
    let iface_rows: Vec<(i64, String, String, String, String, String, String, i64, String, i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT i.id, COALESCE(i.name,''), COALESCE(i.role,'official'), COALESCE(i.operator,''),
                COALESCE(i.portal_region,''), COALESCE(i.province_code,''), COALESCE(i.city_code,''),
                COALESCE(i.line_id,0), COALESCE(l.line_key,''), COALESCE(i.enabled,1),
                COALESCE(i.last_fetch_ok,0), COALESCE(i.last_fetch_channels,0),
                COALESCE(i.last_fetch_at_ms,0), COALESCE(i.last_fetch_error,'')
           FROM iptv_interfaces i LEFT JOIN line_bindings l ON l.id = i.line_id
          ORDER BY i.enabled DESC, i.id ASC",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    let mut op_details: Vec<Value> = Vec::new();
    for code in &ops {
        let label = op_label(code);
        let iface_count = iface_rows
            .iter()
            .filter(|r| r.3.trim().eq_ignore_ascii_case(code) && r.9 != 0)
            .count();
        let line_count = lines
            .iter()
            .filter(|l| l.enabled && l.operator.trim().eq_ignore_ascii_case(code))
            .count();
        op_details.push(json!({
            "code": code,
            "label": label,
            "enabled_interfaces": iface_count,
            "enabled_lines": line_count,
        }));
    }
    let interfaces: Vec<Value> = iface_rows
        .iter()
        .map(|(id, name, role, op, profile, province, city, line_id, line_key, enabled, ok, channels, at, err)| {
            json!({
                "id": id,
                "name": name,
                "role": role,
                "operator": op,
                "operator_label": op_label(op),
                "profile_id": profile,
                "province_code": province,
                "city_code": city,
                "line_id": line_id,
                "line_key": line_key,
                "enabled": *enabled != 0,
                "last_fetch_ok": *ok != 0,
                "last_fetch_channels": channels,
                "last_fetch_at_ms": at,
                "last_fetch_error": err,
            })
        })
        .collect();
    json!({
        "mode": mode,
        "operator_count": ops.len(),
        "operators": ops,
        "operator_details": op_details,
        "interfaces": interfaces,
        "line_count": lines.len(),
        "enabled_line_count": enabled_lines,
    })
}

async fn snapshot_portal_data(
    db: &SqlitePool,
    profiles: &[PortalProfile],
    regions: &[PortalRegion],
) -> Result<Value, String> {
    let catalog: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT province_code, province_name, city_code, city_name, sort_order FROM region_catalog ORDER BY sort_order ASC",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let max_rev: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id),0) FROM portal_profile_revisions")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    Ok(json!({
        "profiles": profiles,
        "regions": regions,
        "catalog": catalog,
        "max_revision_id": max_rev,
    }))
}

async fn restore_portal_snapshot(db: &SqlitePool, snapshot: &Value) -> Result<(), String> {
    let profiles: Vec<PortalProfile> = snapshot
        .get("profiles")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let regions: Vec<PortalRegion> = snapshot
        .get("regions")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let catalog: Vec<(String, String, String, String, i64)> = snapshot
        .get("catalog")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let max_rev = snapshot
        .get("max_revision_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(i64::MAX);
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM portal_profiles")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM portal_regions")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM region_catalog")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM portal_profile_revisions WHERE id > ?")
        .bind(max_rev)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    for p in &profiles {
        sqlx::query(
            "INSERT INTO portal_profiles
             (id, name, operator, platform, auth_kind, province_code, config, enabled, builtin, customized, notes, revision, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&p.id)
        .bind(&p.name)
        .bind(&p.operator)
        .bind(&p.platform)
        .bind(&p.auth_kind)
        .bind(&p.province_code)
        .bind(p.config.to_string())
        .bind(if p.enabled { 1 } else { 0 })
        .bind(if p.builtin { 1 } else { 0 })
        .bind(if p.customized { 1 } else { 0 })
        .bind(&p.notes)
        .bind(p.revision)
        .bind(p.updated_at_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    for r in &regions {
        sqlx::query(
            "INSERT INTO portal_regions
             (province_code, province_name, city_code, city_alias, city_name, operator, profile_id, supported, customized, notes, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&r.province_code)
        .bind(&r.province_name)
        .bind(&r.city_code)
        .bind(&r.city_alias)
        .bind(&r.city_name)
        .bind(&r.operator)
        .bind(&r.profile_id)
        .bind(if r.supported { 1 } else { 0 })
        .bind(if r.customized { 1 } else { 0 })
        .bind(&r.notes)
        .bind(r.updated_at_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    for (pc, pn, cc, cn, order) in &catalog {
        sqlx::query(
            "INSERT INTO region_catalog (province_code, province_name, city_code, city_name, sort_order)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(pc)
        .bind(pn)
        .bind(cc)
        .bind(cn)
        .bind(order)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    invalidate_portal_snapshot();
    Ok(())
}

const KEY_PORTAL_DATA_META: &str = "portal_data_meta";

/// Metadata of the last operator-data update (source, timestamp, counts).
pub async fn portal_data_meta(db: &SqlitePool) -> Value {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(KEY_PORTAL_DATA_META)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();
    raw.and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .unwrap_or_else(|| json!({"source": "builtin", "note": "内置种子数据"}))
}

async fn save_portal_data_meta(db: &SqlitePool, meta: &Value) {
    let _ = sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(KEY_PORTAL_DATA_META)
    .bind(meta.to_string())
    .execute(db)
    .await;
}

struct UpdateBusyGuard;
impl Drop for UpdateBusyGuard {
    fn drop(&mut self) {
        UPDATE_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
static UPDATE_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Province code (GB/T 2260 2-digit) -> (legacy abbr, display name).
const PROVINCE_ABBR: &[(&str, &str, &str)] = &[
    ("11", "BJ", "北京"), ("12", "TJ", "天津"), ("13", "HE", "河北"), ("14", "SX", "山西"),
    ("15", "NM", "内蒙古"), ("21", "LN", "辽宁"), ("22", "JL", "吉林"), ("23", "HL", "黑龙江"),
    ("31", "SH", "上海"), ("32", "JS", "江苏"), ("33", "ZJ", "浙江"), ("34", "AH", "安徽"),
    ("35", "FJ", "福建"), ("36", "JX", "江西"), ("37", "SD", "山东"), ("41", "HA", "河南"),
    ("42", "HB", "湖北"), ("43", "HN", "湖南"), ("44", "GD", "广东"), ("45", "GX", "广西"),
    ("46", "HI", "海南"), ("50", "CQ", "重庆"), ("51", "SC", "四川"), ("52", "GZ", "贵州"),
    ("53", "YN", "云南"), ("54", "XZ", "西藏"), ("61", "SN", "陕西"), ("62", "GS", "甘肃"),
    ("63", "QH", "青海"), ("64", "NX", "宁夏"), ("65", "XJ", "新疆"), ("71", "TW", "台湾"),
    ("81", "HK", "香港"), ("82", "MO", "澳门"),
];

fn province_lookup(code: &str) -> Option<(&'static str, &'static str)> {
    PROVINCE_ABBR.iter().find(|(c, _, _)| *c == code).map(|(_, a, n)| (*a, *n))
}

/// Convert a standardized v3 data package into the legacy v1 package shape
/// accepted by `update_portal_data` (numeric province codes -> legacy abbr,
/// new operator codes -> legacy storage codes, canonical profile ids ->
/// stable profile ids). Unknown/unsupported values are rejected, never guessed.
pub fn convert_v3_package(pkg: &Value) -> Result<Value, String> {
    let empty: Vec<Value> = Vec::new();
    let mut code_to_abbr: HashMap<String, String> = HashMap::new();
    let mut code_to_name: HashMap<String, String> = HashMap::new();
    for (c, a, n) in PROVINCE_ABBR {
        code_to_abbr.insert((*c).to_string(), (*a).to_string());
        code_to_name.insert((*c).to_string(), (*n).to_string());
    }
    if let Some(arr) = pkg.get("provinces").and_then(|v| v.as_array()) {
        for p in arr {
            if let (Some(c), Some(a)) = (
                p.get("code").and_then(|v| v.as_str()),
                p.get("abbr").and_then(|v| v.as_str()),
            ) {
                code_to_abbr.insert(c.to_ascii_uppercase(), a.to_ascii_uppercase());
                if let Some(n) = p.get("name").and_then(|v| v.as_str()) {
                    code_to_name.insert(c.to_ascii_uppercase(), n.to_string());
                }
            }
        }
    }
    let mut city_alias: HashMap<String, String> = HashMap::new();
    let mut city_name: HashMap<String, String> = HashMap::new();
    if let Some(arr) = pkg.get("cities").and_then(|v| v.as_array()) {
        for c in arr {
            if let Some(code) = c.get("code").and_then(|v| v.as_str()) {
                if let Some(a) = c.get("short_name").and_then(|v| v.as_str()) {
                    if !a.trim().is_empty() {
                        city_alias.insert(code.to_ascii_uppercase(), a.trim().to_ascii_uppercase());
                    }
                }
                if let Some(n) = c.get("name").and_then(|v| v.as_str()) {
                    city_name.insert(code.to_ascii_uppercase(), n.to_string());
                }
            }
        }
    }
    let mut canonical_to_id: HashMap<String, String> = HashMap::new();
    if let Some(map) = pkg.pointer("/aliases/canonical_to_id").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(id) = v.as_str() {
                canonical_to_id.insert(k.to_ascii_lowercase(), id.to_ascii_lowercase());
            }
        }
    }

    let mut profiles_out: Vec<Value> = Vec::new();
    for p in pkg.get("profiles").and_then(|v| v.as_array()).unwrap_or(&empty) {
        let id = p
            .get("id")
            .or_else(|| p.get("legacy_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "v3 profile 缺少 id".to_string())?
            .to_ascii_lowercase();
        let name = p
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("v3 profile `{id}` 缺少 name"))?;
        let op_raw = p.get("operator").and_then(|v| v.as_str()).unwrap_or("telecom");
        let operator = normalize_operator(op_raw);
        if !OPERATORS.contains(&operator.as_str()) {
            return Err(format!("v3 profile `{id}` 的运营商 `{op_raw}` 不受支持"));
        }
        let prov_raw = p.get("province_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_uppercase();
        let province_code = if prov_raw.chars().all(|c| c.is_ascii_digit()) && prov_raw.len() == 2 {
            code_to_abbr
                .get(&prov_raw)
                .cloned()
                .ok_or_else(|| format!("v3 profile `{id}` 的省份代码 `{prov_raw}` 无效"))?
        } else {
            prov_raw
        };
        let auth_kind = p
            .get("auth_kind")
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("v3 profile `{id}` 缺少 auth_kind"))?;
        let platform = p
            .get("platform")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .unwrap_or_else(|| {
                let vendor = p.get("vendor").and_then(|v| v.as_str()).unwrap_or("");
                let hw = p.get("hardware").and_then(|v| v.as_str()).unwrap_or("");
                match (vendor.is_empty(), hw.is_empty()) {
                    (false, false) => format!("{vendor}/{hw}"),
                    (false, true) => vendor.to_string(),
                    (true, false) => hw.to_string(),
                    (true, true) => String::new(),
                }
            });
        let mut item = json!({
            "id": id,
            "name": name,
            "operator": operator,
            "platform": platform,
            "auth_kind": auth_kind,
            "province_code": province_code,
            "enabled": p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
            "notes": p.get("notes").and_then(|v| v.as_str()).unwrap_or(""),
            "canonical_id": p.get("canonical_id").and_then(|v| v.as_str()).unwrap_or(""),
            "variant": p.get("variant").and_then(|v| v.as_str()).unwrap_or(""),
            "protocol_code": p.get("protocol_code").and_then(|v| v.as_str()).unwrap_or(""),
            "brand": p.get("brand").and_then(|v| v.as_str()).unwrap_or(""),
            "status": p.get("status").and_then(|v| v.as_str()).unwrap_or("configured"),
            "config_ready": p.get("config_ready").and_then(|v| v.as_bool()).unwrap_or(true),
            "auth_kind_override": p.get("auth_kind_override").and_then(|v| v.as_bool()).unwrap_or(false),
            "override_reason": p.get("override_reason").and_then(|v| v.as_str()).unwrap_or(""),
            "default_city_code": p.get("default_city_code").and_then(|v| v.as_str()).unwrap_or(""),
        });
        if let Some(cfg) = p.get("config").filter(|v| v.is_object()) {
            item["config"] = cfg.clone();
        }
        profiles_out.push(item);
    }

    let mut regions_out: Vec<Value> = Vec::new();
    let mut region_rows: Vec<&Value> = Vec::new();
    match pkg.get("regions") {
        Some(Value::Array(arr)) => region_rows.extend(arr.iter()),
        Some(Value::Object(map)) => {
            for v in map.values() {
                if let Some(arr) = v.as_array() {
                    region_rows.extend(arr.iter());
                }
            }
        }
        _ => {}
    }
    for r in region_rows {
        let prov_raw = r.get("province_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_uppercase();
        let province_code = if prov_raw.chars().all(|c| c.is_ascii_digit()) && prov_raw.len() == 2 {
            code_to_abbr
                .get(&prov_raw)
                .cloned()
                .ok_or_else(|| format!("v3 region 省份代码 `{prov_raw}` 无效"))?
        } else {
            prov_raw.clone()
        };
        let province_name = r
            .get("province_name")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .or_else(|| code_to_name.get(&prov_raw).cloned())
            .unwrap_or_else(|| province_code.clone());
        let city_code = r
            .get("city_code")
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_ascii_uppercase())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "v3 region 缺少 city_code".to_string())?;
        let cname = r
            .get("city_name")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .or_else(|| city_name.get(&city_code).cloned())
            .unwrap_or_default();
        let alias = r
            .get("city_alias")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .or_else(|| city_alias.get(&city_code).cloned())
            .unwrap_or_default();
        let op_raw = r.get("operator").and_then(|v| v.as_str()).unwrap_or("telecom");
        let operator = normalize_operator(op_raw);
        let pid_raw = r
            .get("profile_id")
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let profile_id = if pid_raw.is_empty() {
            String::new()
        } else {
            canonical_to_id.get(&pid_raw).cloned().unwrap_or(pid_raw)
        };
        regions_out.push(json!({
            "province_code": province_code,
            "province_name": province_name,
            "city_code": city_code,
            "city_alias": alias,
            "city_name": cname,
            "operator": operator,
            "profile_id": profile_id,
            "supported": r.get("supported").and_then(|v| v.as_bool()).unwrap_or(false),
            "notes": r.get("notes").and_then(|v| v.as_str()).unwrap_or(""),
            "brand": r.get("brand").and_then(|v| v.as_str()).unwrap_or(""),
            "protocol_code": r.get("protocol_code").and_then(|v| v.as_str()).unwrap_or(""),
            "variant": r.get("variant").and_then(|v| v.as_str()).unwrap_or(""),
            "placeholder": r.get("placeholder").and_then(|v| v.as_bool()).unwrap_or(false),
            "suggested_profile_id": r.get("suggested_profile_id").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }
    Ok(json!({"schema_version": 1, "profiles": profiles_out, "regions": regions_out}))
}

/// Default external portal data directory: `OMNI_PORTAL_DATA_DIR` env var, or
/// `/etc/omni-iptv/portals` when present. Returns None when unset/missing.
pub fn default_portal_data_dir() -> Option<std::path::PathBuf> {
    if let Ok(v) = std::env::var("OMNI_PORTAL_DATA_DIR") {
        let v = v.trim();
        if !v.is_empty() {
            return Some(std::path::PathBuf::from(v));
        }
    }
    let p = std::path::PathBuf::from("/etc/omni-iptv/portals");
    if p.is_dir() { Some(p) } else { None }
}

fn read_json_value(path: &std::path::Path) -> Result<Value, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("解析 {} 失败：{e}", path.display()))
}

/// Read a v3 data directory (profiles.json or profiles/*.json, regions shards
/// or regions.json, optional aliases/provinces/cities) into one v3 package.
pub fn read_portal_data_dir(dir: &std::path::Path) -> Result<Value, String> {
    let profiles: Value = if dir.join("profiles.json").is_file() {
        read_json_value(&dir.join("profiles.json"))?
    } else if dir.join("profiles").is_dir() {
        let mut arr: Vec<Value> = Vec::new();
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("profiles"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        for f in files {
            let v = read_json_value(&f)?;
            match v {
                Value::Array(items) => arr.extend(items),
                Value::Object(_) => arr.push(v),
                _ => return Err(format!("{} 内容必须是对象或数组", f.display())),
            }
        }
        Value::Array(arr)
    } else {
        return Err("数据目录缺少 profiles.json 或 profiles/".into());
    };
    let regions: Value = if dir.join("regions").is_dir() {
        let mut rows: Vec<Value> = Vec::new();
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("regions"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        for f in files {
            match read_json_value(&f)? {
                Value::Array(items) => rows.extend(items),
                _ => return Err(format!("{} 内容必须是数组", f.display())),
            }
        }
        Value::Array(rows)
    } else if dir.join("regions.json").is_file() {
        read_json_value(&dir.join("regions.json"))?
    } else {
        return Err("数据目录缺少 regions/ 或 regions.json".into());
    };
    let mut pkg = json!({"schema_version": 3, "profiles": profiles, "regions": regions});
    for (file, key) in [("aliases.json", "aliases"), ("provinces.json", "provinces"), ("cities.json", "cities")] {
        if dir.join(file).is_file() {
            pkg[key] = read_json_value(&dir.join(file))?;
        }
    }
    Ok(pkg)
}

/// Load the external portal data directory (if configured) into the database.
/// Returns Ok(None) when no directory is configured.
pub async fn load_portal_data_dir(db: &SqlitePool) -> Result<Option<Value>, String> {
    let Some(dir) = default_portal_data_dir() else { return Ok(None) };
    if !dir.is_dir() {
        return Err(format!("数据目录不存在：{}", dir.display()));
    }
    let result = async {
        let pkg = read_portal_data_dir(&dir)?;
        update_portal_data(db, None, Some(pkg)).await
    }
    .await;
    if let Err(e) = &result {
        tracing::warn!(dir = %dir.display(), error = %e, "external portal data directory load failed");
        let _ = sqlx::query(
            "INSERT INTO portal_load_errors (source_path, message, created_at_ms) VALUES (?, ?, ?)",
        )
        .bind(dir.to_string_lossy().to_string())
        .bind(e.clone())
        .bind(now_ms())
        .execute(db)
        .await;
    } else {
        tracing::info!(dir = %dir.display(), "external portal data directory loaded");
    }
    result.map(Some)
}

/// POST /api/portal/regions/reset-customized — clear the `customized` flag of
/// one region row (maintenance; e.g. after an erroneous data-package update).
pub async fn api_reset_region_customized(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let prov = body.get("province_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_uppercase();
    let city = body.get("city_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let op = normalize_operator(body.get("operator").and_then(|v| v.as_str()).unwrap_or(""));
    if prov.is_empty() || city.is_empty() || op.is_empty() {
        return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "province_code / city_code / operator 必填").into_response();
    }
    match sqlx::query("UPDATE portal_regions SET customized = 0 WHERE province_code = ? AND city_code = ? AND operator = ?")
        .bind(&prov).bind(&city).bind(&op).execute(&state.db).await
    {
        Ok(r) => {
            invalidate_portal_snapshot();
            ApiResponse::success(json!({"updated": r.rows_affected()})).into_response()
        }
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Export the current portal data as a v3 data package (round-trips with
/// `POST /api/portal/data/update`).
pub async fn export_v3_package(db: &SqlitePool) -> Result<Value, String> {
    let op_new = |legacy: &str| -> &'static str {
        match legacy.trim().to_ascii_lowercase().as_str() {
            "telecom" => "ctcc",
            "unicast" | "unicom" => "cucc",
            "mobile" => "cmcc",
            "cable" => "cbn",
            _ => "other",
        }
    };
    let prov_num = |code: &str| -> String {
        let c = code.trim().to_ascii_uppercase();
        PROVINCE_ABBR.iter().find(|(_, a, _)| *a == c).map(|(n, _, _)| n.to_string()).unwrap_or(c)
    };
    let profiles = list_profiles(db).await?;
    let regions = list_regions(db).await?;
    let mut profiles_out = Vec::new();
    let mut canonical_to_id = serde_json::Map::new();
    for p in &profiles {
        let hw: Vec<String> = sqlx::query_scalar("SELECT hardware_code FROM profile_hardware WHERE profile_id = ?")
            .bind(&p.id)
            .fetch_all(db)
            .await
            .unwrap_or_default();
        let hardware_codes = if hw.is_empty() { vec!["generic-generic".to_string()] } else { hw };
        let canonical = if p.canonical_id.is_empty() {
            format!("{}-{}-{}-{}", op_new(&p.operator), p.province_code, if p.brand.is_empty() { "generic" } else { &p.brand }, if p.protocol_code.is_empty() { "pending" } else { &p.protocol_code })
        } else { p.canonical_id.clone() };
        canonical_to_id.insert(canonical.clone(), Value::String(p.id.clone()));
        profiles_out.push(json!({
            "id": p.id,
            "canonical_id": canonical,
            "name": p.name,
            "operator": op_new(&p.operator),
            "brand": p.brand,
            "protocol_code": p.protocol_code,
            "variant": p.variant,
            "auth_kind": p.auth_kind,
            "province_code": prov_num(&p.province_code),
            "status": if p.status.is_empty() { "configured" } else { &p.status },
            "config_ready": p.config_ready,
            "auth_kind_override": p.auth_kind_override,
            "override_reason": p.override_reason,
            "default_city_code": p.default_city_code,
            "hardware_codes": hardware_codes,
            "legacy_hardware": legacy_hw_for_protocol(&p.protocol_code),
            "deprecated": false,
            "revision": p.revision,
            "notes": p.notes,
        }));
    }
    let regions_out: Vec<Value> = regions
        .iter()
        .map(|r| json!({
            "province_code": prov_num(&r.province_code),
            "city_code": r.city_code,
            "city_name": r.city_name,
            "operator": op_new(&r.operator),
            "brand": r.brand,
            "protocol_code": r.protocol_code,
            "variant": r.variant,
            "profile_id": r.profile_id,
            "supported": r.supported,
            "placeholder": r.placeholder,
            "suggested_profile_id": r.suggested_profile_id,
            "legacy_hardware": legacy_hw_for_protocol(&r.protocol_code),
            "notes": r.notes,
        }))
        .collect();
    Ok(json!({
        "schema_version": 3,
        "dataset": "omni-iptv-operator-data-standard",
        "profiles": profiles_out,
        "regions": regions_out,
        "aliases": { "canonical_to_id": Value::Object(canonical_to_id) },
    }))
}

fn legacy_hw_for_protocol(protocol: &str) -> String {
    match protocol {
        "eds-oauth" => "zte-eds-oauth".into(),
        "json-inventory" => "zte-json".into(),
        "hwctc" => "huawei-hwctc".into(),
        "hwcu" => "huawei-hwcu".into(),
        "iptvepg" => "zte-iptvepg".into(),
        "smg-4k" => "smg-4k".into(),
        "noauth-json" => "generic-json".into(),
        "portal-login" => "generic-portal".into(),
        "portal-frameset" => "generic-frameset".into(),
        "epg-only" => "generic-epg-only".into(),
        _ => "generic-pending".into(),
    }
}

pub async fn api_portal_data_export(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match export_v3_package(&state.db).await {
        Ok(v) => ApiResponse::success(v).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// Recent external-data load errors (newest first) for the console error panel.
pub async fn list_load_errors(db: &SqlitePool) -> Result<Vec<Value>, String> {
    let rows = sqlx::query(
        "SELECT id, source_path, message, created_at_ms FROM portal_load_errors ORDER BY id DESC LIMIT 50",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    use sqlx::Row;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "source_path": r.try_get::<String, _>("source_path").unwrap_or_default(),
                "message": r.try_get::<String, _>("message").unwrap_or_default(),
                "created_at_ms": r.try_get::<i64, _>("created_at_ms").unwrap_or(0),
            })
        })
        .collect())
}

pub async fn api_portal_load_errors(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    match list_load_errors(&state.db).await {
        Ok(v) => ApiResponse::success(json!({"errors": v})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// Update operator data independently of the main program binary.
///
/// Sources (in order):
/// 1. `payload` — an inline data package (console/API/offline);
/// 2. `url` — an HTTP(S) JSON data package;
/// 3. neither — re-seed the bundled built-in data (profiles/regions/catalog)
///    and keep existing custom rows.
///
/// The package is validated and applied with a full snapshot; any validation or
/// write failure restores the previous profiles/regions and returns an error.
pub async fn update_portal_data(
    db: &SqlitePool,
    url: Option<&str>,
    payload: Option<Value>,
) -> Result<Value, String> {
    let mut source = "builtin".to_string();
    let mut source_url: Option<String> = None;
    let package: Option<Value> = if let Some(p) = payload {
        source = "payload".into();
        Some(p)
    } else if let Some(u) = url.map(str::trim).filter(|u| !u.is_empty()) {
        source = "url".into();
        source_url = Some(u.to_string());
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            return Err("数据源 URL 必须以 http:// 或 https:// 开头".into());
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client.get(u).send().await.map_err(|e| format!("拉取数据失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("拉取数据失败：HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| format!("读取数据失败：{e}"))?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("数据包过大（上限 4 MB）".into());
        }
        let val: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("数据包 JSON 解析失败：{e}"))?;
        Some(val)
    } else {
        None
    };

    let Some(pkg) = package else {
        // Bundled refresh: seed updates uncustomized builtins + catalog, keeps user data.
        seed_builtins(db).await?;
        let profiles = list_profiles(db).await?;
        let regions = list_regions(db).await?;
        let catalog = list_region_catalog(db).await?;
        let meta = json!({
            "source": source,
            "url": "",
            "schema_version": 1,
            "updated_at_ms": now_ms(),
            "profiles": profiles.len(),
            "regions": regions.len(),
            "provinces": catalog.len(),
        });
        save_portal_data_meta(db, &meta).await;
        return Ok(json!({
            "source": source,
            "applied": true,
            "profiles": profiles.len(),
            "regions": regions.len(),
            "provinces": catalog.len(),
            "data_meta": meta,
            "note": "已刷新内置运营商数据与全国省市目录；自定义档案/地区保留",
        }));
    };

    let raw_pkg = pkg.clone();
    let pkg = match pkg.get("schema_version").and_then(|v| v.as_u64()) {
        Some(3) => convert_v3_package(&pkg)?,
        Some(1) | None => pkg,
        Some(v) => return Err(format!("不支持的数据包版本 schema_version={v}（当前支持 1 / 3）")),
    };
    let profiles_in = pkg
        .get("profiles")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let regions_in = pkg
        .get("regions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if profiles_in.is_empty() && regions_in.is_empty() {
        return Err("数据包必须包含 profiles 或 regions".into());
    }

    // Pre-validate catalog entries before any write so a bad catalog can never
    // leave partially applied profiles/regions.
    let mut catalog_in: Vec<(String, String, String, String)> = Vec::new();
    if let Some(cats) = pkg.get("catalog").and_then(|v| v.as_array()) {
        for c in cats {
            let pc = c.get("province_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_uppercase();
            let pn = c.get("province_name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let cc = c.get("city_code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_uppercase();
            let cn = c.get("city_name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if pc.is_empty() || cc.is_empty() || cn.is_empty() {
                return Err("catalog 条目缺少 province_code/city_code/city_name".into());
            }
            catalog_in.push((pc, pn, cc, cn));
        }
    }
    let before_profiles = list_profiles(db).await?;
    let before_regions = list_regions(db).await?;
    let snapshot = snapshot_portal_data(db, &before_profiles, &before_regions).await?;

    let mut applied_profiles = 0usize;
    let mut applied_regions = 0usize;
    let result: Result<(), String> = async {
        // v3 dictionary/relation tables (best-effort, validated shapes only).
        if raw_pkg.get("schema_version").and_then(|v| v.as_u64()) == Some(3) {
            for p in raw_pkg.get("protocols").and_then(|v| v.as_array()).unwrap_or(&Vec::new()) {
                let code = p.get("code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
                if code.is_empty() { continue; }
                let caps = p.get("capabilities").cloned().unwrap_or_else(|| json!([]));
                let _ = sqlx::query(
                    "INSERT INTO protocols (code, name, auth_kind, capabilities, description, deprecated)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT(code) DO UPDATE SET name=excluded.name, auth_kind=excluded.auth_kind,
                       capabilities=excluded.capabilities, description=excluded.description, deprecated=excluded.deprecated",
                )
                .bind(&code)
                .bind(p.get("name").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(p.get("auth_kind").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(caps.to_string())
                .bind(p.get("description").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(if p.get("deprecated").and_then(|v| v.as_bool()).unwrap_or(false) { 1 } else { 0 })
                .execute(db)
                .await;
            }
            for h in raw_pkg.get("hardware").and_then(|v| v.as_array()).unwrap_or(&Vec::new()) {
                let code = h.get("code").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
                if code.is_empty() { continue; }
                let _ = sqlx::query(
                    "INSERT INTO hardware (code, vendor, model, stb_type, scope, description, source)
                     VALUES (?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT(code) DO UPDATE SET vendor=excluded.vendor, model=excluded.model,
                       stb_type=excluded.stb_type, scope=excluded.scope,
                       description=excluded.description, source=excluded.source",
                )
                .bind(&code)
                .bind(h.get("vendor").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(h.get("model").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(h.get("stb_type").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(h.get("scope").and_then(|v| v.as_str()).unwrap_or("listed"))
                .bind(h.get("description").and_then(|v| v.as_str()).unwrap_or(""))
                .bind(h.get("source").and_then(|v| v.as_str()).unwrap_or(""))
                .execute(db)
                .await;
            }
            for p in raw_pkg.get("profiles").and_then(|v| v.as_array()).unwrap_or(&Vec::new()) {
                let pid = p.get("id").or_else(|| p.get("legacy_id")).and_then(|v| v.as_str())
                    .unwrap_or("").trim().to_ascii_lowercase();
                if pid.is_empty() { continue; }
                if let Some(hws) = p.get("hardware_codes").and_then(|v| v.as_array()) {
                    let _ = sqlx::query("DELETE FROM profile_hardware WHERE profile_id = ?")
                        .bind(&pid).execute(db).await;
                    for hc in hws.iter().filter_map(|v| v.as_str()) {
                        let _ = sqlx::query("INSERT OR IGNORE INTO profile_hardware (profile_id, hardware_code) VALUES (?, ?)")
                            .bind(&pid).bind(hc).execute(db).await;
                    }
                }
                if let Some(proto) = p.get("protocol_code").and_then(|v| v.as_str()) {
                    let _ = sqlx::query("INSERT OR IGNORE INTO profile_protocols (profile_id, protocol_code, is_primary) VALUES (?, ?, 1)")
                        .bind(&pid).bind(proto).execute(db).await;
                }
            }
        }
        for item in &profiles_in {
            let input: ProfileInput = serde_json::from_value(item.clone())
                .map_err(|e| format!("档案字段无效：{e}"))?;
            upsert_profile_internal(db, input, None, false).await?;
            applied_profiles += 1;
        }
        for item in &regions_in {
            let input: RegionInput = serde_json::from_value(item.clone())
                .map_err(|e| format!("地区字段无效：{e}"))?;
            upsert_region_internal(db, input, false).await?;
            applied_regions += 1;
        }
        // Optional catalog update (validated before any write).
        for (idx, (pc, pn, cc, cn)) in catalog_in.iter().enumerate() {
            sqlx::query(
                "INSERT INTO region_catalog (province_code, province_name, city_code, city_name, sort_order)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(province_code, city_code) DO UPDATE SET
                   province_name=excluded.province_name, city_name=excluded.city_name",
            )
            .bind(pc)
            .bind(pn)
            .bind(cc)
            .bind(cn)
            .bind(idx as i64 + 1)
            .execute(db)
            .await
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        let _ = restore_portal_snapshot(db, &snapshot).await;
        return Err(format!("数据更新失败，已回退到更新前数据：{e}"));
    }
    let profiles = list_profiles(db).await?;
    let regions = list_regions(db).await?;
    let catalog = list_region_catalog(db).await?;
    let meta = json!({
        "source": source,
        "url": source_url.clone().unwrap_or_default(),
        "schema_version": 1,
        "updated_at_ms": now_ms(),
        "profiles": profiles.len(),
        "regions": regions.len(),
        "provinces": catalog.len(),
    });
    save_portal_data_meta(db, &meta).await;
    invalidate_portal_snapshot();
    Ok(json!({
        "source": source,
        "applied": true,
        "applied_profiles": applied_profiles,
        "applied_regions": applied_regions,
        "profiles": profiles.len(),
        "regions": regions.len(),
        "provinces": catalog.len(),
        "data_meta": meta,
        "note": "运营商数据已更新并立即生效，无需重启主程序",
    }))
}

/// POST /api/portal/data/update — body `{ "url"?: "...", "data"?: {...} }`
pub async fn api_update_portal_data(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if UPDATE_BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) {
        tracing::warn!("portal data reload rejected: update already in progress");
        return ApiResponse::<Value>::error_with_status(
            StatusCode::CONFLICT,
            "已有运营商数据更新任务正在进行，请稍后再试",
        )
        .into_response();
    }
    let _guard = UpdateBusyGuard;
    let url = body.get("url").and_then(|v| v.as_str());
    let payload = body.get("data").cloned().filter(|v| !v.is_null());
    match update_portal_data(&state.db, url, payload).await {
        Ok(v) => ApiResponse::success(v).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// POST /api/portal/data/reload — reload the external data directory.
pub async fn api_reload_portal_data(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if UPDATE_BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::CONFLICT,
            "已有运营商数据更新任务正在进行，请稍后再试",
        )
        .into_response();
    }
    let _guard = UpdateBusyGuard;
    match load_portal_data_dir(&state.db).await {
        Ok(Some(v)) => {
            tracing::info!(
                profiles = v.get("profiles").and_then(|x| x.as_u64()).unwrap_or(0),
                regions = v.get("regions").and_then(|x| x.as_u64()).unwrap_or(0),
                "portal data reload applied"
            );
            ApiResponse::success(v).into_response()
        }
        Ok(None) => {
            tracing::warn!("portal data reload skipped: no external data directory configured");
            ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "未配置外部数据目录（OMNI_PORTAL_DATA_DIR 或 /etc/omni-iptv/portals）",
            )
            .into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "portal data reload failed");
            ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

// ============================================================================
// Console CRUD API
// ============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProfileInput {
    pub id: Option<String>,
    pub name: Option<String>,
    pub operator: Option<String>,
    pub platform: Option<String>,
    pub auth_kind: Option<String>,
    pub province_code: Option<String>,
    pub config: Option<Value>,
    pub enabled: Option<bool>,
    pub notes: Option<String>,
    pub canonical_id: Option<String>,
    pub variant: Option<String>,
    pub protocol_code: Option<String>,
    pub brand: Option<String>,
    pub status: Option<String>,
    pub config_ready: Option<bool>,
    pub auth_kind_override: Option<bool>,
    pub override_reason: Option<String>,
    pub default_city_code: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RegionInput {
    pub province_code: Option<String>,
    pub province_name: Option<String>,
    pub city_code: Option<String>,
    pub city_alias: Option<String>,
    pub city_name: Option<String>,
    pub operator: Option<String>,
    pub profile_id: Option<String>,
    pub supported: Option<bool>,
    pub notes: Option<String>,
    pub brand: Option<String>,
    pub protocol_code: Option<String>,
    pub variant: Option<String>,
    pub placeholder: Option<bool>,
    pub suggested_profile_id: Option<String>,
}

fn validate_profile_id(id: &str) -> Result<(), String> {
    if !(2..=48).contains(&id.len())
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err("档案 id 必须为 2-48 位小写字母、数字、下划线或连字符".into());
    }
    Ok(())
}

/// Validate the subset of profile config that the compiled auth primitive
/// requires. Invalid rows must never be persisted: a broken profile would make
/// every interface bound to it fail on its next capture.
fn validate_profile_config(auth_kind: &str, config: &Value) -> Result<(), String> {
    let Some(obj) = config.as_object() else {
        return Err("config 必须是 JSON 对象".into());
    };
    let check_url = |key: &str, required: bool| -> Result<(), String> {
        match obj.get(key).and_then(|v| v.as_str()).map(str::trim) {
            Some("") | None if required => Err(format!("config.{key} 必填")),
            Some("") | None => Ok(()),
            Some(v) => {
                if !(v.starts_with("http://") || v.starts_with("https://")) {
                    return Err(format!("config.{key} 必须以 http:// 或 https:// 开头"));
                }
                Ok(())
            }
        }
    };
    let check_path = |key: &str, required: bool| -> Result<(), String> {
        match obj.get(key).and_then(|v| v.as_str()).map(str::trim) {
            Some("") | None if required => Err(format!("config.{key} 必填")),
            Some("") | None => Ok(()),
            Some(v) => {
                if !v.starts_with('/') {
                    return Err(format!("config.{key} 必须以 / 开头"));
                }
                Ok(())
            }
        }
    };
    match auth_kind {
        AUTH_KIND_EDS_OAUTH_DES3 => {
            check_url("eds_url", false)?;
            check_path("authorize_path", false)?;
            check_path("token_path", false)?;
            check_path("channel_list_path", false)?;
        }
        AUTH_KIND_JSON_INVENTORY => {
            check_url("base_url", true)?;
            check_path("channels_path", true)?;
            check_path("playbill_path", true)?;
            match obj.get("area_codes") {
                Some(Value::Array(a)) if !a.is_empty() => {
                    if a.iter().any(|x| !x.is_string()) {
                        return Err("config.area_codes 必须是字符串数组".into());
                    }
                }
                _ => return Err("config.area_codes 必须是非空字符串数组".into()),
            }
            if let Some(v) = obj.get("playbill_max_day").and_then(|v| v.as_u64()) {
                if v < 7 {
                    return Err("config.playbill_max_day 不能小于 7".into());
                }
            }
            if let Some(v) = obj.get("playbill_max_span").and_then(|v| v.as_u64()) {
                if v < 8 {
                    return Err("config.playbill_max_span 不能小于 8".into());
                }
            }
        }
        AUTH_KIND_ZTE_IPTVEPG_DES => {
            check_url("eas_url", true)?;
            check_url("epg_url", true)?;
            if let Some(ip) = obj.get("eas_ip").and_then(|v| v.as_str()) {
                if ip.trim().parse::<std::net::Ipv4Addr>().is_err() {
                    return Err("config.eas_ip 必须是合法 IPv4".into());
                }
            }
            for key in ["channel_path", "epg_prevue_path"] {
                if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
                    if v.trim().is_empty() || v.contains("://") {
                        return Err(format!("config.{key} 必须是相对路径"));
                    }
                }
            }
        }
        AUTH_KIND_ZTE_SH_SMG => {
            if obj
                .get("auth_host")
                .and_then(|v| v.as_str())
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
            {
                return Err("config.auth_host 必填".into());
            }
            if obj
                .get("aes_key_plain")
                .and_then(|v| v.as_str())
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
            {
                return Err("config.aes_key_plain 必填".into());
            }
            if let Some(pem) = obj.get("rsa_private_key_pem").and_then(|v| v.as_str()) {
                if !pem.trim().is_empty() && !pem.contains("BEGIN PRIVATE KEY") {
                    return Err("config.rsa_private_key_pem 不是 PEM 私钥".into());
                }
            }
            if let Some(v) = obj.get("update_time").and_then(|v| v.as_str()) {
                if !v.is_empty() && (v.len() != 14 || !v.chars().all(|c| c.is_ascii_digit())) {
                    return Err("config.update_time 必须是 14 位时间串".into());
                }
            }
            if let Some(v) = obj.get("token_insert_index").and_then(|v| v.as_u64()) {
                if v > 64 {
                    return Err("config.token_insert_index 超出范围".into());
                }
            }
            for key in ["uid_pattern", "sn_pattern"] {
                if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
                    let t = v.trim();
                    if !t.is_empty() && (t.len() > 200 || !t.starts_with('^') || !t.ends_with('$')) {
                        return Err(format!("config.{key} 必须是以 ^ 开头 $ 结尾的正则"));
                    }
                }
            }
        }
        AUTH_KIND_HWCTC_3DES => {
            check_url("eds_url", false)?;
            check_url("base_url", false)?;
            for key in ["auth_login_path", "valid_auth_path", "channel_list_path"] {
                check_path(key, false)?;
            }
            if let Some(v) = obj.get("key_source").and_then(|v| v.as_str()) {
                if !matches!(v.trim(), "password" | "fixed" | "manual") {
                    return Err("config.key_source 必须是 password | fixed | manual".into());
                }
            }
            if let Some(v) = obj.get("key_mode").and_then(|v| v.as_str()) {
                if !matches!(v.trim(), "3des24" | "des8") {
                    return Err("config.key_mode 必须是 3des24 | des8".into());
                }
            }
        }
        AUTH_KIND_NOAUTH_JSON => {
            check_url("channels_url", false)?;
            if let Some(arr) = obj.get("fallback_urls").and_then(|v| v.as_array()) {
                for item in arr {
                    let Some(u) = item.as_str() else {
                        return Err("config.fallback_urls 必须是字符串数组".into());
                    };
                    let u = u.trim();
                    if !(u.starts_with("http://") || u.starts_with("https://")) {
                        return Err("config.fallback_urls 元素必须以 http:// 或 https:// 开头".into());
                    }
                }
            }
            if let Some(arr) = obj.get("url_fields").and_then(|v| v.as_array()) {
                if arr.iter().any(|x| !x.is_string()) {
                    return Err("config.url_fields 必须是字符串数组".into());
                }
            }
            if let Some(tpl) = obj.get("epg_url_template").and_then(|v| v.as_str()) {
                let tpl = tpl.trim();
                if !tpl.is_empty() && !(tpl.starts_with("http://") || tpl.starts_with("https://")) {
                    return Err("config.epg_url_template 必须以 http:// 或 https:// 开头".into());
                }
            }
        }
        AUTH_KIND_PORTAL_LOGIN => {
            check_url("base_url", false)?;
            check_url("login_url", false)?;
            check_url("channels_url", false)?;
        }
        AUTH_KIND_EPG_ONLY => {
            check_url("epg_xmltv_url", false)?;
        }
        AUTH_KIND_DECLARATIVE_FLOW => {
            if let Some(id) = obj.get("flow").and_then(|v| v.as_str()) {
                let id = id.trim();
                if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    return Err("config.flow 标识必须为字母/数字/-/_".into());
                }
            } else if let Some(steps) = obj.get("flow").and_then(|f| f.get("steps")).or_else(|| obj.get("steps")).and_then(|v| v.as_array()) {
                if steps.is_empty() || steps.len() > 64 {
                    return Err("declarative_flow steps 数量必须在 1..=64".into());
                }
                for (i, st) in steps.iter().enumerate() {
                    let url = st.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if url.is_empty() {
                        return Err(format!("flow step {i} 缺少 url"));
                    }
                    if !url.starts_with("http://") && !url.starts_with("https://") && !url.starts_with('{') {
                        return Err(format!("flow step {i} url 必须以 http:// 或 https:// 开头"));
                    }
                }
            } else {
                return Err("declarative_flow 需要 config.flow 标识或 config.flow.steps 数组".into());
            }
        }
        _ => return Err(format!("不支持的鉴权类型 `{auth_kind}`")),
    }
    Ok(())
}

pub async fn upsert_profile(db: &SqlitePool, input: ProfileInput, forced_id: Option<&str>) -> Result<PortalProfile, String> {
    upsert_profile_internal(db, input, forced_id, true).await
}

async fn upsert_profile_internal(
    db: &SqlitePool,
    input: ProfileInput,
    forced_id: Option<&str>,
    mark_customized: bool,
) -> Result<PortalProfile, String> {
    let id = forced_id
        .or(input.id.as_deref())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    validate_profile_id(&id)?;
    let existing = get_profile(db, &id).await?;
    let name = input
        .name
        .or_else(|| existing.as_ref().map(|p| p.name.clone()))
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err("档案名称不能为空".into());
    }
    let operator = normalize_operator(
        input
            .operator
            .as_deref()
            .or_else(|| existing.as_ref().map(|p| p.operator.as_str()))
            .unwrap_or("telecom"),
    );
    if !OPERATORS.contains(&operator.as_str()) {
        return Err(format!("不支持的运营商类型：{operator}"));
    }
    let auth_kind = input
        .auth_kind
        .as_deref()
        .or_else(|| existing.as_ref().map(|p| p.auth_kind.as_str()))
        .unwrap_or(AUTH_KIND_EDS_OAUTH_DES3)
        .trim()
        .to_ascii_lowercase();
    if !AUTH_KINDS.contains(&auth_kind.as_str()) {
        return Err(format!(
            "不支持的鉴权类型 `{auth_kind}`（可用：{}）",
            AUTH_KINDS.join(" | ")
        ));
    }
    let province_code = normalize_code(
        input
            .province_code
            .as_deref()
            .or_else(|| existing.as_ref().map(|p| p.province_code.as_str()))
            .unwrap_or(""),
    );
    let config = input
        .config
        .or_else(|| existing.as_ref().map(|p| p.config.clone()))
        .unwrap_or_else(|| json!({}));
    validate_profile_config(&auth_kind, &config)?;
    let platform = input
        .platform
        .or_else(|| existing.as_ref().map(|p| p.platform.clone()))
        .unwrap_or_default();
    let notes = input
        .notes
        .or_else(|| existing.as_ref().map(|p| p.notes.clone()))
        .unwrap_or_default();
    let enabled = input
        .enabled
        .or_else(|| existing.as_ref().map(|p| p.enabled))
        .unwrap_or(true);
    let builtin = existing.as_ref().map(|p| p.builtin).unwrap_or(false);
    // Console edits mark builtin rows customized; official data-package updates
    // keep the existing flag so future builtin refreshes can still apply.
    let customized = if builtin {
        if mark_customized {
            true
        } else {
            existing.as_ref().map(|p| p.customized).unwrap_or(false)
        }
    } else {
        false
    };
    // Never disable a profile that an enabled line binding still references.
    if !enabled {
        let refs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM line_bindings WHERE enabled = 1 AND profile_id = ?",
        )
        .bind(&id)
        .fetch_one(db)
        .await
        .map_err(|e| e.to_string())?;
        if refs > 0 {
            return Err(format!("档案 `{id}` 仍被 {refs} 条启用的线路绑定引用，不能停用"));
        }
    }
    let revision = existing.as_ref().map(|p| p.revision + 1).unwrap_or(1);
    let pick_str = |inp: Option<&str>, old: Option<&str>| -> String {
        inp.map(str::to_string)
            .or_else(|| old.map(str::to_string))
            .unwrap_or_default()
    };
    let canonical_id = pick_str(input.canonical_id.as_deref(), existing.as_ref().map(|p| p.canonical_id.as_str()));
    let variant = pick_str(input.variant.as_deref(), existing.as_ref().map(|p| p.variant.as_str()));
    let protocol_code = pick_str(input.protocol_code.as_deref(), existing.as_ref().map(|p| p.protocol_code.as_str()));
    let brand = pick_str(input.brand.as_deref(), existing.as_ref().map(|p| p.brand.as_str()));
    let status = {
        let v = pick_str(input.status.as_deref(), existing.as_ref().map(|p| p.status.as_str()));
        if v.is_empty() { "configured".to_string() } else { v }
    };
    let config_ready = input.config_ready.unwrap_or_else(|| existing.as_ref().map(|p| p.config_ready).unwrap_or(true));
    let auth_kind_override = input.auth_kind_override.unwrap_or_else(|| existing.as_ref().map(|p| p.auth_kind_override).unwrap_or(false));
    let override_reason = pick_str(input.override_reason.as_deref(), existing.as_ref().map(|p| p.override_reason.as_str()));
    let default_city_code = pick_str(input.default_city_code.as_deref(), existing.as_ref().map(|p| p.default_city_code.as_str()));
    let now = now_ms();
    sqlx::query(
        "INSERT INTO portal_profiles
         (id, name, operator, platform, auth_kind, province_code, config, enabled, builtin, customized, notes, revision, updated_at_ms,
          canonical_id, variant, protocol_code, brand, status, config_ready, auth_kind_override, override_reason, default_city_code)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
           name=excluded.name, operator=excluded.operator, platform=excluded.platform,
           auth_kind=excluded.auth_kind, province_code=excluded.province_code,
           config=excluded.config, enabled=excluded.enabled, customized=excluded.customized,
           notes=excluded.notes, revision=excluded.revision, updated_at_ms=excluded.updated_at_ms,
           canonical_id=excluded.canonical_id, variant=excluded.variant,
           protocol_code=excluded.protocol_code, brand=excluded.brand, status=excluded.status,
           config_ready=excluded.config_ready, auth_kind_override=excluded.auth_kind_override,
           override_reason=excluded.override_reason, default_city_code=excluded.default_city_code",
    )
    .bind(&id)
    .bind(&name)
    .bind(&operator)
    .bind(&platform)
    .bind(&auth_kind)
    .bind(&province_code)
    .bind(config.to_string())
    .bind(if enabled { 1 } else { 0 })
    .bind(if builtin { 1 } else { 0 })
    .bind(if customized { 1 } else { 0 })
    .bind(&notes)
    .bind(revision)
    .bind(now)
    .bind(&canonical_id)
    .bind(&variant)
    .bind(&protocol_code)
    .bind(&brand)
    .bind(&status)
    .bind(if config_ready { 1 } else { 0 })
    .bind(if auth_kind_override { 1 } else { 0 })
    .bind(&override_reason)
    .bind(&default_city_code)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    invalidate_portal_snapshot();
    let saved = get_profile(db, &id)
        .await?
        .ok_or_else(|| "保存档案后读取失败".to_string())?;
    let _ = sqlx::query(
        "INSERT INTO portal_profile_revisions (profile_id, revision, snapshot, created_at_ms)
         VALUES (?, ?, ?, ?)",
    )
    .bind(&saved.id)
    .bind(saved.revision)
    .bind(serde_json::to_string(&saved).unwrap_or_else(|_| "{}".into()))
    .bind(now)
    .execute(db)
    .await;
    Ok(saved)
}

/// List saved revisions of one profile (newest first).
pub async fn list_profile_revisions(
    db: &SqlitePool,
    id: &str,
) -> Result<Vec<Value>, String> {
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT revision, snapshot, created_at_ms FROM portal_profile_revisions
         WHERE profile_id = ? ORDER BY revision DESC, id DESC LIMIT 50",
    )
    .bind(id.trim().to_ascii_lowercase())
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(revision, snapshot, created_at_ms)| {
            let profile: Value = serde_json::from_str(&snapshot).unwrap_or(Value::Null);
            json!({"revision": revision, "created_at_ms": created_at_ms, "profile": profile})
        })
        .collect())
}

/// Restore a saved revision by creating a new revision with the old content.
pub async fn rollback_profile(
    db: &SqlitePool,
    id: &str,
    revision: i64,
) -> Result<PortalProfile, String> {
    let id = id.trim().to_ascii_lowercase();
    let snapshot: Option<String> = sqlx::query_scalar(
        "SELECT snapshot FROM portal_profile_revisions WHERE profile_id = ? AND revision = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(&id)
    .bind(revision)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(snapshot) = snapshot else {
        return Err(format!("档案 `{id}` 不存在版本 r{revision}"));
    };
    let old: PortalProfile = serde_json::from_str(&snapshot)
        .map_err(|e| format!("版本快照损坏：{e}"))?;
    upsert_profile(
        db,
        ProfileInput {
            id: Some(old.id),
            name: Some(old.name),
            operator: Some(old.operator),
            platform: Some(old.platform),
            auth_kind: Some(old.auth_kind),
            province_code: Some(old.province_code),
            config: Some(old.config),
            enabled: Some(old.enabled),
            notes: Some(old.notes),
            canonical_id: Some(old.canonical_id),
            variant: Some(old.variant),
            protocol_code: Some(old.protocol_code),
            brand: Some(old.brand),
            status: Some(old.status),
            config_ready: Some(old.config_ready),
            auth_kind_override: Some(old.auth_kind_override),
            override_reason: Some(old.override_reason),
            default_city_code: Some(old.default_city_code),
        },
        None,
    )
    .await
}

pub async fn delete_profile(db: &SqlitePool, id: &str) -> Result<(), String> {
    let id = id.trim().to_ascii_lowercase();
    let Some(profile) = get_profile(db, &id).await? else {
        return Err("档案不存在".into());
    };
    if profile.builtin {
        return Err("内置档案不可删除，可停用或编辑其配置".into());
    }
    let refs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM portal_regions WHERE profile_id = ?")
        .bind(&id)
        .fetch_one(db)
        .await
        .map_err(|e| e.to_string())?;
    if refs > 0 {
        return Err(format!("仍有 {refs} 个城市引用该档案，请先改绑后再删除"));
    }
    invalidate_portal_snapshot();
    sqlx::query("DELETE FROM portal_profiles WHERE id = ?")
        .bind(&id)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn upsert_region(db: &SqlitePool, input: RegionInput) -> Result<PortalRegion, String> {
    upsert_region_internal(db, input, true).await
}

async fn upsert_region_internal(db: &SqlitePool, input: RegionInput, mark_customized: bool) -> Result<PortalRegion, String> {
    let province_code = normalize_code(input.province_code.as_deref().unwrap_or(""));
    let province_name = input.province_name.unwrap_or_default().trim().to_string();
    let city_code = normalize_code(input.city_code.as_deref().unwrap_or(""));
    let city_alias = normalize_code(input.city_alias.as_deref().unwrap_or(""));
    let city_name = input.city_name.unwrap_or_default().trim().to_string();
    let operator = normalize_operator(input.operator.as_deref().unwrap_or("telecom"));
    let profile_id = input.profile_id.unwrap_or_default().trim().to_ascii_lowercase();
    let supported = input.supported.unwrap_or(false);
    let notes = input.notes.unwrap_or_default().trim().to_string();
    let brand = input.brand.unwrap_or_default().trim().to_ascii_lowercase();
    let protocol_code = input.protocol_code.unwrap_or_default().trim().to_ascii_lowercase();
    let variant = input.variant.unwrap_or_default().trim().to_ascii_lowercase();
    let placeholder = input.placeholder.unwrap_or(false);
    let suggested_profile_id = input.suggested_profile_id.unwrap_or_default().trim().to_ascii_lowercase();
    if province_code.is_empty()
        || province_name.is_empty()
        || city_code.is_empty()
        || city_name.is_empty()
    {
        return Err("省份代码、省份名称、城市代码与城市名称必填".into());
    }
    if !OPERATORS.contains(&operator.as_str()) {
        return Err(format!("不支持的运营商类型：{operator}"));
    }
    if supported && profile_id.is_empty() {
        return Err("标记为已支持时必须指定门户档案".into());
    }
    if !profile_id.is_empty() {
        let Some(profile) = get_profile(db, &profile_id).await? else {
            return Err(format!("门户档案 `{profile_id}` 不存在"));
        };
        if !profile.province_code.is_empty()
            && !profile.province_code.eq_ignore_ascii_case(&province_code)
        {
            return Err(format!(
                "门户档案 `{profile_id}` 归属 {}，不能绑定到 {}",
                profile.province_code, province_code
            ));
        }
        if supported && !profile.enabled {
            return Err(format!("门户档案 `{profile_id}` 已停用，不能标记为已支持"));
        }
    }
    // City aliases must be unique within one province + operator.
    if !city_alias.is_empty() {
        let rows = sqlx::query(
            "SELECT city_code, city_alias FROM portal_regions WHERE province_code = ? AND operator = ?",
        )
        .bind(&province_code)
        .bind(&operator)
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
        use sqlx::Row;
        for row in rows {
            let code: String = row.try_get("city_code").map_err(|e| e.to_string())?;
            let alias: String = row.try_get("city_alias").unwrap_or_default();
            if code != city_code && alias.eq_ignore_ascii_case(&city_alias) {
                return Err(format!("城市别名 `{city_alias}` 已被 {code} 使用"));
            }
        }
    }
    // Merge a legacy row (empty brand/protocol/variant) into the v3 key so a
    // data-package update never leaves a duplicate region behind.
    if !brand.is_empty() || !protocol_code.is_empty() {
        let _ = sqlx::query(
            "UPDATE portal_regions SET brand = ?, protocol_code = ?, variant = ?, placeholder = ?, suggested_profile_id = ?
             WHERE province_code = ? AND city_code = ? AND operator = ?
               AND brand = '' AND protocol_code = '' AND variant = ''",
        )
        .bind(&brand)
        .bind(&protocol_code)
        .bind(&variant)
        .bind(if placeholder { 1 } else { 0 })
        .bind(&suggested_profile_id)
        .bind(&province_code)
        .bind(&city_code)
        .bind(&operator)
        .execute(db)
        .await;
    }
    let now = now_ms();
    sqlx::query(
        "INSERT INTO portal_regions
         (province_code, province_name, city_code, city_alias, city_name, operator, profile_id, supported, customized, notes, updated_at_ms,
          brand, protocol_code, variant, placeholder, suggested_profile_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(province_code, city_code, operator, brand, protocol_code, variant) DO UPDATE SET
           province_name=excluded.province_name, city_alias=excluded.city_alias,
           city_name=excluded.city_name, profile_id=excluded.profile_id,
           supported=excluded.supported, notes=excluded.notes, updated_at_ms=excluded.updated_at_ms,
           placeholder=excluded.placeholder, suggested_profile_id=excluded.suggested_profile_id,
           customized=CASE WHEN ? THEN 1 ELSE portal_regions.customized END",
    )
    .bind(&province_code)
    .bind(&province_name)
    .bind(&city_code)
    .bind(&city_alias)
    .bind(&city_name)
    .bind(&operator)
    .bind(&profile_id)
    .bind(if supported { 1 } else { 0 })
    .bind(if mark_customized { 1 } else { 0 })
    .bind(&notes)
    .bind(now)
    .bind(&brand)
    .bind(&protocol_code)
    .bind(&variant)
    .bind(if placeholder { 1 } else { 0 })
    .bind(&suggested_profile_id)
    .bind(if mark_customized { 1 } else { 0 })
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    invalidate_portal_snapshot();
    get_region(db, &province_code, &city_code, &operator)
        .await?
        .ok_or_else(|| "保存地区后读取失败".to_string())
}

pub async fn delete_region(
    db: &SqlitePool,
    province_code: &str,
    city_code: &str,
    operator: &str,
) -> Result<(), String> {
    let n = sqlx::query(
        "DELETE FROM portal_regions WHERE province_code = ? AND city_code = ? AND operator = ?",
    )
    .bind(normalize_code(province_code))
    .bind(normalize_code(city_code))
    .bind(normalize_operator(operator))
    .execute(db)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if n == 0 {
        return Err("地区条目不存在".into());
    }
    Ok(())
}

/// Read the national province/city catalog grouped by province.
pub async fn list_region_catalog(db: &SqlitePool) -> Result<Vec<Value>, String> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT province_code, province_name, city_code, city_name
           FROM region_catalog ORDER BY sort_order ASC, province_code ASC, city_code ASC",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let mut out: Vec<Value> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (pcode, pname, ccode, cname) in rows {
        let idx = match index.get(&pcode) {
            Some(i) => *i,
            None => {
                index.insert(pcode.clone(), out.len());
                out.push(json!({
                    "province_code": pcode,
                    "province_name": pname,
                    "cities": [],
                }));
                out.len() - 1
            }
        };
        if let Some(cities) = out[idx].get_mut("cities").and_then(|v| v.as_array_mut()) {
            cities.push(json!({"city_code": ccode, "city_name": cname}));
        }
    }
    Ok(out)
}

/// GET /api/portal/profiles — profiles + region catalog for the console.
pub async fn api_list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match (
        list_profiles(&state.db).await,
        list_regions(&state.db).await,
        list_lines(&state.db).await,
        list_region_catalog(&state.db).await,
    ) {
        (Ok(profiles), Ok(regions), Ok(lines), Ok(catalog)) => {
            let data_meta = portal_data_meta(&state.db).await;
            ApiResponse::success(json!({
            "profiles": profiles,
            "regions": regions,
            "lines": lines,
            "catalog": catalog,
            "data_meta": data_meta,
            "auth_kinds": AUTH_KINDS,
            "operators": OPERATORS,
            "feedback_url": ISSUE_FEEDBACK_URL,
            }))
            .into_response()
        }
        (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => {
            ApiResponse::<Value>::error(e).into_response()
        }
    }
}

/// GET /api/portal/profiles/:id/revisions
pub async fn api_profile_revisions(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if get_profile(&state.db, &id).await.ok().flatten().is_none() {
        return ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "档案不存在")
            .into_response();
    }
    match list_profile_revisions(&state.db, &id).await {
        Ok(revisions) => ApiResponse::success(json!({"revisions": revisions})).into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// POST /api/portal/profiles/:id/rollback — body `{"revision": N}`
pub async fn api_profile_rollback(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let revision = body.get("revision").and_then(|v| v.as_i64()).unwrap_or(0);
    if revision <= 0 {
        return ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, "revision 必填")
            .into_response();
    }
    match rollback_profile(&state.db, &id, revision).await {
        Ok(profile) => ApiResponse::success(json!({"profile": profile})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// GET /api/portal/lines — list line bindings.
pub async fn api_list_lines(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match list_lines(&state.db).await {
        Ok(lines) => ApiResponse::success(json!({"lines": lines})).into_response(),
        Err(e) => ApiResponse::<Value>::error(e).into_response(),
    }
}

/// POST /api/portal/lines — create or update one line binding.
pub async fn api_upsert_line(
    State(state): State<Arc<AppState>>,
    Json(input): Json<LineInput>,
) -> impl IntoResponse {
    match upsert_line(&state.db, input, None).await {
        Ok(line) => ApiResponse::success(json!({"line": line})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// PUT /api/portal/lines/:id
pub async fn api_update_line(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<LineInput>,
) -> impl IntoResponse {
    match upsert_line(&state.db, input, Some(id)).await {
        Ok(line) => ApiResponse::success(json!({"line": line})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// DELETE /api/portal/lines/:id
pub async fn api_delete_line(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    match delete_line(&state.db, id).await {
        Ok(()) => ApiResponse::success(json!({"deleted": id})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// POST /api/portal/profiles — create or update one profile.
pub async fn api_upsert_profile(
    State(state): State<Arc<AppState>>,
    Json(input): Json<ProfileInput>,
) -> impl IntoResponse {
    match upsert_profile(&state.db, input, None).await {
        Ok(p) => ApiResponse::success(json!({"profile": p})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// PUT /api/portal/profiles/:id — update one profile by path id.
pub async fn api_update_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(input): Json<ProfileInput>,
) -> impl IntoResponse {
    match upsert_profile(&state.db, input, Some(&id)).await {
        Ok(p) => ApiResponse::success(json!({"profile": p})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// DELETE /api/portal/profiles/:id
pub async fn api_delete_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match delete_profile(&state.db, &id).await {
        Ok(()) => ApiResponse::success(json!({"deleted": id})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// POST /api/portal/regions — create or update one province/city/operator row.
pub async fn api_upsert_region(
    State(state): State<Arc<AppState>>,
    Json(input): Json<RegionInput>,
) -> impl IntoResponse {
    match upsert_region(&state.db, input).await {
        Ok(r) => ApiResponse::success(json!({"region": r})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// DELETE /api/portal/regions/:province/:city/:operator
pub async fn api_delete_region(
    State(state): State<Arc<AppState>>,
    Path((province, city, operator)): Path<(String, String, String)>,
) -> impl IntoResponse {
    match delete_region(&state.db, &province, &city, &operator).await {
        Ok(()) => ApiResponse::success(json!({"deleted": true})).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool() -> SqlitePool {
        let p = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        omni_core_logic::database::run_migrations(&p).await.unwrap();
        seed_builtins(&p).await.unwrap();
        p
    }

    #[tokio::test]
    async fn seeds_supported_cities_and_rejects_unsupported_ones() {
        let db = pool().await;
        let dg = resolve_portal(&db, "gd", "GD", "DG", "", "").await.unwrap();
        assert_eq!(dg.city_name, "东莞");
        assert_eq!(dg.profile.id, "gd");
        let gz = resolve_portal(&db, "gd", "GD", "GZ", "telecom", "").await.unwrap();
        assert_eq!(gz.city_name, "广州");
        let cd = resolve_portal(&db, "hn", "HN", "CD", "telecom", "").await.unwrap();
        assert_eq!(cd.city_name, "常德");
        // Province-wide: any city in GD/HN/SC telecom resolves to its profile.
        let sz = resolve_portal(&db, "gd", "GD", "SZ", "telecom", "").await.unwrap();
        assert_eq!(sz.city_name, "深圳");
        let cs = resolve_portal(&db, "hn", "HN", "CS", "telecom", "").await.unwrap();
        assert_eq!(cs.city_name, "长沙");
        let my = resolve_portal(&db, "sc", "SC", "510700", "telecom", "").await.unwrap();
        assert_eq!(my.city_name, "绵阳");
        assert_eq!(my.profile.id, "sc");
        let cd_sc = resolve_portal(&db, "sc", "SC", "CD", "telecom", "").await.unwrap();
        assert_eq!(cd_sc.city_name, "成都");
        let ls_sc = resolve_portal(&db, "sc", "SC", "LS", "telecom", "").await.unwrap();
        assert_eq!(ls_sc.city_name, "乐山");
        let lsh = resolve_portal(&db, "sc", "SC", "LSH", "telecom", "").await.unwrap();
        assert_eq!(lsh.city_name, "凉山");
        // Shanghai (municipality, 1 city) resolves under the sh profile.
        let sh = resolve_portal(&db, "sh", "SH", "310100", "telecom", "").await.unwrap();
        assert_eq!(sh.city_name, "上海");
        assert_eq!(sh.profile.id, "sh");
        // Hainan (4 cities) resolves under the hi profile as well.
        let hk = resolve_portal(&db, "hi", "HI", "460100", "telecom", "").await.unwrap();
        assert_eq!(hk.city_name, "海口");
        assert_eq!(hk.profile.id, "hi");

        // Operators without a seeded profile remain unsupported.
        let err = resolve_portal(&db, "gd", "GD", "SZ", "cable", "").await.unwrap_err();
        assert!(err.contains("暂不支持"), "{err}");
        assert!(err.contains("issues/4"), "{err}");
        assert!(err.contains("自行测试"), "{err}");
    }

    #[tokio::test]
    async fn upgraded_profiles_and_cities_default_open() {
        let db = pool().await;
        // Every upgraded profile is enabled and resolves by its province/operator.
        for (profile, province, city, operator, expect_profile) in [
            ("gdcm", "GD", "440300", "mobile", "gdcm"),
            ("bj-unicom", "BJ", "110100", "unicast", "bj-unicom"),
            ("sd-unicom", "SD", "370100", "unicast", "sd-unicom"),
            ("sd-epg", "SD", "370100", "cable", "sd-epg"),
            ("he-telecom", "HE", "130700", "telecom", "he-telecom"),
            ("hb-telecom", "HB", "420100", "telecom", "hb-telecom"),
            ("js-telecom", "JS", "320100", "telecom", "js-telecom"),
            ("js-mobile", "JS", "320100", "mobile", "js-mobile"),
            ("cq-telecom", "CQ", "500100", "telecom", "cq-telecom"),
            ("gz-telecom", "GZ", "520100", "telecom", "gz-telecom"),
            ("jx-telecom", "JX", "360100", "telecom", "jx-telecom"),
            ("jl-telecom", "JL", "220100", "telecom", "jl-telecom"),
        ] {
            let p = get_profile(&db, profile).await.unwrap().unwrap();
            assert!(p.enabled, "{profile} must be enabled by default");
            let r = resolve_portal(&db, profile, province, city, operator, "")
                .await
                .unwrap_or_else(|e| panic!("{profile} {province}/{city} {operator}: {e}"));
            assert_eq!(r.profile.id, expect_profile);
            assert!(r.profile.enabled);
        }
        // Every city of a seeded upgraded province is open (supported = 1).
        let closed: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT province_code, city_code, operator FROM portal_regions
              WHERE supported = 0 AND profile_id IN
                ('gdcm','bj-unicom','sd-unicom','sd-epg','he-telecom','hb-telecom',
                 'js-telecom','js-mobile','cq-telecom','gz-telecom','jx-telecom','jl-telecom')",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(closed.is_empty(), "upgraded cities must default open: {closed:?}");
    }

    #[tokio::test]
    async fn seeds_province_wide_telecom_coverage_for_gd_hn_sc() {
        let db = pool().await;
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT province_code, city_code, supported FROM portal_regions
             WHERE operator = 'telecom' AND province_code IN ('GD', 'HN', 'SC', 'SH', 'HI')",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let gd = rows.iter().filter(|r| r.0 == "GD").count();
        let hn = rows.iter().filter(|r| r.0 == "HN").count();
        let sc = rows.iter().filter(|r| r.0 == "SC").count();
        let sh = rows.iter().filter(|r| r.0 == "SH").count();
        let hi = rows.iter().filter(|r| r.0 == "HI").count();
        assert_eq!((gd, hn, sc, sh, hi), (21, 14, 21, 1, 19));
        assert!(rows.iter().all(|r| r.2 == 1), "all seeded telecom cities must be supported");

        // Every catalog city in the three provinces resolves under its province profile.
        for (province, profile) in [("GD", "gd"), ("HN", "hn"), ("SC", "sc"), ("SH", "sh"), ("HI", "hi")] {
            let cities: Vec<String> = sqlx::query_scalar(
                "SELECT city_code FROM portal_regions WHERE province_code = ? AND operator = 'telecom'",
            )
            .bind(province)
            .fetch_all(&db)
            .await
            .unwrap();
            assert!(!cities.is_empty());
            for city in cities {
                let r = resolve_portal(&db, profile, province, &city, "telecom", "")
                    .await
                    .unwrap_or_else(|e| panic!("{province}/{city} failed: {e}"));
                assert_eq!(r.profile.id, profile);
                assert_eq!(r.city_code, city);
            }
        }
        // Every Hainan telecom row must reference the one current `hi` profile.
        let wrong: Vec<(String, String)> = sqlx::query_as(
            "SELECT city_code, profile_id FROM portal_regions
              WHERE province_code = 'HI' AND operator = 'telecom' AND profile_id != 'hi'",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(wrong.is_empty(), "HI rows with stale profile: {wrong:?}");
    }

    #[tokio::test]
    async fn legacy_empty_city_resolves_from_service_region_or_default() {
        let db = pool().await;
        let gd = resolve_portal(&db, "gd", "", "", "", "GZ").await.unwrap();
        assert_eq!(gd.city_alias, "GZ");
        let legacy = resolve_portal(&db, "gd", "", "", "", "").await.unwrap();
        assert_eq!(legacy.city_alias, "DG");
        let hn = resolve_portal(&db, "hn", "", "", "", "").await.unwrap();
        assert_eq!(hn.city_alias, "CD");
        let sc = resolve_portal(&db, "sc", "", "", "", "").await.unwrap();
        assert_eq!(sc.city_alias, "CD");
        assert_eq!(sc.city_name, "成都");
        let sc_legacy = resolve_portal(&db, "sc", "", "", "", "MY").await.unwrap();
        assert_eq!(sc_legacy.city_name, "绵阳");
    }

    #[tokio::test]
    async fn console_can_add_profile_and_enable_city() {
        let db = pool().await;
        let p = upsert_profile(
            &db,
            ProfileInput {
                id: Some("gd_test".into()),
                name: Some("测试档案".into()),
                auth_kind: Some(AUTH_KIND_JSON_INVENTORY.into()),
                province_code: Some("GD".into()),
                config: Some(json!({
                    "base_url": "http://127.0.0.1:1",
                    "channels_path": "/channels",
                    "playbill_path": "/playbill",
                    "area_codes": ["430700000000"]
                })),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(p.revision, 1);
        upsert_region(
            &db,
            RegionInput {
                province_code: Some("GD".into()),
                province_name: Some("广东".into()),
                city_code: Some("440300".into()),
                city_alias: Some("SZ".into()),
                city_name: Some("深圳".into()),
                operator: Some("telecom".into()),
                profile_id: Some("gd_test".into()),
                supported: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sz = resolve_portal(&db, "gd", "GD", "SZ", "telecom", "").await.unwrap();
        assert_eq!(sz.profile.id, "gd_test");
        assert!(delete_profile(&db, "gd").await.is_err());
    }
    #[tokio::test]
    async fn line_binding_resolves_city_then_province_and_rejects_duplicates() {
        let db = pool().await;
        let city = upsert_line(
            &db,
            LineInput {
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                profile_id: Some("gd".into()),
                interface: Some("ppp0".into()),
                unicast_interface: Some("ppp1".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(city.interface, "ppp0");
        let resolved = resolve_line_for_location(&db, "GD", "DG", "telecom", 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.id, city.id);
        assert_eq!(
            portal_egress_for(&db, "GD", "DG", "telecom", 0).await.unwrap().as_deref(),
            Some("ppp0")
        );
        // Unsupported city falls back to the province default when present.
        let prov = upsert_line(
            &db,
            LineInput {
                province_code: Some("GD".into()),
                city_code: Some(String::new()),
                operator: Some("telecom".into()),
                level: Some("province".into()),
                interface: Some("ppp9".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let sz = resolve_line_for_location(&db, "GD", "SZ", "telecom", 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sz.id, prov.id);
        assert_eq!(sz.interface, "ppp9");
        // Duplicate city key is rejected.
        let dup = upsert_line(
            &db,
            LineInput {
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                interface: Some("ppp2".into()),
                ..Default::default()
            },
            None,
        )
        .await;
        assert!(dup.is_err());
        delete_line(&db, city.id).await.unwrap();
        assert!(get_line(&db, city.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn profile_revisions_can_be_listed_and_rolled_back() {
        let db = pool().await;
        let make = |base: &str| ProfileInput {
            id: Some("rev_test".into()),
            name: Some("版本测试".into()),
            auth_kind: Some(AUTH_KIND_JSON_INVENTORY.into()),
            province_code: Some("GD".into()),
            config: Some(json!({
                "base_url": base,
                "channels_path": "/c",
                "playbill_path": "/p",
                "area_codes": ["440000000000"]
            })),
            ..Default::default()
        };
        upsert_profile(&db, make("http://127.0.0.1:1"), None).await.unwrap();
        upsert_profile(&db, make("http://127.0.0.1:2"), None).await.unwrap();
        let revs = list_profile_revisions(&db, "rev_test").await.unwrap();
        assert!(revs.len() >= 2);
        assert_eq!(revs[0]["revision"], 2);
        let restored = rollback_profile(&db, "rev_test", 1).await.unwrap();
        assert_eq!(restored.revision, 3);
        assert_eq!(restored.config["base_url"], "http://127.0.0.1:1");
        // Invalid configs are rejected before persistence.
        let bad = upsert_profile(
            &db,
            ProfileInput {
                id: Some("bad_profile".into()),
                name: Some("坏档案".into()),
                auth_kind: Some(AUTH_KIND_JSON_INVENTORY.into()),
                province_code: Some("GD".into()),
                config: Some(json!({"base_url": "ftp://x"})),
                ..Default::default()
            },
            None,
        )
        .await;
        assert!(bad.is_err());
    }

    #[tokio::test]
    async fn strict_line_requires_explicit_role_ports() {
        let db = pool().await;
        let err = upsert_line(
            &db,
            LineInput {
                line_key: Some("strict-test".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("mobile".into()),
                level: Some("city".into()),
                fallback_policy: Some("strict".into()),
                ..Default::default()
            },
            None,
        )
        .await;
        assert!(err.is_err());
        let ok = upsert_line(
            &db,
            LineInput {
                line_key: Some("strict-test".into()),
                name: Some("移动线路".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("mobile".into()),
                level: Some("city".into()),
                interface: Some("ppp-mobile".into()),
                fallback_policy: Some("strict".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(ok.line_key, "strict-test");
        assert_eq!(ok.fallback_policy, "strict");
    }

    #[tokio::test]
    async fn operator_interfaces_maps_roles_and_restricts_to_bound_nics() {
        let db = pool().await;
        upsert_line(
            &db,
            LineInput {
                line_key: Some("dg-telecom".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                interface: Some("ppp0".into()),
                multicast_interface: Some("eth1".into()),
                unicast_interface: Some("eth2".into()),
                fcc_interface: Some("eth3".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let v = operator_interfaces(&db, "telecom").await.unwrap();
        assert_eq!(v["assigned"]["multicast"], json!(["eth1"]));
        assert_eq!(v["assigned"]["unicast"], json!(["eth2"]));
        assert_eq!(v["assigned"]["fcc"], json!(["eth3"]));
        // Assigned NICs are listed first, but other host interfaces remain
        // selectable (free choice is no longer restricted to bound NICs).
        assert_eq!(v["candidates"]["multicast"][0], json!("eth1"));
        assert_eq!(v["candidates"]["unicast"][0], json!("eth2"));
        assert_eq!(v["candidates"]["fcc"][0], json!("eth3"));
        assert!(v["candidates"]["multicast"].as_array().unwrap().len() >= 1);
        // Another operator has no bound NICs yet: candidates fall back to host list.
        let m = operator_interfaces(&db, "mobile").await.unwrap();
        assert_eq!(m["assigned"]["multicast"], json!([]));
    }

    #[tokio::test]
    async fn migrates_legacy_single_line_into_line_binding_idempotently() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO iptv_interfaces (name, role, auth_mode, portal_region, service_region, bind_interface)
             VALUES ('广东电信IPTV', 'official', 'eds', 'gd', 'DG', 'pppoe-IPTV')",
        )
        .execute(&db)
        .await
        .unwrap();
        let mut settings = Settings::default();
        settings.network.multicast_interface = Some("pppoe-IPTV".into());
        settings.network.unicast_interface = Some("pppoe-IPTV".into());
        settings.network.fcc_interface = Some("pppoe-IPTV".into());
        let n = migrate_legacy_line_bindings(&db, &settings).await.unwrap();
        assert_eq!(n, 1);
        let lines = list_lines(&db).await.unwrap();
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line.province_code, "GD");
        assert_eq!(line.city_code, "441900");
        assert_eq!(line.operator, "telecom");
        assert_eq!(line.profile_id, "gd");
        assert_eq!(line.portal_interface, "pppoe-IPTV");
        assert_eq!(line.multicast_interface, "pppoe-IPTV");
        assert_eq!(line.unicast_interface, "pppoe-IPTV");
        assert_eq!(line.fcc_interface, "pppoe-IPTV");
        let linked: (i64, String, String, String) = sqlx::query_as(
            "SELECT line_id, province_code, city_code, operator FROM iptv_interfaces LIMIT 1",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(linked.0, line.id);
        assert_eq!(linked.1, "GD");
        assert_eq!(linked.2, "441900");
        assert_eq!(linked.3, "telecom");
        // Second run is a no-op.
        assert_eq!(migrate_legacy_line_bindings(&db, &settings).await.unwrap(), 0);
        assert_eq!(list_lines(&db).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn national_catalog_covers_all_provinces_with_linked_cities() {
        let db = pool().await;
        let catalog = list_region_catalog(&db).await.unwrap();
        assert!(catalog.len() >= 34, "provinces: {}", catalog.len());
        let gd = catalog.iter().find(|p| p["province_code"] == "GD").unwrap();
        assert_eq!(gd["cities"].as_array().unwrap().len(), 21);
        let hn = catalog.iter().find(|p| p["province_code"] == "HN").unwrap();
        assert_eq!(hn["cities"].as_array().unwrap().len(), 14);
        for p in &catalog {
            assert!(p["province_name"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(!p["cities"].as_array().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn operator_mode_switches_between_single_and_multi() {
        let db = pool().await;
        let single = operator_mode(&db).await;
        assert_eq!(single["mode"], "single");
        upsert_line(
            &db,
            LineInput {
                line_key: Some("dg-telecom".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                interface: Some("ppp0".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(operator_mode(&db).await["mode"], "single");
        upsert_line(
            &db,
            LineInput {
                line_key: Some("dg-mobile".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("mobile".into()),
                level: Some("city".into()),
                interface: Some("ppp1".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let multi = operator_mode(&db).await;
        assert_eq!(multi["mode"], "multi");
        assert_eq!(multi["operator_count"], 2);
    }

    #[tokio::test]
    async fn portal_data_update_applies_package_and_rolls_back_on_error() {
        let db = pool().await;
        let good = json!({
            "schema_version": 1,
            "profiles": [{
                "id": "test_pkg",
                "name": "数据包档案",
                "operator": "mobile",
                "auth_kind": "json_inventory_v1",
                "province_code": "GD",
                "config": {"base_url": "http://127.0.0.1:9", "channels_path": "/c", "playbill_path": "/p", "area_codes": ["440000000000"]}
            }],
            "regions": [{
                "province_code": "GD", "province_name": "广东",
                "city_code": "441900", "city_alias": "DG", "city_name": "东莞",
                "operator": "mobile", "profile_id": "test_pkg", "supported": true
            }]
        });
        let res = update_portal_data(&db, None, Some(good)).await.unwrap();
        assert_eq!(res["applied_profiles"], 1);
        assert_eq!(res["applied_regions"], 1);
        let p = get_profile(&db, "test_pkg").await.unwrap().unwrap();
        assert_eq!(p.operator, "mobile");
        // Invalid package: second profile fails validation -> previous data restored.
        let bad = json!({
            "schema_version": 1,
            "profiles": [
                {"id": "test_pkg2", "name": "ok", "operator": "mobile", "auth_kind": "json_inventory_v1", "province_code": "GD",
                 "config": {"base_url": "http://127.0.0.1:9", "channels_path": "/c", "playbill_path": "/p", "area_codes": ["1"]}},
                {"id": "bad_pkg", "name": "bad", "operator": "mobile", "auth_kind": "json_inventory_v1", "province_code": "GD",
                 "config": {"base_url": "ftp://bad"}}
            ]
        });
        let err = update_portal_data(&db, None, Some(bad)).await.unwrap_err();
        assert!(err.contains("回退"), "{err}");
        assert!(get_profile(&db, "test_pkg2").await.unwrap().is_none());
        assert!(get_profile(&db, "test_pkg").await.unwrap().is_some());
        // Builtin refresh keeps custom profile.
        let refreshed = update_portal_data(&db, None, None).await.unwrap();
        assert_eq!(refreshed["source"], "builtin");
        assert!(get_profile(&db, "test_pkg").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn builtin_refresh_keeps_custom_region_and_rejects_disabling_bound_profile() {
        let db = pool().await;
        // Customize a built-in region (DG telecom) via console upsert.
        upsert_region(
            &db,
            RegionInput {
                province_code: Some("GD".into()),
                province_name: Some("广东".into()),
                city_code: Some("441900".into()),
                city_alias: Some("DG".into()),
                city_name: Some("东莞".into()),
                operator: Some("telecom".into()),
                profile_id: Some("gd".into()),
                supported: Some(false),
                notes: Some("自定义说明".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        update_portal_data(&db, None, None).await.unwrap();
        let reg = get_region(&db, "GD", "441900", "telecom").await.unwrap().unwrap();
        assert!(!reg.supported);
        assert_eq!(reg.notes, "自定义说明");
        assert!(reg.customized);
        // Bind a line to gd, then try to disable gd: must be rejected.
        upsert_line(
            &db,
            LineInput {
                line_key: Some("dg-tel".into()),
                province_code: Some("GD".into()),
                city_code: Some("441900".into()),
                operator: Some("telecom".into()),
                level: Some("city".into()),
                profile_id: Some("gd".into()),
                interface: Some("ppp0".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let err = upsert_profile(
            &db,
            ProfileInput { enabled: Some(false), ..Default::default() },
            Some("gd"),
        )
        .await
        .unwrap_err();
        assert!(err.contains("线路绑定"), "{err}");
    }

}

#[cfg(test)]
mod portal_data_v3_tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool() -> SqlitePool {
        let p = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        omni_core_logic::database::run_migrations(&p).await.unwrap();
        seed_builtins(&p).await.unwrap();
        p
    }

    #[test]
    fn convert_v3_maps_codes_and_canonical_profile() {
        let pkg = json!({
            "schema_version": 3,
            "profiles": [{
                "id": "gd", "name": "广东电信", "operator": "ctcc",
                "province_code": "44", "auth_kind": "eds_oauth_des3",
                "notes": "v3"
            }],
            "regions": [{
                "province_code": "44", "city_code": "441900", "city_name": "东莞市",
                "operator": "ctcc", "profile_id": "ctcc-44-esurfing-eds-oauth",
                "supported": true
            }],
            "aliases": {"canonical_to_id": {"ctcc-44-esurfing-eds-oauth": "gd"}},
            "provinces": [{"code": "44", "abbr": "GD", "name": "广东"}]
        });
        let out = convert_v3_package(&pkg).unwrap();
        let p = &out["profiles"][0];
        assert_eq!(p["id"], "gd");
        assert_eq!(p["operator"], "telecom");
        assert_eq!(p["province_code"], "GD");
        let r = &out["regions"][0];
        assert_eq!(r["operator"], "telecom");
        assert_eq!(r["province_code"], "GD");
        assert_eq!(r["province_name"], "广东");
        assert_eq!(r["profile_id"], "gd");
    }

    #[tokio::test]
    async fn update_portal_data_accepts_v3_metadata_package() {
        let db = pool().await;
        let before = get_profile(&db, "gd").await.unwrap().unwrap();
        assert!(before.config.get("eds_url").is_some());
        let pkg = json!({
            "schema_version": 3,
            "profiles": [{
                "id": "gd", "name": "广东电信（v3 更新）", "operator": "ctcc",
                "province_code": "44", "auth_kind": "eds_oauth_des3",
                "canonical_id": "ctcc-44-esurfing-eds-oauth", "protocol_code": "eds-oauth",
                "brand": "esurfing", "status": "verified", "config_ready": true,
                "notes": "from v3 package"
            }],
            "regions": [{
                "province_code": "44", "city_code": "441900", "city_name": "东莞市",
                "operator": "ctcc", "profile_id": "ctcc-44-esurfing-eds-oauth",
                "brand": "esurfing", "protocol_code": "eds-oauth", "variant": "",
                "supported": true
            }],
            "aliases": {"canonical_to_id": {"ctcc-44-esurfing-eds-oauth": "gd"}},
            "provinces": [{"code": "44", "abbr": "GD", "name": "广东"}]
        });
        let report = update_portal_data(&db, None, Some(pkg)).await.unwrap();
        assert_eq!(report["applied"], true);
        let after = get_profile(&db, "gd").await.unwrap().unwrap();
        assert_eq!(after.name, "广东电信（v3 更新）");
        assert!(after.config.get("eds_url").is_some(), "existing config must be preserved");
        assert_eq!(after.canonical_id, "ctcc-44-esurfing-eds-oauth");
        assert_eq!(after.protocol_code, "eds-oauth");
        assert_eq!(after.brand, "esurfing");
        let region = get_region(&db, "GD", "441900", "telecom").await.unwrap().unwrap();
        assert_eq!(region.profile_id, "gd");
        assert_eq!(region.protocol_code, "eds-oauth");
        assert_eq!(region.brand, "esurfing");
    }

    #[tokio::test]
    async fn resolve_portal_rejects_unresolved_service_region() {
        let db = pool().await;
        let err = resolve_portal(&db, "gd", "GD", "", "telecom", "NOTACITY")
            .await
            .unwrap_err();
        assert!(err.contains("无法解析地区短名"), "unexpected error: {err}");
        let ok = resolve_portal(&db, "gd", "GD", "", "telecom", "").await.unwrap();
        assert_eq!(ok.city_code, "441900");
    }

    #[tokio::test]
    async fn export_v3_round_trips_through_update() {
        let db = pool().await;
        let pkg = export_v3_package(&db).await.unwrap();
        assert_eq!(pkg["schema_version"], 3);
        assert_eq!(pkg["profiles"].as_array().unwrap().len(), 17);
        assert_eq!(pkg["regions"].as_array().unwrap().len(), 218);
        let report = update_portal_data(&db, None, Some(pkg)).await.unwrap();
        assert_eq!(report["applied"], true);
        let profiles = list_profiles(&db).await.unwrap();
        let regions = list_regions(&db).await.unwrap();
        assert_eq!(profiles.len(), 17);
        assert_eq!(regions.len(), 218);
    }

    #[test]
    fn read_portal_data_dir_supports_region_shards() {
        let dir = std::env::temp_dir().join(format!("omni-portal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("regions")).unwrap();
        std::fs::write(
            dir.join("profiles.json"),
            r#"[{"id":"gd","name":"广东电信","operator":"ctcc","province_code":"44","auth_kind":"eds_oauth_des3"}]"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("regions/44.json"),
            r#"[{"province_code":"44","city_code":"441900","city_name":"东莞市","operator":"ctcc","profile_id":"gd","supported":true}]"#,
        )
        .unwrap();
        let pkg = read_portal_data_dir(&dir).unwrap();
        assert_eq!(pkg["schema_version"], 3);
        assert_eq!(pkg["profiles"].as_array().unwrap().len(), 1);
        assert_eq!(pkg["regions"].as_array().unwrap().len(), 1);
        let out = convert_v3_package(&pkg).unwrap();
        assert_eq!(out["regions"][0]["profile_id"], "gd");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
