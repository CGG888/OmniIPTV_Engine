//! Hunan Telecom (Changde) ZTE / Mango IPTV portal adapter.
//!
//! Hunan Telecom's IPTV line is a ZTE/Mango platform reachable only over the
//! IPTV PVC (`pppoe-IPTV`). Unlike Guangdong's Huawei CTC EDS/OAuth portal it
//! needs no account handshake: the channel inventory, playbills and channel
//! logos are plain HTTP JSON/image endpoints on the private network.
//!
//! Region profile `hn` therefore differs from the default Guangdong (`gd`)
//! profile only in how the official resources are fetched:
//! - channels: `GetChannelsList` merged across the Changde city/county
//!   `areaCode` variants (the province list has no county stations; each
//!   `areaCode` adds its own local channels, and all area responses carry the
//!   FCC query that the bare baseline list omits);
//! - EPG: `GetPlaybillsByChannelId` (today + up to 14 past days);
//! - logos: the per-channel `logoImg` URL returned by the channel list.
//!
//! All endpoints are province-level IP nodes; `bind_interface` must point at
//! the IPTV PVC when the host has a separate routing table for it.

use std::collections::{HashMap, HashSet};

use futures::stream::{self, StreamExt};
use omni_core_logic::epg_xmltv::XmltvProgram;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Default official portal profile (Guangdong Telecom Huawei CTC EDS/OAuth).
pub const PORTAL_REGION_GD: &str = "gd";
/// Hunan Telecom Changde ZTE/Mango profile.
pub const PORTAL_REGION_HN: &str = "hn";

/// Hunan IPTV EPG node (channel inventory + playbill API).
pub const HN_EPG_BASE: &str = "http://10.255.9.200";
const HN_CHANNELS_PATH: &str = "/IPTV_EPG/Channel/GetChannelsList";
const HN_PLAYBILL_PATH: &str = "/IPTV_EPG/Channel/GetPlaybillsByChannelId";

/// Playbill window limits enforced by the portal: `beforeDay` and `afterDay`
/// are each capped at 14 and their sum at 15. Larger combinations answer with a
/// 145-byte error page instead of JSON (probed on the Changde line).
pub const HN_PLAYBILL_MAX_DAY: u32 = 14;
pub const HN_PLAYBILL_MAX_SPAN: u32 = 15;
/// Client version string the Changde ZTE/Mango portal accepts for the channel
/// inventory (a bare request without it returns a 130-byte error page).
pub const HN_VERSION: &str = "YYS.5.4.1.266.6.HNDXIPTV.0.0_Release_ZTE_4K";
/// Public entry URL recorded on capture results (no query string).
pub const HN_CHANNELS_URL: &str = "http://10.255.9.200/IPTV_EPG/Channel/GetChannelsList";

/// Changde city + districts/counties. Each `areaCode` returns the province
/// list plus the local stations registered for that area; merging by
/// `channelId` yields the full Changde lineup (210 channels at test time).
pub const HN_CHANGDE_AREA_CODES: [&str; 10] = [
    "430700000000", // 常德市
    "430702000000", // 武陵区
    "430703000000", // 鼎城区
    "430721000000", // 安乡县
    "430722000000", // 汉寿县
    "430723000000", // 澧县
    "430724000000", // 临澧县
    "430725000000", // 桃源县
    "430726000000", // 石门县
    "430781000000", // 津市市
];

/// Live unicast query: the Changde line rejects `zte_offset=0` with HTTP 400,
/// and `ispcode=2` selects the live (non-replay) endpoint.
pub const HN_UNICAST_LIVE_QUERY: &str = "zte_offset=30&ispcode=2";

/// ZTE catch-up query: compact UTC ISO timestamps in `starttime`/`endtime`
/// (the `|UTC` modifiers tell the engine the values are already UTC, so the
/// default timezone stays empty/pass-through).
pub const HN_CATCHUP_QUERY: &str =
    "starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}";

/// Endpoint/parameter set for the generic JSON inventory adapter
/// (`auth_kind = json_inventory_v1`). Built-in defaults mirror the Changde
/// portal; a `portal_profiles.config` row overrides any subset of fields.
#[derive(Debug, Clone)]
pub struct HunanPortalConfig {
    pub base_url: String,
    pub channels_path: String,
    pub playbill_path: String,
    pub version: String,
    pub area_codes: Vec<String>,
    pub live_query: String,
    pub catchup_query: String,
    pub playbill_max_day: u32,
    pub playbill_max_span: u32,
}

impl Default for HunanPortalConfig {
    fn default() -> Self {
        Self {
            base_url: HN_EPG_BASE.to_string(),
            channels_path: HN_CHANNELS_PATH.to_string(),
            playbill_path: HN_PLAYBILL_PATH.to_string(),
            version: HN_VERSION.to_string(),
            area_codes: HN_CHANGDE_AREA_CODES.iter().map(|s| s.to_string()).collect(),
            live_query: HN_UNICAST_LIVE_QUERY.to_string(),
            catchup_query: HN_CATCHUP_QUERY.to_string(),
            playbill_max_day: HN_PLAYBILL_MAX_DAY,
            playbill_max_span: HN_PLAYBILL_MAX_SPAN,
        }
    }
}

impl HunanPortalConfig {
    pub fn from_value(v: &Value) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = v.as_object() else { return cfg };
        let str_of = |key: &str| obj.get(key).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty());
        if let Some(s) = str_of("base_url") {
            cfg.base_url = s.trim_end_matches('/').to_string();
        }
        if let Some(s) = str_of("channels_path") {
            cfg.channels_path = s.to_string();
        }
        if let Some(s) = str_of("playbill_path") {
            cfg.playbill_path = s.to_string();
        }
        if let Some(s) = str_of("version") {
            cfg.version = s.to_string();
        }
        if let Some(s) = str_of("live_query") {
            cfg.live_query = s.to_string();
        }
        if let Some(s) = str_of("catchup_query") {
            cfg.catchup_query = s.to_string();
        }
        if let Some(arr) = obj.get("area_codes").and_then(|x| x.as_array()) {
            let codes: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if !codes.is_empty() {
                cfg.area_codes = codes;
            }
        }
        if let Some(n) = obj.get("playbill_max_day").and_then(|x| x.as_u64()) {
            cfg.playbill_max_day = n.clamp(1, 60) as u32;
        }
        if let Some(n) = obj.get("playbill_max_span").and_then(|x| x.as_u64()) {
            cfg.playbill_max_span = n.clamp(1, 90) as u32;
        }
        cfg
    }

    pub fn channels_url(&self) -> String {
        format!("{}{}", self.base_url, self.channels_path)
    }
}

fn de_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::String(s)) => s,
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    })
}

fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

/// One channel entry of the Hunan ZTE/Mango inventory JSON.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HunanChannel {
    #[serde(deserialize_with = "de_string")]
    pub channel_id: String,
    #[serde(deserialize_with = "de_string")]
    pub channel_name: String,
    #[serde(deserialize_with = "de_string")]
    pub channel_number: String,
    #[serde(deserialize_with = "de_string")]
    pub import_id: String,
    #[serde(deserialize_with = "de_string")]
    pub play_url: String,
    #[serde(deserialize_with = "de_string")]
    pub backup_play_url: String,
    #[serde(deserialize_with = "de_string")]
    pub logo_img: String,
    #[serde(deserialize_with = "de_string")]
    pub is_have_record: String,
    #[serde(deserialize_with = "de_string")]
    pub max_shift_time: String,
    #[serde(deserialize_with = "de_string")]
    pub category_id: String,
    #[serde(deserialize_with = "de_string")]
    pub area_code: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ChannelListResponse {
    #[serde(rename = "channelList")]
    channel_list: Vec<HunanChannel>,
    result: Option<Value>,
}

/// Parsed Hunan inventory with diagnostics for the capture/auth-test UI.
pub struct HunanChannelPage {
    pub channels: Vec<HunanChannel>,
    pub notes: Vec<String>,
    pub bytes: usize,
}

/// Probe result for `POST /api/iptv/interfaces/auth-test` on the Hunan profile.
pub struct HunanProbe {
    pub channels: usize,
    pub sample: Vec<(String, String, usize)>,
    pub epg_items: usize,
    pub epg_days: usize,
    pub logo_ok: bool,
    pub logo_bytes: usize,
    pub bytes: usize,
    pub notes: Vec<String>,
}

fn describe_req_err(url: &str, e: &reqwest::Error) -> String {
    format!("请求 {} 失败：{}", url, super::auth::describe_http_error(e))
}

fn channel_list_url(portal: &HunanPortalConfig, area_code: &str) -> String {
    format!(
        "{}{}?platform=IPTV%2B&includePlaybill=0&operator=1&videoType=1&version={}&includeSubData=0&sortType=weight&rootCategoryId=&areaCode={area_code}",
        portal.base_url, portal.channels_path, portal.version
    )
}

/// Parse one `GetChannelsList` JSON body.
pub(crate) fn parse_channel_list(body: &str) -> Result<Vec<HunanChannel>, String> {
    let parsed: ChannelListResponse =
        serde_json::from_str(body).map_err(|e| format!("湖南频道清单 JSON 解析失败：{}", e))?;
    if let Some(result) = &parsed.result {
        let state = result
            .get("state")
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "0".to_string());
        if state != "0" {
            let reason = result.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            return Err(format!(
                "湖南频道清单返回 state={} reason={}",
                state, reason
            ));
        }
    }
    Ok(parsed.channel_list)
}

/// Merge one duplicate `channelId` entry. Area responses repeat the province
/// list; keep the entry that carries the FCC query and fill any blank fields
/// from the duplicate so no metadata (logo/record flag/category) is lost.
fn merge_channel(dst: &mut HunanChannel, src: HunanChannel) {
    let src_has_fcc = has_fcc(&src.play_url);
    let dst_has_fcc = has_fcc(&dst.play_url);
    if dst.play_url.trim().is_empty() || (src_has_fcc && !dst_has_fcc) {
        dst.play_url = src.play_url;
    }
    if dst.backup_play_url.trim().is_empty() {
        dst.backup_play_url = src.backup_play_url;
    }
    if dst.logo_img.trim().is_empty() {
        dst.logo_img = src.logo_img;
    }
    if dst.is_have_record.trim().is_empty() {
        dst.is_have_record = src.is_have_record;
    }
    if dst.category_id.trim().is_empty() {
        dst.category_id = src.category_id;
    }
    if dst.channel_name.trim().is_empty() {
        dst.channel_name = src.channel_name;
    }
    if dst.channel_number.trim().is_empty() {
        dst.channel_number = src.channel_number;
    }
    if dst.import_id.trim().is_empty() {
        dst.import_id = src.import_id;
    }
    if dst.max_shift_time.trim().is_empty() {
        dst.max_shift_time = src.max_shift_time;
    }
    if dst.area_code.trim().is_empty() {
        dst.area_code = src.area_code;
    }
}

fn has_fcc(play_url: &str) -> bool {
    play_url.contains("ChannelFCCIP=") && play_url.contains("ChannelFCCPort=")
}

/// Fetch the merged Changde channel inventory across all Changde `areaCode`
/// variants. Individual area failures are recorded in `notes`; the merge still
/// succeeds as long as at least one area answered.
pub async fn fetch_channels(cfg: &super::auth::EdsAuthConfig) -> Result<HunanChannelPage, String> {
    fetch_channels_with(cfg, &HunanPortalConfig::default()).await
}

pub async fn fetch_channels_with(
    cfg: &super::auth::EdsAuthConfig,
    portal: &HunanPortalConfig,
) -> Result<HunanChannelPage, String> {
    let client = super::auth::build_client(cfg)?;
    let mut merged: Vec<HunanChannel> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut bytes = 0usize;
    let mut ok_areas = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for area in &portal.area_codes {
        let url = channel_list_url(portal, area);
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| describe_req_err(&url, &e))?;
        let status = resp.status();
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("读取 {} 响应失败：{}", url, e))?;
        bytes += body.len();
        if !status.is_success() {
            errors.push(format!("areaCode {} HTTP {}", area, status.as_u16()));
            continue;
        }
        let text = String::from_utf8_lossy(&body);
        let channels = match parse_channel_list(&text) {
            Ok(list) => list,
            Err(e) => {
                errors.push(format!("areaCode {}：{}", area, e));
                continue;
            }
        };
        if channels.is_empty() {
            errors.push(format!("areaCode {} 返回 0 个频道", area));
            continue;
        }
        ok_areas += 1;
        for ch in channels {
            let key = if !ch.channel_id.trim().is_empty() {
                ch.channel_id.trim().to_string()
            } else if !ch.import_id.trim().is_empty() {
                format!("import:{}", ch.import_id.trim())
            } else {
                continue;
            };
            match index.get(&key).copied() {
                Some(i) => merge_channel(&mut merged[i], ch),
                None => {
                    index.insert(key, merged.len());
                    merged.push(ch);
                }
            }
        }
    }
    if merged.is_empty() {
        return Err(format!(
            "运营商 JSON 频道清单抓取失败（{} 个区域均无有效数据）：{}",
            portal.area_codes.len(),
            errors.first().cloned().unwrap_or_default()
        ));
    }
    let mut notes = vec![format!(
        "湖南电信（常德）中兴/芒果门户：{} 个区域合并为 {} 个频道",
        ok_areas,
        merged.len()
    )];
    if !errors.is_empty() {
        notes.push(format!("部分区域失败：{}", errors.join("；")));
    }
    Ok(HunanChannelPage {
        channels: merged,
        notes,
        bytes,
    })
}

fn append_query(url: &str, query: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{}{}{}", url, sep, query)
}

/// Split the portal `playUrl` (`rtp://group:port?ChannelFCCIP=…&ChannelFCCPort=…`)
/// into a clean multicast URL (so `build_playlist` can append its own `fcc=`)
/// and the FCC `ip:port` pair.
fn split_play_url(raw: &str) -> (String, Option<(String, String)>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return (String::new(), None);
    }
    let Some((base, query)) = raw.split_once('?') else {
        return (raw.to_string(), None);
    };
    let mut keep: Vec<&str> = Vec::new();
    let mut ip: Option<String> = None;
    let mut port: Option<String> = None;
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix("ChannelFCCIP=") {
            ip = Some(v.trim().to_string());
            continue;
        }
        if let Some(v) = pair.strip_prefix("ChannelFCCPort=") {
            port = Some(v.trim().to_string());
            continue;
        }
        if !pair.trim().is_empty() {
            keep.push(pair);
        }
    }
    let base = if keep.is_empty() {
        base.to_string()
    } else {
        format!("{}?{}", base, keep.join("&"))
    };
    let fcc = match (ip, port) {
        (Some(i), Some(p)) if !i.is_empty() && !p.is_empty() => Some((i, p)),
        _ => None,
    };
    (base, fcc)
}

/// Map one Hunan channel onto the shared portal attribute map consumed by
/// `iptv_interface::build_playlist` (same shape as the Guangdong
/// `CTCSetConfig('Channel', …)` attributes).
pub(crate) fn to_portal_attrs(ch: &HunanChannel) -> HashMap<String, String> {
    to_portal_attrs_with(ch, &HunanPortalConfig::default())
}

pub(crate) fn to_portal_attrs_with(
    ch: &HunanChannel,
    portal: &HunanPortalConfig,
) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let name = ch.channel_name.trim();
    let backup = ch.backup_play_url.trim();
    attrs.insert("ChannelName".to_string(), name.to_string());
    attrs.insert("ChannelID".to_string(), ch.channel_id.trim().to_string());
    attrs.insert(
        "UserChannelID".to_string(),
        ch.channel_number.trim().to_string(),
    );
    let (play_base, fcc) = split_play_url(&ch.play_url);
    let mut urls: Vec<String> = Vec::new();
    if !play_base.is_empty() {
        urls.push(play_base);
    }
    if !backup.is_empty() {
        urls.push(append_query(backup, &portal.live_query));
    }
    attrs.insert("ChannelURL".to_string(), urls.join("|"));
    if let Some((ip, port)) = fcc {
        attrs.insert("FCCEnable".to_string(), "1".to_string());
        attrs.insert("FCCIP".to_string(), ip);
        attrs.insert("FCCPort".to_string(), port);
    } else {
        attrs.insert("FCCEnable".to_string(), "0".to_string());
    }
    // Replay is only usable when the portal advertises a record flag AND a
    // unicast endpoint exists. `TimeShiftLength` is intentionally absent so
    // `catchup_source_for` applies the engine's 7-day floor.
    let record = ch.is_have_record.trim() == "1" && !backup.is_empty();
    attrs.insert(
        "TimeShift".to_string(),
        if record { "1" } else { "0" }.to_string(),
    );
    if record {
        attrs.insert(
            "TimeShiftURL".to_string(),
            append_query(backup, &portal.catchup_query),
        );
    }
    let categories: Vec<&str> = ch.category_id.split('|').map(str::trim).collect();
    let uhd = categories.contains(&"1000009") || name.contains("4K") || name.contains("超高清");
    let hd =
        uhd || categories.contains(&"1000221") || name.contains("高清") || name.contains("超清");
    attrs.insert(
        "IsUHDChannel".to_string(),
        if uhd { "1" } else { "0" }.to_string(),
    );
    attrs.insert(
        "IsHDChannel".to_string(),
        if hd { "1" } else { "0" }.to_string(),
    );
    if !ch.logo_img.trim().is_empty() {
        attrs.insert("LogoURL".to_string(), ch.logo_img.trim().to_string());
    }
    attrs
}

/// First non-empty FCC `ip:port` announced by the mapped channels.
pub(crate) fn detect_fcc(attrs: &[HashMap<String, String>]) -> Option<String> {
    attrs.iter().find_map(|a| {
        let ip = a.get("FCCIP")?.trim();
        let port = a.get("FCCPort")?.trim();
        if ip.is_empty() || port.is_empty() {
            None
        } else {
            Some(format!("{}:{}", ip, port))
        }
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PlaybillResponse {
    datas: Vec<PlaybillDay>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PlaybillDay {
    day: String,
    #[serde(rename = "scheduleList")]
    schedule_list: Vec<PlaybillItem>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PlaybillItem {
    #[serde(deserialize_with = "de_string")]
    name: String,
    #[serde(deserialize_with = "de_opt_i64")]
    full_time: Option<i64>,
    #[serde(deserialize_with = "de_opt_i64")]
    duration: Option<i64>,
    #[serde(deserialize_with = "de_string")]
    begin_time: String,
    #[serde(deserialize_with = "de_string")]
    end_time: String,
}

fn local_epoch(day: &str, hhmmss: &str) -> Option<i64> {
    let day = day.trim();
    let t = hhmmss.trim();
    if day.len() != 8 || t.len() != 6 {
        return None;
    }
    let dt =
        chrono::NaiveDateTime::parse_from_str(&format!("{}{}", day, t), "%Y%m%d%H%M%S").ok()?;
    Some(dt.and_utc().timestamp() - 8 * 3600)
}

/// Parse one `GetPlaybillsByChannelId` JSON body into engine programmes under
/// `channel_key` (the logical channel's canonical EPG key).
pub(crate) fn parse_playbill_programs(
    channel_key: &str,
    body: &str,
) -> Result<Vec<XmltvProgram>, String> {
    let doc: PlaybillResponse =
        serde_json::from_str(body).map_err(|e| format!("湖南 EPG JSON 解析失败：{}", e))?;
    let mut out = Vec::new();
    for day in &doc.datas {
        for item in &day.schedule_list {
            let title = item.name.trim();
            if title.is_empty() {
                continue;
            }
            let start = match item.full_time.filter(|v| *v > 0) {
                Some(v) => v,
                None => match local_epoch(&day.day, &item.begin_time) {
                    Some(v) => v,
                    None => continue,
                },
            };
            let end = match item.duration.filter(|v| *v > 0) {
                Some(d) => start + d,
                None => match local_epoch(&day.day, &item.end_time) {
                    Some(e) if e > start => e,
                    Some(e) => e + 86_400,
                    None => continue,
                },
            };
            if end <= start {
                continue;
            }
            out.push(XmltvProgram {
                channel: channel_key.to_string(),
                title: title.to_string(),
                description: None,
                start_epoch: start,
                end_epoch: end,
            });
        }
    }
    Ok(out)
}

/// Playbill URL with the portal's window limits applied: each side is capped at
/// [`HN_PLAYBILL_MAX_DAY`] and the future side is trimmed so the span never
/// exceeds [`HN_PLAYBILL_MAX_SPAN`].
pub(crate) fn playbill_url(channel_id: &str, before_day: u32, after_day: u32) -> String {
    playbill_url_with(channel_id, before_day, after_day, &HunanPortalConfig::default())
}

pub(crate) fn playbill_url_with(
    channel_id: &str,
    before_day: u32,
    after_day: u32,
    portal: &HunanPortalConfig,
) -> String {
    let before = before_day.min(portal.playbill_max_day);
    let after = after_day
        .min(portal.playbill_max_day)
        .min(portal.playbill_max_span.saturating_sub(before));
    format!(
        "{}{}?beforeDay={before}&afterDay={after}&channelId={channel_id}",
        portal.base_url, portal.playbill_path
    )
}

/// Fetch playbills for `(channel_id, epg_key)` pairs with bounded concurrency.
/// Returns `(programs, read_count, errors)`; individual channel failures are
/// reported in `errors` and do not abort the whole round.
pub(crate) async fn fetch_playbills(
    cfg: &super::auth::EdsAuthConfig,
    tasks: &[(String, String)],
    before_day: u32,
    after_day: u32,
) -> (Vec<XmltvProgram>, usize, Vec<String>) {
    fetch_playbills_with(cfg, tasks, before_day, after_day, &HunanPortalConfig::default()).await
}

pub(crate) async fn fetch_playbills_with(
    cfg: &super::auth::EdsAuthConfig,
    tasks: &[(String, String)],
    before_day: u32,
    after_day: u32,
    portal: &HunanPortalConfig,
) -> (Vec<XmltvProgram>, usize, Vec<String>) {
    let client = match super::auth::build_client(cfg) {
        Ok(c) => c,
        Err(e) => return (Vec::new(), 0, vec![e]),
    };
    let fetched = stream::iter(tasks.iter().cloned().map(|(cid, key)| {
        let client = &client;
        let portal = portal.clone();
        async move {
            let url = playbill_url_with(&cid, before_day, after_day, &portal);
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => return (cid, key, Err(describe_req_err(&url, &e))),
            };
            if !resp.status().is_success() {
                return (cid, key, Err(format!("HTTP {}", resp.status().as_u16())));
            }
            let text = match resp.text().await {
                Ok(t) => t,
                Err(e) => return (cid, key, Err(format!("读取失败：{}", e))),
            };
            match parse_playbill_programs(&key, &text) {
                Ok(p) => (cid, key, Ok(p)),
                Err(e) => (cid, key, Err(e)),
            }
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
    (programs, read, errors)
}

/// Connectivity + resource probe for `auth-test` on the Hunan profile:
/// channel inventory, one EPG pull and one official logo fetch.
pub async fn probe(cfg: &super::auth::EdsAuthConfig) -> Result<HunanProbe, String> {
    probe_with(cfg, &HunanPortalConfig::default()).await
}

pub async fn probe_with(
    cfg: &super::auth::EdsAuthConfig,
    portal: &HunanPortalConfig,
) -> Result<HunanProbe, String> {
    let page = fetch_channels_with(cfg, portal).await?;
    let mut notes = page.notes.clone();
    let sample: Vec<(String, String, usize)> = page
        .channels
        .iter()
        .take(10)
        .map(|c| {
            let attrs = to_portal_attrs_with(c, portal);
            let urls = attrs
                .get("ChannelURL")
                .map(|u| u.split('|').filter(|s| !s.trim().is_empty()).count())
                .unwrap_or(0);
            (
                c.channel_name.trim().to_string(),
                c.channel_id.trim().to_string(),
                urls,
            )
        })
        .collect();
    let (epg_items, epg_days) = if let Some(ch) = page
        .channels
        .iter()
        .find(|c| !c.channel_id.trim().is_empty())
    {
        let task = vec![(ch.channel_id.trim().to_string(), ch.channel_name.clone())];
        let (progs, _, errs) = fetch_playbills_with(cfg, &task, 1, 1, portal).await;
        if progs.is_empty() {
            if let Some(e) = errs.first() {
                notes.push(format!("EPG 试抓失败：{}", e));
            }
        }
        let days: HashSet<i64> = progs
            .iter()
            .map(|p| (p.start_epoch + 8 * 3600) / 86_400)
            .collect();
        (progs.len(), days.len())
    } else {
        (0, 0)
    };
    let (logo_ok, logo_bytes) = if let Some(url) = page
        .channels
        .iter()
        .map(|c| c.logo_img.trim())
        .find(|u| !u.is_empty())
    {
        let client = super::auth::build_client(cfg)?;
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => (true, bytes.len()),
                Err(_) => (false, 0),
            },
            _ => (false, 0),
        }
    } else {
        (false, 0)
    };
    notes.push(format!(
        "EPG 试抓 {} 条 / {} 天；官方台标 {}",
        epg_items,
        epg_days,
        if logo_ok {
            format!("可达（{} B）", logo_bytes)
        } else {
            "不可达".to_string()
        }
    ));
    Ok(HunanProbe {
        channels: page.channels.len(),
        sample,
        epg_items,
        epg_days,
        logo_ok,
        logo_bytes,
        bytes: page.bytes,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA_A: &str = r#"{
        "result": {"cost": 0.001, "reason": "ok", "state": "0"},
        "channelList": [
            {"channelId": "cid-cctv1", "channelName": "CCTV1", "channelNumber": "1",
             "importId": "201500000063",
             "playUrl": "rtp://239.76.253.151:9000?ChannelFCCIP=124.232.149.47&ChannelFCCPort=15970",
             "backupPlayUrl": "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8",
             "logoImg": "http://10.255.9.207/nn_img/cctv1.jpg",
             "isHaveRecord": "1", "maxShiftTime": "14400",
             "categoryId": "1000202|1000221|1000003"},
            {"channelId": "cid-hunan", "channelName": "湖南卫视", "channelNumber": "2",
             "importId": "201500000219", "playUrl": "rtp://239.76.253.100:9000",
             "backupPlayUrl": "", "logoImg": "http://10.255.9.207/nn_img/hnws.jpg",
             "isHaveRecord": "0", "maxShiftTime": "0", "categoryId": "1000202|1000009"}
        ]
    }"#;

    const AREA_B: &str = r#"{
        "result": {"cost": 0.001, "reason": "ok", "state": "0"},
        "channelList": [
            {"channelId": "cid-cctv1", "channelName": "CCTV1", "channelNumber": "1",
             "importId": "201500000063",
             "playUrl": "rtp://239.76.253.151:9000?ChannelFCCIP=124.232.149.47&ChannelFCCPort=15970",
             "backupPlayUrl": "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8",
             "logoImg": "http://10.255.9.207/nn_img/cctv1.jpg",
             "isHaveRecord": "1", "maxShiftTime": "14400",
             "categoryId": "1000202|1000221|1000003"},
            {"channelId": "cid-changde", "channelName": "常德新闻综合高清", "channelNumber": "153",
             "importId": "201500000351",
             "playUrl": "rtp://239.76.255.10:9000?ChannelFCCIP=124.232.149.47&ChannelFCCPort=15970",
             "backupPlayUrl": "http://124.232.231.172:8089/000000002000/201500000351/index.m3u8",
             "logoImg": "http://10.255.9.207/nn_img/changde.jpg",
             "isHaveRecord": "1", "maxShiftTime": "14400",
             "categoryId": "1000302|1000202|1000221"}
        ]
    }"#;

    #[test]
    fn parses_and_merges_channel_list_by_channel_id() {
        let a = parse_channel_list(AREA_A).unwrap();
        let b = parse_channel_list(AREA_B).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(b.len(), 2);
        let mut merged: Vec<HunanChannel> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for ch in a.into_iter().chain(b) {
            let key = ch.channel_id.clone();
            match index.get(&key).copied() {
                Some(i) => merge_channel(&mut merged[i], ch),
                None => {
                    index.insert(key, merged.len());
                    merged.push(ch);
                }
            }
        }
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[2].channel_name, "常德新闻综合高清");
        assert_eq!(merged[0].channel_id, "cid-cctv1");
    }

    #[test]
    fn error_state_is_rejected() {
        let body = r#"{"result":{"state":"1","reason":"bad version"},"channelList":[]}"#;
        let err = parse_channel_list(body).unwrap_err();
        assert!(err.contains("bad version"), "{err}");
    }

    #[test]
    fn maps_channel_to_portal_attrs_with_fcc_logo_catchup_and_quality() {
        let ch = parse_channel_list(AREA_B).unwrap().remove(1);
        let attrs = to_portal_attrs(&ch);
        assert_eq!(attrs["ChannelName"], "常德新闻综合高清");
        assert_eq!(attrs["ChannelID"], "cid-changde");
        assert_eq!(
            attrs["ChannelURL"],
            "rtp://239.76.255.10:9000|http://124.232.231.172:8089/000000002000/201500000351/index.m3u8?zte_offset=30&ispcode=2"
        );
        assert_eq!(attrs["FCCEnable"], "1");
        assert_eq!(attrs["FCCIP"], "124.232.149.47");
        assert_eq!(attrs["FCCPort"], "15970");
        assert_eq!(attrs["TimeShift"], "1");
        assert!(attrs["TimeShiftURL"].contains("starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}"));
        assert!(attrs["TimeShiftURL"].contains("endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}"));
        assert!(!attrs["TimeShiftURL"].contains("zte_offset"));
        assert_eq!(attrs["LogoURL"], "http://10.255.9.207/nn_img/changde.jpg");
        assert_eq!(attrs["IsHDChannel"], "1");
        assert_eq!(attrs["IsUHDChannel"], "0");
        assert_eq!(
            detect_fcc(&[attrs]).as_deref(),
            Some("124.232.149.47:15970")
        );
    }

    #[test]
    fn channel_without_record_or_unicast_gets_no_catchup() {
        let ch = parse_channel_list(AREA_A).unwrap().remove(1);
        let attrs = to_portal_attrs(&ch);
        assert_eq!(attrs["TimeShift"], "0");
        assert!(!attrs.contains_key("TimeShiftURL"));
        assert_eq!(attrs["IsUHDChannel"], "1");
        assert_eq!(attrs["ChannelURL"], "rtp://239.76.253.100:9000");
    }

    #[test]
    fn playbill_url_clamps_the_window_to_portal_limits() {
        // 7 + 7 is kept as requested (span 14 <= 15).
        assert!(playbill_url("cid", 7, 7).contains("beforeDay=7&afterDay=7&channelId=cid"));
        // Each side is capped at 14; the future side then yields to the span.
        assert!(playbill_url("cid", 20, 20).contains("beforeDay=14&afterDay=1"));
        assert!(playbill_url("cid", 14, 3).contains("beforeDay=14&afterDay=1"));
        assert!(playbill_url("cid", 10, 14).contains("beforeDay=10&afterDay=5"));
        // A zero future window keeps the historical past-only behaviour.
        assert!(playbill_url("cid", 7, 0).contains("beforeDay=7&afterDay=0"));
    }

    #[test]
    fn parses_playbill_json_using_full_time_and_duration() {
        let body = r#"{"datas":[{"day":"20261219","scheduleList":[
            {"name":"节目A","fullTime":"1797609600","duration":"2400","beginTime":"000000","endTime":"004000"},
            {"name":"节目B","beginTime":"004000","endTime":"011000"}
        ]}]}"#;
        let progs = parse_playbill_programs("CCTV1", body).unwrap();
        assert_eq!(progs.len(), 2);
        assert_eq!(progs[0].channel, "CCTV1");
        assert_eq!(progs[0].title, "节目A");
        assert_eq!(progs[0].start_epoch, 1797609600);
        assert_eq!(progs[0].end_epoch, 1797609600 + 2400);
        // 2026-12-19 00:40 +08:00 = 1797609600 + 2400
        assert_eq!(progs[1].start_epoch, 1797609600 + 2400);
        assert_eq!(progs[1].end_epoch, 1797609600 + 4200);
    }
}
