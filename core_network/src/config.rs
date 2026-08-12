//! Configuration for core_network module
//!
//! Parameters strictly follow the original documentation.

use serde::Deserialize;
use std::net::Ipv4Addr;

/// Configuration for core_network module
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// HTTP 代理监听地址
    pub bind_addr: String,

    /// 连接光猫的物理网卡名称
    pub iptv_interface: String,

    /// IGMP 版本: 自动降级机制，优先 v3，失败退回 v2
    pub igmp_version: u8,

    /// 没人看后，延迟 10 秒发送 Leave (防频繁切台瘫痪光猫)
    pub igmp_leave_delay_s: u64,

    /// 开启 Linux splice 转发
    pub zero_copy_enabled: bool,

    /// UDP 接收缓冲区大小 (字节)
    pub recv_buffer_size: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8080".to_string(),
            iptv_interface: "eth1".to_string(),
            igmp_version: 3,
            igmp_leave_delay_s: 10,
            zero_copy_enabled: true,
            recv_buffer_size: 16 * 1024 * 1024, // 16MB
        }
    }
}

/// Configuration for creating a multicast socket
#[derive(Debug, Clone)]
pub struct MulticastConfig {
    /// Multicast IP address (e.g., 239.1.1.1)
    pub multicast_ip: Ipv4Addr,

    /// UDP port for the multicast stream
    pub port: u16,

    /// Local interface IP to bind to (used when interface_name is None)
    pub interface_ip: Ipv4Addr,

    /// Local interface name to bind multicast to (e.g. "eth2")
    pub interface_name: Option<String>,

    /// Receive buffer size in bytes
    pub recv_buffer_size: u32,

    /// Multicast TTL
    pub multicast_ttl: u32,
}

impl Default for MulticastConfig {
    fn default() -> Self {
        Self {
            multicast_ip: Ipv4Addr::new(239, 1, 1, 1),
            port: 8000,
            interface_ip: Ipv4Addr::new(0, 0, 0, 0),
            interface_name: None,
            recv_buffer_size: 16 * 1024 * 1024, // 16MB
            multicast_ttl: 64,
        }
    }
}
