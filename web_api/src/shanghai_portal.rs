//! Shanghai Telecom SMG/4K portal adapter (`auth_kind = zte_sh_smg`).
//!
//! Two-stage handshake: `iptv3a/4kLogAuth.do -> ottauth` (AES-128-ECB JSON
//! Authenticator) produces a `UserToken`; the `iptvepg` stage then signs the
//! token with the embedded RSA private key (`stbinfo`) to obtain
//! `SessionID/IpPort/framecode` and the EPG base URL.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, SET_COOKIE};
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Pkcs1v15Sign, RsaPrivateKey};
use serde_json::Value;

use crate::auth::md5_digest;
use crate::fetch_http::{FetchPolicy, ProxyMode, RedirectMode};

#[derive(Debug, Clone)]
pub struct ShanghaiPortalConfig {
    pub auth_host: String,
    pub log_auth_path: String,
    pub ott_auth_path: String,
    pub epg_index_path: String,
    pub epg_portal_auth_path: String,
    pub channel_ajax_path: String,
    pub channel_cate_id: String,
    pub stb_type: String,
    pub ua: String,
    pub aes_key_plain: String,
    pub magic_code: String,
    pub update_time: String,
    pub token_insert_index: usize,
    pub token_insert_str: String,
    pub rsa_private_key_pem: String,
    pub epg_window_past_days: u32,
    pub epg_window_future_days: u32,
    pub epg_page_limit: u32,
    pub epg_request_delay_ms: u64,
}

impl Default for ShanghaiPortalConfig {
    fn default() -> Self {
        Self {
            auth_host: "222.68.208.73:7001".into(),
            log_auth_path: "/iptv3a/4kLogAuth.do".into(),
            ott_auth_path: "/iptv3a/ottauth".into(),
            epg_index_path: "/iptvepg/function/index.jsp".into(),
            epg_portal_auth_path: "/iptvepg/function/funcportalauth.jsp".into(),
            channel_ajax_path: "/function/ajax/epg7getChannelByAjax.jsp".into(),
            channel_cate_id: "000406".into(),
            stb_type: "B860A".into(),
            ua: "webkit;Resolution(PAL,720P,1080P,2106P,4K)".into(),
            aes_key_plain: "123456".into(),
            magic_code: "CTC".into(),
            update_time: "20230301175307".into(),
            token_insert_index: 7,
            token_insert_str: "37AE".into(),
            rsa_private_key_pem: String::new(),
            epg_window_past_days: 7,
            epg_window_future_days: 3,
            epg_page_limit: 2000,
            epg_request_delay_ms: 500,
        }
    }
}

impl ShanghaiPortalConfig {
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
            auth_host: s("auth_host").unwrap_or(d.auth_host),
            log_auth_path: s("log_auth_path").unwrap_or(d.log_auth_path),
            ott_auth_path: s("ott_auth_path").unwrap_or(d.ott_auth_path),
            epg_index_path: s("epg_index_path").unwrap_or(d.epg_index_path),
            epg_portal_auth_path: s("epg_portal_auth_path").unwrap_or(d.epg_portal_auth_path),
            channel_ajax_path: s("channel_ajax_path").unwrap_or(d.channel_ajax_path),
            channel_cate_id: s("channel_cate_id").unwrap_or(d.channel_cate_id),
            stb_type: s("stb_type").unwrap_or(d.stb_type),
            ua: s("ua").unwrap_or(d.ua),
            aes_key_plain: s("aes_key_plain").unwrap_or(d.aes_key_plain),
            magic_code: s("magic_code").unwrap_or(d.magic_code),
            update_time: s("update_time").unwrap_or(d.update_time),
            token_insert_index: v
                .get("token_insert_index")
                .and_then(|x| x.as_u64())
                .map(|n| n.min(64) as usize)
                .unwrap_or(d.token_insert_index),
            token_insert_str: s("token_insert_str").unwrap_or(d.token_insert_str),
            rsa_private_key_pem: s("rsa_private_key_pem").unwrap_or(d.rsa_private_key_pem),
            epg_window_past_days: v
                .get("epg_window_past_days")
                .and_then(|x| x.as_u64())
                .map(|n| n.clamp(1, 7) as u32)
                .unwrap_or(d.epg_window_past_days),
            epg_window_future_days: v
                .get("epg_window_future_days")
                .and_then(|x| x.as_u64())
                .map(|n| n.clamp(0, 7) as u32)
                .unwrap_or(d.epg_window_future_days),
            epg_page_limit: v
                .get("epg_page_limit")
                .and_then(|x| x.as_u64())
                .map(|n| n.clamp(100, 5000) as u32)
                .unwrap_or(d.epg_page_limit),
            epg_request_delay_ms: v
                .get("epg_request_delay_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(d.epg_request_delay_ms),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShanghaiInput {
    pub account: String,
    pub stb_mac: String,
    pub stb_sn: String,
    pub stb_ip: String,
    pub stb_type: String,
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: ShanghaiPortalConfig,
}

// ---------------------------------------------------------------------------
// Crypto primitives: AES-128-ECB/PKCS5, token insertion, RSA PKCS#1 v1.5 sign
// ---------------------------------------------------------------------------

const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

fn xtime(x: u8) -> u8 {
    (x << 1) ^ if x & 0x80 != 0 { 0x1b } else { 0 }
}

fn expand_key(key: &[u8; 16]) -> [u8; 176] {
    let mut w = [0u8; 176];
    w[..16].copy_from_slice(key);
    let mut rcon = 1u8;
    let mut i = 16;
    while i < 176 {
        let mut t = [w[i - 4], w[i - 3], w[i - 2], w[i - 1]];
        if i % 16 == 0 {
            t = [SBOX[t[1] as usize] ^ rcon, SBOX[t[2] as usize], SBOX[t[3] as usize], SBOX[t[0] as usize]];
            rcon = xtime(rcon);
        }
        for j in 0..4 {
            w[i + j] = w[i - 16 + j] ^ t[j];
        }
        i += 4;
    }
    w
}

fn aes_encrypt_block(block: &mut [u8; 16], round_keys: &[u8; 176]) {
    for i in 0..16 {
        block[i] ^= round_keys[i];
    }
    for round in 1..=10 {
        for i in 0..16 {
            block[i] = SBOX[block[i] as usize];
        }
        // ShiftRows (state is column-major)
        let s = *block;
        for c in 0..4 {
            for r in 0..4 {
                block[c * 4 + r] = s[((c + r) % 4) * 4 + r];
            }
        }
        if round != 10 {
            for c in 0..4 {
                let a = [block[c * 4], block[c * 4 + 1], block[c * 4 + 2], block[c * 4 + 3]];
                let x = a[0] ^ a[1] ^ a[2] ^ a[3];
                for r in 0..4 {
                    block[c * 4 + r] = a[r] ^ x ^ xtime(a[r] ^ a[(r + 1) % 4]);
                }
            }
        }
        let base = round * 16;
        for i in 0..16 {
            block[i] ^= round_keys[base + i];
        }
    }
}

pub fn aes128_ecb_pkcs5_encrypt(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let rk = expand_key(key);
    let mut padded = data.to_vec();
    let pad = 16 - (padded.len() % 16);
    padded.extend(std::iter::repeat(pad as u8).take(pad));
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        aes_encrypt_block(&mut block, &rk);
        out.extend_from_slice(&block);
    }
    out
}

fn hex_lower(data: &[u8]) -> String {
    data.iter().map(|b| format!("{:02x}", b)).collect()
}

/// AES-128-ECB/PKCS5 hex (lower-case), key = MD5(aes_key_plain).
pub fn encrypt_authenticator_json(json: &str, key_plain: &str) -> String {
    let key = md5_digest(key_plain.as_bytes());
    hex_lower(&aes128_ecb_pkcs5_encrypt(&key, json.as_bytes()))
}

/// Insert the platform marker into the UserToken before RSA signing.
pub fn insert_token_marker(token: &str, index: usize, marker: &str) -> String {
    if token.len() <= index {
        return String::new();
    }
    format!("{}{}{}", &token[..index], marker, &token[index..])
}

/// RSA PKCS#1 v1.5 raw sign (`SignPKCS1v15` with hash=0), upper-case hex.
pub fn rsa_sign_hex(data: &str, pem: &str) -> Result<String, String> {
    let key = RsaPrivateKey::from_pkcs8_pem(pem.trim())
        .map_err(|e| format!("上海 RSA 私钥解析失败：{}", e))?;
    let sig = key
        .sign(Pkcs1v15Sign::new_unprefixed(), data.as_bytes())
        .map_err(|e| format!("上海 RSA 签名失败：{}", e))?;
    Ok(sig.iter().map(|b| format!("{:02X}", b)).collect())
}

fn format_stb_ip(ip: &str) -> String {
    ip.trim()
        .split('.')
        .map(|p| format!("{:0>3}", p.trim()))
        .collect::<Vec<_>>()
        .join(",")
}

fn build_authenticator_json(input: &ShanghaiInput, token: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let random = format!("{:08}", nanos % 100_000_000);
    let esc = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    format!(
        "{{\"Randon\":{},\"EncryToken\":{},\"UserID\":{},\"SN\":{},\"IP\":{},\"MAC\":{},\"MagicCode\":{},\"UpdateTime\":{}}}",
        esc(&random),
        esc(token),
        esc(&input.account),
        esc(&input.stb_sn),
        esc(&format_stb_ip(&input.stb_ip)),
        esc(&input.stb_mac),
        esc(&input.config.magic_code),
        esc(&input.config.update_time),
    )
}

// ---------------------------------------------------------------------------
// Lightweight HTML / JS parsing (no JS VM)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct HtmlForm {
    pub action: String,
    pub method: String,
    pub fields: Vec<(String, String)>,
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{}=", name.to_ascii_lowercase());
    let mut start = 0;
    while let Some(pos) = lower[start..].find(&key) {
        let abs = start + pos;
        let boundary_ok = abs == 0
            || matches!(lower.as_bytes()[abs - 1], b' ' | b'\t' | b'\n' | b'\r');
        if boundary_ok {
            let rest = &tag[abs + key.len()..];
            let rest = rest.trim_start();
            if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let inner = &rest[1..];
                if let Some(end) = inner.find(q) {
                    return Some(html_unescape(&inner[..end]));
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                return Some(html_unescape(&rest[..end]));
            }
        }
        start = abs + key.len();
    }
    None
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// Extract the first `<form>` (optionally matching an id) and its inputs.
pub fn parse_form(html: &str, form_id: Option<&str>) -> Option<HtmlForm> {
    let lower = html.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(pos) = lower[search..].find("<form") {
        let start = search + pos;
        let end = lower[start..].find('>').map(|p| start + p + 1)?;
        let tag = &html[start..end];
        let id_ok = form_id
            .map(|want| attr_value(tag, "id").map(|v| v.eq_ignore_ascii_case(want)).unwrap_or(false))
            .unwrap_or(true);
        let close = lower[end..]
            .find("</form>")
            .map(|p| end + p)
            .unwrap_or(html.len());
        if id_ok {
            let mut form = HtmlForm {
                action: attr_value(tag, "action").unwrap_or_default(),
                method: attr_value(tag, "method").unwrap_or_else(|| "get".into()),
                fields: Vec::new(),
            };
            let body = &html[end..close];
            let body_lower = body.to_ascii_lowercase();
            let mut p = 0usize;
            while let Some(i) = body_lower[p..].find("<input") {
                let s = p + i;
                let e = body_lower[s..].find('>').map(|x| s + x + 1).unwrap_or(body.len());
                let tag = &body[s..e];
                if let Some(name) = attr_value(tag, "name") {
                    if !name.is_empty() {
                        form.fields
                            .push((name, attr_value(tag, "value").unwrap_or_default()));
                    }
                }
                p = e;
            }
            return Some(form);
        }
        search = end;
    }
    None
}

pub fn extract_var(html: &str, name: &str) -> Option<String> {
    for prefix in [
        format!("var {}=", name),
        format!("var {} =", name),
        format!("let {}=", name),
        format!("let {} =", name),
    ] {
        if let Some(pos) = html.find(&prefix) {
            let rest = html[pos + prefix.len()..].trim_start();
            let quote = rest.chars().next()?;
            if quote == '"' || quote == '\'' {
                let inner = &rest[1..];
                let end = inner.find(quote)?;
                return Some(inner[..end].to_string());
            }
        }
    }
    None
}

pub fn extract_js_redirect(html: &str) -> Option<String> {
    for marker in ["top.document.location", "document.location", "window.location"] {
        if let Some(pos) = html.find(marker) {
            let rest = &html[pos + marker.len()..];
            let eq = rest.find('=')?;
            let after = rest[eq + 1..].trim_start();
            let quote = after.chars().next()?;
            if quote == '\'' || quote == '"' {
                let inner = &after[1..];
                let end = inner.find(quote)?;
                return Some(inner[..end].to_string());
            }
        }
    }
    None
}

/// Parse `jsSetConfig('Key', 'Value')` assignments from script tags.
pub fn parse_js_set_config(html: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = html;
    while let Some(pos) = rest.find("jsSetConfig(") {
        let after = &rest[pos + "jsSetConfig(".len()..];
        let Some(comma) = after.find(',') else { break };
        let key_part = after[..comma].trim().trim_matches(|c| c == '\'' || c == '"');
        let after_comma = after[comma + 1..].trim_start();
        let quote = match after_comma.chars().next() {
            Some(c @ ('\'' | '"')) => c,
            _ => {
                rest = &after[comma + 1..];
                continue;
            }
        };
        let inner = &after_comma[1..];
        let Some(end) = inner.find(quote) else { break };
        let value = &inner[..end];
        if !key_part.is_empty() {
            out.insert(key_part.to_string(), value.to_string());
        }
        rest = &inner[end + 1..];
    }
    out
}

/// Parse the JS `channelArray = ["...", "..."]` rows from the ottauth page.
pub fn parse_channel_array(html: &str) -> Vec<HashMap<String, String>> {
    let Some(pos) = html.find("channelArray") else {
        return Vec::new();
    };
    let rest = &html[pos..];
    let Some(eq) = rest.find('=') else { return Vec::new() };
    let arr = &rest[eq + 1..];
    let Some(open) = arr.find('[') else { return Vec::new() };
    let Some(close) = arr[open..].find(']') else { return Vec::new() };
    let body = &arr[open + 1..open + close];
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut push = |s: &str| {
        let t = s.trim();
        if t.is_empty() {
            return;
        }
        let mut row = HashMap::new();
        for part in split_fields(t) {
            if let Some((k, v)) = part.split_once('=') {
                row.insert(
                    k.trim().trim_matches(|c| c == '\'' || c == '"').to_string(),
                    v.trim().trim_matches(|c| c == '\'' || c == '"').to_string(),
                );
            }
        }
        if !row.is_empty() {
            rows.push(row);
        }
    };
    for ch in body.chars() {
        if escape {
            if ch == '"' || ch == '\'' || ch == '\\' {
                cur.push(ch);
            } else {
                cur.push('\\');
                cur.push(ch);
            }
            escape = false;
            continue;
        }
        if ch == '\\' {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                push(&cur);
                cur.clear();
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            cur.clear();
        }
    }
    rows
}

fn split_fields(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in body.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == ',' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

fn build_client(input: &ShanghaiInput) -> Result<reqwest::Client, String> {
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

pub struct ShanghaiSession {
    client: reqwest::Client,
    cookies: Vec<(String, String)>,
    pub config: ShanghaiPortalConfig,
    pub epg_base: String,
    pub channel_array: Vec<HashMap<String, String>>,
    pub user_token: String,
}

impl ShanghaiSession {
    pub async fn open(input: &ShanghaiInput) -> Result<Self, String> {
        let client = build_client(input)?;
        let mut session = Self {
            client,
            cookies: Vec::new(),
            config: input.config.clone(),
            epg_base: String::new(),
            channel_array: Vec::new(),
            user_token: String::new(),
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

    fn allowed_host(&self, url: &str) -> bool {
        let host = url
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
            .unwrap_or("");
        if host.eq_ignore_ascii_case(&self.config.auth_host) {
            return true;
        }
        // Private-network EPG nodes are allowed (10.x / 192.168.x / 172.16-31.x).
        let h = host.split(':').next().unwrap_or("");
        let parts: Vec<u8> = h.split('.').filter_map(|p| p.parse().ok()).collect();
        parts.len() == 4
            && (parts[0] == 10
                || (parts[0] == 192 && parts[1] == 168)
                || (parts[0] == 172 && (16..=31).contains(&parts[1])))
    }

    fn base(&self, path: &str) -> String {
        format!("http://{}{}", self.config.auth_host, path)
    }

    pub async fn login(&mut self, input: &ShanghaiInput) -> Result<(), String> {
        self.cookies.clear();
        let pre = format!(
            "{}?Action=Login&UserID={}&SN={}&Type=iptv4k&Mode=MENU.SMG-4K&FCCSupport=1",
            self.base(&self.config.log_auth_path),
            urlencode(&input.account),
            urlencode(&input.stb_sn)
        );
        let resp = self
            .request(reqwest::Method::GET, &pre)
            .send()
            .await
            .map_err(|e| format!("上海预认证请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海预认证返回 HTTP {}", resp.status().as_u16()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let form = parse_form(&html, None).ok_or_else(|| "上海预认证页面未找到表单".to_string())?;
        if !form.action.is_empty() && !self.allowed_host(&form.action) {
            return Err("上海预认证表单跳转地址不在允许的专网范围内".into());
        }
        let action = if form.action.is_empty() { pre.clone() } else { form.action };
        let resp = self
            .request(reqwest::Method::POST, &action)
            .form(&form.fields)
            .send()
            .await
            .map_err(|e| format!("上海二次 4KLogAuth 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海二次 4KLogAuth 返回 HTTP {}", resp.status().as_u16()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let token = extract_var(&html, "encrytoken")
            .ok_or_else(|| "上海认证页面缺少 encrytoken".to_string())?;
        let auth_json = build_authenticator_json(input, &token);
        let authenticator = encrypt_authenticator_json(&auth_json, &input.config.aes_key_plain);
        let ott_url = if action.contains("/iptv3a/") {
            let base = action.split("/iptv3a/").next().unwrap_or("").to_string();
            format!("{}{}", base, self.config.ott_auth_path)
        } else {
            self.base(&self.config.ott_auth_path)
        };
        if !self.allowed_host(&ott_url) {
            return Err("上海 OTT 认证地址不在允许的专网范围内".into());
        }
        let resp = self
            .request(reqwest::Method::POST, &ott_url)
            .form(&[
                ("authenticator", authenticator.as_str()),
                ("userid", input.account.as_str()),
                ("stbid", input.stb_sn.as_str()),
                ("mode", "MENU.SMG"),
                ("modeurl", ""),
                ("miniplatform", ""),
                ("fccsupport", ""),
            ])
            .send()
            .await
            .map_err(|e| format!("上海 ottauth 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海 ottauth 返回 HTTP {}", resp.status().as_u16()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        self.user_token = extract_var(&html, "usertoken")
            .ok_or_else(|| "上海 ottauth 响应缺少 usertoken".to_string())?;
        self.channel_array = parse_channel_array(&html);
        let epg_form = parse_form(&html, Some("epgform"))
            .or_else(|| parse_form(&html, None))
            .ok_or_else(|| "上海 ottauth 响应缺少 epgform".to_string())?;
        let epg_index_url = if epg_form.action.is_empty() {
            format!("http://{}{}", self.config.auth_host, self.config.epg_index_path)
        } else {
            epg_form.action.clone()
        };
        if !self.allowed_host(&epg_index_url) {
            return Err("上海 EPG 索引地址不在允许的专网范围内".into());
        }
        let resp = self
            .request(reqwest::Method::POST, &epg_index_url)
            .form(&epg_form.fields)
            .send()
            .await
            .map_err(|e| format!("上海 EPG index 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海 EPG index 返回 HTTP {}", resp.status().as_u16()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let lb_url = extract_js_redirect(&html)
            .ok_or_else(|| "上海 EPG index 响应缺少负载均衡跳转".to_string())?;
        if !self.allowed_host(&lb_url) {
            return Err("上海 EPG 负载均衡地址不在允许的专网范围内".into());
        }
        let resp = self
            .request(reqwest::Method::GET, &lb_url)
            .send()
            .await
            .map_err(|e| format!("上海 EPG 负载均衡请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let mut portal_form = parse_form(&html, None)
            .ok_or_else(|| "上海 EPG 页面未找到门户鉴权表单".to_string())?;
        let token = portal_form
            .fields
            .iter()
            .find(|(k, _)| k == "UserToken")
            .map(|(_, v)| v.clone())
            .or_else(|| extract_var(&html, "usertoken"))
            .unwrap_or_else(|| self.user_token.clone());
        let marked = insert_token_marker(
            &token,
            self.config.token_insert_index,
            &self.config.token_insert_str,
        );
        if marked.is_empty() {
            return Err("上海 UserToken 为空或格式无效".into());
        }
        let pem = if input.config.rsa_private_key_pem.trim().is_empty() {
            return Err("上海档案缺少 rsa_private_key_pem 配置".into());
        } else {
            input.config.rsa_private_key_pem.clone()
        };
        let stbinfo = rsa_sign_hex(&marked, &pem)?;
        let stbtype = if input.stb_type.trim().is_empty() {
            self.config.stb_type.clone()
        } else {
            input.stb_type.trim().to_string()
        };
        let portal_url = if portal_form.action.is_empty() {
            format!("http://{}{}", self.config.auth_host, self.config.epg_portal_auth_path)
        } else {
            portal_form.action.clone()
        };
        if !self.allowed_host(&portal_url) {
            return Err("上海 EPG 门户鉴权地址不在允许的专网范围内".into());
        }
        portal_form.fields.retain(|(k, _)| k != "stbinfo" && k != "stbtype");
        portal_form.fields.push(("stbinfo".into(), stbinfo));
        portal_form.fields.push(("stbtype".into(), stbtype));
        let resp = self
            .request(reqwest::Method::POST, &portal_url)
            .form(&portal_form.fields)
            .send()
            .await
            .map_err(|e| format!("上海门户鉴权请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海门户鉴权返回 HTTP {}", resp.status().as_u16()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let cfg_map = parse_js_set_config(&html);
        let ip_port = cfg_map
            .get("IpPort")
            .cloned()
            .ok_or_else(|| "上海门户鉴权响应缺少 IpPort".to_string())?;
        let framecode = cfg_map
            .get("framecode")
            .cloned()
            .ok_or_else(|| "上海门户鉴权响应缺少 framecode".to_string())?;
        let session_id = cfg_map
            .get("SessionID")
            .cloned()
            .ok_or_else(|| "上海门户鉴权响应缺少 SessionID".to_string())?;
        self.epg_base = format!("http://{}/iptvepg/{}", ip_port, framecode);
        if let Some(slot) = self.cookies.iter_mut().find(|(k, _)| k == "JSESSIONID") {
            slot.1 = session_id.clone();
        } else {
            self.cookies.push(("JSESSIONID".into(), session_id));
        }
        let portal_url = format!("{}/portal.jsp", self.epg_base);
        let _ = self.request(reqwest::Method::GET, &portal_url).send().await;
        Ok(())
    }

    async fn check_session(&mut self, input: &ShanghaiInput) -> Result<(), String> {
        let url = format!("{}/service/auth/AuthByAjax.jsp?action=auth", self.epg_base);
        let resp = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .map_err(|e| format!("上海会话检查失败：{}", e))?;
        let is_json = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_ascii_lowercase().contains("json"))
            .unwrap_or(false);
        if !resp.status().is_success() || !is_json {
            self.login(input).await?;
        }
        Ok(())
    }

    async fn post_ajax(
        &mut self,
        input: &ShanghaiInput,
        params: &[(&str, &str)],
    ) -> Result<Value, String> {
        self.check_session(input).await?;
        let url = format!("{}{}", self.epg_base, self.config.channel_ajax_path);
        let resp = self
            .request(reqwest::Method::POST, &url)
            .form(params)
            .send()
            .await
            .map_err(|e| format!("上海 AJAX 请求失败：{}", e))?;
        absorb_cookies(&mut self.cookies, resp.headers());
        if !resp.status().is_success() {
            return Err(format!("上海 AJAX 返回 HTTP {}", resp.status().as_u16()));
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        serde_json::from_str::<Value>(&text)
            .map_err(|_| "上海 AJAX 响应不是合法 JSON（会话可能已失效）".to_string())
    }

    pub async fn fetch_channels(
        &mut self,
        input: &ShanghaiInput,
    ) -> Result<Vec<HashMap<String, String>>, String> {
        let cate = self.config.channel_cate_id.clone();
        let resp = self
            .post_ajax(
                input,
                &[("action", "getChannelList"), ("cateID", cate.as_str())],
            )
            .await?;
        let data = resp
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        let by_mix: HashMap<String, &HashMap<String, String>> = self
            .channel_array
            .iter()
            .filter_map(|row| {
                row.get("UserChannelID")
                    .map(|k| (k.trim().to_string(), row))
            })
            .collect();
        let mut out = Vec::new();
        for info in data {
            let mix_no = info
                .get("mixNo")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let name = info
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() && mix_no.is_empty() {
                continue;
            }
            let mut row = HashMap::new();
            let base = by_mix.get(&mix_no).copied();
            let url = base
                .and_then(|r| r.get("ChannelURL"))
                .cloned()
                .unwrap_or_default();
            if url.trim().is_empty() {
                continue;
            }
            row.insert("ChannelID".into(), info.get("code").and_then(|v| v.as_str()).unwrap_or("").to_string());
            row.insert("ChID".into(), info.get("ID").and_then(|v| v.as_str()).unwrap_or("").to_string());
            row.insert("ChannelName".into(), name);
            row.insert("UserChannelID".into(), mix_no);
            row.insert("ChannelURL".into(), url);
            if let Some(r) = base {
                for key in ["TimeShift", "ChannelSDP", "TimeShiftURL", "ChannelFCCIP", "ChannelFCCPort", "ChannelType"] {
                    if let Some(v) = r.get(key) {
                        row.insert(key.to_string(), v.clone());
                    }
                }
            }
            if let Some(ts) = info.get("tsTime").and_then(|v| v.as_i64()) {
                if ts > 0 && !row.contains_key("TimeShiftLength") {
                    row.insert("TimeShiftLength".into(), ts.to_string());
                }
            }
            out.push(row);
        }
        // Fall back to the ottauth channelArray when the AJAX list is empty.
        if out.is_empty() {
            for r in &self.channel_array {
                let url = r.get("ChannelURL").cloned().unwrap_or_default();
                if url.trim().is_empty() {
                    continue;
                }
                let mut row = r.clone();
                row.entry("ChannelName".into()).or_insert_with(|| {
                    r.get("ChannelID").cloned().unwrap_or_default()
                });
                out.push(row);
            }
        }
        if out.is_empty() {
            return Err("上海专网未返回有效频道列表".into());
        }
        Ok(out)
    }

    pub async fn fetch_programs(
        &mut self,
        input: &ShanghaiInput,
    ) -> Result<Vec<(String, Vec<(String, i64, i64)>)>, String> {
        let channels = self.fetch_channels(input).await?;
        let limit = self.config.epg_page_limit.to_string();
        let delay_ms = self.config.epg_request_delay_ms;
        let now = chrono::Utc::now().timestamp_millis();
        let start_ms = now - (self.config.epg_window_past_days as i64) * 86_400_000;
        let end_ms = now + (self.config.epg_window_future_days as i64) * 86_400_000;
        let mut out = Vec::new();
        let mut errors = 0usize;
        for ch in &channels {
            let name = ch.get("ChannelName").cloned().unwrap_or_default();
            let code = ch.get("ChannelID").cloned().unwrap_or_default();
            let chid = ch.get("ChID").cloned().unwrap_or_default();
            if name.is_empty() || code.is_empty() || chid.is_empty() {
                continue;
            }
            let start_s = start_ms.to_string();
            let end_s = end_ms.to_string();
            let resp = match self
                .post_ajax(
                    input,
                    &[
                        ("action", "getChannelProg"),
                        ("code", code.as_str()),
                        ("channelID", chid.as_str()),
                        ("startTime", start_s.as_str()),
                        ("endTime", end_s.as_str()),
                        ("offset", "0"),
                        ("limit", limit.as_str()),
                    ],
                )
                .await
            {
                Ok(v) => v,
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            let rows = resp
                .get("data")
                .and_then(|d| d.as_array())
                .cloned()
                .unwrap_or_default();
            let mut progs = Vec::new();
            for row in rows {
                let title = row.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                let st = row.get("startTime").and_then(|v| v.as_i64()).unwrap_or(0);
                let en = row.get("endTime").and_then(|v| v.as_i64()).unwrap_or(0);
                if title.is_empty() || st <= 0 || en <= st {
                    continue;
                }
                progs.push((title.to_string(), st / 1000, en / 1000));
            }
            if !progs.is_empty() {
                out.push((name, progs));
            }
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        if out.is_empty() {
            return Err(format!("上海运营商 EPG 未返回节目（失败 {} 次）", errors));
        }
        Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes128_ecb_matches_known_vector() {
        let key: [u8; 16] = [
            0x00,0x01,0x02,0x03,0x04,0x05,0x06,0x07,0x08,0x09,0x0a,0x0b,0x0c,0x0d,0x0e,0x0f,
        ];
        let mut block: [u8; 16] = [
            0x00,0x11,0x22,0x33,0x44,0x55,0x66,0x77,0x88,0x99,0xaa,0xbb,0xcc,0xdd,0xee,0xff,
        ];
        let rk = expand_key(&key);
        aes_encrypt_block(&mut block, &rk);
        assert_eq!(hex_lower(&block), "69c4e0d86a7b0430d8cdb78070b4c55a");
    }

    #[test]
    fn token_marker_and_auth_json() {
        assert_eq!(insert_token_marker("12345678@etv1***abc", 7, "37AE"), "123456737AE8@etv1***abc");
        let input = ShanghaiInput {
            account: "12345678@etv1".into(),
            stb_mac: "AA:BB:CC:DD:EE:FF".into(),
            stb_sn: "00030000000000000000000001".into(),
            stb_ip: "22.77.0.1".into(),
            stb_type: String::new(),
            bind_interface: String::new(),
            dns_server: String::new(),
            headers: String::new(),
            timeout_secs: 10,
            config: ShanghaiPortalConfig::default(),
        };
        let json = build_authenticator_json(&input, "token");
        assert!(json.contains("\"Randon\":"));
        assert!(json.contains("\"IP\":\"022,077,000,001\""));
        assert!(json.contains("\"MagicCode\":\"CTC\""));
        assert!(json.contains("\"UpdateTime\":\"20230301175307\""));
        let enc = encrypt_authenticator_json(&json, "123456");
        assert_eq!(enc.len() % 32, 0);
        assert!(enc.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn parses_forms_js_vars_and_channels() {
        let html = r#"<script>var encrytoken="abc123";</script><form id="epgform" action="http://10.0.0.1:8084/iptvepg/function/index.jsp" method="post"><input name="UserToken" value="tok" /><input name="Action" value="Login"></form>"#;
        assert_eq!(extract_var(html, "encrytoken").as_deref(), Some("abc123"));
        let f = parse_form(html, Some("epgform")).unwrap();
        assert_eq!(f.method, "post");
        assert_eq!(f.fields.len(), 2);
        let js = r#"<script>jsSetConfig('SessionID','S1');jsSetConfig('IpPort','10.0.0.1:8084');jsSetConfig('framecode','frame1413');</script>"#;
        let m = parse_js_set_config(js);
        assert_eq!(m.get("SessionID").map(String::as_str), Some("S1"));
        let arr = r#"var channelArray=["ChannelID=\"1\",ChannelName=\"CCTV1\",UserChannelID=\"1\",ChannelURL=\"rtp://239.1.1.1:5140\""];"#;
        let rows = parse_channel_array(arr);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ChannelName"], "CCTV1");
    }
}
