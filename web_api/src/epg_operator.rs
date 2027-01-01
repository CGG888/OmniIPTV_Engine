//! Operator EPG provider: pulls programme schedules from the official IPTV
//! portal (same EDS/OAuth session as source capture) and stores them under the
//! logical channel's canonical EPG key.
//!
//! Priority model: the automatically created operator provider defaults to
//! priority -100 (fetched before third-party XMLTV providers). `epg_store`'s
//! overlay lets operator rows win and clips lower-priority rows to uncovered
//! time gaps, so third-party feeds only fill missing EPG.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::{self, StreamExt};
use serde_json::{json, Value};

use omni_core_logic::epg_jobs::EpgRunResult;
use omni_core_logic::epg_store::{self, EpgProvider, EpgProviderInput};
use omni_core_logic::epg_xmltv::{self, ingest_programs, XmltvProgram};

use super::state::AppState;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn display_key(name: &str) -> String {
    let norm = super::iptv_interface::normalize_display_name(name);
    norm.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

struct StoreTarget {
    epg_key: String,
}

/// Build a portal name / ChannelID -> store target map from the logical channel
/// table. Matches on cleaned display name first, then on the conservative
/// canonical identity key (which also handles CCTV / 4K spelling variants).
fn build_targets(
    rows: &[(i64, String, Option<String>)],
) -> (HashMap<String, StoreTarget>, HashMap<String, StoreTarget>) {
    let mut by_name: HashMap<String, StoreTarget> = HashMap::new();
    let mut by_canon: HashMap<String, StoreTarget> = HashMap::new();
    for (number, name, epg_id) in rows {
        let Some(tvg) = epg_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let _ = number;
        let target = StoreTarget {
            epg_key: tvg.to_string(),
        };
        let dk = display_key(name);
        if !dk.is_empty() {
            by_name.entry(dk).or_insert_with(|| StoreTarget {
                epg_key: target.epg_key.clone(),
            });
        }
        let ck = super::handlers::canonical_channel_key(name).to_lowercase();
        if !ck.is_empty() {
            by_canon.entry(ck).or_insert_with(|| StoreTarget {
                epg_key: target.epg_key.clone(),
            });
        }
        by_canon
            .entry(tvg.to_lowercase())
            .or_insert_with(|| StoreTarget {
                epg_key: target.epg_key.clone(),
            });
    }
    (by_name, by_canon)
}

fn resolve_target(
    portal_name: &str,
    portal_id: &str,
    by_name: &HashMap<String, StoreTarget>,
    by_canon: &HashMap<String, StoreTarget>,
) -> Option<String> {
    // 1. Operator id first: portals that key channels by importId (Hunan) or
    //    ChannelID map straight onto the stored `epg_channel_id`, so duplicate
    //    display names can never resolve to the wrong stored channel.
    let id = portal_id.trim();
    if !id.is_empty() {
        if let Some(t) = by_canon.get(&id.to_lowercase()) {
            return Some(t.epg_key.clone());
        }
    }
    // 2. Display name, then canonical key.
    let dk = display_key(portal_name);
    if let Some(t) = by_name.get(&dk) {
        return Some(t.epg_key.clone());
    }
    let ck = super::handlers::canonical_channel_key(portal_name).to_lowercase();
    if let Some(t) = by_canon.get(&ck) {
        return Some(t.epg_key.clone());
    }
    // Some portal entries keep a trailing "频道" / test suffix; retry after
    // cleaning that form as well.
    let trimmed = portal_name
        .trim()
        .trim_end_matches("频道")
        .trim_end_matches("-测试")
        .trim();
    if trimmed != portal_name.trim() {
        let dk = display_key(trimmed);
        if let Some(t) = by_name.get(&dk) {
            return Some(t.epg_key.clone());
        }
    }
    None
}

/// Find or create the operator EPG provider linked to an official interface.
pub async fn ensure_provider_for_interface(
    state: &Arc<AppState>,
    interface_id: i64,
    interface_name: &str,
) -> Result<EpgProvider, String> {
    let url = format!("interface:{}", interface_id);
    let providers = epg_store::list(&state.db)
        .await
        .map_err(|e| format!("failed to list EPG providers: {}", e))?;
    if let Some(p) = providers
        .iter()
        .find(|p| p.kind == "operator" && p.url == url)
    {
        // The operator pass is the chain head, never a follower; normalize
        // rows created before the sync flag existed.
        if p.sync_after_source {
            let _ = sqlx::query("UPDATE epg_providers SET sync_after_source = 0 WHERE id = ?")
                .bind(p.id)
                .execute(&state.db)
                .await;
            return epg_store::get(&state.db, p.id)
                .await
                .map_err(|e| format!("failed to reload operator provider: {}", e))?
                .ok_or_else(|| "operator provider disappeared".to_string());
        }
        return Ok(p.clone());
    }
    let base = format!("运营商 EPG · {}", interface_name.trim());
    let mut name = base.clone();
    let mut n = 2;
    while providers.iter().any(|p| p.name == name) {
        name = format!("{} ({})", base, n);
        n += 1;
    }
    let input = EpgProviderInput {
        name,
        kind: "operator".to_string(),
        url,
        priority: -100,
        enabled: true,
        timezone: Some("+08:00".to_string()),
        // The operator pass is the trigger of the source-sync chain, so it is
        // not itself a "sync after source" follower; scheduling stays on the
        // global EPG fetch times.
        interval_min: None,
        sync_after_source: Some(false),
    };
    epg_store::insert(&state.db, &input).await
}

/// Ensure every enabled official EDS interface has its operator EPG provider.
pub async fn ensure_all_providers(state: &Arc<AppState>) {
    if !state.epg_enabled() {
        return;
    }
    let rows: Vec<(i64, String)> = match sqlx::query_as(
        "SELECT id, name FROM iptv_interfaces WHERE role = 'official' AND auth_mode = 'eds' AND enabled = 1",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("operator EPG ensure skipped: {}", e);
            return;
        }
    };
    for (id, name) in rows {
        if let Err(e) = ensure_provider_for_interface(state, id, &name).await {
            tracing::warn!(
                "ensure operator EPG provider for interface {} failed: {}",
                id,
                e
            );
        }
    }
}

/// Called after an official source capture is applied: ensure the linked
/// operator EPG provider exists and start the source-sync chain in the
/// background — operator EPG first, then every third-party provider that
/// opted into `sync_after_source` (off by default in the UI for feeds that
/// should only run on their own schedule). Returns a JSON status snippet for
/// the capture API response.
pub async fn sync_after_source_update(state: &Arc<AppState>, interface_id: i64) -> Value {
    if !state.epg_enabled() {
        return json!({"started": false, "reason": "epg disabled"});
    }
    let name: Option<String> =
        match sqlx::query_scalar("SELECT name FROM iptv_interfaces WHERE id = ?")
            .bind(interface_id)
            .fetch_optional(&state.db)
            .await
        {
            Ok(v) => v,
            Err(e) => return json!({"started": false, "error": e.to_string()}),
        };
    let Some(name) = name else {
        return json!({"started": false, "error": "interface not found"});
    };
    let operator = match ensure_provider_for_interface(state, interface_id, &name).await {
        Ok(p) => p,
        Err(e) => return json!({"started": false, "error": e}),
    };
    // Chain order: operator pass first, then third-party followers in priority
    // order. Followers must be enabled, non-operator and opted in.
    let followers: Vec<(i64, String)> = match epg_store::list(&state.db).await {
        Ok(list) => list
            .into_iter()
            .filter(|p| p.enabled && p.kind != "operator" && p.sync_after_source)
            .map(|p| (p.id, p.name))
            .collect(),
        Err(e) => {
            tracing::warn!("source-sync chain follower query failed: {}", e);
            Vec::new()
        }
    };
    let mut chain: Vec<i64> = Vec::with_capacity(followers.len() + 1);
    chain.push(operator.id);
    chain.extend(followers.iter().map(|(id, _)| *id));

    let started = super::epg_scheduler::request_chain(state.clone(), chain.clone()).await;
    match started {
        Ok(()) => json!({
            "started": true,
            "provider_id": operator.id,
            "provider_name": operator.name,
            "chain": chain,
            "followers": followers
                .iter()
                .map(|(id, n)| json!({"id": id, "name": n}))
                .collect::<Vec<Value>>(),
        }),
        Err(e) if e.contains("already running") => {
            // A round is in flight (e.g. scheduled third-party pull). Queue the
            // chain so the source/EPG sync still happens after the current job
            // finishes, without blocking the capture API.
            let st = state.clone();
            let queued_chain = chain.clone();
            let op_id = operator.id;
            let op_name = operator.name.clone();
            tokio::spawn(async move {
                for _ in 0..120 {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    if !st.epg_enabled() {
                        break;
                    }
                    if super::epg_scheduler::request_chain(st.clone(), queued_chain.clone())
                        .await
                        .is_ok()
                    {
                        break;
                    }
                }
            });
            json!({
                "started": true,
                "queued": true,
                "provider_id": op_id,
                "provider_name": op_name,
                "chain": chain,
                "followers": followers
                    .iter()
                    .map(|(id, n)| json!({"id": id, "name": n}))
                    .collect::<Vec<Value>>(),
                "reason": "EPG job already running; queued after it finishes",
            })
        }
        Err(e) => json!({
            "started": false,
            "provider_id": operator.id,
            "error": e,
        }),
    }
}

/// Fetch one operator EPG provider inside the EPG scheduler round.
pub async fn fetch_provider(state: &Arc<AppState>, p: &EpgProvider) -> EpgRunResult {
    match fetch_inner(state, p).await {
        Ok((read, kept, changed)) => EpgRunResult {
            provider_id: p.id,
            provider_name: p.name.clone(),
            kind: p.kind.clone(),
            ok: true,
            read,
            kept,
            changed,
            error: None,
            not_modified: false,
            at_ms: now_ms(),
        },
        Err(e) => EpgRunResult {
            provider_id: p.id,
            provider_name: p.name.clone(),
            kind: p.kind.clone(),
            ok: false,
            read: 0,
            kept: 0,
            changed: 0,
            error: Some(e),
            not_modified: false,
            at_ms: now_ms(),
        },
    }
}

async fn fetch_inner(
    state: &Arc<AppState>,
    p: &EpgProvider,
) -> Result<(usize, usize, usize), String> {
    let interface_id = p
        .url
        .trim()
        .strip_prefix("interface:")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| format!("operator provider url is not interface:<id>: {}", p.url))?;
    let portal = super::iptv_interface::operator_auth_config(&state.db, interface_id).await?;
    if portal.auth_kind == super::portal_profiles::AUTH_KIND_JSON_INVENTORY {
        return fetch_hunan(state, p, &portal).await;
    }
    if portal.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_IPTVEPG_DES {
        return fetch_hainan(state, p, &portal).await;
    }
    if portal.auth_kind == super::portal_profiles::AUTH_KIND_ZTE_SH_SMG {
        return fetch_shanghai(state, p, &portal).await;
    }
    if portal.auth_kind == super::portal_profiles::AUTH_KIND_EPG_ONLY {
        return fetch_epg_only(state, p, &portal).await;
    }
    if matches!(
        portal.auth_kind.as_str(),
        super::portal_profiles::AUTH_KIND_HWCTC_3DES
            | super::portal_profiles::AUTH_KIND_NOAUTH_JSON
            | super::portal_profiles::AUTH_KIND_PORTAL_LOGIN
            | super::portal_profiles::AUTH_KIND_DECLARATIVE_FLOW
    ) {
        return Err(format!(
            "认证类型 `{}` 的运营商 EPG 适配待接入，请改用第三方 XMLTV/DIYP provider",
            portal.auth_kind
        ));
    }
    let interface_name = portal.name.as_str();
    let session = super::auth::open_operator_session(&portal.auth).await?;

    // Channel inventory page: ChannelID + ChannelName is the bridge between the
    // operator playbill API and our logical channels.
    let page_url = format!("{}/EPG/jsp/getchannellistHWCTC.jsp", session.base_url);
    let resp = session.post(&page_url).await?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("读取运营商频道页失败：{}", e))?;
    if !status.is_success() || body.is_empty() {
        return Err(format!(
            "运营商频道页失败（HTTP {}，{} 字节）",
            status.as_u16(),
            body.len()
        ));
    }
    let (text, _) =
        super::iptv_interface::decode_body_public(&body, content_type.as_deref(), &portal.encoding);
    let portal_channels = super::iptv_interface::parse_portal_channels_public(&text);
    if portal_channels.is_empty() {
        return Err(format!(
            "运营商频道页解析为空（interface {} / {}）",
            interface_id, interface_name
        ));
    }

    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("failed to load channels: {}", e))?;
    let (by_name, by_canon) = build_targets(&rows);

    // (ChannelID, canonical EPG key)
    let mut tasks: Vec<(String, String)> = Vec::new();
    for attrs in &portal_channels {
        let Some(cid) = attrs
            .get("ChannelID")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        else {
            continue;
        };
        let pname = attrs.get("ChannelName").map(|s| s.as_str()).unwrap_or("");
        if pname.trim().is_empty() {
            continue;
        }
        // Guangdong keys channels by name; its ChannelID is not the stored
        // `epg_channel_id`, so no id lookup is attempted here.
        if let Some(key) = resolve_target(pname, "", &by_name, &by_canon) {
            if !tasks.iter().any(|(id, k)| id == cid && k == &key) {
                tasks.push((cid.to_string(), key));
            }
        }
    }
    if tasks.is_empty() {
        return Err("运营商频道未匹配到本机频道（无法写入 EPG）".to_string());
    }

    let cfg_rt = state.epg_runtime_cfg();
    let now = now_ms();
    let past = cfg_rt.past_days.max(7) as i64;
    let future = cfg_rt.prefetch_days.max(3) as i64;
    let begin = now - (past + 1) * 86_400_000;
    let end = now + (future + 1) * 86_400_000;

    let base = session.base_url.clone();
    let fetched = stream::iter(tasks.into_iter().map(|(cid, key)| {
        let session = &session;
        let base = base.clone();
        async move {
            let url = format!(
                "{}/EPG/jsp/iptvsnmv3/en/play/ajax/_ajax_getPlaybillList.jsp?channelId={}&begin={}&end={}",
                base, cid, begin, end
            );
            let resp = match session.get(&url).await {
                Ok(r) => r,
                Err(e) => return (cid, key, Err(e)),
            };
            if !resp.status().is_success() {
                return (
                    cid,
                    key,
                    Err(format!("HTTP {}", resp.status().as_u16())),
                );
            }
            let text = match resp.text().await {
                Ok(t) => t,
                Err(e) => return (cid, key, Err(format!("读取失败：{}", e))),
            };
            let doc: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => return (cid, key, Err(format!("JSON 解析失败：{}", e))),
            };
            let mut progs: Vec<XmltvProgram> = Vec::new();
            if let Some(arr) = doc.get("playbillLites").and_then(|v| v.as_array()) {
                for item in arr {
                    let title = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let st = item.get("startTime").and_then(|v| v.as_i64()).unwrap_or(0);
                    let en = item.get("endTime").and_then(|v| v.as_i64()).unwrap_or(0);
                    if title.is_empty() || st <= 0 || en <= st {
                        continue;
                    }
                    progs.push(XmltvProgram {
                        channel: key.clone(),
                        title,
                        description: None,
                        start_epoch: st / 1000,
                        end_epoch: en / 1000,
                    });
                }
            }
            (cid, key, Ok(progs))
        }
    }))
    .buffer_unordered(4)
    .collect::<Vec<_>>()
    .await;

    let mut read = 0usize;
    let mut programs: Vec<XmltvProgram> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (_cid, _key, res) in fetched {
        match res {
            Ok(mut progs) => {
                read += progs.len();
                programs.append(&mut progs);
            }
            Err(e) => errors.push(e),
        }
    }
    if programs.is_empty() {
        let hint = errors.first().cloned().unwrap_or_default();
        return Err(format!(
            "运营商 EPG 未返回节目（错误 {} 个：{}）",
            errors.len(),
            hint
        ));
    }
    if !errors.is_empty() {
        tracing::warn!(
            "operator EPG provider #{}: {} channel request(s) failed (first: {})",
            p.id,
            errors.len(),
            errors[0]
        );
    }
    let stats = ingest_programs(&state.db, &p.name, &programs, 8 * 3600).await?;
    Ok((read, stats.kept, stats.changed))
}

/// EPG-only operator source: pull a configured XMLTV feed and ingest programmes
/// for the engine's own channels (no channel capture / no portal login).
async fn fetch_epg_only(
    state: &Arc<AppState>,
    p: &EpgProvider,
    portal: &super::iptv_interface::OperatorPortalConfig,
) -> Result<(usize, usize, usize), String> {
    let url = portal
        .profile_config
        .get("epg_xmltv_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if url.is_empty() {
        return Err("EPG-only 档案未配置 epg_xmltv_url".into());
    }
    let policy = crate::fetch_http::FetchPolicy {
        timeout: std::time::Duration::from_secs(portal.auth.timeout_secs.clamp(1, 300)),
        connect_timeout: None,
        retries: 0,
        retry_backoff: std::time::Duration::from_millis(500),
        proxy: crate::fetch_http::ProxyMode::Direct,
        fallback_direct: false,
        tls: Default::default(),
        bind_interface: Some(portal.auth.bind_interface.clone()).filter(|s| !s.is_empty()),
        dns_server: Some(portal.auth.dns_server.clone()).filter(|s| !s.is_empty()),
        redirect: Some(crate::fetch_http::RedirectMode::None),
        user_agent: None,
        headers: reqwest::header::HeaderMap::new(),
    };
    let client = crate::fetch_http::build_client(&policy)?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("EPG-only 拉取 {} 失败：{}", url, crate::auth::describe_http_error(&e)))?;
    let status = resp.status();
    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("读取 {} 响应失败：{}", url, e))?;
    if !status.is_success() {
        return Err(format!("EPG-only 源返回 HTTP {}", status.as_u16()));
    }
    let own_rows = epg_store::own_channels(&state.db).await?;
    let db_keys = epg_store::own_epg_keys(&state.db, &p.name).await?;
    let feed = epg_xmltv::parse_xmltv_full(&body)?;
    let total = feed.programmes.len();
    let (_matches, hits) = epg_xmltv::associate_channels(&own_rows, &feed.channels);
    let mut keys = db_keys;
    keys.extend(hits.iter().cloned());
    let filtered: Vec<XmltvProgram> = feed
        .programmes
        .into_iter()
        .filter(|x| keys.contains(&x.channel))
        .collect();
    if filtered.is_empty() {
        return Err("EPG-only 源未匹配到本机任何频道（请检查 XMLTV channel id 与 tvg-id）".into());
    }
    let stats = ingest_programs(&state.db, &p.name, &filtered, 8 * 3600).await?;
    Ok((total, stats.kept, stats.changed))
}

fn hainan_input(portal: &super::iptv_interface::OperatorPortalConfig) -> super::hainan_portal::HainanInput {
    super::hainan_portal::HainanInput {
        account: portal.auth.account.clone(),
        password: portal.auth.password.clone(),
        stb_mac: portal.auth.stb_mac.clone(),
        stb_authenticator: portal.stb_authenticator.clone(),
        stb_type: portal.stb_type.clone(),
        bind_interface: portal.auth.bind_interface.clone(),
        dns_server: portal.auth.dns_server.clone(),
        headers: portal.auth.headers.clone(),
        timeout_secs: portal.auth.timeout_secs,
        config: super::hainan_portal::HainanPortalConfig::from_value(&portal.profile_config),
    }
}

fn shanghai_input(portal: &super::iptv_interface::OperatorPortalConfig) -> super::shanghai_portal::ShanghaiInput {
    super::shanghai_portal::ShanghaiInput {
        account: portal.auth.account.clone(),
        stb_mac: portal.auth.stb_mac.clone(),
        stb_sn: portal.stb_sn.clone(),
        stb_ip: portal.stb_ip.clone(),
        stb_type: portal.stb_type.clone(),
        bind_interface: portal.auth.bind_interface.clone(),
        dns_server: portal.auth.dns_server.clone(),
        headers: portal.auth.headers.clone(),
        timeout_secs: portal.auth.timeout_secs,
        config: super::shanghai_portal::ShanghaiPortalConfig::from_value(&portal.profile_config),
    }
}

/// Hainan Telecom ZTE iptvepg operator EPG (`prevueList.jsp`).
async fn fetch_hainan(
    state: &Arc<AppState>,
    p: &EpgProvider,
    portal: &super::iptv_interface::OperatorPortalConfig,
) -> Result<(usize, usize, usize), String> {
    let input = hainan_input(portal);
    let mut session = super::hainan_portal::HainanSession::open(&input).await?;
    let channels = session.fetch_channels(&input).await?;
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("failed to load channels: {}", e))?;
    let (by_name, by_canon) = build_targets(&rows);
    let mut tasks: Vec<(String, String)> = Vec::new();
    for ch in &channels {
        let cid = ch.get("ChannelID").cloned().unwrap_or_default();
        let name = ch.get("ChannelName").cloned().unwrap_or_default();
        if cid.is_empty() || name.trim().is_empty() {
            continue;
        }
        if let Some(key) = resolve_target(&name, &cid, &by_name, &by_canon) {
            if !tasks.iter().any(|(id, k)| id == &cid && k == &key) {
                tasks.push((cid, key));
            }
        }
    }
    if tasks.is_empty() {
        return Err("运营商频道未匹配到本机频道（无法写入 EPG）".to_string());
    }
    let cfg_rt = state.epg_runtime_cfg();
    let past = cfg_rt.past_days.clamp(1, 7) as u32;
    let future = cfg_rt.prefetch_days.clamp(0, 3) as u32;
    let programs = session.fetch_programs(&input, &tasks, past, future).await?;
    let xml: Vec<XmltvProgram> = programs
        .into_iter()
        .map(|(key, title, start, end)| XmltvProgram {
            channel: key,
            title,
            description: None,
            start_epoch: start,
            end_epoch: end,
        })
        .collect();
    let read = xml.len();
    let stats = ingest_programs(&state.db, &p.name, &xml, 8 * 3600).await?;
    Ok((read, stats.kept, stats.changed))
}

/// Shanghai Telecom SMG operator EPG (`epg7getChannelByAjax.jsp getChannelProg`).
async fn fetch_shanghai(
    state: &Arc<AppState>,
    p: &EpgProvider,
    portal: &super::iptv_interface::OperatorPortalConfig,
) -> Result<(usize, usize, usize), String> {
    let input = shanghai_input(portal);
    let mut session = super::shanghai_portal::ShanghaiSession::open(&input).await?;
    let groups = session.fetch_programs(&input).await?;
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("failed to load channels: {}", e))?;
    let (by_name, by_canon) = build_targets(&rows);
    let mut programs: Vec<XmltvProgram> = Vec::new();
    for (name, progs) in groups {
        let Some(key) = resolve_target(&name, "", &by_name, &by_canon) else {
            continue;
        };
        for (title, start, end) in progs {
            programs.push(XmltvProgram {
                channel: key.clone(),
                title,
                description: None,
                start_epoch: start,
                end_epoch: end,
            });
        }
    }
    if programs.is_empty() {
        return Err("运营商频道未匹配到本机频道（无法写入 EPG）".to_string());
    }
    let read = programs.len();
    let stats = ingest_programs(&state.db, &p.name, &programs, 8 * 3600).await?;
    Ok((read, stats.kept, stats.changed))
}

/// Hunan Telecom (ZTE/Mango) operator EPG: the channel inventory JSON gives
/// `channelId` + `channelName`; `GetPlaybillsByChannelId` serves today plus up
/// to 14 past days. Mapping uses the same name/canonical resolver as Guangdong
/// so rows land under each logical channel's canonical EPG key.
async fn fetch_hunan(
    state: &Arc<AppState>,
    p: &EpgProvider,
    portal: &super::iptv_interface::OperatorPortalConfig,
) -> Result<(usize, usize, usize), String> {
    let portal_cfg = super::hunan_portal::HunanPortalConfig::from_value(&portal.profile_config);
    let page = super::hunan_portal::fetch_channels_with(&portal.auth, &portal_cfg).await?;
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("failed to load channels: {}", e))?;
    let (by_name, by_canon) = build_targets(&rows);
    let mut tasks: Vec<(String, String)> = Vec::new();
    for ch in &page.channels {
        let cid = ch.channel_id.trim();
        let pname = ch.channel_name.trim();
        if cid.is_empty() || pname.is_empty() {
            continue;
        }
        if let Some(key) = resolve_target(pname, ch.import_id.trim(), &by_name, &by_canon) {
            if !tasks.iter().any(|(id, k)| id == cid && k == &key) {
                tasks.push((cid.to_string(), key));
            }
        }
    }
    if tasks.is_empty() {
        return Err("运营商频道未匹配到本机频道（无法写入 EPG）".to_string());
    }
    // The Hunan API accepts beforeDay up to 14 (20+ returns an error page);
    // the EPG runtime past window is 7 by default, so clamp into that range.
    const HN_AFTER_DAY: u32 = 7;
    let max_day = portal_cfg.playbill_max_day.max(7);
    let max_span = portal_cfg.playbill_max_span.max(max_day.saturating_add(HN_AFTER_DAY));
    let before_day = state
        .epg_runtime_cfg()
        .past_days
        .clamp(7, max_day)
        .min(max_span.saturating_sub(HN_AFTER_DAY));
    let (programs, read, errors) = super::hunan_portal::fetch_playbills_with(
        &portal.auth,
        &tasks,
        before_day,
        HN_AFTER_DAY,
        &portal_cfg,
    )
    .await;
    if programs.is_empty() {
        let hint = errors.first().cloned().unwrap_or_default();
        return Err(format!(
            "运营商 EPG 未返回节目（错误 {} 个：{}）",
            errors.len(),
            hint
        ));
    }
    if !errors.is_empty() {
        tracing::warn!(
            "operator EPG provider #{}: {} channel request(s) failed (first: {})",
            p.id,
            errors.len(),
            errors[0]
        );
    }
    let stats = ingest_programs(&state.db, &p.name, &programs, 8 * 3600).await?;
    Ok((read, stats.kept, stats.changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_names_resolve_to_logical_keys() {
        let rows = vec![
            (1, "CCTV-1综合".to_string(), Some("CCTV1".to_string())),
            (2, "CCTV-5+体育".to_string(), Some("CCTV5+".to_string())),
            (15, "广东4K".to_string(), Some("广东4k".to_string())),
            (18, "广东卫视4K".to_string(), Some("广东卫视4k".to_string())),
            (
                155,
                "深圳卫视4K".to_string(),
                Some("深圳卫视4k".to_string()),
            ),
        ];
        let (by_name, by_canon) = build_targets(&rows);
        assert_eq!(
            resolve_target("CCTV -1综合高清", "", &by_name, &by_canon).as_deref(),
            Some("CCTV1")
        );
        assert_eq!(
            resolve_target("CCTV-5＋体育高清-测试", "", &by_name, &by_canon).as_deref(),
            Some("CCTV5+")
        );
        assert_eq!(
            resolve_target("广东4K超高清 窄色域 30", "", &by_name, &by_canon).as_deref(),
            Some("广东4k")
        );
        assert_eq!(
            resolve_target("深圳卫视4k超高清", "", &by_name, &by_canon).as_deref(),
            Some("深圳卫视4k")
        );
    }

    #[test]
    fn hunan_channel_names_resolve_to_logical_keys() {
        let rows = vec![
            (1, "CCTV1".to_string(), Some("CCTV1".to_string())),
            (
                153,
                "常德新闻综合".to_string(),
                Some("常德新闻综合".to_string()),
            ),
            (2, "湖南卫视".to_string(), Some("湖南卫视".to_string())),
        ];
        let (by_name, by_canon) = build_targets(&rows);
        assert_eq!(
            resolve_target("CCTV1高清", "", &by_name, &by_canon).as_deref(),
            Some("CCTV1")
        );
        assert_eq!(
            resolve_target("常德新闻综合高清", "", &by_name, &by_canon).as_deref(),
            Some("常德新闻综合")
        );
        assert_eq!(
            resolve_target("湖南卫视高清", "", &by_name, &by_canon).as_deref(),
            Some("湖南卫视")
        );
    }

    #[test]
    fn operator_id_wins_over_duplicate_display_names() {
        // Two stored channels share one display name; the portal id decides.
        let rows = vec![
            (1, "湖南经视".to_string(), Some("201500000234".to_string())),
            (2, "湖南经视".to_string(), Some("201500000068".to_string())),
        ];
        let (by_name, by_canon) = build_targets(&rows);
        // Without an id the first stored row wins (unchanged behaviour).
        assert_eq!(
            resolve_target("湖南经视", "", &by_name, &by_canon).as_deref(),
            Some("201500000234")
        );
        // With the portal importId the exact stored channel wins.
        assert_eq!(
            resolve_target("湖南经视", "201500000068", &by_name, &by_canon).as_deref(),
            Some("201500000068")
        );
        // An unknown id falls back to the name match.
        assert_eq!(
            resolve_target("湖南经视", "999999999999", &by_name, &by_canon).as_deref(),
            Some("201500000234")
        );
    }
}
