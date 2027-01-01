//! EPG fetch scheduler & round runner (EPG localization iteration 1, extended
//! by the runtime-settings iteration).
//!
//! Bridges the pure core pieces into the running process:
//! - [`start`] spawns a resident scheduler loop (always; dormant while the
//!   runtime EPG switch is off). The loop reads the live runtime config, so
//!   `enabled` and the daily `fetch_times` (multiple `HH:MM`, engine-local)
//!   take effect without a restart;
//! - [`request_fetch`] claims the single-flight slot and runs the round on a
//!   background task so HTTP handlers return immediately;
//! - each provider round does a bounded HTTP GET (gzip aware), resolves the
//!   own-channel key set, parses on `spawn_blocking` and writes only the own
//!   rows via the idempotent upsert.
//! Outcomes land in the shared `EpgRuntime` snapshot for REST/WS.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDate, NaiveTime};
use flate2::read::GzDecoder;
use omni_core_logic::epg_cfg::EpgRuntimeCfg;
use omni_core_logic::epg_jobs::EpgRunResult;
use omni_core_logic::epg_store::{self, EpgProvider};
use omni_core_logic::epg_xmltv::{self, XmltvProgram};
use tokio::time::sleep;

use super::state::AppState;

/// Per-request HTTP timeout for XMLTV pulls.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Body size cap (plain and after gunzip). Full XMLTV feeds routinely exceed
/// 64 MiB (a real-world domestic feed measured ~72 MB), so 256 MiB is the
/// ceiling; parsing is spawn_blocking and rows are filtered before storage.
const MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;
/// Scheduler polling cadence: recompute the next fetch instant at least every
/// minute so runtime config edits (switch / times) are honored promptly.
const SCHED_POLL_MS: u64 = 60_000;

/// Start the resident EPG scheduler loop (dormant while disabled; runs fetch
/// rounds at every configured daily time when enabled).
pub fn start(state: Arc<AppState>) {
    tokio::spawn(async move {
        // Seed the linked operator EPG provider for existing official
        // interfaces before the loop begins (source captures also ensure it).
        super::epg_operator::ensure_all_providers(&state).await;
        scheduler_loop(state).await;
    });
}

async fn scheduler_loop(state: Arc<AppState>) {
    loop {
        let cfg = state.epg_runtime_cfg();
        if !cfg.enabled {
            sleep(Duration::from_millis(SCHED_POLL_MS)).await;
            continue;
        }
        // Per-provider `interval_min` schedules run independently from the
        // global daily fetch times (0 = disabled for that provider).
        match epg_store::due_by_interval(&state.db, now_ms()).await {
            Ok(due) if !due.is_empty() => {
                if let Err(e) = execute_round(state.clone(), RoundFilter::Ids(due)).await {
                    tracing::debug!("epg interval round skipped: {}", e);
                }
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("epg interval query failed: {}", e),
        }
        if cfg.fetch_times_minutes().is_empty() {
            sleep(Duration::from_millis(SCHED_POLL_MS)).await;
            continue;
        }
        // Delay to the next fetch instant among the configured times. Poll in
        // ≤1 min steps so a mid-wait config change is picked up quickly.
        let delay_ms = match next_fetch_delay_ms(&cfg) {
            Some(d) => d,
            None => {
                sleep(Duration::from_millis(SCHED_POLL_MS)).await;
                continue;
            }
        };
        if delay_ms > SCHED_POLL_MS {
            sleep(Duration::from_millis(SCHED_POLL_MS)).await;
            continue;
        }
        sleep(Duration::from_millis(delay_ms.max(1))).await;
        // Single-fire at the instant; the next loop iteration moves on to the
        // following configured time (or the next day).
        run_scheduled_pass(&state).await;
    }
}

/// One scheduled pass: fetch round (when still enabled) + retention + audit.
async fn run_scheduled_pass(state: &Arc<AppState>) {
    if !state.epg_enabled() {
        return;
    }
    match execute_round(state.clone(), RoundFilter::All).await {
        Ok(()) => state.epg_runtime.touch_daily().await,
        Err(e) => tracing::warn!("epg scheduled round skipped: {}", e),
    }
    // Retention runs on the same scheduled pass regardless of fetch outcome
    // (keeps the cache bounded even when an upstream fetch fails), then a
    // light orphan audit sweeps unowned cache rows and logo files.
    super::epg_retention::run_retention(state.clone()).await;
    super::epg_audit::run_audit(state.clone()).await;
}

/// Milliseconds until the next fetch instant among `cfg.fetch_times`
/// (engine-local time); `None` when there is no usable time configured.
fn next_fetch_delay_ms(cfg: &EpgRuntimeCfg) -> Option<u64> {
    let mins = cfg.fetch_times_minutes();
    if mins.is_empty() {
        return None;
    }
    let now = Local::now();
    let today = now.date_naive();
    let to_dt = |day: NaiveDate, minute: u32| -> Option<chrono::DateTime<Local>> {
        let t = NaiveTime::from_hms_opt(minute / 60, minute % 60, 0)?;
        day.and_time(t).and_local_timezone(Local).single()
    };
    let mut best: Option<chrono::DateTime<Local>> = None;
    for &m in &mins {
        if let Some(cand) = to_dt(today, m) {
            if cand > now && best.map(|b| cand < b).unwrap_or(true) {
                best = Some(cand);
            }
        }
    }
    let target = match best {
        Some(b) => b,
        // Every time today already passed -> the earliest time tomorrow.
        None => to_dt(today + chrono::Duration::days(1), mins[0])?,
    };
    let ms = target.timestamp_millis() - now.timestamp_millis();
    Some(ms.max(1) as u64)
}

/// Epoch ms of the next scheduled fetch instant (for the settings UI preview);
/// `None` when the feature is off or no time is configured.
pub fn next_run_ms(cfg: &EpgRuntimeCfg) -> Option<i64> {
    if !cfg.enabled {
        return None;
    }
    next_fetch_delay_ms(cfg).map(|d| now_ms() + d as i64)
}

/// Which providers one round covers.
#[derive(Debug, Clone)]
pub enum RoundFilter {
    /// Every enabled provider in priority order (cooldown aware).
    All,
    /// Exactly one provider; cooldown is ignored so a manual retry always runs.
    One(i64),
    /// An explicit ordered list (source-sync chain: operator first, then the
    /// third-party providers that opted into `sync_after_source`).
    Ids(Vec<i64>),
}

impl RoundFilter {
    fn label(&self) -> Option<i64> {
        match self {
            RoundFilter::All => None,
            RoundFilter::One(id) => Some(*id),
            RoundFilter::Ids(ids) => ids.first().copied(),
        }
    }
}

/// Manual entry for the admin REST layer: claim the single job slot and run
/// the round in the background (does not block the HTTP request).
pub async fn request_fetch(state: Arc<AppState>, only: Option<i64>) -> Result<(), String> {
    let filter = match only {
        Some(id) => RoundFilter::One(id),
        None => RoundFilter::All,
    };
    request_round(state, filter).await
}

/// Background round for an explicit provider chain (source-sync linkage).
pub async fn request_chain(state: Arc<AppState>, ids: Vec<i64>) -> Result<(), String> {
    if ids.is_empty() {
        return Err("no providers in chain".to_string());
    }
    request_round(state, RoundFilter::Ids(ids)).await
}

async fn request_round(state: Arc<AppState>, filter: RoundFilter) -> Result<(), String> {
    if !state.epg_enabled() {
        return Err("EPG feature is disabled (runtime switch off)".to_string());
    }
    state.epg_runtime.begin(filter.label()).await?;
    let worker = state.clone();
    tokio::spawn(async move {
        run_locked(worker, filter).await;
    });
    Ok(())
}

/// Blocking entry used by the scheduled loop (begin + run + finish).
pub async fn execute_round(state: Arc<AppState>, filter: RoundFilter) -> Result<(), String> {
    if !state.epg_enabled() {
        return Err("EPG feature is disabled (runtime switch off)".to_string());
    }
    state.epg_runtime.begin(filter.label()).await?;
    run_locked(state, filter).await;
    Ok(())
}

/// Cooperative cancel of the running round.
pub async fn cancel_fetch(state: &Arc<AppState>) -> bool {
    state.epg_runtime.cancel().await
}

/// Run one round under an already-claimed slot; always releases the slot.
async fn run_locked(state: Arc<AppState>, filter: RoundFilter) {
    super::epg_operator::ensure_all_providers(&state).await;
    let all = match epg_store::list(&state.db).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("epg fetch round aborted: {}", e);
            state.epg_runtime.finish(Vec::new(), false).await;
            return;
        }
    };
    // Ordered selection: an explicit chain keeps its own order (operator pass
    // first), everything else follows provider priority.
    let providers: Vec<EpgProvider> = match &filter {
        RoundFilter::All => all,
        RoundFilter::One(id) => all.into_iter().filter(|p| p.id == *id).collect(),
        RoundFilter::Ids(ids) => {
            let mut picked: Vec<EpgProvider> = Vec::new();
            for id in ids {
                if let Some(p) = all.iter().find(|p| p.id == *id) {
                    picked.push(p.clone());
                }
            }
            picked
        }
    };

    // Failure cooldown deadline per provider (iteration-3 #2, made runtime
    // adjustable): a mirror that just failed is skipped by auto rounds until
    // the deadline; manual single-provider requests (`only`) ignore the
    // cooldown so a retry is always possible.
    let now = now_ms();
    let cooldown_ms = (state.epg_runtime_cfg().failure_cooldown_min as i64)
        .max(1)
        .saturating_mul(60_000);
    let cooldown_until: std::collections::HashMap<i64, i64> =
        match sqlx::query_as("SELECT id, COALESCE(cooldown_until_ms, 0) FROM epg_providers")
            .fetch_all(&state.db)
            .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                tracing::warn!("epg round cooldown query failed: {}", e);
                std::collections::HashMap::new()
            }
        };

    let mut results: Vec<EpgRunResult> = Vec::new();
    for p in &providers {
        if state.epg_runtime.is_cancelled().await {
            break;
        }
        if !p.enabled {
            continue;
        }
        if matches!(filter, RoundFilter::All)
            && cooldown_until.get(&p.id).copied().unwrap_or(0) > now
        {
            tracing::info!("epg: provider #{} ({}) in cooldown, skipped", p.id, p.name);
            continue;
        }

        let r = fetch_provider(&state, p).await;
        if r.ok {
            // Success (or 304 unchanged): clear any prior cooldown.
            let _ = epg_store::set_provider_cooldown(&state.db, p.id, 0).await;
        } else {
            let _ = epg_store::set_provider_cooldown(&state.db, p.id, now + cooldown_ms).await;
        }
        // Per-provider schedule bookkeeping (`interval_min` due computation and
        // the console's last-fetch / last-success columns).
        let _ = epg_store::mark_provider_fetch(&state.db, p.id, r.ok).await;
        results.push(r);
    }
    let cancelled = state.epg_runtime.is_cancelled().await;
    // A provider round wrote (or refreshed) rows: the next /epg.xml[.gz]
    // request must rebuild the export document once (iteration-3 export B).
    if results
        .iter()
        .any(|r| r.ok && (r.kept > 0 || r.changed > 0))
    {
        super::epg_xmltv_export::mark_dirty();
    }
    state.epg_runtime.finish(results, cancelled).await;
}

fn fail_result(p: &EpgProvider, error: String) -> EpgRunResult {
    EpgRunResult {
        provider_id: p.id,
        provider_name: p.name.clone(),
        kind: p.kind.clone(),
        ok: false,
        read: 0,
        kept: 0,
        changed: 0,
        error: Some(error),
        not_modified: false,
        at_ms: now_ms(),
    }
}

fn unchanged_result(p: &EpgProvider) -> EpgRunResult {
    // 304 Not Modified: feed unchanged since last fetch (nothing re-ingested).
    EpgRunResult {
        provider_id: p.id,
        provider_name: p.name.clone(),
        kind: p.kind.clone(),
        ok: true,
        read: 0,
        kept: 0,
        changed: 0,
        error: None,
        not_modified: true,
        at_ms: now_ms(),
    }
}

/// Outcome of one conditional HTTP GET.
struct FetchOutcome {
    not_modified: bool,
    bytes: Vec<u8>,
    etag: Option<String>,
    last_modified: Option<String>,
}

async fn fetch_provider(state: &Arc<AppState>, p: &EpgProvider) -> EpgRunResult {
    if p.kind == "operator" {
        return super::epg_operator::fetch_provider(state, p).await;
    }
    let tz = tz_offset_secs(p.timezone.as_deref());
    let (etag, last_modified) = match epg_store::provider_http_state(&state.db, p.id).await {
        Ok(v) => v,
        Err(_) => (None, None),
    };
    let outcome = match fetch_body(&p.url, etag.as_deref(), last_modified.as_deref()).await {
        Ok(o) => o,
        Err(e) => return fail_result(p, e),
    };
    if outcome.not_modified {
        return unchanged_result(p);
    }
    // Engine channel identities for feed association + keys already owned
    // (tvg-ids / previous aliases) that must keep matching even without a
    // fresh display-name hit.
    let own_rows = match epg_store::own_channels(&state.db).await {
        Ok(rows) => rows,
        Err(e) => return fail_result(p, e),
    };
    let db_keys = match epg_store::own_epg_keys(&state.db, &p.name).await {
        Ok(keys) => keys,
        Err(e) => return fail_result(p, e),
    };

    let name = p.name.clone();
    let body = outcome.bytes;
    let mut canon_map = epg_store::canonical_key_map(&state.db)
        .await
        .unwrap_or_default();
    let canonical_values: std::collections::HashSet<String> = canon_map.values().cloned().collect();
    let legacy_keys: Vec<String> = canon_map
        .iter()
        .filter(|(k, v)| k != v && !canonical_values.contains(*k))
        .map(|(k, _)| k.clone())
        .collect();
    let parse = tokio::task::spawn_blocking(move || {
        let feed = epg_xmltv::parse_xmltv_full(&body)?;
        let total = feed.programmes.len();
        let (matches, hits) = super::epg_match::associate_channels(&own_rows, &feed.channels);
        let mut keys = db_keys;
        keys.extend(hits.iter().cloned());
        // Store matched feed keys under the logical channel's canonical
        // epg_channel_id, so operator and third-party rows share one key and
        // the priority overlay can fill gaps across providers.
        let pk_to_tvg: std::collections::HashMap<i64, String> = own_rows
            .iter()
            .filter_map(|(pk, _, tvg)| {
                tvg.as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(|t| (*pk, t.to_string()))
            })
            .collect();
        for m in &matches {
            if let Some(tvg) = pk_to_tvg.get(&m.channel_pk) {
                canon_map
                    .entry(m.epg_key.clone())
                    .or_insert_with(|| tvg.clone());
            }
        }
        let mut filtered: Vec<XmltvProgram> = feed
            .programmes
            .into_iter()
            .filter(|x| keys.contains(&x.channel))
            .collect();
        for prog in &mut filtered {
            if let Some(canon) = canon_map.get(&prog.channel) {
                if canon != &prog.channel {
                    prog.channel = canon.clone();
                }
            }
        }
        Ok::<(usize, Vec<XmltvProgram>, Vec<super::epg_match::ChannelMatch>), String>((total, filtered, matches))
    })
    .await
    .map_err(|e| format!("parse task join: {}", e));

    let (total, filtered, matches) = match parse {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!(provider = %p.name, provider_id = p.id, error = %e, "epg xmltv parse/match failed");
            return fail_result(p, e);
        }
        Err(e) => {
            tracing::warn!(provider = %p.name, provider_id = p.id, error = %e, "epg xmltv parse task join failed");
            return fail_result(p, e);
        }
    };
    if matches.is_empty() {
        tracing::warn!(
            provider = %p.name,
            provider_id = p.id,
            feed_channels = total,
            "epg xmltv match found no engine channel"
        );
    } else {
        tracing::info!(
            provider = %p.name,
            provider_id = p.id,
            feed_programmes = total,
            matched_channels = matches.len(),
            kept_programmes = filtered.len(),
            "epg xmltv match completed"
        );
    }

    match epg_xmltv::ingest_programs(&state.db, &p.name, &filtered, tz).await {
        Ok(stats) => {
            // Canonical keys replace legacy feed keys for this provider; drop
            // the old rows so cache size and provider stats stay accurate.
            for legacy in &legacy_keys {
                let _ = sqlx::query("DELETE FROM epg_cache WHERE provider = ? AND channel_id = ?")
                    .bind(&p.name)
                    .bind(legacy)
                    .execute(&state.db)
                    .await;
            }
            // Keep the fresh validators for the next conditional request.
            let _ = epg_store::save_provider_http_state(
                &state.db,
                p.id,
                outcome.etag.as_deref(),
                outcome.last_modified.as_deref(),
            )
            .await;
            // Persist the auto associations so later rounds & the channel UI
            // can resolve this provider's key per channel (manual wins).
            for m in &matches {
                let _ = epg_store::upsert_alias(
                    &state.db,
                    m.channel_pk,
                    &p.name,
                    &m.epg_key,
                    "auto",
                    m.confidence,
                )
                .await;
            }
            tracing::info!(
                provider = %p.name,
                provider_id = p.id,
                read = total,
                kept = stats.kept,
                changed = stats.changed,
                aliases = matches.len(),
                "epg xmltv ingest completed"
            );
            EpgRunResult {
                provider_id: p.id,
                provider_name: p.name.clone(),
                kind: p.kind.clone(),
                ok: true,
                read: total,
                kept: stats.kept,
                changed: stats.changed,
                error: None,
                not_modified: false,
                at_ms: now_ms(),
            }
        }
        Err(e) => fail_result(p, e),
    }
}

/// Bounded conditional GET with optional gzip inflation (.gz URL or
/// Content-Encoding). Returns a [`FetchOutcome`] (304 short-circuits).
async fn fetch_body(
    url: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<FetchOutcome, String> {
    // Third-party feeds follow the environment proxy and fall back to a direct
    // connection when it is missing, refusing connections or demanding
    // credentials; retries cover transient 5xx / rate limits.
    let policy = super::fetch_http::FetchPolicy {
        timeout: FETCH_TIMEOUT,
        connect_timeout: super::fetch_http::env_connect_timeout(),
        retries: super::fetch_http::env_retries().unwrap_or(2),
        retry_backoff: super::fetch_http::env_retry_backoff()
            .unwrap_or(std::time::Duration::from_millis(500)),
        proxy: super::fetch_http::env_proxy_mode(),
        fallback_direct: true,
        tls: super::fetch_http::env_tls_policy(),
        ..super::fetch_http::FetchPolicy::default()
    };
    let resp = super::fetch_http::send_with_policy(&policy, url, |client| {
        let mut req = client.get(url);
        if let Some(e) = etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, e);
        }
        if let Some(m) = last_modified {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, m);
        }
        req
    })
    .await?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(FetchOutcome {
            not_modified: true,
            bytes: Vec::new(),
            etag: None,
            last_modified: None,
        });
    }
    if !resp.status().is_success() {
        return Err(format!("GET {} -> HTTP {}", url, resp.status()));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_BODY_BYTES {
            return Err(format!("body too large: {} bytes", len));
        }
    }
    let gz_url = url.to_ascii_lowercase().ends_with(".gz");
    let gz_header = resp
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false);
    let etag_out = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let last_modified_out = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read body: {}", e))?;
    if bytes.len() as u64 > MAX_BODY_BYTES {
        return Err("body too large".to_string());
    }
    let bytes = if gz_url || gz_header {
        inflate_gzip(&bytes)?
    } else {
        bytes.to_vec()
    };
    Ok(FetchOutcome {
        not_modified: false,
        bytes,
        etag: etag_out,
        last_modified: last_modified_out,
    })
}

fn inflate_gzip(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    GzDecoder::new(raw)
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("gzip decode: {}", e))?;
    if out.len() as u64 > MAX_BODY_BYTES {
        return Err("inflated body too large".to_string());
    }
    Ok(out)
}

/// Numeric provider timezone (`+08:00` / `+0800` / `Z`); default China +08:00.
fn tz_offset_secs(tz: Option<&str>) -> i64 {
    let Some(tok) = tz else { return 8 * 3600 };
    let tok = tok.trim();
    if tok.is_empty() || tok == "Z" || tok == "UTC" {
        return 0;
    }
    let (sign, body) = match tok.as_bytes()[0] {
        b'+' => (1i64, &tok[1..]),
        b'-' => (-1i64, &tok[1..]),
        _ => (1i64, tok),
    };
    let digits: String = body.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return 8 * 3600;
    }
    let hh: i64 = digits[..2].parse().unwrap_or(8);
    let mm: i64 = digits[2..4].parse().unwrap_or(0);
    sign * (hh * 3600 + mm * 60)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
