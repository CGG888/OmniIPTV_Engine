# OmniIPTV Engine

**下一代商业级 IPTV 智能网关系统**

[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange.svg)](https://www.rust-lang.org/)

## 概述

OmniIPTV Engine 是一款面向家庭/小型商业场景的 IPTV 智能网关系统，采用 Rust 语言开发，实现：

- **零拷贝转发**: Linux `splice()` 内核态零拷贝，将运营商组播流转发至局域网
- **极速切台 (FCC)**: 本地 GOP 环形快刷，切台延迟 < 200ms
- **QoS 保障**: RTP Jitter Buffer + SMPTE 2022-1 FEC 纠错
- **多源容错**: 主备源自动切换，熔断器保护
- **时移回看**: HTTP 模板/RTSP 桥接/本地 SSD 滚动录制三模自适应
- **Web 管理**: Vue 3 + Axum 单二进制部署

## 架构

```
┌─────────────────────────────────────────────────────────────┐
│                    OmniIPTV Engine                          │
├─────────────────────────────────────────────────────────────┤
│  frontend (Vue 3 SPA)                                       │
├─────────────────────────────────────────────────────────────┤
│  web_api (Axum 0.7)                                        │
│    ├── REST API: /api/channels, /api/status                │
│    ├── WebSocket: /api/ws (real-time dashboard)            │
│    └── M3U8 exporter                                        │
├─────────────────────────────────────────────────────────────┤
│  core_logic                                                 │
│    ├── FailoverOrchestrator (主备源切换 + 熔断)             │
│    ├── EpgMatcher (台标清洗 + Levenshtein)                  │
│    └── TimeshiftRouter (三模时移)                           │
├─────────────────────────────────────────────────────────────┤
│  qos_engine                                                 │
│    ├── JitterBuffer (RFC 1982 u16 序列号处理)               │
│    ├── FecMatrixDecoder (SMPTE 2022-1 XOR)                 │
│    └── FccRingBuffer (GOP 环形快刷)                         │
├─────────────────────────────────────────────────────────────┤
│  core_network                                               │
│    ├── IGMP v2/v3 (自动降级)                               │
│    ├── splice() 零拷贝                                      │
│    └── Multicast socket management                          │
└─────────────────────────────────────────────────────────────┘
```

## 技术栈

| 组件 | 技术 |
|------|------|
| 异步运行时 | Tokio 1.x |
| Web 框架 | Axum 0.7 |
| 数据库 | sqlx (SQLite/PostgreSQL/MySQL) |
| 底层网络 | `nix`, `socket2` |
| 前端 | Vue 3 + Vite + TailwindCSS + Radix UI |
| 交叉编译 | musl 静态链接 (OpenWrt) |

## 快速开始

### 依赖

- Rust 1.75+
- Linux (splice() 系统调用)
- pkg-config, openssl-dev (Ubuntu: `apt install pkg-config libssl-dev`)

### 构建

```bash
# Debug 构建
cargo build --workspace

# Release 构建 (推荐生产环境)
cargo build --release --workspace

# 交叉编译 OpenWrt MIPS/ARM
cargo build --release --workspace --target x86_64-unknown-linux-musl
```

### 配置

```bash
# 复制配置模板
cp config.toml.example config.toml

# 编辑配置
vim config.toml
```

### 运行

```bash
# 开发模式
cargo run -p omni-iptv-engine

# 或指定配置
RUST_LOG=info ./target/release/omni-iptv-engine --config config.toml
```

### Docker 运行

```bash
docker build -t omniiptv-engine .
docker run -d \
  --network host \
  -v /mnt/nvme_ssd:/mnt/nvme_ssd \
  -v ./config.toml:/etc/omniiptv/config.toml \
  omniiptv-engine
```

## 项目结构

```
omni-iptv-engine/
├── Cargo.toml              # Workspace 配置
├── config.toml.example     # 配置模板
├── core_network/           # 底层网络 (IGMP, splice)
├── qos_engine/             # QoS 引擎 (Jitter Buffer, FEC, FCC)
├── core_logic/             # 核心业务 (Failover, EPG, Timeshift)
├── web_api/                # Web API (Axum, REST, WebSocket)
└── frontend/               # Vue 3 管理控制台
```

## 配置说明

### 网络配置

```toml
[network]
multicast_ttl = 64
multicast_recv_buffer_mb = 16
igmp_version = "v3"
```

### QoS 配置

```toml
[qos]
jitter_buffer_max = 32      # 可配置 16-64
jitter_buffer_watchdog_ms = 40
```

### FCC 配置

```toml
[fcc]
fcc_enabled = true
fcc_buffer_size_mb = 4     # 每频道 4MB GOP 缓存
```

## API 端点

| 方法 | 路径 | 描述 |
|------|------|------|
| GET | `/api/health` | 健康检查 |
| GET | `/api/status` | 服务器状态 |
| GET | `/api/channels` | 频道列表 |
| GET | `/api/channels/:id` | 频道详情 |
| GET | `/api/channels/:id/stream` | 获取播放 URL |
| POST | `/api/channels/:id/switch` | 切换源 |
| GET | `/api/epg/match?name=xxx` | EPG 台标匹配 |
| WS | `/api/ws` | WebSocket 实时监控 |

## 许可证

本项目基于 [AGPL-3.0](./LICENSE) 开源。

## 致谢

- RFC 1982 - Serial Number Arithmetic
- SMPTE 2022-1 - Forward Error Correction for RTP
- Linux splice() 系统调用文档
