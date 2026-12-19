//! Configuration-file schema helpers: canonical rendering, drift checks and
//! migration between schema versions.
//!
//! The engine owns the *schema*; `config.toml` is a rendering of it. Every
//! consumer that touches the file (startup check, console save, backup
//! restore, package upgrade) goes through this module so that:
//!
//! - a file written by an older engine is upgraded key-by-key
//!   ([`migrate`]) instead of being blindly copied;
//! - keys the engine does not know (hand-added, legacy, future) are
//!   **preserved** and reported, never silently dropped;
//! - the shipped default rendering ([`canonical_toml`]) is generated from
//!   [`Settings::default`], so a new field can never be forgotten in a
//!   hand-maintained example template.
//!
//! Everything works on `toml::Value` rather than on the typed structs: the
//! typed parse ignores unknown keys, so it must never be the thing that
//! rewrites the file.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use toml::Value;

use crate::settings::{Settings, SCHEMA_VERSION};

/// Result of comparing a config file with the current schema.
#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    /// `[meta] schema_version` found in the file (`None` when absent).
    pub schema_version: Option<u32>,
    /// Version this engine writes ([`SCHEMA_VERSION`]).
    pub expected_version: u32,
    /// Dotted keys present in the defaults but missing from the file.
    pub missing: Vec<String>,
    /// Dotted keys in the file that the engine does not know about.
    pub unknown: Vec<String>,
    /// Parse failure, when the file is not valid TOML at all.
    pub parse_error: Option<String>,
}

impl CheckReport {
    /// A file is "drifted" when it is not at the current schema version, is
    /// missing keys, or carries keys the engine would not write itself.
    pub fn drifted(&self) -> bool {
        self.parse_error.is_some()
            || self.missing_schema()
            || !self.missing.is_empty()
            || !self.unknown.is_empty()
    }

    /// `true` when the file predates the current schema version.
    pub fn missing_schema(&self) -> bool {
        self.schema_version.unwrap_or(0) < SCHEMA_VERSION
    }

    /// One-line, human-readable summary (used by the console banner and the
    /// `config check` CLI).
    pub fn summary(&self) -> String {
        if let Some(e) = &self.parse_error {
            return format!("config file does not parse: {}", e);
        }
        let mut parts = Vec::new();
        parts.push(match self.schema_version {
            Some(v) => format!("schema v{} (expected v{})", v, self.expected_version),
            None => format!("schema missing (expected v{})", self.expected_version),
        });
        if !self.missing.is_empty() {
            parts.push(format!("{} missing key(s)", self.missing.len()));
        }
        if !self.unknown.is_empty() {
            parts.push(format!("{} unknown key(s)", self.unknown.len()));
        }
        parts.join(", ")
    }
}

/// What a migration changed.
#[derive(Debug, Clone, Default)]
pub struct MigrateReport {
    /// Version the input file carried (0 when `[meta]` was absent).
    pub from: u32,
    /// Version the output file carries ([`SCHEMA_VERSION`]).
    pub to: u32,
    /// Dotted keys added from the defaults (previous value: default).
    pub added: Vec<String>,
    /// Dotted keys kept although the engine does not know them.
    pub unknown: Vec<String>,
    /// Backup file created before the rewrite, if any.
    pub backup: Option<String>,
}

impl MigrateReport {
    /// One-line summary for logs and the CLI.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "config migrated: schema v{} -> v{}, {} default block(s) added",
            self.from,
            self.to,
            self.added.len()
        );
        if !self.unknown.is_empty() {
            s.push_str(&format!(", {} unknown key(s) kept", self.unknown.len()));
        }
        s
    }
}

/// Render the current defaults as canonical TOML (every key explicit).
///
/// This is the single "template" of the project: `config check`, `config
/// export`, the console's "reset to defaults" and the migration baseline all
/// derive from it, so a struct field cannot drift away from a hand-written
/// example.
pub fn canonical_toml(settings: &Settings) -> Result<String, String> {
    toml::to_string_pretty(settings).map_err(|e| format!("cannot render config: {}", e))
}

/// The current defaults as a `toml::Value` tree (migration baseline).
pub fn default_value() -> Result<Value, String> {
    Value::try_from(Settings::default()).map_err(|e| format!("cannot render defaults: {}", e))
}

/// Compare TOML text against the current schema without writing anything.
pub fn check(content: &str) -> CheckReport {
    let mut report = CheckReport {
        expected_version: SCHEMA_VERSION,
        ..CheckReport::default()
    };
    let file: Value = match toml::from_str(content) {
        Ok(v) => v,
        Err(e) => {
            report.parse_error = Some(e.to_string());
            return report;
        }
    };
    report.schema_version = file
        .get("meta")
        .and_then(|m| m.get("schema_version"))
        .and_then(|v| v.as_integer())
        .map(|v| v.max(0) as u32);
    let defaults = match default_value() {
        Ok(d) => d,
        Err(e) => {
            report.parse_error = Some(e);
            return report;
        }
    };
    let mut missing = Vec::new();
    collect_missing(&defaults, &file, "", &mut missing);
    report.missing = missing;
    report.unknown = ignored_keys(content);
    report
}

/// Read a file and run [`check`] on it (unreadable file = parse error).
pub fn check_file(path: &str) -> CheckReport {
    match std::fs::read_to_string(path) {
        Ok(content) => check(&content),
        Err(e) => CheckReport {
            expected_version: SCHEMA_VERSION,
            parse_error: Some(format!("{}: {}", path, e)),
            ..CheckReport::default()
        },
    }
}

/// Upgrade TOML text to the current schema version.
///
/// Missing keys are filled from the defaults, unknown keys are kept as-is,
/// and `[meta].schema_version` is stamped. The output is a deterministic
/// rendering, so future runs converge.
pub fn migrate(content: &str) -> Result<(String, MigrateReport), String> {
    let mut file: Value = toml::from_str(content).map_err(|e| format!("invalid TOML: {}", e))?;
    let defaults = default_value()?;
    let mut report = MigrateReport {
        from: file
            .get("meta")
            .and_then(|m| m.get("schema_version"))
            .and_then(|v| v.as_integer())
            .map(|v| v.max(0) as u32)
            .unwrap_or(0),
        to: SCHEMA_VERSION,
        ..MigrateReport::default()
    };
    let mut added = Vec::new();
    fill_missing(&mut file, &defaults, "", &mut added);
    report.added = added;
    stamp_schema_version(&mut file);
    let text = toml::to_string_pretty(&file)
        .map_err(|e| format!("cannot render migrated config: {}", e))?;
    report.unknown = ignored_keys(&text);
    Ok((text, report))
}

/// Migrate a file in place (or to `out`), keeping a timestamped backup by
/// default. The write is atomic (temp file + rename).
pub fn migrate_file(path: &str, out: Option<&str>, backup: bool) -> Result<MigrateReport, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path, e))?;
    let (text, mut report) = migrate(&content)?;
    let target = out.unwrap_or(path);
    if backup && target == path {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bak = format!("{}.bak-{}", path, secs);
        std::fs::copy(path, &bak)
            .map_err(|e| format!("cannot back up {} -> {}: {}", path, bak, e))?;
        report.backup = Some(bak);
    }
    write_atomic(target, &text)?;
    Ok(report)
}

/// Write `text` to `path` via a temp file in the same directory + rename.
fn write_atomic(path: &str, text: &str) -> Result<(), String> {
    let dir = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        std::process::id()
    ));
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {:?}: {}", tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {}", path, e))?;
    Ok(())
}

fn stamp_schema_version(file: &mut Value) {
    if let Some(root) = file.as_table_mut() {
        let meta = root
            .entry("meta".to_string())
            .or_insert_with(|| Value::Table(toml::map::Map::new()));
        if let Some(meta) = meta.as_table_mut() {
            meta.insert(
                "schema_version".to_string(),
                Value::Integer(SCHEMA_VERSION as i64),
            );
        }
    }
}

/// Insert every default key the file is missing (recursing into tables).
fn fill_missing(target: &mut Value, defaults: &Value, prefix: &str, added: &mut Vec<String>) {
    let Some(def_table) = defaults.as_table() else {
        return;
    };
    let Some(tgt_table) = target.as_table_mut() else {
        return;
    };
    for (key, def) in def_table {
        let path = join(prefix, key);
        match tgt_table.get_mut(key) {
            Some(v @ Value::Table(_)) if def.is_table() => fill_missing(v, def, &path, added),
            Some(_) => {}
            None => {
                tgt_table.insert(key.clone(), def.clone());
                added.push(path);
            }
        }
    }
}

/// Collect default keys absent from the file.
fn collect_missing(defaults: &Value, file: &Value, prefix: &str, out: &mut Vec<String>) {
    let Some(def_table) = defaults.as_table() else {
        return;
    };
    for (key, def) in def_table {
        let path = join(prefix, key);
        match (file.get(key), def.is_table()) {
            (None, _) => out.push(path),
            (Some(v @ Value::Table(_)), true) => collect_missing(def, v, &path, out),
            _ => {}
        }
    }
}

/// Dotted paths the typed [`Settings`] parser ignored in `content`.
pub fn ignored_keys(content: &str) -> Vec<String> {
    let mut ignored = Vec::new();
    let de = toml::Deserializer::new(content);
    let _ = serde_ignored::deserialize::<_, _, Settings>(de, |path| ignored.push(path.to_string()));
    ignored
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{}.{}", prefix, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_rendering_round_trips_the_defaults() {
        let text = canonical_toml(&Settings::default()).expect("render");
        let parsed: Value = toml::from_str(&text).expect("parse rendered defaults");
        let defaults = default_value().expect("defaults value");
        assert_eq!(
            parsed, defaults,
            "rendered defaults must equal the baseline"
        );

        let settings = Settings::parse(&text).expect("rendered defaults must parse");
        assert_eq!(settings.meta.schema_version, SCHEMA_VERSION);
        let report = check(&text);
        assert!(!report.drifted(), "defaults must not drift: {:?}", report);
    }

    #[test]
    fn shipped_example_does_not_drift_from_defaults() {
        // The example is copied verbatim into release packages and offered as
        // the console's default template. Parsing alone is not enough: serde
        // fills omitted defaults, so only a full drift check catches missing
        // schema keys such as [meta] or commented-out defaults.
        let report = check(include_str!("../../config.toml.example"));
        assert!(
            !report.drifted(),
            "config.toml.example drifted: missing={:?}, unknown={:?}, schema={:?}, parse_error={:?}",
            report.missing,
            report.unknown,
            report.schema_version,
            report.parse_error
        );
        assert!(report.missing.is_empty(), "missing: {:?}", report.missing);
        assert!(report.unknown.is_empty(), "unknown: {:?}", report.unknown);
        assert_eq!(report.schema_version, Some(SCHEMA_VERSION));
    }

    #[test]
    fn a_minimal_old_file_is_upgraded_not_blindly_copied() {
        let old = "[server]\nbind_address = \"0.0.0.0\"\nport = 8080\nadmin_token_mode = \"off\"\n";
        let report_before = check(old);
        assert_eq!(report_before.schema_version, None);
        assert!(report_before.drifted());
        assert!(
            report_before.missing.contains(&"network".to_string()),
            "an absent section is reported by name: {:?}",
            report_before.missing
        );

        let (migrated, report) = migrate(old).expect("migrate");
        assert_eq!(report.from, 0);
        assert_eq!(report.to, SCHEMA_VERSION);
        assert!(
            report.added.contains(&"meta".to_string()),
            "an absent section is added wholesale: {:?}",
            report.added
        );

        let after = check(&migrated);
        assert_eq!(after.schema_version, Some(SCHEMA_VERSION));
        assert!(after.missing.is_empty(), "missing: {:?}", after.missing);

        // The user's explicit values survive the upgrade.
        let parsed = Settings::parse(&migrated).expect("migrated file parses");
        assert_eq!(parsed.server.port, 8080);
    }

    #[test]
    fn unknown_keys_are_reported_and_preserved() {
        let file = format!(
            "[server]\nbind_address = \"127.0.0.1\"\nport = 9090\nadmin_token_mode = \"off\"\n\
             legacy_knob = 7\n\n[future_section]\nflag = true\n\n[meta]\nschema_version = {}\n",
            SCHEMA_VERSION
        );
        let report = check(&file);
        assert!(report.unknown.contains(&"server.legacy_knob".to_string()));
        assert!(report.unknown.contains(&"future_section".to_string()));

        let (migrated, mreport) = migrate(&file).expect("migrate");
        assert!(mreport.unknown.contains(&"server.legacy_knob".to_string()));
        assert!(migrated.contains("legacy_knob"));
        assert!(migrated.contains("future_section"));
        // The engine still parses the file (unknown keys are ignored by serde).
        Settings::parse(&migrated).expect("file with extra keys parses");
    }

    #[test]
    fn option_keys_are_wired_even_when_the_default_render_omits_them() {
        // `None` options are skipped by serde's rendering, so these keys are
        // absent from the canonical defaults yet fully wired. They must not be
        // reported as unknown (iStoreOS surfaced exactly this false positive).
        let file = format!(
            "[server]\nadmin_token = \"tok\"\n\n[network]\nfcc_interface = \"\"\n\n\
             [logging]\ndir = \"/var/log/omniiptv\"\n\n[meta]\nschema_version = {}\n",
            SCHEMA_VERSION
        );
        let report = check(&file);
        assert!(
            report.unknown.is_empty(),
            "wired Option keys reported as unknown: {:?}",
            report.unknown
        );
    }

    #[test]
    fn broken_toml_is_a_parse_error_not_a_panic() {
        let report = check("not = [valid");
        assert!(report.parse_error.is_some());
        assert!(report.drifted());
        assert!(migrate("not = [valid").is_err());
    }
}
