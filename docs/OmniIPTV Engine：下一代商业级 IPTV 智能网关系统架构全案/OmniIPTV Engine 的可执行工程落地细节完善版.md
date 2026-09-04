# OmniIPTV Engine 的可执行工程落地细节完善版

为了将这份"架构白皮书"落地为**可直接分配给研发团队执行的"工程蓝图（Engineering Blueprint）"**，我们需要从概念设计下沉到**代码目录结构、依赖选型、核心配置文件、API 契约以及工程边界条件（Edge Cases）**。

以下是 OmniIPTV Engine 的可执行工程落地细节完善版：


---

### 一、 核心技术栈与代码目录结构 (Rust Workspace)

采用 Rust Workspace 多包管理架构，彻底隔离网络层、媒体层和控制面。

#### 1. 核心 Crate 选型

* **异步运行库**: `tokio` (1.x, multi-thread feature)
* **Web 框架 / API**: `axum` (极致性能，与 tokio 完美契合)
* **数据库**: `sqlx` (纯异步 SQLite 驱动，开启 `sqlite` feature)
* **底层网络/内核**: `nix` (封装 Linux `splice` 零拷贝调用), `socket2` (精细化控制 IGMP Join/Leave 及 RAW Socket)
* **媒体流解析**: 针对 TS 流轻量级解析，避免引入繁重的 FFmpeg，建议手写或使用轻量级 `mpeg2ts-reader`。
* **前端 UI**: `Vue 3` + `Vite` + `TailwindCSS` + `Radix UI`。

#### 2. 工程目录树 (Directory Structure)

```text
omni-iptv-engine/
├── Cargo.toml                  # Workspace 配置
├── core_network/               # 子包: 底层网络与零拷贝 (基于 socket2 & nix)
│   ├── src/
│   │   ├── igmp.rs             # IGMP v2/v3 状态机 (Join/Leave 延迟释放逻辑)
│   │   ├── splice.rs           # Linux 内核态 Zero-Copy 管道封装
│   │   └── probe.rs            # 组播/单播极速探针 (Raw Socket UDP 扫描)
├── qos_engine/                 # 子包: 传输层与画质增强
│   ├── src/
│   │   ├── fec.rs              # SMPTE 2022-1 双向 XOR 矩阵解码器
│   │   ├── rtp_reorder.rs      # RTP 抖动缓冲区 (Jitter Buffer 乱序重排)
│   │   └── fcc_burst.rs        # TS/NALU 解析与本地 GOP 环形快刷
├── core_logic/                 # 子包: 核心业务与控制中枢
│   ├── src/
│   │   ├── timeshift.rs        # 回看模板渲染、RTSP桥接与本地 SSD 环形录制
│   │   ├── channel_manager.rs  # 多源 Failover (主备源降级切流引擎)
│   │   └── epg_matcher.rs      # FTS5 + Levenshtein 台标与 EPG 自动绑定
├── web_api/                    # 子包: RESTful/WebSocket 接口及启动入口
│   ├── src/
│   │   ├── main.rs             # 入口点，加载配置，拉起各个 tokio 守护任务
│   │   ├── routes.rs           # Axum 路由树
│   │   ├── m3u_exporter.rs     # 动态生成标准 M3U 与 XMLTV
│   │   └── ws_console.rs       # Web 终端 WebSocket 实时推流监控
└── frontend/                   # 纯前端目录 (Vue3)
    ├── package.json
    └── src/                    # 拖拽式 EPG 矩阵，控制台 UI
```


---

### 二、 全局配置设计 (`config.toml`)

可执行程序必须有一个健壮的配置加载入口，以下为最精简且覆盖全部特性的默认配置文件模版：

```toml
[system]
bind_addr = "0.0.0.0:8080"
data_dir = "/var/lib/omniiptv"     # SQLite 与台标存储路径
log_level = "info"

[network]
iptv_interface = "eth1"            # 【核心】必须指定连通光猫的物理网卡
igmp_version = 3                   # 自动降级机制: 优先 v3, 失败退回 v2
igmp_leave_delay_s = 10            # 没人看后，延迟 10 秒发送 Leave (防频繁切台瘫痪光猫)
zero_copy_enabled = true           # 开启 Linux splice 转发 (非 Linux 平台自动退化为内存转发)

[qos]
fcc_mode = "LOCAL_BURST"           # 选项: LOCAL_BURST / OPERATOR_RTSP / DISABLED
fcc_gop_buffer_mb = 4              # 为每个活跃频道分配的本地关键帧缓存 (约 2-3 秒流)
fec_enabled = true                 # 全局前向纠错开关
fec_jitter_buffer_pkts = 64        # RTP 乱序重排队列长度 (过大会增加延迟，过小防抖失效)

[timeshift.local_rolling]
enabled = true
storage_path = "/mnt/nvme_ssd/timeshift" # 强烈建议指向 SSD
chunk_size_mb = 128                # 文件切片大小
retention_hours = 72               # 全局兜底最大保留时长 (3天)
# 写入策略保护 (防 SSD 磨损)
write_buffer_size_kb = 4096        # 内存缓冲到 4MB 再落盘，大幅降低 SSD IOPS
```


---

### 三、 核心 API 契约设计 (RESTful)

开发团队需严格遵守以下 API，确保前端控制台与播放器终端能完美对接：

#### 1. 终端播放器专用接口 (Public 侧)

* `GET /playlist.m3u`
* **作用**：根据请求 IP 或 `token`，吐出携带 EPG 和 回看 `catchup` 标记的最终 M3U。
* `GET /epg.xml`
* **作用**：吐出 XMLTV 格式的每日节目单。
* `GET /live/:logical_channel_id.ts`
* **作用**：播放器拉流入口。后端在此执行"零拷贝"与"多源熔断"。
* `GET /timeshift/:logical_channel_id.ts?playseek=...`
* **作用**：回看拉流入口。后端触发模板转化或本地 SSD 切片流送。

#### 2. 管理控制台接口 (Admin 侧)

* `POST /api/scan/start`
* **Payload**: `{ "start_ip": "239.93.0.1", "end_ip": "239.93.0.255", "ports": [8000, 5140] }`
* **作用**：启动后台组播段极速扫描。
* `WS /api/scan/progress`
* **作用**：通过 WebSocket 实时推送扫到的可用源、码率、探测到的频道名称。
* `PUT /api/channels/mapping`
* **作用**：保存前端拖拽完成的频道顺序，更新 `logical_channels` 绑定关系。


---

### 四、 必须重视的工程边界条件与"避坑"指南

在直接执行阶段，最容易导致项目失败的不是架构设计，而是以下系统级"坑点"，必须在代码中做防御：


1. **SSD 寿命保护（针对本地时移）**：

* **风险**：IPTV 码率通常为 5\~10 Mbps，若 20 个频道开启本地时移，24 小时不断写入，普通消费级 SSD 会在几个月内报废（写放大耗尽 TBW）。
* **执行对策**：在 `timeshift.rs` 中，禁止频繁调用系统 `write()`。必须在内存中开辟一个 `tmpfs` 缓冲或 `BufWriter`，积累到 4MB 甚至 16MB 时，再进行一次顺序大块落盘。


2. **网络风暴与 IGMP Snooping**：

* **风险**：家庭网络如果交换机/光猫/路由器不支持 `IGMP Snooping`，组播流一旦代理，会瞬间塞满全家 Wi-Fi 频段（组播泛洪）。
* **执行对策**：在安装文档中强烈要求独立网卡隔离（如双网口软路由的 WAN 口直连光猫 iptv 口），程序只在 `iptv_interface` 绑定的网卡上发送 IGMP 报文，绝不能桥接到局域网 LAN。


3. **单播保活 (Keep-Alive) 的伪死现象**：

* **风险**：某些运营商单播 RTSP 会话即使定时发 `OPTIONS`，服务端也会强制 2 小时掐断。
* **执行对策**：`channel_manager.rs` 必须引入**心跳探活机制**。当检测到 TCP Socket 被服务端重置，需要触发**微秒级自动重连**（向 RingBuffer 补帧），让播放器端感觉不到断开。


4. **RTSP 组播的 TCP 退化要求**：

* **风险**：运营商 FCC（快速切台）服务器经常使用 UDP 回传丢包，如果用户网关的 NAT 穿透有问题，收不到画面。
* **执行对策**：RTSP 模块应当支持 `RTP/AVP/TCP` (Interleaved Mode)，在请求 `SETUP` 时，如果 UDP 打洞失败，自动回退到通过 TCP 通道传输 RTP，牺牲一点性能换取 100% 播放成功率。


---

### 五、 研发执行冲刺计划 (Sprints)

建议分为 4 个 Sprint（冲刺）来落地该项目：

* **Sprint 1 (地基构建, 1周)**：完成 CLI 入口、`config.toml` 解析、纯异步的网络监听，以及把 `rtp2httpd` 的 `splice()` 零拷贝核心用 Rust 复刻出来。**验收标准：能通过 VLC 播放出组播转 HTTP 的画面，CPU 占用极低。**
* **Sprint 2 (画质增强, 2周)**：攻坚 `fcc_burst.rs` (TS 解析和 GOP 环形快刷) 与 `fec.rs` (SMPTE 纠错)。**验收标准：在丢包 1% 的弱网模拟下，播放画面无马赛克；TiviMate 切台瞬间秒开出图。**
* **Sprint 3 (业务与时移, 2周)**：完成 SQLite 数据库接入、单播/组播主备源切流、以及全平台兼容的模板化时移 / 本地 SSD 滚动时移。**验收标准：全家设备可以无缝拖动播放进度条（回看）。**
* **Sprint 4 (前端与打磨, 1周)**：利用 Vue3 完善 Web 控制台，编写 Dockerfile 及 OpenWrt MIPS/ARM 交叉编译脚本。


---

在正式进入编码阶段前，您希望先从哪个子模块（如：**底层 Zero-Copy 管道转发逻辑**、**FCC 极速切台 NALU 探测算法** 或 **数据库表初始化脚本**）的详细设计或代码片段开始梳理？