# OmniIPTV Engine

**下一代商业级 IPTV 智能网关系统**

[![License: GPL v2](https://img.shields.io/badge/License-GPL--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange.svg)](https://www.rust-lang.org/)

## 概述

OmniIPTV Engine 是一款面向家庭/小型商业场景的 IPTV 智能网关系统，采用 Rust 语言开发，实现：

- **组播转 HTTP**: Linux IGMP 组播 join + UDP→HTTP 转发（半零拷贝：入向 UDP 用户态读取 → 每订阅者管道 → 出向 pipe→TCP 使用内核 splice()）
- **极速切台 (FCC)**: 本地 GOP 环形快刷（库实现，待接入数据通路）
- **QoS 保障**: RTP Jitter Buffer + SMPTE 2022-1 FEC 纠错（库实现，待接入数据通路）
- **多源容错**: 主备源链 + 熔断器保护；服务端 no-data 看门狗自动切源**已启用**（轮询 2s/判定 3 次/冷却 30s 为硬编码，暂不可配置）
- **时移回看**: HTTP 模板/RTSP 桥接/本地 SSD 滚动录制三模架构（库实现，无对外路由）
- **Web 管理**: Axum REST/WebSocket，现役 UI 为引擎编译期内嵌的 `/console`（控制台）与 `/status`（连接状态页，见 `tasks/docs/开发参考.md`）；`frontend/`（Vue 3 骨架）未嵌入二进制。离线交互演示：双击浏览器打开 `frontend/demo.html`

> ⚠️ **实现状态（2026-08-12 校准）**：可端到端运行的是主链路
> （config → SQLite → API → IGMP join → HTTP 转发，以及 `/api/metrics`）。
> 上表标注"库实现/待接入"的能力目前仅有库代码与单元测试，**尚未接入实际
> 组播/HTTP 数据通路**。逐阶段真实完成度见 `OmniIPTV_Engine_执行计划.md` 顶部。
> 配置文件逐键接线对照与「设置」缺口见 `docs/配置文件与已实现功能对照分析报告.md`。

## 架构

```
┌─────────────────────────────────────────────────────────────┐
│                    OmniIPTV Engine                          │
├─────────────────────────────────────────────────────────────┤
│  frontend (Vue 3 SPA)  ← 骨架，未构建/未嵌入                 │
├─────────────────────────────────────────────────────────────┤
│  web_api (Axum 0.7)  ← 内部后端（front server 字节隧道进入）   │
│    ├── REST: /api/health|status|diag|metrics|channels|logs    │
│    ├── WebSocket: /ws (实时控制台)                             │
│    ├── /stream/:id /rtsp/* /http/* 代理（组播/单播→HTTP）      │
│    └── M3U 导入 /api/import/m3u（导出仅库函数，无对外路由）      │
├─────────────────────────────────────────────────────────────┤
│  core_logic                                                 │
│    ├── FailoverOrchestrator (主备源链 + 熔断；手动/自动切换)   │
│    ├── EpgMatcher (台标清洗 + Levenshtein；仅 normalize 被调用)│
│    ├── TimeshiftRouter (三模时移；无对外路由)                  │
│    └── MetricsRegistry (Prometheus，/api/metrics 已接线)      │
├─────────────────────────────────────────────────────────────┤
│  qos_engine  ← 库实现，当前无调用方                           │
│    ├── JitterBuffer (RFC 1982 u16 序列号处理)                 │
│    ├── FecMatrixDecoder (SMPTE 2022-1 XOR)                   │
│    └── FccRingBuffer (GOP 环形快刷)                           │
├─────────────────────────────────────────────────────────────┤
│  core_network                                               │
│    ├── IGMP 组播 join（IP_ADD_MEMBERSHIP；v3/回退未接线）      │
│    ├── 现役 /rtp/：共享频道 rx + 出向 splice(pipe→TCP)        │
│    └── splice.rs / stream_server.rs = 未接线旧实现             │
└─────────────────────────────────────────────────────────────┘
```

## 技术栈

| 组件 | 技术 |
|------|------|
| 异步运行时 | Tokio 1.x |
| Web 框架 | Axum 0.7 |
| 数据库 | sqlx —— 当前仅 SQLite 后端被校验允许（PG/MySQL features 声明但未启用） |
| 底层网络 | `nix`, `socket2`, `libc` |
| 前端 | Vue 3 + Vite + TailwindCSS（骨架；Radix UI 未引入） |
| 交叉编译 | musl 静态链接 (OpenWrt)，见 `packaging/openwrt` |

> 依赖注意：splice/IGMP 等为 Linux-only；Windows 上因 `nix`（`#![cfg(unix)]`）无法编译整个 workspace。

## OpenWrt 预编译产物（GitHub Actions 自动化）

仓库内置两个 GitHub Actions 工作流（`<repo>/.github/workflows/`）：

| 工作流 | 触发 | 作用 |
|--------|------|------|
| `ci.yml` | push main / PR | Linux runner 上 `cargo check` 编译门禁 |
| `release.yml` | push main、push `v*` tag、手动 | musl 静态交叉编译并打包 tar.gz；tag 自动创建 GitHub Release |

### 架构与产物

`release.yml` 用 **cargo-zigbuild（zig 链接器）+ rustup musl 目标**交叉编译，
产物为**纯静态二进制**（`statically linked`，不依赖 OpenWrt 的 libc/运行时），
解压即可运行。文件名形如 `omniiptv-engine-<版本>-openwrt-<架构>.tar.gz`：

| 包内架构标签 | Rust 目标三元组 | 适用 OpenWrt |
|--------------|-----------------|--------------|
| `amd64` | `x86_64-unknown-linux-musl` | x86/64（主流 x86 软路由，含虚拟化/旁路由） |
| `x86_32` | `i686-unknown-linux-musl` | x86（32 位旧软路由） |
| `arm64` | `aarch64-unknown-linux-musl` | aarch64（ARMv8 路由器，如 R2S/R4S/各类新 ARM 设备） |
| `armv7` | `armv7-unknown-linux-musleabihf` | 32 位 ARM 硬浮点（cortex-a7/a9/a15 等） |
| `armv6` | `arm-unknown-linux-musleabihf` | 老款 32 位 ARM 硬浮点（arm1176jzf-s 等） |
| `armv5` | `armv5te-unknown-linux-musleabi` | 最老款 ARM 软浮点设备（full 组合才构建） |

架构组合（`workflow_dispatch` 的 `profile` 参数）：

> ⚠️ **当前临时状态：仅启用 amd64 编译**（`release.yml` 的 `ALL_TARGETS`
> 中其余架构已注释，验证通过后取消注释即可恢复）。下表为完整设计。

- `amd64`：仅 amd64（当前唯一生效）
- `ci`：amd64 + arm64 + armv7 —— push main 时自动构建并上传 artifact（恢复中）
- `core`：amd64 + x86_32 + arm64 + armv7 + armv6 —— **push `v*` tag 的默认组合**，自动发 Release（恢复中）
- `full`：core + armv5 —— 手动选择，覆盖最全（恢复中）

> ⚠️ 为什么没有 mips/mipsel/mips64（老款 ramips/ath79 等路由器）：
> Rust stable 已不再为 MIPS 目标提供预编译 std（`rustup target add mips*-unknown-linux-musl`
> 已不可用），故自动化流程无法输出 MIPS 静态二进制。这类设备请用 OpenWrt SDK
> 源码树编译：把 `packaging/openwrt/` 下的 `Makefile` 与 `omniiptv-engine.init`
> 放入 OpenWrt SDK 的 `package/omniiptv-engine/`，然后
> `make package/omniiptv-engine/compile`。

### 安装到 OpenWrt

```sh
# 下载对应架构的 tar.gz 后：
tar -C / -xzf omniiptv-engine-<版本>-openwrt-<架构>.tar.gz

# 手动运行（首次可前台观察日志）
/usr/local/bin/omniiptv-engine --config /etc/omniiptv/config.toml

# 或注册为 procd 服务，开机自启
/etc/init.d/omniiptv-engine enable
/etc/init.d/omniiptv-engine start
```

先编辑 `/etc/omniiptv/config.toml` 匹配你的网络；即使不改，守护进程也会按
内置默认配置启动。更多打包细节见 `packaging/openwrt/package-static.sh`。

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
cargo run -p omniiptv-engine

# 或指定配置
RUST_LOG=info ./target/release/omniiptv-engine --config config.toml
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

> 运行时在线调整：自动切源看门狗（`[failover.watchdog]`）、熔断/切源防抖（`[failover]`）与日志级别
> （`logging.level`）可通过 `PUT /api/settings`（`{"watchdog":{...}}` / `{"failover":{...}}` /
> `{"logging":{"level":"debug"}}`）在控制台「设置」页在线调整 ——
> **进程内即时生效、不持久化**，重启后回退 config.toml 值；日志输出格式与位置需改配置重启。
> 当前生效配置摘要见只读 `GET /api/config`。

### 配置文件在线管理（P4/P5）

启动时加载的 `config.toml`（`-c` 指定，默认工作目录 `config.toml`）支持**在线管理**，
控制台「设置」页的「配置文件管理」「服务器/网络参数」面板与下列 API 提供同一套能力：

- **查看 / 下载**：`GET /api/config/file` 返回磁盘上的配置全文（含 path/exists/size/mtime）
- **保存并校验**：`PUT /api/config/file` 提交全文，先经 `Settings::parse` 校验（失败 400、不落盘），
  通过后备份当前文件（`<name>.bak-YYYYmmddHHMMSS`，保留最近 5 份）再原子写入
- **备份清单 / 恢复**：`GET /api/config/file/backups` 列出备份；`POST /api/config/file/restore`
  恢复指定（`{"name": "..."}`）或最近一份备份，恢复前同样先校验并备份当前文件
- **恢复默认模板**：`POST /api/config/file/default` 将仓库内置的示例模板
  `config.toml.example` 写回（写入前先备份当前文件）
- **按节结构化编辑 [server]/[network]**：`GET /api/config/file/fields` 读取白名单字段（文件缺失返回
  引擎默认值）；`PUT /api/config/file/fields` 只改指定节内的键（节感知文本替换，保留注释/其它节），
  同样先校验 + 备份 + 原子写。开放键：bind_address/port、multicast_ttl/recv_buffer_mb/
  multicast_interface/igmp_leave_delay_ms、max_channels/max_subscriptions（可选）；未接线的
  igmp_version/igmp_join_delay_ms/auto_fallback 不开放
- **组播接口下拉（P5-A2/A3）**：控制台以原生 `<select>` 列出 `GET /api/network/interfaces` 返回的
  **运行引擎的设备**（Linux sysfs `/sys/class/net`）接口清单（含 up/mcast/类型提示；首项「（默认 /
  不修改）」= 留空不改，配置旧值若不在当前列表也保留可选、保存时后端校验）——点击即列出全部本机接口
  （早期 datalist 需手输字母才联想，P5-A3 已替换）；`PUT /api/config/file/fields` 保存非空接口名时
  校验其存在于本机（不存在 → 400），把"填错→重启失败"前移到保存时

> ⚠️ 以上保存/恢复均落盘：**`igmp_leave_delay_ms` 保存后即时生效**（drain 窗口热更新到运行时，无需重启），
> 其余字段**需重启进程生效**、不会改动运行中的参数。
> 在线即时调整（看门狗 / 熔断 / 日志级别 / 3 个开关）仍走上方 `PUT /api/settings` 表单。

## API 端点

| 方法 | 路径 | 描述 |
|------|------|------|
| GET | `/api/health` | 健康检查 |
| GET | `/api/status` | 服务器状态 |
| GET | `/api/metrics` | Prometheus 文本指标 |
| GET | `/api/config` | 当前生效配置摘要（只读，分组键值 + 接线状态标记） |
| GET | `/api/config/file` | 配置文件全文（整文件管理；含 exists/size/mtime） |
| PUT | `/api/config/file` | 校验后原子保存配置全文（失败 400 不落盘；自动备份保留 5 份） |
| GET | `/api/config/file/backups` | 配置文件备份清单（`*.bak-*`） |
| POST | `/api/config/file/restore` | 恢复指定/最近备份（先校验后写，写前再备份当前） |
| POST | `/api/config/file/default` | 重置为示例默认模板（先备份当前） |
| GET | `/api/config/file/fields` | 结构化读取 `[server]`/`[network]` 字段（文件缺失返回引擎默认值 + source 标记） |
| PUT | `/api/config/file/fields` | 按节更新 `[server]`/`[network]` 字段（白名单 + 范围校验 + 接口存在性校验；节感知文本替换；保存后 `igmp_leave_delay_ms` 即时生效，其余字段需重启） |
| GET | `/api/network/interfaces` | 本机网络接口清单（Linux；供组播接口下拉，非 Linux 返回空 + platform 标记） |
| GET | `/api/channels` | 频道列表 |
| GET | `/api/channels/:id` | 频道详情 |
| GET | `/api/channels/:id/stream` | 获取播放 URL |
| POST | `/api/channels/:id/switch` | 切换源 |
| GET | `/api/epg/match?name=xxx` | EPG 台标匹配（当前仅返回归一化结果） |
| WS | `/ws` | WebSocket 实时监控 |
| GET | `/stream/:id` | 按频道 active 源取流：`rtp://` 与 `udp://`（同义）经共享组播注册表（ChannelRegistry）取流、登记 /status 与看门狗；rtsp/http 302 到引擎代理；https 直连 |
| GET | `/rtp/:addr` | 免数据库直连组播代理，如 `/rtp/239.77.0.119:5146`（front server 处理并登记 /status；漏分类的绝对形式等请求由 axum `/rtp/*addr` 兜底，同样走注册表登记） |
| GET | `/udp/:addr` | **udpxy 兼容别名**，与 `/rtp/` 完全等价（来源既可用 `rtp://` 也可用 `udp://`；RTP 封装与裸 TS 由收包自动判定，与 URL 写法无关） |

## 许可证

本项目基于 **GNU General Public License v2.0（GPL v2）** 开源，完整协议文本见 [LICENSE](./LICENSE)。

### 商用使用说明

**✅ 允许（无需另行付费/授权）：**

- 部署在商业环境中使用（如企业内部自用）
- 基于本软件提供**收费的 IPTV 转码服务**
- 在**有偿的 IPTV 咨询服务**中使用本软件
- 销售**包含本软件的硬件设备**

**⚠️ 使用时的义务（修改 / 分发时须遵守）：**

- 如果修改了代码，必须**公开修改后的源代码**
- 如果分发二进制文件，必须**同时提供对应的源代码**
- 不能将本软件或其修改版本**闭源后再销售**（分发任何版本都必须保持 GPL v2）

> 以上为面向非法律专业人士的通俗摘要；详细权利义务以 [LICENSE](./LICENSE) 原文为准。

## 致谢

- RFC 1982 - Serial Number Arithmetic
- SMPTE 2022-1 - Forward Error Correction for RTP
- Linux splice() 系统调用文档

---

> 最后更新：2026-09-09 13:55
