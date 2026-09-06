//! Host-level system metrics sampled from `/proc` (Linux).
//!
//! Provides a background sampler that reads `/proc/stat` (CPU), `/proc/meminfo`
//! and `/proc/self/status` (memory) and `/proc/net/dev` (network RX/TX) once per
//! second, computes deltas, and stores the latest derived metrics. `/api/diag`
//! embeds these metrics so the `/status` page can render CPU / memory / link
//! utilisation without each polling client having to diff cumulative counters
//! (which would be distorted when several viewers poll at once).
//!
//! All reads are best-effort: on failure the sample is skipped and previous
//! values are kept; the sampler never panics.

use std::sync::Arc;
use tokio::sync::Mutex;

/// Derived host metrics (latest 1-second sample).
#[derive(Debug, Clone, Default)]
pub struct SystemMetrics {
    /// Number of logical CPUs (from `/proc/stat` cpuN lines).
    pub ncpu: u32,
    /// System-wide CPU utilisation, 0..=100 (%).
    pub cpu_pct: f64,
    /// Engine process CPU utilisation, per-core normalised (top style), %.
    pub proc_cpu_pct: f64,
    /// Physical memory total (kB).
    pub mem_total_kb: u64,
    /// Physical memory available (kB).
    pub mem_avail_kb: u64,
    /// Engine process resident set size (kB).
    pub proc_rss_kb: u64,
    /// Aggregate network receive rate (bytes/s, excluding loopback).
    pub net_rx_bps: u64,
    /// Aggregate network transmit rate (bytes/s, excluding loopback).
    pub net_tx_bps: u64,
    /// Cumulative network receive bytes since process start (excl. loopback).
    pub net_rx_total: u64,
    /// Cumulative network transmit bytes since process start (excl. loopback).
    pub net_tx_total: u64,
}

impl SystemMetrics {
    /// Convenience: system memory used percentage 0..=100.
    pub fn mem_used_pct(&self) -> f64 {
        if self.mem_total_kb == 0 {
            0.0
        } else {
            let used = self.mem_total_kb.saturating_sub(self.mem_avail_kb);
            used as f64 / self.mem_total_kb as f64 * 100.0
        }
    }
}

/// Raw snapshot taken from `/proc`.
#[derive(Debug, Clone, Default)]
struct Sample {
    cpu_total: u64,
    cpu_idle: u64,
    proc_jiffies: u64,
    mem_total_kb: u64,
    mem_avail_kb: u64,
    rss_kb: u64,
    rx_bytes: u64,
    tx_bytes: u64,
    ncpu: u32,
}

/// Read `/proc/stat` aggregate + per-core cpu lines. Returns
/// `(total_jiffies, idle_jiffies, ncpu)`.
fn read_cpu() -> Option<(u64, u64, u32)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let mut total = 0u64;
    let mut idle = 0u64;
    let mut ncpu = 0u32;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        // Aggregate line: "cpu  user nice sys idle iowait irq softirq steal ..."
        // (rest begins with spaces) vs per-core "cpu0 ..." (rest starts digit).
        let is_aggregate = rest.chars().next().map(|c| c.is_whitespace()).unwrap_or(false);
        if is_aggregate {
            let fields: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .map(|v| v.parse().unwrap_or(0))
                .collect();
            if fields.len() >= 4 {
                total = fields.iter().sum();
                idle = fields[3] + fields.get(4).copied().unwrap_or(0); // idle + iowait
            }
        } else {
            ncpu += 1;
        }
    }
    if total == 0 {
        None
    } else {
        Some((total, idle, ncpu.max(1)))
    }
}

/// Read this process's CPU jiffies from `/proc/self/stat` (utime + stime).
fn read_proc_jiffies() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The comm field (field 2) is wrapped in "(...)" and may contain spaces;
    // everything after the last ')' is space separated starting at field 3.
    let idx = text.rfind(')')?;
    let tail = text[idx + 1..].split_whitespace();
    let nums: Vec<u64> = tail.filter_map(|v| v.parse().ok()).collect();
    // Field 3 (state) is nums[0] → field N is nums[N-3].
    // Field 14 = utime → nums[11]; field 15 = stime → nums[12].
    Some(nums.get(11).copied().unwrap_or(0) + nums.get(12).copied().unwrap_or(0))
}

/// Read `key  <value> kB` style entries from `/proc/meminfo`.
fn read_meminfo() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
    }
    if total == 0 {
        None
    } else {
        Some((total, avail))
    }
}

/// Read process RSS (kB) from `/proc/self/status`.
fn read_rss_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    text.lines().find_map(|line| {
        line.strip_prefix("VmRSS:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse().ok())
    })
}

/// Read aggregate RX/TX bytes from `/proc/net/dev`, excluding loopback.
fn read_net() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let iface = line[..colon].trim();
        if iface == "lo" {
            continue;
        }
        let fields: Vec<u64> = line[colon + 1..]
            .split_whitespace()
            .map(|v| v.parse().unwrap_or(0))
            .collect();
        if fields.len() >= 16 {
            rx = rx.saturating_add(fields[0]); // receive bytes
            tx = tx.saturating_add(fields[8]); // transmit bytes
        }
    }
    Some((rx, tx))
}

fn read_sample() -> Option<Sample> {
    let (cpu_total, cpu_idle, ncpu) = read_cpu()?;
    let proc_jiffies = read_proc_jiffies().unwrap_or(0);
    let (mem_total_kb, mem_avail_kb) = read_meminfo().unwrap_or((0, 0));
    let rss_kb = read_rss_kb().unwrap_or(0);
    let (rx_bytes, tx_bytes) = read_net().unwrap_or((0, 0));
    Some(Sample {
        cpu_total,
        cpu_idle,
        proc_jiffies,
        mem_total_kb,
        mem_avail_kb,
        rss_kb,
        rx_bytes,
        tx_bytes,
        ncpu,
    })
}

/// Shared, always-latest metrics plus the background sampler task.
pub struct HostStats {
    inner: Arc<Mutex<SystemMetrics>>,
}

impl HostStats {
    /// Spawn the 1 s sampler task and return a shared handle. The task lives
    /// for the process lifetime (detached); the handle keeps only metrics.
    pub fn start() -> Arc<Self> {
        let inner = Arc::new(Mutex::new(SystemMetrics::default()));
        let sampler_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut prev: Option<Sample> = None;
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                let now = std::time::Instant::now();
                let Some(cur) = read_sample() else {
                    last = now;
                    continue;
                };
                {
                    let mut m = sampler_inner.lock().await;
                    m.ncpu = cur.ncpu;
                    m.mem_total_kb = cur.mem_total_kb;
                    m.mem_avail_kb = cur.mem_avail_kb;
                    m.proc_rss_kb = cur.rss_kb;
                    m.net_rx_total = cur.rx_bytes;
                    m.net_tx_total = cur.tx_bytes;
                    if let Some(p) = &prev {
                        let dt = now.duration_since(last).as_secs_f64().max(0.001);
                        let cpu_delta = cur.cpu_total.saturating_sub(p.cpu_total) as f64;
                        if cpu_delta > 0.0 {
                            let idle_delta = cur.cpu_idle.saturating_sub(p.cpu_idle) as f64;
                            m.cpu_pct = (100.0 * (1.0 - idle_delta / cpu_delta)).clamp(0.0, 100.0);
                            let per_core = cpu_delta / cur.ncpu.max(1) as f64;
                            m.proc_cpu_pct =
                                (cur.proc_jiffies.saturating_sub(p.proc_jiffies) as f64 / per_core * 100.0)
                                    .clamp(0.0, 100.0 * cur.ncpu.max(1) as f64);
                        }
                        m.net_rx_bps = (cur.rx_bytes.saturating_sub(p.rx_bytes) as f64 / dt) as u64;
                        m.net_tx_bps = (cur.tx_bytes.saturating_sub(p.tx_bytes) as f64 / dt) as u64;
                    }
                }
                prev = Some(cur);
                last = now;
            }
        });
        Arc::new(Self { inner })
    }

    /// Latest derived metrics.
    pub async fn metrics(&self) -> SystemMetrics {
        self.inner.lock().await.clone()
    }
}
