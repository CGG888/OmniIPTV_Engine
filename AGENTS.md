# OmniIPTV Engine - Agent 指令

## 构建与测试

> **重要**: 本项目**禁止在本地进行任何构建**。所有构建必须通过 GitHub Actions 完成。

```powershell
# 仅限代码修改和提交
# 禁止运行 cargo build / cargo check / cargo test 等任何构建命令

# 修改代码 → 提交 git → 推送到 GitHub → GitHub Actions 自动构建
git add .
git commit -m "type: description"
git push github main
```

## 架构

- **核心网络层**: `core_network/` - IGMP 组播管理、splice() 零拷贝转发
- **QoS 引擎**: `qos_engine/` - Jitter Buffer、FEC 前向纠错、FCC 快速切台
- **核心业务层**: `core_logic/` - 频道管理、EPG 匹配、时移、回看、故障转移
- **Web API 层**: `web_api/` - Axum REST API、WebSocket 控制台、M3U 导出
- **前端**: `frontend/` - Vue 3 + Vite + TypeScript + TailwindCSS
- **主二进制**: `src/` - 程序入口，组装各层组件

## 关键约定

- **Workspace 结构**: 根目录 `Cargo.toml` 定义 workspace，各子 crate 独立 Cargo.toml
- **版本管理**: 版本在 `[workspace.package]` 统一管理，子 crate 使用 `version.workspace = true`
- **静态链接**: 使用 `cargo-zigbuild` + musl 目标交叉编译为纯静态二进制
- **跨平台代码**: `core_network` 使用 `#[cfg(unix)]` 处理 Linux-only 代码（IGMP/splice）
- **前端嵌入**: 使用 `rust-embed` 将 Vue 前端编译产物嵌入二进制

## 重要模式

- **配置热重载**: `config_hot_reload.rs` 监控配置文件变更自动生效
- **数据库迁移**: `database.rs` 使用 sqlx 进行自动迁移
- **IGMP 组播**: `igmp.rs` 使用原生 libc socket（绕过 socket2）
- **零拷贝转发**: `splice.rs` 当前为用户态转发（真正的 splice() 待实现）
- **日志追踪**: 使用 `tracing` + `tracing-subscriber` + `tracing-appender`

## 常见任务

**修改依赖版本**: 编辑根 `Cargo.toml` 的 `[workspace.dependencies]`，子 crate 自动引用

**添加新 crate**: 在 workspace `members` 数组中添加路径，并创建对应的 `Cargo.toml`

**修改 Web API**: 在 `web_api/src/routes.rs` 添加路由，`web_api/src/handlers.rs` 添加处理函数

**修改前端**: 在 `frontend/` 目录修改 Vue 组件，构建后使用 `rust-embed` 自动嵌入

## 工作流编排 (Workflow Orchestration)

### 1. 计划节点模式 (Plan Node Default)
- 任何复杂任务（3+ 步骤）先进入计划模式
- 一旦发现偏离，立即停止并重新规划，避免硬做
- 验证后也要使用计划模式，不要直接干活
- **先写规格，再写代码**

### 2. 子代理策略 (Subagent Strategy)
- 优先使用子代理处理复杂的大面积改动
- 如需重构或新功能探索，完全委托给子代理
- 分配任务时通常通过子代理投喂上下文
- **每个子代理只专注一件事 (One task per subagent)**

### 3. 自我改进循环 (Self-Improvement Loop)
- 用户任何一次反馈，都将模式记录到 `tasks/lessons.md`
- 写反馈要简洁，防止重复犯错
- 积累 lessons，直到了然于胸
- **每次会话开始时首先复习项目的 lessons**

### 4. 完成前验证 (Verification Before Done)
- 每次验证意味着能够确保任务真正完成
- 需要时对比修复前后的行为差异
- **如果剩余任务是"工程师准备完毕"，就完成了**
- 进行测试、错误日志展示确认准确性

### 5. 要求优雅 (Demand Elegance)
- 做任何改动时停顿思考，用户是否有更优雅的方式
- 不要 hacky - 如果知道路线，一心中就实现优雅版本
- **考虑不必要的复杂性和技术债务**
- 每次提交前都要审视自己的代码

### 6. 自主 Bug 修复 (Autonomous Bug Fixing)
- 收到 bug 直接修复，不需要用户额外授权
- 指出日志对应失败测试，然后解释
- 用户决定如何处理失败的测试
- **自动修复失败的 CI 测试**

## 任务管理 (Task Management)

1. **先规划**：将计划写入 `tasks/todo.md`，使用可复选清单
2. **验证计划**：实现前先 check-in 确认
3. **减少介入**：每完成一项就打勾
4. **日报检查**：每条标注提供结果汇总
5. **记录改进**：在 `tasks/todo.md` 末尾添加 review 小节
6. **汲取教训**：总结的经验添加到 `tasks/lessons.md`

## 核心原则 (Core Principles)

- **保持简单**：每一步操作尽量简单，只影响最小范围
- **像 Senior Developer**：复杂业务逻辑，遇到错误及时修正，接近高级开发者的标准
- **最小影响**：只改必要改动，聚焦修复 bug
- **跨平台注意**: 核心网络代码仅支持 Linux，Windows 构建会失败（这是预期行为）

## 禁止事项

- **禁止在本地进行任何构建**（包括 cargo build / check / test / run 等）
- **每次修改完代码，必须主动提交 git 并推送到 GitHub**
- **提交 git 每次都是到 main 分支**
- **commit 使用英文**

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

## 变更管理

### PR 格式
```
## 描述
<简要说明本次变更>

## 变更内容
- <变更点1>
- <变更点2>

## 测试情况
- [ ] CI 构建成功（GitHub Actions）
- [ ] 二进制静态链接验证通过
```

## 自动化构建 (CI/CD)

- **触发条件**: push 到 main 分支 或 打 tag (v*)
- **构建目标**: `x86_64-unknown-linux-musl` (amd64)
- **构建工具**: `cargo-zigbuild` + Zig 作为交叉编译器
- **产物**: `omniiptv-engine-<version>-openwrt-amd64.tar.gz`
- **Artifact 下载**: GitHub Actions 运行页面

## 沟通与代码规范

- **沟通语言**: 始终使用简体中文回复，包括分析过程，直接给出代码或方案，不要寒暄
- **代码注解**: 使用英文
## 代码规范
- 修改代码前先读取相关文件
- 不确定时先提问，不要猜测
- 每次只做最小必要修改
