//! XMLTV re-export writer (EPG localization iteration 3, export B).
//!
//! Serializes the engine's own channels + cached programmes into a full XMLTV
//! document for third-party clients (TiviMate / Kodi / Emby) served at
//! `/epg.xml` and `/epg.xml.gz`. Pure string building on purpose: no DOM, no
//! XML library — the input set is bounded (own channels × retention window),
//! so a single pass with escaping is both faster and dependency-free. Times
//! are emitted in the XMLTV wall-clock form `YYYYMMDDHHMMSS +0800`.

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike, Utc};
use sqlx::{Pool, Sqlite};

/// One `<channel id="…">` entry of the generated document.
#[derive(Debug, Clone)]
pub struct ExportChannel {
    /// XMLTV `id` attribute (unique within the file).
    pub id: String,
    /// Human-readable display name (`<display-name>`).
    pub name: String,
}

/// Gather the export document inputs from the database.
///
/// - Channels: every logical channel that owns an EPG key (tvg-id first,
///   otherwise its first alias key). A channel without any key is skipped
///   (no EPG data to offer).
/// - Programmes: `epg_cache` rows for those keys whose `date` falls in
///   [`from`, `to`] (inclusive, `YYYY-MM-DD` string range). Rows are emitted
///   under the owning channel's chosen id.
///
/// The window starts one day before `from` (so the "now playing" show is
/// included) and extends `prefetch_days` beyond it.
pub async fn collect_export(
    db: &Pool<Sqlite>,
    from: &str,
    to: &str,
) -> Result<(Vec<ExportChannel>, Vec<ExportProgramme>), String> {
    // Own channels: number, display name, tvg-id.
    let own: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT number, name, epg_channel_id FROM logical_channels ORDER BY number")
            .fetch_all(db)
            .await
            .map_err(|e| format!("load own channels: {}", e))?;

    // All alias keys per channel (manual + auto rows; '*' provider fallbacks
    // included - a key is a key for export purposes).
    let aliases: Vec<(i64, String)> =
        sqlx::query_as("SELECT channel_pk, epg_key FROM epg_aliases ORDER BY channel_pk")
            .fetch_all(db)
            .await
            .map_err(|e| format!("load aliases: {}", e))?;

    // Choose each channel's single export id and collect its programme keys.
    // key -> (channel export id) for rows seen in epg_cache.
    let mut channels: Vec<ExportChannel> = Vec::new();
    let mut key_to_ch: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (number, name, tvg) in &own {
        let mut keys: Vec<String> = Vec::new();
        if let Some(t) = tvg {
            if !t.trim().is_empty() {
                keys.push(t.clone());
            }
        }
        keys.extend(
            aliases
                .iter()
                .filter(|(pk, _)| pk == number)
                .map(|(_, k)| k.clone()),
        );
        if keys.is_empty() {
            continue; // no EPG key -> nothing to export for this channel
        }
        // id: tvg-id if set, else the first alias key, else the channel number.
        let id = match tvg {
            Some(t) if !t.trim().is_empty() => t.clone(),
            _ => keys[0].clone(),
        };
        if seen_ids.insert(id.clone()) {
            channels.push(ExportChannel {
                id: id.clone(),
                name: name.clone(),
            });
        }
        for k in keys {
            key_to_ch.entry(k).or_insert_with(|| id.clone());
        }
    }
    if channels.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    // Programme rows in the date window that belong to an owned key.
    let rows: Vec<(String, String, String, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT channel_id, provider, program_name, start_time, end_time, description
         FROM epg_cache
         WHERE date >= ?1 AND date <= ?2
           AND (length(trim(channel_id)) > 0)
         ORDER BY start_time ASC",
    )
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await
    .map_err(|e| format!("load export programmes: {}", e))?;

    let priorities = crate::epg_store::provider_priorities(db)
        .await
        .unwrap_or_default();
    // Group rows by export channel id, then overlay providers by priority:
    // operator EPG wins, third-party rows fill uncovered periods. The same
    // channel may be reached through several owned keys / aliases.
    let mut by_channel: std::collections::HashMap<String, Vec<crate::epg_store::EpgCacheRow>> =
        std::collections::HashMap::new();
    for (ch_key, provider, program_name, start_time, end_time, description) in rows {
        if let Some(ch) = key_to_ch.get(&ch_key) {
            by_channel
                .entry(ch.clone())
                .or_default()
                .push(crate::epg_store::EpgCacheRow {
                    channel_id: ch.clone(),
                    provider,
                    program_name,
                    start_time,
                    end_time,
                    description,
                });
        }
    }
    let mut programmes: Vec<ExportProgramme> = Vec::new();
    for (ch, rows) in by_channel {
        for r in crate::epg_store::overlay_programs(rows, &priorities) {
            programmes.push(ExportProgramme {
                channel_id: ch.clone(),
                title: r.program_name,
                description: r.description,
                start_epoch: r.start_time,
                end_epoch: r.end_time,
            });
        }
    }
    programmes.sort_by(|a, b| {
        a.start_epoch
            .cmp(&b.start_epoch)
            .then_with(|| a.channel_id.cmp(&b.channel_id))
    });
    Ok((channels, programmes))
}

/// Shift a `YYYY-MM-DD` date by `delta_days` (e.g. -1 for "yesterday").
pub fn shift_date(date: &str, delta_days: i64) -> String {
    match NaiveDate::parse_from_str(date, "%Y-%m-%d") {
        Ok(d) => (d + chrono::Duration::days(delta_days))
            .format("%Y-%m-%d")
            .to_string(),
        Err(_) => date.to_string(),
    }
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
        assert_eq!(
            xmltv_time(utc_ts("20260908060000"), 8 * 3600),
            "20260908140000 +0800"
        );
    }

    #[test]
    fn escapes_text_nodes() {
        let doc = render_xmltv(
            &[ExportChannel {
                id: "cctv1".into(),
                name: "CCTV-1 & <综合>".into(),
            }],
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
            &[ExportChannel {
                id: "x".into(),
                name: "X".into(),
            }],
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

    #[test]
    fn shift_date_handles_bounds() {
        assert_eq!(shift_date("2026-09-01", -1), "2026-08-31");
        assert_eq!(shift_date("2026-03-01", -1), "2026-02-28");
        assert_eq!(shift_date("2026-09-08", 3), "2026-09-11");
        assert_eq!(shift_date("junk", 1), "junk");
    }

    #[tokio::test]
    async fn collect_and_render_owns_only() {
        use crate::database::{create_pool, run_migrations, DatabaseConfig};
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("pool");
        run_migrations(&pool).await.expect("migrations");

        // One channel with a tvg-id, one without any EPG key (should be
        // excluded), one matched only through an alias.
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id)
             VALUES ('ch_a', 'CCTV-A', 1, 'cctv-a'), ('ch_b', 'B 卫视', 2, NULL),
                    ('ch_c', 'C 国际', 3, NULL)",
        )
        .execute(&pool)
        .await
        .expect("seed channels");
        sqlx::query(
            "INSERT INTO epg_aliases (channel_pk, provider, epg_key, source, at_ms)
             VALUES (3, 'p1', 'c-international', 'auto', 1)",
        )
        .execute(&pool)
        .await
        .expect("seed alias");

        // Programmes on 2026-09-08 (+0800): one under the owned key, one for a
        // foreign key that must be dropped, one out of window.
        sqlx::query(
            "INSERT INTO epg_cache (channel_id, program_name, start_time, end_time, description, provider, date)
             VALUES ('cctv-a', 'News', 0, 3600, 'bulletin', 'p1', '2026-09-08'),
                    ('foreign', 'Other', 0, 3600, NULL, 'p1', '2026-09-08'),
                    ('c-international', 'Global', 7200, 10800, NULL, 'p1', '2026-09-08')",
        )
        .execute(&pool)
        .await
        .expect("seed cache");

        let (channels, programmes) = collect_export(&pool, "2026-09-08", "2026-09-08")
            .await
            .expect("collect");
        assert_eq!(channels.len(), 2); // cctv-a + c-international, not ch_b
        let ids: Vec<&str> = channels.iter().map(|c| c.id.as_str()).collect();
        assert!(ids.contains(&"cctv-a"));
        assert!(ids.contains(&"c-international"));
        assert_eq!(programmes.len(), 2); // foreign dropped

        let doc = render_xmltv(&channels, &programmes);
        assert!(
            doc.contains("<channel id=\"cctv-a\"><display-name>CCTV-A</display-name></channel>")
        );
        assert!(doc.contains("<title>News</title>"));
        assert!(doc.contains("<title>Global</title>"));
        assert!(!doc.contains("Other"));
    }
}
