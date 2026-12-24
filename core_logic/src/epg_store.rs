//! Runtime EPG/logos provider store (EPG localization iteration 1).
//!
//! CRUD over the `epg_providers` table, which the engine edits at runtime
//! (SQLite) instead of through `config.toml` — providers are mirror lists whose
//! priority/enabled state changes without a restart. Additive & dormant: the
//! table may exist while `[epg].enabled` is off; nothing here touches any
//! existing data path.

use serde::{Deserialize, Serialize};
use sqlx::{Pool, Sqlite};
use std::collections::{HashMap, HashSet};

/// One runtime EPG/logos provider row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgProvider {
    pub id: i64,
    pub name: String,
    /// `xmltv` / `diyp` (third-party feeds) or `operator` (linked official interface).
    pub kind: String,
    pub url: String,
    /// Lower wins when the engine picks the mirror order.
    pub priority: i64,
    pub enabled: bool,
    pub timezone: Option<String>,
    pub updated_at: i64,
    /// Auto-fetch interval in minutes; 0 = manual / global EPG fetch times only.
    #[serde(default)]
    pub interval_min: i64,
    /// Third-party providers run after the operator EPG pass when an official
    /// source capture triggers the linked EPG sync.
    #[serde(default = "default_sync_after_source")]
    pub sync_after_source: bool,
    #[serde(default)]
    pub last_fetch_at_ms: Option<i64>,
    #[serde(default)]
    pub last_success_at_ms: Option<i64>,
}

fn default_sync_after_source() -> bool {
    true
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
    #[serde(default)]
    pub interval_min: Option<i64>,
    #[serde(default)]
    pub sync_after_source: Option<bool>,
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

type ProviderRow = (
    i64,
    String,
    String,
    String,
    i64,
    bool,
    Option<String>,
    i64,
    i64,
    bool,
    Option<i64>,
    Option<i64>,
);

const PROVIDER_COLS: &str = "id, name, kind, url, priority, enabled, timezone, updated_at, \
     COALESCE(interval_min, 0), COALESCE(sync_after_source, 1), last_fetch_at_ms, last_success_at_ms";

fn from_row(
    (
        id,
        name,
        kind,
        url,
        priority,
        enabled,
        timezone,
        updated_at,
        interval_min,
        sync_after_source,
        last_fetch_at_ms,
        last_success_at_ms,
    ): ProviderRow,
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
        interval_min,
        sync_after_source,
        last_fetch_at_ms,
        last_success_at_ms,
    }
}

/// Validate a payload before it touches the DB (additive, fail-fast).
pub fn validate(input: &EpgProviderInput) -> Result<(), String> {
    if input.name.trim().is_empty() {
        return Err("provider name must not be empty".to_string());
    }
    if input.kind != "xmltv" && input.kind != "diyp" && input.kind != "operator" {
        return Err("provider kind must be 'xmltv', 'diyp' or 'operator'".to_string());
    }
    if let Some(v) = input.interval_min {
        if !(0..=10080).contains(&v) {
            return Err("provider interval_min must be between 0 and 10080".to_string());
        }
    }
    let url = input.url.trim();
    if input.kind == "operator" {
        // Operator EPG providers are bound to an official IPTV interface; the
        // URL carries that linkage (`interface:<id>`) instead of an HTTP feed.
        let id = url
            .strip_prefix("interface:")
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| "operator provider url must be 'interface:<id>'".to_string())?;
        let _ = id;
        return Ok(());
    }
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
    let sql = format!("SELECT {PROVIDER_COLS} FROM epg_providers ORDER BY priority ASC, id ASC");
    let rows = sqlx::query_as::<_, ProviderRow>(&sql).fetch_all(db).await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// One provider by id.
pub async fn get(db: &Pool<Sqlite>, id: i64) -> Result<Option<EpgProvider>, sqlx::Error> {
    let sql = format!("SELECT {PROVIDER_COLS} FROM epg_providers WHERE id = ?");
    let row = sqlx::query_as::<_, ProviderRow>(&sql)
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
    let interval = input.interval_min.unwrap_or(0).clamp(0, 10080);
    let sync = input.sync_after_source.unwrap_or(true);
    let sql = format!(
        "INSERT INTO epg_providers
           (name, kind, url, priority, enabled, timezone, interval_min, sync_after_source, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, strftime('%s','now'))
         RETURNING {PROVIDER_COLS}"
    );
    let row = sqlx::query_as::<_, ProviderRow>(&sql)
        .bind(&name)
        .bind(input.kind.trim())
        .bind(input.url.trim())
        .bind(input.priority)
        .bind(input.enabled)
        .bind(&input.timezone)
        .bind(interval)
        .bind(sync)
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
    let interval = input.interval_min.unwrap_or(0).clamp(0, 10080);
    let sync = input.sync_after_source.unwrap_or(true);
    let res = sqlx::query(
        "UPDATE epg_providers
         SET name = ?1, kind = ?2, url = ?3, priority = ?4, enabled = ?5, timezone = ?6,
             interval_min = ?7, sync_after_source = ?8,
             updated_at = strftime('%s','now')
         WHERE id = ?9",
    )
    .bind(&name)
    .bind(input.kind.trim())
    .bind(input.url.trim())
    .bind(input.priority)
    .bind(input.enabled)
    .bind(&input.timezone)
    .bind(interval)
    .bind(sync)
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

/// Flip only the enabled flag (mirror disable/enable without rewriting the row).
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

/// Persist the last attempt / success timestamps of one provider fetch.
pub async fn mark_provider_fetch(db: &Pool<Sqlite>, id: i64, ok: bool) -> Result<(), String> {
    sqlx::query(
        "UPDATE epg_providers
         SET last_fetch_at_ms = strftime('%s','now')*1000,
             last_success_at_ms = CASE WHEN ?2 THEN strftime('%s','now')*1000 ELSE last_success_at_ms END
         WHERE id = ?1",
    )
    .bind(id)
    .bind(ok)
    .execute(db)
    .await
    .map_err(|e| format!("failed to mark provider fetch: {}", e))?;
    Ok(())
}

/// Providers due for their own `interval_min` auto-fetch (independent from the
/// global daily fetch times). Falls back to "due immediately" when never fetched.
pub async fn due_by_interval(db: &Pool<Sqlite>, now_ms: i64) -> Result<Vec<i64>, String> {
    let rows: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM epg_providers
         WHERE enabled = 1
           AND COALESCE(interval_min, 0) > 0
           AND (last_fetch_at_ms IS NULL OR last_fetch_at_ms <= ?1 - COALESCE(interval_min, 0) * 60000)
           AND (COALESCE(cooldown_until_ms, 0) <= ?1)
         ORDER BY priority ASC, id ASC",
    )
    .bind(now_ms)
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to query due providers: {}", e))?;
    Ok(rows)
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

/// Provider priority map (provider name -> priority, lower wins). Used by the
/// overlay so operator EPG wins over third-party feeds and third-party rows
/// fill only uncovered time gaps.
pub async fn provider_priorities(db: &Pool<Sqlite>) -> Result<HashMap<String, i64>, String> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, priority FROM epg_providers ORDER BY priority ASC, id ASC")
            .fetch_all(db)
            .await
            .map_err(|e| format!("failed to load provider priorities: {}", e))?;
    Ok(rows.into_iter().collect())
}

/// Map every known EPG feed key / alias to the logical channel's canonical
/// `epg_channel_id`. Feeds and operator captures use different key spellings;
/// storing under the canonical key lets the priority overlay merge them.
pub async fn canonical_key_map(db: &Pool<Sqlite>) -> Result<HashMap<String, String>, String> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT number, COALESCE(epg_channel_id, '') FROM logical_channels")
            .fetch_all(db)
            .await
            .map_err(|e| format!("failed to load channel epg keys: {}", e))?;
    let mut canon: HashMap<i64, String> = HashMap::new();
    let mut out: HashMap<String, String> = HashMap::new();
    for (pk, key) in rows {
        let key = key.trim().to_string();
        if key.is_empty() {
            continue;
        }
        out.insert(key.clone(), key.clone());
        canon.insert(pk, key);
    }
    let aliases: Vec<(i64, String)> = sqlx::query_as("SELECT channel_pk, epg_key FROM epg_aliases")
        .fetch_all(db)
        .await
        .map_err(|e| format!("failed to load channel epg aliases: {}", e))?;
    for (pk, key) in aliases {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(c) = canon.get(&pk) {
            out.entry(key.to_string()).or_insert_with(|| c.clone());
        }
    }
    Ok(out)
}

fn merge_intervals(intervals: &mut Vec<(i64, i64)>) {
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals.drain(..) {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e));
    }
    *intervals = merged;
}

/// Overlay rows from multiple providers by priority: lower priority number
/// wins, a lower-ranked row is clipped to the time intervals not covered by
/// higher-ranked rows. Thus operator EPG stays authoritative while the
/// third-party XMLTV feed fills uncovered periods.
pub fn overlay_programs(
    rows: Vec<EpgCacheRow>,
    priorities: &HashMap<String, i64>,
) -> Vec<EpgCacheRow> {
    struct Item {
        row: EpgCacheRow,
        rank: i64,
        idx: usize,
    }
    let mut items: Vec<Item> = rows
        .into_iter()
        .enumerate()
        .filter(|(_, r)| r.end_time > r.start_time)
        .map(|(idx, row)| {
            let rank = priorities.get(&row.provider).copied().unwrap_or(1000);
            Item { row, rank, idx }
        })
        .collect();
    items.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| a.row.start_time.cmp(&b.row.start_time))
            .then_with(|| a.idx.cmp(&b.idx))
    });
    let mut accepted: Vec<(i64, i64)> = Vec::new();
    let mut out: Vec<EpgCacheRow> = Vec::new();
    for it in items {
        let mut pieces = vec![(it.row.start_time, it.row.end_time)];
        for &(as_, ae) in &accepted {
            let mut next: Vec<(i64, i64)> = Vec::new();
            for (s, e) in pieces {
                if e <= as_ || s >= ae {
                    next.push((s, e));
                    continue;
                }
                if s < as_ {
                    next.push((s, as_.min(e)));
                }
                if e > ae {
                    next.push((ae.max(s), e));
                }
            }
            pieces = next;
            if pieces.is_empty() {
                break;
            }
        }
        for (s, e) in pieces {
            if e > s {
                let mut r = it.row.clone();
                r.start_time = s;
                r.end_time = e;
                out.push(r);
            }
        }
        accepted.push((it.row.start_time, it.row.end_time));
        merge_intervals(&mut accepted);
    }
    out.sort_by_key(|r| r.start_time);
    out.truncate(500);
    out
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
    let rows: Vec<EpgCacheRow> = rows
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
        .collect();
    let priorities = provider_priorities(db).await.unwrap_or_default();
    Ok(overlay_programs(rows, &priorities))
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
            interval_min: None,
            sync_after_source: None,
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
    async fn provider_schedule_and_sync_roundtrip() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("test pool");
        run_migrations(&pool).await.expect("migrations");

        // Defaults: no own interval, opt-in source sync enabled.
        let p = insert(&pool, &input("sched")).await.expect("insert");
        assert_eq!(p.interval_min, 0);
        assert!(p.sync_after_source);
        assert!(p.last_fetch_at_ms.is_none());

        let mut changed = input("sched");
        changed.interval_min = Some(30);
        changed.sync_after_source = Some(false);
        let u = update(&pool, p.id, &changed)
            .await
            .expect("update")
            .unwrap();
        assert_eq!(u.interval_min, 30);
        assert!(!u.sync_after_source);

        // Never fetched -> due immediately; interval 0 -> never due.
        let now = 1_800_000_000_000i64;
        assert_eq!(due_by_interval(&pool, now).await.expect("due"), vec![p.id]);
        let mut off = input("sched");
        off.interval_min = Some(0);
        update(&pool, p.id, &off).await.expect("update").unwrap();
        assert!(due_by_interval(&pool, now).await.expect("due").is_empty());

        // interval 30 min: due again only after 30 minutes.
        update(&pool, p.id, &changed)
            .await
            .expect("update")
            .unwrap();
        mark_provider_fetch(&pool, p.id, true).await.expect("mark");
        let fetched = get(&pool, p.id).await.expect("get").unwrap();
        let last = fetched.last_fetch_at_ms.expect("last fetch recorded");
        assert!(fetched.last_success_at_ms.is_some());
        assert!(due_by_interval(&pool, last + 29 * 60_000)
            .await
            .expect("due")
            .is_empty());
        assert_eq!(
            due_by_interval(&pool, last + 31 * 60_000)
                .await
                .expect("due"),
            vec![p.id]
        );

        // Out-of-range intervals are rejected.
        let mut bad = input("bad-interval");
        bad.interval_min = Some(100_000);
        assert!(insert(&pool, &bad).await.is_err());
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

#[cfg(test)]
mod overlay_tests {
    use super::*;

    fn row(provider: &str, start: i64, end: i64, title: &str) -> EpgCacheRow {
        EpgCacheRow {
            channel_id: "CCTV1".to_string(),
            provider: provider.to_string(),
            program_name: title.to_string(),
            start_time: start,
            end_time: end,
            description: None,
        }
    }

    #[test]
    fn overlay_prefers_operator_and_clips_thirdparty_to_gaps() {
        let mut prio = HashMap::new();
        prio.insert("运营商".to_string(), -100);
        prio.insert("third".to_string(), 0);
        let mut rows = vec![
            row("third", 8, 11, "TP morning"),
            row("third", 10, 13, "TP overlap"), // overlaps operator 10..12
            row("third", 12, 14, "TP afternoon"),
            row("运营商", 10, 12, "OP core"),
        ];
        rows.sort_by_key(|r| r.start_time);
        let out = overlay_programs(rows, &prio);
        let spans: Vec<(&str, i64, i64)> = out
            .iter()
            .map(|r| (r.program_name.as_str(), r.start_time, r.end_time))
            .collect();
        assert_eq!(
            spans,
            vec![
                ("TP morning", 8, 10),
                ("OP core", 10, 12),
                ("TP overlap", 12, 13),
                ("TP afternoon", 13, 14),
            ]
        );
        // Operator 10..12 wins; third-party rows are clipped to uncovered
        // intervals 8..10 and 12..14, with no overlap or gap.
    }

    #[test]
    fn overlay_interval_invariants() {
        let mut prio = HashMap::new();
        prio.insert("op".to_string(), -100);
        prio.insert("tp".to_string(), 0);
        let rows = vec![
            row("tp", 8, 11, "A"),
            row("tp", 10, 13, "B"),
            row("op", 10, 12, "OP"),
        ];
        let out = overlay_programs(rows, &prio);
        // Operator interval 10..12 must appear exactly once and untouched.
        let op: Vec<_> = out.iter().filter(|r| r.provider == "op").collect();
        assert_eq!(op.len(), 1);
        assert_eq!((op[0].start_time, op[0].end_time), (10, 12));
        // No third-party piece may overlap operator 10..12.
        for r in out.iter().filter(|r| r.provider == "tp") {
            assert!(
                r.end_time <= 10 || r.start_time >= 12,
                "third-party overlaps operator: {:?}",
                (r.start_time, r.end_time)
            );
            assert!(r.end_time > r.start_time);
        }
        // Union of returned pieces covers the original 8..14 window exactly.
        let mut segments: Vec<(i64, i64)> =
            out.iter().map(|r| (r.start_time, r.end_time)).collect();
        segments.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (s, e) in segments {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        assert_eq!(merged, vec![(8, 13)]);
    }
}
