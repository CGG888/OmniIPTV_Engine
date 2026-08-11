//! M3U playlist exporter
//!
//! Generates M3U8 playlists for IPTV clients.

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
        if let Some(name) = &self.name {
            attrs.push(format!("tvg-name=\"{}\"", name));
        }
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
