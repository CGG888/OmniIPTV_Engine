//! Tail reader for the engine's rotating log files.
//!
//! The `/status` page renders live logs by polling `GET /api/logs`, which reads
//! the tail of the newest `omniiptv.log.YYYY-MM-DD` file under `[logging].dir`
//! (falling back to an explicitly selected file). Reading is bounded by both a
//! byte window and a line cap so the endpoint stays cheap even on huge logs.

use std::fs;
use std::io::{Read, Seek, SeekFrom};

/// Result of a tail read, serialised into the `/api/logs` JSON response.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogTail {
    /// Whether file logging is configured (`[logging].dir` set & non-empty).
    pub enabled: bool,
    /// Configured log directory.
    pub dir: Option<String>,
    /// Engine's configured capture level (`[logging].level` / RUST_LOG wins).
    pub configured_level: String,
    /// The file the tail was read from (newest unless a specific one was asked).
    pub file: Option<String>,
    /// All `omniiptv.log*` files in the directory, newest first.
    pub files: Vec<String>,
    /// Tail lines, oldest→newest, capped at `max_lines`.
    pub lines: Vec<String>,
    /// Total size of the file read (bytes).
    pub total_bytes: u64,
    /// True when only a suffix of the file was read (older lines exist).
    pub truncated: bool,
}

const PREFIX: &str = "omniiptv.log";

/// Collect tail info for the log directory configured in `[logging]`.
///
/// * `want_file` — optional explicit file name (must be a listed file; ignored
///   when missing/unsafe).
/// * `max_lines` — line cap on the returned tail (clamped to 1..=2000).
/// * `tail_bytes` — byte window from the end (clamped to 4096..=1 MiB).
pub fn collect(
    dir: Option<&str>,
    configured_level: String,
    want_file: Option<&str>,
    max_lines: usize,
    tail_bytes: u64,
) -> LogTail {
    let max_lines = max_lines.clamp(1, 2000);
    let tail_bytes = tail_bytes.clamp(4096, 1 << 20);

    let dir = dir.map(str::trim).filter(|d| !d.is_empty()).map(String::from);
    let Some(dir) = dir else {
        return LogTail {
            enabled: false,
            dir: None,
            configured_level,
            file: None,
            files: Vec::new(),
            lines: Vec::new(),
            total_bytes: 0,
            truncated: false,
        };
    };

    // List candidate files, newest (lexicographically-largest daily name) first.
    let mut files: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(PREFIX))
            .collect();
        names.sort_unstable_by(|a, b| b.cmp(a)); // descending
        files = names;
    }

    // Pick the requested file when present, otherwise the newest.
    let chosen: Option<String> = match want_file {
        Some(w) if files.iter().any(|f| f == w) => Some(w.to_string()),
        _ => files.first().cloned(),
    };

    let Some(file) = chosen else {
        return LogTail {
            enabled: true,
            dir: Some(dir),
            configured_level,
            file: None,
            files,
            lines: Vec::new(),
            total_bytes: 0,
            truncated: false,
        };
    };

    // Read the tail window (best-effort; malformed file ⇒ empty output).
    let path = std::path::Path::new(&dir).join(&file);
    let mut content = String::new();
    let mut total_bytes = 0u64;
    let mut truncated = false;
    if let Ok(mut f) = fs::File::open(&path) {
        if let Ok(meta) = f.metadata() {
            total_bytes = meta.len();
            let start = total_bytes.saturating_sub(tail_bytes);
            if start > 0 {
                truncated = true;
                let _ = f.seek(SeekFrom::Start(start));
                let mut buf = String::new();
                if f.read_to_string(&mut buf).is_ok() {
                    // Drop the first (possibly partial) line of the window.
                    if let Some(pos) = buf.find('\n') {
                        buf = buf[pos + 1..].to_string();
                    }
                }
                content = buf;
            } else if f.read_to_string(&mut content).is_err() {
                content = String::new();
            }
        }
    }

    let mut lines: Vec<String> = content.lines().map(String::from).collect();
    if lines.len() > max_lines {
        lines = lines[lines.len() - max_lines..].to_vec();
        truncated = true;
    }

    LogTail {
        enabled: true,
        dir: Some(dir),
        configured_level,
        file: Some(file),
        files,
        lines,
        total_bytes,
        truncated,
    }
}
