//! P6 capacity/cleanup API (EPG localization iteration 3, #3).
//!
//! Read-only capacity stats plus manual maintenance triggers:
//! - `GET  /api/epg/capacity` — epg_cache rows/keys/window, logo registry
//!   counts + logo dir size, sqlite db file size, configured retention days;
//! - `POST /api/epg/capacity/cleanup` — run retention + orphan audit once;
//! - `POST /api/epg/capacity/vacuum` — manual `VACUUM` (never automatic).
//!
//! Everything is gated by the runtime EPG switch like the other EPG endpoints.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use std::sync::Arc;

use super::epg_audit;
use super::epg_retention;
use super::handlers::ApiResponse;
use super::state::AppState;

/// SQLite file path derived from `[database].path` (`sqlite:…` prefixes off).
fn db_file_path(state: &AppState) -> Option<String> {
    let raw = state.settings.database.path.trim();
    let p = raw
        .strip_prefix("sqlite://")
        .or_else(|| raw.strip_prefix("sqlite:"))
        .unwrap_or(raw);
    let p = p.split('?').next().unwrap_or(p);
    if p == ":memory:" || p.is_empty() {
        return None;
    }
    Some(p.to_string())
}

fn file_size_bytes(path: &str) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// Sum sizes of files directly in a directory.
fn dir_size_bytes(dir: &str) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for ent in entries.flatten() {
            if let Ok(m) = ent.metadata() {
                if m.is_file() {
                    total += m.len();
                }
            }
        }
    }
    total
}

fn dir_file_count(dir: &str) -> u64 {
    std::fs::read_dir(dir)
        .map(|e| e.count() as u64)
        .unwrap_or(0)
}

/// GET /api/epg/capacity — capacity & maintenance summary.
pub async fn epg_capacity(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "EPG feature is disabled (runtime switch off)",
        )
        .into_response();
    }
    let db = &state.db;

    let cache_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM epg_cache")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    let cache_keys: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT channel_id) FROM epg_cache")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    let cache_min: Option<String> = sqlx::query_scalar("SELECT MIN(date) FROM epg_cache")
        .fetch_one(db)
        .await
        .unwrap_or(None);
    let cache_max: Option<String> = sqlx::query_scalar("SELECT MAX(date) FROM epg_cache")
        .fetch_one(db)
        .await
        .unwrap_or(None);

    let reg_total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logo_registry")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    let reg_ok: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logo_registry WHERE status = 'ok'")
        .fetch_one(db)
        .await
        .unwrap_or(0);

    let cfg = state.epg_runtime_cfg();
    let logo_dir = cfg.logo.dir.clone();
    let mode = cfg.logo.mode.clone();
    let (logo_files, logo_bytes) = if mode == "local" {
        (dir_file_count(&logo_dir), dir_size_bytes(&logo_dir))
    } else {
        (0, 0)
    };

    ApiResponse::success(json!({
        "enabled": true,
        "retention_days": cfg.retention_days,
        "prefetch_days": cfg.prefetch_days,
        "past_days": cfg.past_days,
        "epg_cache": {
            "rows": cache_rows,
            "keys": cache_keys,
            "min_date": cache_min,
            "max_date": cache_max,
        },
        "logo": {
            "mode": mode,
            "registry_total": reg_total,
            "registry_ok": reg_ok,
            "dir": logo_dir,
            "files": logo_files,
            "bytes": logo_bytes,
        },
        "db_file": {
            "path": db_file_path(&state),
            "bytes": db_file_path(&state).and_then(|p| file_size_bytes(&p)),
        },
    }))
    .into_response()
}

/// POST /api/epg/capacity/cleanup — run retention + orphan audit once.
pub async fn epg_capacity_cleanup(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "EPG feature is disabled (runtime switch off)",
        )
        .into_response();
    }
    let purged = epg_retention::purge_expired(&state).await;
    let audited = epg_audit::run_audit(state.clone()).await;
    ApiResponse::success(json!({ "purged_rows": purged, "audited": audited })).into_response()
}

/// POST /api/epg/capacity/vacuum — manual VACUUM (never automatic).
pub async fn epg_capacity_vacuum(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return ApiResponse::<Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "EPG feature is disabled (runtime switch off)",
        )
        .into_response();
    }
    match sqlx::query("VACUUM").execute(&state.db).await {
        Ok(_) => ApiResponse::success(json!({ "vacuumed": true })).into_response(),
        Err(e) => ApiResponse::<Value>::error_with_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("VACUUM failed: {}", e),
        )
        .into_response(),
    }
}
