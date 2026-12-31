//! No-auth JSON portal adapter (`auth_kind = noauth_json`).
//!
//! Covers operator lines that expose the channel inventory (and optionally an
//! EPG endpoint) on the private network without any account/MAC/token login —
//! e.g. Guangdong Mobile's `getAllChannel2.json`. Field names, JSON path and
//! fallback URLs are profile-driven so the same compiled adapter can serve
//! other no-auth JSON portals.

use std::collections::HashMap;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use crate::fetch_http::{FetchPolicy, ProxyMode, RedirectMode};

#[derive(Debug, Clone)]
pub struct NoauthConfig {
    pub channels_url: String,
    pub fallback_urls: Vec<String>,
    /// JSON key (dot path allowed) holding the channel array; default `channels`.
    pub channels_key: String,
    pub name_field: String,
    pub id_field: String,
    pub logo_field: String,
    /// Candidate URL fields (dot paths), first non-empty wins; joined by `|`.
    pub url_fields: Vec<String>,
    /// Optional per-channel EPG URL template containing `{code}` (recorded in
    /// notes; EPG is consumed through the XMLTV/DIYP provider pipeline).
    pub epg_url_template: String,
    pub ua: String,
}

impl Default for NoauthConfig {
    fn default() -> Self {
        Self {
            channels_url: String::new(),
            fallback_urls: Vec::new(),
            channels_key: "channels".into(),
            name_field: "title".into(),
            id_field: "code".into(),
            logo_field: "icon".into(),
            url_fields: vec!["params.zteurl".into(), "params.hwurl".into()],
            epg_url_template: String::new(),
            ua: "Mozilla/5.0 (Linux; Android 4.4.2) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/40.0.2214.89 Safari/537.36".into(),
        }
    }
}

impl NoauthConfig {
    pub fn from_value(v: &Value) -> Self {
        let s = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        };
        let str_list = |key: &str| -> Option<Vec<String>> {
            v.get(key).and_then(|x| x.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|i| i.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
        };
        let d = Self::default();
        Self {
            channels_url: s("channels_url").unwrap_or(d.channels_url),
            fallback_urls: str_list("fallback_urls").unwrap_or(d.fallback_urls),
            channels_key: s("channels_key").unwrap_or(d.channels_key),
            name_field: s("name_field").unwrap_or(d.name_field),
            id_field: s("id_field").unwrap_or(d.id_field),
            logo_field: s("logo_field").unwrap_or(d.logo_field),
            url_fields: str_list("url_fields").unwrap_or(d.url_fields),
            epg_url_template: s("epg_url_template").unwrap_or(d.epg_url_template),
            ua: s("ua").unwrap_or(d.ua),
        }
    }

    pub fn urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.channels_url.trim().is_empty() {
            out.push(self.channels_url.trim().to_string());
        }
        for u in &self.fallback_urls {
            let u = u.trim();
            if !u.is_empty() && !out.iter().any(|x| x == u) {
                out.push(u.to_string());
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct NoauthInput {
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: NoauthConfig,
}

/// Resolve a dot-separated path (`params.zteurl`) inside a JSON object.
pub fn json_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for part in path.split('.') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        cur = cur.get(part)?;
    }
    Some(cur)
}

pub(crate) fn json_string(v: &Value, path: &str) -> String {
    match json_path(v, path) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Parse a no-auth JSON channel inventory into portal channel attribute rows.
pub fn parse_channels(
    body: &str,
    cfg: &NoauthConfig,
) -> Result<Vec<HashMap<String, String>>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("频道 JSON 解析失败：{}", e))?;
    let list = json_path(&v, &cfg.channels_key)
        .and_then(|x| x.as_array())
        .ok_or_else(|| format!("JSON 中未找到频道数组 `{}`", cfg.channels_key))?;
    let mut rows = Vec::new();
    for (idx, item) in list.iter().enumerate() {
        let name = json_string(item, &cfg.name_field);
        let mut urls: Vec<String> = Vec::new();
        for field in &cfg.url_fields {
            let u = json_string(item, field);
            if !u.is_empty() && !urls.contains(&u) {
                urls.push(u);
            }
        }
        if name.is_empty() && urls.is_empty() {
            continue;
        }
        let mut row = HashMap::new();
        let id = json_string(item, &cfg.id_field);
        row.insert("ChannelName".to_string(), name);
        row.insert(
            "ChannelID".to_string(),
            if id.is_empty() {
                format!("noauth-{}", idx + 1)
            } else {
                id
            },
        );
        row.insert("UserChannelID".to_string(), (idx + 1).to_string());
        row.insert("ChannelURL".to_string(), urls.join("|"));
        let logo = json_string(item, &cfg.logo_field);
        if !logo.is_empty() {
            row.insert("ChannelLogo".to_string(), logo);
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("免认证 JSON 频道清单为空".into());
    }
    Ok(rows)
}

fn build_client(input: &NoauthInput) -> Result<reqwest::Client, String> {
    let mut headers = HeaderMap::new();
    for line in input.headers.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("请求头格式错误（应为 `Name: value`）：{}", line));
        };
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|e| format!("请求头名称非法：{}", e))?;
        let value =
            HeaderValue::from_str(value.trim()).map_err(|e| format!("请求头值非法：{}", e))?;
        headers.insert(name, value);
    }
    let policy = FetchPolicy {
        timeout: Duration::from_secs(input.timeout_secs.clamp(1, 300)),
        connect_timeout: None,
        retries: 0,
        retry_backoff: Duration::from_millis(500),
        proxy: ProxyMode::Direct,
        fallback_direct: false,
        tls: Default::default(),
        bind_interface: Some(input.bind_interface.trim().to_string()).filter(|s| !s.is_empty()),
        dns_server: Some(input.dns_server.trim().to_string()).filter(|s| !s.is_empty()),
        redirect: Some(RedirectMode::None),
        user_agent: Some(input.config.ua.clone()),
        headers,
    };
    crate::fetch_http::build_client(&policy)
}

pub struct NoauthResult {
    pub rows: Vec<HashMap<String, String>>,
    pub final_url: String,
    pub bytes: usize,
    pub notes: Vec<String>,
}

/// Fetch the JSON inventory, trying the primary URL then configured fallbacks.
pub async fn fetch_channels(input: &NoauthInput) -> Result<NoauthResult, String> {
    let urls = input.config.urls();
    if urls.is_empty() {
        return Err("免认证 JSON 档案未配置 channels_url".into());
    }
    let client = build_client(input)?;
    let mut errors: Vec<String> = Vec::new();
    for url in &urls {
        let resp = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}：{}", url, crate::auth::describe_http_error(&e)));
                continue;
            }
        };
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("读取 {} 响应失败：{}", url, e))?;
        if !status.is_success() {
            errors.push(format!("{}：HTTP {}", url, status.as_u16()));
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        match parse_channels(&text, &input.config) {
            Ok(rows) => {
                let mut notes = vec![format!("免认证 JSON 频道清单 {} 条（{}）", rows.len(), url)];
                if !input.config.epg_url_template.is_empty() {
                    notes.push(format!(
                        "EPG 模板：{}（由第三方 XMLTV/DIYP provider 消费）",
                        input.config.epg_url_template
                    ));
                }
                return Ok(NoauthResult {
                    rows,
                    final_url: url.clone(),
                    bytes: bytes.len(),
                    notes,
                });
            }
            Err(e) => errors.push(format!("{}：{}", url, e)),
        }
    }
    Err(format!(
        "免认证 JSON 抓取失败（已尝试 {} 个地址）：{}",
        urls.len(),
        errors.join("；")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_guangdong_mobile_style_inventory() {
        let body = r#"{
            "status": "200",
            "channels": [
                {"code":"020001","title":"CCTV-1高清","icon":"http://x/logo.png",
                 "params":{"zteurl":"rtp://239.20.0.104:2006","hwurl":"rtp://239.10.0.114:1025"}},
                {"code":"020002","title":"广东卫视","params":{"zteurl":"","hwurl":"rtp://239.10.0.115:1025"}}
            ]
        }"#;
        let rows = parse_channels(body, &NoauthConfig::default()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["ChannelName"], "CCTV-1高清");
        assert_eq!(rows[0]["ChannelID"], "020001");
        assert_eq!(rows[0]["ChannelLogo"], "http://x/logo.png");
        assert!(rows[0]["ChannelURL"].contains("rtp://239.20.0.104:2006"));
        assert!(rows[0]["ChannelURL"].contains("rtp://239.10.0.114:1025"));
        assert_eq!(rows[1]["ChannelURL"], "rtp://239.10.0.115:1025");
    }

    #[test]
    fn errors_when_channel_array_missing() {
        let cfg = NoauthConfig::default();
        assert!(parse_channels(r#"{"status":"200"}"#, &cfg).is_err());
    }
}
