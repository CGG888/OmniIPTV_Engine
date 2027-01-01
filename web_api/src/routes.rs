//! API routes configuration
//!
//! Defines all REST and WebSocket endpoints.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{
    extract::State,
    middleware,
    routing::{get, patch, post},
    Router,
};
use std::sync::Arc;

use super::admin_token;
use super::epg_admin;
use super::epg_capacity;
use super::epg_xmltv_export;
use super::handlers;
use super::iptv_interface;
use super::playlist_export;
use super::portal_profiles;
use super::quality_probe;
use super::state::AppState;
use super::ws_console::ws_handler;

/// Request logger middleware.
///
/// Records one line per /api request at TRACE only: the public splice front
/// server already logs every request at DEBUG/TRACE (splice_server.rs), so a
/// DEBUG record here would duplicate each one. TRACE keeps full per-request
/// forensics without double-writing at DEBUG.
async fn log_requests(req: axum::extract::Request, next: middleware::Next) -> impl IntoResponse {
    let path = req.uri().path().to_string();
    let method = req.method().to_string();
    tracing::trace!("{} {}", method, path);
    next.run(req).await
}

/// Admin-token gate middleware (see `admin_token`): no-op only when
/// `[server] admin_token_mode = "off"` is explicitly selected. The default
/// `write` mode protects every mutating admin request and fails closed until
/// a token is configured.
async fn admin_token_gate(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    match admin_token::reject(&state, &req) {
        Some(response) => response,
        None => next.run(req).await,
    }
}

/// Create API router with all routes
pub fn create_router(state: Arc<AppState>) -> Router {
    let api_routes = Router::new()
        // Health & Status
        .route("/health", get(handlers::health_check))
        .route("/status", get(handlers::get_status))
        .route("/metrics", get(handlers::get_metrics))
        .route("/diag", get(handlers::get_diag))
        .route("/network/interfaces", get(handlers::get_network_interfaces))
        .route("/config", get(handlers::get_config))
        .route(
            "/config/file",
            get(handlers::get_config_file).put(handlers::put_config_file),
        )
        .route("/config/file/backups", get(handlers::get_config_backups))
        .route("/config/file/restore", post(handlers::post_config_restore))
        .route("/config/file/default", post(handlers::post_config_default))
        .route(
            "/config/file/fields",
            get(handlers::get_config_file_fields).put(handlers::put_config_file_fields),
        )
        .route("/admin/restart", post(handlers::post_admin_restart))
        .route(
            "/logs",
            get(handlers::get_logs).delete(handlers::delete_log),
        )
        // Channels
        .route("/channels", get(handlers::list_channels))
        .route(
            "/channels/batch-delete",
            post(handlers::delete_channels_batch),
        )
        .route(
            "/channels/:id",
            get(handlers::get_channel)
                .delete(handlers::delete_channel)
                .patch(handlers::update_channel_meta),
        )
        // The console and the public API documentation both address metadata
        // edits as /channels/:id/meta. Keep the original collection-item PATCH
        // as well so existing callers on either spelling keep working.
        .route("/channels/:id/meta", patch(handlers::update_channel_meta))
        .route("/channels/:id/stream", get(handlers::get_stream_url))
        .route("/channels/:id/switch", post(handlers::switch_source))
        .route(
            "/channels/:id/play-result",
            post(handlers::post_play_result),
        )
        // Manual maintenance: collapse equivalent spellings of one source
        // (`/rtp/` vs `/udp/`, `rtp://` vs `udp://`, gateway hop vs direct join)
        // inside every channel. `?dry_run=1` previews. (T-32)
        .route(
            "/channels/dedupe-sources",
            post(handlers::dedupe_channel_sources),
        )
        // Channel maintenance: merge alias-duplicate channels + re-derive the
        // nine auto groups (respecting meta_locks); `?apply=1` writes.
        .route("/channels/normalize", post(handlers::normalize_channels))
        // SPS quality probe (opt-in via [network] quality_probe_enabled).
        .route(
            "/channels/quality-probe",
            post(quality_probe::probe_all_handler),
        )
        .route(
            "/channels/:id/quality-probe",
            post(quality_probe::probe_channel_handler),
        )
        // Stream control (console "断开")
        .route("/stream/disconnect", post(handlers::disconnect_group))
        // Unicast / catch-up session control (/status raw rows)
        .route(
            "/stream/disconnect-unicast",
            post(handlers::disconnect_unicast),
        )
        // EPG
        .route("/epg/match", get(handlers::match_epg))
        // Export A: programme timeline (gated by [epg].enabled)
        .route("/epg/program", get(epg_admin::epg_program))
        // Edit-modal "today" timeline for one logical channel (gated)
        .route(
            "/epg/channel/:number/programs",
            get(epg_admin::epg_channel_programs),
        )
        .route("/epg/coverage", get(epg_admin::epg_coverage))
        .route("/epg/overview", get(epg_admin::epg_overview))
        // Top-of-page summary (channels/logos/date window; gated)
        .route("/epg/summary", get(epg_admin::epg_summary))
        .route("/epg/debug/match", get(epg_admin::epg_debug_match))
        // EPG admin namespace (gated by `[epg].enabled`; 404 while off)
        .route("/epg/admin/status", get(epg_admin::admin_status))
        .route(
            "/epg/admin/providers",
            get(epg_admin::providers_list).post(epg_admin::provider_create),
        )
        .route(
            "/epg/admin/providers/:id",
            patch(epg_admin::provider_update).delete(epg_admin::provider_delete),
        )
        .route(
            "/epg/admin/providers/:id/test",
            post(epg_admin::provider_test),
        )
        .route("/epg/admin/fetch", post(epg_admin::fetch_start))
        .route("/epg/admin/fetch/cancel", post(epg_admin::fetch_cancel))
        .route("/epg/logos/status", get(epg_admin::logos_status))
        .route("/epg/logos/refetch", post(epg_admin::logos_refetch))
        .route("/epg/logos/index/status", get(logo_index_status))
        .route("/epg/logos/index/update", post(logo_index_update))
        // P6 capacity/cleanup (gated by [epg].enabled)
        .route("/epg/capacity", get(epg_capacity::epg_capacity))
        .route(
            "/epg/capacity/cleanup",
            post(epg_capacity::epg_capacity_cleanup),
        )
        .route(
            "/epg/capacity/vacuum",
            post(epg_capacity::epg_capacity_vacuum),
        )
        // M3U Import
        .route("/import/m3u", post(handlers::import_m3u))
        .route("/import/m3u/url", get(handlers::import_m3u_from_url))
        // IPTV interface capture (console settings sub-tab): operator portal →
        // standard M3U → the same channel-library upsert as a manual import
        .route(
            "/iptv/interfaces",
            get(iptv_interface::list).post(iptv_interface::create),
        )
        .route(
            "/iptv/interfaces/preview",
            post(iptv_interface::preview_draft),
        )
        .route(
            "/iptv/interfaces/auth-test",
            post(iptv_interface::auth_test),
        )
        .route(
            "/iptv/interfaces/:id",
            patch(iptv_interface::update).delete(iptv_interface::delete),
        )
        .route(
            "/iptv/interfaces/:id/fetch",
            post(iptv_interface::fetch_one),
        )
        // Data-driven portal profiles + province/city/operator catalog.
        .route(
            "/portal/profiles",
            get(portal_profiles::api_list).post(portal_profiles::api_upsert_profile),
        )
        .route(
            "/portal/profiles/:id",
            axum::routing::put(portal_profiles::api_update_profile)
                .delete(portal_profiles::api_delete_profile),
        )
        .route(
            "/portal/profiles/:id/revisions",
            get(portal_profiles::api_profile_revisions),
        )
        .route(
            "/portal/profiles/:id/rollback",
            post(portal_profiles::api_profile_rollback),
        )
        .route(
            "/portal/regions",
            post(portal_profiles::api_upsert_region),
        )
        .route(
            "/portal/regions/:province/:city/:operator",
            axum::routing::delete(portal_profiles::api_delete_region),
        )
        .route(
            "/portal/operator-interfaces",
            get(portal_profiles::api_operator_interfaces),
        )
        .route(
            "/portal/data/update",
            post(portal_profiles::api_update_portal_data),
        )
        .route(
            "/portal/data/reload",
            post(portal_profiles::api_reload_portal_data),
        )
        .route(
            "/portal/load-errors",
            get(portal_profiles::api_portal_load_errors),
        )
        .route(
            "/portal/regions/reset-customized",
            post(portal_profiles::api_reset_region_customized),
        )
        .route(
            "/portal/data/export",
            get(portal_profiles::api_portal_data_export),
        )
        .route(
            "/portal/lines",
            get(portal_profiles::api_list_lines).post(portal_profiles::api_upsert_line),
        )
        .route(
            "/portal/lines/:id",
            axum::routing::put(portal_profiles::api_update_line)
                .delete(portal_profiles::api_delete_line),
        )
        // Runtime settings
        .route(
            "/settings",
            get(handlers::get_settings).put(handlers::update_settings),
        )
        .layer(middleware::from_fn(log_requests));

    Router::new()
        .nest("/api", api_routes)
        // Multi-size ICO favicon for the embedded pages and browsers
        .route("/favicon.ico", get(handlers::favicon_ico))
        // Standalone connection status page (single self-contained HTML file)
        .route("/status", get(handlers::get_status_page))
        // Standalone control page (M3U import / channel management)
        .route("/console", get(handlers::get_console_page))
        // WebSocket console/status push (canonical /ws; the splice front
        // raw-relays this exact path to the backend axum server)
        .route("/ws", get(ws_handler))
        // Embedded page assets (css/js referenced by /console and /status)
        .route("/assets/*path", get(handlers::get_asset))
        // Streaming endpoint (outside /api to be accessible by video players)
        .route("/stream/:id", get(handlers::stream_channel))
        .route("/play/*addr", get(handlers::play_entry))
        // Direct RTP proxy without database (fallback for absolute-form requests)
        .route("/rtp/*addr", get(handlers::rtp_proxy_fallback))
        // RTSP proxy
        .route("/rtsp/*addr", get(handlers::rtsp_proxy))
        // HTTP proxy
        .route("/http/*addr", get(handlers::http_proxy))
        // Locally hosted channel logos (EPG/logos local mode; 404 when dormant)
        .route("/logos/*name", get(handlers::logo_file))
        // DIYP-compatible export C (outside /api so players can use it directly)
        .route("/epg", get(epg_admin::epg_export_c))
        // XMLTV re-export B (gated by [epg].enabled; dirty-rebuild + 304)
        .route("/epg.xml", get(epg_xmltv_export::epg_xml))
        .route("/epg.xml.gz", get(epg_xmltv_export::epg_xml_gz))
        // Channel-list exports for IPTV clients (对外接口; toggleable, default on)
        .route("/iptv.m3u", get(playlist_export::export_m3u))
        .route("/iptv.m3u8", get(playlist_export::export_m3u))
        .route("/iptv.json", get(playlist_export::export_json))
        .route("/iptv.txt", get(playlist_export::export_txt))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, admin_token_gate))
        .fallback(fallback_handler)
}

/// Fallback handler for unknown routes
async fn fallback_handler() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "{\"error\":\"Not found\"}").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Method, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::Service;

    async fn test_state() -> (Arc<AppState>, std::path::PathBuf) {
        test_state_with(|s| s.server.admin_token_mode = "off".into()).await
    }

    async fn test_state_with(
        tweak: impl FnOnce(&mut omni_core_logic::settings::Settings),
    ) -> (Arc<AppState>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "omni-meta-route-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, sources) \
             VALUES ('meta-route-test', 'Old name', 67, '[]')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut settings = omni_core_logic::settings::Settings::default();
        tweak(&mut settings);
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(settings),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        (state, path)
    }

    async fn patch_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::PATCH)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let mut app = app.clone();
        let response = app.call(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The console and docs use PATCH /api/channels/:id/meta, while older
    /// callers use PATCH /api/channels/:id. Both must reach the same handler.
    #[tokio::test]
    async fn patch_channel_meta_accepts_both_spellings_and_unknown_routes_stay_404() {
        let (state, path) = test_state().await;
        let app = create_router(state.clone());

        let (status, body) = patch_json(
            &app,
            "/api/channels/67/meta",
            json!({ "name": "New name", "group": "New group" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["success"], true, "body: {body}");
        assert_eq!(body["data"]["updated"], true, "body: {body}");
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT name, group_name FROM logical_channels WHERE number = 67")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(row.0, "New name");
        assert_eq!(row.1.as_deref(), Some("New group"));

        let (status, body) =
            patch_json(&app, "/api/channels/67", json!({ "tvg_id": "new.epg" })).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["success"], true, "body: {body}");
        let tvg_id: Option<String> =
            sqlx::query_scalar("SELECT epg_channel_id FROM logical_channels WHERE number = 67")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(tvg_id.as_deref(), Some("new.epg"));

        let (status, body) = patch_json(
            &app,
            "/api/channels/67/metadata",
            json!({ "name": "Must not apply" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Not found");
        let name: String =
            sqlx::query_scalar("SELECT name FROM logical_channels WHERE number = 67")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(name, "New name");

        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn patch_channel_meta_splits_source_types_and_edits_quality_label() {
        let (state, path) = test_state().await;
        let app = create_router(state.clone());
        let mcast = "rtp://239.1.1.1:5140";
        let uni = "http://10.0.0.5:8080/live.smil";

        let (status, body) = patch_json(
            &app,
            "/api/channels/67/meta",
            json!({
                "sources": [
                    { "url": mcast, "source_type": "multicast" },
                    { "url": uni, "source_type": "unicast" }
                ],
                "labels": [{ "url": uni, "tag": "单播-HD" }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let stored: String =
            sqlx::query_scalar("SELECT sources FROM logical_channels WHERE number = 67")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let sources: Vec<Value> = serde_json::from_str(&stored).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0]["source_type"], json!("multicast"));
        assert_eq!(sources[1]["source_type"], json!("unicast"));
        assert_eq!(sources[1]["extra"]["tag"], json!("单播-HD"));
        assert_eq!(sources[1]["extra"]["quality"], json!("HD"));

        // Clearing the tail removes tag + quality so the source is a probe
        // candidate again; the explicit source type survives the rewrite.
        let (status, body) = patch_json(
            &app,
            "/api/channels/67/meta",
            json!({
                "sources": [
                    { "url": mcast, "source_type": "multicast" },
                    { "url": uni, "source_type": "unicast" }
                ],
                "labels": [{ "url": uni, "tag": "" }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let stored: String =
            sqlx::query_scalar("SELECT sources FROM logical_channels WHERE number = 67")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let sources: Vec<Value> = serde_json::from_str(&stored).unwrap();
        assert!(sources[1]["extra"].get("tag").is_none(), "{stored}");
        assert!(sources[1]["extra"].get("quality").is_none(), "{stored}");
        assert_eq!(sources[1]["source_type"], json!("unicast"));

        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    async fn get_status(app: &Router, uri: &str) -> StatusCode {
        let request = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let mut app = app.clone();
        app.call(request).await.unwrap().status()
    }

    /// Default export style is `legacy` (engine-proxied operator URLs, with
    /// HTTP and RTSP unicast kept on their own /http/ and /rtsp/ paths); the
    /// keyed `play` style is opt-in via `?style=play` or config
    /// `export_style="play"`. When config explicitly selects `play`, anonymous
    /// `?style=legacy` is refused while an admin token can still preview it.
    #[tokio::test]
    async fn default_export_is_legacy_and_play_is_opt_in() {
        let (state, path) = test_state().await;
        let app = create_router(state.clone());
        for uri in ["/iptv.m3u", "/iptv.json", "/iptv.txt"] {
            assert_eq!(get_status(&app, uri).await, StatusCode::OK, "{uri}");
            assert_eq!(
                get_status(&app, &format!("{uri}?style=legacy")).await,
                StatusCode::OK,
                "{uri}?style=legacy"
            );
            assert_eq!(
                get_status(&app, &format!("{uri}?style=play")).await,
                StatusCode::OK,
                "{uri}?style=play"
            );
        }
        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);

        // Explicit `play` config: default endpoint uses play, anonymous legacy
        // is refused.
        let (state, path) = test_state_with(|s| {
            s.server.admin_token_mode = "off".into();
            s.playback.export_style = "play".into();
        })
        .await;
        let app = create_router(state.clone());
        for uri in ["/iptv.m3u", "/iptv.json", "/iptv.txt"] {
            assert_eq!(get_status(&app, uri).await, StatusCode::OK, "{uri}");
            assert_eq!(
                get_status(&app, &format!("{uri}?style=play")).await,
                StatusCode::OK,
                "{uri}?style=play"
            );
            assert_eq!(
                get_status(&app, &format!("{uri}?style=legacy")).await,
                StatusCode::FORBIDDEN,
                "{uri}?style=legacy"
            );
        }
        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);

        // Play config + admin token: anonymous legacy is still 403, an
        // authenticated preview with the token is allowed.
        let (state, path) = test_state_with(|s| {
            s.server.admin_token_mode = "all".into();
            s.server.admin_token = Some("secret-token".into());
            s.playback.export_style = "play".into();
        })
        .await;
        let app = create_router(state.clone());
        for uri in ["/iptv.m3u", "/iptv.json", "/iptv.txt"] {
            assert_eq!(
                get_status(&app, &format!("{uri}?style=legacy")).await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                get_status(
                    &app,
                    &format!("{uri}?style=legacy&admin_token=secret-token")
                )
                .await,
                StatusCode::OK,
                "{uri} authenticated legacy"
            );
            assert_eq!(
                get_status(&app, &format!("{uri}?style=legacy&admin_token=wrong-token")).await,
                StatusCode::FORBIDDEN,
                "{uri} wrong token"
            );
        }
        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    /// Export quality-label rules are hot runtime settings: a PUT through
    /// /api/settings changes the next M3U export immediately (and disabling
    /// removes the `$…` suffix), while invalid templates are rejected.
    #[tokio::test]
    async fn export_label_rule_is_hot_and_renders_combination_template() {
        let (state, path) = test_state_with(|s| {
            s.server.admin_token_mode = "off".into();
            s.playback.export_style = "legacy".into();
        })
        .await;
        let app = create_router(state.clone());
        let (status, body) = patch_json(
            &app,
            "/api/channels/67/meta",
            json!({
                "sources": [
                    { "url": "rtp://239.1.1.1:5140", "source_type": "multicast" },
                    { "url": "http://10.0.0.5:8080/live.smil", "source_type": "unicast" }
                ],
                "labels": [
                    { "url": "rtp://239.1.1.1:5140", "tag": "组播-HD" },
                    { "url": "http://10.0.0.5:8080/live.smil", "tag": "单播-UHD" }
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        async fn put_settings(app: &Router, payload: Value) -> (StatusCode, Value) {
            let request = Request::builder()
                .method(Method::PUT)
                .uri("/api/settings")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            let mut app = app.clone();
            let response = app.call(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }
        let (status, body) = put_settings(
            &app,
            json!({
                "export_label_enabled": true,
                "export_label_template": "[{mode}·{qname}]"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body["data"]["export_label_template"],
            json!("[{mode}·{qname}]")
        );

        let request = Request::builder()
            .uri("/iptv.m3u")
            .body(Body::empty())
            .unwrap();
        let mut app_clone = app.clone();
        let resp = app_clone.call(request).await.unwrap();
        let text = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("$[组播·高清]"), "{text}");
        assert!(text.contains("$[单播·超高清]"), "{text}");

        // Invalid placeholder is rejected and does not disturb the live rule.
        let (status, _) = put_settings(
            &app,
            json!({"export_label_template": "{unknown}-{quality}"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Disabling the label rule drops the suffix on the next request.
        let (status, body) = put_settings(&app, json!({"export_label_enabled": false})).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let request = Request::builder()
            .uri("/iptv.m3u")
            .body(Body::empty())
            .unwrap();
        let mut app_clone = app.clone();
        let resp = app_clone.call(request).await.unwrap();
        let text = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!text.contains("$["), "{text}");

        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    /// `/iptv.m3u` / `/iptv.m3u8` use content negotiation: browsers get raw
    /// text/plain (so the M3U source is shown, like raw.githubusercontent.com)
    /// while media players get the playlist MIME type they recognise
    /// (PotPlayer rejects a playlist served as text/plain). `?raw=1` forces
    /// plain text for any caller.
    #[tokio::test]
    async fn m3u_export_negotiates_plain_text_for_browsers_and_playlist_for_players() {
        let (state, path) = test_state().await;
        let app = create_router(state.clone());
        let cases: [(&str, Option<&str>, Option<&str>, &str); 6] = [
            ("/iptv.m3u", Some("text/html,application/xhtml+xml"), None, "text/plain"),
            ("/iptv.m3u", None, None, "audio/x-mpegurl"),
            ("/iptv.m3u8", Some("*/*"), None, "audio/x-mpegurl"),
            ("/iptv.m3u?raw=1", Some("text/html"), None, "text/plain"),
            ("/iptv.m3u", Some("audio/x-mpegurl"), None, "audio/x-mpegurl"),
            ("/iptv.m3u", Some("text/html"), Some("PotPlayer/1.7"), "audio/x-mpegurl"),
        ];
        for (uri, accept, ua, expected_ct) in cases {
            let mut builder = Request::builder().uri(uri);
            if let Some(a) = accept {
                builder = builder.header(header::ACCEPT, a);
            }
            if let Some(u) = ua {
                builder = builder.header(header::USER_AGENT, u);
            }
            let request = builder.body(Body::empty()).unwrap();
            let mut app_clone = app.clone();
            let resp = app_clone.call(request).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(ct.starts_with(expected_ct), "{uri} accept={accept:?} content-type: {ct}");
            let body = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.starts_with("#EXTM3U"), "{uri} body: {}", &body[..body.len().min(40)]);
            assert!(!body.contains("<html"), "{uri} must not be wrapped in HTML");
        }
        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    /// Saving a runtime logo directory that does not exist (or is not a
    /// directory) must be rejected with 400: `epg_cfg` overrides
    /// `config.toml [epg.logo].dir`, so accepting it would break every
    /// `/logos/*` request with 404. An existing writable directory is accepted.
    #[tokio::test]
    async fn epg_logo_dir_is_validated_before_persisting_runtime_settings() {
        async fn put_settings(app: &Router, payload: Value) -> (StatusCode, Value) {
            let request = Request::builder()
                .method(Method::PUT)
                .uri("/api/settings")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            let mut app = app.clone();
            let response = app.call(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        let (state, path) = test_state().await;
        let app = create_router(state.clone());

        let missing = std::env::temp_dir().join(format!(
            "omni-no-such-logo-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (status, body) = put_settings(
            &app,
            json!({"epg": {"logo": {"dir": missing.to_string_lossy()}}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let err = body["error"].as_str().unwrap_or("");
        assert!(err.contains("台标目录"), "error should explain the logo dir: {err}");

        let good = std::env::temp_dir().join(format!(
            "omni-logo-dir-ok-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&good).unwrap();
        let (status, body) = put_settings(
            &app,
            json!({"epg": {"logo": {"dir": good.to_string_lossy()}}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body["data"]["epg"]["logo"]["dir"],
            json!(good.to_string_lossy())
        );

        let _ = std::fs::remove_dir_all(&good);
        drop(app);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

}

async fn logo_index_status(State(state): State<Arc<AppState>>) -> axum::Json<serde_json::Value> {
    let dir = crate::logo_index::data_dir(&state.epg_runtime_cfg().logo.dir);
    axum::Json(serde_json::json!({"success": true, "data": crate::logo_index::stats(&dir)}))
}
async fn logo_index_update(State(state): State<Arc<AppState>>) -> axum::Json<serde_json::Value> {
    let dir = crate::logo_index::data_dir(&state.epg_runtime_cfg().logo.dir);
    match crate::logo_index::upgrade(&dir).await {
        Ok(v) => axum::Json(serde_json::json!({"success": true, "data": v})),
        Err(e) => axum::Json(serde_json::json!({"success": false, "error": e})),
    }
}
