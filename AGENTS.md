# OmniIPTV Engine — Agent 指令

> **定位：本文件只写规则与红线，不写现状细节、API 表或历史记录。**
> 现状/开发细节见 `tasks/docs/开发参考.md`（仅本机）；配置接线真值见 `docs/配置文件与已实现功能对照分析报告.md`（仅本机）；变更历史见 `tasks/changelog/YYYY-MM-DD.md`（仅本机）与 git log。

## 0. 铁律

1. **构建门禁**：WSL 优先，CI 兜底；禁止 Windows 原生跑 `cargo build/check/test`；WSL1 限并发 `CARGO_BUILD_JOBS=4`。
2. 每次改动必须 commit 并 push 到 `main`（英文 commit）。
3. 沟通用简体中文；代码注释用英文。
4. 动手前先读相关文件；不确定先问，不猜测。
5. 不得把“库代码/仅解析配置”说成“已接线”，判断以对照报告为准。

## 1. 项目速览

Rust IPTV 智能网关（组播→HTTP，splice 半零拷贝）；现役 Web UI 为内嵌 `/console` `/status`。EPG、台标、运营商数据、时移 seek、QoS 已接线；时移三模 Router、华为 FCC、本地 GOP 快刷未接线。构建/部署/许可见 `README.md`。

## 2. 文档地图

| 文档 | 用途 |
|---|---|
| `AGENTS.md` | 规则 / 红线 |
| `tasks/docs/开发参考.md`（仅本机） | 开发权威：工作区/API/config/CLI/前后端改法 |
| `docs/配置文件与已实现功能对照分析报告.md`（仅本机） | 逐配置键接线真值 |
| `tasks/todo/YYYY-MM-DD.md`（仅本机） | 当日任务清单与 Review |
| `tasks/ledger/YYYY-MM-DD.md`（仅本机） | 当日活跃任务台账 |
| `tasks/changelog/YYYY-MM-DD.md`（仅本机） | 当日变更日志（唯一 changelog 落点） |
| `tasks/lessons/YYYY-MM-DD.md`（仅本机） | 当日经验与教训 |
| `README.md` | 面向使用者：构建/部署/安装/许可 |

## 3. 代码地图

| 改动 | 位置 |
|---|---|
| 后端 API/路由/逻辑 | `web_api/src/`（routes.rs / handlers.rs / state.rs …） |
| 控制台 UI | `web_api/assets/console/index.html` + `console.css`；JS 分片在 `web_api/ui/console/`，`web_assets.rs` 编译期拼接 |
| 状态页 | `web_api/assets/status/` |
| 依赖/版本 | 根 `Cargo.toml`（workspace） |
| 改动/教训记录 | `tasks/{todo,changelog,lessons}/YYYY-MM-DD.md`（不写入本文件） |

> `web_api/assets/common/` 共享主题归一化未落地；`frontend/` 未嵌入二进制。

## 4. 工作流

- 任务 ≥3 步：在当日 `tasks/todo/YYYY-MM-DD.md` 建清单并挂 goal 自动续跑；仅在需用户决策时停下（验收、推送、方案取舍、破坏性操作），阻塞连续 3 轮才收尾。
- 规则自锚定：实施前/commit 前/push 前/收尾整读本文件；长会话或上下文过半时重读 §4–§6；每次自检当日 todo/ledger 是否同步、有无答应未落实项。
- 长等待（门禁/构建/回归）放后台任务，完成后由通知注入；禁止长时间阻塞等待。
- 大改动/独立研究交 subagent；完成前给“改前 vs 改后”证据；拒绝 hacky，最小必要修改。
- 收到 bug 即修；CI 失败先自动修复，复杂再上报。
- 收尾盘点后台任务，不得遗留运行中的 watcher/轮询/子任务。

## 5. 任务与日志文档（按日分文件）

- **通用规则**：四类文档各用独立目录，文件名 `YYYY-MM-DD.md`（本地日期）；当日文件不存在则创建，存在则追加；**不修改历史日期文件**；文件末尾维护 `> 最后更新：YYYY-MM-DD HH:MM`。
- `tasks/todo/YYYY-MM-DD.md`：结构为背景 → `## 任务清单`（`- [ ] n. [模块]：…`）→ `## Review`（`YYYY-MM-DD HH:MM: 备注 (commit …)`）；完成一项立即勾选并记 commit；任务跨天未完成则延续登记到次日文件。
- `tasks/ledger/YYYY-MM-DD.md`：当日活跃任务台账（任务、状态、负责人/阻塞）；任务登记时写入，收尾验证后标记完成/移出；跨天延续至当日文件。
- `tasks/changelog/YYYY-MM-DD.md`：每次变更追加一条（时间、摘要、涉及文件、commit、类型）；作为唯一 changelog 落点，不再写回旧单文件。
- `tasks/lessons/YYYY-MM-DD.md`：用户反馈/教训按“问题 / 根因 / 教训 / 预防 + `**commit**`”追加；同一天可多条。
- 旧单文件（`tasks/todo.md`、`tasks/docs/文档更新日志.md`、`tasks/docs/任务台账.md`、`tasks/docs/经验与教训.md`）保留只读归档，不再追加新内容；新增记录一律写入对应日期目录。

## 6. 提交与分支

- 提交：`<type>: <subject>` + 要点正文，英文；版本号在根 `Cargo.toml`。
- 分支/远端：恒推 `main` → `github`（CGG888/OmniIPTV_Engine）；禁止推 `origin`；禁止 token/密码入库或写入 remote URL，用 credential helper。
- 推送分级门禁：
  - 纯文档 → 免门禁/验收，可直接推；
  - 工具改动（不进产物路径）→ `sync → cargo check`，不出包、免实体机验收；
  - 文档+代码/纯代码 → `sync → check → test` + 实体机验收。
  - 由 `.githooks/pre-push` fail-closed 强制；验收在 DSH「WSL 门禁」面板；`--no-verify` 仅明知后果时用。
- CI/发版：`ci.yml` 在 push main（忽略纯文档）/workflow_call/dispatch 运行，托管 `ubuntu-latest`；`release.yml` 仅 tag/手动 dispatch，无 gate job；push 后读 check/test 结论（`/gh-log?sha=`），红则当轮修。已废弃的 CI 自查技能不再使用。
- 发版产物红线：不依赖 Actions artifact 存储；采用 draft release + 直传 Release 资产 + 按 id `PATCH draft=false`；禁止改回 `softprops/action-gh-release`。
- 失败排查：用 WSL 面板 `/gh-log` 拉取运行日志，修复后重打 tag；手工推送命令带仓库锚点 `git -C "<仓库根>"`。

## 7. 变更纪律

- 最小必要修改；行为/API 改动同步更新 `开发参考.md` 或对照报告。
- 引用路径必须指向已跟踪文件；仅本机文件标注“仅本机，不入库”；新增方案/计划类 md 放 `docs/`（本机，不提交）。
- **仅本机目录/文件白名单（禁止入库、禁止 `git add -f`）**：
  - 目录：`tasks/todo/`、`tasks/ledger/`、`tasks/changelog/`、`tasks/lessons/`、`docs/`；
  - 单文件：`tasks/docs/{开发参考,多运营商数据驱动方案,央视命名规范,对外播放入口符号化与统一入口方案（v1）,质量探测_第1轮状态与后续计划,EPG与台标统一标准}.md`；
  - `tasks/docs/` 仅 `使用参考.md`、`地区支持说明.md`、`回看客户端兼容矩阵.md` 入库。
  - 由 `.gitignore` + `.githooks/pre-commit` 双重拦截（新目录需同步加入忽略规则）。
- 修改 `.md` 后维护 `> 最后更新：YYYY-MM-DD HH:MM`。
- 本地编译门禁：`tools/dsh-wsl-agent/agent/wsl-agent.mjs` 监视 HEAD，执行 `sync → check → test → build <arch>`（按改动类型裁剪），阶段失败立即中断；参数与面板说明见 `tools/dsh-wsl-agent/README.md`。
- 插件红线：`/status` 现取不缓存、不逐行 fork git；慢接口走快路径+后台刷新；写操作先整体校验；重启等锁释放；带 token API 不走公共镜像；推送凭据仓库级、歧义 fail-closed、PAT 需 `workflow` scope；主动读 `feedback`；删除许可=提交已验收；验收仅限“改代码且门禁通过”的提交；推送 refspec 用 `HEAD:refs/heads/<分支名>`。

## 8. 常见陷阱

- 配置热重载未启动：改 `config.toml` 需重启。
- 接线状态以对照报告为准；未接线项勿当作已生效。
- 管理鉴权 `admin_token_mode`/`admin_token` 在 `[server]`；`[server.security]` 仅管 CORS/限流。
- 核心网络仅 Linux：Windows 原生编译失败属预期。

---

> 最后更新：2027-01-01 21:35
