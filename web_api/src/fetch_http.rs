//! Unified outbound HTTP for every fetch entry point.
//!
//! All capture paths build their client here so proxy detection, proxy
//! authentication, TLS verification, timeouts and retries behave identically.
//!
//! * Operator portals (Guangdong EDS, Hunan ZTE/Mango) are **never** proxied:
//!   they are only reachable on the IPTV PVC, and a router-wide proxy
//!   (sing-box / openbox / clash …) would hijack or drop them.
//! * Third-party feeds, logos and remote playlists follow the environment
//!   proxy (`HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`) plus the
//!   `OMNI_FETCH_*` overrides below.
//!
//! Response shapes, parsed fields and call sites stay unchanged; only the
//! transport layer is unified.
//!
//! Overrides (all optional, read from the process environment):
//!
//! | Variable | Meaning |
//! |---|---|
//! | `OMNI_FETCH_PROXY` | Explicit proxy URL (`user:pass@` supported) |
//! | `OMNI_FETCH_PROXY_USER` / `OMNI_FETCH_PROXY_PASS` | Credentials when not in the URL |
//! | `OMNI_FETCH_NO_PROXY` | `1` forces a direct connection |
//! | `OMNI_FETCH_TLS_INSECURE` | `1` accepts invalid certificates (explicit opt-in) |
//! | `OMNI_FETCH_CA_BUNDLE` | Path to extra root certificates (PEM) |
//! | `OMNI_FETCH_RETRIES` | Extra attempts for idempotent requests (≤ 10) |
//! | `OMNI_FETCH_RETRY_BACKOFF_MS` | Base backoff, multiplied by the attempt number |
//! | `OMNI_FETCH_CONNECT_TIMEOUT_MS` | TCP connect timeout |

use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Certificate, Client, Proxy, StatusCode};

/// How a fetch entry point reaches the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyMode {
    /// Never proxy (operator portals on the IPTV PVC).
    Direct,
    /// Follow the process environment proxy variables.
    Env,
    /// Explicit proxy, credentials optional.
    Explicit {
        url: String,
        username: Option<String>,
        password: Option<String>,
    },
}

/// Redirect handling; kept as a small copyable enum so [`FetchPolicy`] stays
/// `Clone` (`reqwest::redirect::Policy` is not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectMode {
    /// Do not follow redirects (the caller inspects `Location` itself).
    None,
    /// Follow at most N hops.
    Limited(usize),
}

impl RedirectMode {
    fn to_policy(self) -> RedirectPolicy {
        match self {
            RedirectMode::None => RedirectPolicy::none(),
            RedirectMode::Limited(n) => RedirectPolicy::limited(n),
        }
    }
}

/// TLS verification policy; strict unless explicitly relaxed.
#[derive(Debug, Clone, Default)]
pub struct TlsPolicy {
    /// Opt-in only: accept invalid/self-signed certificates (MITM proxies).
    pub accept_invalid_certs: bool,
    /// Extra root certificates (PEM bytes) for corporate/MITM proxies.
    pub ca_bundle: Option<Vec<u8>>,
}

/// Everything the unified client needs; entry points fill what they already
/// had (timeout, headers, redirect policy, interface, resolver).
#[derive(Debug, Clone)]
pub struct FetchPolicy {
    pub timeout: Duration,
    pub connect_timeout: Option<Duration>,
    /// Extra attempts after the first one (idempotent requests only).
    pub retries: u32,
    pub retry_backoff: Duration,
    pub proxy: ProxyMode,
    /// When a proxied attempt fails for a proxy-related reason, retry the same
    /// request without a proxy. Third-party entry points enable this so an
    /// installed-but-broken proxy can never make a fetch fail.
    pub fallback_direct: bool,
    pub tls: TlsPolicy,
    pub bind_interface: Option<String>,
    pub dns_server: Option<String>,
    pub redirect: Option<RedirectMode>,
    pub user_agent: Option<String>,
    pub headers: HeaderMap,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            connect_timeout: None,
            retries: 0,
            retry_backoff: Duration::from_millis(500),
            proxy: ProxyMode::Env,
            fallback_direct: false,
            tls: TlsPolicy::default(),
            bind_interface: None,
            dns_server: None,
            redirect: None,
            user_agent: None,
            headers: HeaderMap::new(),
        }
    }
}

/// Why a request failed; drives retry decisions and operator-facing messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchErrorKind {
    /// Proxy demanded credentials we do not have (407 / proxy auth).
    ProxyAuth,
    /// Certificate verification failed (self-signed / MITM proxy).
    Tls,
    /// Connect or read timeout.
    Timeout,
    /// TCP connect / DNS failure.
    Connect,
    Other,
}

impl FetchErrorKind {
    /// Only transport-level failures are worth another attempt; proxy auth and
    /// certificate problems never resolve themselves.
    pub fn retryable(self) -> bool {
        matches!(self, FetchErrorKind::Timeout | FetchErrorKind::Connect)
    }

    pub fn label(self) -> &'static str {
        match self {
            FetchErrorKind::ProxyAuth => "代理认证失败",
            FetchErrorKind::Tls => "证书校验失败",
            FetchErrorKind::Timeout => "超时",
            FetchErrorKind::Connect => "连接失败",
            FetchErrorKind::Other => "请求失败",
        }
    }
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_flag(name: &str) -> bool {
    matches!(
        env_text(name).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

fn env_u64(name: &str) -> Option<u64> {
    env_text(name)?.parse().ok()
}

/// Split `scheme://user:pass@host:port` into `(url without userinfo, user, pass)`.
/// Credentials are returned verbatim (no percent-decoding) so proxies that
/// expect the literal form keep working.
pub fn split_proxy_credentials(raw: &str) -> (String, Option<String>, Option<String>) {
    let raw = raw.trim();
    let Some(scheme_end) = raw.find("://") else {
        return (raw.to_string(), None, None);
    };
    let (scheme, rest) = raw.split_at(scheme_end + 3);
    let Some(at) = rest.rfind('@') else {
        return (raw.to_string(), None, None);
    };
    let (userinfo, host) = rest.split_at(at);
    let host = &host[1..];
    let (user, pass) = match userinfo.split_once(':') {
        Some((u, p)) => (u.to_string(), Some(p.to_string())),
        None => (userinfo.to_string(), None),
    };
    (
        format!("{}{}", scheme, host),
        Some(user).filter(|u| !u.is_empty()),
        pass.filter(|p| !p.is_empty()),
    )
}

/// Proxy mode for third-party entry points: explicit override first, then the
/// environment, with `OMNI_FETCH_NO_PROXY=1` forcing a direct connection.
pub fn env_proxy_mode() -> ProxyMode {
    if env_flag("OMNI_FETCH_NO_PROXY") {
        return ProxyMode::Direct;
    }
    if let Some(raw) = env_text("OMNI_FETCH_PROXY") {
        let (url, user, pass) = split_proxy_credentials(&raw);
        return ProxyMode::Explicit {
            url,
            username: user.or_else(|| env_text("OMNI_FETCH_PROXY_USER")),
            password: pass.or_else(|| env_text("OMNI_FETCH_PROXY_PASS")),
        };
    }
    ProxyMode::Env
}

/// TLS policy from the environment; strict when nothing is configured.
pub fn env_tls_policy() -> TlsPolicy {
    TlsPolicy {
        accept_invalid_certs: env_flag("OMNI_FETCH_TLS_INSECURE"),
        ca_bundle: env_text("OMNI_FETCH_CA_BUNDLE").and_then(|p| std::fs::read(p).ok()),
    }
}

/// Extra attempts for idempotent requests (`OMNI_FETCH_RETRIES`, capped at 10).
pub fn env_retries() -> Option<u32> {
    env_u64("OMNI_FETCH_RETRIES").map(|v| v.min(10) as u32)
}

pub fn env_retry_backoff() -> Option<Duration> {
    env_u64("OMNI_FETCH_RETRY_BACKOFF_MS").map(Duration::from_millis)
}

pub fn env_connect_timeout() -> Option<Duration> {
    env_u64("OMNI_FETCH_CONNECT_TIMEOUT_MS").map(Duration::from_millis)
}

/// Build the client for one entry point.
pub fn build_client(policy: &FetchPolicy) -> Result<Client, String> {
    let mut builder = Client::builder().timeout(policy.timeout);
    if let Some(ct) = policy.connect_timeout {
        builder = builder.connect_timeout(ct);
    }
    if let Some(ua) = policy.user_agent.as_deref().filter(|s| !s.is_empty()) {
        builder = builder.user_agent(ua.to_string());
    }
    if let Some(mode) = policy.redirect {
        builder = builder.redirect(mode.to_policy());
    }
    if !policy.headers.is_empty() {
        builder = builder.default_headers(policy.headers.clone());
    }

    match &policy.proxy {
        ProxyMode::Direct => {
            builder = builder.no_proxy();
        }
        ProxyMode::Env => {
            // reqwest's default already resolves the environment proxy
            // variables (HTTP_PROXY / HTTPS_PROXY / ALL_PROXY / NO_PROXY).
        }
        ProxyMode::Explicit {
            url,
            username,
            password,
        } => {
            // Validate before handing the string to reqwest so a typo surfaces as
            // a clear configuration error instead of a silent no-op proxy.
            let parsed = reqwest::Url::parse(url.as_str())
                .map_err(|e| format!("代理地址无效 `{}`：{}", url, e))?;
            if parsed.host_str().is_none() {
                return Err(format!("代理地址缺少主机名 `{}`", url));
            }
            let mut proxy = Proxy::all(parsed.as_str())
                .map_err(|e| format!("代理地址无效 `{}`：{}", url, e))?;
            if let Some(user) = username.as_deref().filter(|u| !u.is_empty()) {
                proxy = proxy.basic_auth(user, password.as_deref().unwrap_or(""));
            }
            builder = builder.proxy(proxy);
        }
    }

    if policy.tls.accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(pem) = policy.tls.ca_bundle.as_deref() {
        let certs = Certificate::from_pem_bundle(pem)
            .map_err(|e| format!("CA 证书解析失败（OMNI_FETCH_CA_BUNDLE）：{}", e))?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "fuchsia"))]
    if let Some(iface) = policy
        .bind_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.interface(iface);
    }
    if let Some(dns) = policy
        .dns_server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let resolver = std::sync::Arc::new(crate::portal_dns::PortalDns::new(
            dns,
            policy.bind_interface.as_deref().unwrap_or(""),
        )?);
        builder = builder.dns_resolver(resolver);
    }

    builder
        .build()
        .map_err(|e| format!("HTTP 客户端构建失败：{}", e))
}

fn source_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = String::new();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        out.push_str(&e.to_string());
        out.push(' ');
        cur = e.source();
    }
    out.to_lowercase()
}

/// Classify a transport failure.
pub fn classify_error(err: &reqwest::Error) -> FetchErrorKind {
    if err.is_timeout() {
        return FetchErrorKind::Timeout;
    }
    let text = source_chain(err);
    if text.contains("proxy") && (text.contains("auth") || text.contains("407")) {
        return FetchErrorKind::ProxyAuth;
    }
    if text.contains("certificate")
        || text.contains("cert verify")
        || text.contains("self-signed")
        || text.contains("self signed")
        || text.contains("unknown ca")
        || text.contains("invalid peer certificate")
        || text.contains("tls handshake")
    {
        return FetchErrorKind::Tls;
    }
    if err.is_connect() {
        return FetchErrorKind::Connect;
    }
    FetchErrorKind::Other
}

/// Operator-facing message for a transport failure, naming the fix.
pub fn describe_error(url: &str, err: &reqwest::Error) -> String {
    match classify_error(err) {
        FetchErrorKind::ProxyAuth => format!(
            "请求 {} 失败：代理认证失败（核对代理账号/密码，或设置 OMNI_FETCH_NO_PROXY=1 / NO_PROXY）：{}",
            url, err
        ),
        FetchErrorKind::Tls => format!(
            "请求 {} 失败：证书校验失败（自签或 MITM 代理；可设置 OMNI_FETCH_CA_BUNDLE 指定根证书，或显式 OMNI_FETCH_TLS_INSECURE=1）：{}",
            url, err
        ),
        FetchErrorKind::Timeout => format!("请求 {} 超时：{}", url, err),
        FetchErrorKind::Connect => format!("请求 {} 连接失败：{}", url, err),
        FetchErrorKind::Other => format!("请求 {} 失败：{}", url, err),
    }
}

/// Statuses worth another attempt (transient server-side or rate limiting).
/// Proxy authentication (407) and other client errors are never retried.
pub fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
}

/// Proxy authentication demanded by an intermediary (HTTP 407). Treated like a
/// proxy failure so entry points can fall back to a direct connection.
pub fn is_proxy_auth_status(status: StatusCode) -> bool {
    status == StatusCode::PROXY_AUTHENTICATION_REQUIRED
}

/// Send an idempotent request with the policy's retries and backoff. `make`
/// receives the client to use and must return a fresh
/// [`reqwest::RequestBuilder`] on every call.
pub async fn retry_send<F>(
    client: &Client,
    policy: &FetchPolicy,
    url: &str,
    mut make: F,
) -> Result<reqwest::Response, String>
where
    F: FnMut(&Client) -> reqwest::RequestBuilder,
{
    attempt_send(client, policy, url, &mut make)
        .await
        .map_err(|(_, msg)| msg)
}

/// Same as [`retry_send`] but keeps the failure classification so callers can
/// decide to fall back (see [`send_with_policy`]).
pub async fn attempt_send<F>(
    client: &Client,
    policy: &FetchPolicy,
    url: &str,
    make: &mut F,
) -> Result<reqwest::Response, (FetchErrorKind, String)>
where
    F: FnMut(&Client) -> reqwest::RequestBuilder,
{
    let attempts = policy.retries.min(10);
    let mut last = (FetchErrorKind::Other, format!("请求 {} 未执行", url));
    for attempt in 0..=attempts {
        if attempt > 0 {
            tokio::time::sleep(policy.retry_backoff.saturating_mul(attempt)).await;
        }
        match make(client).send().await {
            Ok(resp) => {
                // A 407 means the proxy rejected our credentials: retrying the
                // same proxy cannot help, so surface it as a proxy failure.
                if is_proxy_auth_status(resp.status()) {
                    return Err((
                        FetchErrorKind::ProxyAuth,
                        format!(
                            "请求 {} 失败：代理认证失败（HTTP 407；核对代理账号/密码，或设置 OMNI_FETCH_NO_PROXY=1 / NO_PROXY）",
                            url
                        ),
                    ));
                }
                if is_retryable_status(resp.status()) && attempt < attempts {
                    last = (
                        FetchErrorKind::Other,
                        format!("请求 {} -> HTTP {}", url, resp.status()),
                    );
                    continue;
                }
                return Ok(resp);
            }
            Err(e) => {
                let kind = classify_error(&e);
                last = (kind, describe_error(url, &e));
                if !kind.retryable() || attempt >= attempts {
                    return Err(last);
                }
            }
        }
    }
    Err(last)
}

/// A copy of `policy` that never uses a proxy.
pub fn direct_fallback_policy(policy: &FetchPolicy) -> FetchPolicy {
    FetchPolicy {
        proxy: ProxyMode::Direct,
        fallback_direct: false,
        ..policy.clone()
    }
}

/// Proxy-related failures are worth one direct attempt; a plain HTTP status or
/// a target-side problem is not.
pub fn should_fallback_direct(policy: &FetchPolicy, kind: FetchErrorKind) -> bool {
    policy.fallback_direct
        && policy.proxy != ProxyMode::Direct
        && matches!(
            kind,
            FetchErrorKind::ProxyAuth
                | FetchErrorKind::Connect
                | FetchErrorKind::Timeout
                | FetchErrorKind::Tls
        )
}

/// Build the client, send with retries and — when a proxy is configured but
/// unusable (missing, refusing connections, demanding credentials, MITM TLS) —
/// retry the whole request without a proxy. Both rounds issue the same request
/// and return the same response type, so callers keep their parsing untouched.
pub async fn send_with_policy<F>(
    policy: &FetchPolicy,
    url: &str,
    mut make: F,
) -> Result<reqwest::Response, String>
where
    F: FnMut(&Client) -> reqwest::RequestBuilder,
{
    let client = build_client(policy)?;
    match attempt_send(&client, policy, url, &mut make).await {
        Ok(resp) => Ok(resp),
        Err((kind, proxied_msg)) => {
            if !should_fallback_direct(policy, kind) {
                return Err(proxied_msg);
            }
            let direct = direct_fallback_policy(policy);
            let direct_client = build_client(&direct)?;
            match attempt_send(&direct_client, &direct, url, &mut make).await {
                Ok(resp) => Ok(resp),
                Err((_, direct_msg)) => {
                    Err(format!("{}；已回退直连仍失败：{}", proxied_msg, direct_msg))
                }
            }
        }
    }
}


/// Redact URL query strings in a free-form error/log message so credentials
/// such as `UserID=...` or tokens never reach the log file.
pub fn redact_query_in_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '?' {
            let mut skipped = false;
            while let Some(&n) = chars.peek() {
                if n.is_whitespace() || matches!(n, '"' | '\'' | ')' | '}' | ']' | '>') {
                    break;
                }
                chars.next();
                skipped = true;
            }
            if skipped {
                out.push_str("***");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_credentials_out_of_the_proxy_url() {
        assert_eq!(
            split_proxy_credentials("http://127.0.0.1:7891"),
            ("http://127.0.0.1:7891".to_string(), None, None)
        );
        assert_eq!(
            split_proxy_credentials("http://user:pass@127.0.0.1:7891"),
            (
                "http://127.0.0.1:7891".to_string(),
                Some("user".to_string()),
                Some("pass".to_string())
            )
        );
        assert_eq!(
            split_proxy_credentials("socks5://user@10.0.0.1:1080"),
            (
                "socks5://10.0.0.1:1080".to_string(),
                Some("user".to_string()),
                None
            )
        );
        // A path segment must not be mistaken for credentials.
        assert_eq!(
            split_proxy_credentials("http://127.0.0.1:7891/path"),
            ("http://127.0.0.1:7891/path".to_string(), None, None)
        );
    }

    #[test]
    fn only_transient_failures_are_retried() {
        assert!(FetchErrorKind::Timeout.retryable());
        assert!(FetchErrorKind::Connect.retryable());
        assert!(!FetchErrorKind::ProxyAuth.retryable());
        assert!(!FetchErrorKind::Tls.retryable());
        assert!(!FetchErrorKind::Other.retryable());
    }

    #[test]
    fn retryable_statuses_cover_transient_and_rate_limit_only() {
        for code in [500u16, 502, 503, 504, 429, 408] {
            assert!(
                is_retryable_status(StatusCode::from_u16(code).unwrap()),
                "{} should be retried",
                code
            );
        }
        for code in [400u16, 401, 403, 404, 407, 200, 304] {
            assert!(
                !is_retryable_status(StatusCode::from_u16(code).unwrap()),
                "{} must not be retried",
                code
            );
        }
    }

    #[test]
    fn proxy_auth_status_is_recognised() {
        assert!(is_proxy_auth_status(
            StatusCode::PROXY_AUTHENTICATION_REQUIRED
        ));
        assert!(!is_proxy_auth_status(StatusCode::OK));
        assert!(!is_proxy_auth_status(StatusCode::FORBIDDEN));
        assert!(!is_proxy_auth_status(StatusCode::BAD_GATEWAY));
    }

    #[test]
    fn default_policy_is_strict_and_env_driven() {
        let policy = FetchPolicy::default();
        assert_eq!(policy.proxy, ProxyMode::Env);
        assert!(!policy.tls.accept_invalid_certs);
        assert!(policy.tls.ca_bundle.is_none());
        assert_eq!(policy.retries, 0);
    }

    #[test]
    fn direct_mode_builds_a_proxy_free_client() {
        let policy = FetchPolicy {
            proxy: ProxyMode::Direct,
            timeout: Duration::from_secs(5),
            ..FetchPolicy::default()
        };
        assert!(build_client(&policy).is_ok());
    }

    #[test]
    fn explicit_proxy_with_credentials_builds() {
        let policy = FetchPolicy {
            proxy: ProxyMode::Explicit {
                url: "http://127.0.0.1:7891".to_string(),
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
            },
            timeout: Duration::from_secs(5),
            ..FetchPolicy::default()
        };
        assert!(build_client(&policy).is_ok());
    }

    #[test]
    fn invalid_proxy_url_is_rejected_with_a_clear_message() {
        let policy = FetchPolicy {
            proxy: ProxyMode::Explicit {
                url: "not-a-proxy".to_string(),
                username: None,
                password: None,
            },
            ..FetchPolicy::default()
        };
        let err = build_client(&policy).unwrap_err();
        assert!(err.contains("代理地址无效"), "{}", err);
    }

    #[test]
    fn fallback_only_applies_to_proxy_related_failures() {
        let policy = FetchPolicy {
            proxy: ProxyMode::Env,
            fallback_direct: true,
            ..FetchPolicy::default()
        };
        assert!(should_fallback_direct(&policy, FetchErrorKind::ProxyAuth));
        assert!(should_fallback_direct(&policy, FetchErrorKind::Connect));
        assert!(should_fallback_direct(&policy, FetchErrorKind::Timeout));
        assert!(should_fallback_direct(&policy, FetchErrorKind::Tls));
        assert!(!should_fallback_direct(&policy, FetchErrorKind::Other));

        // Never when the entry point is already direct.
        let direct = FetchPolicy {
            proxy: ProxyMode::Direct,
            fallback_direct: true,
            ..FetchPolicy::default()
        };
        assert!(!should_fallback_direct(&direct, FetchErrorKind::Connect));

        // Never when the caller opted out.
        let opted_out = FetchPolicy {
            proxy: ProxyMode::Env,
            fallback_direct: false,
            ..FetchPolicy::default()
        };
        assert!(!should_fallback_direct(&opted_out, FetchErrorKind::Connect));
    }

    #[test]
    fn direct_fallback_policy_drops_proxy_and_flag_but_keeps_the_rest() {
        let policy = FetchPolicy {
            proxy: ProxyMode::Explicit {
                url: "http://127.0.0.1:7891".to_string(),
                username: None,
                password: None,
            },
            fallback_direct: true,
            retries: 2,
            ..FetchPolicy::default()
        };
        let direct = direct_fallback_policy(&policy);
        assert_eq!(direct.proxy, ProxyMode::Direct);
        assert!(!direct.fallback_direct);
        assert_eq!(direct.retries, 2);
    }
}
