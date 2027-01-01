//! Declarative protocol flow executor (`auth_kind = declarative_flow`).
//!
//! Data-driven HTTP steps with variable templating, JSON/header extraction and
//! JSON channel inventory parsing. Kept intentionally small: primitives are
//! compiled in, flows can only compose them (no arbitrary code).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;
use tracing::{debug, info, warn};

pub struct FlowInput {
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: Value,
    // Credential/portal fields injected into flow variables (`{account}` etc.).
    pub account: String,
    pub password: String,
    pub stb_mac: String,
    pub stb_id: String,
    pub stb_ip: String,
    pub stb_authenticator: String,
    pub stb_type: String,
    pub eds_url: String,
    pub base_url: String,
}

pub struct FlowResult {
    pub rows: Vec<HashMap<String, String>>,
    pub final_url: String,
    pub bytes: usize,
    pub notes: Vec<String>,
}

fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b[2] & 0x3f) as usize] as char } else { '=' });
    }
    out
}

fn hex_lower(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Resolve `{var}` and `{fn:arg}` (md5/hex/base64/upper/lower, pipeline with `|`).
pub fn substitute(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let token = &after[..end];
        let (head, tail) = match token.split_once('|') {
            Some((h, t)) => (h, Some(t)),
            None => (token, None),
        };
        let mut v = if let Some((fname, arg)) = head.split_once(':') {
            if matches!(fname.trim(), "des3" | "des" | "aes") {
                if let Some((k, d)) = arg.split_once(':') {
                    let key = vars.get(k).cloned().unwrap_or_else(|| k.to_string());
                    let data = vars.get(d).cloned().unwrap_or_else(|| d.to_string());
                    crypto_hex(fname.trim(), &key, &data)
                } else {
                    format!("{{{token}}}")
                }
            } else {
                let base = vars.get(arg).cloned().unwrap_or_else(|| arg.to_string());
                apply_fn(fname, &base)
            }
        } else {
            vars.get(head).cloned().unwrap_or_else(|| format!("{{{head}}}"))
        };
        if let Some(tail) = tail {
            for f in tail.split('|') {
                v = apply_fn(f.trim(), &v);
            }
        }
        out.push_str(&v);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn key_bytes(key: &str, len: usize) -> Vec<u8> {
    let hex_ok = key.len() == len * 2 && key.chars().all(|c| c.is_ascii_hexdigit());
    if hex_ok {
        let mut out = Vec::with_capacity(len);
        let bytes = key.as_bytes();
        for i in 0..len {
            let h = (bytes[i * 2] as char).to_digit(16).unwrap_or(0) as u8;
            let l = (bytes[i * 2 + 1] as char).to_digit(16).unwrap_or(0) as u8;
            out.push((h << 4) | l);
        }
        return out;
    }
    let mut out = key.as_bytes().to_vec();
    out.resize(len, b'0');
    out.truncate(len);
    out
}

fn crypto_hex(fname: &str, key: &str, data: &str) -> String {
    match fname {
        "des3" => {
            let k = key_bytes(key, 24);
            let k: [u8; 24] = k.try_into().unwrap_or([0u8; 24]);
            hex_lower(&super::auth::des3_ecb_pkcs7_encrypt(&k, data.as_bytes()))
        }
        "des" => {
            let k = key_bytes(key, 8);
            let k: [u8; 8] = k.try_into().unwrap_or([0u8; 8]);
            hex_lower(&super::auth::des_ecb_pkcs5_encrypt(&k, data.as_bytes()))
        }
        "aes" => {
            let k = key_bytes(key, 16);
            let k: [u8; 16] = k.try_into().unwrap_or([0u8; 16]);
            hex_lower(&super::shanghai_portal::aes128_ecb_pkcs5_encrypt(&k, data.as_bytes()))
        }
        _ => String::new(),
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// URL without query/fragment for safe log context.
fn url_for_log(input: &str) -> String {
    let no_frag = input.split('#').next().unwrap_or(input);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    no_query.to_string()
}

fn url_origin(input: &str) -> String {
    let t = input.trim();
    if let Some(i) = t.find("://") {
        let rest = &t[i + 3..];
        let end = rest.find('/').unwrap_or(rest.len());
        return format!("{}://{}", &t[..i], &rest[..end]);
    }
    t.to_string()
}

fn apply_fn(fname: &str, input: &str) -> String {
    match fname.trim() {
        "md5" => hex_lower(&super::auth::md5_digest(input.as_bytes())),
        "hex" => hex_lower(input.as_bytes()),
        "base64" => b64_encode(input.as_bytes()),
        "urlencode" => url_encode(input),
        "origin" => url_origin(input),
        "upper" => input.to_uppercase(),
        "lower" => input.to_lowercase(),
        other => format!("{{{other}:{input}}}"),
    }
}

/// Evaluate `step.set` templates into variables (up to 3 passes so entries can
/// reference earlier computed variables regardless of JSON key order).
fn apply_sets(vars: &mut HashMap<String, String>, set: &serde_json::Map<String, Value>) {
    for _ in 0..3 {
        let mut changed = false;
        for (k, tpl) in set {
            if let Some(t) = tpl.as_str() {
                let val = substitute(t, vars);
                if !val.contains('{') && vars.get(k) != Some(&val) {
                    vars.insert(k.clone(), val);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn extract_value(spec: &Value, json: Option<&Value>, headers: &reqwest::header::HeaderMap) -> Option<String> {
    match spec.get("from").and_then(|v| v.as_str()).unwrap_or("json") {
        "json" => {
            let path = spec.get("path").and_then(|v| v.as_str())?;
            let v = super::noauth_portal::json_path(json?, path)?;
            Some(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
        }
        "header" => {
            let name = spec.get("name").and_then(|v| v.as_str())?;
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        }
        "between" | "html" | "js" => {
            let start = spec.get("start").and_then(|v| v.as_str())?;
            let body = spec.get("_body").and_then(|v| v.as_str())?;
            let after = body.split_once(start)?.1;
            match spec.get("end").and_then(|v| v.as_str()) {
                Some(end) => Some(after.split_once(end)?.0.to_string()),
                None => Some(after.to_string()),
            }
        }
        _ => None,
    }
}

pub async fn fetch_channels(input: &FlowInput) -> Result<FlowResult, String> {
    let started = std::time::Instant::now();
    let mut flow = input.config.get("flow").cloned().unwrap_or(Value::Null);
    let mut flow_source = "inline".to_string();
    if let Some(id) = flow.as_str().map(|s| s.trim().to_string()) {
        let id = id.as_str();
        if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            let mut candidates = Vec::new();
            if let Ok(dir) = std::env::var("OMNI_PORTAL_DATA_DIR") {
                candidates.push(std::path::PathBuf::from(dir).join("flows").join(format!("{id}.json")));
            }
            candidates.push(std::path::PathBuf::from("/etc/omni-iptv/flows").join(format!("{id}.json")));
            let mut loaded = false;
            for path in &candidates {
                if let Ok(raw) = std::fs::read_to_string(path) {
                    match serde_json::from_str::<Value>(&raw) {
                        Ok(v) => {
                            flow = v;
                            flow_source = path.display().to_string();
                            loaded = true;
                            debug!(flow_id = %id, path = %path.display(), "declarative flow loaded from file");
                            break;
                        }
                        Err(e) => {
                            warn!(flow_id = %id, path = %path.display(), error = %e, "declarative flow file JSON invalid");
                        }
                    }
                }
            }
            if !loaded {
                let looked: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
                warn!(flow_id = %id, candidates = %looked.join(", "), "declarative flow file not found");
            }
        }
    }
    let steps = flow
        .get("steps")
        .or_else(|| input.config.get("steps"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "declarative_flow 需要 config.flow.steps 数组".to_string())?;
    if steps.is_empty() || steps.len() > 64 {
        warn!(steps = steps.len(), "declarative flow step count out of range (1..=64)");
        return Err("declarative_flow steps 数量必须在 1..=64".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(input.timeout_secs.clamp(1, 300)))
        .build()
        .map_err(|e| e.to_string())?;
    let mut vars: HashMap<String, String> = HashMap::new();
    if let Some(m) = input.config.get("vars").and_then(|v| v.as_object()) {
        for (k, v) in m {
            if let Some(s) = v.as_str() { vars.insert(k.clone(), s.to_string()); }
        }
    }
    for key in ["eds_url", "stb_type", "base_url", "service_region"] {
        if let Some(s) = input.config.get(key).and_then(|v| v.as_str()) {
            vars.entry(key.to_string()).or_insert_with(|| s.to_string());
        }
    }
    // Credential/portal fields from the interface draft (config values win).
    let direct = [
        ("account", input.account.as_str()),
        ("password", input.password.as_str()),
        ("stb_mac", input.stb_mac.as_str()),
        ("stb_id", input.stb_id.as_str()),
        ("stb_ip", input.stb_ip.as_str()),
        ("stb_authenticator", input.stb_authenticator.as_str()),
        ("stb_type", input.stb_type.as_str()),
        ("eds_url", input.eds_url.as_str()),
        ("base_url", input.base_url.as_str()),
    ];
    for (k, v) in direct {
        let v = v.trim();
        if !v.is_empty() {
            vars.entry(k.to_string()).or_insert_with(|| v.to_string());
        }
    }
    if let Some(v) = vars.get("stb_id").cloned() {
        vars.entry("stb_sn".to_string()).or_insert(v);
    }
    if !vars.contains_key("rnd") {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        vars.insert("rnd".to_string(), (seed % 10_000_000).to_string());
    }
    if !vars.contains_key("key") {
        let fallback = input
            .config
            .get("fixed_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(input.password.trim());
        if !fallback.is_empty() {
            vars.insert("key".to_string(), fallback.to_string());
        }
    }
    let mut cookies: HashMap<String, String> = HashMap::new();
    info!(
        flow_source = %flow_source,
        steps = steps.len(),
        vars = vars.len(),
        timeout_secs = input.timeout_secs,
        "declarative flow start"
    );
    let mut last_url = String::new();
    let mut last_bytes = 0usize;
    let mut last_json: Option<Value> = None;
    let mut last_text = String::new();
    for (idx, step) in steps.iter().enumerate() {
        let step_id = step.get("id").and_then(|v| v.as_str()).unwrap_or("-");
        let step_started = std::time::Instant::now();
        let method = step.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
        let url_tpl = step
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                warn!(step = idx, step_id = %step_id, "declarative flow step missing url");
                format!("flow step {idx} 缺少 url")
            })?;
        let url = substitute(url_tpl, &vars);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            warn!(step = idx, step_id = %step_id, url = %url_for_log(&url), "declarative flow step url is not http(s)");
            return Err(format!("flow step {idx} url 必须以 http:// 或 https:// 开头"));
        }
        let m = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| {
                warn!(step = idx, step_id = %step_id, method = %method, "declarative flow step method invalid");
                format!("flow step {idx} method 无效：{method}")
            })?;
        debug!(step = idx, step_id = %step_id, method = %method, url = %url_for_log(&url), "declarative flow step request");
        let mut req = client.request(m, &url);
        if let Some(h) = step.get("headers").and_then(|v| v.as_object()) {
            for (k, v) in h {
                if let Some(s) = v.as_str() {
                    req = req.header(k, substitute(s, &vars));
                }
            }
        }
        if !cookies.is_empty() {
            let jar = cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req = req.header(reqwest::header::COOKIE, jar);
        }
        if let Some(body) = step.get("body") {
            let s = match body {
                Value::String(s) => substitute(s, &vars),
                other => other.to_string(),
            };
            req = req.body(s);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| {
                warn!(step = idx, step_id = %step_id, url = %url_for_log(&url), error = %super::fetch_http::redact_query_in_text(&e.to_string()), "declarative flow step request failed");
                format!("flow step {idx} 请求失败：{e}")
            })?;
        let status = resp.status().as_u16();
        if let Some(want) = step
            .get("assert")
            .and_then(|a| a.get("status"))
            .and_then(|v| v.as_u64())
        {
            if status as u64 != want {
                warn!(step = idx, step_id = %step_id, url = %url_for_log(&url), status, expected = want, "declarative flow status assertion failed");
                return Err(format!("flow step {idx} 状态码 {status} != 断言 {want}"));
            }
        }
        let resp_headers = resp.headers().clone();
        for v in resp_headers.get_all(reqwest::header::SET_COOKIE).iter() {
            if let Ok(s) = v.to_str() {
                if let Some(kv) = s.split(';').next() {
                    if let Some((k, val)) = kv.split_once('=') {
                        let k = k.trim();
                        if !k.is_empty() {
                            cookies.insert(k.to_string(), val.trim().to_string());
                        }
                    }
                }
            }
        }
        let text = resp
            .text()
            .await
            .map_err(|e| format!("flow step {idx} 读取响应失败：{e}"))?;
        last_bytes = text.len();
        last_text = text.clone();
        last_url = url;
        let json: Option<Value> = serde_json::from_str(&text).ok();
        if let Some(ext) = step.get("extract").and_then(|v| v.as_object()) {
            for (var, spec) in ext {
                if spec.get("from").and_then(|v| v.as_str()) == Some("url") {
                    vars.insert(var.clone(), last_url.clone());
                    debug!(step = idx, step_id = %step_id, var = %var, "declarative flow extracted url var");
                    continue;
                }
                let mut spec = spec.clone();
                if spec.get("from").and_then(|v| v.as_str()).map(|f| matches!(f, "between" | "html" | "js")).unwrap_or(false) {
                    if let Some(obj) = spec.as_object_mut() {
                        obj.insert("_body".to_string(), Value::String(text.clone()));
                    }
                }
                if let Some(v) = extract_value(&spec, json.as_ref(), &resp_headers) {
                    vars.insert(var.clone(), v);
                    debug!(step = idx, step_id = %step_id, var = %var, "declarative flow extracted var");
                } else {
                    warn!(step = idx, step_id = %step_id, var = %var, "declarative flow extract failed (var left unset)");
                }
            }
        }
        if let Some(set) = step.get("set").and_then(|v| v.as_object()) {
            apply_sets(&mut vars, set);
            let keys: Vec<&str> = set.keys().map(String::as_str).collect();
            debug!(step = idx, step_id = %step_id, vars = %keys.join(","), "declarative flow set vars evaluated");
        }
        debug!(
            step = idx,
            step_id = %step_id,
            status,
            bytes = last_bytes,
            cookies = cookies.len(),
            elapsed_ms = step_started.elapsed().as_millis() as u64,
            "declarative flow step ok"
        );
        last_json = json;
    }

    let parse = steps
        .last()
        .and_then(|s| s.get("parse"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if parse.get("format").and_then(|v| v.as_str()) == Some("ctc_setconfig") {
        let rows = super::iptv_interface::parse_portal_channels_public(&last_text);
        if rows.is_empty() {
            warn!(flow_source = %flow_source, bytes = last_bytes, "declarative flow ctc_setconfig parsed 0 channels");
        }
        info!(
            flow_source = %flow_source,
            rows = rows.len(),
            final_url = %url_for_log(&last_url),
            bytes = last_bytes,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "declarative flow finished"
        );
        return Ok(FlowResult { rows, final_url: last_url, bytes: last_bytes, notes: vec![] });
    }
    let channels_key = parse.get("channels_key").and_then(|v| v.as_str()).unwrap_or("channels");
    let arr = last_json
        .as_ref()
        .and_then(|j| super::noauth_portal::json_path(j, channels_key))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let name_field = parse.get("name_field").and_then(|v| v.as_str()).unwrap_or("name");
    let id_field = parse.get("id_field").and_then(|v| v.as_str()).unwrap_or("id");
    let url_fields: Vec<String> = parse
        .get("url_fields")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| vec!["url".to_string()]);
    let mut rows = Vec::new();
    for ch in arr {
        let mut row = HashMap::new();
        if let Some(v) = ch.get(name_field) {
            row.insert("ChannelName".to_string(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()));
        }
        if let Some(v) = ch.get(id_field) {
            row.insert("ChannelID".to_string(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()));
        }
        let mut urls: Vec<String> = Vec::new();
        for f in &url_fields {
            if let Some(v) = super::noauth_portal::json_path(&ch, f) {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        urls.push(s.trim().to_string());
                    }
                }
            }
        }
        if !urls.is_empty() {
            row.insert("ChannelURL".to_string(), urls.join("|"));
        }
        rows.push(row);
    }
    if rows.is_empty() {
        warn!(flow_source = %flow_source, channels_key = %channels_key, bytes = last_bytes, "declarative flow parsed 0 channels");
    }
    info!(
        flow_source = %flow_source,
        rows = rows.len(),
        final_url = %url_for_log(&last_url),
        bytes = last_bytes,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "declarative flow finished"
    );
    Ok(FlowResult { rows, final_url: last_url, bytes: last_bytes, notes: vec![] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_replaces_vars_and_functions() {
        let mut vars = HashMap::new();
        vars.insert("base".to_string(), "http://10.0.0.1".to_string());
        vars.insert("pwd".to_string(), "abc".to_string());
        assert_eq!(substitute("{base}/api?u={u}", &vars), "http://10.0.0.1/api?u={u}");
        assert_eq!(substitute("{md5:pwd}", &vars), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(substitute("{base64:pwd}", &vars), "YWJj");
        assert_eq!(substitute("{upper:pwd}", &vars), "ABC");
        assert_eq!(substitute("{md5:pwd|upper}", &vars), "900150983CD24FB0D6963F7D28E17F72");
        vars.insert("u".to_string(), "http://10.0.0.1:8080/EPG/x".to_string());
        assert_eq!(substitute("{origin:u}", &vars), "http://10.0.0.1:8080");
        assert_eq!(substitute("{urlencode:u}", &vars), "http%3A%2F%2F10.0.0.1%3A8080%2FEPG%2Fx");
        assert_eq!(url_for_log("http://h:8080/a?UserID=secret#f"), "http://h:8080/a");
        let d3 = substitute("{des3:pwd:data}", &vars);
        assert_eq!(d3.len(), 16, "4-byte plaintext -> one 8-byte block -> 16 hex chars");
        assert!(d3.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(substitute("{aes:pwd:data}", &vars).len(), 32); // AES block = 16 bytes
        assert_eq!(substitute("{des:pwd:data}", &vars).len(), 16);
    }

    #[test]
    fn apply_sets_resolves_dependent_vars_in_any_order() {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("rnd".into(), "123".into());
        vars.insert("token".into(), "tok".into());
        vars.insert("account".into(), "user".into());
        vars.insert("key".into(), "pwd".into());
        let set = serde_json::json!({
            "authenticator": "{des3:key:plain|upper}",
            "plain": "{rnd}${token}${account}$$CTC"
        });
        apply_sets(&mut vars, set.as_object().unwrap());
        assert_eq!(vars.get("plain").map(String::as_str), Some("123$tok$user$$CTC"));
        let auth = vars.get("authenticator").cloned().unwrap();
        assert_eq!(auth.len() % 16, 0);
        assert!(auth.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn executes_hwctc_style_flow_with_cookies_and_sets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut saw_cookie = false;
            let mut saw_auth = false;
            for i in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                if i >= 2 && req.contains("cookie: jsessionid=abc") {
                    saw_cookie = true;
                }
                if i == 2 && req.contains("authenticator=") {
                    saw_auth = true;
                }
                let (extra, body) = match i {
                    0 => ("", "ok"),
                    1 => (
                        "Set-Cookie: JSESSIONID=abc; Path=/\r\n",
                        "var EncryptToken = \"TOK\";",
                    ),
                    2 => ("", "ok"),
                    _ => (
                        "",
                        "<script>Authentication.CTCSetConfig('Channel','ChannelID=\"1\",ChannelName=\"CCTV1\",ChannelURL=\"rtp://239.1.1.1:5140\"');</script>",
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                    body.len(),
                    extra,
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
            (saw_cookie, saw_auth)
        });
        let config = serde_json::json!({
            "eds_url": format!("http://{}/EDS", addr),
            "flow": {
                "steps": [
                    {"id": "eds_login", "method": "POST", "url": "{eds_url}?UserID={account}&Action=Login", "assert": {"status": 200}, "extract": {"final_url": {"from": "url"}}, "set": {"base_url": "{origin:final_url}"}},
                    {"id": "auth_login", "method": "POST", "url": "{base_url}/EPG/jsp/authLoginHWCTC.jsp", "body": "UserID={account}&VIP=", "extract": {"encrypt_token": {"from": "between", "start": "EncryptToken = \"", "end": "\""}}, "set": {"plain": "{rnd}${encrypt_token}${account}${stb_id}${stb_ip}${stb_mac}$$CTC", "authenticator": "{des3:key:plain|upper}"}, "assert": {"status": 200}},
                    {"id": "valid_auth", "method": "POST", "url": "{base_url}/EPG/jsp/ValidAuthenticationHWCTC.jsp", "body": "UserID={account}&Authenticator={authenticator}", "assert": {"status": 200}},
                    {"id": "channels", "method": "POST", "url": "{base_url}/EPG/jsp/getchannellistHWCTC.jsp", "body": "UserID={account}&stbType={stb_type}", "parse": {"format": "ctc_setconfig"}}
                ]
            }
        });
        let input = FlowInput {
            bind_interface: String::new(),
            dns_server: String::new(),
            headers: String::new(),
            timeout_secs: 10,
            config,
            account: "user".into(),
            password: "pwd".into(),
            stb_mac: "50:01:6B:DC:AB:7E".into(),
            stb_id: "STBID".into(),
            stb_ip: "10.0.0.2".into(),
            stb_authenticator: String::new(),
            stb_type: "EC6108V9".into(),
            eds_url: String::new(),
            base_url: String::new(),
        };
        let res = fetch_channels(&input).await.expect("flow");
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].get("ChannelName").map(String::as_str), Some("CCTV1"));
        let (cookie, auth) = server.await.unwrap();
        assert!(cookie, "JSESSIONID cookie must be sent to later steps");
        assert!(auth, "authenticator must be computed before valid_auth");
    }
}
