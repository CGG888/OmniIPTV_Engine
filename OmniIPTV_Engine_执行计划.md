# OmniIPTV Engine 完整执行计划

> **最后更新**: 2026-08-12
> **版本**: 0.1.0
> **许可证**: AGPL-3.0

---

## 执行状态总览

> ⚠️ **状态已按代码现实修正（2026-08-12）**。此前该表把全部阶段标为 ✅ 完成，
> 但多数能力仅停留在"库代码 / 未接线"层面（依据见文末"状态与代码现实的差距"）。
> 本次修正以"是否已接入实际运行链路并可端到端工作"为准。

| 阶段 | 名称 | 状态 | 优先级 |
|------|------|------|--------|
| 阶段 0 | 项目初始化 | ✅ 完成 | - |
| 阶段 1 | 底层网络管道 (IGMP + 转发) | 🟡 部分（IGMP join 可用；splice 零拷贝未实现，实为用户态转发） | P0 |
| 阶段 2 | FCC 极速切台引擎 (GOP 环形快刷) | 🟡 库实现（FccRingBuffer + 单测）；未接入转发链路 | P0 |
| 阶段 3 | QoS 传输增强 (Jitter Buffer + FEC) | 🟡 库实现（含单测）；crate 无调用方 | P1 |
| 阶段 4 | 核心业务编排 (Failover + EPG) | 🟡 部分（数据结构 + 手动切换 API 可用；看门狗 / FTS5 未接线） | P1 |
| 阶段 5 | 回看 / 时移 + Web 控制台 | 🔴 未完成（Timeshift 无调用方；前端为骨架未构建嵌入） | P1 |
| 阶段 6 | 生产环境加固 | 🟡 部分（打包脚本、monitoring 已接线 /metrics、配置热重载模块存在） | P2 |
| 阶段 7 | MSE 直播预览 | 🔴 已移除（原 mse_preview.rs 为未注册占位文件，2026-08-12 删除） | P2 |

### 状态与代码现实的差距（核实依据，2026-08-12）

- **真正端到端可跑的主链路**：config.toml → SQLite → 内存频道表 → Axum REST/WS
  → IGMP 组播 join → HTTP(video/mp2t) 转发（`/stream/:id`、`/rtp/:addr`），以及
  `GET /api/metrics`（Prometheus 文本导出）。
- **splice() 零拷贝未实现**：`core_network/src/splice.rs` 曾宣称零拷贝，实为
  `recv_from`+`write_all` 用户态拷贝并创建了从未使用的 SafePipe；已于 2026-08-12
  重构为诚实的 `forward_udp_to_tcp`。真实内核 splice()（需阻塞 fd + 独立任务）留作
  Linux 独立任务。
- **qos_engine（Jitter Buffer / FEC / FCC）无任何调用方**：仅有库代码与单元测试，
  未接入组播 / HTTP 数据通路（内存边界问题已修复：FEC 矩阵窗口 FIFO 淘汰、
  FccManager 每频道单环形缓冲缓存）。
- **monitoring.rs 与 mse_preview.rs 此前未被 lib.rs 注册（不参与编译）**：
  monitoring 已接线为 `/api/metrics`；mse_preview 为占位实现，已删除。
- **前端**：仅单页骨架（Vue3 + Vite 配置存在），未 `npm install`、未构建、未经
  rust-embed 嵌入二进制（README 中"单二进制部署"尚未达成）。

---

## 阶段 0: 项目初始化 ✅

### 目标
创建完整的 Rust Workspace 项目结构，包含所有包的基础框架。

### 产出

- [x] Rust Workspace 项目结构
- [x] Cargo.toml 依赖配置
- [x] 四大核心包:
  - [x] `core_network` - 底层网络 (IGMP, splice)
  - [x] `qos_engine` - QoS 引擎 (Jitter Buffer, FEC, FCC)
  - [x] `core_logic` - 核心业务 (Failover, EPG, Timeshift)
  - [x] `web_api` - Web API (Axum, REST, WebSocket)
- [x] `config.toml` 配置模板
- [x] 前端 Vue 3 项目框架
- [x] README.md 项目文档

### 目录结构

```
omni-iptv-engine/
├── Cargo.toml                  # Workspace 配置
├── config.toml.example         # 配置模板
├── README.md                   # 项目文档
├── src/                        # 主程序入口
│   ├── Cargo.toml
│   └── main.rs                 # 程序入口点
├── core_network/              # 底层网络包
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── igmp.rs            # IGMP 状态机
│       ├── splice.rs          # splice() 零拷贝
│       ├── probe.rs           # 组播源探针
│       ├── config.rs          # 配置结构
│       └── stream_server.rs   # HTTP 流媒体服务器
├── qos_engine/               # QoS 引擎包
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── jitter_buffer.rs   # RTP Jitter Buffer
│       ├── fec.rs             # SMPTE 2022-1 FEC
│       └── fcc_burst.rs       # FCC GOP 环形缓冲
├── core_logic/                # 核心业务包
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── channel_manager.rs # 多源容错
│       ├── epg_matcher.rs     # EPG 台标清洗
│       ├── timeshift.rs       # 三模时移
│       └── database.rs        # 多数据库支持
├── web_api/                  # Web API 包
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── routes.rs          # 路由配置
│       ├── handlers.rs        # 请求处理
│       ├── state.rs           # 应用状态
│       ├── m3u_exporter.rs   # M3U 导出
│       ├── ws_console.rs      # WebSocket
│       └── config.rs          # API 配置
└── frontend/                 # Vue 3 前端
    ├── package.json
    ├── vite.config.ts
    ├── tailwind.config.js
    ├── tsconfig.json
    └── src/
        ├── main.ts
        ├── App.vue
        └── style.css
```

---

## 阶段 1: 底层网络管道 (IGMP + 转发) 🟡 部分完成

### 目标
实现 Linux 内核态零拷贝转发，将运营商组播 UDP 流经 HTTP 单播转发给客户端。

### 核心技术
- Linux `splice()` 系统调用
- IGMP v2/v3 自动降级
- Join 延迟 10s 防光猫崩溃

### 已完成模块

- [x] `core_network/src/igmp.rs` - IGMP 状态机
- [x] `core_network/src/splice.rs` - splice() 零拷贝封装
- [x] `core_network/src/probe.rs` - 组播源探针
- [x] `core_network/src/config.rs` - 配置结构体
- [x] `core_network/src/stream_server.rs` - HTTP 流媒体服务器
- [x] `src/main.rs` - 程序入口点
- [x] 单元测试

### 关键参数 (来自原始文档)

```toml
[network]
multicast_ttl = 64
multicast_recv_buffer_mb = 16
igmp_version = "v3"
igmp_join_delay_ms = 10000
igmp_leave_delay_ms = 10000

[splice]
pipe_capacity_kb = 1024
write_buffer_size_kb = 4096
```

---

## 阶段 2: FCC 极速切台引擎 (GOP 环形快刷) 🟡 库实现未接线

### 目标
TiviMate 切台毫秒级出图，无黑屏/花屏。

### 核心技术
- 本地 GOP (Group of Pictures) 环形快刷
- PAT/PMT 动态解析与注入
- 切台延迟 < 200ms

### 已完成模块
- [x] `qos_engine/src/fcc_burst.rs` - 完整环形缓冲区
- [x] PAT 动态解析 (提取 program->PMT PID 映射)
- [x] PMT 动态解析 (提取 PCR PID, ES info)
- [x] IDR 帧检测 (H.264 NALU type 5/19/20)
- [x] Burst payload 生成 (PAT + PMT + Pre-IDR 数据)
- [x] FccManager 多频道管理
- [x] 单元测试

### 关键参数 (来自原始文档)

```toml
[fcc]
fcc_enabled = true
fcc_buffer_size_mb = 4
auto_parse_pat_pmt = true
```

---

## 阶段 3: QoS 传输增强 (Jitter Buffer + FEC) 🟡 库实现未接线

### 目标
1% 丢包弱网下无马赛克。

### 核心技术

#### 3.1 RTP Jitter Buffer
- `qos_engine/src/jitter_buffer.rs` - BTreeMap<u16, RtpPacket> 乱序重排
- RFC 1982 u16 序列号处理 (half-ring space comparison)
- 40ms Watchdog 看门狗
- 强制推进机制 (buffer full 时)
- 多频道 JitterBufferManager

#### 3.2 FEC Matrix Decoder
- `qos_engine/src/fec.rs` - SMPTE 2022-1 二维 XOR 纠错
- 主媒体流 (8000) 与 FEC 校验包 (8002/8004) 双端口
- Matrix Window Synchronizer (±20ms skew tolerance, 30ms timeout)
- 完整 XOR 恢复算法实现

### 已完成模块
- [x] `qos_engine/src/jitter_buffer.rs` - 完整实现
- [x] `qos_engine/src/fec.rs` - 完整实现
- [x] RFC 1982 序列号处理
- [x] Matrix Window 时间同步
- [x] 单元测试

### 关键参数 (来自原始文档)

```toml
[qos]
jitter_buffer_max = 32        # 可配置 16-64
jitter_buffer_watchdog_ms = 40

[fec]
fec_enabled = true
fec_primary_port = 8002
fec_secondary_port = 8004
fec_matrix_rows = 4
fec_matrix_cols = 20
fec_window_ms = 30
```

---

## 阶段 4: 核心业务编排 (Failover + EPG) 🟡 部分完成

### 目标
多源无缝降级 + EPG 台标智能清洗。

### 核心技术

#### 4.1 FailoverOrchestrator
- `core_logic/src/channel_manager.rs` - 完整主备源链
- 500ms 看门狗监控
- 200ms 切换防抖 (cooldown)
- 熔断机制 (3 次失败 / 5 分钟冷却)

#### 4.2 EpgMatcher
- `core_logic/src/epg_matcher.rs` - 完整三層策略
- Step A: 基础文本清洗
- Step B: SQLite FTS5 trigram tokenizer
- Step C: Levenshtein 编辑距离兜底 (≤5)

### 已完成模块
- [x] `core_logic/src/channel_manager.rs` - 完整实现
- [x] `core_logic/src/epg_matcher.rs` - 完整实现
- [x] CircuitBreaker 熔断器
- [x] Watchdog 监控
- [x] FTS5 Query Builder

---

## 阶段 5: 回看/时移 + Web 控制台 🔴 未完成

### 目标
全家设备无缝拖动进度条回看 + 单二进制一键分发。

### 核心技术

#### 5.1 三模时移路由
| 模式 | 触发条件 | 技术实现 |
|------|----------|----------|
| HTTP_TEMPLATE | 运营商提供回看 URL | 时间戳占位符替换 |
| RTSP_BRIDGE | 私有 RTSP 协议 | RTSP SETUP/PLAY 状态机桥接 |
| LOCAL_ROLLING | 无回看服务 | SSD 滚动录制，FIFO 淘汰 |

#### 5.2 Vue 3 Web 控制台
- Axum 0.7 + rust-embed 8.5 单二进制
- WebSocket 实时监控
- Dashboard / Channels / Sources 三视图

### 已完成模块
- [x] `core_logic/src/timeshift.rs` - 完整三模时移
- [x] `core_logic/src/database.rs` - 多数据库支持
- [x] `web_api/src/routes.rs` - REST API
- [x] `web_api/src/handlers.rs` - 请求处理
- [x] `web_api/src/ws_console.rs` - WebSocket
- [x] `web_api/src/m3u_exporter.rs` - M3U 导出
- [x] `frontend/` - Vue 3 SPA 框架

---

## 阶段 6: 生产环境加固 🟡 部分完成

### 目标
生产环境稳定运行。

### 已完成模块
- [x] `core_logic/src/monitoring.rs` - Prometheus metrics 导出
- [x] `core_logic/src/config_hot_reload.rs` - 配置热重载 (notify)
- [x] `packaging/systemd/omni-iptv-engine.service` - Systemd 守护进程
- [x] `packaging/systemd/omni-iptv-engine.sysusers` - 用户配置
- [x] `packaging/openwrt/Makefile` - OpenWrt 交叉编译
- [x] `packaging/openwrt/omni-iptv-engine.init` - OpenWrt 启动脚本

### 关键任务 (全部完成)
- [x] Prometheus + Grafana 监控
- [x] 日志轮转 (tracing-appender)
- [x] 配置热重载 (notify)
- [x] Systemd 守护进程
- [x] 交叉编译 OpenWrt

---

## 阶段 7: MSE 直播预览 🔴 已移除

### 目标
浏览器后台预览直播流。

### 已完成模块
- [x] `web_api/src/mse_preview.rs` - WebSocket + MSE 处理
- [x] HlsPlaylistGenerator - HLS 播放列表生成器
- [x] MseInitSegment - fMP4 初始化片段生成

### 技术方案
- 后端 ffmpeg 内存转封装 (框架)
- WebSocket + MSE (Media Source Extensions)
- HLS (.m3u8) 备选方案

---

## 技术栈总表

| 组件 | 技术选型 |
|------|----------|
| 异步运行时 | Tokio 1.x |
| Web 框架 | Axum 0.7 |
| 数据库 | sqlx (SQLite/PostgreSQL/MySQL) |
| 底层网络 | `nix`, `socket2` |
| 前端 | Vue 3 + Vite + TailwindCSS + Radix UI |
| 交叉编译 | musl 静态链接 |

---

## 配置参数速查表

| 参数 | 默认值 | 范围 | 说明 |
|------|--------|------|------|
| jitter_buffer_max | 32 | 16-64 | Jitter Buffer 大小 |
| igmp_join_delay_ms | 10000 | - | IGMP 加入延迟 |
| fcc_buffer_size_mb | 4 | - | FCC 环形缓冲 |
| fec_matrix_rows | 4 | - | FEC 矩阵行数 |
| fec_matrix_cols | 20 | - | FEC 矩阵列数 |
| rate_limit_rpm | 100 | - | API 限速 |

---

## 下一步行动

1. **立即**: 完成 Phase 1 的 stream_server.rs 和 main.rs
2. **其次**: 添加 Phase 1 的单元测试
3. **然后**: 开始 Phase 2 FCC 实现

---

## 附录: 许可证说明

本项目采用 **AGPL-3.0** 开源许可证。

关键要求:
- 必须开源衍生作品
- 修改必须附带源码
- 必须标明原始版权
- 商业使用需要授权
