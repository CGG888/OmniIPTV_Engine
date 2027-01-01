//! Logo registry store (EPG localization iteration 1).
//!
//! The `logo_registry` table records per-channel logo download state so the
//! channel list can join out a status badge without stat()ing files and the
//! download worker knows exactly what to (re)fetch. File identity is the
//! sanitized channel name plus the real image extension (`std_key`, e.g.
//! `cctv-1.png`); the actual download/serve worker lives in the web API layer.

use serde::{Deserialize, Serialize};
use sqlx::{Pool, Sqlite};

/// One channel's logo registry row (left-joined for the UI list).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogoRow {
    /// Engine channel handle (`logical_channels.number`).
    pub number: i64,
    pub name: String,
    pub std_key: Option<String>,
    /// pending | ok | missing | retry (never stored: 'pending' for no row).
    pub status: String,
    /// Whether the channel actually carries a logo URL (`logo` non-empty) —
    /// distinguishes "no row yet / download pending" from "no logo at all".
    pub has_url: bool,
    pub src_url: Option<String>,
    pub bytes: Option<i64>,
    pub err: Option<String>,
    pub at_ms: Option<i64>,
}

/// Sanitize a raw channel name into a filesystem-safe `std_key`: lowercased,
/// keeps letters/digits (CJK included) and `.`/`_`/`-`, never a `..` sequence
/// (path-traversal guard), length-capped. `None` when nothing usable remains.
pub fn sanitize_std_key(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .collect();
    if cleaned.contains("..") {
        return None;
    }
    let mut s: String = cleaned
        .trim_matches(|c| c == '.' || c == '-' || c == '_')
        .to_string();
    if s.is_empty() {
        return None;
    }
    if s.len() > 180 {
        s.truncate(180);
    }
    Some(s)
}

/// Upsert one channel's registry state (by engine channel handle).
pub async fn upsert_registry(
    db: &Pool<Sqlite>,
    number: i64,
    std_key: Option<&str>,
    status: &str,
    src_url: Option<&str>,
    bytes: Option<i64>,
    err: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO logo_registry (channel_pk, std_key, status, src_url, bytes, err, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, strftime('%s','now')*1000)
         ON CONFLICT(channel_pk) DO UPDATE SET
             std_key = excluded.std_key,
             status = excluded.status,
             src_url = excluded.src_url,
             bytes = excluded.bytes,
             err = excluded.err,
             at_ms = excluded.at_ms",
    )
    .bind(number)
    .bind(std_key)
    .bind(status)
    .bind(src_url)
    .bind(bytes)
    .bind(err)
    .execute(db)
    .await
    .map_err(|e| format!("failed to upsert logo registry: {}", e))?;
    Ok(())
}

/// All channels with their registry state, in channel-number order.
pub async fn registry_rows(db: &Pool<Sqlite>) -> Result<Vec<LogoRow>, String> {
    let rows = sqlx::query_as::<
        _,
        (
            i64,
            String,
            Option<String>,
            String,
            bool,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<i64>,
        ),
    >(
        "SELECT c.number, c.name, r.std_key,
                COALESCE(r.status, 'pending'),
                (c.logo IS NOT NULL AND length(trim(c.logo)) > 0)
                    OR (r.src_url IS NOT NULL AND length(trim(r.src_url)) > 0),
                r.src_url, r.bytes, r.err, r.at_ms
         FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number
         ORDER BY c.number",
    )
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to load logo registry: {}", e))?;
    Ok(rows
        .into_iter()
        .map(
            |(number, name, std_key, status, has_url, src_url, bytes, err, at_ms)| LogoRow {
                number,
                name,
                std_key,
                status,
                has_url,
                src_url,
                bytes,
                err,
                at_ms,
            },
        )
        .collect())
}

/// Channels the download worker should (re)try: they carry an `http(s)` logo
/// URL and their registry state is not a healthy `ok`. `refresh_all = true`
/// also returns `ok` rows (console "re-fetch all").
pub async fn download_candidates(
    db: &Pool<Sqlite>,
    refresh_all: bool,
) -> Result<Vec<(i64, String, String)>, String> {
    let sql = if refresh_all {
        "SELECT c.number, c.name, c.logo FROM logical_channels c
         WHERE c.logo IS NOT NULL
           AND (c.logo LIKE 'http://%' OR c.logo LIKE 'https://%')
         ORDER BY c.number"
    } else {
        "SELECT c.number, c.name, c.logo FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number
         WHERE c.logo IS NOT NULL
           AND (c.logo LIKE 'http://%' OR c.logo LIKE 'https://%')
           AND (r.status IS NULL OR r.status != 'ok'
                OR r.src_url IS NULL OR r.src_url != c.logo)
         ORDER BY c.number"
    };
    let rows: Vec<(i64, String, String)> = sqlx::query_as(sql)
        .fetch_all(db)
        .await
        .map_err(|e| format!("failed to load logo candidates: {}", e))?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{create_pool, run_migrations, DatabaseConfig};

    #[test]
    fn sanitize_keeps_safe_names_only() {
        assert_eq!(
            sanitize_std_key("CCTV-1 高清"),
            Some("cctv-1高清".to_string())
        );
        assert_eq!(sanitize_std_key("湖南卫视"), Some("湖南卫视".to_string()));
        assert_eq!(sanitize_std_key("a..b"), None);
        assert_eq!(sanitize_std_key(".."), None);
        assert_eq!(
            sanitize_std_key("News.24_East!"),
            Some("news.24_east".to_string())
        );
    }

    #[tokio::test]
    async fn upsert_and_list_registry() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("pool");
        run_migrations(&pool).await.expect("migrations");

        // Seed one channel with a logo URL.
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, logo)
             VALUES ('ch_1', 'CCTV-1 高清', 1, 'http://x/cctv1.png')",
        )
        .execute(&pool)
        .await
        .expect("seed");

        let key = sanitize_std_key("CCTV-1 高清").expect("key");
        upsert_registry(
            &pool,
            1,
            Some(&key),
            "ok",
            Some("http://x/cctv1.png"),
            Some(1234),
            None,
        )
        .await
        .expect("upsert");

        let rows = registry_rows(&pool).await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "ok");
        assert_eq!(rows[0].std_key.as_deref(), Some("cctv-1高清"));

        // Healthy rows are not candidates unless refresh_all.
        assert!(download_candidates(&pool, false)
            .await
            .expect("cand")
            .is_empty());
        let all = download_candidates(&pool, true).await.expect("all");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1, "CCTV-1 高清");

        // Index-matched channel: empty intent column but a healthy registry URL
        // still counts as having a logo URL (and is listed as downloaded).
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, logo)
             VALUES ('ch_2', '测试频道', 2, '')",
        )
        .execute(&pool)
        .await
        .expect("seed2");
        upsert_registry(
            &pool,
            2,
            Some("测试频道.png"),
            "ok",
            Some("https://cdn.example/tv/test.png"),
            Some(10),
            None,
        )
        .await
        .expect("upsert2");
        let rows = registry_rows(&pool).await.expect("rows2");
        let row2 = rows.iter().find(|r| r.number == 2).expect("row2");
        assert!(row2.has_url);
        assert_eq!(row2.status, "ok");
    }
}
