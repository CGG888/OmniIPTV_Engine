//! EPG / logos admin REST handlers (EPG localization iteration 1).
//!
//! New namespace under `/api/epg/admin/*`, additive to the existing
//! `/api/epg/match`. Every endpoint is gated by `[epg].enabled`: while the
//! feature switch is off the routes answer 404 with an explicit hint so the
//! console can show an empty/dormant state instead of misleading data.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use omni_core_logic::epg_store::{self, EpgProvider, EpgProviderInput};
use omni_core_logic::logo_store;

use super::epg_scheduler;
use super::handlers::ApiResponse;
use super::logo_download;
use super::state::AppState;

/// 404 used by every gated handler while the runtime EPG switch is off.
fn disabled<T: Serialize>() -> ApiResponse<T> {
    ApiResponse::error_with_status(
        StatusCode::NOT_FOUND,
        "EPG feature is disabled (runtime switch off)",
    )
}

/// GET /api/epg/admin/status - feature switch + provider mirror list + job
/// placeholder (real job state lands with the fetch scheduler).
pub async fn admin_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    match epg_store::list(&state.db).await {
        Ok(providers) => {
            // Attach per-provider failure-cooldown deadline (iteration-3 #2).
            let cooldown: std::collections::HashMap<i64, i64> = match sqlx::query_as(
                "SELECT id, COALESCE(cooldown_until_ms, 0) FROM epg_providers",
            )
            .fetch_all(&state.db)
            .await
            {
                Ok(rows) => rows.into_iter().collect(),
                Err(_) => std::collections::HashMap::new(),
            };
            let provs: Vec<Value> = providers
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "name": p.name,
                        "kind": p.kind,
                        "url": p.url,
                        "priority": p.priority,
                        "enabled": p.enabled,
                        "timezone": p.timezone,
                        "updated_at": p.updated_at,
                        "cooldown_until_ms": cooldown.get(&p.id).copied().unwrap_or(0),
                    })
                })
                .collect();
            ApiResponse::success(json!({
                "enabled": state.epg_enabled(),
                "job": state.epg_runtime.snapshot().await,
                "providers": provs,
            }))
            .into_response()
        }
        Err(e) => ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
}

/// GET /api/epg/admin/providers - all providers in mirror order.
pub async fn providers_list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Vec<EpgProvider>>().into_response();
    }
    match epg_store::list(&state.db).await {
        Ok(providers) => ApiResponse::success(providers).into_response(),
        Err(e) => ApiResponse::<Vec<EpgProvider>>::error(e.to_string()).into_response(),
    }
}

/// POST /api/epg/admin/providers - create a provider (name unique).
pub async fn provider_create(
    State(state): State<Arc<AppState>>,
    Json(input): Json<EpgProviderInput>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<EpgProvider>().into_response();
    }
    match epg_store::insert(&state.db, &input).await {
        Ok(p) => ApiResponse::success(p).into_response(),
        Err(e) => {
            ApiResponse::<EpgProvider>::error_with_status(StatusCode::CONFLICT, e).into_response()
        }
    }
}

/// PATCH /api/epg/admin/providers/:id - partial update (only given fields are
/// touched; unchanged fields keep their stored values).
pub async fn provider_update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<EpgProvider>().into_response();
    }
    let current = match epg_store::get(&state.db, id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return ApiResponse::<EpgProvider>::error_with_status(
                StatusCode::NOT_FOUND,
                "provider not found",
            )
            .into_response();
        }
        Err(e) => return ApiResponse::<EpgProvider>::error(e.to_string()).into_response(),
    };

    let input = EpgProviderInput {
        name: payload
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| current.name.clone()),
        kind: payload
            .get("kind")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| current.kind.clone()),
        url: payload
            .get("url")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| current.url.clone()),
        priority: payload
            .get("priority")
            .and_then(|v| v.as_i64())
            .unwrap_or(current.priority),
        enabled: payload
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(current.enabled),
        timezone: match payload.get("timezone") {
            Some(v) => v
                .as_str()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            None => current.timezone.clone(),
        },
    };

    match epg_store::update(&state.db, id, &input).await {
        Ok(Some(p)) => ApiResponse::success(p).into_response(),
        Ok(None) => ApiResponse::<EpgProvider>::error_with_status(
            StatusCode::NOT_FOUND,
            "provider not found",
        )
        .into_response(),
        Err(e) => {
            ApiResponse::<EpgProvider>::error_with_status(StatusCode::CONFLICT, e).into_response()
        }
    }
}

/// DELETE /api/epg/admin/providers/:id - remove a provider.
pub async fn provider_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    match epg_store::delete(&state.db, id).await {
        Ok(true) => ApiResponse::success(json!({ "deleted": id })).into_response(),
        Ok(false) => {
            ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "provider not found")
                .into_response()
        }
        Err(e) => ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
}

/// POST /api/epg/admin/providers/:id/test - single-source pull verification.
/// Reuses the single-flight fetch round restricted to one provider (runs in
/// the background; progress lands in the `/api/epg/admin/status` job snapshot).
pub async fn provider_test(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    match epg_store::get(&state.db, id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::NOT_FOUND,
                "provider not found",
            )
            .into_response();
        }
        Err(e) => return ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
    match epg_scheduler::request_fetch(state, Some(id)).await {
        Ok(()) => {
            ApiResponse::success(json!({ "started": true, "provider_id": id })).into_response()
        }
        Err(e) if e.contains("already running") => {
            ApiResponse::<Value>::error_with_status(StatusCode::CONFLICT, e).into_response()
        }
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, e)
            .into_response(),
    }
}

/// POST /api/epg/admin/fetch - start a fetch round (optional `provider_id`);
/// claims the single-flight slot and runs in the background.
pub async fn fetch_start(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    let only = payload.get("provider_id").and_then(|v| v.as_i64());
    match epg_scheduler::request_fetch(state, only).await {
        Ok(()) => {
            ApiResponse::success(json!({ "started": true, "provider_id": only })).into_response()
        }
        Err(e) if e.contains("already running") => {
            ApiResponse::<Value>::error_with_status(StatusCode::CONFLICT, e).into_response()
        }
        Err(e) => ApiResponse::<Value>::error_with_status(StatusCode::INTERNAL_SERVER_ERROR, e)
            .into_response(),
    }
}

/// POST /api/epg/admin/fetch/cancel - cooperatively cancel the running round.
pub async fn fetch_cancel(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    let cancelled = epg_scheduler::cancel_fetch(&state).await;
    ApiResponse::success(json!({ "cancelled": cancelled })).into_response()
}

/// GET /api/epg/program?ch=<epg key>&date=YYYY-MM-DD - export A (programme
/// timeline for one channel/day; `date` defaults to today, +08:00 viewer time).
pub async fn epg_program(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    let ch = match params.get("ch").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(c) => c.to_string(),
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'ch' (EPG key) parameter",
            )
            .into_response();
        }
    };
    let date = params
        .get("date")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| omni_core_logic::epg_store::local_date(8 * 3600));
    match omni_core_logic::epg_store::programs_on_date(&state.db, &ch, &date).await {
        Ok(programs) => ApiResponse::success(json!({
            "channel": ch,
            "date": date,
            "programs": programs,
        }))
        .into_response(),
        Err(e) => ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
}

/// GET /api/epg/channel/:number/programs?date=YYYY-MM-DD - programme timeline
/// for one logical channel (edit-modal "today" panel). Resolves every EPG key
/// of that channel (`epg_channel_id` + `epg_aliases.epg_key`), merges the rows
/// across providers/keys, dedupes by start_time and sorts by start. `date`
/// defaults to today (+08:00 viewer time). Gated like the other EPG exports.
pub async fn epg_channel_programs(
    State(state): State<Arc<AppState>>,
    Path(number): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    let date = params
        .get("date")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| omni_core_logic::epg_store::local_date(8 * 3600));

    let name_row: Option<String> =
        match sqlx::query_scalar("SELECT name FROM logical_channels WHERE number = ?")
            .bind(number)
            .fetch_optional(&state.db)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return ApiResponse::<Value>::error(format!("channel query failed: {}", e))
                    .into_response()
            }
        };
    let Some(name) = name_row else {
        return ApiResponse::<Value>::error_with_status(StatusCode::NOT_FOUND, "channel not found")
            .into_response();
    };

    // All EPG keys this channel can resolve to: its own tvg-id plus every
    // alias row bound to it (manual + auto).
    let mut keys: Vec<String> = Vec::new();
    let own_id: Option<String> =
        match sqlx::query_scalar("SELECT epg_channel_id FROM logical_channels WHERE number = ?")
            .bind(number)
            .fetch_optional(&state.db)
            .await
        {
            Ok(v) => v.flatten(),
            Err(_) => None,
        };
    if let Some(id) = own_id {
        if !id.trim().is_empty() {
            keys.push(id);
        }
    }
    let alias_keys: Vec<String> =
        match sqlx::query_scalar("SELECT epg_key FROM epg_aliases WHERE channel_pk = ?")
            .bind(number)
            .fetch_all(&state.db)
            .await
        {
            Ok(k) => k,
            Err(_) => Vec::new(),
        };
    keys.extend(alias_keys);

    let mut programs: Vec<omni_core_logic::epg_store::EpgCacheRow> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for key in &keys {
        if let Ok(rows) = omni_core_logic::epg_store::programs_on_date(&state.db, key, &date).await
        {
            for p in rows {
                if !seen.insert(p.start_time) {
                    continue;
                }
                programs.push(p);
            }
        }
    }
    programs.sort_by_key(|p| p.start_time);

    ApiResponse::success(json!({
        "number": number,
        "name": name,
        "date": date,
        "programs": programs,
    }))
    .into_response()
}

/// GET /api/epg/debug/match?name=<channel>&threshold=<dist> - P3 match-test
/// tool: score every engine channel against the query (normalized
/// Levenshtein), return candidates within `threshold` (default 5).
pub async fn epg_debug_match(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    let name = match params
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(n) => n.to_string(),
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'name' parameter",
            )
            .into_response();
        }
    };
    let threshold: usize = params
        .get("threshold")
        .and_then(|v| v.parse().ok())
        .unwrap_or(5)
        .min(50);

    let rows: Vec<(i64, String, Option<String>)> = match sqlx::query_as(
        "SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("match query failed: {}", e))
                .into_response()
        }
    };

    let query_norm = omni_core_logic::epg_matcher::normalize_text(&name);
    let mut hits: Vec<Value> = Vec::new();
    for (number, ch_name, tvg) in rows {
        let norm = omni_core_logic::epg_matcher::normalize_text(&ch_name);
        let dist = omni_core_logic::epg_matcher::levenshtein_distance(&query_norm, &norm);
        if dist <= threshold {
            let conf = if dist == 0 {
                1.0
            } else {
                1.0 - (dist as f64 / (threshold as f64 + 1.0))
            };
            hits.push(json!({
                "number": number,
                "name": ch_name,
                "tvg_id": tvg,
                "distance": dist,
                "confidence": conf,
            }));
        }
    }
    hits.sort_by(|a, b| {
        let da = a.get("distance").and_then(|v| v.as_i64()).unwrap_or(0);
        let db = b.get("distance").and_then(|v| v.as_i64()).unwrap_or(0);
        da.cmp(&db)
    });
    ApiResponse::success(json!({
        "query": name,
        "threshold": threshold,
        "candidates": hits.iter().take(20).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// GET /epg?ch=<channel>&date=YYYY-MM-DD - export C, DIYP-compatible single
/// object (field layout verified against mainstream DIYP/百川 servers, e.g.
/// https://github.com/taksssss/iptv-tool): {channel_name,date,url,icon,
/// epg_data:[{start:"HH:MM",end:"HH:MM",title,desc}]}. Times are +08:00 local.
pub async fn epg_export_c(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    // `ch` is the canonical DIYP/百川 parameter; `channel` is accepted as an
    // alias so 超级直播-style clients (which send `?channel=…`) also work.
    let ch = match params
        .get("ch")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            params
                .get("channel")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        }) {
        Some(c) => c.to_string(),
        None => {
            return ApiResponse::<Value>::error_with_status(
                StatusCode::BAD_REQUEST,
                "Missing 'ch' / 'channel' parameter",
            )
            .into_response();
        }
    };
    let date = params
        .get("date")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| omni_core_logic::epg_store::local_date(8 * 3600));

    // Resolve the queried display name to an engine channel (normalized exact
    // first, then a small Levenshtein fallback) so we can collect its keys.
    let rows: Vec<(i64, String, Option<String>)> = match sqlx::query_as(
        "SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("channel query failed: {}", e))
                .into_response()
        }
    };
    let qn = omni_core_logic::epg_matcher::normalize_text(&ch);
    let mut best: Option<(i64, String, Option<String>, usize)> = None;
    for (num, name, tvg) in rows {
        let nn = omni_core_logic::epg_matcher::normalize_text(&name);
        let d = omni_core_logic::epg_matcher::levenshtein_distance(&qn, &nn);
        let better = match &best {
            None => true,
            Some((_, _, _, bd)) => d < *bd,
        };
        if better {
            best = Some((num, name.clone(), tvg.clone(), d));
        }
    }

    let mut keys: Vec<String> = Vec::new();
    if let Some((_, _, tvg, d)) = &best {
        if *d <= 2 {
            if let Some(t) = tvg {
                if !t.trim().is_empty() {
                    keys.push(t.clone());
                }
            }
            let num = best.as_ref().map(|b| b.0).unwrap_or(0);
            let alias_keys: Vec<String> =
                match sqlx::query_scalar("SELECT epg_key FROM epg_aliases WHERE channel_pk = ?")
                    .bind(num)
                    .fetch_all(&state.db)
                    .await
                {
                    Ok(k) => k,
                    Err(_) => Vec::new(),
                };
            keys.extend(alias_keys);
        }
    }

    let mut epg: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for key in keys {
        if let Ok(rows) = omni_core_logic::epg_store::programs_on_date(&state.db, &key, &date).await
        {
            for p in rows {
                if !seen.insert(p.start_time) {
                    continue;
                }
                epg.push(json!({
                    "start": fmt_hhmm(p.start_time, 8 * 3600),
                    "end": fmt_hhmm(p.end_time, 8 * 3600),
                    "title": p.program_name,
                    "desc": p.description.unwrap_or_default(),
                }));
            }
        }
    }
    epg.sort_by_key(|v| {
        v.get("start")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string()
    });

    ApiResponse::success(json!({
        "channel_name": ch,
        "date": date,
        "url": "",
        "icon": "",
        "epg_data": epg,
    }))
    .into_response()
}

/// +08:00 HH:MM for a UTC epoch.
fn fmt_hhmm(epoch: i64, offset_secs: i64) -> String {
    use chrono::{DateTime, FixedOffset, Utc};
    let off = FixedOffset::east_opt(offset_secs as i32)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).expect("fixed offset"));
    match DateTime::<Utc>::from_timestamp(epoch, 0) {
        Some(dt) => dt.with_timezone(&off).format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// GET /api/epg/logos/status - logo registry list + current config.
pub async fn logos_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    match logo_store::registry_rows(&state.db).await {
        Ok(rows) => ApiResponse::success(json!({
            // The logo switch is separate from the EPG master switch; `enabled`
            // reflects the logo pipeline so the console can grey the section out.
            "enabled": state.logos_enabled(),
            "mode": state.epg_runtime_cfg().logo.mode,
            "dir": state.epg_runtime_cfg().logo.dir,
            "rows": rows,
        }))
        .into_response(),
        Err(e) => ApiResponse::<Value>::error(e.to_string()).into_response(),
    }
}

/// POST /api/epg/logos/refetch - enqueue a logo pass (`refresh_all` optional).
pub async fn logos_refetch(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if !state.logos_enabled() || state.epg_runtime_cfg().logo.mode != "local" {
        return disabled::<Value>().into_response();
    }
    let refresh_all = payload
        .get("refresh_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let started = logo_download::request_refetch(state, refresh_all);
    ApiResponse::success(json!({ "started": started, "refresh_all": refresh_all })).into_response()
}

/// GET /api/epg/coverage - per-group EPG/logo coverage (channels that carry a
/// tvg-id vs a downloaded logo). Rows only for groups with channels.
pub async fn epg_coverage(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }
    type Row = (Option<String>, i64, i64, i64, i64);
    let rows: Vec<Row> = match sqlx::query_as(
        "SELECT c.group_name, COUNT(*) AS total,
                SUM(CASE WHEN (c.epg_channel_id IS NOT NULL AND length(trim(c.epg_channel_id)) > 0)
                          OR EXISTS (SELECT 1 FROM epg_aliases a WHERE a.channel_pk = c.number)
                         THEN 1 ELSE 0 END) AS with_epg,
                SUM(CASE WHEN r.status = 'ok' THEN 1 ELSE 0 END) AS logo_ok,
                SUM(CASE WHEN c.logo IS NOT NULL AND length(trim(c.logo)) > 0
                         THEN 1 ELSE 0 END) AS logo_url
         FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number
         GROUP BY c.group_name
         ORDER BY c.group_name IS NULL, c.group_name",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("coverage query failed: {}", e))
                .into_response()
        }
    };

    let groups: Vec<Value> = rows
        .into_iter()
        .map(|(group, total, with_epg, logo_ok, logo_url)| {
            json!({
                "group": group.unwrap_or_default(),
                "total": total,
                "with_epg": with_epg,
                "no_epg": total - with_epg,
                "logo_ok": logo_ok,
                "logo_url": logo_url,
            })
        })
        .collect();
    ApiResponse::success(json!({ "enabled": true, "groups": groups })).into_response()
}

/// Process-local short cache for the `epg_cache` date-window aggregate
/// (MIN/MAX/COUNT DISTINCT date). Computing it scans the whole cache table,
/// so we keep the result briefly instead of rescanning on every summary poll.
struct EpgWindowSnapshot {
    at: std::time::Instant,
    min_date: Option<String>,
    max_date: Option<String>,
    distinct_days: i64,
}

static EPG_WINDOW_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<EpgWindowSnapshot>>> =
    std::sync::OnceLock::new();

const EPG_WINDOW_TTL: std::time::Duration = std::time::Duration::from_secs(15);

/// Top-of-page stats for the EPG console pane:
/// - `channels`: total / with_epg / no_epg (same semantics as coverage:
///   tvg-id declared OR owns an alias row);
/// - `logos`: url_total / ok / pending(=url with non-ok registry) / no_url
///   (no logo URL on the channel row);
/// - `epg`: cached date window (min/max/distinct days) with offset from today
///   (+08:00) so the UI can show "coverage from -N to +M days".
pub async fn epg_summary(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.epg_enabled() {
        return disabled::<Value>().into_response();
    }

    // One aggregate over logical_channels LEFT JOIN logo_registry (1:1 via
    // logo_registry PK): total channels, EPG-keyed channels, channels that
    // carry a logo URL, and how many of those downloaded OK.
    type ChanAgg = (i64, i64, i64, i64);
    let (total, with_epg, url_total, logo_ok) = match sqlx::query_as::<_, ChanAgg>(
        "SELECT COUNT(*),
                SUM(CASE WHEN (c.epg_channel_id IS NOT NULL AND length(trim(c.epg_channel_id)) > 0)
                          OR EXISTS (SELECT 1 FROM epg_aliases a WHERE a.channel_pk = c.number)
                         THEN 1 ELSE 0 END),
                SUM(CASE WHEN c.logo IS NOT NULL AND length(trim(c.logo)) > 0
                         THEN 1 ELSE 0 END),
                SUM(CASE WHEN c.logo IS NOT NULL AND length(trim(c.logo)) > 0
                          AND r.status = 'ok' THEN 1 ELSE 0 END)
         FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number",
    )
    .fetch_one(&state.db)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return ApiResponse::<Value>::error(format!("summary query failed: {}", e))
                .into_response()
        }
    };

    // Cached epg_cache date window (full-table scan; TTL 15s). The std Mutex
    // guard must not be held across an .await (would make the handler future
    // non-Send), so read the cache, drop the guard, and only re-lock to store.
    let cell = EPG_WINDOW_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    let cached = {
        let guard = cell.lock().unwrap();
        guard
            .as_ref()
            .filter(|s| s.at.elapsed() < EPG_WINDOW_TTL)
            .map(|s| (s.min_date.clone(), s.max_date.clone(), s.distinct_days))
    };
    let (min_date, max_date, distinct_days) = match cached {
        Some(v) => v,
        None => {
            type Win = (Option<String>, Option<String>, i64);
            let v: Win = match sqlx::query_as(
                "SELECT MIN(date), MAX(date), COUNT(DISTINCT date) FROM epg_cache",
            )
            .fetch_one(&state.db)
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    return ApiResponse::<Value>::error(format!("window query failed: {}", e))
                        .into_response()
                }
            };
            let mut guard = cell.lock().unwrap();
            *guard = Some(EpgWindowSnapshot {
                at: std::time::Instant::now(),
                min_date: v.0.clone(),
                max_date: v.1.clone(),
                distinct_days: v.2,
            });
            v
        }
    };

    // Day offsets relative to today (+08:00 viewer day).
    let (days_before, days_after) = day_offsets(min_date.as_deref(), max_date.as_deref());

    ApiResponse::success(json!({
        "enabled": true,
        "channels": {
            "total": total,
            "with_epg": with_epg,
            "no_epg": total - with_epg,
        },
        "logos": {
            "url_total": url_total,
            "ok": logo_ok,
            "pending": url_total - logo_ok,
            "no_url": total - url_total,
        },
        "epg": {
            "min_date": min_date,
            "max_date": max_date,
            "distinct_days": distinct_days,
            "days_before": days_before,
            "days_after": days_after,
        },
    }))
    .into_response()
}

/// Days between today (+08:00) and the cache window bounds.
fn day_offsets(min_date: Option<&str>, max_date: Option<&str>) -> (i64, i64) {
    use chrono::NaiveDate;
    let today = omni_core_logic::epg_store::local_date(8 * 3600);
    let today = NaiveDate::parse_from_str(&today, "%Y-%m-%d").unwrap_or_else(|_| NaiveDate::MIN);
    let parse = |s: Option<&str>| -> Option<NaiveDate> {
        s.and_then(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d").ok())
    };
    let before = parse(min_date)
        .map(|d| (today - d).num_days())
        .unwrap_or(0)
        .max(0);
    let after = parse(max_date)
        .map(|d| (d - today).num_days())
        .unwrap_or(0)
        .max(0);
    (before, after)
}
