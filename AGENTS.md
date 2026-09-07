# OmniIPTV Engine - Agent 指令

> 本项目**禁止在本地进行任何构建**。所有构建必须通过 GitHub Actions 完成。

## 目录

- [项目架构](#项目架构)
- [技术栈](#技术栈)
- [工作区结构](#工作区结构)
- [关键设计模式](#关键设计模式)
- [工作流编排](#工作流编排)
- [任务管理](#任务管理)
- [核心原则](#核心原则)
- [禁止事项](#禁止事项)
- [代码提交规范](#代码提交规范)
- [变更管理](#变更管理)
- [自动化构建](#自动化构建cicd)
- [紧急修复流程](#紧急修复流程hotfix)

---

## 项目架构

```
┌─────────────────────────────────────────────────────────────────┐
│                        OmniIPTV Engine                           │
├─────────────────────────────────────────────────────────────────┤
│                                                                 │
│  ┌──────────────────────────────────────────────────────┐        │
│  │  Frontend (Vue 3 + TailwindCSS, 嵌入二进制)        │        │
│  │  /status  /console  (独立 HTML 页)                  │        │
│  └──────────────────────┬───────────────────────────────┘        │
│                         │                                       │
│  ┌──────────────┐    ┌──▼──────────────────────────────────┐    │
│  │  QoS Engine  │    │   Web API  (Axum)                  │    │
│  │ Jitter+FEC   │    │   REST + WebSocket + 代理端点        │    │
│  │ +FCC Burst   │    └──────┬─────────────────────┬───────┘    │
│  └──────┬───────┘           │                     │            │
│         │           ┌──────▼───────┐     ┌───────▼───────┐    │
│         │           │  Core Logic   │     │  Core Network │    │
│         └──────────▶│ Failover+EPG  │◀───▶│  IGMP+splice │    │
│                     │ Timeshift      │     │  Zero-Copy   │    │
│                     └───────────────┘     └──────────────┘    │
│                                                                 │
└─────────────────────────────────────────────────────────────────┘
```

> 注：上图中 “QoS Engine” 与 “Frontend 嵌入二进制” 属**目标架构**。当前现实：`qos_engine`
> 无任何 crate 依赖（未接入运行路径）；Vue 3 前端未嵌入二进制，现役 UI 是 `web_api/assets/`
> 内的 `/status`、`/console` 独立 HTML 页（源码为真实 html/css/js 文件，经 `rust-embed`
> 在编译期内嵌进二进制）。逐项对照见「实现状态速查」。

### 分层职责

| 层级 | 目录 | 职责 |
|------|------|------|
| **主入口** | `src/` | 程序启动、CLI 解析、日志初始化、组件组装 |
| **核心网络层** | `core_network/` | IGMP 组播管理、splice() 零拷贝转发、频道注册、流控策略 |
| **QoS 引擎** | `qos_engine/` | RTP Jitter Buffer、FEC 前向纠错、FCC 快速切台（**库实现，未接入运行路径**） |
| **核心业务层** | `core_logic/` | 频道管理、EPG 匹配、时移、回看、故障转移、数据库 |
| **Web API 层** | `web_api/` | Axum REST API、WebSocket 控制台、M3U 导入、状态页 |

---

## 技术栈

### 后端核心依赖

| 依赖 | 版本 | 用途 |
|------|------|------|
| **tokio** | 1.38 | 异步运行时 (full features) |
| **axum** | 0.7 | Web 框架 (REST + WebSocket) |
| **tower-http** | 0.5 | CORS、tracing 中间件 |
| **sqlx** | 0.8 | 异步数据库 (SQLite/PostgreSQL/MySQL) |
| **nix** | 0.29 | Linux 系统调用 (splice/mman/socket) |
| **socket2** | 0.6 | 跨平台 socket 配置 |
| **tracing** | 0.1 | 结构化日志 + OpenTelemetry |
| **thiserror / anyhow** | 1.0 | 错误处理 |
| **serde** | 1.0 | 序列化/反序列化 |
| **rust-embed** | 8.5 | 前端资源嵌入二进制 |
| **clap** | 4.5 | CLI 参数解析 |
| **notify** | 6.1 | 配置文件热重载 |
| **reqwest** | 0.12 | HTTP 客户端 (M3U 拉取, rustls) |
| **chrono** | 0.4 | 时间处理 |
| **levenshtein** | 1.0 | EPG 模糊匹配 |

### 前端技术栈

| 技术 | 版本 | 用途 |
|------|------|------|
| **Vue** | 3.4 | 渐进式 UI 框架 |
| **Vite** | 5.1 | 构建工具 |
| **TypeScript** | 5.3 | 类型系统 |
| **TailwindCSS** | 3.4 | 原子化 CSS |

### 构建工具链

| 工具 | 版本 | 用途 |
|------|------|------|
| **cargo-zigbuild** | 0.21.8 | Zig 作为交叉编译器 |
| **Zig** | 0.14.1 | musl 静态链接 |
| **rustup** | stable | Rust 工具链管理 |

---

## 工作区结构

```
omni-iptv-engine/
├── Cargo.toml              # Workspace 定义 (members + shared dependencies)
├── config.toml.example     # 配置模板
├── LICENSE                # GPL-2.0
├── src/
│   └── main.rs            # 主二进制入口
├── core_network/          # 核心网络层 (Linux only)
│   ├── src/
│   │   ├── lib.rs
│   │   ├── igmp.rs       # IGMP 组播 join（仅 IP_ADD_MEMBERSHIP，v3/回退未接线）
│   │   ├── splice.rs     # splice() 零拷贝转发
│   │   ├── splice_server.rs  # 前端服务器 /rtp/ 入口
│   │   ├── channel.rs    # 频道注册表 + 订阅统计
│   │   ├── capacity.rs   # fdlimit 自动推导
│   │   ├── policy.rs     # 同频道源准入策略
│   │   ├── probe.rs      # 组播源探测
│   │   ├── stream_server.rs  # 流管理 + FccProvider trait
│   │   ├── config.rs
│   │   └── error.rs
│   └── Cargo.toml
├── qos_engine/            # QoS 引擎（库实现，未接入运行路径）
│   ├── src/
│   │   ├── lib.rs
│   │   ├── jitter_buffer.rs  # RTP 乱序重排
│   │   ├── fec.rs        # SMPTE 2022-1 FEC
│   │   ├── fcc_burst.rs  # GOP 环形缓存 + 快速切台
│   │   └── error.rs
│   └── Cargo.toml
├── core_logic/            # 核心业务层
│   ├── src/
│   │   ├── lib.rs
│   │   ├── channel_manager.rs  # 频道 CRUD + 故障转移
│   │   ├── epg_matcher.rs     # FTS5 + Levenshtein 台标匹配
│   │   ├── timeshift.rs       # 时移路由 (三模)
│   │   ├── database.rs        # sqlx 迁移
│   │   ├── settings.rs        # 配置加载 + validate
│   │   ├── config_hot_reload.rs
│   │   ├── monitoring.rs     # Metrics 单例
│   │   └── error.rs
│   └── Cargo.toml
├── web_api/               # Web API 层
│   ├── src/
│   │   ├── lib.rs
│   │   ├── routes.rs     # Axum 路由注册
│   │   ├── handlers.rs   # 请求处理函数
│   │   ├── state.rs      # AppState (共享状态)
│   │   ├── ws_console.rs # WebSocket 控制台
│   │   ├── m3u_exporter.rs
│   │   ├── web_assets.rs # rust-embed 嵌入 assets/（/console /status /assets/*）
│   │   ├── config.rs
│   │   └── error.rs
│   ├── assets/           # 页面源码（console/ 与 status/ 的 index.html/css；页面逻辑分片见 ui/）
│   ├── ui/console/       # console.js 按视图分片（00_core…08_boot，web_assets.rs 编译期拼回）
│   └── Cargo.toml
├── frontend/              # Vue 3 前端（骨架；未嵌入二进制，现役 UI 为 web_api/assets 内嵌页）
│   ├── src/
│   │   ├── main.ts
│   │   ├── App.vue
│   │   └── style.css
│   ├── package.json
│   ├── vite.config.ts
│   ├── tailwind.config.js
│   └── index.html
├── packaging/
│   ├── openwrt/
│   │   ├── Makefile              # OpenWrt SDK Makefile
│   │   ├── omniiptv-engine.init  # OpenWrt procd 启动脚本
│   │   └── package-static.sh     # 静态 tar.gz 打包脚本
│   └── systemd/
│       ├── omniiptv-engine.service
│       └── omniiptv-engine.sysusers
├── .github/
│   └── workflows/
│       ├── ci.yml        # cargo check 门禁
│       └── release.yml   # 交叉编译 + Release
└── tasks/
    ├── todo.md           # 任务追踪 (标准格式见下方)
    └── lessons.md        # 经验积累 (标准格式见下方)
```

### 版本管理约定

- **版本定义**: 统一在根 `Cargo.toml` 的 `[workspace.package]`
- **子 crate 引用**: `version.workspace = true`
- **依赖版本**: 统一在 `[workspace.dependencies]`，子 crate 通过 `xxx.workspace = true` 引用
- **发布版本**: `v*` tag 触发 GitHub Release

---

## 关键设计模式

### 配置热重载（⚠️ 现状：仅骨架，未启动）

`core_logic/config_hot_reload.rs` 提供了基于 `notify` 的配置文件监听、变更事件判定与校验骨架（`watch_config_task`），但**当前没有任何调用点**：`main.rs` / `web_api` 均未启动该任务。因此修改 `config.toml` 需**重启进程**才生效；切勿在文档或对用户承诺“自动热加载”。

### 实现状态速查（重要，避免把“库代码”当“已接线”）

以下模块/能力在代码库中存在且可编译，但**当前未接入任何运行路径**，仅有库代码与单元测试：

| 能力 | 现状 |
|---|---|
| `qos_engine`（Jitter Buffer / SMPTE 2022-1 FEC / FCC GOP 缓存） | 无任何 crate 依赖它（workspace 内无 `omni_qos` 引用），不参与拉流 |
| `core_network/stream_server.rs` + `splice.rs::forward_udp_to_tcp` | 无运行期调用方（现役为 `splice_server.rs` front server 架构） |
| 时移三模（`core_logic/timeshift.rs` Router / LocalRollingRecorder / WriteBuffer） | `state.rs` 构造 Router 后零调用；无 HTTP/回看入口 |
| EPG 模糊匹配（`epg_matcher.rs` match_channel / FTS5） | `/api/epg/match` 仅返回 `normalize()` 结果；`epg_cache`/FTS5 表从不写入 |
| DB 表 `physical_streams` / `epg_cache` / `timeshift_records` | 仅建表，无任何写路径 |
| axum 侧 `/rtp/` 代理 + FCC burst（rtp_proxy / fetch_fcc_burst / `[fcc]` 配置） | **已移除（P1）**：公开 `/rtp/` 由 front server 处理（忽略 `?fcc=`）；本地 GOP 快切仍属 `qos_engine` 库能力，规划中 |

逐配置键的真实接线状态见 `config.toml.example` 的 NOTE 与 `docs/配置文件与已实现功能对照分析报告.md`。

### 数据库迁移

`database.rs` 使用内联 `sqlx::query()` 迁移（所有 `CREATE TABLE IF NOT EXISTS` 直接写在 `run_migrations()` 中，无独立 migrations 目录）。启动时自动建表：`logical_channels`、`physical_streams`、`epg_cache`、`timeshift_records`、`settings`。字段增量通过 `ALTER TABLE` 动态添加（见 `database.rs` 源码）。

### IGMP 组播管理

`igmp.rs` 使用原生 `libc` socket（绕过 socket2 的封装），直接调用 `IP_ADD_MEMBERSHIP` / `IP_DROP_MEMBERSHIP`（经典 membership）。

注意：config 中的 `[network] igmp_version` 与 `[network.igmp] auto_fallback` **仅有“可解析/可校验”实现，无对应行为** —— 代码不存在 IGMPv3 专用 join 与 v3→v2 回退；`igmp_join_delay_ms` 亦无消费点（`igmp_leave_delay_ms` 作为 drain 窗口生效）。

### 零拷贝转发（半零拷贝）

现役 `/rtp/` 公共路径（`splice_server.rs` + `channel.rs`）为“半零拷贝”：入向 UDP 由 rx 线程**用户态** `recvfrom` 后写入每订阅者管道（管道容量固定 1 MiB），出向**管道 → TCP 使用内核 `libc::splice()`**。

`core_network/splice.rs::forward_udp_to_tcp`（含 `nix` 用法）与 `stream_server.rs` 为另一套未接线的旧实现，**无运行期调用方**；`[splice]` 配置整节未接线。

### 日志追踪

使用 `tracing` + `tracing-subscriber` + `tracing-appender`，支持：
- 环境变量 `RUST_LOG` 覆盖
- 文件日志按日轮转
- 结构化 JSON 输出（CI 环境）
- 彩色 stderr 输出（开发环境）

---

## 工作流编排

### 1. 计划节点模式 (Plan Node Default)

**适用条件**: 任何任务步骤 ≥ 3 步时，先进入计划模式。

**计划文档格式**:
```markdown
## 计划

### 目标
[一句话描述要达成什么]

### 步骤
- [ ] 1. [具体操作]
- [ ] 2. [具体操作]
- [ ] 3. [具体操作]

### 验证方式
[如何确认任务真正完成]

### 回退方案
[如果失败如何回滚]
```

### 2. 子代理策略 (Subagent Strategy)

- 优先使用子代理处理复杂的大面积改动
- **何时用 `subagent`**：需要上下文连贯传递时（子代理看到父对话历史）
- **何时用 `subagent_fork`**：子任务独立于当前对话上下文时
- **何时用 `ralph`**：需要多轮迭代探索时
- 每个子代理只专注一件事 (One task per subagent)

### 3. 自我改进循环 (Self-Improvement Loop)

每次用户反馈后，将教训记录到 `tasks/lessons.md`（格式见下方）。

### 4. 完成前验证 (Verification Before Done)

- 每次验证意味着能够确保任务真正完成
- 对比修复前后的行为差异
- 如果剩余任务是"工程师准备完毕"，就完成了
- 展示测试结果 / 错误日志确认准确性

### 5. 要求优雅 (Demand Elegance)

- 做任何改动时思考是否有更优雅的方式
- 不要 hacky - 如果知道优雅路线，直接实现
- 考虑不必要的复杂性和技术债务
- 每次提交前审视自己的代码

### 6. 自主 Bug 修复 (Autonomous Bug Fixing)

- 收到 bug 直接修复，不需要用户额外授权
- 指出日志对应的失败测试，然后解释
- 用户决定如何处理失败的测试
- CI 测试失败时，先尝试自动修复；如果复杂，汇报并等用户决定

---

## 任务管理

### 任务文件格式

#### tasks/todo.md 标准格式

```markdown
# [项目名] — [迭代名称/主题]

> [背景说明：用户确认的方案概要]

## 任务清单

- [ ] 1. [模块/文件]：[具体操作描述]
- [ ] 2. [模块/文件]：[具体操作描述]
- [ ] 3. [模块/文件]：[具体操作描述]

## Review

- YYYY-MM-DD: [备注]
```

#### tasks/lessons.md 标准格式

```markdown
# 项目经验积累

## [日期] <类型>

**问题描述**：
**根因分析**：
**教训**：
**预防措施**：
```

#### tasks/todo.md 增量添加规则

- 每个新任务以**顶级 `#` 标题**追加到 `tasks/todo.md` 末尾，与已有任务并列，**不得修改或删除已有任务内容**
- 任务结构：`## 任务清单`（可复选 `- [ ]`）→ 执行 → 逐项打勾 → `## Review`（YYYY-MM-DD 备注）
- 每次提交推送时，在对应任务的 **Review 小节末尾**标注 commit hash 和 push ID，格式：
  ```
  - YYYY-MM-DD: [备注] (commit `abc1234` → push/ID)
  ```
- 不得修改其他任务的 Review 或清单内容

#### tasks/lessons.md 增量添加规则

- 新条目**追加**到 `## 使用说明` 之前，**不得修改或删除已有条目**
- 条目格式严格遵循模板（`## [日期] <类型>` + 4 字段）
- 每次提交推送时，在条目的 **Review 小节**标注 commit hash 和 push ID：
  ```
  **commit**: `abc1234` (push ID)
  ```
- 不得修改其他已有条目的任何内容

### 任务管理流程

1. **先规划**: 将计划写入 `tasks/todo.md`，使用可复选清单
2. **验证计划**: 实现前先 check-in 确认
3. **减少介入**: 每完成一项就打勾
4. **日报检查**: 每条标注提供结果汇总
5. **记录改进**: 在 `tasks/todo.md` 末尾添加 review 小节
6. **汲取教训**: 总结的经验添加到 `tasks/lessons.md`

## 核心原则

- **保持简单**: 每一步操作尽量简单，只影响最小范围
- **像 Senior Developer**: 复杂业务逻辑，遇到错误及时修正
- **最小影响**: 只改必要改动，聚焦修复 bug
- **跨平台注意**: 核心网络代码仅支持 Linux，Windows 构建会失败（预期行为）

---

## 禁止事项

| 禁止项 | 说明 |
|--------|------|
| 本地构建 | 禁止运行 `cargo build / check / test / run` 等任何构建命令 |
| 主动推送 | 每次修改完代码，必须主动提交 git 并推送到 GitHub |
| 目标分支 | 提交 git 每次都是到 `main` 分支 |
| Commit 语言 | 使用英文 |

---

## 代码提交规范

### Commit 格式

```
<type>: <subject>

<body>
```

### Type 类型

| Type | 说明 |
|------|------|
| `feat` | 新功能 |
| `fix` | Bug 修复 |
| `docs` | 文档更新 |
| `style` | 代码格式（不影响功能）|
| `refactor` | 重构（不影响功能）|
| `perf` | 性能优化 |
| `test` | 测试相关 |
| `chore` | 构建/工具变更 |

### Commit 示例

```
feat: add FCC burst engine for fast channel change

- Add GopRingBuffer for local keyframe caching
- Implement FccProvider trait for stream server
- Add jitter_buffer reordering logic
```

---

## 变更管理

### PR 格式

```markdown
## 描述
<简要说明本次变更>

## 变更内容
- <变更点1>
- <变更点2>

## 测试情况
- [ ] CI 构建成功（GitHub Actions）
- [ ] 二进制静态链接验证通过
```

---

## 自动化构建 (CI/CD)

### CI 门禁 (ci.yml)

- **触发**: push main / pull_request
- **目标**: `cargo check --workspace --all-targets`
- **Runner**: Ubuntu Latest（仓库含 Linux-only 代码）

### Release 构建 (release.yml)

| 触发条件 | 构建目标 | 行为 |
|----------|----------|------|
| push main | amd64 | 上传 artifact |
| push `v*` tag | core 架构集 | 创建 GitHub Release |
| workflow_dispatch | 可选架构组合 | 上传 artifact |

**构建目标**:
- `amd64`: `x86_64-unknown-linux-musl`
- `x86_32`: `i686-unknown-linux-musl`
- `arm64`: `aarch64-unknown-linux-musl`
- `armv7`: `armv7-unknown-linux-musleabihf`
- `armv6`: `arm-unknown-linux-musleabihf`
- `armv5`: `armv5te-unknown-linux-musleabi`

**构建工具**: `cargo-zigbuild` + Zig 作为交叉编译器
**产物**: `omniiptv-engine-<version>-<arch>.tar.gz`

**验证步骤**:
1. `file` 命令确认 `statically linked`
2. `packaging/openwrt/package-static.sh` 打包

### Tag 规范

- 格式: `v{major}.{minor}.{patch}` (如 `v0.1.3`)
- 打 tag 前确保 `Cargo.toml` version 已更新

---

## 紧急修复流程 (Hotfix)

```
main ──────────────────────────────────▶
  │
  │  发现 P0 Bug
  │
  │  1. 从 main 拉出 hotfix/xxx 分支
  │  2. 在 hotfix 分支修复 + 测试
  │  3. PR → main (标 hotfix)
  │  4. 合并后打 patch tag (如 v0.1.4)
  │  5. 删除 hotfix 分支
```

### Hotfix 命名

```
hotfix/<简短描述>
例如: hotfix/fix-igmp-leave-race
```

### Hotfix Commit 示例

```
fix: resolve IGMP leave race condition

- Add mutex to igmp_leave_delay
- Add unit test for concurrent join/leave
- Fix E0382 use-after-move in splice_server
```

---

## 沟通与代码规范

- **沟通语言**: 始终使用简体中文回复，包括分析过程
- **代码注解**: 使用英文
- **修改代码前**: 先读取相关文件
- **不确定时**: 先提问，不要猜测
- **每次提交**: 只做最小必要修改

---

## 常见任务参考

| 任务 | 操作 |
|------|------|
| 修改依赖版本 | 编辑根 `Cargo.toml` 的 `[workspace.dependencies]` |
| 添加新 crate | 在 workspace `members` 数组中添加路径，并创建对应的 `Cargo.toml` |
| 修改 Web API | 在 `web_api/src/routes.rs` 添加路由，`web_api/src/handlers.rs` 添加处理函数 |
| 修改前端 | 现役 UI 改 `web_api/assets/`：`console/`（index.html/css）与 `status/`（index.html/css/js）；**console 页面逻辑**按视图拆在 `web_api/ui/console/*.js`（`web_assets.rs` 编译期 `concat!(include_str!(…))` 拼回单一 `/assets/console/console.js`，改完提交推送 → CI 重编译内嵌）。共享主题归一化尚未落地（`web_api/assets/common/README.md`）。`frontend/`（Vue 3 骨架）未嵌入二进制，改动不会进入产物 |

---

## REST API 路由清单

### 状态与诊断

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/health` | 健康检查，返回 version |
| GET | `/api/status` | 服务器状态（uptime、channel_count） |
| GET | `/api/diag` | 聚合诊断（streaming、db、policy、channels） |
| GET | `/api/config` | 当前生效配置摘要（只读，分组键值 + `wired` 接线状态标记） |
| GET | `/api/config/file` | 引擎配置文件全文（整文件管理；含 exists/size/mtime） |
| PUT | `/api/config/file` | 校验（`Settings::parse`，失败 400 不落盘）后原子保存全文；自动备份保留 5 份 |
| GET | `/api/config/file/backups` | 配置文件备份清单（`*.bak-*`） |
| POST | `/api/config/file/restore` | 恢复指定/最近备份（先校验后写，写前再备份当前） |
| POST | `/api/config/file/default` | 重置为示例默认模板（`EXAMPLE_CONFIG`，先备份当前） |
| GET | `/api/network/interfaces` | 本机网络接口清单（Linux sysfs `/sys/class/net`：name/up/loopback/multicast/kind；非 Linux 返回空 + `platform:unsupported`），供组播接口下拉选择 |
| GET | `/api/config/file/fields` | 结构化读取 `[server]` / `[network]` 字段（白名单键；文件缺失返回引擎默认值并标 `source:default`） |
| PUT | `/api/config/file/fields` | 按节更新 `[server]`/`[network]` 字段（白名单 + 范围校验，失败 400 不落盘）：节感知文本替换保留注释/其它节，经 `Settings::parse` 校验 + 备份 + 原子写；`multicast_interface` 非空时校验接口存在于本机（`/sys/class/net`），不存在 400；**需重启生效**（不做热应用） |
| GET | `/api/metrics` | Prometheus 格式 metrics 导出 |
| GET | `/status` | 独立 HTML 连接状态页（单文件，无需前端构建） |

### 频道管理

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/channels` | 列出所有频道 |
| GET | `/api/channels/:id` | 获取指定频道详情（含 sources + active_source） |
| DELETE | `/api/channels/:id` | 删除频道（DB + 内存 + policy 同步） |
| PATCH | `/api/channels/:id/meta` | 修改频道元数据（name / group / logo / tvg_id / sources） |
| GET | `/api/channels/:id/stream` | 获取频道当前 active source URL |
| POST | `/api/channels/:id/switch` | 切换到下一个可用源（触发 policy 重建 + viewer kick） |

### 流控制

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/stream/:id` | 按频道 active 源取流：rtp:// 组播直发；rtsp://、http:// 302 到引擎代理路由；https:// 302 直连 |
| GET | `/rtp/*addr` | 直接 RTP 组播代理（front server 处理，无需 DB，格式 `/rtp/IP:PORT`） |
| GET | `/rtsp/*addr` | RTSP 代理（格式 `/rtsp/host:port/path`） |
| GET | `/http/*addr` | HTTP 代理（格式 `/http/host:port/path`） |
| POST | `/api/stream/disconnect?ip=&port=[&peer=]` | 断开指定组播组（或指定客户端） |

### 导入与EPG

| 方法 | 路径 | 说明 |
|------|------|------|
| POST | `/api/import/m3u` | 导入 M3U（JSON body: `{content: "..."}`） |
| GET | `/api/import/m3u/url?url=` | 从 URL 拉取 M3U 并导入 |
| GET | `/api/epg/match?name=` | EPG 名称归一化匹配 |

### 运行时设置

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/settings` | 获取当前运行时开关与 watchdog / failover / 日志级别参数（见下方） |
| PUT | `/api/settings` | 更新运行时开关 / watchdog / failover / 日志级别参数（JSON body，见下方） |

**运行时开关**（存储于 SQLite `settings` 表，重启后持久化）：

| 键 | 说明 |
|----|------|
| `source_policy_enabled` | 同频道源准入策略（true=启用，false=关闭） |
| `import_group_enabled` | M3U 导入时是否按 tvg-id/name 聚合同名多 URL |
| `source_follow_enabled` | Follow 模式：客户端直连 backup 源是否提升为 active 源 |

**说明**：三个布尔开关持久化到 `settings` 表（重启保留）。自动切源看门狗参数
（`watchdog.poll_interval_ms` / `watchdog.no_data_polls` / `watchdog.switch_cooldown_ms`）
可通过 `PUT /api/settings` 传 `{"watchdog":{...}}` **进程内即时调整、不持久化** ——
重启后回退 config.toml `[failover.watchdog]` 值；数值范围校验：poll≥100ms、polls 1–100、cooldown≥1000ms。
熔断与切源防抖参数（`failover.switch_cooldown_ms` / `failover.circuit_breaker_max_failures` /
`failover.circuit_breaker_cooldown_secs`）同理：传 `{"failover":{...}}` 即时调整（含对已注册频道
存量熔断器的刷新 `refresh_breaker_params`），不持久化，重启回退 config.toml `[failover]` 值；
范围校验：switch_cooldown_ms 100–3600000、breaker_max_failures 1–100、breaker_cooldown_secs 1–86400。
日志级别（`logging.level`，trace/debug/info/warn/error）经 `{"logging":{"level":"debug"}}` 通过
**进程内动态级别过滤器**（`web_api/log_filter.rs`，原子过滤器，非 tracing reload 类型）**即时切换**
（格式与输出目标在启动时定型、不可热改），不持久化，重启回退 config.toml / RUST_LOG。

**`[server]` / `[network]` 结构化编辑（与上述"即时生效"不同）**：这两个节是**启动参数**
（front server 启动时固化，见 `splice_server.rs` / `ChannelRegistry.cfg`），控制台「服务器/网络参数」
面板经 `GET/PUT /api/config/file/fields` 做**节感知字段更新**——只改磁盘 config.toml 的白名单键
（server.bind_address/port；network.multicast_ttl/recv_buffer_mb/multicast_interface/
igmp_leave_delay_ms/max_channels/max_subscriptions），保留注释/其它节，经 `Settings::parse` 校验 +
自动备份 + 原子写，**需重启进程生效**（不做热应用）。`igmp_version`/`igmp_join_delay_ms`/
`auto_fallback` 未接线，不在表单开放范围。

### 前端页面

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/console` | 内置管理控制台（频道管理，含 M3U 导入弹窗：URL/本地文件/粘贴；设置） |
| GET | `/ws` | WebSocket 控制台端点 |

### API 响应格式

所有 `/api/*` 接口返回统一 JSON：
```json
{
  "success": true,
  "data": { ... },
  "error": null
}
```
失败时 `success: false`，HTTP status code 表示错误类型（400/404/500）。

---

## config.toml 配置结构

完整配置节参考 `config.toml.example`，顶层共 9 个 section（另含 `network.igmp` / `failover.watchdog` 子节）：

| Section | 关键配置项 | 说明 |
|---------|-----------|------|
| `[server]` | `bind_address`、`port`、`security` | 服务绑定地址，默认 `0.0.0.0:8080` |
| `[network]` | `multicast_ttl`、`multicast_interface`、`igmp_version`、`igmp_join/leave_delay_ms` | IGMP 组播配置 |
| `[network.igmp]` | `auto_fallback` | v3 失败自动回退 v2 |
| `[splice]` | `pipe_capacity_kb`、`write_buffer_size_kb` | splice() 零拷贝参数 |
| `[qos]` | `jitter_buffer_max`、`fec_enabled`、`fec_matrix_rows/cols` | Jitter Buffer + FEC |
| `[timeshift]` | `default_mode`（http_template / rtsp_bridge / local_rolling） | 时移回看模式（未接线） |
| `[failover]` | `circuit_breaker_max_failures`、`switch_cooldown_ms` | 多源故障转移熔断（FailoverOrchestrator） |
| `[failover.watchdog]` | `poll_interval_ms`、`no_data_polls`、`switch_cooldown_ms` | 服务端 no-data watchdog（auto_failover）参数，已接线，默认 2000/3/30000 |
| `[database]` | `backend`（仅 sqlite）、`path`、`max_connections` | SQLite 路径及连接池 |
| `[logging]` | `level`、`format`（json/full）、`dir`（None=stderr） | 日志配置 |

**注意**: `[database] backend` 当前仅支持 `sqlite`，其他值启动时直接报错。

**接线状态提示**: 并非所有配置键都已接入行为。`[server.security]`、`[splice]`、`[qos]` 整节未接线；`[timeshift]`、`[epg]`、`[logging] max_file_size_mb/max_files`、`igmp_version / igmp_join_delay_ms / auto_fallback` 仅解析（`[fcc]` 已于 P1 移除；详见 `config.toml.example` 内的逐节 NOTE 与 `docs/配置文件与已实现功能对照分析报告.md`）。设置项如需改运行参数：控制台「设置」页 3 个开关可在线生效并持久化，`watchdog`、`failover`（熔断/切源防抖）与 `logging.level` 可在线调整（进程内，重启回退文件值/RUST_LOG）；其余配置修改后需重启进程。

---

## CLI 参数参考

```bash
omniiptv-engine [OPTIONS]

选项：
  -c, --config <FILE>   配置文件路径（默认 config.toml）
  -b, --bind <ADDR>      服务绑定地址（覆盖 [server]，如 0.0.0.0:8080）
  -d, --debug            开启 debug 日志（包含文件行号、thread id）
  -h, --help             帮助
  -V, --version          版本
```

---

## 文档更新日志

| 日期 | 更新内容 |
|------|----------|
| 2026-09-05 | 初始版本，补充架构图、技术栈、Hotfix 流程 |
| 2026-09-05 | 补充 API 路由清单、config.toml 结构、CLI 参数参考 |
| 2026-09-05 | 对齐实现现实：标注热重载未启动、QoS/时移/EPG/旧 splice 等“库实现未接线”状态、IGMP v3/回退与 [splice]/[server.security] 未接线、Vue 前端未嵌入（详见 docs/配置文件与已实现功能对照分析报告.md） |
| 2026-09-05 | P1：watchdog 参数接线（新增 `[failover.watchdog]`，默认 2000/3/30000）；`/stream/:id` 按 active 源 scheme 分派（rtsp/http/https 302，udp/未知明确 4xx）；移除 FCC 残留（axum `/rtp` 路由、fetch_fcc_burst、stream_multicast_udp_with_fcc）与 `[fcc]` 配置节 |
| 2026-09-05 | P2：新增只读 `GET /api/config`（生效配置摘要 + wired 接线状态标记）；`PUT /api/settings` 支持 `watchdog:{...}` 进程内在线调整（不持久化，重启回退 config.toml）；控制台「设置」页新增看门狗编辑表单与“生效配置摘要（只读）”面板 |
| 2026-09-06 | P3-T1：`[failover]` 熔断/切源防抖参数在线可调（FailoverOrchestrator 改共享 `Arc<RwLock<FailoverConfig>>` + `refresh_breaker_params` 刷新存量熔断器）；`PUT /api/settings` 支持 `failover:{...}`；控制台新增“熔断与切源防抖”表单 |
| 2026-09-06 | P3-T2：日志级别在线切换——自研进程内动态级别过滤器 `web_api/log_filter.rs`（`Arc<AtomicU8>` + 实现 `tracing_subscriber::layer::Filter`，无 tracing reload 类型），init_tracing 用 registry 装配并以该过滤器替代 EnvFilter；`PUT /api/settings` 支持 `logging:{level}`；设置页新增日志级别下拉；格式/输出目标仍启动定型。说明：初版曾误用 `tracing reload` 方案（先后因不存在的 `reload` cargo feature、axum Handler/Send 约束失败），已整体改为动态过滤器方案（commit `9a934ad` 修 feature，`a9d364e` 落定动态过滤器方案） |
| 2026-09-06 | P4-B1：配置文件整文件管理——`GET/PUT /api/config/file`（整文件读写，`Settings::parse` 校验失败 400 不落盘）、`GET /api/config/file/backups`、`POST /api/config/file/restore`、`POST /api/config/file/default`（`EXAMPLE_CONFIG` 内嵌示例模板）；写前自动备份剪 5、原子写；AppState 携带启动固定 `config_path`；设置页新增「配置文件管理」面板（查看/编辑/下载/备份恢复/恢复默认），保存需重启生效（commit `cdf03a7` / `394b347`；`95d11f9` 修复 lib-test 使 CI `--all-targets` 首次全绿） |
| 2026-09-06 | P5-A1：设置页「服务器/网络参数」结构化表单——`GET/PUT /api/config/file/fields`（白名单 server/network 键 + 范围校验；节感知文本替换保留注释/其它节；经 `Settings::parse` 校验 + 备份 + 原子写；**写文件需重启生效**，区别于 watchdog/failover/logging 的进程内即时调整）；未接线键 igmp_version/igmp_join_delay_ms/auto_fallback 不开放 |
| 2026-09-06 | P5-A2：组播接口下拉——新增只读 `GET /api/network/interfaces`（`web_api/net_ifaces.rs`，Linux sysfs `/sys/class/net`：name/up/loopback/multicast/kind；非 Linux 空列表 + platform 标记）；`PUT /api/config/file/fields` 的 `multicast_interface` 非空时校验接口存在于本机（不存在 400，把"填错→重启失败"前移到保存时）；设置页组播接口改 datalist 下拉（本机接口 + up/类型徽标，含空=不修改与手输兜底） |
| 2026-09-06 | P5-A3：组播接口控件 datalist → 原生 `<select>`（`console_page.rs`）——修 iStoreOS 实测"下拉只显示已配置接口、需手输字母才联想其余"问题；点击即列出全部本机接口（up/mcast/类型提示），首项「（默认 / 不修改）」空值；配置旧值不在当前枚举时也保留可选（`ensureNetIfaceOption`，保存时后端校验存在性）；`netIfaceSet` 统一回填，`loadNetIfaces`/`loadNetFields`/`saveNetFields` 适配（commit `db3586c`） |
| 2026-09-06 | 控制台播放器两处修复（`console_page.rs`，不改播放逻辑）：①"▶ 播放"要点两次——`renderChannels` 每次 diag 刷新重建 `#chBody`，若重建落在 mousedown/mouseup 之间浏览器不派发 click（目标节点已销毁）→ 播放改 `#chBody` 一次性委托：主键 `pointerdown` 即开弹窗（键盘 Enter/Space 的 click `detail===0` 保留），移除逐行 click 绑定，`openPlayerModal` 不动；②MSE 报错曾显示 "[object Object]"——mpegts 错误载荷为 `{code, msg/message,…}` 非 Error，`String(e)` 掩盖真实原因 → 提取 code/msg/message 展示并 `console.error` 全量，初始化失败路径同加固（commit `7476841`） |
| 2026-09-06 | 前端 `/rtp` 流分帧修复（`core_network/splice_server.rs`，commit `e35ff7d`）：控制台 MSE 播组播报 `HttpStatusCodeInvalid/'Not Found'` 而本机 curl 同 URL 200 出流——原流响应 `Connection: keep-alive` 且无 Content-Length/Transfer-Encoding，RFC 7230 §3.3.3 仅允许"服务器关连接"式无分帧体，浏览器 fetch/MediaSource 拒绝该形态（curl/VLC 能容忍）→ 改 `Connection: close` 使 TS 体为合法 close-delimited（splice 零拷贝输出不变）；另对绝对形式请求目标（代理发送 `GET http://host/rtp/…`）先归一化路径再判 `/rtp`，避免落入 axum 404（axum 无 /rtp 路由）。溯源：`4388087` 将 active 组播由 axum `/stream/:id`（hyper 标准流）改为前端 `/rtp/<ip:port>` 后暴露此问题 |
| 2026-09-06 | MSE 404 诊断增强（commit `51a4d52`，不动播放逻辑）：控制台 `msePlay` 报错时 `console.error` 打出实际请求 URL + 每个 play 世代发一次主线程 HEAD 探针对比状态；前端服务器对"未被识别为 /rtp 却含 /rtp"的请求行打 warn（绝对形式/异常目标会隧道到 axum 404），用于在引擎日志中直接确认浏览器请求形态 |
| 2026-09-06 | 控制台组播播放改回 `/stream/:id`（`console_page.rs`，commit `4486a53`）：`4388087` 将 active 组播由 axum `/stream/:id`（hyper 标准流，浏览器可播）改为前端 `/rtp/<ip:port>`（close-delimited 裸 TS，浏览器 fetch/MediaSource 报 404 而 curl/VLC 正常）后控制台 web 播放回归——恢复 active 源走 `/stream/:id`（浏览器已验证路径），备份源仍走前端 `/rtp/`（302/promote 语义不变）；代价：active 控制台测试播放不再登记进前端 ChannelRegistry，`/status` 不显示（4388087 的对立取舍）；前端 `/rtp` close-delimited 分帧与绝对形式归一化保留 |
| 2026-09-06 | 多播播放仍走 `/rtp` + 前端宽松分类（commit `dd8fc2b`，反向修正 `4486a53`）：用户明确要求浏览器**必须**走前端 `/rtp/<ip:port>` 以便 `/status`（ChannelRegistry）抓到测试播放，故控制台恢复恒用 `/rtp`；前端 `/rtp` 分类改为"规范化请求目标中任意位置含 `/rtp/` 即按流处理"（origin-form/绝对形式/带前缀均不再落 axum 404），并保留 close-delimited 分帧与 `unclassified /rtp-looking` warn 诊断 |
| 2026-09-06 | `/live/` 流别名（commit `4cea01e`）：真机 1eb70e3 仍 MSE 404、而 curl/另一 LAN 客户端 `/rtp` 200 出流 → 判定为浏览器环境对含 `/rtp/` 的 fetch 拦截。前端新增 `/live/<ip:port>` 别名（与 `/rtp/<ip:port>` 同一 `handle_rtp_subscribe`：`registry.subscribe`+splice，`/status`/watchdog 不变）；控制台 rtp 播放改用 `/live/`，外部播放器仍用 `/rtp/`。若 `/live/` 仍 404 则非路径型拦截，转浏览器环境排查 |
| 2026-09-07 | 播放修复系列收口（`6116300` 起，用户主导）：控制台在 `/rtp` 与 `/live/` 间反复（`4239655`/`8fefb66`/`4c1d77f`）并加诊断日志（`bb72560`/`346a445`）后，`6116300` 恢复 axum 侧 `/rtp/*addr` fallback（`rtp_proxy_fallback`，绝对形式等漏分类请求可播）——但该路径自建 UDP socket 直发、**不登记 ChannelRegistry → /status 仍无记录** |
| 2026-09-07 | 局域网播放上 `/status` P1（commit `2152c23`，`core_network/splice_server.rs`）：front 隧道改为注入转发头——`X-Omni-Peer: <真实客户端 ip:port>` + 非 `/ws` 时 `Connection: close`（首行后按 `\r\n` 切分注入，保留已读多读字节顺序）；每隧道响应即关闭 → 浏览器每请求新建连接 → 每条请求都成为该连接首个请求 → `/rtp/` `/live/` 必被 front 分类登记（真实 peer）；`/ws` 升级请求保持 raw relay 不断连。控制台 MSE 404 诊断期的每请求 INFO 日志降级为 debug |
| 2026-09-07 | 局域网播放上 `/status` P2（commit `433f3c1`，`web_api/handlers.rs` + `main.rs`）：axum 侧两条组播路径（`/rtp/*addr` fallback 与 `/stream/:id` rtp 分支）不再自建 socket 直发，改走共享 front ChannelRegistry——`request_peer`（`X-Omni-Peer` 头 → ConnectInfo 兜底，main 启用 `into_make_service_with_connect_info`）；`multicast_admission_response`（与 front 同语义：unmanaged/active 放行、backup follow 提升或 302/503）；`registry_multicast_body`（`spawn_blocking` 阻塞 subscribe → poll 驱动读订阅管道 → 有界 mpsc → `Body::from_stream`；Subscription drop 自动退订）。移除 web_api 内 `igmp::create_multicast_socket`/`stream_multicast_udp`，补 `libc` 依赖。效果：无论请求落 front 还是 axum，播放都登记 `/status`/看门狗/可踢断，客户端列为真实电脑 IP |
| 2026-09-07 | `/status` 客户端仍显示 127.0.0.1（真机回报）：P2 记录出现但 peer=127.0.0.1 → 订阅在 axum 侧注册且走 ConnectInfo 兜底 = 流请求到达 axum 时未带 `X-Omni-Peer`（= 该请求不是其 TCP 连接的首个请求，浏览器仍复用了"已移交 axum 的 keep-alive 连接"，P1 注入的 `Connection: close` 与浏览器自带 `Connection: keep-alive` 并存时未可靠关连接）。路线 A（commit `b6fc111`）：front 改为**读完整个请求头（`\r\n\r\n`）**再分类/转发（`read_request_head` 读至头结束）；隧道重写头时**剔除客户端自带 `Connection:` 行、仅注入单个 `Connection: close`**（`rewritten_head`，配合 `X-Omni-Peer`），保证 hyper 确定性关连接 → 浏览器每请求新建连接 → `/rtp` `/live` 必由 front 分类（真实 peer）；WS 升级用 `Upgrade: websocket` 头 + `/ws` 目标判定、不注入 close；axum `registry_multicast_body` 注册成功补 INFO 日志（可区分 front/axum 路径与登记 peer）。commit `b6fc111` |
| 2026-09-07 | 前端页面结构重构：`/console`（2197 行）与 `/status`（966 行）的巨型内嵌原始字符串拆为 `web_api/assets/{console,status}/` 真实 html/css/js 源文件，经 rust-embed（此前声明未使用）编译期内嵌；新增 `GET /assets/*path`（`web_assets.rs`，补 Content-Type、no-store）；删除 `console_page.rs`/`status_page.rs`。console 的 tab 改为 URL hash 状态（`#overview`/`#channels`/`#import`/`#settings`）——刷新/复制链接可恢复原 tab、不产生历史条目；`renderOverview`/`renderChannels` 增加当前 pane 可见性守卫，隐藏视图不再每轮重建 DOM、仅激活时懒加载（切回总览即时刷新）。CSS/JS 与原来逐字节一致（渲染零偏差）；跨页共享主题归一化另立任务（需真机视觉验证后落地） |
| 2026-09-07 | 控制台设置页排版（commit `b5e5d93`）：把「服务器 / 网络参数」面板移到「设置」页最前，便于首次部署先确认绑定地址/端口、组播 TTL/入接口与容量上限；纯 HTML 面板搬移（`web_api/assets/console/index.html`），控件 id 不变、div 配平、未动 JS |
| 2026-09-07 | console.js 按视图拆分（方向 A）：单体 `assets/console/console.js`（~1600 行）按职责切成 `web_api/ui/console/` 9 个源码分片（`00_core`/`01_channels`/`02_settings`/`03_netconfig`/`04_configfile`/`05_import`/`06_refresh`/`07_player`/`08_boot`），由 `web_assets.rs` 以 `concat!(include_str!(…))` 编译期拼回同一个 `/assets/console/console.js`——运行时仍单文件、行为零变化（分片拼回与原文件全等 + 拼装后 `node --check` 通过）；`index.html`/CSS 不动，/status 本次未拆 |
| 2026-09-07 | M3U 导入并入频道管理（弹窗 + 本地文件）：移除独立「M3U 导入」tab 与 `#pane-import`，旧 `#import` 深链别名到 `#channels`；「频道管理」工具栏与空态新增「导入 M3U」按钮，弹窗内支持 ①URL 拉取 ②本地 `.m3u/.m3u8` 文件 ③粘贴内容 三种来源。本地文件由浏览器 `FileReader` 按 UTF-8 读取（≤8 MB，非 UTF-8 乱码提示）后**复用现有 `POST /api/import/m3u`，后端零改动**；导入成功即刷新频道列表。`index.html` + `ui/console/00_core`/`01_channels`/`05_import` 分片更新 |
