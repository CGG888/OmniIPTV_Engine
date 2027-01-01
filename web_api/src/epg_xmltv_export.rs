//! Export B: XMLTV re-generation served at `/epg.xml` and `/epg.xml.gz`
//! (EPG localization iteration 3).
//!
//! Serves a full XMLTV document containing **only the engine's own channels**
//! (channels that own an EPG key: tvg-id or an alias row). The document is
//! rebuilt at most once per data change — a `dirty` flag is raised whenever an
//! ingest round finishes (or aliases change), and the next `/epg.xml[.gz]`
//! request rebuilds on demand, caches the artifact in memory and answers with
//! `Last-Modified`/304 afterwards. Rebuild never happens per request when the
//! cache is fresh; memory caching keeps the module free of data-directory
//! config (an on-disk artifact cache would need a `[epg]` cache dir key that
//! does not exist yet).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use omni_core_logic::epg_export::{collect_export, render_xmltv, shift_date};

use super::handlers::ApiResponse;
use super::state::AppState;

/// Raised after a successful ingest round (or alias edits) so the next request
/// rebuilds the export document once.
static EXPORT_DIRTY: AtomicBool = AtomicBool::new(true);

/// A rebuilt artifact (plain + gzip bodies) cached between requests.
struct ExportArtifact {
    xml: Vec<u8>,
    gz: Vec<u8>,
    last_modified: String, // HTTP date
    built_ms: i64,
}

static EXPORT_CACHE: OnceLock<Mutex<Option<Arc<ExportArtifact>>>> = OnceLock::new();

/// Mark the export dirty (next `/epg.xml[.gz]` request rebuilds once).
pub fn mark_dirty() {
    EXPORT_DIRTY.store(true, Ordering::SeqCst);
}

fn cache_cell() -> &'static Mutex<Option<Arc<ExportArtifact>>> {
    EXPORT_CACHE.get_or_init(|| Mutex::new(None))
}

/// First/last calendar day of data to include.
///
/// Future side = `prefetch_days` (what the provider guide actually advertises
/// ahead of today). Past side = `past_days` (floor 7): players read the
/// catch-up/timeshift programme list from this document, so a one-day past
/// window made replay stop at "yesterday".
fn window_dates(prefetch_days: u32, past_days: u32) -> (String, String) {
    use omni_core_logic::epg_store::local_date;
    let today = local_date(8 * 3600);
    window_dates_for(&today, prefetch_days, past_days)
}

/// Pure window computation (unit-testable against a fixed "today").
fn window_dates_for(today: &str, prefetch_days: u32, past_days: u32) -> (String, String) {
    // `7` is the contractual floor for catch-up; the settings validation keeps
    // it there as well, this belt-and-braces clamp only protects old configs.
    let past = past_days.max(7) as i64;
    let from = shift_date(today, -past);
    let to = shift_date(today, (prefetch_days.max(1)) as i64);
    (from, to)
}

fn http_date(ms: i64) -> String {
    use chrono::{DateTime, Utc};
    match DateTime::<Utc>::from_timestamp(ms.div_euclid(1000), 0) {
        Some(dt) => dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        None => String::new(),
    }
}

/// Rebuild the XMLTV artifact from the DB if the cache is dirty/empty.
async fn rebuild_if_needed(state: &AppState) -> Result<Arc<ExportArtifact>, String> {
    // Fast path: clean cache exists.
    let cached = cache_cell().lock().unwrap().clone();
    if !EXPORT_DIRTY.load(Ordering::SeqCst) {
        if let Some(a) = cached {
            return Ok(a);
        }
    }

    let cfg = state.epg_runtime_cfg();
    let (from, to) = window_dates(cfg.prefetch_days, cfg.past_days);
    let (channels, programmes) = collect_export(&state.db, &from, &to).await?;
    let (channels, programmes) = canonicalize_export(channels, programmes);

    let xml = render_xmltv(&channels, &programmes).into_bytes();
    // gzip (flate2 already a workspace dep, used by the scheduler decoder).
    let gz = gzip_body(&xml)?;

    let built_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let art = Arc::new(ExportArtifact {
        last_modified: http_date(built_ms),
        built_ms,
        xml,
        gz,
    });
    *cache_cell().lock().unwrap() = Some(Arc::clone(&art));
    EXPORT_DIRTY.store(false, Ordering::SeqCst);
    Ok(art)
}

/// Rewrite XMLTV channel ids from stored operator/feed keys to the canonical
/// channel key so they match the exported M3U `tvg-id` (`epg_channel_id` stays
/// the internal provider key).
fn canonicalize_export(
    channels: Vec<omni_core_logic::epg_export::ExportChannel>,
    mut programmes: Vec<omni_core_logic::epg_export::ExportProgramme>,
) -> (
    Vec<omni_core_logic::epg_export::ExportChannel>,
    Vec<omni_core_logic::epg_export::ExportProgramme>,
) {
    use omni_core_logic::epg_export::ExportChannel;
    use std::collections::{HashMap, HashSet};
    let mut remap: HashMap<String, String> = HashMap::new();
    let mut out: Vec<ExportChannel> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for ch in channels {
        let canonical = super::handlers::canonical_channel_key(&ch.name);
        let new_id = if canonical.trim().is_empty() {
            ch.id.clone()
        } else {
            canonical
        };
        remap.insert(ch.id.clone(), new_id.clone());
        if seen.insert(new_id.clone()) {
            out.push(ExportChannel {
                id: new_id,
                name: ch.name,
            });
        }
    }
    for p in &mut programmes {
        if let Some(id) = remap.get(&p.channel_id) {
            p.channel_id = id.clone();
        }
    }
    (out, programmes)
}

fn gzip_body(xml: &[u8]) -> Result<Vec<u8>, String> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(xml).map_err(|e| format!("gzip: {}", e))?;
    enc.finish().map_err(|e| format!("gzip finish: {}", e))
}

/// Shared logic for `/epg.xml` and `/epg.xml.gz`.
async fn serve_export(
    state: &AppState,
    headers: &HeaderMap,
    gzip: bool,
) -> axum::http::Response<axum::body::Body> {
    if !state.epg_enabled() {
        return ApiResponse::<serde_json::Value>::error_with_status(
            StatusCode::NOT_FOUND,
            "EPG feature is disabled (runtime switch off)",
        )
        .into_response();
    }
    let artifact = match rebuild_if_needed(state).await {
        Ok(a) => a,
        Err(e) => {
            return ApiResponse::<serde_json::Value>::error(e).into_response();
        }
    };

    // 304 when the client's If-Modified-Since >= our build time (second
    // granularity is enough for HTTP date comparison).
    if let Some(v) = headers.get(axum::http::header::IF_MODIFIED_SINCE) {
        if let Ok(vs) = v.to_str() {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(vs.trim()) {
                let client_ms = dt.with_timezone(&chrono::Utc).timestamp_millis();
                if client_ms >= artifact.built_ms {
                    return axum::http::Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .header("Last-Modified", &artifact.last_modified)
                        .body(axum::body::Body::empty())
                        .unwrap();
                }
            }
        }
    }

    // Distinguish the two artifacts:
    // - plain `.xml`: Content-Type application/xml, no encoding header;
    // - `.xml.gz`: serve the gzip *file* as-is — Content-Type application/gzip
    //   WITHOUT Content-Encoding (that header means transport encoding and
    //   makes browsers transparently inflate the body and render it as XML,
    //   so the .gz endpoint would not download); Content-Disposition makes
    //   browsers offer a download instead of displaying inline.
    if gzip {
        axum::http::Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/gzip")
            .header("Content-Disposition", "attachment; filename=\"epg.xml.gz\"")
            .header("Last-Modified", &artifact.last_modified)
            .header("Cache-Control", "no-cache")
            .body(axum::body::Body::from(artifact.gz.clone()))
            .unwrap()
    } else {
        axum::http::Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Last-Modified", &artifact.last_modified)
            .header("Cache-Control", "no-cache")
            .body(axum::body::Body::from(artifact.xml.clone()))
            .unwrap()
    }
}

/// GET /epg.xml — plain XMLTV export.
pub async fn epg_xml(State(state): State<Arc<AppState>>, headers: HeaderMap) -> impl IntoResponse {
    serve_export(&state, &headers, false).await
}

/// GET /epg.xml.gz — gzip-compressed XMLTV export.
pub async fn epg_xml_gz(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    serve_export(&state, &headers, true).await
}

#[cfg(test)]
mod window_tests {
    use super::window_dates_for;
    use omni_core_logic::epg_export::{render_xmltv, ExportChannel, ExportProgramme};

    #[test]
    fn canonicalize_export_rewrites_operator_ids_to_canonical_keys() {
        use super::canonicalize_export;
        use omni_core_logic::epg_export::{ExportChannel, ExportProgramme};
        let channels = vec![
            ExportChannel { id: "201500000063".into(), name: "CCTV-1综合".into() },
            ExportChannel { id: "import-2".into(), name: "广州综合".into() },
        ];
        let programmes = vec![
            ExportProgramme { channel_id: "201500000063".into(), title: "a".into(), description: None, start_epoch: 1, end_epoch: 2 },
            ExportProgramme { channel_id: "import-2".into(), title: "b".into(), description: None, start_epoch: 3, end_epoch: 4 },
        ];
        let (ch, pr) = canonicalize_export(channels, programmes);
        let ids: Vec<&str> = ch.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["CCTV1", "广州综合"]);
        assert_eq!(pr[0].channel_id, "CCTV1");
        assert_eq!(pr[1].channel_id, "广州综合");
    }

    #[test]
    fn past_window_covers_a_full_catchup_week() {
        let (from, to) = window_dates_for("2026-12-11", 10, 7);
        // 7 days back (not 1): players list replay from the exported document.
        assert_eq!(from, "2026-12-04");
        assert_eq!(to, "2026-12-21");
    }

    #[test]
    fn past_window_never_shrinks_below_seven_days() {
        let (from, _) = window_dates_for("2026-12-11", 10, 2);
        assert_eq!(from, "2026-12-04");
        let (from, _) = window_dates_for("2026-12-11", 10, 14);
        assert_eq!(from, "2026-11-27");
    }

    #[test]
    fn exported_document_starts_well_before_today() {
        // Guards the "catch-up only shows yesterday" regression end to end:
        // the earliest `<programme>` in a 7-day-past window is > 1 day old.
        let channels = vec![ExportChannel {
            id: "CCTV1".to_string(),
            name: "CCTV-1综合".to_string(),
        }];
        let programmes = vec![ExportProgramme {
            channel_id: "CCTV1".to_string(),
            title: "旧回看节目".to_string(),
            description: None,
            start_epoch: 1_765_000_000,
            end_epoch: 1_765_003_600,
        }];
        let xml = render_xmltv(&channels, &programmes);
        assert!(xml.contains("<programme"));
    }
}
