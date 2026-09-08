//! EPG fetch scheduler & round runner (EPG localization iteration 1).
//!
//! Bridges the pure core pieces into the running process:
//! - [`start`] spawns the daily loop (runs at `[epg].fetch_hour`, local time)
//!   when `[epg].enabled` is on;
//! - [`request_fetch`] claims the single-flight slot and runs the round on a
//!   background task so HTTP handlers return immediately;
//! - each provider round does a bounded HTTP GET (gzip aware), resolves the
//!   own-channel key set, parses on `spawn_blocking` and writes only the own
//!   rows via the idempotent upsert.
//! Outcomes land in the shared [`EpgRuntime`] snapshot for REST/WS.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use omni_core_logic::epg_jobs::{EpgRunResult, EpgRuntime};
use omni_core_logic::epg_store::{self, EpgProvider};
use omni_core_logic::epg_xmltv::{self, OwnChannelMatch, XmltvProgram};
use tokio::time::sleep;

use super::state::AppState;

/// Per-request HTTP timeout for XMLTV pulls.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Body size cap (plain and after gunzip). Full XMLTV feeds routinely exceed
/// 64 MiB (a real-world domestic feed measured ~72 MB), so 256 MiB is the
/// ceiling; parsing is spawn_blocking and rows are filtered before storage.
const MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;

/// Start the daily EPG fetch loop. No-op while `[epg].enabled` is off.
pub fn start(state: Arc<AppState>) {
    if !state.settings.epg.enabled {
        return;
    }
    let hour = state.settings.epg.fetch_hour.min(23);
    tokio::spawn(async move {
        daily_loop(state, hour).await;
    });
}

async fn daily_loop(state: Arc<AppState>, hour: u32) {
    loop {
        sleep(seconds_until_hour(hour)).await;
        if !state.settings.epg.enabled {
            continue;
        }
        match execute_round(state.clone(), None).await {
            Ok(()) => state.epg_runtime.touch_daily().await,
            Err(e) => tracing::warn!("epg daily round skipped: {}", e),
        }
        // Retention runs on the same daily pass regardless of fetch outcome
        // (keeps the cache bounded even when an upstream fetch fails), then a
        // light orphan audit sweeps unowned cache rows and logo files.
        super::epg_retention::run_retention(state.clone()).await;
        super::epg_audit::run_audit(state.clone()).await;
    }
}

fn seconds_until_hour(hour: u32) -> Duration {
    use chrono::Timelike;
    let now = chrono::Local::now();
    let mut target = now.date_naive().and_hms_opt(hour, 0, 0).unwrap_or_else(|| {
        now.date_naive().and_hms_opt(0, 0, 0).expect("midnight")
    });
    if target <= now.naive_local() {
        target += chrono::Duration::days(1);
    }
    let secs = (target - now.naive_local()).num_seconds().max(1) as u64;
    Duration::from_secs(secs)
}

/// Manual entry for the admin REST layer: claim the single job slot and run
/// the round in the background (does not block the HTTP request).
pub async fn request_fetch(state: Arc<AppState>, only: Option<i64>) -> Result<(), String> {
    if !state.settings.epg.enabled {
        return Err("EPG feature is disabled ([epg].enabled=false)".to_string());
    }
    state.epg_runtime.begin(only).await?;
    let worker = state.clone();
    tokio::spawn(async move {
        run_locked(worker, only).await;
    });
    Ok(())
}

/// Blocking entry used by the daily loop (begin + run + finish).
pub async fn execute_round(state: Arc<AppState>, only: Option<i64>) -> Result<(), String> {
    if !state.settings.epg.enabled {
        return Err("EPG feature is disabled ([epg].enabled=false)".to_string());
    }
    state.epg_runtime.begin(only).await?;
    run_locked(state, only).await;
    Ok(())
}

/// Cooperative cancel of the running round.
pub async fn cancel_fetch(state: &Arc<AppState>) -> bool {
    state.epg_runtime.cancel().await
}

/// Run one round under an already-claimed slot; always releases the slot.
async fn run_locked(state: Arc<AppState>, only: Option<i64>) {
    let providers = match epg_store::list(&state.db).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("epg fetch round aborted: {}", e);
            state.epg_runtime.finish(Vec::new(), false).await;
            return;
        }
    };

    // Failure cooldown deadline per provider (iteration-3 #2): a mirror that
    // just failed is skipped by auto rounds until the deadline; manual
    // single-provider requests (`only`) ignore the cooldown so a retry is
    // always possible.
    let now = now_ms();
    let cooldown_until: std::collections::HashMap<i64, i64> = match sqlx::query_as(
        "SELECT id, COALESCE(cooldown_until_ms, 0) FROM epg_providers",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows.into_iter().collect(),
        Err(e) => {
            tracing::warn!("epg round cooldown query failed: {}", e);
            std::collections::HashMap::new()
        }
    };
    const FAILURE_COOLDOWN_MS: i64 = 5 * 60 * 1000; // mirrors failover breaker (5 min)

    let mut results: Vec<EpgRunResult> = Vec::new();
    for p in &providers {
        if state.epg_runtime.is_cancelled().await {
            break;
        }
        if !p.enabled {
            continue;
        }
        if let Some(id) = only {
            if p.id != id {
                continue;
            }
        } else if cooldown_until.get(&p.id).copied().unwrap_or(0) > now {
            tracing::info!(
                "epg: provider #{} ({}) in cooldown, skipped",
                p.id,
                p.name
            );
            continue;
        }

        let r = fetch_provider(&state, p).await;
        if r.ok {
            // Success (or 304 unchanged): clear any prior cooldown.
            let _ = epg_store::set_provider_cooldown(&state.db, p.id, 0).await;
        } else {
            let _ = epg_store::set_provider_cooldown(
                &state.db,
                p.id,
                now + FAILURE_COOLDOWN_MS,
            )
            .await;
        }
        results.push(r);
    }
    let cancelled = state.epg_runtime.is_cancelled().await;
    // A provider round wrote (or refreshed) rows: the next /epg.xml[.gz]
    // request must rebuild the export document once (iteration-3 export B).
    if results.iter().any(|r| r.ok && (r.kept > 0 || r.changed > 0)) {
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
    let parse = tokio::task::spawn_blocking(move || {
        let feed = epg_xmltv::parse_xmltv_full(&body)?;
        let total = feed.programmes.len();
        let (matches, hits) = epg_xmltv::associate_channels(&own_rows, &feed.channels);
        let mut keys = db_keys;
        keys.extend(hits.iter().cloned());
        let filtered: Vec<XmltvProgram> = feed
            .programmes
            .into_iter()
            .filter(|x| keys.contains(&x.channel))
            .collect();
        Ok::<(usize, Vec<XmltvProgram>, Vec<OwnChannelMatch>), String>((total, filtered, matches))
    })
    .await
    .map_err(|e| format!("parse task join: {}", e));

    let (total, filtered, matches) = match parse {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return fail_result(p, e),
        Err(e) => return fail_result(p, e),
    };

    match epg_xmltv::ingest_programs(&state.db, &p.name, &filtered, tz).await {
        Ok(stats) => {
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
                let conf = if m.by_tvg { 1.0 } else { 0.95 };
                let _ = epg_store::upsert_alias(&state.db, m.channel_pk, &p.name, &m.epg_key, "auto", conf).await;
            }
            EpgRunResult {
                provider_id: p.id,
                provider_name: p.name.clone(),
                kind: p.kind.clone(),
                ok: true,
                read: total,
                kept: stats.kept,
                changed: stats.changed,
                error: None,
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
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| format!("http client: {}", e))?;
    let mut req = client.get(url);
    if let Some(e) = etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, e);
    }
    if let Some(m) = last_modified {
        req = req.header(reqwest::header::IF_MODIFIED_SINCE, m);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("GET {}: {}", url, e))?;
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
    let bytes = resp.bytes().await.map_err(|e| format!("read body: {}", e))?;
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
