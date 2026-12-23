//! Timeshift module with three-mode architecture
//!
//! Supports three modes:
//! 1. HTTP Template: Operator provides replay URL template
//! 2. RTSP Bridge: Operator uses private RTSP replay protocol
//! 3. Local Rolling: Local SSD recording fallback
//!
//! **Key Features from Documentation:**
//! - 5-minute TS segment slicing
//! - 20GB storage quota with FIFO eviction
//! - 4MB SSD write buffer protection
//! - China timezone (UTC+8) handling

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

/// Timeshift mode configuration
#[derive(Debug, Clone)]
pub enum TimeshiftMode {
    /// Operator provides HTTP replay URL template
    HttpTemplate {
        template: String, // e.g., "http://source?btime={btime}&etime={etime}"
    },
    /// Operator uses RTSP replay protocol
    RtspBridge { rtsp_url: String },
    /// Local SSD rolling recording
    LocalRolling {
        storage_path: String,
        chunk_size_mb: u32,
        retention_hours: u32,
        write_buffer_kb: u32, // SSD write protection: buffer 4MB before write
        max_storage_gb: u32,  // Storage quota (default 20GB)
    },
}

impl Default for TimeshiftMode {
    fn default() -> Self {
        TimeshiftMode::LocalRolling {
            storage_path: "/var/lib/omniiptv/timeshift".to_string(),
            chunk_size_mb: 128,
            retention_hours: 72,
            write_buffer_kb: 4096, // 4MB buffer per documentation
            max_storage_gb: 20,
        }
    }
}

/// Timeshift configuration
#[derive(Debug, Clone)]
pub struct TimeshiftConfig {
    pub enabled: bool,
    pub default_mode: TimeshiftMode,
}

impl Default for TimeshiftConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_mode: TimeshiftMode::default(),
        }
    }
}

/// Parse playseek parameter
/// Format: "YYYYMMDDHHMMSS-YYYYMMDDHHMMSS"
pub fn parse_playseek(playseek: &str) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
    let parts: Vec<&str> = playseek.split('-').collect::<Vec<_>>();
    if parts.len() != 2 {
        return None;
    }

    let china_tz = FixedOffset::east_opt(8 * 3600)?;

    let parse_ts = |s: &str| -> Option<DateTime<FixedOffset>> {
        if s.len() != 14 {
            return None;
        }
        let year: i32 = s[0..4].parse().ok()?;
        let month: u32 = s[4..6].parse().ok()?;
        let day: u32 = s[6..8].parse().ok()?;
        let hour: u32 = s[8..10].parse().ok()?;
        let min: u32 = s[10..12].parse().ok()?;
        let sec: u32 = s[12..14].parse().ok()?;

        // The operator's catch-up time is a *local* wall clock (China time):
        // attaching it to +08:00 keeps the digits as written. Treating it as
        // UTC and converting to +08:00 (the previous behaviour) shifted every
        // replay window by 8 hours.
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|d| d.and_hms_opt(hour, min, sec))
            .and_then(|dt| dt.and_local_timezone(china_tz).single())
    };

    Some((parse_ts(parts[0])?, parse_ts(parts[1])?))
}

/// Convert Unix timestamp to China time string (YYYYMMDDHHMMSS)
pub fn unix_to_china_time(timestamp: i64) -> String {
    let china_tz = FixedOffset::east_opt(8 * 3600).unwrap();
    let dt = chrono::DateTime::from_timestamp(timestamp, 0)
        .unwrap()
        .with_timezone(&china_tz);
    dt.format("%Y%m%d%H%M%S").to_string()
}

/// Timeshift router - routes timeshift requests to appropriate mode
pub struct TimeshiftRouter {
    config: TimeshiftConfig,
}

impl TimeshiftRouter {
    pub fn new(config: TimeshiftConfig) -> Self {
        Self { config }
    }

    /// Route a timeshift request to the appropriate mode
    /// Returns the URL or file path to the timeshift content
    pub fn route(&self, channel_id: u32, playseek: &str) -> Option<TimeshiftRoute> {
        if !self.config.enabled {
            return None;
        }

        match &self.config.default_mode {
            TimeshiftMode::HttpTemplate { template } => {
                self.route_http_template(channel_id, playseek, template)
            }
            TimeshiftMode::RtspBridge { rtsp_url } => {
                // No configured RTSP replay base → nothing to route to. Never
                // hand back an empty URL as if it were playable (P2-2).
                let url = rtsp_url.trim();
                (!url.is_empty()).then(|| TimeshiftRoute::RtspBridge(url.to_string()))
            }
            TimeshiftMode::LocalRolling { storage_path, .. } => {
                self.route_local_rolling(channel_id, playseek, storage_path)
            }
        }
    }

    /// Route to HTTP template mode
    fn route_http_template(
        &self,
        channel_id: u32,
        playseek: &str,
        template: &str,
    ) -> Option<TimeshiftRoute> {
        let (start, end) = parse_playseek(playseek)?;
        let btime = unix_to_china_time(start.timestamp());
        let etime = unix_to_china_time(end.timestamp());

        let url = template
            .replace("{btime}", &btime)
            .replace("{etime}", &etime)
            .replace("{channel}", &channel_id.to_string());

        Some(TimeshiftRoute::HttpUrl(url))
    }

    /// Route to local rolling mode.
    ///
    /// The segment path is rooted at the configured `[timeshift.local_rolling]
    /// storage_path` (P2-2: it used to ignore the setting and hard-code
    /// `/mnt/nvme_ssd/timeshift`). The `{date}` directory keeps the layout the
    /// recorder writes into; an empty setting falls back to the documented
    /// default directory.
    fn route_local_rolling(
        &self,
        channel_id: u32,
        playseek: &str,
        storage_path: &str,
    ) -> Option<TimeshiftRoute> {
        let (start, _end) = parse_playseek(playseek)?;

        // Generate segment path based on start time
        let date_dir = start.format("%Y%m%d").to_string();
        let filename = format!("{}_{}.ts", channel_id, start.format("%Y%m%d%H%M%S"));
        let root = storage_path.trim().trim_end_matches('/');
        let root = if root.is_empty() {
            "/var/lib/omniiptv/timeshift"
        } else {
            root
        };

        // In a full implementation, this would look up the actual segment file
        Some(TimeshiftRoute::LocalFile(
            Path::new(root)
                .join(channel_id.to_string())
                .join(&date_dir)
                .join(&filename),
        ))
    }

    /// Get configuration
    pub fn config(&self) -> &TimeshiftConfig {
        &self.config
    }
}

/// Result of timeshift routing
#[derive(Debug, Clone)]
pub enum TimeshiftRoute {
    /// HTTP URL for replay
    HttpUrl(String),
    /// RTSP bridge URL
    RtspBridge(String),
    /// Local file path
    LocalFile(PathBuf),
}

impl TimeshiftRoute {
    pub fn is_local(&self) -> bool {
        matches!(self, TimeshiftRoute::LocalFile(_))
    }

    pub fn as_str(&self) -> &str {
        match self {
            TimeshiftRoute::HttpUrl(url) => url,
            TimeshiftRoute::RtspBridge(url) => url,
            TimeshiftRoute::LocalFile(path) => path.to_str().unwrap_or(""),
        }
    }
}

/// SSD write protection buffer
/// Accumulates data before flushing to disk to extend SSD寿命
pub struct WriteBuffer {
    buffer: Vec<u8>,
    threshold: usize,
    path: PathBuf,
    current_file: Option<PathBuf>,
}

impl WriteBuffer {
    pub fn new(storage_path: &str, buffer_size_kb: u32) -> Self {
        Self {
            buffer: Vec::with_capacity(buffer_size_kb as usize * 1024),
            threshold: buffer_size_kb as usize * 1024,
            path: PathBuf::from(storage_path),
            current_file: None,
        }
    }

    /// Write data to buffer
    /// Automatically flushes when threshold is reached
    pub async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.buffer.extend_from_slice(data);

        // Flush to disk when threshold is reached
        if self.buffer.len() >= self.threshold {
            self.flush().await?;
        }

        Ok(())
    }

    /// Flush buffer to disk
    pub async fn flush(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }

        let file = self.get_current_file()?;

        // Create parent directories if needed
        if let Some(parent) = file.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }

        // Open file in append mode
        let mut open_options = tokio::fs::OpenOptions::new();
        open_options.create(true).append(true);

        let mut file = open_options.open(&file).await?;
        let flushed_bytes = self.buffer.len();
        file.write_all(&self.buffer).await?;
        file.flush().await?;

        self.buffer.clear();
        info!("Flushed {} bytes to {:?}", flushed_bytes, file);

        Ok(())
    }

    /// Get or create current file path
    fn get_current_file(&mut self) -> std::io::Result<PathBuf> {
        if let Some(ref path) = self.current_file {
            return Ok(path.clone());
        }

        // Generate filename based on current time
        let now = chrono::Local::now();
        let filename = format!("{}.ts", now.format("%Y%m%d%H%M%S"));
        let path = self.path.join(filename);
        self.current_file = Some(path.clone());
        Ok(path)
    }

    /// Get buffer size
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Check if buffer is empty
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Set new file (called when starting new segment)
    pub async fn rotate(&mut self) -> std::io::Result<PathBuf> {
        // Flush existing data first
        if !self.buffer.is_empty() {
            self.flush().await?;
        }

        // Generate new filename
        let now = chrono::Local::now();
        let filename = format!("{}.ts", now.format("%Y%m%d%H%M%S"));
        let path = self.path.join(filename);
        self.current_file = Some(path.clone());
        Ok(path)
    }
}

/// Local rolling recorder for timeshift
pub struct LocalRollingRecorder {
    config: TimeshiftMode,
    active_buffer: WriteBuffer,
    storage_used_bytes: u64,
}

impl LocalRollingRecorder {
    pub fn new(config: TimeshiftMode) -> Self {
        let (storage_path, write_buffer_kb) = match &config {
            TimeshiftMode::LocalRolling {
                storage_path,
                write_buffer_kb,
                ..
            } => (storage_path.clone(), *write_buffer_kb),
            _ => ("/var/lib/omniiptv/timeshift".to_string(), 4096),
        };

        Self {
            config,
            active_buffer: WriteBuffer::new(&storage_path, write_buffer_kb),
            storage_used_bytes: 0,
        }
    }

    /// Write TS data to the rolling buffer
    pub async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.active_buffer.write(data).await
    }

    /// Start a new segment (called every 5 minutes per documentation)
    pub async fn new_segment(&mut self) -> std::io::Result<PathBuf> {
        let path = self.active_buffer.rotate().await?;

        // Check storage quota and evict old files if needed
        self.check_storage_quota().await?;

        Ok(path)
    }

    /// Check storage quota and evict oldest files if needed
    async fn check_storage_quota(&mut self) -> std::io::Result<()> {
        let max_storage_bytes = match &self.config {
            TimeshiftMode::LocalRolling { max_storage_gb, .. } => {
                *max_storage_gb as u64 * 1024 * 1024 * 1024
            }
            _ => 20 * 1024 * 1024 * 1024,
        };

        let used = self.calculate_storage_used().await?;
        self.storage_used_bytes = used;

        if used > max_storage_bytes {
            warn!(
                "Storage quota exceeded ({} > {}), evicting old files",
                used, max_storage_bytes
            );
            self.evict_oldest_files((used - max_storage_bytes) * 2)
                .await?;
        }

        Ok(())
    }

    /// Calculate total storage used
    async fn calculate_storage_used(&self) -> std::io::Result<u64> {
        let mut total = 0u64;

        if let TimeshiftMode::LocalRolling { storage_path, .. } = &self.config {
            let path = Path::new(storage_path);
            if path.exists() {
                let mut dir = tokio::fs::read_dir(path).await?;
                while let Some(entry) = dir.next_entry().await? {
                    if entry.file_type().await?.is_file() {
                        if let Ok(metadata) = entry.metadata().await {
                            total += metadata.len();
                        }
                    }
                }
            }
        }

        Ok(total)
    }

    /// Evict oldest files to free space
    async fn evict_oldest_files(&mut self, bytes_to_free: u64) -> std::io::Result<()> {
        let mut freed = 0u64;

        if let TimeshiftMode::LocalRolling {
            storage_path,
            retention_hours,
            ..
        } = &self.config
        {
            let mut entries = tokio::fs::read_dir(storage_path).await?;

            // Collect files with their modification times
            let mut files: Vec<_> = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                if entry.file_type().await?.is_file() {
                    if let Ok(metadata) = entry.metadata().await {
                        let modified = metadata.modified().ok();
                        let size = metadata.len();
                        files.push((entry.path(), modified, size));
                    }
                }
            }

            // Sort by modification time (oldest first)
            files.sort_by(|a, b| a.1.cmp(&b.1));

            // Delete oldest files until we've freed enough space
            for (path, _, size) in files {
                if freed >= bytes_to_free {
                    break;
                }
                tokio::fs::remove_file(&path).await.ok();
                freed += size;
                info!("Evicted old timeshift file: {:?}", path);
            }
        }

        Ok(())
    }

    /// Get storage statistics
    pub fn storage_stats(&self) -> StorageStats {
        StorageStats {
            used_bytes: self.storage_used_bytes,
            buffer_bytes: self.active_buffer.len() as u64,
        }
    }
}

/// Storage statistics
#[derive(Debug)]
pub struct StorageStats {
    pub used_bytes: u64,
    pub buffer_bytes: u64,
}

impl Default for TimeshiftRouter {
    fn default() -> Self {
        Self::new(TimeshiftConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_playseek() {
        let (start, end) = parse_playseek("20240101120000-20240101130000").unwrap();
        assert_eq!(start.year(), 2024);
        assert_eq!(start.month(), 1);
        assert_eq!(start.day(), 1);
        assert_eq!(start.hour(), 12);
    }

    #[test]
    fn test_timeshift_route() {
        let route = TimeshiftRoute::HttpUrl("http://test".to_string());
        assert!(!route.is_local());

        let local = TimeshiftRoute::LocalFile(PathBuf::from("/test"));
        assert!(local.is_local());
    }

    /// P2-2: the local-rolling route honours the configured storage root and
    /// an unset rtsp_bridge URL is not reported as a playable route.
    #[test]
    fn router_honours_storage_path_and_refuses_an_empty_rtsp_bridge() {
        let router = TimeshiftRouter::new(TimeshiftConfig {
            enabled: true,
            default_mode: TimeshiftMode::LocalRolling {
                storage_path: "/srv/replay/".to_string(),
                chunk_size_mb: 128,
                retention_hours: 72,
                write_buffer_kb: 4096,
                max_storage_gb: 20,
            },
        });
        let route = router
            .route(7, "20240101120000-20240101130000")
            .expect("local route");
        assert_eq!(route.as_str(), "/srv/replay/7/20240101/7_20240101120000.ts");

        let empty = TimeshiftRouter::new(TimeshiftConfig {
            enabled: true,
            default_mode: TimeshiftMode::RtspBridge {
                rtsp_url: "  ".to_string(),
            },
        });
        assert!(empty.route(7, "20240101120000-20240101130000").is_none());
        let set = TimeshiftRouter::new(TimeshiftConfig {
            enabled: true,
            default_mode: TimeshiftMode::RtspBridge {
                rtsp_url: "rtsp://replay/ch7".to_string(),
            },
        });
        assert_eq!(
            set.route(7, "20240101120000-20240101130000")
                .expect("rtsp route")
                .as_str(),
            "rtsp://replay/ch7"
        );
    }

    #[test]
    fn test_unix_to_china_time() {
        let ts = unix_to_china_time(1704067200); // 2024-01-01 00:00:00 UTC
        assert_eq!(ts, "20240101080000"); // +8 hours = 08:00:00 China time
    }
}
