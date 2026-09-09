//! Orphan data audit (EPG localization iteration 3, #5).
//!
//! After retention (and after the cascading delete hooks), some rows/files can
//! still reference nothing live:
//! - `epg_cache` rows whose key is not owned by any logical channel
//!   (`epg_channel_id` or an `epg_aliases.epg_key`) — the ingest-time filter
//!   keeps them out on fresh writes, but key ownership can change later
//!   (channel removed, alias deleted) and the cache rows would linger;
//! - logo files under `[epg.logo].dir` whose filename is not the `std_key` of
//!   any current `logo_registry` row.
//!
//! Both are deleted by [`run_audit`], which runs on the same daily pass as
//! retention. Idempotent and additive: safe to run any number of times.

use sqlx::{Pool, Sqlite};
use std::sync::Arc;

use super::state::AppState;

/// Delete `epg_cache` rows whose key belongs to no live channel. Returns the
/// number of rows removed.
async fn purge_unowned_cache(db: &Pool<Sqlite>) -> u64 {
    // Live keys: every channel's tvg-id plus every alias key (any provider).
    let tvg: Vec<String> = sqlx::query_scalar(
        "SELECT epg_channel_id FROM logical_channels
         WHERE epg_channel_id IS NOT NULL AND length(trim(epg_channel_id)) > 0",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    let alias: Vec<String> = sqlx::query_scalar("SELECT epg_key FROM epg_aliases")
        .fetch_all(db)
        .await
        .unwrap_or_default();

    let mut owned: std::collections::HashSet<String> = std::collections::HashSet::new();
    for k in tvg.into_iter().chain(alias) {
        owned.insert(k);
    }

    // Distinct keys currently present in the cache that we do not own.
    let present: Vec<String> = sqlx::query_scalar("SELECT DISTINCT channel_id FROM epg_cache")
        .fetch_all(db)
        .await
        .unwrap_or_default();

    let mut removed = 0u64;
    for key in present {
        if !owned.contains(&key) {
            match sqlx::query("DELETE FROM epg_cache WHERE channel_id = ?")
                .bind(&key)
                .execute(db)
                .await
            {
                Ok(r) => removed += r.rows_affected(),
                Err(e) => tracing::error!("epg audit: delete cache key {}: {}", key, e),
            }
        }
    }
    if removed > 0 {
        tracing::info!("epg audit: purged {} unowned epg_cache rows", removed);
    }
    removed
}

/// Delete logo files in `dir` whose name is not a current registry `std_key`.
/// Returns the number of files removed.
async fn purge_orphan_logo_files(db: &Pool<Sqlite>, dir: &str) -> u64 {
    let reg: Vec<String> =
        match sqlx::query_scalar("SELECT std_key FROM logo_registry WHERE std_key IS NOT NULL")
            .fetch_all(db)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("epg audit: registry query: {}", e);
                return 0;
            }
        };
    let live: std::collections::HashSet<String> = reg.into_iter().collect();

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0, // dir absent/empty → nothing to audit
    };
    let mut removed = 0u64;
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") || name == "." || name == ".." {
            continue;
        }
        if !live.contains(&name) {
            let path = ent.path();
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    tracing::info!("epg audit: removed orphan logo file {}", name);
                    removed += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("epg audit: remove {}: {}", name, e),
            }
        }
    }
    removed
}

/// Run one orphan audit pass (cache rows + logo files). Returns total removed.
/// Safe to run daily.
pub async fn run_audit(state: Arc<AppState>) -> u64 {
    if !state.epg_enabled() {
        return 0;
    }
    let cache_removed = purge_unowned_cache(&state.db).await;
    // Migrate legacy extension-less files / rewritten logo column before the
    // orphan purge, so old files are renamed into the new naming, not deleted.
    super::logo_download::migrate_legacy_files(&state).await;
    let logo_dir = state.epg_runtime_cfg().logo.dir.clone();
    let file_removed = purge_orphan_logo_files(&state.db, &logo_dir).await;
    cache_removed + file_removed
}

#[cfg(test)]
mod tests {
    use crate::epg_audit::purge_unowned_cache;
    use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};

    #[tokio::test]
    async fn clears_unowned_keys_only() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("pool");
        run_migrations(&pool).await.expect("migrations");

        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id)
             VALUES ('ch_a', 'A', 1, 'key-a')",
        )
        .execute(&pool)
        .await
        .expect("seed");
        // key-a is owned (tvg-id); key-b is not.
        sqlx::query(
            "INSERT INTO epg_cache (channel_id, program_name, start_time, end_time, provider, date)
             VALUES ('key-a', 'News', 0, 1, 'p', '2026-09-08'),
                    ('key-b', 'Ghost', 0, 1, 'p', '2026-09-08')",
        )
        .execute(&pool)
        .await
        .expect("seed cache");

        let removed = purge_unowned_cache(&pool).await;
        assert_eq!(removed, 1);

        let left: Vec<String> = sqlx::query_scalar("SELECT channel_id FROM epg_cache")
            .fetch_all(&pool)
            .await
            .expect("query");
        assert_eq!(left, vec!["key-a".to_string()]);
    }
}
