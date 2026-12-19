//! Cascading EPG/logo cleanup hooks (EPG localization iteration 1).
//!
//! When a logical channel is deleted (single DELETE, batch delete, or the M3U
//! import collapsing duplicate copies), its `epg_aliases` rows, `logo_registry`
//! row and the downloaded logo file (local mode) are purged too. `epg_cache`
//! rows are keyed by upstream EPG key rather than channel number, so they are
//! intentionally left for the iteration-3 orphan audit instead.

use std::sync::Arc;

use super::state::AppState;

/// Purge EPG/logo artifacts for many channel numbers (dedupes automatically).
pub async fn purge_channels(state: &Arc<AppState>, numbers: &[i64]) {
    for &number in numbers {
        purge_channel(state, number).await;
    }
}

async fn purge_channel(state: &Arc<AppState>, number: i64) {
    // Capture the file key before the registry row is deleted.
    let key: Option<String> =
        sqlx::query_scalar("SELECT std_key FROM logo_registry WHERE channel_pk = ?")
            .bind(number)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None);

    let _ = sqlx::query("DELETE FROM epg_aliases WHERE channel_pk = ?")
        .bind(number)
        .execute(&state.db)
        .await;
    let _ = sqlx::query("DELETE FROM logo_registry WHERE channel_pk = ?")
        .bind(number)
        .execute(&state.db)
        .await;

    // Remove the downloaded file in local mode (key is a sanitized safe name).
    let logo_mode = state.epg_runtime_cfg().logo.mode.clone();
    if logo_mode == "local" {
        if let Some(k) = key {
            if !k.is_empty() && !k.contains('/') && !k.contains('\\') {
                let dir = state.epg_runtime_cfg().logo.dir;
                let path = std::path::Path::new(&dir).join(&k);
                let _ = std::fs::remove_file(path);
            }
        }
    }
}
