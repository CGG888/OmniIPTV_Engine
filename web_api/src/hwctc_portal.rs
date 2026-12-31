//! Huawei HWCTC/HWCU portal adapter (`auth_kind = hwctc_3des`).
//!
//! Generic implementation of the Huawei set-top-box login chain used by
//! several provincial telecom portals:
//!
//! `authLoginHWCTC.jsp` (EncryptToken) -> `Authenticator` (3DES-EDE3-ECB or
//! single DES, key from the ITV password / a fixed profile key / manual input)
//! -> `ValidAuthenticationHWCTC.jsp` (JSESSIONID) -> `getchannellistHWCTC.jsp`
//! (`Authentication.CTCSetConfig('Channel', ...)`).
//!
//! Endpoint paths, key source and STB type come from the portal profile config
//! so one compiled adapter serves multiple provinces without branching on
//! operator names.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use serde_json::Value;

use crate::auth::{des3_ecb_pkcs7_encrypt, des_ecb_pkcs5_encrypt};
use crate::fetch_http::{FetchPolicy, ProxyMode, RedirectMode};

#[derive(Debug, Clone)]
pub struct HwctcConfig {
    /// Optional EDS entry (`.../EDS/jsp/AuthenticationURL`). When set, the
    /// adapter follows its 302 Location to discover the EPG node origin.
    pub eds_url: String,
    /// Direct EPG node origin (used when `eds_url` is empty).
    pub base_url: String,
    pub auth_login_path: String,
    pub valid_auth_path: String,
    pub channel_list_path: String,
    /// `password` | `fixed` | `manual` (manual uses the interface Authenticator
    /// field verbatim when present).
    pub key_source: String,
    /// `3des24` (3DES-EDE3-ECB, key padded with '0' to 24 bytes) or `des8`
    /// (single DES-ECB, key padded with '0' to 8 bytes).
    pub key_mode: String,
    pub fixed_key: String,
    pub stb_type: String,
    pub conntype: String,
    pub ua: String,
}

impl Default for HwctcConfig {
    fn default() -> Self {
        Self {
            eds_url: String::new(),
            base_url: String::new(),
            auth_login_path: "/EPG/jsp/authLoginHWCTC.jsp".into(),
            valid_auth_path: "/EPG/jsp/ValidAuthenticationHWCTC.jsp".into(),
            channel_list_path: "/EPG/jsp/getchannellistHWCTC.jsp".into(),
            key_source: "password".into(),
            key_mode: "3des24".into(),
            fixed_key: String::new(),
            stb_type: "EC6108V9".into(),
            conntype: "dhcp".into(),
            ua: "Mozilla/5.0 (Linux; Android 4.4.2; HW-EC6108V9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/40.0.2214.89 Safari/537.36".into(),
        }
    }
}

impl HwctcConfig {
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
            eds_url: s("eds_url").unwrap_or(d.eds_url),
            base_url: s("base_url").unwrap_or(d.base_url),
            auth_login_path: s("auth_login_path").unwrap_or(d.auth_login_path),
            valid_auth_path: s("valid_auth_path").unwrap_or(d.valid_auth_path),
            channel_list_path: s("channel_list_path").unwrap_or(d.channel_list_path),
            key_source: s("key_source").unwrap_or(d.key_source),
            key_mode: s("key_mode").unwrap_or(d.key_mode),
            fixed_key: s("fixed_key").unwrap_or(d.fixed_key),
            stb_type: s("stb_type").unwrap_or(d.stb_type),
            conntype: s("conntype").unwrap_or(d.conntype),
            ua: s("ua").unwrap_or(d.ua),
        }
    }

    fn join(base: &str, path: &str) -> String {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

#[derive(Debug, Clone)]
pub struct HwctcInput {
    pub account: String,
    pub password: String,
    pub stb_mac: String,
    /// STBID (32 hex chars) bound to the account.
    pub stb_id: String,
    pub stb_ip: String,
    /// Captured hexadecimal Authenticator (used only when key_source=manual).
    pub stb_authenticator: String,
    pub stb_type: String,
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: HwctcConfig,
}

fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Derive the 8-byte single-DES key (`des8`): pad with `'0'` / truncate.
fn key8(raw: &str) -> [u8; 8] {
    let bytes = raw.as_bytes();
    let mut key = [b'0'; 8];
    let n = bytes.len().min(8);
    key[..n].copy_from_slice(&bytes[..n]);
    key
}

/// Derive the 24-byte 3DES key (`3des24`): pad with `'0'` / truncate.
fn key24(raw: &str) -> [u8; 24] {
    let bytes = raw.as_bytes();
    let mut key = [b'0'; 24];
    let n = bytes.len().min(24);
    key[..n].copy_from_slice(&bytes[..n]);
    key
}

/// Build the plaintext `Authenticator` payload:
/// `{rnd}${EncryptToken}${UserID}${STBID}${IP}${MAC}$$CTC`.
pub fn authenticator_plain(
    rnd: u64,
    token: &str,
    account: &str,
    stb_id: &str,
    ip: &str,
    mac: &str,
) -> String {
    format!("{rnd}${token}${account}${stb_id}${ip}${mac}$$CTC")
}

/// Encrypt the Authenticator with the profile-selected key/mode and return
/// upper-case hex.
pub fn build_authenticator(
    cfg: &HwctcConfig,
    input: &HwctcInput,
    token: &str,
) -> Result<String, String> {
    if cfg.key_source == "manual" && !input.stb_authenticator.trim().is_empty() {
        return Ok(input.stb_authenticator.trim().to_string());
    }
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let rnd = seed % 10_000_000;
    let plain = authenticator_plain(
        rnd,
        token,
        &input.account,
        &input.stb_id,
        &input.stb_ip,
        &input.stb_mac,
    );
    let raw_key = match cfg.key_source.as_str() {
        "fixed" => cfg.fixed_key.trim(),
        _ => input.password.as_str(),
    };
    if raw_key.is_empty() {
        return Err("HWCTC 密钥为空：请填写 IPTV 密码或在档案配置 fixed_key".into());
    }
    let encrypted = match cfg.key_mode.as_str() {
        "des8" => des_ecb_pkcs5_encrypt(&key8(raw_key), plain.as_bytes()),
        _ => des3_ecb_pkcs7_encrypt(&key24(raw_key), plain.as_bytes()),
    };
    Ok(hex_upper(&encrypted))
}

/// Extract `EncryptToken` from an `authLoginHWCTC.jsp` response.
pub fn extract_encrypt_token(html: &str) -> Option<String> {
    let idx = html.find("EncryptToken")?;
    let rest = &html[idx + "EncryptToken".len()..];
    let eq = rest.find('=')?;
    let after = rest[eq + 1..].trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body = &after[1..];
    let end = body.find(quote)?;
    let token = body[..end].trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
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
                value.push(chars[i]);
                i += 1;
            }
            value = value.trim().to_string();
        }
        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

/// Parse `CTCSetConfig('Channel', '...')` blocks into portal channel rows.
pub fn parse_channels(body: &str) -> Vec<HashMap<String, String>> {
    let mut rows = Vec::new();
    let mut rest = body;
    while let Some(pos) = rest.find("CTCSetConfig('Channel'") {
        let after = &rest[pos + "CTCSetConfig('Channel'".len()..];
        let after = after.trim_start();
        let after = after.strip_prefix(',').unwrap_or(after).trim_start();
        let Some(after) = after.strip_prefix('\'') else {
            rest = &after[..];
            continue;
        };
        let end = block_end(after).unwrap_or(after.len());
        let block = &after[..end];
        let attrs = parse_attrs(block);
        if attrs.contains_key("ChannelName") || attrs.contains_key("ChannelURL") {
            rows.push(attrs);
        }
        rest = &after[end..];
    }
    rows
}

fn build_client(input: &HwctcInput) -> Result<reqwest::Client, String> {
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

fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{}://{}", scheme, authority))
}

pub struct HwctcSession {
    client: reqwest::Client,
    cookies: Vec<(String, String)>,
    pub base_url: String,
    pub token: String,
    pub authenticator: String,
    pub notes: Vec<String>,
}

impl HwctcSession {
    fn cookie_header(&self) -> Option<HeaderValue> {
        cookie_header(&self.cookies)
    }

    async fn post_form(
        &mut self,
        url: &str,
        form: &[(&str, &str)],
    ) -> Result<(u16, String), String> {
        let mut req = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .form(form);
        if let Some(c) = self.cookie_header() {
            req = req.header(COOKIE, c);
        }
        let resp = req.send().await.map_err(|e| {
            format!(
                "请求 {} 失败：{}",
                url,
                crate::auth::describe_http_error(&e)
            )
        })?;
        let status = resp.status().as_u16();
        absorb_cookies(&mut self.cookies, resp.headers());
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取 {} 响应失败：{}", url, e))?;
        Ok((status, text))
    }

    /// Run the EDS redirect (when configured), authLogin, ValidAuthentication
    /// handshake and return a reusable session.
    pub async fn open(input: &HwctcInput) -> Result<Self, String> {
        if input.account.trim().is_empty() {
            return Err("IPTV 账号未填写".into());
        }
        if input.stb_mac.trim().is_empty() {
            return Err("STB MAC 未填写".into());
        }
        if input.stb_id.trim().is_empty() {
            return Err("STBID 未填写（接口的机顶盒序列号）".into());
        }
        let cfg = &input.config;
        let client = build_client(input)?;
        let mut notes = Vec::new();
        let mut base_url = cfg.base_url.trim().trim_end_matches('/').to_string();

        // Optional EDS entry -> 302 Location origin.
        if base_url.is_empty() {
            if cfg.eds_url.trim().is_empty() {
                return Err("HWCTC 档案未配置 base_url 或 eds_url".into());
            }
            let sep = if cfg.eds_url.contains('?') { '&' } else { '?' };
            let eds = format!(
                "{}{}UserID={}&Action=Login",
                cfg.eds_url.trim(),
                sep,
                input.account.trim()
            );
            let resp = client.get(&eds).send().await.map_err(|e| {
                format!("EDS 入口请求失败：{}", crate::auth::describe_http_error(&e))
            })?;
            let status = resp.status();
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            base_url = match loc.as_deref().and_then(origin_of) {
                Some(o) => o,
                None if status.is_redirection() => {
                    return Err(format!(
                        "EDS 302 跳转地址无法解析（HTTP {}）",
                        status.as_u16()
                    ))
                }
                None => {
                    let final_url = resp.url().as_str().to_string();
                    origin_of(&final_url).ok_or_else(|| {
                        format!(
                            "EDS 未返回跳转（HTTP {}），请检查账号或档案 eds_url",
                            status.as_u16()
                        )
                    })?
                }
            };
            notes.push(format!("EDS 跳转节点 {}", base_url));
        }

        let mut session = Self {
            client,
            cookies: Vec::new(),
            base_url,
            token: String::new(),
            authenticator: String::new(),
            notes,
        };

        // 1. authLogin -> EncryptToken.
        let login_url = HwctcConfig::join(&session.base_url, &cfg.auth_login_path);
        let (status, body) = session
            .post_form(&login_url, &[("UserID", input.account.trim()), ("VIP", "")])
            .await?;
        if status >= 400 {
            return Err(format!(
                "authLogin 失败（HTTP {}）：{}",
                status,
                snippet(&body)
            ));
        }
        let token = extract_encrypt_token(&body)
            .ok_or_else(|| format!("authLogin 未返回 EncryptToken：{}", snippet(&body)))?;
        session.token = token.clone();
        session.notes.push("已获取 EncryptToken".into());

        // 2. Compute Authenticator and submit ValidAuthentication.
        let authenticator = build_authenticator(cfg, input, &token)?;
        session.authenticator = authenticator.clone();
        let valid_url = HwctcConfig::join(&session.base_url, &cfg.valid_auth_path);
        let (status, body) = session
            .post_form(
                &valid_url,
                &[
                    ("UserID", input.account.trim()),
                    ("Lang", "1"),
                    ("SupportHD", "1"),
                    ("NetUserID", input.account.trim()),
                    ("DHCPUserID", input.account.trim()),
                    ("Authenticator", authenticator.as_str()),
                    ("userToken", token.as_str()),
                ],
            )
            .await?;
        if status >= 400 {
            return Err(format!(
                "ValidAuthentication 失败（HTTP {}）：{}",
                status,
                snippet(&body)
            ));
        }
        if body.contains("ERROR_ID") || body.contains("SessionTimeOut") {
            return Err(format!("认证被拒绝：{}", snippet(&body)));
        }
        if session.cookies.is_empty() && body.to_ascii_lowercase().contains("error") {
            return Err(format!("认证未建立会话：{}", snippet(&body)));
        }
        session.notes.push("ValidAuthentication 通过".into());
        Ok(session)
    }

    /// POST `getchannellistHWCTC.jsp` and parse the `CTCSetConfig` rows.
    pub async fn fetch_channels(
        &mut self,
        input: &HwctcInput,
    ) -> Result<Vec<HashMap<String, String>>, String> {
        let cfg = &input.config;
        let url = HwctcConfig::join(&self.base_url, &cfg.channel_list_path);
        let stb_type = if input.stb_type.trim().is_empty() {
            cfg.stb_type.as_str()
        } else {
            input.stb_type.trim()
        };
        let pppoe = input.account.trim();
        let token = self.token.clone();
        let (status, body) = self
            .post_form(
                &url,
                &[
                    ("conntype", cfg.conntype.as_str()),
                    ("UserToken", token.as_str()),
                    ("tempKey", ""),
                    ("stbid", input.stb_id.trim()),
                    ("stbType", stb_type),
                    ("SupportHD", "1"),
                    ("UserID", input.account.trim()),
                    ("Lang", "1"),
                    ("IsSmartStb", "0"),
                    ("pppoe", pppoe),
                ],
            )
            .await?;
        if status >= 400 {
            return Err(format!(
                "频道清单请求失败（HTTP {}）：{}",
                status,
                snippet(&body)
            ));
        }
        let rows = parse_channels(&body);
        if rows.is_empty() {
            return Err(format!(
                "未解析到 CTCSetConfig('Channel') 频道（HTTP {}，{} 字节）：{}",
                status,
                body.len(),
                snippet(&body)
            ));
        }
        Ok(rows)
    }
}

fn snippet(body: &str) -> String {
    let s: String = body.chars().take(200).collect();
    s.replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_encrypt_token_from_script() {
        let html = r#"<script>var EncryptToken = "ABCDEF0123456789";</script>"#;
        assert_eq!(
            extract_encrypt_token(html).as_deref(),
            Some("ABCDEF0123456789")
        );
        assert_eq!(extract_encrypt_token("no token here"), None);
    }

    #[test]
    fn builds_authenticator_plaintext() {
        let p = authenticator_plain(
            42,
            "TOK",
            "user@itv",
            "STBID",
            "10.0.0.2",
            "AA:BB:CC:DD:EE:FF",
        );
        assert_eq!(p, "42$TOK$user@itv$STBID$10.0.0.2$AA:BB:CC:DD:EE:FF$$CTC");
    }

    #[test]
    fn authenticator_is_hex_block_aligned_for_both_modes() {
        let base = HwctcInput {
            account: "u".into(),
            password: "123456".into(),
            stb_mac: "AA:BB:CC:DD:EE:FF".into(),
            stb_id: "0123456789ABCDEF0123456789ABCDEF".into(),
            stb_ip: "10.0.0.2".into(),
            stb_authenticator: String::new(),
            stb_type: String::new(),
            bind_interface: String::new(),
            dns_server: String::new(),
            headers: String::new(),
            timeout_secs: 10,
            config: HwctcConfig::default(),
        };
        let a = build_authenticator(&base.config, &base, "TOK").unwrap();
        assert!(a.len() % 16 == 0 && a.chars().all(|c| c.is_ascii_hexdigit()));
        let mut cfg = base.config.clone();
        cfg.key_mode = "des8".into();
        cfg.key_source = "fixed".into();
        cfg.fixed_key = "04260600".into();
        let b = build_authenticator(&cfg, &base, "TOK").unwrap();
        assert!(b.len() % 16 == 0 && b.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn parses_ctc_set_config_channels() {
        let html = r#"<script>Authentication.CTCSetConfig('Channel','ChannelID="001",ChannelName="CCTV-1高清",UserChannelID="1",ChannelURL="igmp://239.1.1.1:5140",TimeShift="1",TimeShiftLength="604800"');</script>"#;
        let rows = parse_channels(html);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ChannelName"], "CCTV-1高清");
        assert_eq!(rows[0]["ChannelURL"], "igmp://239.1.1.1:5140");
    }
}
