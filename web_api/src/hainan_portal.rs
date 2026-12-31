//! Hainan Telecom ZTE `iptvepg` portal adapter (`auth_kind = zte_iptvepg_des`).
//!
//! The STB ships a captured hexadecimal `Authenticator` encrypted with a
//! single-DES key derived from the six-digit IPTV password. Each login decrypts
//! it, refreshes the random/challenge fields, re-encrypts it and replays the
//! `getencrypttoken.jsp -> auth.jsp -> funcportalauth.jsp` handshake before
//! fetching `frameset_builder.jsp` (`jsSetConfig('Channel', ...)`) and the
//! `prevueList.jsp` EPG endpoint.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, NaiveDate, TimeZone};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, SET_COOKIE};
use serde_json::Value;

use crate::auth::{des_ecb_pkcs5_decrypt, des_ecb_pkcs5_encrypt};
use crate::fetch_http::{FetchPolicy, ProxyMode, RedirectMode};

#[derive(Debug, Clone)]
pub struct HainanPortalConfig {
    pub eas_url: String,
    pub epg_url: String,
    pub eas_ip: String,
    pub ua: String,
    pub stbtype: String,
    pub challenge_path: String,
    pub auth_path: String,
    pub portal_auth_path: String,
    pub channel_path: String,
    pub epg_prevue_path: String,
    pub epg_request_delay_ms: u64,
    pub epg_concurrency: usize,
}

impl Default for HainanPortalConfig {
    fn default() -> Self {
        Self {
            eas_url: "http://zteepg.iptv.hk.hi.cn:8080/iptvepg/".into(),
            epg_url: "http://10.255.79.11:8080/iptvepg/".into(),
            eas_ip: "10.255.75.70".into(),
            ua: "Mozilla/5.0 (X11; Linux x86_64; ChromiumBrowser) AppleWebKit/534.24 (KHTML, like Gecko) Safari/534.24 SkWebKit-HA-CU".into(),
            stbtype: "Z86".into(),
            challenge_path: "platform/getencrypttoken.jsp".into(),
            auth_path: "platform/auth.jsp".into(),
            portal_auth_path: "function/funcportalauth.jsp".into(),
            channel_path: "function/frameset_builder.jsp".into(),
            epg_prevue_path: "frame80/channel/ztedatajsp/prevueList.jsp".into(),
            epg_request_delay_ms: 250,
            epg_concurrency: 2,
        }
    }
}

impl HainanPortalConfig {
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
            eas_url: s("eas_url").unwrap_or(d.eas_url),
            epg_url: s("epg_url").unwrap_or(d.epg_url),
            eas_ip: s("eas_ip").unwrap_or(d.eas_ip),
            ua: s("ua").unwrap_or(d.ua),
            stbtype: s("stbtype").unwrap_or(d.stbtype),
            challenge_path: s("challenge_path").unwrap_or(d.challenge_path),
            auth_path: s("auth_path").unwrap_or(d.auth_path),
            portal_auth_path: s("portal_auth_path").unwrap_or(d.portal_auth_path),
            channel_path: s("channel_path").unwrap_or(d.channel_path),
            epg_prevue_path: s("epg_prevue_path").unwrap_or(d.epg_prevue_path),
            epg_request_delay_ms: v
                .get("epg_request_delay_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(d.epg_request_delay_ms),
            epg_concurrency: v
                .get("epg_concurrency")
                .and_then(|x| x.as_u64())
                .map(|n| n.clamp(1, 8) as usize)
                .unwrap_or(d.epg_concurrency),
        }
    }
    fn join(base: &str, path: &str) -> String {
        format!("{}{}", base.trim_end_matches('/'), format!("/{}", path.trim_start_matches('/')))
    }
}

#[derive(Debug, Clone)]
pub struct HainanInput {
    pub account: String,
    pub password: String,
    pub stb_mac: String,
    pub stb_authenticator: String,
    pub stb_type: String,
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: HainanPortalConfig,
}

fn key8(password: &str) -> Result<[u8; 8], String> {
    let bytes = password.as_bytes();
    if bytes.is_empty() || bytes.len() > 8 {
        return Err("海南 IPTV 密码必须为 1–8 字节（通常为 6 位数字）".into());
    }
    let mut key = [b'0'; 8];
    key[..bytes.len()].copy_from_slice(bytes);
    Ok(key)
}

fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    let t = text.trim();
    if t.len() % 2 != 0 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Authenticator 必须是十六进制字符串".into());
    }
    (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&t[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

fn hex_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 2);
    for b in data {
        out.push_str(&format!("{:02X}", b));
    }
    out
}

/// Decrypt the captured Hainan Authenticator and split its `$`-separated fields.
pub fn decrypt_authenticator(hex: &str, password: &str) -> Result<Vec<String>, String> {
    let key = key8(password)?;
    let raw = hex_decode(hex)?;
    let plain = des_ecb_pkcs5_decrypt(&key, &raw)
        .map_err(|e| format!("Authenticator 解密失败（密码或抓包值错误）：{}", e))?;
    let text = String::from_utf8(plain).map_err(|_| "Authenticator 明文不是 UTF-8".to_string())?;
    let fields: Vec<String> = text.split('$').map(str::to_string).collect();
    if fields.len() < 5 {
        return Err("Authenticator 明文字段不足".into());
    }
    Ok(fields)
}

/// Refresh random/challenge fields and re-encrypt the Authenticator.
pub fn build_authenticator(
    fields: &[String],
    challenge: &str,
    password: &str,
) -> Result<String, String> {
    if fields.len() < 5 {
        return Err("Authenticator 明文字段不足".into());
    }
    let key = key8(password)?;
    let mut next = fields.to_vec();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    next[0] = format!("{:08}", nanos % 100_000_000);
    next[1] = challenge.to_string();
    let plain = next.join("$");
    Ok(hex_encode(&des_ecb_pkcs5_encrypt(&key, plain.as_bytes())))
}

fn build_client(input: &HainanInput) -> Result<reqwest::Client, String> {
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
        let value = HeaderValue::from_str(value.trim())
            .map_err(|e| format!("请求头值非法：{}", e))?;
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
        let Some(first) = raw.split(';').next() else { continue };
        let Some((name, val)) = first.trim().split_once('=') else { continue };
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

pub struct HainanSession {
    client: reqwest::Client,
    cookies: Vec<(String, String)>,
    pub config: HainanPortalConfig,
    pub stbtype: String,
}

impl HainanSession {
    pub async fn open(input: &HainanInput) -> Result<Self, String> {
        let client = build_client(input)?;
        let mut session = Self {
            client,
            cookies: Vec::new(),
            config: input.config.clone(),
            stbtype: if input.stb_type.trim().is_empty() {
                input.config.stbtype.clone()
            } else {
                input.stb_type.trim().to_string()
            },
        };
        session.login(input).await?;
        Ok(session)
    }

    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.request(method, url);
        if let Some(cookie) = cookie_header(&self.cookies) {
            req = req.header(COOKIE, cookie);
        }
        req
    }

    fn check_allowed(&self, url: &str) -> Result<(), String> {
        if url.starts_with(&self.config.eas_url) || url.starts_with(&self.config.epg_url) {
            Ok(())
        } else {
            Err("鉴权跳转地址不属于配置的海南 IPTV 服务".to_string())
        }
    }

    pub async fn login(&mut self, input: &HainanInput) -> Result<(), String> {
        self.cookies.clear();
        let fields = decrypt_authenticator(&input.stb_authenticator, &input.password)?;
        let user_id = fields[2].clone();
        if !input.account.trim().is_empty() && !user_id.eq_ignore_ascii_case(input.account.trim()) {
            return Err("Authenticator 中的 UserID 与接口账号不一致".into());
        }
        let challenge_url = format!(
            "{}?UserID={}&Action=Login&TerminalFlag=1&TerminalOsType=0&STBID=&stbtype=&skipSilentUser=1",
            HainanPortalConfig::join(&self.config.eas_url, &self.config.challenge_path),
            urlencode(&user_id)
        );
        let resp = self
            .request(reqwest::Method::GET, &challenge_url)
            .send()
            .await
            .map_err(|e| format!("请求海南认证入口失败：{}", e))?;
        if !resp.status().is_success() {
            return Err(format!("海南认证入口返回 HTTP {}", resp.status().as_u16()));
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        let challenge = extract_between(&text, "GetAuthInfo('", "')")
            .ok_or_else(|| "海南认证响应缺少 GetAuthInfo 挑战值".to_string())?;
        let authenticator = build_authenticator(&fields, &challenge, &input.password)?;
        let auth_url = format!(
            "{}?easip={}&ipVersion=4&networkid=1",
            HainanPortalConfig::join(&self.config.epg_url, &self.config.auth_path),
            urlencode(&self.config.eas_ip)
        );
        let resp = self
            .request(reqwest::Method::POST, &auth_url)
            .form(&[
                ("UserID", user_id.as_str()),
                ("Authenticator", authenticator.as_str()),
                ("StbIP", fields[4].as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("海南 auth.jsp 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("海南 auth.jsp 返回 HTTP {}", resp.status().as_u16()));
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        let redirect = extract_location_js(&text)
            .ok_or_else(|| "海南 auth.jsp 响应缺少跳转地址".to_string())?;
        self.check_allowed(&redirect)?;
        let resp = self
            .request(reqwest::Method::GET, &redirect)
            .send()
            .await
            .map_err(|e| format!("海南认证跳转失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        let query = redirect.split_once('?').map(|(_, q)| q).unwrap_or("");
        let param = |k: &str| query_param(query, k).unwrap_or_default();
        let token = param("UserToken");
        if token.is_empty() {
            return Err("海南认证跳转未返回 UserToken".into());
        }
        let portal_url = HainanPortalConfig::join(&self.config.epg_url, &self.config.portal_auth_path);
        let resp = self
            .request(reqwest::Method::POST, &portal_url)
            .form(&[
                ("UserToken", token.as_str()),
                ("UserID", param("UserID").as_str()),
                ("STBID", param("STBID").as_str()),
                ("easip", param("easip").as_str()),
                ("networkid", param("networkid").as_str()),
                ("stbinfo", ""),
                ("prmid", ""),
                ("stbtype", self.stbtype.as_str()),
                ("drmsupplier", ""),
            ])
            .send()
            .await
            .map_err(|e| format!("海南 funcportalauth.jsp 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("海南门户双鉴权返回 HTTP {}", resp.status().as_u16()));
        }
        let frame_token = resp
            .headers()
            .get("X-Frame-UserToken")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if frame_token != token {
            return Err("海南门户双鉴权失败（X-Frame-UserToken 不匹配）".into());
        }
        Ok(())
    }

    async fn post_form(&mut self, url: &str, form: &[(&str, &str)]) -> Result<String, String> {
        let resp = self
            .request(reqwest::Method::POST, url)
            .form(form)
            .send()
            .await
            .map_err(|e| format!("请求 {} 失败：{}", url, e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("{} 返回 HTTP {}", url, resp.status().as_u16()));
        }
        resp.text().await.map_err(|e| e.to_string())
    }

    async fn get_text(&mut self, url: &str) -> Result<String, String> {
        let resp = self
            .request(reqwest::Method::GET, url)
            .send()
            .await
            .map_err(|e| format!("请求 {} 失败：{}", url, e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("{} 返回 HTTP {}", url, resp.status().as_u16()));
        }
        resp.text().await.map_err(|e| e.to_string())
    }

    pub async fn fetch_channels(&mut self, input: &HainanInput) -> Result<Vec<HashMap<String, String>>, String> {
        let url = HainanPortalConfig::join(&self.config.epg_url, &self.config.channel_path);
        let body = self
            .post_form(
                &url,
                &[
                    ("MAIN_WIN_SRC", "/iptvepg/frame1442/portal.jsp?tempno=-1"),
                    ("NEED_UPDATE_STB", "1"),
                    ("BUILD_ACTION", "FRAMESET_BUILDER"),
                    ("hdmistatus", "undefined"),
                ],
            )
            .await?;
        let mut rows = parse_channels(&body)?;
        for row in &mut rows {
            if let Some(url) = row.get("ChannelURL").cloned() {
                row.insert("ChannelURL".into(), normalize_igmp_url(&url));
            }
            if let Some(sdp) = row.get("ChannelSDP").cloned() {
                let (igmp, rtsp) = sdp.split_once('|').unwrap_or((sdp.as_str(), ""));
                if row.get("TimeShiftURL").map(|v| v.trim().is_empty()).unwrap_or(true)
                    && !rtsp.trim().is_empty()
                {
                    row.insert("TimeShiftURL".into(), rtsp.trim().to_string());
                    row.entry("TimeShift".into()).or_insert_with(|| "1".into());
                }
                if let Some(addr) = igmp.trim().strip_prefix("igmp://") {
                    row.entry("ChannelSDP".into()).or_insert_with(|| sdp.clone());
                    if row.get("ChannelURL").map(|v| v.is_empty()).unwrap_or(false) {
                        row.insert("ChannelURL".into(), format!("rtp://{}", addr));
                    }
                }
            }
        }
        // Re-login once on an expired session response.
        if rows.is_empty() && body.to_ascii_lowercase().contains("qrcodeerror") {
            self.login(input).await?;
            return Err("海南会话失效，已重新登录，请重试".into());
        }
        Ok(rows)
    }

    pub async fn fetch_programs(
        &mut self,
        input: &HainanInput,
        tasks: &[(String, String)],
        before_days: u32,
        after_days: u32,
    ) -> Result<Vec<(String, String, i64, i64)>, String> {
        let today = chrono::Utc::now() + chrono::Duration::hours(8);
        let today = today.date_naive();
        let mut out = Vec::new();
        let mut errors = 0usize;
        for (channel_id, epg_key) in tasks {
            let mut ok = false;
            for offset in -(before_days as i64)..=(after_days as i64) {
                let day = today + chrono::Duration::days(offset);
                let url = format!(
                    "{}?pageIndex=1&pageSize=999&isAjax=1&isJson=-1&curdate={}&channelID={}",
                    HainanPortalConfig::join(&self.config.epg_url, &self.config.epg_prevue_path),
                    day.format("%Y%m%d"),
                    urlencode(channel_id)
                );
                match self.get_text(&url).await {
                    Ok(body) => {
                        let rows = parse_prevue(&body, channel_id, day);
                        if !rows.is_empty() {
                            ok = true;
                            for (title, start, end) in rows {
                                out.push((epg_key.clone(), title, start, end));
                            }
                        }
                    }
                    Err(_) => {
                        errors += 1;
                    }
                }
                if self.config.epg_request_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(self.config.epg_request_delay_ms)).await;
                }
            }
            if !ok {
                errors += 1;
            }
        }
        if out.is_empty() {
            return Err(format!(
                "海南运营商 EPG 未返回节目（失败 {} 次）",
                errors
            ));
        }
        let _ = input;
        Ok(out)
    }
}

fn normalize_igmp_url(url: &str) -> String {
    let t = url.trim();
    if let Some(rest) = t.strip_prefix("igmp://") {
        format!("rtp://{}", rest)
    } else {
        t.to_string()
    }
}

fn urlencode(v: &str) -> String {
    let mut out = String::new();
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn extract_between(text: &str, start: &str, end: &str) -> Option<String> {
    let i = text.find(start)? + start.len();
    let j = text[i..].find(end)? + i;
    Some(text[i..j].trim().to_string())
}

fn extract_location_js(text: &str) -> Option<String> {
    let marker = "window.location";
    let i = text.find(marker)?;
    let rest = &text[i + marker.len()..];
    let eq = rest.find('=')?;
    let after = rest[eq + 1..].trim_start();
    let quote = after.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &after[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k.eq_ignore_ascii_case(key) {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(v: &str) -> String {
    let bytes = v.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&v[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Parse `jsSetConfig('Channel', '...')` rows into attribute maps.
pub fn parse_channels(html: &str) -> Result<Vec<HashMap<String, String>>, String> {
    let mut rows = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("jsSetConfig('Channel'") {
        let after = &rest[pos + "jsSetConfig('Channel'".len()..];
        let Some(q1) = after.find('\'') else { break };
        let body_start = q1 + 1;
        let Some(q2) = after[body_start..].find('\'') else { break };
        let body = &after[body_start..body_start + q2];
        let mut row = HashMap::new();
        for part in split_js_object(body) {
            if let Some((k, v)) = part.split_once('=') {
                let key = k.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
                let val = v.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
                if !key.is_empty() {
                    row.insert(key, val);
                }
            }
        }
        if row.contains_key("ChannelID")
            && row.contains_key("ChannelName")
            && row.contains_key("ChannelURL")
            && row.contains_key("UserChannelID")
        {
            rows.push(row);
        }
        rest = &after[body_start + q2 + 1..];
    }
    if rows.is_empty() {
        return Err("专网未返回有效的频道列表，请检查鉴权和代理".into());
    }
    Ok(rows)
}

fn split_js_object(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in body.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' {
            cur.push(ch);
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                cur.push(ch);
            }
            ',' => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Parse Hainan `prevueList.jsp` JSON rows into `(title, start_epoch, end_epoch)`.
pub fn parse_prevue(body: &str, channel_id: &str, day: NaiveDate) -> Vec<(String, i64, i64)> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(rows) = v.get("channelPrevueList").and_then(|r| r.as_array()) else {
        return Vec::new();
    };
    let expected = day.format("%Y.%m.%d").to_string();
    let tz = FixedOffset::east_opt(8 * 3600).unwrap();
    let base = match tz.from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap()).single() {
        Some(dt) => dt.timestamp(),
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    for row in rows {
        let cid = row.get("channelID").and_then(|x| x.as_str()).unwrap_or("");
        let date = row.get("currDate").and_then(|x| x.as_str()).unwrap_or("");
        if !cid.eq_ignore_ascii_case(channel_id) || (!date.is_empty() && date != expected) {
            continue;
        }
        let title = row
            .get("prevueName")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim();
        if title.is_empty() {
            continue;
        }
        let Some(start) = row.get("startTime").and_then(|x| x.as_str()).and_then(parse_hms) else {
            continue;
        };
        let Some(mut end) = row.get("endTime").and_then(|x| x.as_str()).and_then(parse_hms) else {
            continue;
        };
        if end == 0 || end <= start {
            end = 86400;
        }
        if end <= start {
            continue;
        }
        out.push((title.to_string(), base + start, base + end));
    }
    out
}

fn parse_hms(s: &str) -> Option<i64> {
    let mut it = s.trim().split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let sec: i64 = it.next().unwrap_or("0").parse().ok()?;
    if h == 24 && m == 0 && sec == 0 {
        return Some(86400);
    }
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&sec) {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticator_roundtrip() {
        let fields = vec![
            "12345678".to_string(),
            "token".to_string(),
            "user@itv".to_string(),
            "stbid".to_string(),
            "10.0.0.1".to_string(),
            "AA:BB:CC:DD:EE:FF".to_string(),
            "".to_string(),
            "CTC".to_string(),
        ];
        let key = key8("123456").unwrap();
        let hex = hex_encode(&des_ecb_pkcs5_encrypt(&key, fields.join("$").as_bytes()));
        let got = decrypt_authenticator(&hex, "123456").unwrap();
        assert_eq!(got, fields);
        let refreshed = build_authenticator(&got, "challenge", "123456").unwrap();
        let got2 = decrypt_authenticator(&refreshed, "123456").unwrap();
        assert_eq!(got2[1], "challenge");
        assert_eq!(got2[2], "user@itv");
        assert_eq!(got2.len(), 8);
    }

    #[test]
    fn parses_channel_rows() {
        let html = r#"<script>jsSetConfig('Channel','ChannelID="100",ChannelName="CCTV-1",UserChannelID="1",ChannelURL="igmp://239.253.64.120:5140",ChannelSDP="igmp://239.253.64.120:5140|rtsp://10.0.0.1/a.smil?x=1",TimeShift="1",TimeShiftLength="7200"');</script>"#;
        let rows = parse_channels(html).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ChannelName"], "CCTV-1");
        assert_eq!(rows[0]["ChannelID"], "100");
    }

    #[test]
    fn parses_prevue_rows() {
        let body = r#"{"channelPrevueList":[{"channelID":"100","currDate":"2026.12.31","startTime":"08:00:00","endTime":"09:00:00","prevueName":"新闻"},{"channelID":"100","currDate":"2026.12.31","startTime":"09:00:00","endTime":"24:00:00","prevueName":"剧场"}]}"#;
        let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let rows = parse_prevue(body, "100", day);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].0, "剧场");
        assert_eq!(rows[1].2 - rows[1].1, 15 * 3600);
    }
}
