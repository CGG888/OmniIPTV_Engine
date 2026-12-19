//! EPG matcher with FTS5 and Levenshtein distance
//!
//! Implements three-layer cleaning strategy:
//! 1. Basic text normalization
//! 2. SQLite FTS5 with trigram tokenizer (for Chinese)
//! 3. Levenshtein distance fallback
//!
//! **Key Features from Documentation:**
//! - FTS5 tokenizer='trigram' for Chinese support
//! - Levenshtein distance ≤ 5 for fuzzy matching
//! - Pre-computed offline calculation for production

use std::collections::HashMap;
use tracing::debug;

/// Text normalization rules from documentation
///
/// Previously implemented with the `regex` crate, but every rule here is either
/// a literal substring replacement, a whitespace collapse or a "drop what is
/// inside a bracket pair" scan — the regex engine cost ~0.3 MB of binary for no
/// extra expressiveness (and the size budget is tight). The order of the rules
/// is significant and kept identical.
pub fn normalize_text(name: &str) -> String {
    let mut result = name.to_string();

    // Remove common suffixes (order matters - longer patterns first)
    for literal in [
        "高清",
        "超高清",
        "4K",
        "标清",
        "数字",
        "广播",
        "测试版",
        "广播电",
    ] {
        result = result.replace(literal, "");
    }
    // Collapse multiple whitespace into one space (regex `\s+` -> " ").
    result = collapse_whitespace(&result);
    // Chinese parentheses, then regular parentheses, then brackets.
    result = strip_delimited(&result, '（', '）');
    result = strip_delimited(&result, '(', ')');
    result = strip_delimited(&result, '[', ']');

    result.trim().to_string()
}

/// Replace every run of whitespace characters with a single ASCII space.
fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_run = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    out
}

/// Drop `open ... close` spans (shortest match, like `open[^close]*close`).
/// An unmatched opener is left untouched.
fn strip_delimited(input: &str, open: char, close: char) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == open {
            if let Some(rel) = chars[i + 1..].iter().position(|&c| c == close) {
                i += rel + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Calculate Levenshtein distance
pub fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    let m = s1.chars().count();
    let n = s2.chars().count();

    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    // Use usize for the matrix to avoid overflow
    let mut matrix = vec![vec![0usize; n + 1]; m + 1];

    // Initialize first column
    for i in 0..=m {
        matrix[i][0] = i;
    }

    // Initialize first row
    for j in 0..=n {
        matrix[0][j] = j;
    }

    // Fill matrix
    let s1_chars: Vec<char> = s1.chars().collect();
    let s2_chars: Vec<char> = s2.chars().collect();

    for i in 1..=m {
        for j in 1..=n {
            let cost = if s1_chars[i - 1] == s2_chars[j - 1] {
                0
            } else {
                1
            };
            matrix[i][j] = (matrix[i - 1][j] + 1)
                .min(matrix[i][j - 1] + 1)
                .min(matrix[i - 1][j - 1] + cost);
        }
    }

    matrix[m][n]
}

/// EPG Matcher configuration
#[derive(Debug, Clone)]
pub struct EpgMatcherConfig {
    /// Maximum Levenshtein distance for fuzzy matching
    pub max_levenshtein_distance: usize,
    /// Enable FTS5 exact matching
    pub enable_fts5: bool,
}

impl Default for EpgMatcherConfig {
    fn default() -> Self {
        Self {
            max_levenshtein_distance: 5,
            enable_fts5: true,
        }
    }
}

/// EPG Matcher with three-layer strategy
pub struct EpgMatcher {
    config: EpgMatcherConfig,
    /// Cache of normalized names
    normalized_cache: HashMap<String, String>,
    /// Cache of match results
    match_cache: HashMap<String, MatchResult>,
}

/// Match result
#[derive(Debug, Clone)]
pub struct MatchResult {
    pub original: String,
    pub normalized: String,
    pub matched_channel: Option<String>,
    pub match_type: MatchType,
    pub confidence: f32,
}

/// Type of match
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MatchType {
    /// Exact match after normalization
    Exact,
    /// FTS5 full-text search match
    Fts5,
    /// Levenshtein fuzzy match
    Fuzzy,
    /// No match found
    None,
}

impl EpgMatcher {
    pub fn new(config: EpgMatcherConfig) -> Self {
        Self {
            config,
            normalized_cache: HashMap::new(),
            match_cache: HashMap::new(),
        }
    }

    /// Normalize a channel name (Step A)
    pub fn normalize(&mut self, name: &str) -> String {
        if let Some(cached) = self.normalized_cache.get(name) {
            return cached.clone();
        }

        let normalized = normalize_text(name);
        self.normalized_cache
            .insert(name.to_string(), normalized.clone());
        debug!("Normalized '{}' -> '{}'", name, normalized);
        normalized
    }

    /// Match a raw channel name against a list of known channels
    /// Returns the best match with confidence score
    pub fn match_channel(&mut self, raw_name: &str, known_channels: &[String]) -> MatchResult {
        // Check cache first
        if let Some(cached) = self.match_cache.get(raw_name) {
            return cached.clone();
        }

        let normalized = self.normalize(raw_name);

        // Step A: Exact match after normalization
        for channel in known_channels {
            let channel_normalized = self.normalize(channel);
            if normalized == channel_normalized {
                let result = MatchResult {
                    original: raw_name.to_string(),
                    normalized,
                    matched_channel: Some(channel.clone()),
                    match_type: MatchType::Exact,
                    confidence: 1.0,
                };
                self.match_cache
                    .insert(raw_name.to_string(), result.clone());
                return result;
            }
        }

        // Step B: FTS5 would go here (requires database)
        // For now, skip to Step C

        // Step C: Levenshtein distance fallback
        let mut best_match: Option<String> = None;
        let mut best_distance = self.config.max_levenshtein_distance + 1;

        for channel in known_channels {
            let channel_normalized = self.normalize(channel);
            let distance = levenshtein_distance(&normalized, &channel_normalized);

            if distance < best_distance {
                best_distance = distance;
                best_match = Some(channel.clone());
            }
        }

        let result = if let Some(channel) = best_match {
            if best_distance <= self.config.max_levenshtein_distance {
                let confidence = 1.0
                    - (best_distance as f32 / (self.config.max_levenshtein_distance as f32 + 1.0));
                MatchResult {
                    original: raw_name.to_string(),
                    normalized,
                    matched_channel: Some(channel),
                    match_type: MatchType::Fuzzy,
                    confidence,
                }
            } else {
                MatchResult {
                    original: raw_name.to_string(),
                    normalized,
                    matched_channel: None,
                    match_type: MatchType::None,
                    confidence: 0.0,
                }
            }
        } else {
            MatchResult {
                original: raw_name.to_string(),
                normalized,
                matched_channel: None,
                match_type: MatchType::None,
                confidence: 0.0,
            }
        };

        self.match_cache
            .insert(raw_name.to_string(), result.clone());
        result
    }

    /// Match two normalized names using Levenshtein distance (Step C)
    pub fn match_names(&self, name1: &str, name2: &str) -> bool {
        let distance = levenshtein_distance(name1, name2);
        distance <= self.config.max_levenshtein_distance
    }

    /// Match a raw channel name against a clean name
    pub fn match_raw(&mut self, raw: &str, clean: &str) -> bool {
        let normalized_raw = self.normalize(raw);
        let normalized_clean = self.normalize(clean);
        self.match_names(&normalized_raw, &normalized_clean)
    }

    /// Clear caches
    pub fn clear_cache(&mut self) {
        self.match_cache.clear();
    }

    /// Get cache statistics
    pub fn cache_stats(&self) -> (usize, usize) {
        (self.normalized_cache.len(), self.match_cache.len())
    }
}

impl Default for EpgMatcher {
    fn default() -> Self {
        Self::new(EpgMatcherConfig::default())
    }
}

/// FTS5 query builder for SQLite
pub struct Fts5Query {
    table_name: String,
}

impl Fts5Query {
    pub fn new(table_name: &str) -> Self {
        Self {
            table_name: table_name.to_string(),
        }
    }

    /// Generate SQL to create FTS5 table with trigram tokenizer
    pub fn create_table_sql(&self) -> String {
        format!(
            "CREATE VIRTUAL TABLE {} USING fts5(
                channel_name,
                tokenize='trigram',
                content='logical_channels',
                content_rowid='id'
            )",
            self.table_name
        )
    }

    /// Generate SQL to insert a channel
    pub fn insert_sql(&self, channel_id: i64, channel_name: &str) -> String {
        format!(
            "INSERT INTO {} (rowid, channel_name) VALUES ({}, '{}')",
            self.table_name,
            channel_id,
            channel_name.replace("'", "''")
        )
    }

    /// Generate SQL to search for a channel
    pub fn search_sql(&self, query: &str) -> String {
        format!(
            "SELECT rowid, channel_name FROM {} WHERE channel_name MATCH '{}'",
            self.table_name,
            query.replace("'", "''")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize() {
        assert_eq!(normalize_text("CCTV-1 高清"), "CCTV-1");
        assert_eq!(normalize_text("北京卫视 (测试版)"), "北京卫视");
        assert_eq!(normalize_text("CCTV-5+ 体育"), "CCTV-5+ 体育");
    }

    #[test]
    fn test_levenshtein() {
        assert_eq!(levenshtein_distance("hello", "hello"), 0);
        assert_eq!(levenshtein_distance("hello", "hallo"), 1);
        assert_eq!(levenshtein_distance("kitten", "sitting"), 3);
        assert_eq!(levenshtein_distance("北京卫视", "北京卫视测试版"), 3);
    }

    #[test]
    fn test_match() {
        let mut matcher = EpgMatcher::default();
        assert!(matcher.match_raw("CCTV-1 高清", "CCTV-1"));
        assert!(matcher.match_raw("北京卫视测试版", "北京卫视"));
        assert!(matcher.match_raw("CCTV5+", "CCTV-5+"));
    }

    #[test]
    fn test_match_channel() {
        let mut matcher = EpgMatcher::default();
        let known = vec![
            "CCTV-1".to_string(),
            "CCTV-2".to_string(),
            "北京卫视".to_string(),
            "东方卫视".to_string(),
        ];

        // Exact match
        let result = matcher.match_channel("CCTV-1 高清", &known);
        assert_eq!(result.match_type, MatchType::Exact);
        assert_eq!(result.matched_channel, Some("CCTV-1".to_string()));

        // A stripped broadcast qualifier leaves the same normalized name.
        let result = matcher.match_channel("北京卫视测试版", &known);
        assert_eq!(result.match_type, MatchType::Exact);
        assert_eq!(result.matched_channel, Some("北京卫视".to_string()));

        // No match
        let result = matcher.match_channel("不存在的频道", &known);
        assert_eq!(result.match_type, MatchType::None);
    }

    #[test]
    fn test_fts5_query() {
        let query = Fts5Query::new("channel_fts");
        assert!(query.create_table_sql().contains("tokenize='trigram'"));
    }
}
