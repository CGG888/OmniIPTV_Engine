//! On-disk engine configuration file management.
//!
//! The engine is configured from a single file whose path is fixed at startup
//! (`-c` / default `config.toml`); clients never supply a path. This module
//! offers whole-file read/write with:
//! - validation **before** any write, using the same strict
//!   [`Settings::parse`] used at startup (bad content is rejected with no
//!   disk change),
//! - atomic replace (temp file in the same directory + rename),
//! - timestamped backups next to the file (`<name>.bak-YYYYmmddHHMMSS`, pruned
//!   to the newest [`MAX_BACKUPS`]),
//! - restore of the latest backup and reset to the shipped example template
//!   ([`omni_core_logic::settings::EXAMPLE_CONFIG`]).
//!
//! All operations are serialized through a process-wide mutex so concurrent
//! requests cannot interleave a write and a backup/prune.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Local;
use omni_core_logic::settings::{Settings, EXAMPLE_CONFIG};

/// How many timestamped backups are kept next to the config file.
pub const MAX_BACKUPS: usize = 5;

/// Serialize all file mutations (reads are cheap and left unlocked).
static FILE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Validate config content with the same strict parse used at startup.
pub fn validate(content: &str) -> Result<(), String> {
    Settings::parse(content)
        .map(|_| ())
        .map_err(|e| format!("配置校验失败：{}", e))
}

fn file_exists(path: &str) -> bool {
    Path::new(path).is_file()
}

fn backup_name_for(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    let name = p.file_name()?.to_string_lossy().into_owned();
    let ts = Local::now().format("%Y%m%d%H%M%S");
    let backup = p.with_file_name(format!("{}.bak-{}", name, ts));
    Some(backup)
}

/// Atomically replace `path` with `content` (temp file in the same dir, then
/// rename). Callers must have validated `content` first.
fn atomic_write(path: &str, content: &str) -> Result<(), String> {
    let p = Path::new(path);
    let dir = p.parent().unwrap_or_else(|| Path::new("."));
    let file_name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{}",
        file_name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::write(&tmp, content).map_err(|e| format!("写入临时文件失败：{}", e))?;
    fs::rename(&tmp, p).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换配置文件失败：{}", e)
    })?;
    Ok(())
}

/// Keep only the newest `MAX_BACKUPS` backups for `path`.
fn prune_backups(path: &str) {
    let p = Path::new(path);
    let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return;
    };
    let prefix = format!("{}.bak-", name);
    let Some(dir) = p.parent() else { return };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let mut backups: Vec<(PathBuf, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let fname = e.file_name().to_string_lossy().into_owned();
            if !fname.starts_with(&prefix) {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((e.path(), mtime))
        })
        .collect();
    backups.sort_by(|a, b| b.1.cmp(&a.1)); // newest first
    for (old, _) in backups.into_iter().skip(MAX_BACKUPS) {
        let _ = fs::remove_file(old);
    }
}

/// Read the current file. `Err` when the file does not exist or is unreadable.
pub fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("读取配置文件失败：{}", e))
}

/// List backups for `path`, newest first: `(name, size, mtime_epoch_ms)`.
pub fn list_backups(path: &str) -> Vec<(String, u64, i64)> {
    let p = Path::new(path);
    let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Vec::new();
    };
    let prefix = format!("{}.bak-", name);
    let Some(dir) = p.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut out: Vec<(String, u64, i64)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let fname = e.file_name().to_string_lossy().into_owned();
            if !fname.starts_with(&prefix) {
                return None;
            }
            let meta = e.metadata().ok()?;
            let mtime = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis() as i64;
            Some((fname, meta.len(), mtime))
        })
        .collect();
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

/// Lock-free core of [`write_validated`]. Callers that already hold the
/// process-wide [`lock`] (e.g. [`update_fields`]) must use this instead of
/// [`write_validated`], which re-acquires the same non-reentrant mutex and
/// deadlocks the request (observed as the console save hanging on
/// "校验并保存中…").
fn write_validated_locked(path: &str, content: &str) -> Result<Option<String>, String> {
    validate(content)?;
    let backup = if file_exists(path) {
        let target = backup_name_for(path).ok_or("无法生成备份名")?;
        fs::copy(path, &target).map_err(|e| format!("备份当前配置失败：{}", e))?;
        Some(
            target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    } else {
        None
    };
    atomic_write(path, content)?;
    prune_backups(path);
    Ok(backup)
}

/// Write a validated content to `path`: backups the current file (when one
/// exists) and atomically replaces it, pruning old backups.
pub fn write_validated(path: &str, content: &str) -> Result<Option<String>, String> {
    let _guard = lock();
    write_validated_locked(path, content)
}

/// Restore a specific backup (by file name inside the same directory) or the
/// newest one when `name` is empty. Re-validates before replacing.
pub fn restore(path: &str, name: Option<&str>) -> Result<(), String> {
    let _guard = lock();
    let backups = list_backups(path);
    let chosen = match name {
        Some(n) if !n.is_empty() => {
            let p = Path::new(n);
            let Some(fname) = p.file_name().map(|x| x.to_string_lossy().into_owned()) else {
                return Err("非法的备份名".into());
            };
            // Only accept names that are actual backups of this file.
            let target = Path::new(path)
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&fname);
            if !backups.iter().any(|(b, _, _)| b == &fname) {
                return Err("备份不存在".into());
            }
            target
        }
        _ => {
            let Some((first, _, _)) = backups.first() else {
                return Err("没有可用备份".into());
            };
            Path::new(path)
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(first)
        }
    };
    let content = fs::read_to_string(&chosen).map_err(|e| format!("读取备份失败：{}", e))?;
    // Restoring a backup written by an older engine: upgrade it to the current
    // schema *before* validating. New keys get their defaults and unknown keys
    // stay as they are, so a restore is never "shorter" than the live schema.
    let content = match omni_core_logic::config_tools::migrate(&content) {
        Ok((migrated, report)) => {
            if report.from < report.to || !report.added.is_empty() {
                tracing::info!(
                    "restore: {} ({} key(s) added, {} unknown kept)",
                    report.summary(),
                    report.added.len(),
                    report.unknown.len()
                );
            }
            migrated
        }
        Err(e) => return Err(format!("备份无法迁移：{}", e)),
    };
    validate(&content)?;
    // Back up the (possibly broken) current file before replacing it, then
    // replace via the same atomic path.
    if file_exists(path) {
        if let Some(target) = backup_name_for(path) {
            let _ = fs::copy(path, &target);
        }
    }
    atomic_write(path, &content)?;
    prune_backups(path);
    Ok(())
}

/// Reset the config file to the shipped example template (validated first).
pub fn reset_default(path: &str) -> Result<Option<String>, String> {
    write_validated(path, EXAMPLE_CONFIG)
}

/// Stat info for the current file: `(exists, size, mtime_epoch_ms)`.
pub fn info(path: &str) -> (bool, u64, Option<i64>) {
    let p = Path::new(path);
    match fs::metadata(p) {
        Ok(m) => {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            (m.is_file(), m.len(), mt)
        }
        Err(_) => (false, 0, None),
    }
}

// ---------------------------------------------------------------------------
// Section-scoped field updates (structured config editing for the console).
//
// Editing strategy: locate the exact top-level section in the raw text, then
// rewrite only the requested `key = value` lines inside it, leaving comments,
// blank lines, other keys and other sections untouched (no TOML round-trip,
// which would drop operator comments/formatting).
// ---------------------------------------------------------------------------

/// A single field patch: `value` is the raw TOML value text (e.g. `"eth2"`,
/// `64`, `8080`), produced by the caller (see [`quoted`] for strings).
pub struct FieldPatch {
    pub section: String,
    pub key: String,
    pub value: String,
}

/// Serialize a string as a TOML basic-string literal (escapes `\` and `"`).
pub fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Apply section-scoped patches to `content`. Errors when a target section is
/// absent (callers may fall back to the example template first).
pub fn apply_field_patches(content: &str, patches: &[FieldPatch]) -> Result<String, String> {
    // Split into lines while remembering whether the file ended with a newline.
    let had_trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.split('\n').map(|s| s.to_string()).collect();
    if had_trailing_nl {
        lines.pop(); // trailing "" from the final '\n'
    }

    // Section end = next header line (any section) or EOF.
    fn section_end(headers: &[(String, usize)], start: usize) -> usize {
        headers
            .iter()
            .find(|(_, i)| *i > start)
            .map(|(_, i)| *i)
            .unwrap_or(usize::MAX)
    }

    let mut section_seen: Vec<String> = Vec::new();
    for p in patches {
        if !section_seen.contains(&p.section) {
            section_seen.push(p.section.clone());
        }
    }

    for section in &section_seen {
        // Re-scan headers on every section: an append below shifts the line
        // indices of all later headers, so stale positions would corrupt the
        // next section's boundaries.
        let headers: Vec<(String, usize)> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let t = line.trim();
                t.starts_with('[') && t.ends_with(']')
            })
            .map(|(i, line)| {
                let t = line.trim();
                (t[1..t.len() - 1].trim().to_string(), i)
            })
            .collect();

        // Last occurrence of this section's header (a section is normally
        // unique; a later re-open would only redefine keys anyway).
        let Some((_, start)) = headers.iter().rev().find(|(n, _)| n == section).cloned() else {
            return Err(format!("配置文件中没有 [{}] 节，无法写入该节字段", section));
        };
        let end = section_end(&headers, start);

        // Per patch: (1) rewrite a live `key = value` line, (2) else activate a
        // commented example `# key = value` in place, (3) else queue an append.
        // A key is handled by exactly one branch so no duplicate key appears.
        let mut pending: Vec<&FieldPatch> = Vec::new();

        for p in patches.iter().filter(|p| p.section == *section) {
            // (1) live line
            let mut done = false;
            for abs in start + 1..end.min(lines.len()) {
                let t = lines[abs].trim_start();
                if !t.starts_with('#') {
                    if let Some((k, _)) = t.split_once('=') {
                        if k.trim() == p.key {
                            let indent: String = lines[abs]
                                .chars()
                                .take_while(|c| c.is_whitespace())
                                .collect();
                            lines[abs] = format!("{}{} = {}", indent, p.key, p.value);
                            done = true;
                            break;
                        }
                    }
                }
            }
            if done {
                continue;
            }
            // (2) commented example in the same section
            for abs in start + 1..end.min(lines.len()) {
                let t = lines[abs].trim_start();
                if let Some(rest) = t.strip_prefix('#') {
                    if let Some((k, _)) = rest.trim_start().split_once('=') {
                        if k.trim() == p.key {
                            lines[abs] = format!("{} = {}", p.key, p.value);
                            done = true;
                            break;
                        }
                    }
                }
            }
            if !done {
                pending.push(p);
            }
        }

        // (3) keys that exist in neither form: append after the section's last
        // non-comment content line (or directly after the header).
        if !pending.is_empty() {
            let mut anchor = start;
            for abs in start + 1..end.min(lines.len()) {
                let t = lines[abs].trim();
                if !t.is_empty() && !t.starts_with('#') {
                    anchor = abs;
                }
            }
            let mut at = anchor + 1;
            for p in &pending {
                lines.insert(at, format!("{} = {}", p.key, p.value));
                at += 1;
            }
        }
    }

    let mut out = lines.join("\n");
    if had_trailing_nl {
        out.push('\n');
    }
    Ok(out)
}

/// Section-scoped field update on the config file on disk. Reads the current
/// file (or falls back to the shipped example template when it does not exist
/// yet), applies [`apply_field_patches`], then saves through the same
/// validate-then-atomic-write path as whole-file saves.
///
/// Returns the created backup file name (None when no prior file existed).
pub fn update_fields(path: &str, patches: &[FieldPatch]) -> Result<Option<String>, String> {
    let _guard = lock();
    let existing = Path::new(path).is_file();
    let content = if existing {
        read(path)?
    } else {
        EXAMPLE_CONFIG.to_string()
    };
    let next = apply_field_patches(&content, patches)?;
    // write_validated_locked: this function already holds FILE_LOCK and
    // calling write_validated would deadlock on the same mutex.
    write_validated_locked(path, &next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core_logic::settings::{Settings, EXAMPLE_CONFIG as CFG_EXAMPLE};

    fn patch(section: &str, key: &str, value: &str) -> FieldPatch {
        FieldPatch {
            section: section.to_string(),
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    #[test]
    fn replaces_live_keys_and_preserves_other_sections() {
        let base = "[server]\nbind_address = \"0.0.0.0\"\nport = 8080\n\n[network]\nmulticast_ttl = 64\nmulticast_interface = \"eth2\"\n\n[network.igmp]\nauto_fallback = true\n";
        let out = apply_field_patches(
            base,
            &[
                patch("server", "port", "9090"),
                patch("network", "multicast_ttl", "128"),
                patch("network", "multicast_interface", &quoted("eth9")),
            ],
        )
        .unwrap();
        assert!(out.contains("port = 9090"));
        assert!(out.contains("multicast_ttl = 128"));
        assert!(out.contains("multicast_interface = \"eth9\""));
        // untouched section and its values stay byte-identical.
        assert!(out.contains("[network.igmp]\nauto_fallback = true"));
        assert!(out.contains("bind_address = \"0.0.0.0\""));
        assert_eq!(out.matches("multicast_ttl").count(), 1);
        assert_eq!(out.matches("multicast_interface = \"eth2\"").count(), 0);
    }

    #[test]
    fn missing_key_is_appended_inside_its_section() {
        let base =
            "[server]\nbind_address = \"0.0.0.0\"\nport = 8080\n\n[network]\nmulticast_ttl = 64\n";
        let out =
            apply_field_patches(base, &[patch("network", "igmp_leave_delay_ms", "5000")]).unwrap();
        assert!(out.contains("multicast_ttl = 64"));
        // appended after the last key of [network], before the following content
        let net = out.split("[network]").nth(1).unwrap();
        assert!(net.contains("multicast_ttl = 64\nigmp_leave_delay_ms = 5000"));
    }

    #[test]
    fn commented_example_key_is_activated_in_place() {
        // The shipped template ships caps as commented examples.
        assert!(CFG_EXAMPLE.contains("# max_channels ="));
        let out = apply_field_patches(
            CFG_EXAMPLE,
            &[
                patch("network", "max_channels", "512"),
                patch("network", "max_subscriptions", "2048"),
            ],
        )
        .unwrap();
        assert!(out.contains("max_channels = 512"));
        assert!(out.contains("max_subscriptions = 2048"));
        // The example still parses after the edit (validation gate).
        Settings::parse(&out).expect("patched example must stay valid");
        // No duplicate live keys.
        assert_eq!(out.matches("max_channels =").count(), 1);
    }

    #[test]
    fn missing_section_is_an_error() {
        let base = "[database]\nbackend = \"sqlite\"\n";
        let err = apply_field_patches(base, &[patch("server", "port", "1")]).unwrap_err();
        assert!(err.contains("[server]"));
    }

    #[test]
    fn quoted_escapes_backslash_and_quote() {
        assert_eq!(quoted("eth2"), "\"eth2\"");
        assert_eq!(quoted("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn restoring_an_old_backup_upgrades_it_to_the_current_schema() {
        let dir = std::env::temp_dir().join(format!("omni-restore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        // Pre-versioning backup: no [meta], no [network], one operator key.
        let old = "[server]\nbind_address = \"127.0.0.1\"\nport = 8081\nadmin_token_mode = \"off\"\nlegacy = 1\n";
        let backup_name = "config.toml.bak-20260101000000";
        fs::write(dir.join(backup_name), old).unwrap();
        fs::write(&path, old).unwrap();
        let path_str = path.to_str().unwrap();

        restore(path_str, Some(backup_name)).expect("restore an old backup");

        let live = fs::read_to_string(&path).unwrap();
        let report = omni_core_logic::config_tools::check(&live);
        assert_eq!(
            report.schema_version,
            Some(omni_core_logic::settings::SCHEMA_VERSION),
            "restored file must carry the current schema version"
        );
        assert!(report.missing.is_empty(), "missing: {:?}", report.missing);
        assert!(live.contains("legacy = 1"), "unknown key kept:\n{live}");
        assert!(live.contains("port = 8081"), "explicit value kept:\n{live}");
        let _ = fs::remove_dir_all(&dir);
    }
}
