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
use omni_core_logic::settings::{EXAMPLE_CONFIG, Settings};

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
    let Ok(entries) = fs::read_dir(dir) else { return };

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
    let Some(dir) = p.parent() else { return Vec::new() };
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };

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

/// Write a validated content to `path`: backups the current file (when one
/// exists) and atomically replaces it, pruning old backups.
pub fn write_validated(path: &str, content: &str) -> Result<Option<String>, String> {
    let _guard = lock();
    validate(content)?;
    let backup = if file_exists(path) {
        let target = backup_name_for(path).ok_or("无法生成备份名")?;
        fs::copy(path, &target).map_err(|e| format!("备份当前配置失败：{}", e))?;
        Some(target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
    } else {
        None
    };
    atomic_write(path, content)?;
    prune_backups(path);
    Ok(backup)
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
