//! Monitoring module with Prometheus metrics
//!
//! Exposes metrics for Prometheus scraping:
//! - Stream statistics (bitrate, connections)
//! - FEC statistics (recovered packets, failures)
//! - System metrics (memory, CPU)

use omni_compat::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Counter metric
#[derive(Debug, Clone)]
pub struct Counter {
    value: Arc<AtomicU64>,
    name: String,
    help: String,
}

impl Counter {
    pub fn new(name: &str, help: &str) -> Self {
        Self {
            value: Arc::new(AtomicU64::new(0)),
            name: name.to_string(),
            help: help.to_string(),
        }
    }

    pub fn inc(&self) {
        self.value.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add(&self, v: u64) {
        self.value.fetch_add(v, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn help(&self) -> &str {
        &self.help
    }
}

/// Gauge metric
#[derive(Debug, Clone)]
pub struct Gauge {
    value: Arc<AtomicU64>,
    name: String,
    help: String,
}

impl Gauge {
    pub fn new(name: &str, help: &str) -> Self {
        Self {
            value: Arc::new(AtomicU64::new(0)),
            name: name.to_string(),
            help: help.to_string(),
        }
    }

    pub fn set(&self, v: u64) {
        self.value.store(v, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn help(&self) -> &str {
        &self.help
    }
}

/// Histogram metric (simplified - actual implementation would need bucketing)
#[derive(Debug, Clone)]
pub struct Histogram {
    count: Arc<AtomicU64>,
    sum: Arc<AtomicU64>,
    name: String,
    help: String,
}

impl Histogram {
    pub fn new(name: &str, help: &str) -> Self {
        Self {
            count: Arc::new(AtomicU64::new(0)),
            sum: Arc::new(AtomicU64::new(0)),
            name: name.to_string(),
            help: help.to_string(),
        }
    }

    pub fn observe(&self, value: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(value, Ordering::Relaxed);
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn help(&self) -> &str {
        &self.help
    }
}

/// Metrics registry - holds all Prometheus metrics
pub struct MetricsRegistry {
    // Stream metrics
    pub active_connections: Gauge,
    pub stream_bytes_total: Counter,
    pub stream_packets_total: Counter,
    pub stream_errors_total: Counter,

    // Channel metrics
    pub active_channels: Gauge,
    pub channel_switches_total: Counter,

    // FEC metrics
    pub fec_packets_total: Counter,
    pub fec_packets_recovered: Counter,
    pub fec_decode_failures: Counter,

    // Jitter buffer metrics
    pub jitter_buffer_packets_total: Counter,
    pub jitter_buffer_dropped_total: Counter,
    pub jitter_buffer_watchdog_triggers: Counter,

    // FCC metrics
    pub fcc_burst_requests_total: Counter,
    pub fcc_burst_payload_bytes_total: Counter,

    // System metrics
    pub memory_usage_bytes: Gauge,
    pub uptime_seconds: Gauge,
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            // Stream metrics
            active_connections: Gauge::new(
                "omniiptv_active_connections",
                "Number of active stream connections",
            ),
            stream_bytes_total: Counter::new(
                "omniiptv_stream_bytes_total",
                "Total bytes streamed",
            ),
            stream_packets_total: Counter::new(
                "omniiptv_stream_packets_total",
                "Total packets streamed",
            ),
            stream_errors_total: Counter::new(
                "omniiptv_stream_errors_total",
                "Total stream errors",
            ),

            // Channel metrics
            active_channels: Gauge::new(
                "omniiptv_active_channels",
                "Number of active channels",
            ),
            channel_switches_total: Counter::new(
                "omniiptv_channel_switches_total",
                "Total channel switches",
            ),

            // FEC metrics
            fec_packets_total: Counter::new(
                "omniiptv_fec_packets_total",
                "Total FEC packets received",
            ),
            fec_packets_recovered: Counter::new(
                "omniiptv_fec_packets_recovered",
                "Total packets recovered via FEC",
            ),
            fec_decode_failures: Counter::new(
                "omniiptv_fec_decode_failures",
                "Total FEC decode failures",
            ),

            // Jitter buffer metrics
            jitter_buffer_packets_total: Counter::new(
                "omniiptv_jitter_buffer_packets_total",
                "Total jitter buffer packets",
            ),
            jitter_buffer_dropped_total: Counter::new(
                "omniiptv_jitter_buffer_dropped_total",
                "Total dropped jitter buffer packets",
            ),
            jitter_buffer_watchdog_triggers: Counter::new(
                "omniiptv_jitter_buffer_watchdog_triggers",
                "Total watchdog triggers",
            ),

            // FCC metrics
            fcc_burst_requests_total: Counter::new(
                "omniiptv_fcc_burst_requests_total",
                "Total FCC burst requests",
            ),
            fcc_burst_payload_bytes_total: Counter::new(
                "omniiptv_fcc_burst_payload_bytes_total",
                "Total FCC burst payload bytes",
            ),

            // System metrics
            memory_usage_bytes: Gauge::new(
                "omniiptv_memory_usage_bytes",
                "Memory usage in bytes",
            ),
            uptime_seconds: Gauge::new(
                "omniiptv_uptime_seconds",
                "Server uptime in seconds",
            ),
        }
    }

    /// Export all metrics in Prometheus text format
    pub fn export(&self) -> String {
        let mut output = String::new();

        // Active connections
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} gauge\n{} {}\n",
            self.active_connections.name(),
            self.active_connections.help(),
            self.active_connections.name(),
            self.active_connections.name(),
            self.active_connections.get()
        ));

        // Stream bytes
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.stream_bytes_total.name(),
            self.stream_bytes_total.help(),
            self.stream_bytes_total.name(),
            self.stream_bytes_total.name(),
            self.stream_bytes_total.get()
        ));

        // Stream packets
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.stream_packets_total.name(),
            self.stream_packets_total.help(),
            self.stream_packets_total.name(),
            self.stream_packets_total.name(),
            self.stream_packets_total.get()
        ));

        // Stream errors
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.stream_errors_total.name(),
            self.stream_errors_total.help(),
            self.stream_errors_total.name(),
            self.stream_errors_total.name(),
            self.stream_errors_total.get()
        ));

        // Active channels
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} gauge\n{} {}\n",
            self.active_channels.name(),
            self.active_channels.help(),
            self.active_channels.name(),
            self.active_channels.name(),
            self.active_channels.get()
        ));

        // Channel switches
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.channel_switches_total.name(),
            self.channel_switches_total.help(),
            self.channel_switches_total.name(),
            self.channel_switches_total.name(),
            self.channel_switches_total.get()
        ));

        // FEC packets
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.fec_packets_total.name(),
            self.fec_packets_total.help(),
            self.fec_packets_total.name(),
            self.fec_packets_total.name(),
            self.fec_packets_total.get()
        ));

        // FEC recovered
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.fec_packets_recovered.name(),
            self.fec_packets_recovered.help(),
            self.fec_packets_recovered.name(),
            self.fec_packets_recovered.name(),
            self.fec_packets_recovered.get()
        ));

        // FEC failures
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.fec_decode_failures.name(),
            self.fec_decode_failures.help(),
            self.fec_decode_failures.name(),
            self.fec_decode_failures.name(),
            self.fec_decode_failures.get()
        ));

        // Jitter buffer packets
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.jitter_buffer_packets_total.name(),
            self.jitter_buffer_packets_total.help(),
            self.jitter_buffer_packets_total.name(),
            self.jitter_buffer_packets_total.name(),
            self.jitter_buffer_packets_total.get()
        ));

        // Jitter buffer dropped
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.jitter_buffer_dropped_total.name(),
            self.jitter_buffer_dropped_total.help(),
            self.jitter_buffer_dropped_total.name(),
            self.jitter_buffer_dropped_total.name(),
            self.jitter_buffer_dropped_total.get()
        ));

        // Jitter buffer watchdog
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.jitter_buffer_watchdog_triggers.name(),
            self.jitter_buffer_watchdog_triggers.help(),
            self.jitter_buffer_watchdog_triggers.name(),
            self.jitter_buffer_watchdog_triggers.name(),
            self.jitter_buffer_watchdog_triggers.get()
        ));

        // FCC burst requests
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.fcc_burst_requests_total.name(),
            self.fcc_burst_requests_total.help(),
            self.fcc_burst_requests_total.name(),
            self.fcc_burst_requests_total.name(),
            self.fcc_burst_requests_total.get()
        ));

        // FCC burst bytes
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} counter\n{} {}\n",
            self.fcc_burst_payload_bytes_total.name(),
            self.fcc_burst_payload_bytes_total.help(),
            self.fcc_burst_payload_bytes_total.name(),
            self.fcc_burst_payload_bytes_total.name(),
            self.fcc_burst_payload_bytes_total.get()
        ));

        // Memory usage
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} gauge\n{} {}\n",
            self.memory_usage_bytes.name(),
            self.memory_usage_bytes.help(),
            self.memory_usage_bytes.name(),
            self.memory_usage_bytes.name(),
            self.memory_usage_bytes.get()
        ));

        // Uptime
        output.push_str(&format!(
            "# HELP {} {}\n# TYPE {} gauge\n{} {}\n",
            self.uptime_seconds.name(),
            self.uptime_seconds.help(),
            self.uptime_seconds.name(),
            self.uptime_seconds.name(),
            self.uptime_seconds.get()
        ));

        output
    }
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Global metrics instance
lazy_static::lazy_static! {
    pub static ref METRICS: MetricsRegistry = MetricsRegistry::new();
}
