//! XMLTV re-export writer (EPG localization iteration 3, export B).
//!
//! Serializes the engine's own channels + cached programmes into a full XMLTV
//! document for third-party clients (TiviMate / Kodi / Emby) served at
//! `/epg.xml` and `/epg.xml.gz`. Pure string building on purpose: no DOM, no
//! XML library — the input set is bounded (own channels × retention window),
//! so a single pass with escaping is both faster and dependency-free. Times
//! are emitted in the XMLTV wall-clock form `YYYYMMDDHHMMSS +0800`.

use chrono::{DateTime, FixedOffset, Utc};

/// One `<channel id="…">` entry of the generated document.
#[derive(Debug, Clone)]
pub struct ExportChannel {
    /// XMLTV `id` attribute (unique within the file).
    pub id: String,
    /// Human-readable display name (`<display-name>`).
    pub name: String,
}

/// One `<programme>` row of the generated document.
#[derive(Debug, Clone)]
pub struct ExportProgramme {
    /// Must reference an [`ExportChannel::id`] present in the same document.
    pub channel_id: String,
    pub title: String,
    pub description: Option<String>,
    /// UTC epochs (converted to the file offset on output).
    pub start_epoch: i64,
    pub end_epoch: i64,
}

/// Viewer-facing offset for the generated file (China standard time).
pub const EXPORT_OFFSET_SECS: i64 = 8 * 3600;

/// Escape a text node for XML (text content only; no attribute escaping here).
fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// `YYYYMMDDHHMMSS +0800` wall-clock token at the file offset for an epoch.
pub fn xmltv_time(epoch: i64, offset_secs: i64) -> String {
    let off = FixedOffset::east_opt(offset_secs as i32)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).expect("fixed offset"));
    match DateTime::<Utc>::from_timestamp(epoch, 0) {
        Some(dt) => {
            let l = dt.with_timezone(&off);
            format!(
                "{:04}{:02}{:02}{:02}{:02}{:02} +{:02}00",
                l.year(),
                l.month(),
                l.day(),
                l.hour(),
                l.minute(),
                l.second(),
                off.local_minus_utc() / 3600
            )
        }
        None => String::new(),
    }
}

/// Render a full XMLTV document from the own-channel list and programme rows.
///
/// Channels are emitted first (each with its display name), then every
/// programme. Callers guarantee programme `channel_id`s reference emitted
/// channels; the writer does not filter (duplicates or dangling refs are the
/// caller's responsibility).
pub fn render_xmltv(channels: &[ExportChannel], programmes: &[ExportProgramme]) -> String {
    let mut out = String::with_capacity(64 * 1024);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<tv generator-info-name=\"OmniIPTV Engine\">\n");
    for ch in channels {
        out.push_str("  <channel id=\"");
        out.push_str(&escape_xml(&ch.id));
        out.push_str("\"><display-name>");
        out.push_str(&escape_xml(&ch.name));
        out.push_str("</display-name></channel>\n");
    }
    for p in programmes {
        let start = xmltv_time(p.start_epoch, EXPORT_OFFSET_SECS);
        let stop = xmltv_time(p.end_epoch, EXPORT_OFFSET_SECS);
        if start.is_empty() || stop.is_empty() {
            continue;
        }
        out.push_str("  <programme start=\"");
        out.push_str(&start);
        out.push_str("\" stop=\"");
        out.push_str(&stop);
        out.push_str("\" channel=\"");
        out.push_str(&escape_xml(&p.channel_id));
        out.push_str("\">\n    <title>");
        out.push_str(&escape_xml(&p.title));
        out.push_str("</title>\n");
        if let Some(d) = &p.description {
            if !d.trim().is_empty() {
                out.push_str("    <desc>");
                out.push_str(&escape_xml(d));
                out.push_str("</desc>\n");
            }
        }
        out.push_str("  </programme>\n");
    }
    out.push_str("</tv>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDateTime;

    /// UTC epoch for a `YYYYMMDDHHMMSS` wall time in UTC (self-derived).
    fn utc_ts(s: &str) -> i64 {
        NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S")
            .unwrap()
            .and_utc()
            .timestamp()
    }

    #[test]
    fn time_token_uses_offset() {
        // 2026-09-08 06:00:00 UTC == 2026-09-08 14:00:00 +0800.
        assert_eq!(xmltv_time(utc_ts("20260908060000"), 8 * 3600), "20260908140000 +0800");
    }

    #[test]
    fn escapes_text_nodes() {
        let doc = render_xmltv(
            &[ExportChannel { id: "cctv1".into(), name: "CCTV-1 & <综合>".into() }],
            &[ExportProgramme {
                channel_id: "cctv1".into(),
                title: "A <B> & C".into(),
                description: Some("line <break> & more".into()),
                start_epoch: utc_ts("20260908060000"),
                end_epoch: utc_ts("20260908100000"),
            }],
        );
        assert!(doc.contains("CCTV-1 &amp; &lt;综合&gt;"));
        assert!(doc.contains("&lt;B&gt; &amp; C"));
        assert!(doc.contains("&lt;break&gt; &amp; more"));
        assert!(doc.contains("<programme start=\"20260908140000 +0800\""));
    }

    #[test]
    fn skips_bad_times() {
        let doc = render_xmltv(
            &[ExportChannel { id: "x".into(), name: "X".into() }],
            &[ExportProgramme {
                channel_id: "x".into(),
                title: "bad".into(),
                description: None,
                start_epoch: i64::MAX,
                end_epoch: 0,
            }],
        );
        assert!(!doc.contains("<programme"));
    }
}
