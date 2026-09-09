//! Logo download worker (EPG localization iteration 1).
//!
//! Downloads channel logos (from the URL stored in `logical_channels.logo`)
//! into `[epg.logo].dir` as `<sanitized-std-key>`, validates magic bytes,
//! enforces size/timeout/concurrency caps and mirrors each outcome into
//! `logo_registry`. `mode = "url"` keeps the worker inert (compliance switch).
//! Runs are single-flight; [`backfill_after_import`] is fire-and-forget so an
//! M3U import response is never blocked.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use omni_core_logic::logo_store::{self, sanitize_std_key};

use super::state::AppState;

/// Request an async logo pass (single-flight). No-op unless the EPG/logos
/// feature is enabled in `local` mode.
pub fn request_refetch(state: Arc<AppState>, refresh_all: bool) -> bool {
    let cfg = state.epg_runtime_cfg();
    if !cfg.enabled || cfg.logo.mode != "local" {
        return false;
    }
    if state.logo_busy.swap(true, Ordering::Relaxed) {
        return false; // another pass is already running
    }
    let worker = state.clone();
    let busy = Arc::clone(&state.logo_busy);
    tokio::spawn(async move {
        run_once(&worker, refresh_all).await;
        busy.store(false, Ordering::Relaxed);
    });
    true
}

/// Fire-and-forget backfill after an M3U import (never blocks the response).
pub fn backfill_after_import(state: Arc<AppState>) {
    let cfg = state.epg_runtime_cfg();
    if cfg.enabled && cfg.logo.mode == "local" {
        request_refetch(state, false);
    }
}

/// Run one logo pass over [`logo_store::download_candidates`] with bounded
/// concurrency; returns the number of successful downloads.
async fn run_once(state: &Arc<AppState>, refresh_all: bool) -> usize {
    let candidates = match logo_store::download_candidates(&state.db, refresh_all).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("logo pass aborted: {}", e);
            return 0;
        }
    };
    let concurrency = (state.epg_runtime_cfg().logo.batch_concurrency as usize).max(1);
    let results: Vec<bool> = stream::iter(candidates)
        .map(|c| {
            let state = state.clone();
            async move { fetch_one(&state, c.0, c.1, c.2).await }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;
    let ok = results.iter().filter(|x| **x).count();
    tracing::info!(
        "logo pass finished: {}/{} ok",
        ok,
        results.len()
    );
    ok
}

async fn fetch_one(state: &Arc<AppState>, number: i64, name: String, url: String) -> bool {
    let key = match sanitize_std_key(&name) {
        Some(k) => k,
        None => {
            let _ = logo_store::upsert_registry(
                &state.db,
                number,
                None,
                "missing",
                Some(&url),
                None,
                Some("name not usable as file key"),
            )
            .await;
            return false;
        }
    };

    let settings = state.epg_runtime_cfg().logo;
    let timeout = Duration::from_millis(settings.request_timeout_ms.max(1000));
    let max_bytes = settings.max_bytes.max(1024);
    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(c) => c,
        Err(e) => return record_fail(state, number, &key, &url, &e.to_string()).await,
    };

    let mut last_err = String::from("unknown error");
    for attempt in 0..=(settings.retry_times.max(1)) {
        match client.get(&url).send().await {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = format!("HTTP {}", resp.status());
                } else {
                    let bytes = match resp.bytes().await {
                        Ok(b) => b,
                        Err(e) => {
                            last_err = format!("read: {}", e);
                            continue;
                        }
                    };
                    if bytes.len() as u64 > max_bytes {
                        last_err = format!("too large ({} bytes)", bytes.len());
                        continue;
                    }
                    if !is_image_magic(&bytes) {
                        last_err = "not a PNG/JPEG/WebP image".to_string();
                        continue;
                    }
                    return save_file(state, number, &key, &url, &bytes).await;
                }
            }
            Err(e) => last_err = format!("{}", e),
        }
        if attempt < settings.retry_times {
            tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
        }
    }
    record_fail(state, number, &key, &url, &last_err).await
}

/// Content type by magic bytes: PNG / JPEG / WebP.
pub fn sniff_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn is_image_magic(bytes: &[u8]) -> bool {
    sniff_content_type(bytes).is_some()
}

async fn save_file(
    state: &Arc<AppState>,
    number: i64,
    key: &str,
    url: &str,
    bytes: &[u8],
) -> bool {
    let dir = state.epg_runtime_cfg().logo.dir.clone();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return record_fail(state, number, key, url, &format!("mkdir: {}", e)).await;
    }
    let path = std::path::Path::new(&dir).join(key);
    let tmp = path.with_extension("tmp");
    // write-order discipline: open/truncate before joining readers (lesson log)
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return record_fail(state, number, key, url, &format!("write: {}", e)).await;
    }
    let registry_ok = logo_store::upsert_registry(
        &state.db,
        number,
        Some(key),
        "ok",
        Some(url),
        Some(bytes.len() as i64),
        None,
    )
    .await
    .is_ok();
    if registry_ok {
        // Point the channel logo at the locally hosted file so clients stop
        // hitting the upstream URL (only when the stored logo still equals the
        // URL we just fetched - a manual later edit is never overwritten).
        let local = format!("/logos/{}", key);
        let _ = sqlx::query(
            "UPDATE logical_channels SET logo = ?1
             WHERE number = ?2 AND COALESCE(logo, '') = ?3",
        )
        .bind(&local)
        .bind(number)
        .bind(url)
        .execute(&state.db)
        .await;
    }
    registry_ok
}

async fn record_fail(state: &Arc<AppState>, number: i64, key: &str, url: &str, err: &str) -> bool {
    let _ = logo_store::upsert_registry(
        &state.db,
        number,
        Some(key),
        "missing",
        Some(url),
        None,
        Some(err),
    )
    .await;
    false
}
