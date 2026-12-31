//! Configurable portal-login adapter (`auth_kind = portal_login`).
//!
//! Several provincial portals follow the same logical flow without sharing a
//! wire protocol: sign in with account/STB credentials to establish a
//! cookie/token session, then request the channel inventory (JSON or the
//! `CTCSetConfig`/`jsSetConfig` HTML block) with that session.
//!
//! Every endpoint, field name and token location comes from the portal profile
//! config, so the compiled primitive follows each repository's own documented
//! sequence (Beijing Unicom `channelAcquire`, Hubei portal `login()`, Jiangsu
//! dynamic portal, Guizhou frameset portal) without hard-coding operator
//! names.

use std::collections::HashMap;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, SET_COOKIE};
use serde_json::Value;

use crate::fetch_http::{FetchPolicy, ProxyMode, RedirectMode};
use crate::noauth_portal::{json_path, json_string};

#[derive(Debug, Clone)]
pub struct PortalLoginConfig {
    pub base_url: String,
    pub login_url: String,
    pub login_path: String,
    pub login_method: String,
    pub login_content_type: String,
    /// Field -> template map (`{account}`, `{password}`, `{stb_mac}`, ...).
    pub login_fields: Value,
    pub token_json_path: String,
    pub token_header: String,
    pub token_prefix: String,
    pub token_param: String,
    pub channels_url: String,
    pub channels_path: String,
    pub channels_method: String,
    pub channels_content_type: String,
    pub channels_fields: Value,
    pub channels_format: String,
    pub channels_key: String,
    pub name_field: String,
    pub id_field: String,
    pub url_field: String,
    pub logo_field: String,
    pub ua: String,
}

impl Default for PortalLoginConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            login_url: String::new(),
            login_path: "/login".into(),
            login_method: "POST".into(),
            login_content_type: "form".into(),
            login_fields: serde_json::json!({
                "user_id": "{account}",
                "password": "{password}",
                "stbid": "{stb_id}",
                "mac": "{stb_mac}"
            }),
            token_json_path: String::new(),
            token_header: String::new(),
            token_prefix: String::new(),
            token_param: String::new(),
            channels_url: String::new(),
            channels_path: "/channels".into(),
            channels_method: "GET".into(),
            channels_content_type: "form".into(),
            channels_fields: serde_json::json!({}),
            channels_format: "json".into(),
            channels_key: "channels".into(),
            name_field: "name".into(),
            id_field: "id".into(),
            url_field: "url".into(),
            logo_field: "logo".into(),
            ua: "Mozilla/5.0 (Linux; Android 4.4.2) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/40.0.2214.89 Safari/537.36".into(),
        }
    }
}

impl PortalLoginConfig {
    pub fn from_value(v: &Value) -> Self {
        let s = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        };
        let d = Self::default();
        Self {
            base_url: s("base_url").unwrap_or(d.base_url),
            login_url: s("login_url").unwrap_or(d.login_url),
            login_path: s("login_path").unwrap_or(d.login_path),
            login_method: s("login_method").unwrap_or(d.login_method),
            login_content_type: s("login_content_type").unwrap_or(d.login_content_type),
            login_fields: v.get("login_fields").cloned().unwrap_or(d.login_fields),
            token_json_path: s("token_json_path").unwrap_or(d.token_json_path),
            token_header: s("token_header").unwrap_or(d.token_header),
            token_prefix: s("token_prefix").unwrap_or(d.token_prefix),
            token_param: s("token_param").unwrap_or(d.token_param),
            channels_url: s("channels_url").unwrap_or(d.channels_url),
            channels_path: s("channels_path").unwrap_or(d.channels_path),
            channels_method: s("channels_method").unwrap_or(d.channels_method),
            channels_content_type: s("channels_content_type").unwrap_or(d.channels_content_type),
            channels_fields: v
                .get("channels_fields")
                .cloned()
                .unwrap_or(d.channels_fields),
            channels_format: s("channels_format").unwrap_or(d.channels_format),
            channels_key: s("channels_key").unwrap_or(d.channels_key),
            name_field: s("name_field").unwrap_or(d.name_field),
            id_field: s("id_field").unwrap_or(d.id_field),
            url_field: s("url_field").unwrap_or(d.url_field),
            logo_field: s("logo_field").unwrap_or(d.logo_field),
            ua: s("ua").unwrap_or(d.ua),
        }
    }

    fn join(base: &str, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!(
                "{}/{}",
                base.trim_end_matches('/'),
                path.trim_start_matches('/')
            )
        }
    }
}

#[derive(Debug, Clone)]
pub struct PortalLoginInput {
    pub account: String,
    pub password: String,
    pub stb_mac: String,
    pub stb_id: String,
    pub stb_ip: String,
    pub stb_type: String,
    pub stb_authenticator: String,
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: PortalLoginConfig,
}

/// Substitute `{account}`-style placeholders in one template string.
pub fn render_template(tpl: &str, vars: &HashMap<&str, &str>) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            if let Some(v) = vars.get(key) {
                out.push_str(v);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &after[end + 1..];
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn render_fields(fields: &Value, vars: &HashMap<&str, &str>) -> Vec<(String, String)> {
    let Some(obj) = fields.as_object() else {
        return Vec::new();
    };
    obj.iter()
        .map(|(k, v)| {
            let raw = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            };
            (k.clone(), render_template(&raw, vars))
        })
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

fn build_client(input: &PortalLoginInput) -> Result<reqwest::Client, String> {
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

fn absorb_cookies(jar: &mut Vec<(String, String)>, headers: &HeaderMap) {
    for value in headers.get_all(SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let Some(first) = raw.split(';').next() else {
            continue;
        };
        let Some((name, val)) = first.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(slot) = jar.iter_mut().find(|(k, _)| k == name) {
            slot.1 = val.trim().to_string();
        } else {
            jar.push((name.to_string(), val.trim().to_string()));
        }
    }
}

fn cookie_header(jar: &[(String, String)]) -> Option<HeaderValue> {
    if jar.is_empty() {
        return None;
    }
    let joined = jar
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ");
    HeaderValue::from_str(&joined).ok()
}

fn block_end(after: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = after.char_indices().collect();
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        match ch {
            '\\' => {
                i += 2;
                continue;
            }
            '"' => in_double = !in_double,
            '\'' if !in_double => {
                if let Some((_, next)) = chars.get(i + 1) {
                    if *next == ')' {
                        return Some(idx);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_attrs(block: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let chars: Vec<char> = block.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && !(chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let key_start = i;
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        if i == key_start {
            break;
        }
        let key: String = chars[key_start..i].iter().collect();
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        let mut value = String::new();
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            while i < chars.len() {
                match chars[i] {
                    '\\' if i + 1 < chars.len() => {
                        value.push(chars[i + 1]);
                        i += 2;
                    }
                    '"' => {
                        i += 1;
                        break;
                    }
                    c => {
                        value.push(c);
                        i += 1;
                    }
                }
            }
        } else {
            while i < chars.len() && chars[i] != ',' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    value.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                value.push(chars[i]);
                i += 1;
            }
            value = value.trim().trim_matches('\'').trim().to_string();
        }
        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

/// Parse `CTCSetConfig('Channel', ...)` and `jsSetConfig('Channel', ...)` blocks.
pub fn parse_set_config_channels(body: &str) -> Vec<HashMap<String, String>> {
    let mut rows = Vec::new();
    for needle in ["CTCSetConfig('Channel'", "jsSetConfig('Channel'"] {
        let mut rest = body;
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            let after = after.trim_start();
            let after = after.strip_prefix(',').unwrap_or(after).trim_start();
            let Some(after) = after.strip_prefix('\'') else {
                rest = &after[..];
                continue;
            };
            let end = block_end(after).unwrap_or(after.len());
            let attrs = parse_attrs(&after[..end]);
            if attrs.contains_key("ChannelName") || attrs.contains_key("ChannelURL") {
                rows.push(attrs);
            }
            rest = &after[end..];
        }
    }
    rows
}

/// Parse a JSON channel inventory using the profile's field mapping.
pub fn parse_json_channels(
    body: &str,
    cfg: &PortalLoginConfig,
) -> Result<Vec<HashMap<String, String>>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("频道 JSON 解析失败：{}", e))?;
    let list = json_path(&v, &cfg.channels_key)
        .and_then(|x| x.as_array())
        .ok_or_else(|| format!("JSON 中未找到频道数组 `{}`", cfg.channels_key))?;
    let mut rows = Vec::new();
    for (idx, item) in list.iter().enumerate() {
        let name = json_string(item, &cfg.name_field);
        let url = json_string(item, &cfg.url_field);
        if name.is_empty() && url.is_empty() {
            continue;
        }
        let mut row = HashMap::new();
        let id = json_string(item, &cfg.id_field);
        row.insert("ChannelName".to_string(), name);
        row.insert(
            "ChannelID".to_string(),
            if id.is_empty() {
                format!("portal-{}", idx + 1)
            } else {
                id
            },
        );
        row.insert("UserChannelID".to_string(), (idx + 1).to_string());
        row.insert("ChannelURL".to_string(), url);
        let logo = json_string(item, &cfg.logo_field);
        if !logo.is_empty() {
            row.insert("ChannelLogo".to_string(), logo);
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("门户登录后返回的频道清单为空".into());
    }
    Ok(rows)
}

pub struct PortalLoginSession {
    client: reqwest::Client,
    cookies: Vec<(String, String)>,
    pub base_url: String,
    pub token: String,
    pub notes: Vec<String>,
}

impl PortalLoginSession {
    fn vars<'a>(&'a self, input: &'a PortalLoginInput) -> HashMap<&'a str, &'a str> {
        let mut m: HashMap<&str, &str> = HashMap::new();
        m.insert("account", input.account.trim());
        m.insert("password", input.password.as_str());
        m.insert("stb_mac", input.stb_mac.trim());
        m.insert("stb_id", input.stb_id.trim());
        m.insert("stb_ip", input.stb_ip.trim());
        m.insert("stb_type", input.stb_type.trim());
        m.insert("stb_authenticator", input.stb_authenticator.trim());
        m.insert("token", self.token.as_str());
        m.insert("base_url", self.base_url.as_str());
        m
    }

    /// Execute the configured login request (when a login endpoint exists) and
    /// retain cookies / extracted token for the channel request.
    pub async fn open(input: &PortalLoginInput) -> Result<Self, String> {
        let cfg = &input.config;
        if cfg.base_url.trim().is_empty()
            && cfg.login_url.trim().is_empty()
            && cfg.channels_url.trim().is_empty()
        {
            return Err("portal_login 档案未配置 base_url / login_url / channels_url".into());
        }
        let client = build_client(input)?;
        let mut session = Self {
            client,
            cookies: Vec::new(),
            base_url: cfg.base_url.trim().trim_end_matches('/').to_string(),
            token: String::new(),
            notes: Vec::new(),
        };
        let login_path = cfg.login_path.trim();
        let login_url = if !cfg.login_url.trim().is_empty() {
            cfg.login_url.trim().to_string()
        } else if !login_path.is_empty() {
            PortalLoginConfig::join(&session.base_url, login_path)
        } else {
            String::new()
        };
        if login_url.is_empty() {
            session.notes.push("未配置登录入口，跳过登录步骤".into());
            return Ok(session);
        }
        let fields = render_fields(&cfg.login_fields, &session.vars(input));
        let method = if cfg.login_method.eq_ignore_ascii_case("GET") {
            reqwest::Method::GET
        } else {
            reqwest::Method::POST
        };
        let mut req = session.client.request(method, &login_url);
        if cfg.login_content_type.eq_ignore_ascii_case("json") {
            let mut obj = serde_json::Map::new();
            for (k, v) in &fields {
                obj.insert(k.clone(), Value::String(v.clone()));
            }
            req = req
                .header(CONTENT_TYPE, "application/json")
                .body(Value::Object(obj).to_string());
        } else {
            let pairs: Vec<(&str, &str)> = fields
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            req = req
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .form(&pairs);
        }
        let resp = req.send().await.map_err(|e| {
            format!(
                "登录请求 {} 失败：{}",
                login_url,
                crate::auth::describe_http_error(&e)
            )
        })?;
        let status = resp.status().as_u16();
        absorb_cookies(&mut session.cookies, resp.headers());
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取登录响应失败：{}", e))?;
        if status >= 400 {
            return Err(format!("登录失败（HTTP {}）：{}", status, snippet(&text)));
        }
        if !cfg.token_json_path.trim().is_empty() {
            let v: Value =
                serde_json::from_str(&text).map_err(|e| format!("登录响应不是 JSON：{}", e))?;
            let tok = json_string(&v, &cfg.token_json_path);
            if tok.is_empty() {
                return Err(format!(
                    "登录响应缺少令牌字段 `{}`：{}",
                    cfg.token_json_path,
                    snippet(&text)
                ));
            }
            session.token = tok;
            session.notes.push("登录成功并提取令牌".into());
        } else {
            session.notes.push(format!("登录完成（HTTP {}）", status));
        }
        Ok(session)
    }

    /// Request the channel inventory using the established session and parse it.
    pub async fn fetch_channels(
        &mut self,
        input: &PortalLoginInput,
    ) -> Result<Vec<HashMap<String, String>>, String> {
        let cfg = &input.config;
        let mut url = if !cfg.channels_url.trim().is_empty() {
            cfg.channels_url.trim().to_string()
        } else {
            PortalLoginConfig::join(&self.base_url, &cfg.channels_path)
        };
        let fields = render_fields(&cfg.channels_fields, &self.vars(input));
        let method = if cfg.channels_method.eq_ignore_ascii_case("POST") {
            reqwest::Method::POST
        } else {
            reqwest::Method::GET
        };
        if method == reqwest::Method::GET && !fields.is_empty() {
            let qs: String = fields
                .iter()
                .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
                .collect::<Vec<_>>()
                .join("&");
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&qs);
        }
        if !cfg.token_param.trim().is_empty() && !self.token.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&format!(
                "{}={}",
                urlencode(cfg.token_param.trim()),
                urlencode(&self.token)
            ));
        }
        let mut req = self.client.request(method.clone(), &url);
        if let Some(c) = cookie_header(&self.cookies) {
            req = req.header(COOKIE, c);
        }
        if !cfg.token_header.trim().is_empty() && !self.token.is_empty() {
            req = req.header(
                cfg.token_header.trim(),
                format!("{}{}", cfg.token_prefix, self.token),
            );
        }
        if method == reqwest::Method::POST {
            if cfg.channels_content_type.eq_ignore_ascii_case("json") {
                let mut obj = serde_json::Map::new();
                for (k, v) in &fields {
                    obj.insert(k.clone(), Value::String(v.clone()));
                }
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(Value::Object(obj).to_string());
            } else {
                let pairs: Vec<(&str, &str)> = fields
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                req = req
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&pairs);
            }
        }
        let resp = req.send().await.map_err(|e| {
            format!(
                "频道请求 {} 失败：{}",
                url,
                crate::auth::describe_http_error(&e)
            )
        })?;
        let status = resp.status().as_u16();
        absorb_cookies(&mut self.cookies, resp.headers());
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取频道响应失败：{}", e))?;
        if status >= 400 {
            return Err(format!(
                "频道请求失败（HTTP {}）：{}",
                status,
                snippet(&text)
            ));
        }
        let rows = match cfg.channels_format.as_str() {
            "json" => parse_json_channels(&text, cfg)?,
            _ => parse_set_config_channels(&text),
        };
        if rows.is_empty() {
            return Err(format!(
                "门户未返回可解析的频道（格式 {}，{} 字节）：{}",
                cfg.channels_format,
                text.len(),
                snippet(&text)
            ));
        }
        self.notes.push(format!("解析频道 {} 条", rows.len()));
        Ok(rows)
    }
}

fn snippet(body: &str) -> String {
    body.chars()
        .take(200)
        .collect::<String>()
        .replace('\n', " ")
}

fn urlencode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_placeholders() {
        let mut vars = HashMap::new();
        vars.insert("account", "u@itv");
        vars.insert("token", "TOK");
        assert_eq!(
            render_template("{account}:{token}:{unknown}", &vars),
            "u@itv:TOK:{unknown}"
        );
    }

    #[test]
    fn parses_ctc_and_js_set_config_blocks() {
        let html = r#"
        <script>Authentication.CTCSetConfig('Channel','ChannelID="1",ChannelName="CCTV1",ChannelURL="igmp://239.1.1.1:5140"');</script>
        <script>jsSetConfig('Channel','ChannelID=\'2\',ChannelName=\'广东卫视\',ChannelURL=\'rtp://239.1.1.2:5140\'');</script>"#;
        let rows = parse_set_config_channels(html);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["ChannelName"], "CCTV1");
        assert_eq!(rows[1]["ChannelName"], "广东卫视");
    }

    #[test]
    fn parses_json_channels_with_mapping() {
        let mut cfg = PortalLoginConfig::default();
        cfg.name_field = "channelName".into();
        cfg.id_field = "channelID".into();
        cfg.url_field = "igmpUrl".into();
        let body = r#"{"channels":[{"channelID":"100","channelName":"CCTV-1","igmpUrl":"igmp://239.1.1.1:8008"}]}"#;
        let rows = parse_json_channels(body, &cfg).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ChannelName"], "CCTV-1");
        assert_eq!(rows[0]["ChannelURL"], "igmp://239.1.1.1:8008");
    }

    #[test]
    fn render_fields_skips_empty_values() {
        let mut vars = HashMap::new();
        vars.insert("account", "u");
        vars.insert("token", "");
        let fields = render_fields(
            &serde_json::json!({"user":"{account}","tok":"{token}","fixed":"x"}),
            &vars,
        );
        assert_eq!(
            fields,
            vec![
                ("fixed".to_string(), "x".to_string()),
                ("user".to_string(), "u".to_string())
            ]
        );
    }
}
