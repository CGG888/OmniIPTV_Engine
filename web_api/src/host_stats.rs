//! Host-level system metrics sampled from `/proc` (Linux).
//!
//! Provides a background sampler that reads `/proc/stat` (CPU), `/proc/meminfo`
//! and `/proc/self/status` (memory) and `/proc/net/dev` (network RX/TX) once per
//! second, computes deltas, and stores the latest derived metrics. `/api/diag`
//! embeds these metrics so the `/status` page can render CPU / memory / link
//! utilisation without each polling client having to diff cumulative counters
//! (which would be distorted when several viewers poll at once).
//!
//! Network scope (2026-09-18): the network numbers are **not** the whole host.
//! They cover exactly the interfaces the operator configured as IPTV-related —
//! `[network] multicast_interface` / `unicast_interface` / `fcc_interface` — so
//! "下行 RX / 上行 TX 的线路总量" answers "is the IPTV line saturated?" instead
//! of adding WAN/WiFi/Docker/other-process traffic to it. The playback-scoped
//! numbers the cards lead with come from `web_api::playback_traffic` instead.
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
    /// Receive rate **of the configured IPTV interfaces** (bytes/s).
    pub net_rx_bps: u64,
    /// Transmit rate of those interfaces (bytes/s).
    pub net_tx_bps: u64,
    /// Cumulative bytes those interfaces received. This is the kernel's own
    /// counter, i.e. **since boot** (not since the engine started) — see
    /// [`SystemMetrics::net_scoped`].
    pub net_rx_total: u64,
    /// Cumulative bytes those interfaces transmitted (since boot).
    pub net_tx_total: u64,
    /// `true` when at least one IPTV interface is configured, i.e. the four
    /// `net_*` values above are meaningful. `false` means "cannot attribute" and
    /// the panel shows why instead of a number that would be the whole host.
    pub net_scoped: bool,
    /// Effective interface set the `net_*` numbers cover (deduped, in config
    /// order). Shown on the panel so the number is never anonymous.
    pub net_ifaces: Vec<String>,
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
        let is_aggregate = rest
            .chars()
            .next()
            .map(|c| c.is_whitespace())
            .unwrap_or(false);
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
            total = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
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

/// Read RX/TX bytes from `/proc/net/dev` for **exactly** the given interfaces.
///
/// Why a scope and not "everything except lo": `/proc/net/dev` is per-interface
/// and carries no address/port information, so summing every interface reports
/// the whole host (WAN, SSH, EPG fetches, other processes) and — in a bridged or
/// VLANed topology — counts the same packet once per interface it crosses. The
/// engine only ever means "the IPTV line", which is what the operator names in
/// `[network]`.
///
/// An interface that is not in `/proc/net/dev` (renamed, down, or not on this
/// host) contributes 0 rather than failing the whole sample: one stale name must
/// not blank the panel.
fn read_net(ifaces: &[String]) -> Option<(u64, u64)> {
    if ifaces.is_empty() {
        return Some((0, 0));
    }
    let text = std::fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let iface = line[..colon].trim();
        if !ifaces.iter().any(|n| n == iface) {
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

/// The bridge a named interface is enslaved to, if any (`/sys/class/net/<n>/master`).
///
/// Used only to keep a configured bridge + one of its own ports from counting the
/// same packets twice (see [`effective_ifaces`]).
fn enslaving_bridge(name: &str) -> Option<String> {
    let master = std::path::Path::new("/sys/class/net")
        .join(name)
        .join("master");
    let target = std::fs::read_link(master).ok()?;
    target.file_name()?.to_str().map(|s| s.to_string())
}

/// Resolve the configured IPTV interface names into the set the line total covers.
///
/// Rules, in order:
/// 1. blank entries are dropped (an unset key is `None`/`""`, not an interface);
/// 2. duplicates collapse (the common single-IPTV case sets the same NIC for
///    multicast / unicast / FCC — it must be counted once);
/// 3. a listed **bridge** whose own port is also listed is dropped: the port is
///    the narrower, correct scope for "the IPTV line", and summing both would
///    report the same packets twice (the bridge's counters include its port's).
///
/// Returns the effective list plus the names that were dropped for reason 3, so
/// the caller can log why a configured name is not in the total.
fn effective_ifaces(configured: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept: Vec<String> = Vec::new();
    for name in configured {
        let name = name.trim();
        if name.is_empty() || kept.iter().any(|k| k == name) {
            continue;
        }
        kept.push(name.to_string());
    }
    // Drop a bridge only when one of *its own* ports is in the set: then every
    // packet it reports for that port is already counted, and anything it adds
    // from other ports is not IPTV traffic.
    let mut dropped = Vec::new();
    let mut out = Vec::new();
    for name in &kept {
        let has_listed_port = kept.iter().any(|other| {
            other != name && enslaving_bridge(other).as_deref() == Some(name.as_str())
        });
        if has_listed_port {
            dropped.push(name.clone());
        } else {
            out.push(name.clone());
        }
    }
    (out, dropped)
}

fn read_sample(ifaces: &[String]) -> Option<Sample> {
    let (cpu_total, cpu_idle, ncpu) = read_cpu()?;
    let proc_jiffies = read_proc_jiffies().unwrap_or(0);
    let (mem_total_kb, mem_avail_kb) = read_meminfo().unwrap_or((0, 0));
    let rss_kb = read_rss_kb().unwrap_or(0);
    let (rx_bytes, tx_bytes) = read_net(ifaces).unwrap_or((0, 0));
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
    ///
    /// `configured_ifaces` are the raw interface names from `[network]`
    /// (`multicast_interface` / `unicast_interface` / `fcc_interface`); they are
    /// resolved once here (see [`effective_ifaces`]) because `[network]` needs a
    /// restart to change. When none is set the network numbers stay 0 and
    /// `net_scoped` is false, so the panel says "未配置 IPTV 网卡" instead of
    /// silently reporting the whole host again.
    pub fn start(configured_ifaces: Vec<String>) -> Arc<Self> {
        let (ifaces, dropped) = effective_ifaces(&configured_ifaces);
        if ifaces.is_empty() {
            tracing::warn!(
                "host stats: no [network] IPTV interface configured (multicast_interface / \
                 unicast_interface / fcc_interface) — /status will not show an IPTV line total \
                 (playback RX/TX still works: they come from the channel/session registries)"
            );
        } else {
            tracing::info!(
                "host stats: IPTV line total covers interfaces [{}]{}",
                ifaces.join(", "),
                if dropped.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (dropped {} as a bridge whose own port is also configured — its \
                         counters would double count that port)",
                        dropped.join(", ")
                    )
                }
            );
        }
        let scoped = !ifaces.is_empty();
        let inner = Arc::new(Mutex::new(SystemMetrics {
            net_scoped: scoped,
            net_ifaces: ifaces.clone(),
            ..SystemMetrics::default()
        }));
        let sampler_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut prev: Option<Sample> = None;
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                let now = std::time::Instant::now();
                let Some(cur) = read_sample(&ifaces) else {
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
                                (cur.proc_jiffies.saturating_sub(p.proc_jiffies) as f64 / per_core
                                    * 100.0)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Blank entries (an unset `[network]` key) must not become an interface, and
    /// the common "one NIC for everything" setup must count it once — otherwise
    /// the line total reports 2–3× the real traffic.
    #[test]
    fn effective_ifaces_drops_blanks_and_duplicates() {
        let (kept, dropped) = effective_ifaces(&[
            "eth2".to_string(),
            String::new(),
            "  ".to_string(),
            "eth2".to_string(),
            "eth3".to_string(),
        ]);
        assert_eq!(kept, vec!["eth2".to_string(), "eth3".to_string()]);
        assert!(dropped.is_empty());
    }

    #[test]
    fn effective_ifaces_of_nothing_is_empty() {
        let (kept, dropped) = effective_ifaces(&[]);
        assert!(kept.is_empty());
        assert!(dropped.is_empty());
        // An empty scope reads 0 bytes rather than falling back to the whole host.
        assert_eq!(read_net(&[]), Some((0, 0)));
    }
}
