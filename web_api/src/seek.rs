//! Catch-up ("timeshift") seek handling for the unicast proxy path.
//!
//! An IPTV catch-up request carries the time window in a query parameter —
//! `playseek` (most operators) or `tvdr` — e.g.
//! `/http/10.0.0.1:8080/ch1?playseek=20240101120000-20240101130000`. Before the
//! query is forwarded upstream this module
//!
//! 1. finds that parameter (`seek_name` in the query, else `[timeshift]
//!    seek_name`, else `playseek` then `tvdr`, case-insensitive, whole-name
//!    match),
//! 2. interprets the time value (the client's `User-Agent: … TZ/UTC+8 …`
//!    marker, else `[timeshift] default_timezone`, else UTC),
//! 3. shifts it by `seek_offset` in the query or `[timeshift] seek_offset`
//!    (the query wins) — a single value moves both bounds, `a,b` moves the
//!    begin and the end separately,
//! 4. and writes the result back **in the input's own format**.
//!
//! The parameter keeps its position in the query and every other parameter is
//! left byte-for-byte alone. **When nothing has to change** (no timezone, no
//! offset, no engine-only parameter to strip) the query is returned untouched —
//! the T-09 promise that a signed URL survives the relay also holds for
//! catch-up URLs. The engine-only `seek_name` / `seek_offset` parameters are
//! always removed from the forwarded query, whatever happens to the value.
//!
//! Format table (all of them are recognised, and re-emitted the same way):
//!
//! | input                          | carries its own zone | forwarded as            |
//! |--------------------------------|----------------------|-------------------------|
//! | `1704096000` (≤10 digits)      | yes (UTC)            | digits + offset         |
//! | `20240101120000`               | no                   | digits, UTC-framed      |
//! | `20240101120000GMT`            | yes (UTC)            | digits + offset, `GMT`  |
//! | `20240101T120000`              | no                   | same shape, UTC-framed  |
//! | `20240101T120000Z`             | yes (UTC)            | same shape + offset     |
//! | `20240101T200000+08:00`        | yes                  | same shape + offset     |
//! | `2024-01-01T12:00:00`          | no                   | same shape, UTC-framed  |
//! | `2024-01-01T12:00:00Z`         | yes                  | same shape + offset     |
//! | `2024-01-01T12:00:00.123Z`     | yes                  | same shape + offset     |
//!
//! "UTC-framed" means a value without a zone marker is forwarded as UTC, i.e.
//! `default_timezone = "UTC+8"` reads `20240101120000` as 12:00 Beijing and
//! forwards `20240101040000`. With the default (no timezone configured) the
//! framing is UTC → the value is forwarded unchanged. Values that carry their
//! own zone are never re-framed: only `seek_offset` moves them.
//!
//! Reference: rtp2httpd `src/timezone.c` (`timezone_convert_time_with_offset`),
//! `src/service.c` (`service_extract_seek_params`, `find_seek_range_separator`,
//! `service_convert_seek_value`). Deliberate deviations, all of them on the
//! safe side — a value we do not fully understand is forwarded untouched:
//!
//! * the value is rewritten **in place** (rtp2httpd strips it and appends it at
//!   the end of the query), and every other pair keeps its original bytes;
//! * a zone suffix is echoed back exactly as it arrived (`+0800` is not
//!   normalised to `+08:00`), so a signed URL cannot be invalidated;
//! * zone specs may carry minutes (`UTC+5:30`); rtp2httpd truncates them to
//!   whole hours;
//! * calendar fields are validated strictly (`20240231120000` is rejected
//!   instead of being normalised to `20240302`) and leap second `:60` is not
//!   accepted;
//! * a rewritten value is emitted decoded (time values only use
//!   `[0-9]`, `T`, `Z`, `:`, `+`, `-`, so re-encoding is unnecessary — the
//!   reference implementation appends it raw as well);
//! * an empty or unparseable value is left alone instead of being dropped.

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

/// Parameter names probed when `[timeshift] seek_name` is not configured.
const DEFAULT_SEEK_NAMES: [&str; 2] = ["playseek", "tvdr"];

/// Extra parameter names that mean "this is a replay", used only to **label**
/// sessions on `/status` (never to rewrite anything).
///
/// Why they exist: a catch-up play is an HLS playlist plus its segments, and the
/// ZTE/电信 spellings differ between the two. The playlist carries the seek
/// parameters (`starttime` / `endtime`, or `playseek`), but the **segment** URLs
/// only carry the time-shift bookkeeping — e.g.
/// `…/20260914T215856-8800-2711413.ts?ts_min=1&zduration=7&zte_bandwidth=1000&prog_time=20260914215856&ztestarttime=20260914215900&zteendtime=20260914225800`.
/// Segments are where the bytes (and therefore the visible row) are, so without
/// these the panel labelled a catch-up play as plain unicast.
///
/// A *live* unicast URL carries `starttime=` **empty** (that is how the operator
/// spells "no seek"), and live segments carry none of these, so the empty-value
/// rule in [`is_catchup`] keeps them out.
const CATCHUP_MARKER_NAMES: [&str; 5] = [
    "starttime",
    "endtime",
    "ztestarttime",
    "zteendtime",
    "prog_time",
];

/// Engine-only query parameters: they configure *this* rewrite and must never
/// reach the operator.
const ENGINE_PARAMS: [&str; 2] = ["seek_name", "seek_offset"];

/// Largest `|UTC offset|` accepted by [`parse_utc_offset`] (hours).
const MAX_TZ_HOURS: i64 = 14;

/// Longest value we are willing to touch (real catch-up values are ≤ 40 chars).
const MAX_VALUE_LEN: usize = 128;

/// `[timeshift]` the rewrite needs, borrowed from the live settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct SeekConfig<'a> {
    /// `[timeshift] enabled` — `false` disables the whole rewrite.
    pub enabled: bool,
    /// `[timeshift] seek_name` (explicit parameter name).
    pub name: Option<&'a str>,
    /// `[timeshift] seek_end_name` — the **end** parameter when the operator
    /// uses two separate parameters (`starttime` / `endtime`, as ZTE/电信 lists
    /// do) instead of one `begin-end` value. Auto-derives `endtime` when the
    /// start parameter is called `starttime`.
    pub end_name: Option<&'a str>,
    /// `[timeshift] seek_offset` (`"0"`, `"-30"`, `"12,-12"`).
    pub offset: Option<&'a str>,
    /// `[timeshift] default_timezone` (`"UTC+8"`).
    pub default_timezone: Option<&'a str>,
}

/// One interface/source's catch-up rewrite knobs (P1-2). Every field is
/// optional: an empty value inherits the global `[timeshift]` setting, so an
/// interface only states what differs from the box-wide default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeekProfile {
    pub name: Option<String>,
    pub end_name: Option<String>,
    pub offset: Option<String>,
    pub default_timezone: Option<String>,
}

impl SeekProfile {
    fn clean(v: &str) -> Option<String> {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_string())
    }

    /// The box-wide profile from `[timeshift]`.
    pub fn from_settings(t: &omni_core_logic::settings::TimeshiftSettings) -> Self {
        Self {
            name: t.seek_name.as_deref().and_then(Self::clean),
            end_name: t.seek_end_name.as_deref().and_then(Self::clean),
            offset: t.seek_offset.as_deref().and_then(Self::clean),
            default_timezone: t.default_timezone.as_deref().and_then(Self::clean),
        }
    }

    /// Build from stored interface columns (`""` = inherit).
    pub fn from_parts(name: &str, end_name: &str, offset: &str, default_timezone: &str) -> Self {
        Self {
            name: Self::clean(name),
            end_name: Self::clean(end_name),
            offset: Self::clean(offset),
            default_timezone: Self::clean(default_timezone),
        }
    }

    /// Field-by-field overlay: a non-empty value in `over` wins, an empty one
    /// inherits from `self`.
    pub fn overlay(&self, over: SeekProfile) -> SeekProfile {
        SeekProfile {
            name: over.name.or_else(|| self.name.clone()),
            end_name: over.end_name.or_else(|| self.end_name.clone()),
            offset: over.offset.or_else(|| self.offset.clone()),
            default_timezone: over
                .default_timezone
                .or_else(|| self.default_timezone.clone()),
        }
    }

    /// Rewrite configuration handed to [`rewrite_query`] / [`is_catchup`].
    pub fn as_config(&self, enabled: bool) -> SeekConfig<'_> {
        SeekConfig {
            enabled,
            name: self.name.as_deref(),
            end_name: self.end_name.as_deref(),
            offset: self.offset.as_deref(),
            default_timezone: self.default_timezone.as_deref(),
        }
    }
}

/// Validate an interface's `seek_name` / `seek_end_name` (empty = inherit).
pub fn validate_seek_param_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    if n.is_empty() {
        return Ok(());
    }
    if n.len() > 64
        || !n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err("seek 参数名只能包含字母/数字/_.-，最长 64 个字符".into());
    }
    Ok(())
}

/// Validate an interface `seek_offset` spec: empty, one integer, or `a,b`
/// (seconds added to the begin and end bounds separately).
pub fn validate_seek_offset_spec(spec: &str) -> Result<(), String> {
    let t = spec.trim();
    if t.is_empty() {
        return Ok(());
    }
    let parts: Vec<&str> = t.split(',').collect();
    if parts.len() > 2 {
        return Err("seek_offset 格式应为整数秒，或 a,b（如 -60 或 60,-30）".into());
    }
    for part in parts {
        let p = part.trim();
        if p.is_empty() || p.parse::<i64>().is_err() {
            return Err("seek_offset 每项必须是整数秒（如 -60 或 60,-30）".into());
        }
    }
    Ok(())
}

/// Validate an interface `default_timezone` (empty = inherit; else `UTC` /
/// `UTC+8` / `UTC-5` / `UTC+5:30`, same syntax the rewriter accepts).
pub fn validate_default_timezone(spec: &str) -> Result<(), String> {
    let t = spec.trim();
    if t.is_empty() {
        return Ok(());
    }
    if parse_utc_offset(t).is_none() {
        return Err("default_timezone 格式应为 UTC、UTC+8、UTC-5 或 UTC+5:30".into());
    }
    Ok(())
}

/// Does this query parameter name mean "replay window" for the effective
/// profile? Used by the keyed playback query merger to keep seek values from
/// the client (and let them override a same-named server parameter), while all
/// other client parameters are filtered or dropped.
pub(crate) fn is_seek_param_name(key: &str, cfg: &SeekConfig<'_>) -> bool {
    let k = key.trim();
    if DEFAULT_SEEK_NAMES
        .iter()
        .chain(CATCHUP_MARKER_NAMES.iter())
        .any(|n| k.eq_ignore_ascii_case(n))
    {
        return true;
    }
    cfg.name
        .map(|n| !n.trim().is_empty() && k.eq_ignore_ascii_case(n.trim()))
        .unwrap_or(false)
        || cfg
            .end_name
            .map(|n| !n.trim().is_empty() && k.eq_ignore_ascii_case(n.trim()))
            .unwrap_or(false)
}

/// Engine-only knobs (`seek_name`, `seek_offset`). Legacy paths honour them
/// from the query; keyed routes ignore them and take the interface/global
/// profile instead.
pub(crate) fn is_engine_param_name(key: &str) -> bool {
    let k = key.trim();
    ENGINE_PARAMS.iter().any(|n| k.eq_ignore_ascii_case(n))
}

/// How a recognised time value has to be written back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TimeShape {
    /// All-digit Unix timestamp (seconds).
    Unix,
    /// `yyyyMMddHHmmss`.
    Compact,
    /// `yyyyMMddHHmmssGMT` (self-contained UTC marker).
    CompactGmt,
    /// `yyyyMMddTHHMMSS` plus an optional `Z` / `±HH:MM` suffix.
    BasicIso { suffix: String },
    /// `yyyy-MM-ddTHH:MM:SS` plus optional `.mmm` and `Z` / `±HH:MM`.
    FullIso { millis: Option<u32>, suffix: String },
}

/// A parsed time value: the wall-clock reading plus the shape it came in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TimeValue {
    /// Seconds of the reading (no zone applied).
    base: i64,
    shape: TimeShape,
}

impl TimeShape {
    /// Does the value carry its own zone marker?
    fn carries_zone(&self) -> bool {
        match self {
            TimeShape::Unix | TimeShape::CompactGmt => true,
            TimeShape::BasicIso { suffix } | TimeShape::FullIso { suffix, .. } => {
                !suffix.is_empty()
            }
            TimeShape::Compact => false,
        }
    }
}

/// The two bounds of a catch-up window (`end` is `None` for an open range).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeekValue {
    begin: TimeValue,
    end: Option<TimeValue>,
    /// Input ended with `-` (open range): keep the trailing separator.
    trailing_separator: bool,
}

/// Result of a successful rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// The new query string, without the leading `?`.
    pub query: String,
    /// Parameter name that was rewritten.
    pub parameter: String,
    /// Original (decoded) value.
    pub from: String,
    /// Forwarded value.
    pub to: String,
    /// How the parameter was discovered: `auto`, `configured seek_name`,
    /// `url seek_name` or `strip-only` (only engine-only pairs were removed).
    pub rule: &'static str,
    /// Where the timezone used for a bare value came from: `ua`,
    /// `config` (`[timeshift] default_timezone`) or `utc`.
    pub tz_source: &'static str,
    /// Resolved timezone offset, seconds east of UTC.
    pub tz_offset_secs: i32,
}

/// Diagnostic view of how a catch-up query is interpreted, even when no byte
/// has to change (the [`rewrite_query`] fast path returns `None` there).
///
/// Feeds the `/status` / `/api/diag` "回看参数" line (P0-2): the panel can show
/// what the player asked for, how the engine read it (rule + timezone source)
/// and what it forwarded, so "回放偏几小时" is explainable without log digging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTrace {
    /// Catch-up parameter name found in the query.
    pub parameter: String,
    /// Client-supplied value (decoded).
    pub from: String,
    /// Value forwarded upstream; equals `from` when nothing changed or when
    /// `[timeshift] enabled = false`.
    pub to: String,
    /// Parameter discovery rule (same labels as [`Rewrite::rule`]).
    pub rule: &'static str,
    /// Timezone source (same labels as [`Rewrite::tz_source`]).
    pub tz_source: &'static str,
    /// Resolved timezone offset, seconds east of UTC.
    pub tz_offset_secs: i32,
    /// Whether the time value really differs from what the client sent.
    pub rewritten: bool,
}

/// Timezone used for a bare (zone-less) catch-up value, plus its source label.
fn resolve_zone(cfg: &SeekConfig<'_>, user_agent: Option<&str>) -> (i32, &'static str) {
    if let Some(tz) = user_agent.and_then(parse_tz_from_user_agent) {
        (tz, "ua")
    } else if let Some(tz) = cfg.default_timezone.and_then(parse_utc_offset) {
        (tz, "config")
    } else {
        (0, "utc")
    }
}

/// How the catch-up parameter name is decided: URL `seek_name=` wins over
/// `[timeshift] seek_name`, otherwise `playseek` then `tvdr` are probed.
fn effective_name_and_rule<'a>(
    url_name: Option<&'a str>,
    cfg: &'a SeekConfig<'_>,
) -> (Option<&'a str>, &'static str) {
    let raw = url_name.or(cfg.name);
    let trimmed = raw.map(str::trim).filter(|n| !n.is_empty());
    match trimmed {
        Some(name) if url_name.is_some() => (Some(name), "url seek_name"),
        Some(name) => (Some(name), "configured seek_name"),
        None => (None, "auto"),
    }
}

/// Rewrite the catch-up time in `query` (leading `?` optional).
///
/// Returns `None` when the query must be forwarded unchanged: rewriting is
/// disabled, or there is neither a usable catch-up value nor an engine-only
/// parameter to strip. When the only change is the removal of engine-only
/// parameters, [`Rewrite::parameter`] is empty.
pub fn rewrite_query(
    query: &str,
    cfg: &SeekConfig<'_>,
    user_agent: Option<&str>,
) -> Option<Rewrite> {
    if !cfg.enabled {
        return None;
    }
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        return None;
    }

    let params = split_params(query);

    // Engine-only overrides win over the configured values.
    let url_offset = param_value(&params, "seek_offset");
    let url_name = param_value(&params, "seek_name");
    let strip_engine_params = params
        .iter()
        .any(|p| ENGINE_PARAMS.iter().any(|n| p.key.eq_ignore_ascii_case(n)));

    // Zone and offsets are resolved once, for both parameters.
    let (tz, tz_source) = resolve_zone(cfg, user_agent);
    let (effective_name, rule) = effective_name_and_rule(url_name.as_deref(), cfg);
    let (begin_offset, end_offset) = parse_seek_offset(url_offset.as_deref().or(cfg.offset));

    // `(index, name, client value, value to forward)` — `None` when the query
    // carries no catch-up value we understand.
    let hit = find_seek_param(&params, effective_name).and_then(|(idx, name, value)| {
        let seek = parse_value(&value)?;
        let converted = convert_value(&seek, tz, begin_offset, end_offset);
        Some((idx, name, value, converted))
    });

    // Two-parameter form (`starttime` / `endtime`, ZTE/电信 lists): the end
    // parameter is rewritten with the *end* offset, the start one with the
    // begin offset. The name is configured, else derived from `starttime`.
    let end_name: Option<String> = cfg
        .end_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.to_string())
        .or_else(|| {
            hit.as_ref().and_then(|(_, name, _, _)| {
                name.eq_ignore_ascii_case("starttime")
                    .then(|| "endtime".to_string())
            })
        });
    let end_hit = end_name.and_then(|name| {
        params.iter().enumerate().find_map(|(idx, param)| {
            if !param.key.eq_ignore_ascii_case(&name) {
                return None;
            }
            let value = percent_decode(&param.value)?;
            if value.len() > MAX_VALUE_LEN {
                return None;
            }
            let time = parse_time(&value)?;
            let converted = time.to_upstream(tz, end_offset);
            Some((idx, param.key.clone(), value, converted))
        })
    });

    let value_changed = hit.as_ref().is_some_and(|(_, _, from, to)| from != to)
        || end_hit.as_ref().is_some_and(|(_, _, from, to)| from != to);
    if !value_changed && !strip_engine_params {
        return None; // nothing to change: keep the client's bytes
    }

    let mut out: Vec<String> = Vec::with_capacity(params.len() + 1);
    for (i, param) in params.iter().enumerate() {
        // Engine-only parameters are never forwarded upstream.
        if ENGINE_PARAMS
            .iter()
            .any(|n| param.key.eq_ignore_ascii_case(n))
        {
            continue;
        }
        // Only a value that actually changed is re-emitted decoded; an
        // untouched value keeps the client's own bytes (and encoding).
        let rewritten = hit
            .as_ref()
            .filter(|(idx, _, _, _)| *idx == i)
            .or_else(|| end_hit.as_ref().filter(|(idx, _, _, _)| *idx == i));
        match rewritten {
            Some((_, _, from, to)) if from != to => out.push(format!("{}={}", param.key, to)),
            _ => out.push(param.raw.clone()),
        }
    }
    let query = out.join("&");
    Some(match hit {
        Some((_, name, from, to)) => Rewrite {
            query,
            parameter: name,
            from,
            to,
            rule,
            tz_source,
            tz_offset_secs: tz,
        },
        None => Rewrite {
            query,
            parameter: String::new(),
            from: String::new(),
            to: String::new(),
            rule: "strip-only",
            tz_source,
            tz_offset_secs: tz,
        },
    })
}

/// Interpret the catch-up window of `query` for diagnostics (P0-2).
///
/// `None` when the query carries no parseable catch-up value (live play, or a
/// window the engine cannot read and therefore forwards untouched). Otherwise
/// returns the discovered parameter, the client value, the value the engine
/// forwards (or `from` when rewriting is disabled), the discovery rule and the
/// timezone source. It mirrors [`rewrite_query`]'s parameter discovery and
/// timezone resolution; the rewrite itself still decides what is forwarded.
pub fn trace_query(
    query: &str,
    cfg: &SeekConfig<'_>,
    user_agent: Option<&str>,
) -> Option<QueryTrace> {
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        return None;
    }
    let params = split_params(query);
    let url_name = param_value(&params, "seek_name");
    let (effective_name, rule) = effective_name_and_rule(url_name.as_deref(), cfg);
    let (_, name, from) = find_seek_param(&params, effective_name)?;
    let (tz, tz_source) = resolve_zone(cfg, user_agent);
    let url_offset = param_value(&params, "seek_offset");
    let (begin_offset, end_offset) = parse_seek_offset(url_offset.as_deref().or(cfg.offset));
    let seek = parse_value(&from)?;
    let to = if cfg.enabled {
        convert_value(&seek, tz, begin_offset, end_offset)
    } else {
        from.clone()
    };
    Some(QueryTrace {
        parameter: name,
        rewritten: cfg.enabled && from != to,
        from,
        to,
        rule,
        tz_source,
        tz_offset_secs: tz,
    })
}

/// One `key=value` pair of a query string: the decoded parts plus the original
/// text, so untouched pairs are forwarded byte-for-byte.
#[derive(Debug, Clone)]
struct Param {
    key: String,
    value: String,
    raw: String,
}

/// Split a query string into pairs. A pair without `=` keeps an empty value and
/// empty segments are preserved, so a rebuild reproduces the original bytes.
fn split_params(query: &str) -> Vec<Param> {
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => Param {
                key: k.to_string(),
                value: v.to_string(),
                raw: pair.to_string(),
            },
            None => Param {
                key: pair.to_string(),
                value: String::new(),
                raw: pair.to_string(),
            },
        })
        .collect()
}

/// Raw value of the first `name=` pair (case-insensitive).
fn param_value(params: &[Param], name: &str) -> Option<String> {
    params
        .iter()
        .find(|p| p.key.eq_ignore_ascii_case(name))
        .map(|p| p.value.clone())
}

/// Is this query a **catch-up / 时移（回看）** request rather than a live
/// unicast one?
///
/// Used to label sessions on `/status` ("单播" vs "回看"). The judgement follows
/// the same parameter discovery as [`rewrite_query`] — explicit `seek_name` /
/// `seek_offset`, else `[timeshift] seek_name`, else `playseek` then `tvdr` —
/// plus the ZTE/电信 two-parameter form (`starttime` / `endtime`, or a configured
/// `seek_end_name`), so the label can never disagree with what the engine
/// actually rewrites. A *present but unparseable* value still counts as
/// catch-up: the client asked for a replay, that is what the panel must say.
pub fn is_catchup(query: &str, cfg: &SeekConfig<'_>) -> bool {
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        return false;
    }
    let params = split_params(query);
    let url_name = param_value(&params, "seek_name");
    let mut names: Vec<&str> = match url_name
        .as_deref()
        .or(cfg.name)
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => vec![name],
        None => DEFAULT_SEEK_NAMES.to_vec(),
    };
    if let Some(end) = cfg
        .end_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(end)) {
            names.push(end);
        }
    }
    for extra in CATCHUP_MARKER_NAMES {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(extra)) {
            names.push(extra);
        }
    }
    params
        .iter()
        .any(|p| !p.value.is_empty() && names.iter().any(|n| p.key.eq_ignore_ascii_case(n)))
}

/// Which kind of replay this request is, for the `/status` label.
///
/// `None` = 直播, `Some("timeshift")` = 时移, `Some("catchup")` = 回看.
///
/// The operator protocol does not name the two: both are plain unicast URLs
/// carrying a seek window (`playseek=…`, or ZTE-style `starttime`/`endtime`).
/// What separates them in practice is *where the window starts*: a 时移 play
/// chases the live edge, so its window starts **today** (China wall clock),
/// while 回看 reaches back into previous days. A window that is announced but
/// cannot be parsed is still labelled 回看 — hiding the badge would claim the
/// session is live, which is exactly the bug this label exists to fix.
pub fn replay_kind(query: &str, cfg: &SeekConfig<'_>) -> Option<&'static str> {
    replay_kind_at(query, cfg, chrono::Utc::now().timestamp())
}

/// [`replay_kind`] with an explicit clock (tests pin it).
fn replay_kind_at(query: &str, cfg: &SeekConfig<'_>, now_epoch: i64) -> Option<&'static str> {
    const CHINA_OFFSET_SECS: i64 = 8 * 3600;
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        return None;
    }
    let params = split_params(query);
    let url_name = param_value(&params, "seek_name");
    let mut names: Vec<&str> = match url_name
        .as_deref()
        .or(cfg.name)
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => vec![name],
        None => DEFAULT_SEEK_NAMES.to_vec(),
    };
    if let Some(end) = cfg
        .end_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(end)) {
            names.push(end);
        }
    }
    for extra in CATCHUP_MARKER_NAMES {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(extra)) {
            names.push(extra);
        }
    }
    // A parameter that is *present but empty* means "no seek" (`starttime=`), so
    // it must not turn a live play into a replay; only a non-empty window can.
    let windows: Vec<&str> = params
        .iter()
        .filter(|p| !p.value.is_empty() && names.iter().any(|n| p.key.eq_ignore_ascii_case(n)))
        .map(|p| p.value.as_str())
        .collect();
    if windows.is_empty() {
        return None;
    }
    let begin = windows.iter().find_map(|raw| {
        let value = percent_decode(raw)?;
        if value.len() > MAX_VALUE_LEN {
            return None;
        }
        parse_value(&value).map(|v| v.begin)
    });
    let Some(begin) = begin else {
        return Some("catchup");
    };
    // Values without a zone marker are wall-clock readings (China), so their
    // `base` already *is* local time; values carrying a zone are real instants.
    let begin_local = if begin.shape.carries_zone() {
        begin.base + CHINA_OFFSET_SECS
    } else {
        begin.base
    };
    let start_day = begin_local.div_euclid(86_400);
    let now_day = (now_epoch + CHINA_OFFSET_SECS).div_euclid(86_400);
    Some(if start_day >= now_day {
        "timeshift"
    } else {
        "catchup"
    })
}

/// Locate the catch-up parameter: `(index, name, decoded value)`.
///
/// `playseek` is probed before `tvdr` when no name is configured. Within one
/// name the first occurrence whose value decodes and parses wins, so a leftover
/// template placeholder (`${(b)YmdHMS}`) never shadows a real value.
fn find_seek_param(params: &[Param], configured: Option<&str>) -> Option<(usize, String, String)> {
    let configured = configured.map(str::trim).filter(|n| !n.is_empty());
    let names: Vec<&str> = match configured {
        Some(name) => vec![name],
        None => DEFAULT_SEEK_NAMES.to_vec(),
    };
    // `playseek` is probed before `tvdr`; a name that only carries unusable
    // values (a template placeholder, garbage) falls through to the next one.
    // Only a value we can parse is ever returned — the caller needs to parse it
    // again to rewrite anything.
    names.into_iter().find_map(|name| {
        params.iter().enumerate().find_map(|(idx, param)| {
            if !param.key.eq_ignore_ascii_case(name) {
                return None;
            }
            let value = percent_decode(&param.value)?;
            if value.len() > MAX_VALUE_LEN || parse_value(&value).is_none() {
                return None;
            }
            Some((idx, param.key.clone(), value))
        })
    })
}

/// Percent-decode a query value. `+` is left as-is: catch-up values use it as
/// the sign of a UTC offset (`+08:00`), never as a space.
fn percent_decode(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return Some(raw.to_string());
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse `UTC`, `UTC+8`, `UTC-5`, `UTC+5:30` into seconds east of UTC.
pub fn parse_utc_offset(spec: &str) -> Option<i32> {
    let spec = spec.trim();
    let rest = spec
        .strip_prefix("UTC")
        .or_else(|| spec.strip_prefix("utc"))?;
    if rest.is_empty() {
        return Some(0);
    }
    let mut chars = rest.chars();
    let sign = match chars.next()? {
        '+' => 1i64,
        '-' => -1i64,
        _ => return None,
    };
    let body = chars.as_str();
    let (hours, minutes) = match body.split_once(':') {
        Some((h, m)) => (h, m),
        None => (body, "0"),
    };
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    if minutes > 59 {
        return None;
    }
    let total = hours * 3600 + minutes * 60;
    if total > MAX_TZ_HOURS * 3600 {
        return None;
    }
    Some((sign * total) as i32)
}

/// Timezone declared by the client as a `TZ/UTC+8` marker inside its
/// `User-Agent` (first marker wins, like rtp2httpd). Anything the offset spec
/// cannot use is cut off: `TZ/UTC-3.5` reads as `UTC-3`.
pub fn parse_tz_from_user_agent(user_agent: &str) -> Option<i32> {
    let marker = user_agent.find("TZ/")? + 3;
    let tail = &user_agent[marker..];
    let rest = tail
        .strip_prefix("UTC")
        .or_else(|| tail.strip_prefix("utc"))?;
    // The offset spec ends at the first character that cannot belong to it.
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '+' || c == '-' || c == ':'))
        .unwrap_or(rest.len());
    // `3 + end` is a char boundary of `tail` (UTC is ASCII, `end` came from a
    // `find` on `rest`).
    parse_utc_offset(&tail[..3 + end])
}

/// Parse `a` or `a,b` into `(begin, end)` second offsets.
fn parse_seek_offset(spec: Option<&str>) -> (i64, i64) {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return (0, 0);
    };
    match spec.split_once(',') {
        Some((a, b)) => (a.trim().parse().unwrap_or(0), b.trim().parse().unwrap_or(0)),
        None => {
            let v = spec.parse().unwrap_or(0);
            (v, v)
        }
    }
}

/// Split `begin[-end]` and parse both bounds.
fn parse_value(value: &str) -> Option<SeekValue> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(begin) = parse_time(value) {
        return Some(SeekValue {
            begin,
            end: None,
            trailing_separator: false,
        });
    }
    // A `-` inside `2024-01-01T…` or `-05:00` is not a range separator: the
    // candidate before it must itself be a time *and* the rest must be one too.
    for (idx, _) in value.match_indices('-') {
        let (head, tail) = (&value[..idx], &value[idx + 1..]);
        let Some(begin) = parse_time(head) else {
            continue;
        };
        if tail.is_empty() {
            return Some(SeekValue {
                begin,
                end: None,
                trailing_separator: true,
            });
        }
        if let Some(end) = parse_time(tail) {
            return Some(SeekValue {
                begin,
                end: Some(end),
                trailing_separator: false,
            });
        }
    }
    None
}

/// Rewrite both bounds, keeping the input's separators.
fn convert_value(value: &SeekValue, tz: i32, begin_offset: i64, end_offset: i64) -> String {
    let begin = value.begin.to_upstream(tz, begin_offset);
    match &value.end {
        Some(end) => format!("{}-{}", begin, end.to_upstream(tz, end_offset)),
        None if value.trailing_separator => format!("{}-", begin),
        None => begin,
    }
}

impl TimeValue {
    /// Apply the timezone/offset rules of the format table and render the value
    /// back in its own shape.
    fn to_upstream(&self, tz: i32, offset: i64) -> String {
        // A value that carries its own zone marker is never re-framed — only
        // the per-request offset moves it. Everything else is interpreted in
        // `tz` and forwarded in the UTC frame (tz == 0 => unchanged).
        let shifted = if self.shape.carries_zone() {
            self.base + offset
        } else {
            self.base - tz as i64 + offset
        };
        render(shifted, &self.shape)
    }
}

/// Render seconds-since-epoch in the shape the value arrived in.
fn render(secs: i64, shape: &TimeShape) -> String {
    let Some(dt) = chrono::DateTime::from_timestamp(secs, 0).map(|d| d.naive_utc()) else {
        // Out of chrono's range: give back the raw seconds rather than
        // corrupting the value.
        return secs.to_string();
    };
    match shape {
        TimeShape::Unix => secs.to_string(),
        TimeShape::Compact => dt.format("%Y%m%d%H%M%S").to_string(),
        TimeShape::CompactGmt => format!("{}GMT", dt.format("%Y%m%d%H%M%S")),
        TimeShape::BasicIso { suffix } => {
            format!("{}T{}{}", dt.format("%Y%m%d"), dt.format("%H%M%S"), suffix)
        }
        TimeShape::FullIso { millis, suffix } => {
            let base = format!(
                "{}-{:02}-{:02}T{:02}:{:02}:{:02}",
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            );
            match millis {
                Some(ms) => format!("{}.{:03}{}", base, ms, suffix),
                None => format!("{}{}", base, suffix),
            }
        }
    }
}

/// Recognise one time value (see the format table in the module docs).
fn parse_time(input: &str) -> Option<TimeValue> {
    let s = input.trim();
    // Every accepted format is pure ASCII; the byte-index slicing below relies
    // on that (`split_at` would panic on a multi-byte boundary).
    if s.is_empty() || !s.is_ascii() {
        return None;
    }

    // Unix timestamp: at most 10 digits.
    if s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(TimeValue {
            base: s.parse().ok()?,
            shape: TimeShape::Unix,
        });
    }

    // yyyyMMddHHmmss [+ GMT]
    if s.len() == 17 && s.ends_with("GMT") {
        let value = parse_compact(&s[..14])?;
        return Some(TimeValue {
            base: value,
            shape: TimeShape::CompactGmt,
        });
    }
    if s.len() == 14 {
        return Some(TimeValue {
            base: parse_compact(s)?,
            shape: TimeShape::Compact,
        });
    }

    // yyyyMMddTHHMMSS[Z|±HH:MM]
    if s.len() >= 15 && s.as_bytes().get(8) == Some(&b'T') {
        let (date, rest) = s.split_at(8);
        let (time, suffix) = split_suffix(&rest[1..])?;
        if time.len() != 6 || !time.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let compact = format!("{}{}", date, time);
        return Some(TimeValue {
            base: parse_compact(&compact)?,
            shape: TimeShape::BasicIso { suffix },
        });
    }

    // yyyy-MM-ddTHH:MM:SS[.mmm][Z|±HH:MM]
    if s.len() >= 19 && s.as_bytes().get(10) == Some(&b'T') {
        let (head, tail) = s.split_at(19);
        let (millis, suffix) = split_millis_suffix(tail)?;
        let naive = NaiveDateTime::parse_from_str(head, "%Y-%m-%dT%H:%M:%S").ok()?;
        return Some(TimeValue {
            base: naive.and_utc().timestamp(),
            shape: TimeShape::FullIso { millis, suffix },
        });
    }

    None
}

/// `yyyyMMddHHmmss` → seconds (validating the calendar fields).
fn parse_compact(s: &str) -> Option<i64> {
    if s.len() != 14 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[4..6].parse().ok()?;
    let day: u32 = s[6..8].parse().ok()?;
    let hour: u32 = s[8..10].parse().ok()?;
    let minute: u32 = s[10..12].parse().ok()?;
    let second: u32 = s[12..14].parse().ok()?;
    if !(1900..=9999).contains(&year) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = chrono::NaiveTime::from_hms_opt(hour, minute, second)?;
    Some(date.and_time(time).and_utc().timestamp())
}

/// Split a trailing `Z` / `±HH:MM` / `±HHMM` off a compact time.
fn split_suffix(rest: &str) -> Option<(String, String)> {
    if rest.len() < 6 {
        return None;
    }
    let (time, suffix) = rest.split_at(6);
    if check_suffix(suffix) {
        Some((time.to_string(), suffix.to_string()))
    } else {
        None
    }
}

/// Split `.mmm` and a `Z` / `±HH:MM` suffix off a full ISO time.
fn split_millis_suffix(rest: &str) -> Option<(Option<u32>, String)> {
    let (millis, rest) = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits: String = after_dot
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() || digits.len() > 3 {
            return None;
        }
        let mut ms: u32 = digits.parse().ok()?;
        for _ in digits.len()..3 {
            ms *= 10;
        }
        (Some(ms), &after_dot[digits.len()..])
    } else {
        (None, rest)
    };
    if check_suffix(rest) {
        Some((millis, rest.to_string()))
    } else {
        None
    }
}

/// Empty, `Z`, `±HH:MM` or `±HHMM`.
fn check_suffix(suffix: &str) -> bool {
    if suffix.is_empty() || suffix.eq_ignore_ascii_case("Z") {
        return true;
    }
    let bytes = suffix.as_bytes();
    if (bytes[0] != b'+' && bytes[0] != b'-') || (bytes.len() != 5 && bytes.len() != 6) {
        return false;
    }
    let digits = &suffix[1..];
    let (h, m) = match digits.len() {
        4 => (&digits[..2], &digits[2..]),
        5 if digits.as_bytes()[2] == b':' => (&digits[..2], &digits[3..]),
        _ => return false,
    };
    let (Ok(h), Ok(m)) = (h.parse::<u32>(), m.parse::<u32>()) else {
        return false;
    };
    h <= MAX_TZ_HOURS as u32 && m <= 59
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1-2: an interface profile overrides `[timeshift]` field by field; an
    /// empty column inherits the global value.
    #[test]
    fn seek_profile_overlays_field_by_field_and_validates() {
        use omni_core_logic::settings::TimeshiftSettings;
        let mut global = TimeshiftSettings::default();
        global.seek_name = Some("playseek".into());
        global.seek_end_name = None;
        global.seek_offset = Some("30".into());
        global.default_timezone = Some("UTC".into());
        let base = SeekProfile::from_settings(&global);
        let over = SeekProfile::from_parts("starttime", "", "-60", "");
        let merged = base.overlay(over);
        assert_eq!(merged.name.as_deref(), Some("starttime"));
        assert_eq!(
            merged.end_name, None,
            "empty interface value inherits global"
        );
        assert_eq!(merged.offset.as_deref(), Some("-60"));
        assert_eq!(merged.default_timezone.as_deref(), Some("UTC"));

        let off = merged.as_config(false);
        assert!(!off.enabled);
        assert_eq!(off.name, Some("starttime"));
        assert_eq!(off.offset, Some("-60"));
        // Only the interface's name is matched once overridden; the global
        // `playseek` no longer triggers a rewrite.
        assert!(rewrite_query(
            "playseek=20240101120000",
            &merged.as_config(true),
            Some("Player TZ/UTC+2")
        )
        .is_none());
        let hit = rewrite_query(
            "starttime=20240101120000",
            &merged.as_config(true),
            Some("Player TZ/UTC+2"),
        )
        .expect("interface seek_name drives the rewrite");
        assert_eq!(hit.parameter, "starttime");
        assert_eq!(hit.tz_source, "ua");
        assert_eq!(hit.rule, "configured seek_name");
        assert!(!is_catchup(
            "playseek=20240101120000",
            &merged.as_config(true)
        ));
        assert!(is_catchup(
            "starttime=20240101120000&endtime=20240101130000",
            &merged.as_config(true)
        ));

        assert!(validate_seek_param_name("starttime").is_ok());
        assert!(validate_seek_param_name("").is_ok());
        assert!(validate_seek_param_name("bad name").is_err());
        assert!(validate_seek_param_name(&"a".repeat(65)).is_err());
        assert!(validate_seek_offset_spec("").is_ok());
        assert!(validate_seek_offset_spec("-60").is_ok());
        assert!(validate_seek_offset_spec("60, -30").is_ok());
        assert!(validate_seek_offset_spec("abc").is_err());
        assert!(validate_seek_offset_spec("1,2,3").is_err());
        assert!(validate_default_timezone("UTC+8").is_ok());
        assert!(validate_default_timezone("UTC+5:30").is_ok());
        assert!(validate_default_timezone("Asia/Shanghai").is_err());
    }

    /// P0-2: the diagnostic trace reports how a window was interpreted even
    /// when nothing had to be rewritten, and names the timezone source.
    #[test]
    fn trace_reports_interpretation_even_without_a_rewrite() {
        let cfg = SeekConfig {
            enabled: true,
            name: None,
            end_name: None,
            offset: None,
            default_timezone: None,
        };
        // No zone configured: bare value is read as UTC and forwarded as-is.
        let t = trace_query("playseek=20240101120000", &cfg, None).expect("trace");
        assert_eq!(t.parameter, "playseek");
        assert_eq!(t.from, "20240101120000");
        assert_eq!(t.to, "20240101120000");
        assert_eq!(t.rule, "auto");
        assert_eq!(t.tz_source, "utc");
        assert_eq!(t.tz_offset_secs, 0);
        assert!(!t.rewritten);

        // `[timeshift] default_timezone = UTC+8` re-frames the bare value.
        let cfg8 = SeekConfig {
            default_timezone: Some("UTC+8"),
            ..cfg
        };
        let t = trace_query("playseek=20240101120000", &cfg8, None).expect("trace");
        assert_eq!(t.tz_source, "config");
        assert_eq!(t.tz_offset_secs, 8 * 3600);
        assert_eq!(t.to, "20240101040000");
        assert!(t.rewritten);

        // User-Agent `TZ/UTC+2` wins over the configured zone.
        let t =
            trace_query("playseek=20240101120000", &cfg8, Some("Player TZ/UTC+2")).expect("trace");
        assert_eq!(t.tz_source, "ua");
        assert_eq!(t.tz_offset_secs, 2 * 3600);
        assert_eq!(t.to, "20240101100000");

        // A value carrying its own zone is not re-framed: trace still exists.
        let t = trace_query("playseek=20240101T120000+08:00", &cfg8, None).expect("trace");
        assert!(!t.rewritten);
        assert_eq!(t.from, t.to);

        // Disabled rewriting: trace explains why the value passed through.
        let off = SeekConfig {
            enabled: false,
            ..cfg8
        };
        let t = trace_query("playseek=20240101120000", &off, None).expect("trace");
        assert!(!t.rewritten);
        assert_eq!(t.to, t.from);

        // No parseable window → no trace (panel keeps just the live/catchup mode).
        assert!(trace_query("a=1&starttime=", &cfg8, None).is_none());
        assert!(trace_query("playseek=not-a-time", &cfg8, None).is_none());
    }

    /// The multicast front server refuses the same replay parameter spellings
    /// this module treats as catch-up (`DEFAULT_SEEK_NAMES` +
    /// `CATCHUP_MARKER_NAMES`), so the two paths cannot drift apart.
    #[test]
    fn multicast_guard_covers_every_catchup_parameter_name() {
        for name in DEFAULT_SEEK_NAMES.iter().chain(CATCHUP_MARKER_NAMES.iter()) {
            assert!(
                omni_core_network::splice_server::BUILTIN_SEEK_PARAMS
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(name)),
                "front server guard misses catch-up parameter `{name}`"
            );
        }
    }

    fn cfg<'a>() -> SeekConfig<'a> {
        SeekConfig {
            enabled: true,
            ..Default::default()
        }
    }

    fn rewritten(query: &str, cfg: &SeekConfig<'_>, ua: Option<&str>) -> String {
        rewrite_query(query, cfg, ua)
            .map(|r| r.query)
            .unwrap_or_else(|| query.strip_prefix('?').unwrap_or(query).to_string())
    }

    #[test]
    fn untouched_without_config() {
        // No timezone, no offset: the value is forwarded byte-for-byte.
        let q = "playseek=20240101120000-20240101130000&x=1";
        assert!(rewrite_query(q, &cfg(), None).is_none());
        assert_eq!(rewritten(q, &cfg(), None), q);
    }

    /// 单播直播 vs 回看（时移）：面板标签用的判据，必须与"引擎会不会改写时间"
    /// 同源 —— 否则会出现"标着直播却在改写时间"这种自相矛盾的行。
    #[test]
    fn catchup_is_recognised_from_the_same_parameters_the_rewriter_uses() {
        // 直播：没有时间参数。
        assert!(!is_catchup("", &cfg()));
        assert!(!is_catchup("?ispcode=2&zte_offset=30", &cfg()));
        assert!(!is_catchup("playseek=", &cfg()));
        // 回看：默认名（playseek / tvdr）两种写法都算。
        assert!(is_catchup("?playseek=20240101120000", &cfg()));
        assert!(is_catchup(
            "playseek=20240101120000-20240101130000&x=1",
            &cfg()
        ));
        assert!(is_catchup("?tvdr=1704096000", &cfg()));
        // 值不可解析也算回看：播放器明确要的是回看，面板就该这么显示。
        assert!(is_catchup("?playseek=not-a-time", &cfg()));
        // ZTE/电信两参数形式（starttime / endtime）。
        assert!(is_catchup(
            "?starttime=20240101T120000&endtime=20240101T130000",
            &cfg()
        ));
        // 配置了自有参数名时以配置为准；未配置的名字不再算（运营商改名场景）。
        let custom = SeekConfig {
            enabled: true,
            name: Some("myseek"),
            ..Default::default()
        };
        assert!(is_catchup("?myseek=20240101120000", &custom));
        assert!(!is_catchup("?playseek=20240101120000", &custom));
        // `seek_name` 在 URL 里（引擎私有参数）同样生效。
        assert!(is_catchup(
            "?seek_name=myseek&myseek=20240101120000",
            &cfg()
        ));
    }

    /// 现场实测的 ZTE/电信 URL 形态：**分片**只带时移bookkeeping（`ztestarttime`
    /// / `zteendtime` / `prog_time`），没有 `starttime`/`playseek`。分片是真正在
    /// 跑流量的那些请求（也是面板上显示成"单播"的那一行），所以必须认得出来。
    #[test]
    fn catchup_is_recognised_on_zte_segment_urls() {
        // 回看分片（现场抓到的原文）。
        let seg = "ts_min=1&zduration=7&zte_bandwidth=1000&prog_time=20260914215856\
                   &zteendtime=20260914225800&IASHttpSessionId=RR97&ztestarttime=20260914215900\
                   &ispcode=3&ztecid=201500000129";
        assert!(is_catchup(seg, &cfg()));
        // 单个标记也够（不同版本的分片 URL 会缺其中一两个）。
        assert!(is_catchup("?ztestarttime=20260914215900", &cfg()));
        assert!(is_catchup("?prog_time=20260914215856", &cfg()));
        // 直播：`starttime` 为空（运营商就用这个表示"不要时移"）→ 仍是单播直播。
        assert!(!is_catchup("?zte_offset=30&ispcode=2&starttime=", &cfg()));
        // 直播分片：没有任何时移标记 → 单播直播。
        assert!(!is_catchup(
            "ts_min=1&zduration=7&IASHttpSessionId=RR97&ispcode=2",
            &cfg()
        ));
    }

    /// 直播 / 时移 / 回看 三态：窗口起点落在"今天（北京墙钟）"就是追赶直播边沿的
    /// 时移，更早的日期才是回看。现场两种真实 URL 都覆盖（见 m06094 的日志样本）。
    #[test]
    fn replay_kind_separates_timeshift_from_catchup() {
        // 现场时钟：2026-12-11 03:40 +08:00（epoch）。
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 11)
            .unwrap()
            .and_hms_opt(3, 40, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            - 8 * 3600;
        // 直播：没有任何时间参数。
        assert_eq!(replay_kind_at("?ispcode=2&starttime=", &cfg(), now), None);
        assert_eq!(replay_kind_at("", &cfg(), now), None);
        // 时移：窗口起点是今天（03:31），终点在未来（04:20）。
        let timeshift = "playseek=20261211033144-20261211042000";
        assert_eq!(replay_kind_at(timeshift, &cfg(), now), Some("timeshift"));
        // 回看：窗口从两天前开始。
        let catchup = "playseek=20261209030455-20261211032503";
        assert_eq!(replay_kind_at(catchup, &cfg(), now), Some("catchup"));
        // ZTE 分片：prog_time 是今天的 → 时移；是前天的 → 回看。
        assert_eq!(
            replay_kind_at(
                "?prog_time=20261211034000&ztestarttime=20261211034100",
                &cfg(),
                now
            ),
            Some("timeshift")
        );
        assert_eq!(
            replay_kind_at(
                "?prog_time=20261209034000&ztestarttime=20261209034100",
                &cfg(),
                now
            ),
            Some("catchup")
        );
        // 宣布了窗口却解析不出来：仍算回看（不能冒充直播）。
        assert_eq!(
            replay_kind_at("?playseek=not-a-time", &cfg(), now),
            Some("catchup")
        );
    }

    /// A config whose offset makes every rewrite visible in the output.
    fn cfg_offset(offset: &'static str) -> SeekConfig<'static> {
        SeekConfig {
            enabled: true,
            offset: Some(offset),
            ..Default::default()
        }
    }

    #[test]
    fn collects_tvdr_after_playseek() {
        let q = "tvdr=20240101120000&foo=bar";
        let out = rewrite_query(q, &cfg_offset("60"), None).unwrap();
        assert_eq!(out.parameter, "tvdr");
        assert_eq!(out.to, "20240101120100");
        assert_eq!(out.query, "tvdr=20240101120100&foo=bar");
    }

    #[test]
    fn playseek_wins_over_tvdr() {
        let q = "tvdr=20240101120000&playseek=20240101130000";
        let out = rewrite_query(q, &cfg_offset("60"), None).unwrap();
        assert_eq!(out.parameter, "playseek");
        assert_eq!(out.query, "tvdr=20240101120000&playseek=20240101130100");
    }

    #[test]
    fn substring_of_another_parameter_is_ignored() {
        assert!(rewrite_query("myplayseek=20240101120000", &cfg_offset("60"), None).is_none());
    }

    #[test]
    fn configured_name_wins() {
        let cfg = SeekConfig {
            name: Some("custom"),
            ..cfg_offset("60")
        };
        let out = rewrite_query("custom=1704096000&playseek=20240101120000", &cfg, None).unwrap();
        assert_eq!(out.parameter, "custom");
        assert_eq!(out.query, "custom=1704096060&playseek=20240101120000");
    }

    #[test]
    fn placeholder_value_falls_back_to_a_real_one() {
        let q = "playseek=${(b)YmdHMS}&playseek=20240101120000";
        let out = rewrite_query(q, &cfg_offset("60"), None).unwrap();
        assert_eq!(out.from, "20240101120000");
        assert_eq!(out.query, "playseek=${(b)YmdHMS}&playseek=20240101120100");
    }

    #[test]
    fn timezone_frames_zoneless_values() {
        let cfg = SeekConfig {
            default_timezone: Some("UTC+8"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101040000");
        // ...and the range keeps both bounds, in place.
        let out =
            rewrite_query("a=1&playseek=20240101120000-20240101130000&b=2", &cfg, None).unwrap();
        assert_eq!(out.query, "a=1&playseek=20240101040000-20240101050000&b=2");
    }

    #[test]
    fn user_agent_timezone_beats_the_default() {
        let cfg = SeekConfig {
            default_timezone: Some("UTC+8"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000", &cfg, Some("VLC/3 TZ/UTC+1")).unwrap();
        assert_eq!(out.to, "20240101110000");
    }

    #[test]
    fn self_contained_zones_are_only_shifted() {
        let cfg = SeekConfig {
            default_timezone: Some("UTC+8"),
            ..cfg()
        };
        for value in [
            "1704096000",
            "20240101120000GMT",
            "20240101T120000Z",
            "20240101T200000+08:00",
            "2024-01-01T12:00:00Z",
            "2024-01-01T12:00:00.123Z",
        ] {
            let q = format!("playseek={}", value);
            assert!(
                rewrite_query(&q, &cfg, None).is_none(),
                "{value} must not be re-framed"
            );
        }
    }

    #[test]
    fn offset_always_applies_and_keeps_the_shape() {
        let cfg = SeekConfig {
            offset: Some("3600"),
            default_timezone: Some("UTC+8"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000-20240101130000", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101050000-20240101060000");
        let out = rewrite_query("playseek=20240101T120000Z", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101T130000Z");
        let out = rewrite_query("playseek=1704096000", &cfg, None).unwrap();
        assert_eq!(out.to, "1704099600");
        let out = rewrite_query("playseek=20240101120000GMT", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101130000GMT");
    }

    #[test]
    fn separate_begin_and_end_offsets() {
        let cfg = SeekConfig {
            offset: Some("12,-12"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000-20240101130000", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101120012-20240101125948");
    }

    #[test]
    fn url_override_wins_and_is_stripped() {
        let cfg = SeekConfig {
            offset: Some("0"),
            ..cfg()
        };
        let out = rewrite_query(
            "playseek=20240101120000&seek_offset=-60&seek_name=playseek",
            &cfg,
            None,
        )
        .unwrap();
        assert_eq!(out.query, "playseek=20240101115900");
    }

    #[test]
    fn open_range_keeps_its_separator() {
        let cfg = SeekConfig {
            offset: Some("-30"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000-", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101115930-");
    }

    #[test]
    fn iso_dates_with_dashes_split_at_the_right_dash() {
        let cfg = SeekConfig {
            offset: Some("0"),
            default_timezone: Some("UTC+8"),
            ..cfg()
        };
        let out = rewrite_query(
            "playseek=2024-01-01T12:00:00-2024-01-01T13:00:00",
            &cfg,
            None,
        )
        .unwrap();
        assert_eq!(out.to, "2024-01-01T04:00:00-2024-01-01T05:00:00");
        // A negative offset suffix is not a range separator: the whole value is
        // one self-contained time, so only the offset moves it.
        assert!(rewrite_query("playseek=2024-01-01T12:00:00-05:00", &cfg, None).is_none());
        let cfg_shifted = SeekConfig {
            offset: Some("3600"),
            ..cfg
        };
        let out = rewrite_query("playseek=2024-01-01T12:00:00-05:00", &cfg_shifted, None).unwrap();
        assert_eq!(out.to, "2024-01-01T13:00:00-05:00");
    }

    #[test]
    fn engine_parameters_never_reach_upstream() {
        // No catch-up value at all: only the engine-only pairs are removed.
        let out = rewrite_query("foo=1&seek_offset=-60&seek_name=playseek", &cfg(), None).unwrap();
        assert_eq!(out.query, "foo=1");
        assert_eq!(out.parameter, "");
        // An unusable value no longer stops the cleanup either.
        let out = rewrite_query("playseek=not-a-time&seek_offset=-60", &cfg(), None).unwrap();
        assert_eq!(out.query, "playseek=not-a-time");
        // Untouched pairs keep their own encoding.
        let out = rewrite_query(
            "playseek=20240101120000%2D20240101130000&seek_offset=0",
            &cfg(),
            None,
        )
        .unwrap();
        assert_eq!(out.from, "20240101120000-20240101130000");
        assert_eq!(out.to, out.from);
        assert_eq!(out.query, "playseek=20240101120000%2D20240101130000");
    }

    #[test]
    fn tvdr_still_wins_when_playseek_is_unusable() {
        let out = rewrite_query(
            "playseek=garbage&tvdr=20240101120000",
            &cfg_offset("60"),
            None,
        )
        .unwrap();
        assert_eq!(out.parameter, "tvdr");
        assert_eq!(out.query, "playseek=garbage&tvdr=20240101120100");
    }

    #[test]
    fn empty_segments_survive_a_rebuild() {
        let out = rewrite_query("a=1&&playseek=20240101120000&", &cfg_offset("60"), None).unwrap();
        assert_eq!(out.query, "a=1&&playseek=20240101120100&");
    }

    #[test]
    fn two_parameter_form_rewrites_both_bounds() {
        // ZTE/电信 lists send `starttime` and `endtime` separately, with the
        // times already in UTC (`${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}`).
        let cfg = SeekConfig {
            name: Some("starttime"),
            end_name: Some("endtime"),
            offset: Some("12,-12"),
            ..cfg()
        };
        let out = rewrite_query(
            "starttime=20240101T120000&endtime=20240101T130000&ispcode=2&zte_offset=30",
            &cfg,
            None,
        )
        .unwrap();
        assert_eq!(
            out.query,
            "starttime=20240101T120012&endtime=20240101T125948&ispcode=2&zte_offset=30"
        );
    }

    #[test]
    fn endtime_is_derived_from_starttime_without_config() {
        let cfg = SeekConfig {
            name: Some("starttime"),
            offset: Some("60"),
            ..cfg()
        };
        let out = rewrite_query(
            "starttime=20240101T120000&endtime=20240101T130000",
            &cfg,
            None,
        )
        .unwrap();
        // The single offset moves both; a range-style `starttime` still works.
        assert_eq!(
            out.query,
            "starttime=20240101T120100&endtime=20240101T130100"
        );
    }

    #[test]
    fn percent_encoded_values_are_decoded_before_rewriting() {
        let cfg = SeekConfig {
            offset: Some("-60"),
            ..cfg()
        };
        let out = rewrite_query("playseek=20240101120000%2D20240101130000", &cfg, None).unwrap();
        assert_eq!(out.to, "20240101115900-20240101125900");
    }

    #[test]
    fn garbage_is_left_alone() {
        for q in [
            "playseek=not-a-time",
            "playseek=",
            "playseek=2024010112000",
            "foo=bar",
        ] {
            assert!(
                rewrite_query(q, &cfg(), None).is_none(),
                "{q} must pass through"
            );
        }
    }

    #[test]
    fn disabled_config_is_transparent() {
        let cfg = SeekConfig {
            enabled: false,
            offset: Some("60"),
            ..Default::default()
        };
        assert!(rewrite_query("playseek=20240101120000", &cfg, None).is_none());
    }

    #[test]
    fn timezone_spec_parsing() {
        assert_eq!(parse_utc_offset("UTC"), Some(0));
        assert_eq!(parse_utc_offset("UTC+8"), Some(8 * 3600));
        assert_eq!(parse_utc_offset("UTC-5"), Some(-5 * 3600));
        assert_eq!(parse_utc_offset("UTC+5:30"), Some(5 * 3600 + 1800));
        assert_eq!(parse_utc_offset("UTC+15"), None);
        assert_eq!(parse_utc_offset("GMT+8"), None);
        assert_eq!(parse_tz_from_user_agent("VLC/3.0 TZ/UTC+8"), Some(8 * 3600));
        assert_eq!(parse_tz_from_user_agent("VLC/3.0"), None);
        assert_eq!(
            parse_tz_from_user_agent("Player TZ/UTC-3.5"),
            Some(-3 * 3600)
        );
    }

    #[test]
    fn rendering_mirrors_the_input_shape() {
        let cases = [
            ("20240101120000", "20240101120000"),
            ("20240101120000GMT", "20240101120000GMT"),
            ("20240101T120000", "20240101T120000"),
            ("20240101T120000Z", "20240101T120000Z"),
            ("20240101T120000+08:00", "20240101T120000+08:00"),
            ("2024-01-01T12:00:00", "2024-01-01T12:00:00"),
            ("2024-01-01T12:00:00.5", "2024-01-01T12:00:00.500"),
        ];
        for (input, expected) in cases {
            let parsed = parse_time(input).unwrap_or_else(|| panic!("{input} must parse"));
            assert_eq!(parsed.to_upstream(0, 0), expected, "input {input}");
        }
    }
}
