//! Built-in + upgradable logo index (m3u-logos) for on-demand logo lookup.
//!
//! Unified data path:
//! - baseline: embedded `assets/logos/index/{stats,logos,aliases}.json`;
//! - runtime cache: `<parent(epg.logo.dir)>/logo-index/` (override with
//!   `OMNI_LOGO_INDEX_DIR`), written by [`upgrade`] and loaded on boot by
//!   [`load_from_dir`]. Upstream files come from `CGG888/m3u-logos` `data/`.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde_json::{json, Value};

const LOGOS_JSON: &str = include_str!("../assets/logos/index/logos.json");
const ALIASES_JSON: &str = include_str!("../assets/logos/index/aliases.json");
const STATS_JSON: &str = include_str!("../assets/logos/index/stats.json");
const CDN: &str = "https://gcore.jsdelivr.net/gh/CGG888/m3u-logos@main";
const PROXY: &str = "https://gh-proxy.com/https://raw.githubusercontent.com/CGG888/m3u-logos/main";
const INDEX_DIR_NAME: &str = "logo-index";
const INDEX_FILES: [&str; 3] = ["stats.json", "logos.json", "aliases.json"];

#[derive(Default)]
pub struct LogoIndex {
    pub by_name: HashMap<String, String>,
    pub by_alias: HashMap<String, String>,
    pub paths: HashMap<String, String>,
    pub built_at: String,
    /// `embedded` | `disk` | `upgraded`
    pub source: String,
}

static INDEX: OnceLock<RwLock<LogoIndex>> = OnceLock::new();

fn norm(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .replace([' ', '-', '_'], "")
        .replace("高清", "")
        .replace("hd", "")
        .replace("4k", "")
        .replace("超清", "")
}

fn parse(logos: &str, aliases: &str, stats: &str, source: &str) -> LogoIndex {
    let mut idx = LogoIndex {
        source: source.to_string(),
        ..LogoIndex::default()
    };
    if let Ok(v) = serde_json::from_str::<Value>(logos) {
        if let Some(arr) = v.get("logos").and_then(|x| x.as_array()) {
            for l in arr {
                let (Some(id), Some(name), Some(path)) = (
                    l.get("id").and_then(|x| x.as_str()),
                    l.get("name").and_then(|x| x.as_str()),
                    l.get("path").and_then(|x| x.as_str()),
                ) else {
                    continue;
                };
                if !path.starts_with("/tv/") && !path.starts_with("/radio/") {
                    continue;
                }
                idx.paths.insert(id.to_string(), path.to_string());
                idx.by_name
                    .entry(norm(name))
                    .or_insert_with(|| id.to_string());
                if let Some(a) = l.get("aliases").and_then(|x| x.as_array()) {
                    for al in a.iter().filter_map(|x| x.as_str()) {
                        idx.by_alias
                            .entry(norm(al))
                            .or_insert_with(|| id.to_string());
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
                        idx.by_alias
                            .entry(norm(name))
                            .or_insert_with(|| id.to_string());
                    }
                }
            }
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(stats) {
        idx.built_at = v
            .get("built_at")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
    }
    idx
}

fn embedded() -> LogoIndex {
    parse(LOGOS_JSON, ALIASES_JSON, STATS_JSON, "embedded")
}

fn index() -> &'static RwLock<LogoIndex> {
    INDEX.get_or_init(|| RwLock::new(embedded()))
}

/// Runtime logo-index directory, derived from the logo data root so the index
/// lives next to `[epg.logo].dir` instead of a second hard-coded location.
/// `OMNI_LOGO_INDEX_DIR` wins when set (tests / custom deployments).
pub fn data_dir(logo_dir: &str) -> PathBuf {
    if let Ok(v) = std::env::var("OMNI_LOGO_INDEX_DIR") {
        let v = v.trim();
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let p = Path::new(logo_dir.trim());
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(INDEX_DIR_NAME),
        _ => PathBuf::from(INDEX_DIR_NAME),
    }
}

fn read_dir_index(dir: &Path) -> Option<LogoIndex> {
    let stats = std::fs::read_to_string(dir.join(INDEX_FILES[0])).ok()?;
    let logos = std::fs::read_to_string(dir.join(INDEX_FILES[1])).ok()?;
    let aliases = std::fs::read_to_string(dir.join(INDEX_FILES[2])).ok()?;
    let parsed = parse(&logos, &aliases, &stats, "disk");
    if parsed.paths.is_empty() {
        return None;
    }
    Some(parsed)
}

/// Write the three index files atomically (tmp + rename) into `dir`.
fn write_dir(dir: &Path, stats: &str, logos: &str, aliases: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {}", dir.display(), e))?;
    for (name, body) in INDEX_FILES.iter().copied().zip([stats, logos, aliases]) {
        let tmp = dir.join(format!("{name}.tmp"));
        let dst = dir.join(name);
        std::fs::write(&tmp, body).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
        std::fs::rename(&tmp, &dst).map_err(|e| format!("rename {}: {}", dst.display(), e))?;
    }
    Ok(())
}

/// Load the runtime index from `dir`; when the directory has no index files the
/// embedded baseline is restored. Invalid files are reported and also fall back
/// to the embedded baseline.
pub fn load_from_dir(dir: &Path) -> Result<bool, String> {
    let has_any = INDEX_FILES.iter().any(|f| dir.join(f).is_file());
    if !has_any {
        if let Ok(mut guard) = index().write() {
            *guard = embedded();
        }
        return Ok(false);
    }
    match read_dir_index(dir) {
        Some(parsed) => {
            if let Ok(mut guard) = index().write() {
                *guard = parsed;
            }
            Ok(true)
        }
        None => {
            if let Ok(mut guard) = index().write() {
                *guard = embedded();
            }
            Err(format!(
                "{} 索引文件不完整或校验失败，已回退内置索引",
                dir.display()
            ))
        }
    }
}

pub fn stats(dir: &Path) -> Value {
    let idx = index().read().unwrap();
    json!({
        "built_at": idx.built_at,
        "entries": idx.paths.len(),
        "names": idx.by_name.len(),
        "aliases": idx.by_alias.len(),
        "cdn": CDN,
        "proxy": PROXY,
        "source": idx.source,
        "dir": dir.display().to_string(),
    })
}

/// Candidate spellings for a channel name: structured rules (CCTV code,
/// business/quality suffixes, region prefixes, type aliases). Only a unique
/// hit is accepted, so ambiguous names never get a wrong logo.
pub fn candidates(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    push(norm(name));
    let mut base = name.trim().to_string();
    for suf in [
        "时移专用",
        "时移",
        "回看",
        "备播",
        "测试",
        "精选",
        "专场",
        "轮播",
        "同播",
        "频道",
    ] {
        if let Some(v) = base.strip_suffix(suf) {
            base = v.trim().to_string();
        }
    }
    push(norm(&base));
    // CCTV-1综合 -> cctv1 ; keep '+' (CCTV-5+)
    let low = base.to_lowercase().replace(' ', "");
    if low.starts_with("cctv") {
        let rest = low[4..].trim_start_matches(['-', ' ', '_']);
        let num: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '+')
            .collect();
        if !num.is_empty() {
            push(format!("cctv{num}"));
        }
    }
    // 综合 -> 新闻综合 / 省前缀
    if base.ends_with("综合") && !base.ends_with("新闻综合") {
        push(norm(&format!("{}新闻综合", &base[..base.len() - 6])));
    }
    for p in [
        "广东", "广州", "深圳", "中山", "梅州", "阳江", "珠海", "东莞", "佛山", "惠州",
    ] {
        if !base.starts_with(p) {
            push(norm(&format!("{p}{base}")));
        }
    }
    for p in [
        "广东", "广州", "深圳", "中山", "梅州", "阳江", "珠海", "东莞",
    ] {
        if let Some(v) = base.strip_prefix(p) {
            if !v.is_empty() {
                push(norm(v));
            }
        }
    }
    if let Some(v) = base.strip_suffix("频道") {
        push(norm(v));
    }
    out
}

/// Resolve a channel name to an index path (`/tv/...png`); unique hit only.
pub fn resolve(name: &str) -> Option<String> {
    let idx = index().read().unwrap();
    let mut hits: Vec<String> = Vec::new();
    for c in candidates(name) {
        if let Some(id) = idx.by_alias.get(&c).or_else(|| idx.by_name.get(&c)) {
            if let Some(path) = idx.paths.get(id) {
                if !hits.contains(path) {
                    hits.push(path.clone());
                }
            }
        }
        if hits.len() > 1 {
            return None;
        }
    }
    if hits.len() == 1 {
        Some(hits.remove(0))
    } else {
        None
    }
}

pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            seg.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{:02X}", b)
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// All download URLs for an index path, in preference order (CDN -> proxy).
pub fn cdn_urls(path: &str) -> Vec<String> {
    let enc = encode_path(path);
    vec![format!("{CDN}{enc}"), format!("{PROXY}{enc}")]
}

/// Refresh the index from upstream (gcore -> gh-proxy), persist it to `dir`
/// and swap the in-memory index. Returns stats.
pub async fn upgrade(dir: &Path) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let mut last = String::new();
    for base in [CDN, PROXY] {
        let mut ok = true;
        let mut bodies = Vec::new();
        for f in ["stats.json", "logos.json", "aliases.json"] {
            match client.get(format!("{base}/data/{f}")).send().await {
                Ok(r) if r.status().is_success() => match r.text().await {
                    Ok(t) if t.len() <= 8 * 1024 * 1024 => bodies.push(t),
                    _ => {
                        ok = false;
                        last = format!("{f} 响应异常");
                        break;
                    }
                },
                Ok(r) => {
                    ok = false;
                    last = format!("{f} HTTP {}", r.status().as_u16());
                    break;
                }
                Err(e) => {
                    ok = false;
                    last = e.to_string();
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let parsed = parse(&bodies[1], &bodies[2], &bodies[0], "upgraded");
        if parsed.paths.is_empty() {
            last = "索引为空或校验失败".into();
            continue;
        }
        // Persist before swapping so the runtime index and disk cache never
        // diverge and a restart keeps the upgraded snapshot.
        write_dir(dir, &bodies[0], &bodies[1], &bodies[2])?;
        if let Ok(mut guard) = index().write() {
            *guard = parsed;
        }
        return Ok(stats(dir));
    }
    Err(format!("台标索引升级失败：{last}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_index_resolves_known_logo() {
        let s = stats(Path::new("/tmp/omni-logo-index"));
        assert_eq!(s["entries"], 4213);
        assert_eq!(s["source"], "embedded");
        assert_eq!(resolve("CCTV-1综合"), Some("/tv/CCTV1.png".to_string()));
        assert_eq!(resolve("CCTV-5+体育"), Some("/tv/CCTV5+.png".to_string()));
        assert_eq!(
            resolve("南方购物-精选"),
            Some("/tv/南方购物.png".to_string())
        );
        assert!(s["names"].as_u64().unwrap_or(0) > 0);
        assert!(s["aliases"].as_u64().unwrap_or(0) > 0);
        assert!(cdn_urls("/tv/CCTV1.png")[0].starts_with("https://gcore.jsdelivr.net/"));
    }

    #[test]
    fn cdn_urls_keep_cdn_then_proxy_order() {
        let urls = cdn_urls("/tv/CCTV1.png");
        assert_eq!(urls.len(), 2);
        assert!(urls[0].starts_with(CDN));
        assert!(urls[1].starts_with(PROXY));
        assert!(urls.iter().all(|u| u.ends_with("/tv/CCTV1.png")));
    }

    #[test]
    fn data_dir_follows_logo_data_root() {
        if std::env::var("OMNI_LOGO_INDEX_DIR").is_err() {
            assert_eq!(
                data_dir("/var/lib/omniiptv/logos"),
                PathBuf::from("/var/lib/omniiptv/logo-index")
            );
            assert_eq!(data_dir("logos"), PathBuf::from("logo-index"));
        }
    }

    #[test]
    fn disk_index_round_trips_through_runtime_dir() {
        let dir = std::env::temp_dir().join(format!(
            "omni-logo-index-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let stats_json = r#"{"built_at":"2027-01-01T00:00:00Z"}"#;
        let logos_json = r#"{"logos":[{"id":"tv-test","name":"测试频道","path":"/tv/测试.png","aliases":["测试别名"]}]}"#;
        let aliases_json = r#"{"aliases":{"tv":{"别名二":"tv-test"}}}"#;
        write_dir(&dir, stats_json, logos_json, aliases_json).expect("write");
        let parsed = read_dir_index(&dir).expect("read");
        assert_eq!(parsed.source, "disk");
        assert_eq!(parsed.built_at, "2027-01-01T00:00:00Z");
        assert_eq!(
            parsed.paths.get("tv-test").map(String::as_str),
            Some("/tv/测试.png")
        );
        assert!(parsed.by_alias.contains_key(&norm("测试别名")));
        assert!(parsed.by_alias.contains_key(&norm("别名二")));
        assert!(!dir.join("stats.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
