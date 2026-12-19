//! Runtime EPG/logos provider store (EPG localization iteration 1).
//!
//! CRUD over the `epg_providers` table, which the engine edits at runtime
//! (SQLite) instead of through `config.toml` — providers are mirror lists whose
//! priority/enabled state changes without a restart. Additive & dormant: the
//! table may exist while `[epg].enabled` is off; nothing here touches any
//! existing data path.

use serde::{Deserialize, Serialize};
use sqlx::{Pool, Sqlite};
use std::collections::HashSet;

/// One runtime EPG/logos provider row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgProvider {
    pub id: i64,
    pub name: String,
    /// `xmltv` (whole-file pull) or `diyp` (per-channel JSON query).
    pub kind: String,
    pub url: String,
    /// Lower wins when the engine picks the mirror order.
    pub priority: i64,
    pub enabled: bool,
    pub timezone: Option<String>,
    pub updated_at: i64,
}

/// Payload accepted for create/update. New optional keys keep the payload
/// additive; `kind`/`url` are required.
#[derive(Debug, Clone, Deserialize)]
pub struct EpgProviderInput {
    pub name: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    pub url: String,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub timezone: Option<String>,
}

fn default_kind() -> String {
    "xmltv".to_string()
}

fn default_enabled() -> bool {
    true
}

fn default_priority() -> i64 {
    0
}

fn from_row(
    (id, name, kind, url, priority, enabled, timezone, updated_at): (
        i64,
        String,
        String,
        String,
        i64,
        bool,
        Option<String>,
        i64,
    ),
) -> EpgProvider {
    EpgProvider {
        id,
        name,
        kind,
        url,
        priority,
        enabled,
        timezone,
        updated_at,
    }
}

/// Validate a payload before it touches the DB (additive, fail-fast).
pub fn validate(input: &EpgProviderInput) -> Result<(), String> {
    if input.name.trim().is_empty() {
        return Err("provider name must not be empty".to_string());
    }
    if input.kind != "xmltv" && input.kind != "diyp" {
        return Err("provider kind must be 'xmltv' or 'diyp'".to_string());
    }
    let url = input.url.trim();
    if url.is_empty() {
        return Err("provider url must not be empty".to_string());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("provider url must start with http:// or https://".to_string());
    }
    Ok(())
}

/// All providers, mirror order first (priority asc, then id asc).
pub async fn list(db: &Pool<Sqlite>) -> Result<Vec<EpgProvider>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String, String, String, i64, bool, Option<String>, i64)>(
        "SELECT id, name, kind, url, priority, enabled, timezone, updated_at
         FROM epg_providers ORDER BY priority ASC, id ASC",
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// One provider by id.
pub async fn get(db: &Pool<Sqlite>, id: i64) -> Result<Option<EpgProvider>, sqlx::Error> {
    let row = sqlx::query_as::<_, (i64, String, String, String, i64, bool, Option<String>, i64)>(
        "SELECT id, name, kind, url, priority, enabled, timezone, updated_at
         FROM epg_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(from_row))
}

async fn name_taken(db: &Pool<Sqlite>, name: &str, except_id: Option<i64>) -> bool {
    let exists: Option<i64> = match except_id {
        Some(id) => {
            sqlx::query_scalar("SELECT id FROM epg_providers WHERE name = ? AND id <> ? LIMIT 1")
                .bind(name)
                .bind(id)
                .fetch_optional(db)
                .await
                .unwrap_or(None)
        }
        None => sqlx::query_scalar("SELECT id FROM epg_providers WHERE name = ? LIMIT 1")
            .bind(name)
            .fetch_optional(db)
            .await
            .unwrap_or(None),
    };
    exists.is_some()
}

/// Create a provider (name must be unique).
pub async fn insert(db: &Pool<Sqlite>, input: &EpgProviderInput) -> Result<EpgProvider, String> {
    validate(input)?;
    let name = input.name.trim().to_string();
    if name_taken(db, &name, None).await {
        return Err(format!("provider name already exists: {}", name));
    }
    let row = sqlx::query_as::<_, (i64, String, String, String, i64, bool, Option<String>, i64)>(
        "INSERT INTO epg_providers (name, kind, url, priority, enabled, timezone, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, strftime('%s','now'))
         RETURNING id, name, kind, url, priority, enabled, timezone, updated_at",
    )
    .bind(&name)
    .bind(input.kind.trim())
    .bind(input.url.trim())
    .bind(input.priority)
    .bind(input.enabled)
    .bind(&input.timezone)
    .fetch_one(db)
    .await
    .map_err(|e| format!("failed to insert provider: {}", e))?;
    Ok(from_row(row))
}

/// Update a provider in place (id must exist); returns the fresh row.
pub async fn update(
    db: &Pool<Sqlite>,
    id: i64,
    input: &EpgProviderInput,
) -> Result<Option<EpgProvider>, String> {
    validate(input)?;
    let name = input.name.trim().to_string();
    if name_taken(db, &name, Some(id)).await {
        return Err(format!("provider name already exists: {}", name));
    }
    let res = sqlx::query(
        "UPDATE epg_providers
         SET name = ?1, kind = ?2, url = ?3, priority = ?4, enabled = ?5, timezone = ?6,
             updated_at = strftime('%s','now')
         WHERE id = ?7",
    )
    .bind(&name)
    .bind(input.kind.trim())
    .bind(input.url.trim())
    .bind(input.priority)
    .bind(input.enabled)
    .bind(&input.timezone)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to update provider: {}", e))?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get(db, id)
        .await
        .map_err(|e| format!("failed to reload provider: {}", e))
}

/// Flip only the enabled flag (mirror停用/启用 without rewriting the row).
pub async fn set_enabled(db: &Pool<Sqlite>, id: i64, on: bool) -> Result<bool, String> {
    let res = sqlx::query(
        "UPDATE epg_providers SET enabled = ?1, updated_at = strftime('%s','now') WHERE id = ?2",
    )
    .bind(on)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to toggle provider: {}", e))?;
    Ok(res.rows_affected() > 0)
}

/// Delete a provider; returns whether a row was removed.
pub async fn delete(db: &Pool<Sqlite>, id: i64) -> Result<bool, String> {
    let res = sqlx::query("DELETE FROM epg_providers WHERE id = ?")
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("failed to delete provider: {}", e))?;
    Ok(res.rows_affected() > 0)
}

/// The set of EPG keys this engine owns: every channel's `epg_channel_id`
/// (tvg-id, when set) plus manual/auto `epg_aliases.epg_key` rows whose
/// `channel_pk` still points at a live channel (aliases with `provider = '*'
/// apply to every source; otherwise only to the given provider). Ingestion
/// filters XMLTV `channel` attributes against this set ("own-channel only").
pub async fn own_epg_keys(db: &Pool<Sqlite>, provider: &str) -> Result<HashSet<String>, String> {
    let mut keys: HashSet<String> = HashSet::new();

    let channel_ids: Vec<String> = sqlx::query_scalar(
        "SELECT epg_channel_id FROM logical_channels
         WHERE epg_channel_id IS NOT NULL AND length(trim(epg_channel_id)) > 0",
    )
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to load channel epg ids: {}", e))?;
    for id in channel_ids {
        let id = id.trim();
        if !id.is_empty() {
            keys.insert(id.to_string());
        }
    }

    // channel_pk is the engine channel handle (logical_channels.number).
    // Manual bindings win over auto rows of the same (channel, provider);
    // `provider = '*'` rows act as a global fallback and are always kept.
    let alias_rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT a.channel_pk, a.provider, a.epg_key, a.source FROM epg_aliases a
         JOIN logical_channels c ON c.number = a.channel_pk
         WHERE a.provider = ?1 OR a.provider = '*'",
    )
    .bind(provider)
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to load epg aliases: {}", e))?;
    let manual_pairs: HashSet<(i64, String)> = alias_rows
        .iter()
        .filter(|(_, prov, _, src)| src == "manual" && prov != "*")
        .map(|(pk, prov, _, _)| (*pk, prov.clone()))
        .collect();
    for (pk, prov, key, src) in alias_rows {
        let k = key.trim();
        if k.is_empty() {
            continue;
        }
        let shadowed = !src.eq_ignore_ascii_case("manual")
            && prov != "*"
            && manual_pairs.contains(&(pk, prov.clone()));
        if !shadowed {
            keys.insert(k.to_string());
        }
    }

    Ok(keys)
}

/// Engine channel identity rows used for feed association at ingest time:
/// `(number, name, epg_channel_id)`.
pub async fn own_channels(db: &Pool<Sqlite>) -> Result<Vec<(i64, String, Option<String>)>, String> {
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(db)
            .await
            .map_err(|e| format!("failed to load own channels: {}", e))?;
    Ok(rows)
}

/// Upsert one alias row (`source` = auto|manual). Manual rows are never
/// overwritten by later auto refreshes.
pub async fn upsert_alias(
    db: &Pool<Sqlite>,
    channel_pk: i64,
    provider: &str,
    epg_key: &str,
    source: &str,
    confidence: f32,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO epg_aliases (channel_pk, provider, epg_key, source, confidence, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s','now')*1000)
         ON CONFLICT(channel_pk, provider, epg_key) DO UPDATE SET
             source = CASE WHEN epg_aliases.source = 'manual' THEN 'manual' ELSE excluded.source END,
             confidence = excluded.confidence,
             at_ms = excluded.at_ms",
    )
    .bind(channel_pk)
    .bind(provider)
    .bind(epg_key)
    .bind(source)
    .bind(confidence)
    .execute(db)
    .await
    .map_err(|e| format!("failed to upsert epg alias: {}", e))?;
    Ok(())
}

/// One ingested programme row served by export A (`/api/epg/program`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgCacheRow {
    pub channel_id: String,
    pub provider: String,
    pub program_name: String,
    pub start_time: i64,
    pub end_time: i64,
    pub description: Option<String>,
}

/// Programmes for one EPG key + local day, ordered by start (export A view).
pub async fn programs_on_date(
    db: &Pool<Sqlite>,
    channel: &str,
    date: &str,
) -> Result<Vec<EpgCacheRow>, String> {
    let rows = sqlx::query_as::<_, (String, String, String, i64, i64, Option<String>)>(
        "SELECT channel_id, provider, program_name, start_time, end_time, description
         FROM epg_cache
         WHERE channel_id = ? AND date = ?
         ORDER BY start_time ASC
         LIMIT 500",
    )
    .bind(channel)
    .bind(date)
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to query epg_cache: {}", e))?;
    Ok(rows
        .into_iter()
        .map(
            |(channel_id, provider, program_name, start_time, end_time, description)| EpgCacheRow {
                channel_id,
                provider,
                program_name,
                start_time,
                end_time,
                description,
            },
        )
        .collect())
}

/// Local calendar date (`YYYY-MM-DD`) for a viewer-facing default (offset secs).
pub fn local_date(offset_secs: i64) -> String {
    use chrono::{DateTime, FixedOffset, Utc};
    let off = FixedOffset::east_opt(offset_secs as i32)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).expect("fixed offset"));
    match DateTime::<Utc>::from_timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        0,
    ) {
        Some(dt) => dt.with_timezone(&off).format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

/// Stored conditional-request state for a provider (ETag / Last-Modified).
pub async fn provider_http_state(
    db: &Pool<Sqlite>,
    id: i64,
) -> Result<(Option<String>, Option<String>), String> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT etag, last_modified FROM epg_providers WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await
            .map_err(|e| format!("failed to read provider http state: {}", e))?;
    Ok(row.unwrap_or((None, None)))
}

/// Persist the provider's latest conditional-request state after a 200 fetch.
pub async fn save_provider_http_state(
    db: &Pool<Sqlite>,
    id: i64,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE epg_providers SET etag = ?1, last_modified = ?2, updated_at = strftime('%s','now')
         WHERE id = ?3",
    )
    .bind(etag)
    .bind(last_modified)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to save provider http state: {}", e))?;
    Ok(())
}

/// Set the failure-cooldown deadline for a provider (`until_ms` epoch ms;
/// 0 clears an active cooldown).
pub async fn set_provider_cooldown(
    db: &Pool<Sqlite>,
    id: i64,
    until_ms: i64,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE epg_providers SET cooldown_until_ms = ?1, updated_at = strftime('%s','now')
         WHERE id = ?2",
    )
    .bind(until_ms)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to set provider cooldown: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{create_pool, run_migrations, DatabaseConfig};

    fn input(name: &str) -> EpgProviderInput {
        EpgProviderInput {
            name: name.to_string(),
            kind: "xmltv".to_string(),
            url: "http://epg.example.com/e.xml".to_string(),
            priority: 0,
            enabled: true,
            timezone: None,
        }
    }

    #[tokio::test]
    async fn provider_crud_roundtrip() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("test pool");
        run_migrations(&pool).await.expect("migrations");

        let p = insert(&pool, &input("51zmt")).await.expect("insert");
        assert_eq!(p.name, "51zmt");
        assert!(p.enabled);
        assert_eq!(list(&pool).await.expect("list").len(), 1);

        let mut changed = input("51zmt");
        changed.enabled = false;
        let u = update(&pool, p.id, &changed)
            .await
            .expect("update")
            .expect("row");
        assert!(!u.enabled);

        assert!(set_enabled(&pool, p.id, true).await.expect("toggle"));
        assert!(get(&pool, p.id).await.expect("get").expect("row").enabled);

        assert!(delete(&pool, p.id).await.expect("delete"));
        assert!(list(&pool).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn provider_rejects_invalid_kind_and_url() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("test pool");
        run_migrations(&pool).await.expect("migrations");

        let mut bad_kind = input("bad");
        bad_kind.kind = "nope".to_string();
        assert!(insert(&pool, &bad_kind).await.is_err());

        let mut bad_url = input("bad2");
        bad_url.url = "rtp://239.1.1.1:5000".to_string();
        assert!(insert(&pool, &bad_url).await.is_err());
    }
}
