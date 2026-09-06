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

### 分层职责

| 层级 | 目录 | 职责 |
|------|------|------|
| **主入口** | `src/` | 程序启动、CLI 解析、日志初始化、组件组装 |
| **核心网络层** | `core_network/` | IGMP 组播管理、splice() 零拷贝转发、频道注册、流控策略 |
| **QoS 引擎** | `qos_engine/` | RTP Jitter Buffer、FEC 前向纠错、FCC 快速切台 |
| **核心业务层** | `core_logic/` | 频道管理、EPG 匹配、时移、回看、故障转移、数据库 |
| **Web API 层** | `web_api/` | Axum REST API、WebSocket 控制台、M3U 导出、状态页 |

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
│   │   ├── igmp.rs       # IGMP v2/v3 组播管理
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
├── qos_engine/            # QoS 引擎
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
│   │   ├── status_page.rs   # GET /status 独立页
│   │   ├── console_page.rs  # GET /console 内置控制台
│   │   ├── config.rs
│   │   └── error.rs
│   └── Cargo.toml
├── frontend/              # Vue 3 前端 (嵌入二进制)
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

### 配置热重载

`config_hot_reload.rs` 监控配置文件变更，自动重新加载并验证，无需重启服务。

### 数据库迁移

`database.rs` 使用内联 `sqlx::query()` 迁移（所有 `CREATE TABLE IF NOT EXISTS` 直接写在 `run_migrations()` 中，无独立 migrations 目录）。启动时自动建表：`logical_channels`、`physical_streams`、`epg_cache`、`timeshift_records`、`settings`。字段增量通过 `ALTER TABLE` 动态添加（见 `database.rs` 源码）。

### IGMP 组播管理

`igmp.rs` 使用原生 `libc` socket（绕过 socket2 的封装），直接调用 `IP_ADD_MEMBERSHIP` / `IP_DROP_MEMBERSHIP`。

### 零拷贝转发

`splice.rs` 当前为用户态转发（通过 `nix::uio::splice()`，真正的内核 splice() 待实现）。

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

### 任务管理流程

1. **先规划**: 将计划写入 `tasks/todo.md`，使用可复选清单
2. **验证计划**: 实现前先 check-in 确认
3. **减少介入**: 每完成一项就打勾
4. **日报检查**: 每条标注提供结果汇总
5. **记录改进**: 在 `tasks/todo.md` 末尾添加 review 小节
6. **汲取教训**: 总结的经验添加到 `tasks/lessons.md`

### 已完成任务记录

#### tasks/todo.md 当前内容

##### 任务一：连接状态观测页 (Connection Status Page)

> 已与用户确认方案：独立静态页 `GET /status` + REST 聚合接口 `GET /api/diag`，
> 页面每 2s 轮询刷新。

**任务清单**：

- [x] 1. `core_network/src/channel.rs`：订阅 peer + 逐频道统计 + `RegistrySnapshot`/`ChannelSnapshot`/`SubscriberInfo`
- [x] 2. `core_network/src/splice_server.rs`：`subscribe(peer)`；`start_front_server` 返回 registry Arc
- [x] 3. `core_logic/src/channel_manager.rs`：熔断器/源健康状态快照 `status_snapshot`
- [x] 4. `web_api/src/state.rs`：AppState 增加 streaming_registry / ws_connections / public_addr
- [x] 5. `web_api/src/ws_console.rs`：控制台连接计数
- [x] 6. `web_api/handlers.rs` + `routes.rs`：`GET /api/diag` 聚合 JSON
- [x] 7. `web_api/src/status_page.rs`：独立静态 HTML 页 + `GET /status` 路由
- [x] 8. `src/main.rs`：registry/public_addr 组装进 AppState
- [x] 9. 提交推送 main → CI 验证（E0382 已修复 81ec45b）

**Review**：首次 CI（release build amd64）报 1 处编译错误 E0382（ws_console 中 Arc<AppState> 移入 inner 后再次使用）→ 已 clone 修复并推送 81ec45b。

---

##### 任务二：同频道源串行化 (One active multicast source per channel)

> 问题：客户端直连 `/rtp/<ip:port>`，频道含多源候选时播放器会并发拉全部源，
> 每路都是全量组播流 → 多用户时资源占用成倍放大。
> 已确认方案：后端强制 join 准入——同一逻辑频道同一时刻只允许 join 其 active 源；
> 请求 backup 源一律 302 重定向到当前 active 源（无组播 active 则 503）。

**任务清单**：

- [x] 1. `core_network/src/policy.rs`（新增）：`SourcePolicy` 准入表、`parse_multicast_addr`、`Admission`、`PolicyChannel`、重定向/拒绝计数
- [x] 2. `core_network/src/splice_server.rs`：`/rtp/` join 前准入检查，backup 源 302 重定向 / 503
- [x] 3. `src/main.rs`：创建共享 SourcePolicy，分别传入 front server 与 AppState
- [x] 4. `web_api/src/state.rs`：AppState.source_policy；启动载入频道后重建策略；`refresh_policy()`
- [x] 5. `web_api/src/handlers.rs`：M3U 导入/切源成功后刷新策略；`/api/diag` 增加 policy 统计
- [x] 6. `web_api/src/status_page.rs`：计数器行展示同频道源重定向 / 无源目标拒绝
- [x] 7. 提交推送 main → CI 验证

---

##### 任务三：M3U 导入聚合 + /console 控制台

> 让引擎"认识频道"（DB 存在逻辑频道+多源），policy 同频道准入才能生效。
> 用户已确认：M3U 同名多 URL 聚合成多源频道；控制台载体=引擎内置 /console 独立页。

**任务清单**：

- [x] 1. `handlers.rs` 导入重构：`run_m3u_import` 按 tvg-id→tvg-name→名称聚合同名多行 URL 为一个逻辑频道多源
- [x] 2. 新增 `DELETE /api/channels/:id`（DB + 内存 + policy 同步删除）
- [x] 3. 新增 `GET /console` 引擎内置独立控制台页（`web_api/src/console_page.rs`）
- [x] 4. 路由与模块注册（routes.rs / lib.rs）
- [x] 5. 提交推送 main → CI 验证

---

##### 任务四：频道管理播放器 + mpegts.js 集成

> 用户已确认方案：使用 CGG888/mpegts.js fork (`@rtp2httpd/mpegts.js`) 实现浏览器内 MSE 播放组播流。
> 播放器 Modal 样式照搬 `frontend/demo.html` 的弹出方案，mpegts.js 通过 jsDelivr CDN 加载。
> 播放默认打开当前 active 源，Modal 内支持源切换。

**任务清单**：

- [x] 1. `web_api/src/console_page.rs`：Player Modal CSS 样式（全屏遮罩 + 860px 圆角面板 + 16:9 视频区）
- [x] 2. `web_api/src/console_page.rs`：Player Modal HTML 元素（遮罩 + 视频 + 源选择下拉 + URL 栏）
- [x] 3. `web_api/src/console_page.rs`：JS 播放函数（loadMpegts / openPlayerModal / startPlay / switchToSrc / closePlayerModal）
- [x] 4. `web_api/src/console_page.rs`：频道行 `.chan-ops` 增加 ▶ 播放按钮
- [x] 5. CDN 使用 `https://cdn.jsdelivr.net/npm/@rtp2httpd/mpegts.js@3.1.2/dist/mpegts.esm.js`
- [x] 6. 提交推送 main → CI 验证（commit 76e15f1）

**mpegts.js 关键 API（@rtp2httpd/mpegts.js v3.1.2）**：

```js
import { createPlayer, isSupported } from "@rtp2httpd/mpegts.js";
// 创建实例
const player = createPlayer(videoElement, config);
// 加载流
player.loadSegments([{ url: "http://example.com/live/stream.ts" }]);
videoElement.play();
// 切换源：再次调用 loadSegments 即可
player.loadSegments([{ url: "http://example.com/live/stream2.ts" }]);
// 销毁
if (player.unload) player.unload();
if (player.destroy) player.destroy();
```

#### tasks/lessons.md 当前内容

> lessons.md 仍保持模板格式（无实际教训条目），格式规范如下：

```markdown
# 项目经验积累

## [日期] <类型>

**问题描述**：
**根因分析**：
**教训**：
**预防措施**：
```

**类型标签**：`编译错误` | `逻辑 Bug` | `架构设计` | `CI 问题` | `性能问题` | `安全漏洞`

---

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
| 修改前端 | 在 `frontend/` 目录修改 Vue 组件，构建后使用 `rust-embed` 自动嵌入 |

---

## REST API 路由清单

### 状态与诊断

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/health` | 健康检查，返回 version |
| GET | `/api/status` | 服务器状态（uptime、channel_count） |
| GET | `/api/diag` | 聚合诊断（streaming、db、policy、channels） |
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
| GET | `/stream/:id` | HTTP 拉流（通过 DB 查频道） |
| GET | `/rtp/*addr` | 直接 RTP 代理（无需 DB，格式 `/rtp/IP:PORT?fcc=host:port`） |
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
| GET | `/api/settings` | 获取当前运行时开关（见下方） |
| PUT | `/api/settings` | 更新运行时开关（JSON body） |

**运行时开关**（存储于 SQLite `settings` 表，重启后持久化）：

| 键 | 说明 |
|----|------|
| `source_policy_enabled` | 同频道源准入策略（true=启用，false=关闭） |
| `import_group_enabled` | M3U 导入时是否按 tvg-id/name 聚合同名多 URL |
| `source_follow_enabled` | Follow 模式：客户端直连 backup 源是否提升为 active 源 |

### 前端页面

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/console` | 内置管理控制台（频道管理 + M3U 导入） |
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

完整配置节参考 `config.toml.example`，共 10 个 section：

| Section | 关键配置项 | 说明 |
|---------|-----------|------|
| `[server]` | `bind_address`、`port`、`security` | 服务绑定地址，默认 `0.0.0.0:8080` |
| `[network]` | `multicast_ttl`、`multicast_interface`、`igmp_version`、`igmp_join/leave_delay_ms` | IGMP 组播配置 |
| `[network.igmp]` | `auto_fallback` | v3 失败自动回退 v2 |
| `[splice]` | `pipe_capacity_kb`、`write_buffer_size_kb` | splice() 零拷贝参数 |
| `[qos]` | `jitter_buffer_max`、`fec_enabled`、`fec_matrix_rows/cols` | Jitter Buffer + FEC |
| `[fcc]` | `fcc_enabled`、`fcc_buffer_size_mb`、`default_fcc_server` | 快速切台 GOP 缓存 |
| `[timeshift]` | `default_mode`（http_template / rtsp_bridge / local_rolling） | 时移回看模式 |
| `[failover]` | `circuit_breaker_max_failures`、`switch_cooldown_ms` | 多源故障转移熔断 |
| `[database]` | `backend`（仅 sqlite）、`path`、`max_connections` | SQLite 路径及连接池 |
| `[logging]` | `level`、`format`（json/full）、`dir`（None=stderr） | 日志配置 |

**注意**: `[database] backend` 当前仅支持 `sqlite`，其他值启动时直接报错。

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
