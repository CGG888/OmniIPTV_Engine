//! Declarative protocol flow executor (`auth_kind = declarative_flow`).
//!
//! Data-driven HTTP steps with variable templating, JSON/header extraction and
//! JSON channel inventory parsing. Kept intentionally small: primitives are
//! compiled in, flows can only compose them (no arbitrary code).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

pub struct FlowInput {
    pub bind_interface: String,
    pub dns_server: String,
    pub headers: String,
    pub timeout_secs: u64,
    pub config: Value,
}

pub struct FlowResult {
    pub rows: Vec<HashMap<String, String>>,
    pub final_url: String,
    pub bytes: usize,
    pub notes: Vec<String>,
}

pub fn substitute(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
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
        _ => None,
    }
}

pub async fn fetch_channels(input: &FlowInput) -> Result<FlowResult, String> {
    let flow = input.config.get("flow").cloned().unwrap_or(Value::Null);
    let steps = flow
        .get("steps")
        .or_else(|| input.config.get("steps"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "declarative_flow 需要 config.flow.steps 数组".to_string())?;
    if steps.is_empty() || steps.len() > 64 {
        return Err("declarative_flow steps 数量必须在 1..=64".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(input.timeout_secs.clamp(1, 300)))
        .build()
        .map_err(|e| e.to_string())?;
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut last_url = String::new();
    let mut last_bytes = 0usize;
    let mut last_json: Option<Value> = None;
    for (idx, step) in steps.iter().enumerate() {
        let method = step.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
        let url_tpl = step
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("flow step {idx} 缺少 url"))?;
        let url = substitute(url_tpl, &vars);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(format!("flow step {idx} url 必须以 http:// 或 https:// 开头"));
        }
        let m = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| format!("flow step {idx} method 无效：{method}"))?;
        let mut req = client.request(m, &url);
        if let Some(h) = step.get("headers").and_then(|v| v.as_object()) {
            for (k, v) in h {
                if let Some(s) = v.as_str() {
                    req = req.header(k, substitute(s, &vars));
                }
            }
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
            .map_err(|e| format!("flow step {idx} 请求失败：{e}"))?;
        if let Some(want) = step
            .get("assert")
            .and_then(|a| a.get("status"))
            .and_then(|v| v.as_u64())
        {
            if resp.status().as_u16() as u64 != want {
                return Err(format!(
                    "flow step {idx} 状态码 {} != 断言 {want}",
                    resp.status().as_u16()
                ));
            }
        }
        let resp_headers = resp.headers().clone();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("flow step {idx} 读取响应失败：{e}"))?;
        last_bytes = text.len();
        last_url = url;
        let json: Option<Value> = serde_json::from_str(&text).ok();
        if let Some(ext) = step.get("extract").and_then(|v| v.as_object()) {
            for (var, spec) in ext {
                if let Some(v) = extract_value(spec, json.as_ref(), &resp_headers) {
                    vars.insert(var.clone(), v);
                }
            }
        }
        last_json = json;
    }

    let parse = steps
        .last()
        .and_then(|s| s.get("parse"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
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
    Ok(FlowResult { rows, final_url: last_url, bytes: last_bytes, notes: vec![] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_replaces_vars() {
        let mut vars = HashMap::new();
        vars.insert("base".to_string(), "http://10.0.0.1".to_string());
        assert_eq!(substitute("{base}/api?u={u}", &vars), "http://10.0.0.1/api?u={u}");
    }
}
