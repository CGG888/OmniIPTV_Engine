//! XMLTV ingestion adapter (EPG localization iteration 1).
//!
//! Pull-based streaming parse of a full XMLTV document with quick-xml (never a
//! DOM): only `<programme>` elements are materialized, one at a time, and only
//! the rows whose `channel` attribute hits the caller-provided set of "own"
//! EPG keys are written to `epg_cache` ("ingest-time filtering" - storage only
//! scales with own channels x retention, never with the upstream feed size).
//!
//! Times: XMLTV `start`/`stop` are local wall times + optional offset
//! (`20260908060000 +0800`); every stored time is a UTC epoch (`i64`), and the
//! local `date` column is derived at ingest time from the provider offset.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use sqlx::{Acquire, Pool, Sqlite};

/// One parsed `<programme>` row (UTC epoch times).
#[derive(Debug, Clone)]
pub struct XmltvProgram {
    pub channel: String,
    pub title: String,
    pub description: Option<String>,
    pub start_epoch: i64,
    pub end_epoch: i64,
}

/// Outcome of one ingest round (used by job status/logging).
#[derive(Debug, Clone, Copy, Default)]
pub struct XmltvStats {
    /// `<programme>` elements seen in the feed.
    pub read: usize,
    /// Rows that matched an own channel key and were written/refreshed.
    pub kept: usize,
    /// DB rows actually inserted or updated (idempotent on re-fetch).
    pub changed: usize,
}

/// Decode the five standard XML entities (used for attribute values, which
/// quick-xml keeps raw; text content is already unescaped by `unescape()`).
fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn attr(e: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    for a in e.attributes().flatten() {
        if a.key.as_ref() == name {
            let raw = std::str::from_utf8(a.value.as_ref()).ok()?;
            return Some(unescape_xml(raw));
        }
    }
    None
}

/// Parse an XMLTV wall-clock token to a UTC epoch.
///
/// Accepts `YYYYMMDDHHMMSS` with an optional trailing offset
/// (`+0800`, `+08:00`, `-0530`, `Z`, or nothing => treat as UTC).
fn parse_tv_time(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let (dt_part, off_tok) = match t.find(' ') {
        Some(i) => t.split_at(i),
        None => (t, ""),
    };
    if dt_part.len() < 14 {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(&dt_part[..14], "%Y%m%d%H%M%S").ok()?;
    let off = parse_offset(off_tok.trim());
    Some(naive.and_utc().timestamp() - off)
}

/// Offset seconds for tokens `+0800`, `+08:00`, `Z`, `""` (=> 0) or `-0530`.
fn parse_offset(tok: &str) -> i64 {
    if tok.is_empty() || tok == "Z" || tok == "z" || tok == "UTC" {
        return 0;
    }
    let (sign, body) = match tok.as_bytes()[0] {
        b'+' => (1i64, &tok[1..]),
        b'-' => (-1i64, &tok[1..]),
        _ => (1i64, tok),
    };
    let digits: String = body.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return 0;
    }
    let hh: i64 = digits[..2].parse().unwrap_or(0);
    let mm: i64 = digits[2..4].parse().unwrap_or(0);
    sign * (hh * 3600 + mm * 60)
}

/// Local calendar date (`YYYY-MM-DD`) of an epoch at the provider offset.
fn date_for(epoch: i64, offset_secs: i64) -> String {
    let off = FixedOffset::east_opt(offset_secs as i32)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).expect("fixed offset"));
    match DateTime::<Utc>::from_timestamp(epoch, 0) {
        Some(dt) => dt.with_timezone(&off).format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

/// Full feed parsed in one pass: channel metadata + programmes.
#[derive(Debug, Clone)]
pub struct XmltvFeed {
    /// XMLTV `id` -> display names (first `<channel id="x"><display-name>`s).
    pub channels: HashMap<String, Vec<String>>,
    pub programmes: Vec<XmltvProgram>,
}

/// Single-pass parse of a full XMLTV document.
pub fn parse_xmltv_full(xml: &[u8]) -> Result<XmltvFeed, String> {
    let mut reader = Reader::from_reader(xml);
    reader.trim_text(true);
    let mut buf: Vec<u8> = Vec::new();
    let mut out: Vec<XmltvProgram> = Vec::new();
    let mut channels: HashMap<String, Vec<String>> = HashMap::new();

    // Per-`<programme>` accumulation state.
    let mut in_programme = false;
    let mut in_desc = false;
    let mut channel: Option<String> = None;
    let mut start_epoch: Option<i64> = None;
    let mut raw_end: Option<String> = None;
    let mut title = String::new();
    let mut desc = String::new();
    // Per-`<channel>` accumulation state (id -> first display-name(s)).
    let mut in_channel = false;
    let mut in_display = false;
    let mut channel_id: Option<String> = None;
    let mut cur_display = String::new();
    let mut display_names: Vec<String> = Vec::new();

    loop {
        buf.clear();
        let ev = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(e) => {
                return Err(format!(
                    "XML parse error at byte {}: {:?}",
                    reader.buffer_position(),
                    e
                ))
            }
        };
        match ev {
            Event::Eof => break,
            Event::Start(e) => match e.name().as_ref() {
                b"programme" => {
                    in_programme = true;
                    in_desc = false;
                    channel = attr(&e, b"channel");
                    start_epoch = attr(&e, b"start").and_then(|s| parse_tv_time(&s));
                    raw_end = attr(&e, b"stop");
                    title.clear();
                    desc.clear();
                }
                b"channel" => {
                    in_channel = true;
                    in_display = false;
                    channel_id = attr(&e, b"id");
                    cur_display.clear();
                    display_names.clear();
                }
                b"display-name" if in_channel => {
                    in_display = true;
                    cur_display.clear();
                }
                b"desc" if in_programme => in_desc = true,
                _ => {}
            },
            Event::Empty(e) if e.name().as_ref() == b"programme" => {
                // `<programme ... />` carries no title; keep only a valid range.
                if let (Some(ch), Some(start), Some(raw)) =
                    (attr(&e, b"channel"), attr(&e, b"start"), attr(&e, b"stop"))
                {
                    if let (Some(s), Some(ed)) = (parse_tv_time(&start), parse_tv_time(&raw)) {
                        if ed > s {
                            out.push(XmltvProgram {
                                channel: ch,
                                title: String::new(),
                                description: None,
                                start_epoch: s,
                                end_epoch: ed,
                            });
                        }
                    }
                }
            }
            Event::Text(t) if in_programme => {
                if let Ok(text) = t.unescape() {
                    if in_desc {
                        desc.push_str(text.trim());
                    } else if title.is_empty() {
                        title.push_str(text.trim());
                    }
                }
            }
            Event::Text(t) if in_display && in_channel => {
                if let Ok(text) = t.unescape() {
                    cur_display.push_str(text.trim());
                }
            }
            Event::End(e) => match e.name().as_ref() {
                b"programme" if in_programme => {
                    in_programme = false;
                    in_desc = false;
                    if let (Some(ch), Some(s), Some(raw)) =
                        (channel.take(), start_epoch.take(), raw_end.take())
                    {
                        if let Some(ed) = parse_tv_time(&raw) {
                            if ed > s {
                                out.push(XmltvProgram {
                                    channel: ch,
                                    title: title.trim().to_string(),
                                    description: {
                                        let d = desc.trim().to_string();
                                        if d.is_empty() {
                                            None
                                        } else {
                                            Some(d)
                                        }
                                    },
                                    start_epoch: s,
                                    end_epoch: ed,
                                });
                            }
                        }
                    }
                    channel = None;
                    start_epoch = None;
                    raw_end = None;
                }
                b"display-name" if in_display && in_channel => {
                    in_display = false;
                    let d = cur_display.trim().to_string();
                    if !d.is_empty() {
                        display_names.push(d);
                    }
                }
                b"channel" if in_channel => {
                    in_channel = false;
                    in_display = false;
                    if let Some(id) = channel_id.take() {
                        let names = display_names.clone();
                        if !names.is_empty() {
                            channels.insert(id, names);
                        }
                    }
                }
                b"desc" if in_desc => in_desc = false,
                _ => {}
            },
            _ => {}
        }
    }
    Ok(XmltvFeed {
        channels,
        programmes: out,
    })
}

/// Streaming parse of a full XMLTV document into programmes with valid times
/// (channel metadata is discarded by this lightweight entry point).
pub fn parse_xmltv(xml: &[u8]) -> Result<Vec<XmltvProgram>, String> {
    Ok(parse_xmltv_full(xml)?.programmes)
}

/// Lowercase-alphanumeric key for tolerant matching: strips qualifiers
/// (高清/超高清/4K/标清/括号…) via the shared epg_matcher normalize, then
/// keeps letters/digits only (so `CCTV-1` == `cctv1`).
fn norm_key(s: &str) -> String {
    let cleaned = crate::epg_matcher::normalize_text(s);
    cleaned
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// One engine-channel -> feed-channel association resolved at ingest time.
#[derive(Debug, Clone)]
pub struct OwnChannelMatch {
    /// Engine channel handle (`logical_channels.number`).
    pub channel_pk: i64,
    /// Feed EPG key to store/keep for this channel.
    pub epg_key: String,
    /// Matched via the channel's tvg-id rather than its display name.
    pub by_tvg: bool,
}

/// Associate engine channels with feed channels: exact equality on the
/// alphanumeric-normalized tvg-id or any display-name. Returns the matches
/// (for auto-alias persistence) and the set of feed keys to keep.
pub fn associate_channels(
    own: &[(i64, String, Option<String>)],
    feed: &HashMap<String, Vec<String>>,
) -> (Vec<OwnChannelMatch>, HashSet<String>) {
    let mut by_norm_id: HashMap<String, String> = HashMap::new();
    let mut by_norm_name: HashMap<String, String> = HashMap::new();
    for (id, names) in feed {
        let key = norm_key(id);
        if !key.is_empty() {
            by_norm_id.entry(key).or_insert_with(|| id.clone());
        }
        for n in names {
            let nk = norm_key(n);
            if !nk.is_empty() {
                by_norm_name.entry(nk).or_insert_with(|| id.clone());
            }
        }
    }

    let mut matches = Vec::new();
    let mut hits = HashSet::new();
    for (pk, name, tvg) in own {
        let mut done = false;
        if let Some(t) = tvg {
            let tk = norm_key(t);
            if !tk.is_empty() {
                if let Some(id) = by_norm_id.get(&tk) {
                    matches.push(OwnChannelMatch {
                        channel_pk: *pk,
                        epg_key: id.clone(),
                        by_tvg: true,
                    });
                    hits.insert(id.clone());
                    done = true;
                }
            }
        }
        if !done {
            let nk = norm_key(name);
            if !nk.is_empty() {
                if let Some(id) = by_norm_name.get(&nk) {
                    matches.push(OwnChannelMatch {
                        channel_pk: *pk,
                        epg_key: id.clone(),
                        by_tvg: false,
                    });
                    hits.insert(id.clone());
                }
            }
        }
    }
    (matches, hits)
}

/// Ingest one XMLTV feed: parse, filter to own keys, batch upsert in one
/// transaction (idempotent: re-fetching the same feed refreshes in place).
///
/// `own_keys` is the set of EPG keys this engine owns for `provider`
/// (`logical_channels.epg_channel_id` + manual `epg_aliases.epg_key`).
pub async fn ingest_xmltv(
    db: &Pool<Sqlite>,
    provider: &str,
    xml: &[u8],
    own_keys: &HashSet<String>,
    tz_offset_secs: i64,
) -> Result<XmltvStats, String> {
    let programs = parse_xmltv(xml)?;
    let parsed_len = programs.len();
    let filtered: Vec<XmltvProgram> = programs
        .iter()
        .filter(|p| own_keys.contains(&p.channel))
        .cloned()
        .collect();
    let mut stats = ingest_programs(db, provider, &filtered, tz_offset_secs).await?;
    stats.read = parsed_len;
    Ok(stats)
}

/// Write an already-parsed and own-filtered programme list in one idempotent
/// transaction. Split from [`ingest_xmltv`] so schedulers can run the
/// (CPU-bound) parse + own-key filter on `spawn_blocking` and only hand the
/// surviving rows to this async writer.
pub async fn ingest_programs(
    db: &Pool<Sqlite>,
    provider: &str,
    programs: &[XmltvProgram],
    tz_offset_secs: i64,
) -> Result<XmltvStats, String> {
    let mut stats = XmltvStats {
        read: programs.len(),
        kept: 0,
        changed: 0,
    };
    if programs.is_empty() {
        return Ok(stats);
    }

    let mut tx = db.begin().await.map_err(|e| format!("begin tx: {}", e))?;
    for p in programs {
        let date = date_for(p.start_epoch, tz_offset_secs);
        let res = sqlx::query(
            "INSERT INTO epg_cache
                 (channel_id, program_name, start_time, end_time, description, provider, date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(channel_id, provider, start_time) DO UPDATE SET
                 program_name = excluded.program_name,
                 end_time = excluded.end_time,
                 description = excluded.description,
                 date = excluded.date",
        )
        .bind(&p.channel)
        .bind(&p.title)
        .bind(p.start_epoch)
        .bind(p.end_epoch)
        .bind(&p.description)
        .bind(provider)
        .bind(&date)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("upsert row: {}", e))?;
        stats.changed += res.rows_affected() as usize;
        stats.kept += 1;
    }
    tx.commit().await.map_err(|e| format!("commit tx: {}", e))?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{create_pool, run_migrations, DatabaseConfig};

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="test" source-info-name="test">
  <channel id="CCTV-1"><display-name>CCTV-1 综合</display-name></channel>
  <channel id="other"><display-name>Other TV</display-name></channel>
  <programme start="20260908060000 +0800" stop="20260908063000 +0800" channel="CCTV-1">
    <title>News &amp; Weather</title>
    <desc>Morning bulletin</desc>
  </programme>
  <programme start="20260908070000 +0800" stop="20260908073000 +0800" channel="other">
    <title>Other show</title>
  </programme>
  <programme start="20260908080000" stop="20260908083000" channel="CCTV-1">
    <title>UTC-flavored show</title>
  </programme>
  <programme start="20260908090000 +0800" stop="20260908085000 +0800" channel="CCTV-1">
    <title>Backwards range</title>
  </programme>
</tv>
"#;

    #[test]
    fn parses_and_normalizes_times() {
        let progs = parse_xmltv(SAMPLE.as_bytes()).expect("parse");
        // Backwards range is dropped.
        assert_eq!(progs.len(), 3);
        let first = &progs[0];
        assert_eq!(first.channel, "CCTV-1");
        assert_eq!(first.title, "News & Weather");
        assert_eq!(first.description.as_deref(), Some("Morning bulletin"));
        // 2026-09-08 06:00 +0800 == 2026-09-07 22:00 UTC.
        let expect_utc = NaiveDateTime::parse_from_str("20260907220000", "%Y%m%d%H%M%S")
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(first.start_epoch, expect_utc);
        assert_eq!(first.end_epoch, expect_utc + 1800);
        // Offset-less token is treated as UTC.
        assert_eq!(
            progs[2].start_epoch,
            NaiveDateTime::parse_from_str("20260908080000", "%Y%m%d%H%M%S")
                .unwrap()
                .and_utc()
                .timestamp()
        );
    }

    #[tokio::test]
    async fn ingest_filters_and_is_idempotent() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("test pool");
        run_migrations(&pool).await.expect("migrations");

        let mut own: HashSet<String> = HashSet::new();
        own.insert("CCTV-1".to_string());

        let stats = ingest_xmltv(&pool, "t1", SAMPLE.as_bytes(), &own, 8 * 3600)
            .await
            .expect("ingest");
        // The backwards programme is rejected by the parser and is not counted.
        assert_eq!(stats.read, 3);
        // Only the two CCTV-1 programmes with valid ranges are kept.
        assert_eq!(stats.kept, 2);
        assert_eq!(stats.changed, 2);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM epg_cache WHERE provider = ?")
            .bind("t1")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 2);

        // Local date column is +0800-derived for the first programme.
        let date: String = sqlx::query_scalar(
            "SELECT date FROM epg_cache WHERE channel_id = ? AND start_time = ?",
        )
        .bind("CCTV-1")
        .bind(stats_kept_start(&pool).await)
        .fetch_one(&pool)
        .await
        .expect("date");
        assert_eq!(date, "2026-09-08");

        // Re-fetch is idempotent: same rows, refreshed in place.
        let again = ingest_xmltv(&pool, "t1", SAMPLE.as_bytes(), &own, 8 * 3600)
            .await
            .expect("re-ingest");
        assert_eq!(again.kept, 2);
        let count2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM epg_cache WHERE provider = ?")
            .bind("t1")
            .fetch_one(&pool)
            .await
            .expect("count2");
        assert_eq!(count2, 2);
    }

    async fn stats_kept_start(pool: &Pool<Sqlite>) -> i64 {
        let expect_utc = NaiveDateTime::parse_from_str("20260907220000", "%Y%m%d%H%M%S")
            .unwrap()
            .and_utc()
            .timestamp();
        let v: i64 = sqlx::query_scalar(
            "SELECT start_time FROM epg_cache WHERE channel_id = ?1 AND provider = ?2 AND start_time = ?3",
        )
        .bind("CCTV-1")
        .bind("t1")
        .bind(expect_utc)
        .fetch_optional(pool)
        .await
        .expect("row")
        .unwrap_or(expect_utc);
        v
    }

    #[test]
    fn full_parse_collects_channel_display_names() {
        let feed = parse_xmltv_full(SAMPLE.as_bytes()).expect("full parse");
        assert_eq!(feed.programmes.len(), 3);
        assert_eq!(feed.channels.len(), 2);
        assert_eq!(
            feed.channels.get("CCTV-1").map(|v| v.clone()),
            Some(vec!["CCTV-1 综合".to_string()])
        );
    }

    #[test]
    fn associate_matches_tvg_and_display_name() {
        let mut feed = HashMap::new();
        feed.insert("cctv1.cntv.cn".to_string(), vec!["CCTV-1 综合".to_string()]);
        feed.insert("hunantv".to_string(), vec!["湖南卫视".to_string()]);
        let own = vec![
            // tvg-id match
            (
                1i64,
                "CCTV-1 综合".to_string(),
                Some("cctv1.cntv.cn".to_string()),
            ),
            // display-name match only (no tvg-id)
            (2i64, "湖南卫视 高清".to_string(), None),
            // no match at all
            (3i64, "不存在频道".to_string(), None),
        ];
        let (matches, hits) = associate_channels(&own, &feed);
        assert_eq!(hits.len(), 2);
        assert!(hits.contains("cctv1.cntv.cn"));
        assert!(hits.contains("hunantv"));
        let tvg_match = matches.iter().find(|m| m.channel_pk == 1).expect("c1");
        assert!(tvg_match.by_tvg);
        let name_match = matches.iter().find(|m| m.channel_pk == 2).expect("c2");
        assert!(!name_match.by_tvg);
        assert_eq!(name_match.epg_key, "hunantv");
        assert!(!matches.iter().any(|m| m.channel_pk == 3));
    }
}
