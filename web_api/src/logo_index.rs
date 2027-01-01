//! Built-in + upgradable logo index (m3u-logos) for on-demand logo lookup.
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use serde_json::{json, Value};

const LOGOS_JSON: &str = include_str!("../assets/logos/index/logos.json");
const ALIASES_JSON: &str = include_str!("../assets/logos/index/aliases.json");
const STATS_JSON: &str = include_str!("../assets/logos/index/stats.json");
const CDN: &str = "https://gcore.jsdelivr.net/gh/CGG888/m3u-logos@main";
const PROXY: &str = "https://gh-proxy.com/https://raw.githubusercontent.com/CGG888/m3u-logos/main";

#[derive(Default)]
pub struct LogoIndex {
    pub by_name: HashMap<String, String>,
    pub by_alias: HashMap<String, String>,
    pub paths: HashMap<String, String>,
    pub built_at: String,
}

static INDEX: OnceLock<RwLock<LogoIndex>> = OnceLock::new();

fn norm(s: &str) -> String {
    s.trim().to_lowercase().replace([' ', '-', '_'], "").replace("高清", "").replace("hd", "").replace("4k", "").replace("超清", "")
}

fn parse(logos: &str, aliases: &str, stats: &str) -> LogoIndex {
    let mut idx = LogoIndex::default();
    if let Ok(v) = serde_json::from_str::<Value>(logos) {
        if let Some(arr) = v.get("logos").and_then(|x| x.as_array()) {
            for l in arr {
                let (Some(id), Some(name), Some(path)) = (
                    l.get("id").and_then(|x| x.as_str()),
                    l.get("name").and_then(|x| x.as_str()),
                    l.get("path").and_then(|x| x.as_str()),
                ) else { continue };
                if !path.starts_with("/tv/") && !path.starts_with("/radio/") { continue; }
                idx.paths.insert(id.to_string(), path.to_string());
                idx.by_name.entry(norm(name)).or_insert_with(|| id.to_string());
                if let Some(a) = l.get("aliases").and_then(|x| x.as_array()) {
                    for al in a.iter().filter_map(|x| x.as_str()) {
                        idx.by_alias.entry(norm(al)).or_insert_with(|| id.to_string());
                    }
                }
            }
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(aliases) {
        if let Some(map) = v.get("aliases").and_then(|x| x.as_object()) {
            for group in map.values().filter_map(|x| x.as_object()) {
                for (name, id) in group {
                    if let Some(id) = id.as_str() {
                        idx.by_alias.entry(norm(name)).or_insert_with(|| id.to_string());
                    }
                }
            }
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(stats) {
        idx.built_at = v.get("built_at").and_then(|x| x.as_str()).unwrap_or("").to_string();
    }
    idx
}

fn index() -> &'static RwLock<LogoIndex> {
    INDEX.get_or_init(|| RwLock::new(parse(LOGOS_JSON, ALIASES_JSON, STATS_JSON)))
}

pub fn stats() -> Value {
    let idx = index().read().unwrap();
    json!({"built_at": idx.built_at, "entries": idx.paths.len(), "names": idx.by_name.len(), "aliases": idx.by_alias.len(), "cdn": CDN, "proxy": PROXY})
}

/// Resolve a channel name to an index path (`/tv/...png`), exact then normalized.
pub fn resolve(name: &str) -> Option<String> {
    let idx = index().read().unwrap();
    let n = norm(name);
    let id = idx.by_alias.get(&n).or_else(|| idx.by_name.get(&n))?;
    idx.paths.get(id).cloned()
}

pub fn encode_path(path: &str) -> String {
    path.split('/').map(|seg| {
        seg.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) }).collect::<String>()
    }).collect::<Vec<_>>().join("/")
}

pub fn cdn_urls(path: &str) -> Vec<String> {
    let enc = encode_path(path);
    vec![format!("{CDN}{enc}"), format!("{PROXY}{enc}")]
}

/// Refresh the index from upstream (gcore -> gh-proxy -> raw). Returns stats.
pub async fn upgrade() -> Result<Value, String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build().map_err(|e| e.to_string())?;
    let mut last = String::new();
    for base in [CDN, PROXY] {
        let mut ok = true;
        let mut bodies = Vec::new();
        for f in ["stats.json", "logos.json", "aliases.json"] {
            match client.get(format!("{base}/data/{f}")).send().await {
                Ok(r) if r.status().is_success() => match r.text().await {
                    Ok(t) if t.len() <= 8 * 1024 * 1024 => bodies.push(t),
                    _ => { ok = false; last = format!("{f} 响应异常"); break; }
                },
                Ok(r) => { ok = false; last = format!("{f} HTTP {}", r.status().as_u16()); break; }
                Err(e) => { ok = false; last = e.to_string(); break; }
            }
        }
        if !ok { continue; }
        let parsed = parse(&bodies[1], &bodies[2], &bodies[0]);
        if parsed.paths.is_empty() { last = "索引为空或校验失败".into(); continue; }
        if let Ok(mut guard) = index().write() { *guard = parsed; }
        return Ok(stats());
    }
    Err(format!("台标索引升级失败：{last}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_index_resolves_known_logo() {
        let s = stats();
        assert_eq!(s["entries"], 4213);
        assert!(s["names"].as_u64().unwrap_or(0) > 0);
        assert!(s["aliases"].as_u64().unwrap_or(0) > 0);
        assert!(cdn_urls("/tv/CCTV1.png")[0].starts_with("https://gcore.jsdelivr.net/"));
    }
}
