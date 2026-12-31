//! Operator EDS/OAuth authentication for the IPTV interface capture.
//!
//! China Telecom (CTC) IPTV portals do not expose the account channel inventory
//! directly: the channel list page is only served after a scripted handshake
//! that binds the session to an STB identity. Guangdong Telecom is the reference
//! implementation, other CTC provinces use the same shape:
//!
//! 1. `GET {eds}?UserID=<account>&Action=Login` → 302 whose `Location` names the
//!    EPG node (`http://<ip>:8082/EPG/jsp/AuthenticationURL?...`); that origin
//!    becomes the base URL for every later step.
//! 2. `GET {base}/EPG/oauth/v2/authorize?response_type=EncryToken` → JSON with
//!    the one-time `EncryToken`.
//! 3. `GET {base}/EPG/oauth/v2/token` with `authinfo` = DES-3/ECB/PKCS#7 of
//!    `rnd$token$account$$$mac$$CTC` (32 hex chars of `md5(password)` taken as
//!    a 24-byte ASCII key) → account/session cookies (`JSESSIONID`, `EPGIP_PORT`).
//! 4. `POST {base}/EPG/jsp/getchannellistHWCTC.jsp` with those cookies → HTML
//!    page carrying one `Authentication.CTCSetConfig('Channel', …)` block per
//!    channel (`ChannelID`, `ChannelURL`, `ChannelName`, timeshift attributes).
//!
//! The whole chain is plain HTTP, so DES-3 is the only crypto primitive needed.
//! The cookie jar is handled by hand because the portal relies on its own
//! `JSESSIONID`/`EPGIP_PORT` pairs and `reqwest`'s cookie store is feature-gated.
//!
//! The returned page is parsed by `iptv_interface::parse_portal_channels`, i.e.
//! exactly like a portal page fetched through the plain (no-auth) mode.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use reqwest::redirect::Policy;

/// Guangdong Telecom EDS entry point used when the interface leaves it empty.
pub const DEFAULT_EDS_URL: &str = "http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL";

/// Portal UA the settop box sends; some portal nodes reject empty/bot UAs.
const PORTAL_UA: &str =
    "Mozilla/5.0 (X11; U; Linux i686; en-US) AppleWebKit/534.0 (KHTML, like Gecko)";

/// One operator handshake configuration (built from an `iptv_interfaces` row).
#[derive(Debug, Clone, Default)]
pub struct EdsAuthConfig {
    /// EDS entry URL; `DEFAULT_EDS_URL` when the interface keeps it empty.
    pub eds_url: String,
    pub account: String,
    pub password: String,
    /// STB MAC exactly as the portal knows it (`50:01:6B:DC:AB:7E`).
    pub stb_mac: String,
    /// Linux egress interface for portal traffic (`pppoe-IPTV` when the portal is
    /// only reachable over the IPTV PVC); empty = default route.
    pub bind_interface: String,
    /// Optional `dns_server` (`ip` or `ip:port`) used to resolve the portal
    /// hostnames. Empty = the router's own resolver (`/etc/resolv.conf`), which
    /// other daemons own and can leave pointing at an unreachable address — the
    /// failure that produces the opaque `error sending request for url (…)`.
    pub dns_server: String,
    /// Extra request headers, one `Name: value` per line.
    pub headers: String,
    pub timeout_secs: u64,
    /// Data-driven endpoint paths from the portal profile (empty = built-in
    /// default). These let a profile describe a different portal layout without
    /// touching the compiled OAuth primitive.
    pub authorize_path: String,
    pub token_path: String,
    pub channel_path: String,
}

impl EdsAuthConfig {
    fn authorize_url(&self, base: &str) -> String {
        let path = if self.authorize_path.trim().is_empty() {
            "/EPG/oauth/v2/authorize"
        } else {
            self.authorize_path.trim()
        };
        format!("{}{}", base.trim_end_matches('/'), path)
    }
    fn token_url(&self, base: &str) -> String {
        let path = if self.token_path.trim().is_empty() {
            "/EPG/oauth/v2/token"
        } else {
            self.token_path.trim()
        };
        format!("{}{}", base.trim_end_matches('/'), path)
    }
    fn channel_url(&self, base: &str) -> String {
        let path = if self.channel_path.trim().is_empty() {
            "/EPG/jsp/getchannellistHWCTC.jsp"
        } else {
            self.channel_path.trim()
        };
        format!("{}{}", base.trim_end_matches('/'), path)
    }
}

/// Successfully downloaded channel inventory page.
pub struct EdsChannelPage {
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    pub final_url: String,
    /// EPG node origin discovered through the EDS redirect.
    pub base_url: String,
    /// Human readable handshake trace (surfaced by the console test button).
    pub notes: Vec<String>,
}

/// Shared HTTP client for portal traffic: honours `bind_interface` (IPTV PVC),
/// the interface's own `dns_server`, timeout, custom headers and the STB user
/// agent. Reused by the Hunan ZTE portal adapter so both regional profiles
/// apply the same egress rules.
pub(crate) fn build_client(cfg: &EdsAuthConfig) -> Result<reqwest::Client, String> {
    let mut headers = HeaderMap::new();
    for line in cfg.headers.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("请求头格式错误（应为 `Name: value`）：{}", line));
        };
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|e| format!("请求头名称非法 `{}`：{}", name.trim(), e))?;
        let value = reqwest::header::HeaderValue::from_str(value.trim())
            .map_err(|e| format!("请求头 `{}` 的值非法：{}", name, e))?;
        headers.insert(name, value);
    }
    let policy = super::fetch_http::FetchPolicy {
        timeout: Duration::from_secs(cfg.timeout_secs.clamp(1, 300)),
        connect_timeout: super::fetch_http::env_connect_timeout(),
        retries: 0,
        retry_backoff: Duration::from_millis(500),
        // Operator portals are only reachable on the IPTV PVC: a router-wide
        // proxy (sing-box / openbox / clash …) must never intercept them.
        proxy: super::fetch_http::ProxyMode::Direct,
        fallback_direct: false,
        tls: super::fetch_http::TlsPolicy::default(),
        bind_interface: Some(cfg.bind_interface.trim().to_string()).filter(|s| !s.is_empty()),
        // Resolve the portal hostnames through the interface's own resolver when
        // one is configured: the router's `/etc/resolv.conf` belongs to other
        // daemons (dnsmasq / Tailscale / VPN) and its breakage must not fail a
        // capture that has a perfectly good ISP DNS on the IPTV PVC.
        dns_server: Some(cfg.dns_server.trim().to_string()).filter(|s| !s.is_empty()),
        // The EDS step is inspected for its `Location` header, so redirects are
        // followed manually; every later request is expected to answer directly.
        redirect: Some(super::fetch_http::RedirectMode::None),
        user_agent: Some(PORTAL_UA.to_string()),
        headers,
    };
    super::fetch_http::build_client(&policy)
}

/// Minimal cookie jar: enough for the portal's own session pairs.
#[derive(Default)]
struct CookieJar {
    pairs: Vec<(String, String)>,
}

impl CookieJar {
    fn absorb(&mut self, headers: &HeaderMap) {
        for value in headers.get_all(SET_COOKIE) {
            let Ok(raw) = value.to_str() else { continue };
            let Some(first) = raw.split(';').next() else {
                continue;
            };
            let Some((name, val)) = first.trim().split_once('=') else {
                continue;
            };
            let name = name.trim();
            let val = val.trim();
            if name.is_empty() {
                continue;
            }
            match self.pairs.iter_mut().find(|(k, _)| k == name) {
                Some(slot) => slot.1 = val.to_string(),
                None => self.pairs.push((name.to_string(), val.to_string())),
            }
        }
    }

    fn header(&self) -> Option<HeaderValue> {
        if self.pairs.is_empty() {
            return None;
        }
        let joined = self
            .pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("; ");
        HeaderValue::from_str(&joined).ok()
    }
}

/// Human readable cause chain of a transport failure.
///
/// `reqwest::Error`'s own `Display` is only `error sending request for url (…)`,
/// which is what the console used to show: it cannot tell a dead DNS resolver
/// from a refused connection or a filtered route, so an operator has no lead.
/// Walking `source()` surfaces the layer that actually failed
/// (`dns error`, `failed to lookup address information`, `connection refused`,
/// `timed out` …), and a DNS-shaped failure gets an explicit hint.
pub(crate) fn describe_http_error(e: &reqwest::Error) -> String {
    let mut chain: Vec<String> = Vec::new();
    let mut cursor: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cursor {
        let text = err.to_string();
        if !text.is_empty() && !chain.iter().any(|seen| seen == &text) {
            chain.push(text);
        }
        cursor = err.source();
    }
    let joined = chain.join(" ← ");
    if is_dns_failure(&joined) {
        return format!(
            "{joined}（域名解析失败：本机 DNS 不可用或解析不了该域名，\n\
             可在接口设置里填写 dns_server 指定运营商 DNS，例如 202.96.128.166）"
        );
    }
    joined
}

/// Does this error chain look like a name-resolution failure?
fn is_dns_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "dns error",
        "lookup address",
        "name or service not known",
        "temporary failure in name resolution",
        "nodename nor servname",
        "no addresses to connect to",
        "failed to resolve",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// GET helper carrying the current cookies.
async fn jar_get(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
    query: &[(&str, String)],
) -> Result<reqwest::Response, String> {
    let mut req = client.get(url);
    if !query.is_empty() {
        req = req.query(query);
    }
    if let Some(cookie) = jar.header() {
        req = req.header(COOKIE, cookie);
    }
    req.send()
        .await
        .map_err(|e| format!("请求 {} 失败：{}", url, describe_http_error(&e)))
}

fn snippet(body: &str) -> String {
    let cleaned: String = body.chars().filter(|c| !c.is_control()).take(240).collect();
    cleaned.trim().to_string()
}

/// Pull `"Key":"value"` out of a JSON body without depending on its exact shape.
fn extract_json_str(body: &str, key: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(found) = value.get(key).and_then(|v| v.as_str()) {
            return Some(found.to_string());
        }
        if let Some(obj) = value.as_object() {
            for nested in obj.values() {
                if let Some(found) = nested.get(key).and_then(|v| v.as_str()) {
                    return Some(found.to_string());
                }
            }
        }
    }
    // Escaped/model-less fallback: plain `"key":"value"` text scan.
    let needle = format!("\"{}\"", key);
    let pos = body.find(&needle)?;
    let rest = body[pos + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => out.push(chars.next()?),
            other => out.push(other),
        }
    }
    Some(out)
}

/// `http://host:port/...` → `http://host:port`.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(format!("{}://{}", scheme, authority))
}

fn eds_entry_url(base: &str, account: &str) -> String {
    let base = base.trim();
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{}{}UserID={}&Action=Login", base, sep, account.trim())
}

fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

/// DES-3 key derivation: `upper(md5(password).hex())[:24]` used as ASCII bytes.
fn des3_key(password: &str) -> String {
    let digest = des_impl::md5(password.as_bytes());
    let hex = hex_upper(&digest);
    hex[..24].to_string()
}

/// Build the `authinfo` parameter (DES-3/ECB, PKCS#7, hex upper case).
fn build_authinfo(password: &str, token: &str, account: &str, mac: &str) -> String {
    let key = des3_key(password);
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let rnd = seed % 10_000_000;
    // The portal expects `rnd$token$account$imei$ip$mac$$CTC` with the box's IMEI
    // and IP left empty when they are unknown (same shape the settop box sends).
    let plain = format!("{rnd}${token}${account}$$${mac}$$CTC");
    let mut key_bytes = [0u8; 24];
    key_bytes.copy_from_slice(key.as_bytes());
    hex_upper(&des_impl::des3_ecb_pkcs7_encrypt(
        &key_bytes,
        plain.as_bytes(),
    ))
}

/// Authenticated operator EPG session: EDS redirect resolved to the EPG node
/// origin, OAuth token exchanged, and the portal cookie header retained for
/// follow-up requests (`getchannellistHWCTC.jsp`, `_ajax_getPlaybillList.jsp`).
pub struct OperatorSession {
    pub base_url: String,
    client: reqwest::Client,
    cookie: Option<HeaderValue>,
    pub notes: Vec<String>,
}

impl OperatorSession {
    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.request(method, url);
        if let Some(cookie) = &self.cookie {
            req = req.header(COOKIE, cookie.clone());
        }
        req
    }

    pub async fn get(&self, url: &str) -> Result<reqwest::Response, String> {
        self.request(reqwest::Method::GET, url)
            .send()
            .await
            .map_err(|e| format!("请求 {} 失败：{}", url, describe_http_error(&e)))
    }

    pub async fn post(&self, url: &str) -> Result<reqwest::Response, String> {
        self.request(reqwest::Method::POST, url)
            .send()
            .await
            .map_err(|e| format!("请求 {} 失败：{}", url, describe_http_error(&e)))
    }
}

/// Run EDS redirect + OAuth token exchange and return a reusable session.
/// Reused by channel capture and operator EPG playbill pulls so both share the
/// exact same authentication chain.
pub(crate) async fn open_operator_session(cfg: &EdsAuthConfig) -> Result<OperatorSession, String> {
    if cfg.account.trim().is_empty() {
        return Err("IPTV 账号未填写".into());
    }
    if cfg.password.is_empty() {
        return Err("IPTV 密码未填写".into());
    }
    if cfg.stb_mac.trim().is_empty() {
        return Err("STB MAC 未填写".into());
    }
    let client = build_client(cfg)?;
    let mut jar = CookieJar::default();
    let mut notes: Vec<String> = Vec::new();

    // 1. EDS redirect → EPG node origin.
    let eds_url = eds_entry_url(
        if cfg.eds_url.trim().is_empty() {
            DEFAULT_EDS_URL
        } else {
            cfg.eds_url.trim()
        },
        &cfg.account,
    );
    let response = jar_get(&client, &jar, &eds_url, &[]).await?;
    jar.absorb(response.headers());
    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let base_url = match location.as_deref() {
        Some(loc) => origin_of(loc).ok_or_else(|| format!("EDS 跳转地址无法解析：{}", loc))?,
        None => {
            let final_url = response.url().as_str().to_string();
            origin_of(&final_url).ok_or_else(|| {
                format!(
                    "EDS 未返回跳转地址（HTTP {}），响应片段：{}",
                    status.as_u16(),
                    snippet(&final_url)
                )
            })?
        }
    };
    notes.push(format!("EDS 跳转成功，EPG 节点 {}", base_url));

    // 2. One-time token.
    let authorize_url = cfg.authorize_url(&base_url);
    let response = jar_get(
        &client,
        &jar,
        &authorize_url,
        &[
            ("response_type", "EncryToken".to_string()),
            ("client_id", "smcphone".to_string()),
            ("userid", cfg.account.trim().to_string()),
        ],
    )
    .await?;
    jar.absorb(response.headers());
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("读取 authorize 响应失败：{}", e))?;
    if !status.is_success() {
        return Err(format!(
            "authorize 返回 HTTP {}：{}",
            status.as_u16(),
            snippet(&body)
        ));
    }
    let token = extract_json_str(&body, "EncryToken")
        .ok_or_else(|| format!("authorize 响应中没有 EncryToken：{}", snippet(&body)))?;
    notes.push(format!("已取得 EncryToken（{} 字节）", token.len()));

    // 3. authinfo (DES-3) + session token exchange.
    let authinfo = build_authinfo(
        &cfg.password,
        &token,
        cfg.account.trim(),
        cfg.stb_mac.trim(),
    );
    let token_url = cfg.token_url(&base_url);
    let response = jar_get(
        &client,
        &jar,
        &token_url,
        &[
            ("client_id", "smcphone".to_string()),
            ("DeviceType", "deviceType".to_string()),
            ("UserID", cfg.account.trim().to_string()),
            ("DeviceVersion", "deviceVersion".to_string()),
            ("userdomain", "2".to_string()),
            ("datadomain", "3".to_string()),
            ("accountType", "1".to_string()),
            ("authinfo", authinfo),
            ("grant_type", "EncryToken".to_string()),
        ],
    )
    .await?;
    jar.absorb(response.headers());
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("读取 token 响应失败：{}", e))?;
    if !status.is_success() {
        return Err(format!(
            "token 交换失败（HTTP {}），请核对账号/密码/MAC：{}",
            status.as_u16(),
            snippet(&body)
        ));
    }
    let account_name = extract_json_str(&body, "pppoeuser")
        .or_else(|| extract_json_str(&body, "UserID"))
        .unwrap_or_default();
    let has_session = body.contains("access_token") || jar.header().is_some();
    notes.push(if account_name.is_empty() {
        format!("token 交换成功，session={}", has_session)
    } else {
        format!("token 交换成功（{}）", account_name)
    });

    Ok(OperatorSession {
        base_url,
        client,
        cookie: jar.header(),
        notes,
    })
}

/// Run the whole handshake and return the channel inventory page.
pub async fn fetch_channel_page(cfg: &EdsAuthConfig) -> Result<EdsChannelPage, String> {
    let session = open_operator_session(cfg).await?;
    let mut notes = session.notes.clone();
    // 4. Channel inventory page.
    let page_url = cfg.channel_url(&session.base_url);
    let response = session.post(&page_url).await?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = response
        .bytes()
        .await
        .map_err(|e| format!("读取频道列表页失败：{}", e))?;
    if !status.is_success() {
        return Err(format!(
            "频道列表页返回 HTTP {}（{} 字节）",
            status.as_u16(),
            body.len()
        ));
    }
    if body.is_empty() {
        return Err("频道列表页为空（session 可能已失效）".into());
    }
    notes.push(format!("频道列表页 {} 字节", body.len()));
    Ok(EdsChannelPage {
        body: body.to_vec(),
        content_type,
        final_url: page_url,
        base_url: session.base_url,
        notes,
    })
}

/// MD5 + DES-3 (ECB/PKCS#7), implemented in-tree.
///
/// The province portal signs the `authinfo` parameter with DES-3-EDE and derives
/// the key from `md5(password)`. Both primitives are small and only ever run
/// once per fetch, so keeping them here avoids pulling extra crates into the
/// musl build (which noticeably slows down WSL1 gate runs).
/// DES-ECB/PKCS#5 encrypt with an 8-byte key (single DES, used by Hainan ZTE).
pub(crate) fn des_ecb_pkcs5_encrypt(key: &[u8; 8], data: &[u8]) -> Vec<u8> {
    let schedule = des_impl::key_schedule(key);
    let mut padded = data.to_vec();
    let pad = 8 - (padded.len() % 8);
    padded.extend(std::iter::repeat(pad as u8).take(pad));
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(8) {
        let mut block = [0u8; 8];
        block.copy_from_slice(chunk);
        out.extend_from_slice(&des_impl::block_op(&schedule, &block, false));
    }
    out
}

/// DES-ECB/PKCS#5 decrypt with an 8-byte key (single DES, used by Hainan ZTE).
pub(crate) fn des_ecb_pkcs5_decrypt(key: &[u8; 8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.is_empty() || data.len() % 8 != 0 {
        return Err("DES 密文长度不是 8 的倍数".to_string());
    }
    let schedule = des_impl::key_schedule(key);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(8) {
        let mut block = [0u8; 8];
        block.copy_from_slice(chunk);
        out.extend_from_slice(&des_impl::block_op(&schedule, &block, true));
    }
    let pad = *out.last().ok_or_else(|| "DES 明文为空".to_string())? as usize;
    if pad == 0 || pad > 8 || pad > out.len() {
        return Err("DES 填充无效（密码或 Authenticator 可能错误）".to_string());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// MD5 digest exposed for profile crypto (Shanghai AES key derivation).
pub(crate) fn md5_digest(data: &[u8]) -> [u8; 16] {
    des_impl::md5(data)
}

/// DES-3-EDE/ECB/PKCS#7 encrypt with a 24-byte key (HWCTC/HWCU Authenticator).
pub(crate) fn des3_ecb_pkcs7_encrypt(key: &[u8; 24], data: &[u8]) -> Vec<u8> {
    des_impl::des3_ecb_pkcs7_encrypt(key, data)
}

mod des_impl {
    const MD5_S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const MD5_K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    /// MD5 digest.
    pub fn md5(data: &[u8]) -> [u8; 16] {
        let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
        let mut padded = data.to_vec();
        let bit_len = (data.len() as u64).wrapping_mul(8);
        padded.push(0x80);
        while padded.len() % 64 != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_le_bytes());
        for chunk in padded.chunks(64) {
            let mut words = [0u32; 16];
            for (i, word) in words.iter_mut().enumerate() {
                *word = u32::from_le_bytes([
                    chunk[i * 4],
                    chunk[i * 4 + 1],
                    chunk[i * 4 + 2],
                    chunk[i * 4 + 3],
                ]);
            }
            let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
            for i in 0..64 {
                let (f, g) = match i {
                    0..=15 => ((b & c) | (!b & d), i),
                    16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                    32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                    _ => (c ^ (b | !d), (7 * i) % 16),
                };
                let tmp = d;
                d = c;
                c = b;
                b = b.wrapping_add(
                    a.wrapping_add(f)
                        .wrapping_add(MD5_K[i])
                        .wrapping_add(words[g])
                        .rotate_left(MD5_S[i]),
                );
                a = tmp;
            }
            state[0] = state[0].wrapping_add(a);
            state[1] = state[1].wrapping_add(b);
            state[2] = state[2].wrapping_add(c);
            state[3] = state[3].wrapping_add(d);
        }
        let mut out = [0u8; 16];
        for (i, word) in state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    const IP: [u8; 64] = [
        58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14,
        6, 64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11,
        3, 61, 53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
    ];
    const FP: [u8; 64] = [
        40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62,
        30, 37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19,
        59, 27, 34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
    ];
    const E: [u8; 48] = [
        32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17,
        18, 19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
    ];
    const P: [u8; 32] = [
        16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9,
        19, 13, 30, 6, 22, 11, 4, 25,
    ];
    const PC1: [u8; 56] = [
        57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3,
        60, 52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45,
        37, 29, 21, 13, 5, 28, 20, 12, 4,
    ];
    const PC2: [u8; 48] = [
        14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41,
        52, 31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
    ];
    const SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
    const SBOX: [[u8; 64]; 8] = [
        [
            14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6,
            12, 11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2,
            4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
        ],
        [
            15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0,
            1, 10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1,
            3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
        ],
        [
            10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8,
            5, 14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13,
            0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
        ],
        [
            7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7,
            2, 12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6,
            10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
        ],
        [
            2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0,
            15, 10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7,
            1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
        ],
        [
            12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1,
            13, 14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12,
            9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
        ],
        [
            4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3,
            5, 12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8,
            1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
        ],
        [
            13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5,
            6, 11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7,
            4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
        ],
    ];

    fn bits(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() * 8);
        for byte in data {
            for shift in (0..8).rev() {
                out.push((byte >> shift) & 1);
            }
        }
        out
    }

    fn unbits(data: &[u8]) -> Vec<u8> {
        data.chunks(8)
            .map(|chunk| {
                let mut byte = 0u8;
                for bit in chunk {
                    byte = (byte << 1) | (bit & 1);
                }
                byte
            })
            .collect()
    }

    fn permute(data: &[u8], table: &[u8]) -> Vec<u8> {
        table.iter().map(|&pos| data[(pos - 1) as usize]).collect()
    }

    fn rotate_left(data: &mut [u8], count: u32) {
        let len = data.len();
        data.rotate_left(count as usize % len);
    }

    fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
        a.iter().zip(b).map(|(x, y)| x ^ y).collect()
    }

    pub(crate) fn key_schedule(key: &[u8; 8]) -> [[u8; 48]; 16] {
        let permuted = permute(&bits(key), &PC1);
        let mut left = permuted[..28].to_vec();
        let mut right = permuted[28..].to_vec();
        let mut subkeys = [[0u8; 48]; 16];
        for (round, shift) in SHIFTS.iter().enumerate() {
            rotate_left(&mut left, *shift);
            rotate_left(&mut right, *shift);
            let mut combined = left.clone();
            combined.extend_from_slice(&right);
            let sub: Vec<u8> = permute(&combined, &PC2);
            subkeys[round].copy_from_slice(&sub[..48]);
        }
        subkeys
    }

    fn feistel(right: &[u8], subkey: &[u8; 48]) -> Vec<u8> {
        let expanded = permute(right, &E);
        let mixed = xor(&expanded, subkey);
        let mut sbox_out = Vec::with_capacity(32);
        for group in 0..8 {
            let chunk = &mixed[group * 6..group * 6 + 6];
            let row = ((chunk[0] << 1) | chunk[5]) as usize;
            let col = ((chunk[1] << 3) | (chunk[2] << 2) | (chunk[3] << 1) | chunk[4]) as usize;
            let value = SBOX[group][row * 16 + col];
            for shift in (0..4).rev() {
                sbox_out.push((value >> shift) & 1);
            }
        }
        permute(&sbox_out, &P)
    }

    pub(crate) fn block_op(subkeys: &[[u8; 48]; 16], block: &[u8; 8], decrypt: bool) -> [u8; 8] {
        let permuted = permute(&bits(block), &IP);
        let mut left = permuted[..32].to_vec();
        let mut right = permuted[32..].to_vec();
        for round in 0..16 {
            let subkey = if decrypt {
                &subkeys[15 - round]
            } else {
                &subkeys[round]
            };
            let f = feistel(&right, subkey);
            let next = xor(&left, &f);
            left = right;
            right = next;
        }
        let mut preoutput = right;
        preoutput.extend_from_slice(&left);
        let out = unbits(&permute(&preoutput, &FP));
        let mut block = [0u8; 8];
        block.copy_from_slice(&out);
        block
    }

    /// DES-3 (EDE3) / ECB / PKCS#7 encryption with a 24-byte key.
    pub fn des3_ecb_pkcs7_encrypt(key: &[u8; 24], data: &[u8]) -> Vec<u8> {
        let mut in_keys = [[0u8; 8]; 3];
        for (slot, chunk) in in_keys.iter_mut().zip(key.chunks(8)) {
            slot.copy_from_slice(chunk);
        }
        let schedules = [
            key_schedule(&in_keys[0]),
            key_schedule(&in_keys[1]),
            key_schedule(&in_keys[2]),
        ];
        let mut padded = data.to_vec();
        let pad = 8 - (padded.len() % 8);
        padded.extend(std::iter::repeat(pad as u8).take(pad));
        let mut out = Vec::with_capacity(padded.len());
        for chunk in padded.chunks(8) {
            let mut block = [0u8; 8];
            block.copy_from_slice(chunk);
            let first = block_op(&schedules[0], &block, false);
            let middle = block_op(&schedules[1], &first, true);
            let last = block_op(&schedules[2], &middle, false);
            out.extend_from_slice(&last);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn md5_matches_openssl_vector() {
        let digest = des_impl::md5(b"13145200");
        assert_eq!(
            hex_upper(&digest).to_lowercase(),
            "9a30c64b7a24aa724a8be975e291b1ce"
        );
    }

    #[test]
    fn des_block_matches_openssl_vector() {
        // key 133457799BBCDFF1, plaintext 0123456789ABCDEF → 85E813540F0AB405
        let key: [u8; 8] = hex_bytes("133457799BBCDFF1").try_into().unwrap();
        let schedule = des_impl::key_schedule(&key);
        let block: [u8; 8] = hex_bytes("0123456789ABCDEF").try_into().unwrap();
        assert_eq!(
            hex_upper(&des_impl::block_op(&schedule, &block, false)),
            "85E813540F0AB405"
        );
    }

    #[test]
    fn des3_matches_openssl_vector() {
        // key 0123456789ABCDEF23456789ABCDEF01456789ABCDEF0123 pt 0123456789ABCDEF
        let key: [u8; 24] = hex_bytes("0123456789ABCDEF23456789ABCDEF01456789ABCDEF0123")
            .try_into()
            .unwrap();
        let out = des_impl::des3_ecb_pkcs7_encrypt(&key, &hex_bytes("0123456789ABCDEF"));
        assert_eq!(hex_upper(&out[..8]), "F2AFD84EE809E2B5");
    }

    #[test]
    fn authinfo_padding_matches_openssl_vector() {
        let key: [u8; 24] = *b"9A30C64B7A24AA724A8BE975";
        let plain = "12345$6185037FBF4454FF116B3B82CD0D39E2$076944638117$$$50:01:6B:DC:AB:7E$$CTC";
        let out = des_impl::des3_ecb_pkcs7_encrypt(&key, plain.as_bytes());
        assert_eq!(out.len(), 80);
        assert_eq!(
            hex_upper(&out),
            "D8C4C7FC0E248E286F7BED22E27C5D5D3F6F321551BD0FEA81968FA297CC4AD57102A7307592C9D9045339C587EB0A419637F260A077C332185D361C999D86676796E28F690E6477A609FE3990E7C92C"
        );
    }

    #[test]
    fn des3_key_matches_known_vector() {
        // Guangdong Telecom reference: password 13145200 → key prefix.
        assert_eq!(des3_key("13145200"), "9A30C64B7A24AA724A8BE975");
    }

    #[test]
    fn authinfo_is_hex_and_block_aligned() {
        let value = build_authinfo("13145200", "ABC", "076944638117", "50:01:6B:DC:AB:7E");
        assert!(value.len() % 16 == 0);
        assert!(value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        // `rnd$token$user$$$mac$$CTC` is longer than 8 bytes, so at least 2 blocks.
        assert!(value.len() / 16 >= 2);
    }

    #[test]
    fn origin_of_keeps_authority_only() {
        assert_eq!(
            origin_of("http://183.59.173.135:8082/EPG/jsp/AuthenticationURL?Action=Login")
                .as_deref(),
            Some("http://183.59.173.135:8082")
        );
    }

    #[test]
    fn eds_entry_url_appends_action() {
        let url = eds_entry_url(
            "http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL",
            "076944638117",
        );
        assert_eq!(
            url,
            "http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL?UserID=076944638117&Action=Login"
        );
    }

    #[test]
    fn json_extraction_handles_wrapping_object() {
        let body = r#"{"data":{"EncryToken":"ABC123"}}"#;
        assert_eq!(
            extract_json_str(body, "EncryToken").as_deref(),
            Some("ABC123")
        );
    }

    #[test]
    fn dns_failure_detection_covers_platform_wording() {
        // glibc wording (the router itself): resolver unreachable.
        assert!(is_dns_failure(
            "error sending request for url (http://eds.iptv.gd.cn:8082/…) \
             ← dns error: failed to lookup address information: Name or service not known"
        ));
        assert!(is_dns_failure("Temporary failure in name resolution"));
        assert!(is_dns_failure("No addresses to connect to"));
        // Transport failures must not be reported as DNS.
        assert!(!is_dns_failure("connection refused"));
        assert!(!is_dns_failure("operation timed out"));
    }
}
