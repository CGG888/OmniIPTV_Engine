//! M3U playlist exporter
//!
//! Generates M3U8 playlists for IPTV clients and imports playlists.

use std::collections::HashMap;

/// M3U8 playlist entry
#[derive(Debug, Clone)]
pub struct M3uEntry {
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    pub group: Option<String>,
    pub tvg_id: Option<String>,
}

impl M3uEntry {
    pub fn to_extinf(&self) -> String {
        let mut attrs = Vec::new();

        if let Some(id) = &self.tvg_id {
            attrs.push(format!("tvg-id=\"{}\"", id));
        }
        attrs.push(format!("tvg-name=\"{}\"", self.name));
        if let Some(logo) = &self.logo {
            attrs.push(format!("tvg-logo=\"{}\"", logo));
        }
        if let Some(group) = &self.group {
            attrs.push(format!("group-title=\"{}\"", group));
        }

        if attrs.is_empty() {
            format!("#EXTINF:-1,{}\n{}\n", self.name, self.url)
        } else {
            format!("#EXTINF:-1 {},{}\n{}\n", attrs.join(" "), self.name, self.url)
        }
    }
}

/// Export channels to M3U8 format
pub fn export_m3u8(entries: &[M3uEntry]) -> String {
    let mut output = String::from("#EXTM3U\n\n");

    for entry in entries {
        output.push_str(&entry.to_extinf());
        output.push('\n');
    }

    output
}

/// Export to structured JSON (for API)
pub fn export_json(entries: &[M3uEntry]) -> Vec<HashMap<String, serde_json::Value>> {
    entries
        .iter()
        .map(|e| {
            let mut map = HashMap::new();
            map.insert("name".to_string(), serde_json::json!(e.name));
            map.insert("url".to_string(), serde_json::json!(e.url));
            if let Some(logo) = &e.logo {
                map.insert("logo".to_string(), serde_json::json!(logo));
            }
            if let Some(group) = &e.group {
                map.insert("group".to_string(), serde_json::json!(group));
            }
            map
        })
        .collect()
}

// ============================================================================
// M3U Import
// ============================================================================

/// Parsed M3U entry with all attributes
#[derive(Debug, Clone)]
pub struct ParsedM3uEntry {
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    pub group: Option<String>,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
}

/// Import result
#[derive(Debug)]
pub struct ImportResult {
    pub total: usize,
    pub imported: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Parse M3U content and extract entries
pub fn parse_m3u(content: &str) -> Result<Vec<ParsedM3uEntry>, String> {
    let mut entries = Vec::new();
    let mut current_extinf: Option<ParsedM3uEntry> = None;

    for line in content.lines() {
        let line = line.trim();

        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }

        if line.starts_with("#EXTINF:") {
            // Parse EXTINF line
            if let Some(mut entry) = parse_extinf(line) {
                // Real-world lists also write the stream URL on the `#EXTINF:`
                // line itself (`#EXTINF:-1 http://host/stream/123`, or
                // `#EXTINF:-1,Name http://host/stream/123`). Such an entry is
                // complete without a following URL line.
                if let Some(url) = inline_url(line) {
                    entry.url = url.clone();
                    // `#EXTINF:-1,Name http://host/x`: the URL is part of the
                    // parsed title, so drop it from the display name.
                    if let Some(stripped) = entry.name.strip_suffix(&url) {
                        entry.name = stripped.trim().to_string();
                    }
                    if entry.name == "Unknown" || entry.name.is_empty() {
                        entry.name = extract_name_from_url(&entry.url);
                    }
                    entries.push(entry);
                    current_extinf = None;
                    continue;
                }
                current_extinf = Some(entry);
            }
        } else if line.starts_with('#') {
            // Skip other comments
            continue;
        } else if !line.is_empty() {
            // This is a URL
            let mut entry = current_extinf.take()
                .unwrap_or(ParsedM3uEntry {
                    name: "Unknown".to_string(),
                    url: String::new(),
                    logo: None,
                    group: None,
                    tvg_id: None,
                    tvg_name: None,
                });

            entry.url = line.to_string();

            // If name is still empty or "Unknown", try to extract from URL or use default
            if entry.name == "Unknown" || entry.name.is_empty() {
                entry.name = extract_name_from_url(&entry.url);
            }

            entries.push(entry);
        }
    }

    Ok(entries)
}

/// Parse #EXTINF line
fn parse_extinf(line: &str) -> Option<ParsedM3uEntry> {
    // Format: #EXTINF:-1 [attributes],name
    // or: #EXTINF:-1,name

    let line = line.strip_prefix("#EXTINF:")?;

    // Find the comma before the name
    let (attrs_part, name) = if let Some(pos) = line.rfind(',') {
        let name = line[pos + 1..].trim().to_string();
        (line[..pos].trim(), name)
    } else {
        (line.trim(), "Unknown".to_string())
    };

    let mut entry = ParsedM3uEntry {
        name,
        url: String::new(),
        logo: None,
        group: None,
        tvg_id: None,
        tvg_name: None,
    };

    // Parse attributes (they come before the name, so in attrs_part)
    // Attributes format: tvg-id="xxx" tvg-name="xxx" tvg-logo="xxx" group-title="xxx"
    for attr in attrs_part.split_whitespace() {
        if attr.starts_with("tvg-id=") {
            entry.tvg_id = extract_quoted_value(attr, "tvg-id=");
        } else if attr.starts_with("tvg-name=") {
            entry.tvg_name = extract_quoted_value(attr, "tvg-name=");
            // Use tvg-name as name if name is "Unknown"
            if entry.name == "Unknown" {
                if let Some(ref n) = entry.tvg_name {
                    entry.name = n.clone();
                }
            }
        } else if attr.starts_with("tvg-logo=") {
            entry.logo = extract_quoted_value(attr, "tvg-logo=");
        } else if attr.starts_with("group-title=") {
            entry.group = extract_quoted_value(attr, "group-title=");
        }
    }

    Some(entry)
}

/// Extract quoted value from attribute
fn extract_quoted_value(attr: &str, prefix: &str) -> Option<String> {
    let val = attr.strip_prefix(prefix)?;
    if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
        Some(val[1..val.len() - 1].to_string())
    } else if val.starts_with('"') {
        // Handle unclosed quote
        Some(val[1..].to_string())
    } else {
        None
    }
}

/// Stream URL written on the `#EXTINF:` line itself, if any.
///
/// Only the last whitespace-separated token is considered, and only when it
/// starts with a known stream scheme — so a channel name, a `tvg-logo="http…"`
/// attribute or a bare title never matches. `#EXTINF:-1 http://host/x,Name`
/// (name after the URL) is understood as well.
fn inline_url(line: &str) -> Option<String> {
    let token = line.split_whitespace().last()?;
    let token = token.split(',').next().unwrap_or(token);
    let lower = token.to_ascii_lowercase();
    const SCHEMES: [&str; 6] = [
        "http://", "https://", "rtsp://", "rtmp://", "rtp://", "udp://",
    ];
    SCHEMES
        .iter()
        .any(|scheme| lower.starts_with(scheme))
        .then(|| token.to_string())
}

/// Extract a readable name from URL for display
fn extract_name_from_url(url: &str) -> String {
    // Try to extract meaningful part from URL
    if let Some(pos) = url.rfind('/') {
        let part = &url[pos + 1..];
        // Remove common extensions
        let name = part
            .trim_end_matches(".m3u8")
            .trim_end_matches(".m3u")
            .trim_end_matches(".ts")
            .trim_end_matches(".mp4");
        if !name.is_empty() {
            return name.replace('_', " ").replace('-', " ");
        }
    }
    "Unknown".to_string()
}

/// Convert parsed entries to M3uEntry for export
pub fn to_m3u_entries(parsed: &[ParsedM3uEntry]) -> Vec<M3uEntry> {
    parsed
        .iter()
        .map(|p| M3uEntry {
            name: p.name.clone(),
            url: p.url.clone(),
            logo: p.logo.clone(),
            group: p.group.clone(),
            tvg_id: p.tvg_id.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_m3u() {
        let content = r#"#EXTM3U
#EXTINF:-1 tvg-id="CCTV1" tvg-name="CCTV1" tvg-logo="http://logo.com/cctv1.png" group-title="央视频道",CCTV-1 综合
http://example.com/cctv1
#EXTINF:-1,测试频道
http://example.com/test
"#;

        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].name, "CCTV-1 综合");
        assert_eq!(entries[0].url, "http://example.com/cctv1");
        assert_eq!(entries[0].tvg_id, Some("CCTV1".to_string()));
        assert_eq!(entries[0].logo, Some("http://logo.com/cctv1.png".to_string()));
        assert_eq!(entries[0].group, Some("央视频道".to_string()));

        assert_eq!(entries[1].name, "测试频道");
        assert_eq!(entries[1].url, "http://example.com/test");
    }

    #[test]
    fn test_parse_m3u_with_unknown_name() {
        let content = r#"#EXTM3U
#EXTINF:-1 http://example.com/stream/123
"#;

        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "123");
        assert_eq!(entries[0].url, "http://example.com/stream/123");
    }

    #[test]
    fn test_parse_m3u_inline_url_with_name() {
        // URL on the EXTINF line *and* a name in front of it.
        let content = "#EXTM3U\n#EXTINF:-1,频道A http://example.com/live/a.ts\n";
        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "频道A");
        assert_eq!(entries[0].url, "http://example.com/live/a.ts");

        // A `tvg-logo` attribute is not mistaken for a stream URL.
        let content = "#EXTM3U\n#EXTINF:-1 tvg-logo=\"http://logo/x.png\",CCTV-1\nhttp://host/a.ts\n";
        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "CCTV-1");
        assert_eq!(entries[0].url, "http://host/a.ts");
        assert_eq!(entries[0].logo, Some("http://logo/x.png".to_string()));
    }
}
