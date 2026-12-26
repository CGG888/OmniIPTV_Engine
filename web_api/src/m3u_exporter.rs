//! M3U playlist exporter
//!
//! Generates M3U8 playlists for IPTV clients and imports playlists.

use std::collections::{BTreeMap, HashMap};

/// M3U8 playlist entry
#[derive(Debug, Clone)]
pub struct M3uEntry {
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    pub group: Option<String>,
    pub tvg_id: Option<String>,
    /// Catch-up (回看) mode word for this entry (`catchup="default"`), already
    /// mapped onto this engine by the caller. `None` = no catch-up tags at all.
    pub catchup: Option<String>,
    /// `catchup-source="…"` template, already mapped onto this engine.
    pub catchup_source: Option<String>,
    /// `catchup-days="…"`.
    pub catchup_days: Option<u32>,
    /// Other `#EXTINF` attributes carried by the imported source (for example
    /// `tvg-source="组播"`), kept so an import → export round-trip never drops
    /// tags this engine does not interpret. `tag` is excluded because it is
    /// already represented by the `$tag` URL suffix.
    pub extra: BTreeMap<String, String>,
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
        for (k, v) in &self.extra {
            let key = k.trim().to_ascii_lowercase();
            if key.is_empty()
                || matches!(
                    key.as_str(),
                    "tvg-id"
                        | "tvg-name"
                        | "tvg-logo"
                        | "group-title"
                        | "catchup"
                        | "catchup-source"
                        | "catchup-days"
                        | "catchup-supported"
                        | "catchup-window-days"
                        | "tag"
                )
            {
                continue;
            }
            let value = v
                .replace('"', "'")
                .replace(['\r', '\n'], " ")
                .trim()
                .to_string();
            attrs.push(format!("{}=\"{}\"", key, value));
        }
        // Catch-up tags close the attribute list, so a playlist without them
        // keeps exactly the attribute order it had before they existed.
        if let Some(src) = self
            .catchup_source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mode = self
                .catchup
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("default");
            attrs.push(format!("catchup=\"{}\"", mode));
            attrs.push(format!("catchup-source=\"{}\"", src));
            if let Some(days) = self.catchup_days {
                attrs.push(format!("catchup-days=\"{}\"", days));
            }
        }

        if attrs.is_empty() {
            format!("#EXTINF:-1,{}\n{}\n", self.name, self.url)
        } else {
            format!(
                "#EXTINF:-1 {},{}\n{}\n",
                attrs.join(" "),
                self.name,
                self.url
            )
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
            if let Some(src) = &e.catchup_source {
                map.insert("catchup".to_string(), serde_json::json!(e.catchup));
                map.insert("catchup_source".to_string(), serde_json::json!(src));
                if let Some(days) = e.catchup_days {
                    map.insert("catchup_days".to_string(), serde_json::json!(days));
                }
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
    /// `catchup=` mode word (TiviMate / OTT Navigator convention).
    pub catchup: Option<String>,
    /// `catchup-source=` URL template, kept verbatim: the `${(b)…}` / `${(e)…}`
    /// placeholders are the **player's** syntax, not ours.
    pub catchup_source: Option<String>,
    /// `catchup-days=`.
    pub catchup_days: Option<u32>,
    /// `catchup-supported=` (P1-4): explicit capability declaration.
    pub catchup_supported: Option<bool>,
    /// `catchup-window-days=` (P1-4): operator's own window before the 7-day floor.
    pub catchup_window_days: Option<u32>,
    /// Every other `#EXTINF` attribute, lower-cased key → raw value. Kept so an
    /// import cannot silently drop what it does not understand yet (`tv_archive`,
    /// operator-private keys, …); empty for lists that carry none.
    pub extra: BTreeMap<String, String>,
}

impl ParsedM3uEntry {
    fn new(name: String) -> Self {
        Self {
            name,
            url: String::new(),
            logo: None,
            group: None,
            tvg_id: None,
            tvg_name: None,
            catchup: None,
            catchup_source: None,
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
            extra: BTreeMap::new(),
        }
    }

    /// Does this playlist line declare a catch-up URL template?
    pub fn has_catchup(&self) -> bool {
        self.catchup_source
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }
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
            let mut entry = current_extinf
                .take()
                .unwrap_or_else(|| ParsedM3uEntry::new("Unknown".to_string()));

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

    // The name starts after the **last comma outside quotes**. A plain
    // `rfind(',')` truncated the line inside quoted attribute values — operator
    // lists do carry commas there (`catchup-source="…?a=1,2"`).
    let (attrs_part, name) = match split_extinf_payload(line) {
        Some((attrs, name)) => (attrs, name),
        None => (line.trim(), "Unknown".to_string()),
    };

    let mut entry = ParsedM3uEntry::new(name);

    // Quote-aware scan: handles `key="v"`, `key='v'` and bare `key=v`, values
    // containing spaces or `=`, and ignores the leading duration token (`-1`).
    for (key, value) in parse_extinf_attrs(attrs_part) {
        apply_extinf_attr(&mut entry, &key, &value);
    }

    Some(entry)
}

/// Split the `#EXTINF:` payload into `(attributes, name)` at the last comma
/// that is **not** inside a quoted value. `None` when the payload has no comma
/// at all (no name part).
fn split_extinf_payload(line: &str) -> Option<(&str, String)> {
    let mut quote: Option<char> = None;
    let mut last_comma: Option<usize> = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                ',' => last_comma = Some(i),
                _ => {}
            },
        }
    }
    let pos = last_comma?;
    Some((line[..pos].trim(), line[pos + 1..].trim().to_string()))
}

/// Quote-aware `key=value` scanner for an `#EXTINF` attribute list.
///
/// Returns pairs in source order, keys lower-cased. Tokens without `=` (the
/// leading duration `-1`, stray words) are skipped.
fn parse_extinf_attrs(attrs: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes: Vec<char> = attrs.chars().collect();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip separators.
        while i < bytes.len() && bytes[i].is_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Key: up to `=` or whitespace.
        let key_start = i;
        while i < bytes.len() && bytes[i] != '=' && !bytes[i].is_whitespace() {
            i += 1;
        }
        let key: String = bytes[key_start..i].iter().collect();
        let mut j = i;
        while j < bytes.len() && bytes[j].is_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != '=' || key.is_empty() {
            // Not a `key=value` token: skip it (and whatever follows on this
            // token) and continue after the next whitespace.
            while i < bytes.len() && !bytes[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        i = j + 1; // step over '='
                   // Value: quoted (spaces/`=` allowed inside) or bare.
        let value = if i < bytes.len() && (bytes[i] == '"' || bytes[i] == '\'') {
            let q = bytes[i];
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let v: String = bytes[v_start..i].iter().collect();
            if i < bytes.len() {
                i += 1; // closing quote
            }
            v
        } else {
            let v_start = i;
            while i < bytes.len() && !bytes[i].is_whitespace() {
                i += 1;
            }
            bytes[v_start..i].iter().collect()
        };
        out.push((key.to_ascii_lowercase(), value));
    }
    out
}

/// Store one recognised `#EXTINF` attribute, keeping everything else in
/// [`ParsedM3uEntry::extra`].
fn apply_extinf_attr(entry: &mut ParsedM3uEntry, key: &str, value: &str) {
    match key {
        "tvg-id" => entry.tvg_id = Some(value.to_string()),
        "tvg-name" => {
            entry.tvg_name = Some(value.to_string());
            // Use tvg-name as name if name is "Unknown"
            if entry.name == "Unknown" {
                entry.name = value.to_string();
            }
        }
        "tvg-logo" => entry.logo = Some(value.to_string()),
        "group-title" => entry.group = Some(value.to_string()),
        "catchup" => entry.catchup = Some(value.to_string()),
        "catchup-source" => entry.catchup_source = Some(value.to_string()),
        "catchup-days" => entry.catchup_days = value.trim().parse::<u32>().ok(),
        "catchup-supported" => {
            entry.catchup_supported = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            };
        }
        "catchup-window-days" => {
            entry.catchup_window_days = value.trim().parse::<u32>().ok();
        }
        other => {
            entry.extra.insert(other.to_string(), value.to_string());
        }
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
            catchup: p.catchup.clone(),
            catchup_source: p.catchup_source.clone(),
            catchup_days: p.catchup_days,
            extra: p.extra.clone(),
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
        assert_eq!(
            entries[0].logo,
            Some("http://logo.com/cctv1.png".to_string())
        );
        assert_eq!(entries[0].group, Some("央视频道".to_string()));
        assert!(!entries[0].has_catchup());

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
        let content =
            "#EXTM3U\n#EXTINF:-1 tvg-logo=\"http://logo/x.png\",CCTV-1\nhttp://host/a.ts\n";
        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "CCTV-1");
        assert_eq!(entries[0].url, "http://host/a.ts");
        assert_eq!(entries[0].logo, Some("http://logo/x.png".to_string()));
    }

    /// The whole point of this module's rewrite: the catch-up trio survives.
    #[test]
    fn catchup_attributes_are_kept() {
        let content = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" catchup=\"default\" ",
            "catchup-source=\"http://gw/http/10.0.0.5:8080/ch/index.m3u8",
            "?starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}",
            "&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}\" catchup-days=\"7\" ",
            "catchup-supported=\"1\" catchup-window-days=\"3\",CCTV-1\n",
            "http://gw/http/10.0.0.5:8080/ch/index.m3u8?zte_offset=30\n"
        );
        let entries = parse_m3u(content).unwrap();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.name, "CCTV-1");
        assert_eq!(e.catchup.as_deref(), Some("default"));
        assert_eq!(e.catchup_days, Some(7));
        assert_eq!(e.catchup_supported, Some(true));
        assert_eq!(e.catchup_window_days, Some(3));
        assert!(e.has_catchup());
        // Placeholders and query are untouched, byte for byte.
        let src = e.catchup_source.as_deref().unwrap();
        assert!(
            src.contains("starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}"),
            "{src}"
        );
        assert!(
            src.contains("&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}"),
            "{src}"
        );
        // The live URL line is unaffected by the attributes above.
        assert_eq!(
            e.url,
            "http://gw/http/10.0.0.5:8080/ch/index.m3u8?zte_offset=30"
        );
    }

    /// A comma inside a quoted value must not truncate the name.
    #[test]
    fn comma_inside_a_quoted_value_does_not_cut_the_name() {
        let line = "#EXTINF:-1 tvg-logo=\"http://logo/x.png\" catchup-source=\"http://gw/a.ts?a=1,2\",频道 A";
        let e = parse_extinf(line).unwrap();
        assert_eq!(e.name, "频道 A");
        assert_eq!(e.logo.as_deref(), Some("http://logo/x.png"));
        assert_eq!(e.catchup_source.as_deref(), Some("http://gw/a.ts?a=1,2"));
    }

    /// Unquoted values and unknown attributes.
    #[test]
    fn unquoted_values_and_unknown_attributes_are_kept() {
        let line = "#EXTINF:-1 catchup=append tv_archive=1 ispcode=2,频道 B";
        let e = parse_extinf(line).unwrap();
        assert_eq!(e.name, "频道 B");
        assert_eq!(e.catchup.as_deref(), Some("append"));
        assert_eq!(e.extra.get("tv_archive").map(String::as_str), Some("1"));
        assert_eq!(e.extra.get("ispcode").map(String::as_str), Some("2"));
        // The plain duration token is not stored as an attribute.
        assert!(!e.extra.contains_key("-1"));
    }

    #[test]
    fn export_emits_catchup_tags_only_when_a_template_is_set() {
        let plain = M3uEntry {
            extra: Default::default(),
            name: "CCTV-1".into(),
            url: "http://engine/http/10.0.0.5:8080/a.ts".into(),
            logo: None,
            group: Some("央视".into()),
            tvg_id: Some("cctv1".into()),
            catchup: None,
            catchup_source: None,
            catchup_days: None,
        };
        let no_tag = plain.to_extinf();
        assert!(!no_tag.contains("catchup"), "{no_tag}");
        assert!(no_tag.contains("group-title=\"央视\""), "{no_tag}");

        let with_tag = M3uEntry {
            extra: Default::default(),
            catchup: Some("default".into()),
            catchup_source: Some("http://engine/http/gw/a.ts?starttime=${(b)YmdHMS}".into()),
            catchup_days: Some(7),
            ..plain.clone()
        };
        let out = with_tag.to_extinf();
        assert!(out.contains("catchup=\"default\""), "{out}");
        assert!(out.contains("catchup-days=\"7\""), "{out}");
        assert!(out.contains("${(b)YmdHMS}"), "{out}");

        // A template without an explicit mode still exports `catchup="default"`.
        let defaulted = M3uEntry {
            extra: Default::default(),
            catchup: None,
            catchup_source: Some("http://engine/http/gw/a.ts?x=1".into()),
            catchup_days: None,
            ..plain
        };
        let out = defaulted.to_extinf();
        assert!(out.contains("catchup=\"default\""), "{out}");
        assert!(!out.contains("catchup-days"), "{out}");
    }
}
