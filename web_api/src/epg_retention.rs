//! EPG retention cleanup (EPG localization iteration 3, #4).
//!
//! Deletes `epg_cache` rows older than the retention window
//! (`[epg].retention_days`, local +08:00 days) so the SQLite EPG store cannot
//! grow without bound. Runs after the daily fetch round; guarded by a disk
//! free-space check on the database directory — when space is critically low
//! the round is skipped with a warning instead of panicking (the fetch path
//! stays fully independent of this module).

use std::sync::Arc;

use super::state::AppState;

/// Minimum free bytes the DB directory must have before cleanup runs.
const MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

/// Free space (bytes) of the filesystem holding `path` (Linux statvfs).
fn free_bytes(path: &str) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c = CString::new(path).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `st` is a valid out-pointer, `c` is NUL-terminated.
        let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
        if rc != 0 {
            return None;
        }
        let bsize = (st.f_frsize as u64).max(1);
        Some((st.f_bavail as u64).saturating_mul(bsize))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Best-effort DB file path (used to locate the filesystem to check).
fn db_dir_path(state: &AppState) -> String {
    db_dir_of(&state.settings.database.path)
}

/// Extract the directory of a sqlite path (`/a/b.db` → `/a`; strips `sqlite:`
/// prefix and `?` query). Pure for testing.
fn db_dir_of(raw: &str) -> String {
    let p = raw.strip_prefix("sqlite://").unwrap_or(raw);
    let p = p.strip_prefix("sqlite:").unwrap_or(p);
    let p = p.split('?').next().unwrap_or(p);
    match p.rfind('/') {
        Some(i) if i > 0 => p[..i].to_string(),
        _ => "/".to_string(),
    }
}

/// Enough free space to run cleanup (or no way to measure → assume yes).
fn disk_ok(state: &AppState) -> bool {
    let dir = db_dir_path(state);
    match free_bytes(&dir) {
        None => true, // cannot measure (non-unix / exotic): proceed
        Some(free) => {
            if free < MIN_FREE_BYTES {
                tracing::warn!(
                    "epg retention skipped: only {} bytes free on {}",
                    free,
                    dir
                );
                return false;
            }
            true
        }
    }
}

/// Delete rows older than the retention window. Returns rows removed.
pub async fn purge_expired(state: &Arc<AppState>) -> u64 {
    use omni_core_logic::epg_export::shift_date;
    use omni_core_logic::epg_store::local_date;

    let retention = state.settings.epg.retention_days.max(1) as i64;
    // Keep rows from (today - retention) onwards; delete strictly older dates.
    let cutoff = shift_date(&local_date(8 * 3600), -retention);
    let res = sqlx::query("DELETE FROM epg_cache WHERE date < ?")
        .bind(&cutoff)
        .execute(&state.db)
        .await;
    match res {
        Ok(r) => {
            let n = r.rows_affected();
            if n > 0 {
                tracing::info!(
                    "epg retention: purged {} rows older than {}",
                    n,
                    cutoff
                );
            }
            n
        }
        Err(e) => {
            tracing::error!("epg retention failed: {}", e);
            0
        }
    }
}

/// Run one retention pass: skip on low disk, otherwise purge + log.
pub async fn run_retention(state: Arc<AppState>) {
    if !state.settings.epg.enabled {
        return;
    }
    if !disk_ok(&state) {
        return;
    }
    purge_expired(&state).await;
}

#[cfg(test)]
mod tests {
    use super::db_dir_of;

    #[test]
    fn db_path_parsing() {
        assert_eq!(db_dir_of("/var/lib/omniiptv/omniiptv.db"), "/var/lib/omniiptv");
        assert_eq!(db_dir_of("sqlite:///var/lib/omniiptv/omniiptv.db?mode=rwc"), "/var/lib/omniiptv");
        assert_eq!(db_dir_of("sqlite:/var/lib/omniiptv/omniiptv.db"), "/var/lib/omniiptv");
        assert_eq!(db_dir_of("omniiptv.db"), "/");
        assert_eq!(db_dir_of(":memory:"), "/");
    }
}
