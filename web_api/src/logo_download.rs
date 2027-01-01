//! Logo download worker (EPG localization iteration 1).
//!
//! Downloads channel logos (from the URL stored in `logical_channels.logo`)
//! into `[epg.logo].dir` as `<sanitized-std-key>.<ext>` (real image extension
//! from magic sniffing), validates magic bytes, enforces
//! size/timeout/concurrency caps and mirrors each outcome into
//! `logo_registry`. The `logical_channels.logo` column is **never rewritten**
//! — it keeps the intent URL so exports can switch 本地/透传 at render time.
//! `mode = "url"` keeps the worker inert (compliance switch). Runs are
//! single-flight; [`backfill_after_import`] is fire-and-forget so an M3U
//! import response is never blocked.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use omni_core_logic::logo_store::{self, sanitize_std_key};

use super::state::AppState;

/// Request an async logo pass (single-flight). No-op unless the logo pipeline
/// is enabled in `local` mode (the logo switch is independent from the EPG one).
///
/// A request that arrives while a pass is running coalesces into one follow-up
/// pass instead of being dropped. Channel metadata edits rely on that: their
/// registry row is cleared immediately, and the follow-up candidate query must
/// observe the new intent URL.
pub fn request_refetch(state: Arc<AppState>, refresh_all: bool) -> bool {
    let cfg = state.epg_runtime_cfg();
    if !cfg.logo.enabled || cfg.logo.mode != "local" {
        return false;
    }
    if refresh_all {
        state.logo_refetch_all.store(true, Ordering::Release);
    }
    if state.logo_busy.swap(true, Ordering::AcqRel) {
        // Another pass owns the busy flag; it will run one more iteration
        // before releasing it.
        state.logo_refetch_pending.store(true, Ordering::Release);
        return false;
    }
    let worker = state.clone();
    tokio::spawn(async move {
        loop {
            let refresh = worker.logo_refetch_all.swap(false, Ordering::AcqRel);
            run_once(&worker, refresh).await;
            // Consume any request that arrived during the pass before checking
            // whether it is safe to release the busy flag.
            if worker.logo_refetch_pending.swap(false, Ordering::AcqRel) {
                continue;
            }
            worker.logo_busy.store(false, Ordering::Release);
            // Close the race with a request landing between the check above
            // and releasing busy: reacquire and loop, or leave the pending flag
            // for the worker that just took ownership.
            if worker.logo_refetch_pending.swap(false, Ordering::AcqRel) {
                if worker
                    .logo_busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    continue;
                }
                worker.logo_refetch_pending.store(true, Ordering::Release);
            }
            break;
        }
    });
    true
}

/// Fire-and-forget backfill after an M3U import (never blocks the response).
pub fn backfill_after_import(state: Arc<AppState>) {
    let cfg = state.epg_runtime_cfg();
    if cfg.logo.enabled && cfg.logo.mode == "local" {
        request_refetch(state, false);
    }
}

/// One channel's pending download: all candidate URLs are tried in order
/// (`from_index` marks rows resolved through the built-in/upgraded index).
struct DownloadJob {
    number: i64,
    name: String,
    urls: Vec<String>,
    from_index: bool,
}

/// Run one logo pass over [`logo_store::download_candidates`] with bounded
/// concurrency; returns the number of successful downloads.
async fn run_once(state: &Arc<AppState>, refresh_all: bool) -> usize {
    let started = std::time::Instant::now();
    // Migrate legacy rows first (extension-less files / rewritten logo column)
    // so candidates and file writes use the new naming consistently.
    migrate_legacy_files(state).await;
    // Rows downloaded through the index fallback used to keep the winning URL
    // only in `logo_registry`; adopt it into the channel intent column so every
    // consumer (export, status badges, channel editor) sees the same source.
    adopt_registry_intent(state).await;
    let mut candidates: Vec<DownloadJob> = match logo_store::download_candidates(&state.db, refresh_all).await {
        Ok(c) => c
            .into_iter()
            .map(|(number, name, url)| DownloadJob {
                number,
                name,
                urls: vec![url],
                from_index: false,
            })
            .collect(),
        Err(e) => {
            tracing::warn!("logo pass aborted: {}", e);
            return 0;
        }
    };
    // On-demand fallback: channels without a logo URL are resolved through the
    // built-in/upgraded logo index (name/alias/normalized) and fetched from the
    // preferred CDN (gcore.jsdelivr.net -> gh-proxy.com). Manually locked logo
    // fields are never touched.
    if let Ok(extra) = sqlx::query_as::<_, (i64, String)>(
        "SELECT c.number, c.name FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number
         WHERE (c.logo IS NULL OR c.logo = '' OR c.logo NOT LIKE 'http%')
           AND COALESCE(c.meta_locks, '[]') NOT LIKE '%\"logo\"%'
           AND (r.status IS NULL OR r.status != 'ok')",
    )
    .fetch_all(&state.db)
    .await
    {
        let mut resolved = 0usize;
        for (number, name) in extra {
            if let Some(path) = crate::logo_index::resolve(&name) {
                let urls = crate::logo_index::cdn_urls(&path);
                if !urls.is_empty() {
                    resolved += 1;
                    candidates.push(DownloadJob {
                        number,
                        name,
                        urls,
                        from_index: true,
                    });
                }
            }
        }
        if resolved > 0 {
            tracing::info!(
                resolved,
                "logo pass index fallback matched {} channel(s) without logo URL",
                resolved
            );
        }
    }
    if candidates.is_empty() {
        tracing::info!(
            refresh_all,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "logo pass skipped: no candidates"
        );
        return 0;
    }
    tracing::info!(
        refresh_all,
        candidates = candidates.len(),
        "logo pass start"
    );
    let concurrency = (state.epg_runtime_cfg().logo.batch_concurrency as usize).max(1);
    let results: Vec<bool> = stream::iter(candidates)
        .map(|c| {
            let state = state.clone();
            async move { fetch_one(&state, c.number, c.name, &c.urls, c.from_index).await }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;
    let ok = results.iter().filter(|x| **x).count();
    tracing::info!(
        ok,
        total = results.len(),
        failed = results.len().saturating_sub(ok),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "logo pass finished"
    );
    ok
}

/// Copy a healthy registry `src_url` into an empty/non-http channel intent so
/// index-matched channels become normal exportable channels (idempotent).
async fn adopt_registry_intent(state: &Arc<AppState>) -> u64 {
    let res = sqlx::query(
        "UPDATE logical_channels
            SET logo = (SELECT r.src_url FROM logo_registry r
                         WHERE r.channel_pk = logical_channels.number)
          WHERE (logo IS NULL OR logo = '' OR logo NOT LIKE 'http%')
            AND COALESCE(meta_locks, '[]') NOT LIKE '%\"logo\"%'
            AND EXISTS (SELECT 1 FROM logo_registry r
                         WHERE r.channel_pk = logical_channels.number
                           AND r.status = 'ok'
                           AND r.src_url LIKE 'http%'
                           AND r.std_key IS NOT NULL AND r.std_key <> '')",
    )
    .execute(&state.db)
    .await;
    match res {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!(
                "logo pass adopted {} registry URLs into channel intent",
                r.rows_affected()
            );
            r.rows_affected()
        }
        Ok(r) => r.rows_affected(),
        Err(e) => {
            tracing::warn!("logo intent backfill failed: {}", e);
            0
        }
    }
}

/// Persist the winning index URL as the channel intent (only when the channel
/// still has no http intent and the logo field is not manually locked).
async fn adopt_index_intent(state: &Arc<AppState>, number: i64, url: &str) {
    match sqlx::query(
        "UPDATE logical_channels SET logo = ?1
          WHERE number = ?2
            AND (logo IS NULL OR logo = '' OR logo NOT LIKE 'http%')
            AND COALESCE(meta_locks, '[]') NOT LIKE '%\"logo\"%'",
    )
    .bind(url)
    .bind(number)
    .execute(&state.db)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::debug!(channel = number, url = %url, "logo intent adopted from index match");
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(channel = number, error = %e, "logo intent adopt failed"),
    }
}

/// Replace a broken stored logo URL with the URL that actually downloaded
/// (used when the index fallback rescues a channel whose intent URL failed).
async fn rewrite_logo_intent(state: &Arc<AppState>, number: i64, url: &str) {
    match sqlx::query(
        "UPDATE logical_channels SET logo = ?1
          WHERE number = ?2
            AND COALESCE(meta_locks, '[]') NOT LIKE '%\"logo\"%'",
    )
    .bind(url)
    .bind(number)
    .execute(&state.db)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!(channel = number, url = %url, "logo intent rewritten to working URL");
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(channel = number, error = %e, "logo intent rewrite failed"),
    }
}

/// Artwork spelling variants to try once the stored URL has failed. Icon
/// libraries disagree on naming — `央视台球` vs `CCTV央视台球`,
/// `东莞新闻综合` vs `广东东莞新闻综合`, `天津卫视4K` vs `天津卫视` — so a miss
/// is retried inside the same directory with the common spellings, cheapest and
/// most specific first. The stored stem is always first, so a channel whose
/// artwork already resolves never changes.
fn artwork_stem_candidates(stem: &str) -> Vec<String> {
    /// Regional libraries either prefix the province (`广东东莞新闻综合`) or
    /// drop it (`延边卫视` for `吉林延边卫视`).
    const PROVINCES: [&str; 34] = [
        "北京",
        "天津",
        "上海",
        "重庆",
        "河北",
        "山西",
        "辽宁",
        "吉林",
        "黑龙江",
        "江苏",
        "浙江",
        "安徽",
        "福建",
        "江西",
        "山东",
        "河南",
        "湖北",
        "湖南",
        "广东",
        "广西",
        "海南",
        "四川",
        "贵州",
        "云南",
        "陕西",
        "甘肃",
        "青海",
        "台湾",
        "内蒙古",
        "宁夏",
        "新疆",
        "西藏",
        "香港",
        "澳门",
    ];
    /// Province prefixes are the most speculative step, so only the regions the
    /// operator profiles actually use lead the list.
    const PREFIX_FIRST: [&str; 8] = [
        "广东", "湖南", "浙江", "江苏", "北京", "上海", "山东", "福建",
    ];
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };
    push(stem.to_string());
    let lower = stem.to_lowercase();
    // L1a — CCTV spellings: prefix case, prefix absence, and the UHD channels
    // whose key keeps the channel number (`CCTV164K` -> `CCTV4K` / `CCTV16`).
    if lower.starts_with("cctv") {
        let body = &stem[4..];
        push(format!("CCTV{}", body));
        push(body.to_string());
        // UHD keys keep the channel number in front of the marker
        // (`CCTV164K`): the icon set spells the UHD feed `CCTV4K` and the
        // regular feed `CCTV16`, so strip the marker before reading the number.
        let number_part = body.strip_suffix("4K").unwrap_or(body);
        let digits: String = number_part
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            push(format!("CCTV{}", digits));
        }
        if body.ends_with("4K") {
            push("CCTV4K".to_string());
        }
    } else {
        push(format!("CCTV{}", stem));
    }
    // L1b — 4K spellings: most libraries have no UHD variant of a satellite
    // channel (`天津卫视4K` -> `天津卫视`) and some name the UHD feed with a
    // `超高清` suffix (`广东4K` -> `广东4K超高清`).
    if let Some(base) = stem.strip_suffix("4K") {
        push(base.to_string());
    }
    push(format!("{}超高清", stem));
    // L1c — a bare city/genre name often needs its category word back.
    if !stem.ends_with("卫视") {
        push(format!("{}卫视", stem));
    }
    if !stem.ends_with("频道") {
        push(format!("{}频道", stem));
    }
    // L1d — drop a province the library does not spell (`四川康巴卫视` ->
    // `康巴卫视`).
    for province in PROVINCES {
        if let Some(rest) = stem.strip_prefix(province) {
            push(rest.to_string());
        }
    }
    // L2 — add the province for regional channels (`东莞新闻综合` ->
    // `广东东莞新闻综合`).
    for province in PREFIX_FIRST {
        if !stem.starts_with(province) {
            push(format!("{}{}", province, stem));
        }
    }
    out
}

/// Canonical file-key stem for a channel: `canonical_channel_key` sanitized
/// (lowercase, CJK kept), with `+` mapped to `plus` so `CCTV5` and `CCTV5+`
/// never collide. Falls back to the display name when the canonical key is empty.
fn logo_std_key(name: &str) -> String {
    let canonical = crate::handlers::canonical_channel_key(name);
    let canonical = if canonical.trim().is_empty() {
        String::new()
    } else {
        canonical.replace('+', "plus")
    };
    sanitize_std_key(&canonical)
        .or_else(|| sanitize_std_key(name))
        .unwrap_or_default()
}

async fn fetch_one(
    state: &Arc<AppState>,
    number: i64,
    name: String,
    urls: &[String],
    from_index: bool,
) -> bool {
    let key = match sanitize_std_key(&logo_std_key(&name)) {
        Some(k) => k,
        None => {
            let _ = logo_store::upsert_registry(
                &state.db,
                number,
                None,
                "missing",
                urls.first().map(String::as_str),
                None,
                Some("name not usable as file key"),
            )
            .await;
            return false;
        }
    };

    // Existing file identity (if any): a failed attempt must not un-map the
    // last good file — exports would then fall back and audits could orphan it.
    let prev_key: Option<String> =
        match sqlx::query_scalar("SELECT std_key FROM logo_registry WHERE channel_pk = ?")
            .bind(number)
            .fetch_optional(&state.db)
            .await
        {
            Ok(v) => v.flatten(),
            Err(_) => None,
        };
    let fail_key: String = prev_key
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| key.clone());

    let settings = state.epg_runtime_cfg().logo;
    let timeout = Duration::from_millis(settings.request_timeout_ms.max(1000));
    let max_bytes = settings.max_bytes.max(1024);
    // Icon hosts follow the environment proxy; when it is unusable the same
    // request is retried without a proxy so a broken proxy never loses artwork.
    let policy = super::fetch_http::FetchPolicy {
        timeout,
        connect_timeout: super::fetch_http::env_connect_timeout(),
        retries: 0,
        retry_backoff: Duration::from_millis(200),
        proxy: super::fetch_http::env_proxy_mode(),
        fallback_direct: true,
        tls: super::fetch_http::env_tls_policy(),
        ..super::fetch_http::FetchPolicy::default()
    };
    let client = match super::fetch_http::build_client(&policy) {
        Ok(c) => c,
        Err(e) => {
            return record_fail(
                state,
                number,
                &fail_key,
                urls.first().map(String::as_str).unwrap_or(""),
                &e,
            )
            .await
        }
    };
    let direct_client =
        super::fetch_http::build_client(&super::fetch_http::direct_fallback_policy(&policy)).ok();

    let mut last_err = String::from("unknown error");
    // A stored URL that keeps failing (404 / moved) gets one more chance
    // through the built-in/upgraded index; appended after the explicit URLs so
    // a working stored URL always wins.
    let original_len = urls.len();
    let mut all_urls: Vec<String> = urls.to_vec();
    if !from_index {
        if let Some(path) = crate::logo_index::resolve(&name) {
            for u in crate::logo_index::cdn_urls(&path) {
                if !all_urls.contains(&u) {
                    all_urls.push(u);
                }
            }
        }
    }
    for (url_idx, url) in all_urls.iter().enumerate() {
        let mut used_direct = false;
        for attempt in 0..=(settings.retry_times.max(1)) {
            let active = if used_direct {
                direct_client.as_ref().unwrap_or(&client)
            } else {
                &client
            };
            match active.get(url).send().await {
                Ok(resp) => {
                    if !resp.status().is_success() {
                        last_err = format!("HTTP {}", resp.status());
                        if !used_direct && super::fetch_http::is_proxy_auth_status(resp.status()) {
                            used_direct = true;
                        }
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
                        let ext = match sniff_extension(&bytes) {
                            Some(e) => e,
                            None => {
                                last_err = "not a PNG/JPEG/WebP image".to_string();
                                continue;
                            }
                        };
                        let filename = format!("{}.{}", key, ext);
                        let saved = save_file(state, number, &filename, url, &bytes).await;
                        if saved {
                            if from_index {
                                tracing::info!(
                                    channel = number,
                                    name = %name,
                                    key = %filename,
                                    url = %url,
                                    bytes = bytes.len(),
                                    "logo downloaded via index fallback"
                                );
                                adopt_index_intent(state, number, url).await;
                            } else {
                                tracing::debug!(
                                    channel = number,
                                    name = %name,
                                    key = %filename,
                                    url = %url,
                                    bytes = bytes.len(),
                                    "logo downloaded"
                                );
                                if url_idx >= original_len {
                                    rewrite_logo_intent(state, number, url).await;
                                }
                            }
                        }
                        return saved;
                    }
                }
                Err(e) => {
                    last_err = super::fetch_http::describe_error(url, &e);
                    if !used_direct
                        && super::fetch_http::should_fallback_direct(
                            &policy,
                            super::fetch_http::classify_error(&e),
                        )
                    {
                        used_direct = true;
                    }
                }
            }
            if attempt < settings.retry_times {
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
            }
        }
        // The stored URL lost. Retry the common spellings in the same directory
        // before moving to the next mirror / recording a miss; a hit rewrites
        // the channel's logo column so the next refetch goes straight to the
        // URL that works.
        if let Some((dir, file)) = url.rsplit_once('/') {
            if let Some((stem, ext)) = file.rsplit_once('.') {
                for candidate in artwork_stem_candidates(stem).into_iter().skip(1) {
                    let alt = format!("{}/{}.{}", dir, candidate, ext);
                    let Ok(resp) = client.get(&alt).send().await else {
                        continue;
                    };
                    if !resp.status().is_success() {
                        continue;
                    }
                    let Ok(bytes) = resp.bytes().await else {
                        continue;
                    };
                    if bytes.len() as u64 > max_bytes || !is_image_magic(&bytes) {
                        continue;
                    }
                    let Some(alt_ext) = sniff_extension(&bytes) else {
                        continue;
                    };
                    let filename = format!("{}.{}", key, alt_ext);
                    if save_file(state, number, &filename, &alt, &bytes).await {
                        let _ = sqlx::query(
                            "UPDATE logical_channels SET logo = ?1
                              WHERE number = ?2
                                AND COALESCE(meta_locks, '[]') NOT LIKE '%\"logo\"%'",
                        )
                        .bind(&alt)
                        .bind(number)
                        .execute(&state.db)
                        .await;
                        return true;
                    }
                }
            }
        }
    }
    tracing::warn!(
        channel = number,
        name = %name,
        key = %fail_key,
        urls = all_urls.len(),
        error = %last_err,
        "logo download failed for all candidate URLs"
    );
    record_fail(
        state,
        number,
        &fail_key,
        urls.first().map(String::as_str).unwrap_or(""),
        &last_err,
    )
    .await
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

/// File extension (no dot) for a sniffed image payload.
pub fn sniff_extension(bytes: &[u8]) -> Option<&'static str> {
    match sniff_content_type(bytes) {
        Some("image/png") => Some("png"),
        Some("image/jpeg") => Some("jpg"),
        Some("image/webp") => Some("webp"),
        _ => None,
    }
}

fn has_image_ext(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".png") || n.ends_with(".jpg") || n.ends_with(".jpeg") || n.ends_with(".webp")
}

/// Idempotent legacy migration for rows written before logos carried an image
/// extension / before the DB stopped being rewritten to `/logos/…`:
/// 1. channels whose `logo` column still points at an engine-rewritten
///    `/logos/<std_key>` (registry ok with an http source) are restored to the
///    upstream URL — exports then show the real address in 透传 mode;
/// 2. `ok` registry rows whose file has no image extension get the file
///    renamed to `<std_key>.<ext>` (ext from content sniff) and the registry
///    key updated, so `/logos/…` URLs carry a suffix.
/// Safe to run on every logo pass / audit.
pub async fn migrate_legacy_files(state: &Arc<AppState>) -> u64 {
    let dir = state.epg_runtime_cfg().logo.dir.clone();
    let mut changed = 0u64;

    // 1) Restore rewritten intent URLs (only the exact engine pattern).
    let rewritten: Vec<(i64, String, String, String)> = match sqlx::query_as(
        "SELECT c.number, c.logo, r.std_key, r.src_url
         FROM logical_channels c
         JOIN logo_registry r ON r.channel_pk = c.number
         WHERE c.logo LIKE '/logos/%' AND r.status = 'ok'
           AND r.src_url LIKE 'http://%' AND r.std_key IS NOT NULL",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("logo migration: restore query failed: {}", e);
            Vec::new()
        }
    };
    for (number, logo_val, std_key, src_url) in rewritten {
        if logo_val == format!("/logos/{}", std_key) {
            let ok = sqlx::query("UPDATE logical_channels SET logo = ? WHERE number = ?")
                .bind(&src_url)
                .bind(number)
                .execute(&state.db)
                .await
                .map(|r| r.rows_affected() > 0)
                .unwrap_or(false);
            if ok {
                changed += 1;
            }
        }
    }
    if changed > 0 {
        tracing::info!("logo migration: restored {} rewritten logo URLs", changed);
    }

    // 2) Extension-ify ok files that still lack one.
    let mut extless: Vec<(i64, String)> = Vec::new();
    match sqlx::query_as::<_, (i64, String)>(
        "SELECT channel_pk, std_key FROM logo_registry
         WHERE status = 'ok' AND std_key IS NOT NULL AND length(std_key) > 0",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => {
            for (num, key) in rows {
                if !has_image_ext(&key) {
                    extless.push((num, key));
                }
            }
        }
        Err(e) => tracing::warn!("logo migration: registry query failed: {}", e),
    };
    for (number, old_key) in extless {
        let src = std::path::Path::new(&dir).join(&old_key);
        let Ok(bytes) = std::fs::read(&src) else {
            continue;
        };
        let Some(ext) = sniff_extension(&bytes) else {
            continue;
        };
        let new_key = format!("{}.{}", old_key, ext);
        let dst = std::path::Path::new(&dir).join(&new_key);
        if std::fs::rename(&src, &dst).is_err() {
            continue;
        }
        let up = sqlx::query(
            "UPDATE logo_registry SET std_key = ?1, err = NULL
             WHERE channel_pk = ?2 AND std_key = ?3",
        )
        .bind(&new_key)
        .bind(number)
        .bind(&old_key)
        .execute(&state.db)
        .await
        .map(|r| r.rows_affected() > 0)
        .unwrap_or(false);
        if up {
            changed += 1;
        }
    }
    if changed > 0 {
        tracing::info!("logo migration: extended {} logo files", changed);
    }

    // 3) Canonicalize std_key stems to canonical_channel_key while keeping old
    // `/logos/<old-key>` URLs working through a legacy alias map.
    let mut canon_changed = 0u64;
    let pairs: Vec<(i64, String, String)> = match sqlx::query_as(
        "SELECT r.channel_pk, r.std_key, c.name
         FROM logo_registry r JOIN logical_channels c ON c.number = r.channel_pk
         WHERE r.status = 'ok' AND r.std_key IS NOT NULL AND length(r.std_key) > 0",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("logo migration: canonical query failed: {}", e);
            Vec::new()
        }
    };
    let mut legacy: serde_json::Map<String, serde_json::Value> = sqlx::query_scalar::<_, String>(
        "SELECT value FROM settings WHERE key = ?",
    )
    .bind(super::state::KEY_LOGO_LEGACY_KEYS)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|v| v.as_object().cloned())
    .unwrap_or_default();
    for (number, old_key, name) in pairs {
        let desired = logo_std_key(&name);
        if desired.is_empty() {
            continue;
        }
        let ext = old_key
            .rsplit_once('.')
            .filter(|(_, e)| has_image_ext(&format!("x.{e}")))
            .map(|(_, e)| e.to_string());
        let new_key = match ext {
            Some(e) => format!("{}.{}", desired, e),
            None => desired,
        };
        if new_key == old_key {
            continue;
        }
        let src = std::path::Path::new(&dir).join(&old_key);
        let dst = std::path::Path::new(&dir).join(&new_key);
        let src_exists = src.exists();
        let dst_exists = dst.exists();
        if src_exists {
            if dst_exists {
                let _ = std::fs::remove_file(&src);
            } else if std::fs::rename(&src, &dst).is_err() {
                continue;
            }
        } else if !dst_exists {
            // Registry points at a missing file (often a legacy key collision
            // like CCTV-5 / CCTV-5+): canonicalize the key and mark missing so
            // the next pass re-downloads it under the canonical name.
            let up = sqlx::query(
                "UPDATE logo_registry SET std_key = ?1, status = 'missing',
                        err = COALESCE(err, 'logo file missing')
                 WHERE channel_pk = ?2 AND std_key = ?3",
            )
            .bind(&new_key)
            .bind(number)
            .bind(&old_key)
            .execute(&state.db)
            .await
            .map(|r| r.rows_affected() > 0)
            .unwrap_or(false);
            if up {
                canon_changed += 1;
                legacy
                    .entry(old_key)
                    .or_insert(serde_json::Value::String(new_key));
            }
            continue;
        }
        let up = sqlx::query(
            "UPDATE logo_registry SET std_key = ?1, err = NULL
             WHERE channel_pk = ?2 AND std_key = ?3",
        )
        .bind(&new_key)
        .bind(number)
        .bind(&old_key)
        .execute(&state.db)
        .await
        .map(|r| r.rows_affected() > 0)
        .unwrap_or(false);
        if up {
            canon_changed += 1;
            legacy
                .entry(old_key)
                .or_insert(serde_json::Value::String(new_key));
        }
    }
    if canon_changed > 0 {
        super::state::persist_setting(
            &state.db,
            super::state::KEY_LOGO_LEGACY_KEYS,
            &serde_json::Value::Object(legacy).to_string(),
        )
        .await;
        tracing::info!("logo migration: canonicalized {} logo keys", canon_changed);
    }
    changed += canon_changed;
    changed
}

async fn save_file(state: &Arc<AppState>, number: i64, key: &str, url: &str, bytes: &[u8]) -> bool {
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
    // The channel `logo` column intentionally keeps the *intent* URL (remote,
    // or a user custom reference) — exports decide local-vs-remote at render
    // time from the registry, so toggling 本地/透传 never loses the upstream
    // logo address and refetches keep working.
    registry_ok
}

async fn record_fail(state: &Arc<AppState>, number: i64, key: &str, url: &str, err: &str) -> bool {
    if let Err(e) = logo_store::upsert_registry(
        &state.db,
        number,
        Some(key),
        "missing",
        Some(url),
        None,
        Some(err),
    )
    .await
    {
        tracing::warn!(channel = number, key = %key, error = %e, "logo registry failure record failed");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::artwork_stem_candidates;

    #[test]
    fn logo_std_key_uses_canonical_identity_and_keeps_plus_distinct() {
        use super::logo_std_key;
        assert_eq!(logo_std_key("CCTV-1综合"), "cctv1");
        assert_eq!(logo_std_key("CCTV-5体育"), "cctv5");
        assert_eq!(logo_std_key("CCTV-5+体育高清"), "cctv5plus");
        assert_eq!(logo_std_key("广东4K超高清 窄色域 30"), "广东4k");
        assert_eq!(logo_std_key("广州综合"), "广州综合");
    }

    #[test]
    fn artwork_candidates_keep_the_stored_stem_first() {
        assert_eq!(artwork_stem_candidates("CCTV1")[0], "CCTV1");
        assert_eq!(artwork_stem_candidates("湖南卫视")[0], "湖南卫视");
        assert_eq!(artwork_stem_candidates("东莞新闻综合")[0], "东莞新闻综合");
    }

    #[test]
    fn artwork_candidates_cover_cctv_spelling_variants() {
        // `央视台球` -> the library spells it `CCTV央视台球`.
        let cands = artwork_stem_candidates("央视台球");
        assert!(cands.contains(&"CCTV央视台球".to_string()), "{cands:?}");
        // `cctv央视台球` -> the prefix case differs between libraries.
        let cands = artwork_stem_candidates("cctv央视台球");
        assert!(cands.contains(&"CCTV央视台球".to_string()), "{cands:?}");
        // `CCTV1` also exists without the prefix in some libraries.
        let cands = artwork_stem_candidates("CCTV1");
        assert!(cands.contains(&"CCTV1".to_string()), "{cands:?}");
        assert!(cands.contains(&"1".to_string()), "{cands:?}");
    }

    #[test]
    fn artwork_candidates_add_province_prefixes_for_regional_channels() {
        let cands = artwork_stem_candidates("东莞新闻综合");
        assert!(cands.contains(&"广东东莞新闻综合".to_string()), "{cands:?}");
        let cands = artwork_stem_candidates("东莞生活资讯");
        assert!(cands.contains(&"广东东莞生活资讯".to_string()), "{cands:?}");
        // A stem that already carries the province is never prefixed twice.
        let cands = artwork_stem_candidates("广东东莞新闻综合");
        assert!(
            !cands.contains(&"广东广东东莞新闻综合".to_string()),
            "{cands:?}"
        );
    }

    #[test]
    fn artwork_candidates_cover_uhd_and_province_drop_variants() {
        // `CCTV164K` keeps the channel number in the key; libraries spell the
        // UHD feed `CCTV4K` or fall back to `CCTV16`.
        let cands = artwork_stem_candidates("CCTV164K");
        assert!(cands.contains(&"CCTV4K".to_string()), "{cands:?}");
        assert!(cands.contains(&"CCTV16".to_string()), "{cands:?}");
        // Satellite channels usually have no UHD variant in the icon set.
        let cands = artwork_stem_candidates("天津卫视4K");
        assert!(cands.contains(&"天津卫视".to_string()), "{cands:?}");
        // Some libraries name the UHD feed with a `超高清` suffix.
        let cands = artwork_stem_candidates("广东4K");
        assert!(cands.contains(&"广东4K超高清".to_string()), "{cands:?}");
        // A province the library does not spell is dropped.
        let cands = artwork_stem_candidates("四川康巴卫视");
        assert!(cands.contains(&"康巴卫视".to_string()), "{cands:?}");
        let cands = artwork_stem_candidates("吉林延边卫视");
        assert!(cands.contains(&"延边卫视".to_string()), "{cands:?}");
        // A bare name gets its category word back.
        let cands = artwork_stem_candidates("延边");
        assert!(cands.contains(&"延边卫视".to_string()), "{cands:?}");
    }

    #[test]
    fn artwork_candidates_are_unique_and_never_empty() {
        let cands = artwork_stem_candidates("东莞生活资讯");
        let mut sorted = cands.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), cands.len(), "{cands:?}");
        assert!(cands.iter().all(|c| !c.is_empty()), "{cands:?}");
    }
}
