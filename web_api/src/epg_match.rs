//! Unified EPG channel matcher shared by operator portals and third-party
//! XMLTV/DIYP feeds.
//!
//! Matching priority (first hit wins, no edit-distance guessing):
//! 1. `operator_id` exact: stored `epg_channel_id` == feed id (case-insensitive);
//! 2. `canonical_key`: both sides normalized through `canonical_channel_key`
//!    (CCTV family / 4K / quality / suffix variants converge);
//! 3. `display_key`: cleaned display name (whitespace/punctuation removed);
//! 4. legacy `norm_key`: alphanumeric lowercase (keeps `+` so CCTV5+ != CCTV5).

use std::collections::HashSet;

use omni_core_logic::epg_matcher::normalize_text;

/// Alphanumeric lowercase key with `+` preserved.
pub fn norm_key(s: &str) -> String {
    normalize_text(s)
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '+')
        .collect()
}

/// Cleaned display name used by operator/XMLTV comparisons.
pub fn display_key(name: &str) -> String {
    let norm = crate::iptv_interface::normalize_display_name(name);
    norm.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Canonical channel identity (lowercased for comparisons).
pub fn canonical_key(name: &str) -> String {
    crate::handlers::canonical_channel_key(name).to_lowercase()
}

/// One engine-channel -> feed-channel match.
#[derive(Debug, Clone)]
pub struct ChannelMatch {
    /// Engine channel handle (`logical_channels.number`).
    pub channel_pk: i64,
    /// Feed EPG key to store/keep for this channel.
    pub epg_key: String,
    /// Matched via the channel's tvg-id / operator id rather than its name.
    pub by_tvg: bool,
    pub confidence: f32,
}

/// Score one engine channel against one feed channel. Returns
/// `(priority, by_tvg, confidence)` where lower priority wins.
fn score_row(
    own_name: &str,
    own_tvg: Option<&str>,
    feed_id: &str,
    feed_names: &[String],
) -> Option<(u8, bool, f32)> {
    let fid = feed_id.trim();
    let own_tvg = own_tvg.map(str::trim).filter(|s| !s.is_empty());
    // 1) operator/feed id exact.
    if let Some(t) = own_tvg {
        if !fid.is_empty() && t.to_lowercase() == fid.to_lowercase() {
            return Some((1, true, 1.0));
        }
    }
    // 2) canonical key.
    let own_c = canonical_key(own_name);
    if !own_c.is_empty() {
        if !fid.is_empty() && canonical_key(fid) == own_c {
            return Some((2, false, 0.95));
        }
        if feed_names.iter().any(|n| canonical_key(n) == own_c) {
            return Some((2, false, 0.95));
        }
    }
    // 3) cleaned display name.
    let own_d = display_key(own_name);
    if !own_d.is_empty() && feed_names.iter().any(|n| display_key(n) == own_d) {
        return Some((3, false, 0.9));
    }
    // 4) legacy normalized key.
    let own_n = norm_key(own_name);
    if !own_n.is_empty() {
        if feed_names.iter().any(|n| norm_key(n) == own_n) {
            return Some((4, false, 0.85));
        }
        if !fid.is_empty() && norm_key(fid) == own_n {
            return Some((4, false, 0.85));
        }
    }
    None
}

/// Associate engine channels with XMLTV/DIYP feed channels.
pub fn associate_channels(
    own: &[(i64, String, Option<String>)],
    feed: &std::collections::HashMap<String, Vec<String>>,
) -> (Vec<ChannelMatch>, HashSet<String>) {
    let mut feed_rows: Vec<(&String, &Vec<String>)> = feed.iter().collect();
    feed_rows.sort_by(|a, b| a.0.cmp(b.0));
    let mut matches = Vec::new();
    let mut hits = HashSet::new();
    for (pk, name, tvg) in own {
        let mut best: Option<((u8, bool, f32), String)> = None;
        for (feed_id, names) in &feed_rows {
            let Some(score) = score_row(name, tvg.as_deref(), feed_id, names) else {
                continue;
            };
            let better = match &best {
                None => true,
                Some((cur, _)) => score.0 < cur.0,
            };
            if better {
                best = Some((score, (*feed_id).clone()));
            }
        }
        if let Some(((_, by_tvg, confidence), epg_key)) = best {
            matches.push(ChannelMatch {
                channel_pk: *pk,
                epg_key: epg_key.clone(),
                by_tvg,
                confidence,
            });
            hits.insert(epg_key);
        }
    }
    (matches, hits)
}

/// Matcher for operator portal channel names/ids against stored channels.
pub struct OperatorMatcher {
    rows: Vec<(i64, String, Option<String>)>,
}

impl OperatorMatcher {
    pub fn new(rows: &[(i64, String, Option<String>)]) -> Self {
        Self {
            rows: rows.to_vec(),
        }
    }

    /// Resolve one portal channel (`portal_name` + optional `portal_id`) to a
    /// stored channel; only rows carrying an `epg_channel_id` are targets.
    pub fn resolve(&self, portal_name: &str, portal_id: &str) -> Option<ChannelMatch> {
        let names = vec![portal_name.to_string()];
        let mut best: Option<((u8, f32), i64, String, bool)> = None;
        for (pk, name, tvg) in &self.rows {
            let Some(epg_key) = tvg
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                continue;
            };
            let Some((prio, by_tvg, conf)) =
                score_row(name, Some(&epg_key), portal_id, &names)
            else {
                continue;
            };
            let better = match &best {
                None => true,
                Some(((cur_prio, cur_conf), cur_pk, _, _)) => {
                    prio < *cur_prio || (prio == *cur_prio && (conf > *cur_conf || (conf == *cur_conf && *pk < *cur_pk)))
                }
            };
            if better {
                best = Some(((prio, conf), *pk, epg_key, by_tvg));
            }
        }
        best.map(|((_, conf), pk, epg_key, by_tvg)| ChannelMatch {
            channel_pk: pk,
            epg_key,
            by_tvg,
            confidence: conf,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn xmltv_matching_prefers_tvg_id_then_canonical_display_norm() {
        let mut feed = HashMap::new();
        feed.insert(
            "201500000063".to_string(),
            vec!["CCTV-1综合".to_string(), "CCTV1".to_string()],
        );
        feed.insert("other".to_string(), vec!["广东体育".to_string()]);
        let own = vec![
            (1, "CCTV1".to_string(), Some("201500000063".to_string())),
            (2, "广东体育超清".to_string(), None),
        ];
        let (m, hits) = associate_channels(&own, &feed);
        let m1 = m.iter().find(|x| x.channel_pk == 1).unwrap();
        assert_eq!(m1.epg_key, "201500000063");
        assert!(m1.by_tvg);
        let m2 = m.iter().find(|x| x.channel_pk == 2).unwrap();
        assert_eq!(m2.epg_key, "other");
        assert!(!m2.by_tvg);
        assert!(hits.contains("201500000063") && hits.contains("other"));
    }

    #[test]
    fn operator_id_wins_over_duplicate_display_names() {
        let rows = vec![
            (1, "湖南经视".to_string(), Some("201500000234".to_string())),
            (2, "湖南经视".to_string(), Some("201500000068".to_string())),
        ];
        let matcher = OperatorMatcher::new(&rows);
        assert_eq!(
            matcher.resolve("湖南经视", "").map(|m| m.epg_key).as_deref(),
            Some("201500000234")
        );
        assert_eq!(
            matcher.resolve("湖南经视", "201500000068").map(|m| m.epg_key).as_deref(),
            Some("201500000068")
        );
        assert_eq!(
            matcher.resolve("湖南经视", "999999999999").map(|m| m.epg_key).as_deref(),
            Some("201500000234")
        );
    }

    #[test]
    fn operator_names_match_canonical_and_quality_variants() {
        let rows = vec![
            (1, "CCTV-1综合".to_string(), Some("CCTV1".to_string())),
            (2, "CCTV-5+体育".to_string(), Some("CCTV5+".to_string())),
            (15, "广东4K".to_string(), Some("广东4k".to_string())),
            (18, "广东卫视4K".to_string(), Some("广东卫视4k".to_string())),
            (155, "深圳卫视4K".to_string(), Some("深圳卫视4k".to_string())),
        ];
        let matcher = OperatorMatcher::new(&rows);
        assert_eq!(
            matcher.resolve("CCTV -1综合高清", "").map(|m| m.epg_key).as_deref(),
            Some("CCTV1")
        );
        assert_eq!(
            matcher.resolve("CCTV-5＋体育高清-测试", "").map(|m| m.epg_key).as_deref(),
            Some("CCTV5+")
        );
        assert_eq!(
            matcher.resolve("广东4K超高清 窄色域 30", "").map(|m| m.epg_key).as_deref(),
            Some("广东4k")
        );
        assert_eq!(
            matcher.resolve("深圳卫视4k超高清", "").map(|m| m.epg_key).as_deref(),
            Some("深圳卫视4k")
        );
    }
}
