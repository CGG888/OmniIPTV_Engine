# OmniIPTV Engine — Agent 指令

> **元规则：本文件只承载"规则与红线"，不承载现状事实、整表 API 或历史记录。**
> 现状事实 → `tasks/docs/开发参考.md`（仅本机，不入库）；逐键接线真值 → `docs/配置文件与已实现功能对照分析报告.md`（仅本机，不入库）；
> 历史与变更记录 → `tasks/docs/文档更新日志.md`（仅本机，不入库）+ git log。
> **任何向本文件追加 changelog / 整表 API / 现状快照的改动都应被拒。**

## 0. 铁律（违反即坏）

1. **构建门禁：本地 WSL 优先，CI 兜底（2026-09-12 起）**——本地编译/测试是**首选门禁**（见 §7「本地编译门禁」，经 `tools/dsh-wsl-agent/agent/wsl-agent.mjs` 走 WSL）；CI（GitHub Actions）只作二道门禁，仅 tag 与手动 dispatch 触发，以省额度。**禁止**在 Windows 原生环境直接跑 `cargo build/check/test`（Linux-only 代码在 Windows 编不过；WSL1 下必须限并发 `CARGO_BUILD_JOBS=4`）。
2. 每次改动必须 git commit 并 push 到 `main`（英文 commit，见 §6）。
3. 沟通用简体中文（含分析过程）；代码注释用英文。
4. 动手前先读相关文件；不确定先提问，不要猜测。
5. 不得把"库代码/仅解析配置"说成"已接线"——判断前先读对照报告，不靠记忆。

## 1. 项目速览（3 句）

Rust 编写的 IPTV 智能网关（组播→HTTP，splice 半零拷贝）。现役 Web UI 是编译期内嵌的 `/console` `/status`
独立页；`qos_engine`、时移三模、EPG 深度能力多为"库实现未接线"。面向使用者的构建/部署/许可见 `README.md`。

## 2. 文档地图（先读哪个）

| 文档 | 用途 | 何时读 |
|---|---|---|
| 本文件 | 规则 / 红线 | 每个会话开始 |
| `tasks/docs/开发参考.md`（仅本机，不入库） | 开发权威：工作区 / API 全清单 / config 结构 / CLI / 前后端改法 | 任何实现或改动 API/配置前 |
| `docs/配置文件与已实现功能对照分析报告.md`（仅本机，不入库） | 逐配置键"接线 or 仅解析"真值 | 涉及 config 键行为判断时必读 |
| `tasks/docs/文档更新日志.md`（仅本机，不入库） | 变更历史（唯一 changelog 落点） | 变更后追加 / 查证旧改动时 |
| `README.md` | 面向使用者：构建/部署/安装/许可 | 回答用户部署问题时 |
| `tasks/docs/任务台账.md`（仅本机，不入库） | 活跃任务台账（当前迭代） | 回答"现在在做什么"时 |
| `tasks/todo.md`（仅本机，不入库） | 任务追踪全文 / 历史流水 | 查历史任务时 |
| `tasks/docs/经验与教训.md`（仅本机，不入库） | 经验教训 | 用户反馈后记教训 / 防重复犯错 |

## 3. 代码地图速查（改哪看哪）

| 想改什么 | 去哪里 |
|---|---|
| 后端 API / 路由 / 逻辑 | `web_api/src/`（routes.rs / handlers.rs / state.rs …）；REST/config/CLI 权威见 `tasks/docs/开发参考.md` |
| 控制台 UI | `web_api/assets/console/index.html` + `console.css`；**JS 按视图分片**于 `web_api/ui/console/00_core…08_boot.js`，`web_assets.rs` 编译期 `concat!(include_str!)` 拼回 `/assets/console/console.js` |
| 状态页 | `web_api/assets/status/` |
| 依赖 / 版本 | 根 `Cargo.toml`（`[workspace.dependencies]` / `[workspace.package]` / members） |
| 改动与教训记录 | `tasks/todo.md` Review、`tasks/docs/经验与教训.md`、`tasks/docs/文档更新日志.md`（**绝不写进本文件**） |

> `web_api/assets/common/README.md`：共享主题归一化未落地。`frontend/`（Vue 3 骨架）未嵌入二进制，改动不进产物。

## 4. 工作流编排

- 计划节点：任务 ≥3 步 → 先在 `tasks/todo.md` 追加清单并 check-in（格式 §5）。
- **规则自锚定（AGENTS 重注入策略，防长会话遗忘）**：本文件由平台在"会话开始 / 文件变更"时注入，其余时刻以 agent **自读重锚**为准——任一级触发命中即执行一次重读（校验本文件 §4–§6 规则与 `tasks/todo.md` 最新勾选态），触发与成本档如下：
  1. **阶段边界（主触发，绑定 commit/push 保证执行）**：实施前、**每笔 commit 前**、push 前、CI 终态、收尾——此级**整读**本文件（≈8KB，含 §8 速记）；
  2. **量化兜底（低成本档）**：距上次自锚 ≥ **20 个消息回合**（大 diff/长日志等重输出回合按 10 计）或上下文用量达 **~50%**（至 ~75% 复读一次）时，**仅重读 §4–§6 区块，不整读**；
  3. **事件触发（立即，整读）**：用户提及 流程/AGENTS/文档/todo/台账/技能；用户转向方案或语义；每次 push 完成；每次 CI 终态通知到达；
  4. **自检闸门（每次自锚必做三问）**：① 当前处于哪个阶段边界；② todo 勾选/登记是否已即时同步（见 §5）；③ 有无"已答应未落实"项——发现偏差先纠正再前进；收尾仍存未勾项且无原因说明时**不得宣称完成**。
- **自动续跑（goal，2026-09-12 用户要求）**：**多步任务（≥3 步 / 需要连续多轮）一律先挂 goal 再动手**，
  然后按轮自动继续跟进（改 → 本地验证 → commit → 门禁 → 推送 → 收尾），**不等用户催**；
  只在**需要用户决策**的点停下来问：实体机验收结论、是否推送、方案取舍、破坏性操作；
  目标真正达成或**同一阻塞连续 3 轮**才回报收尾。单步小事不挂 goal（避免噪音）。
  长等待（盯门禁 / 等构建 / 跑全套回归）一律放**后台 job**（`run_in_background`）：**跑完由系统通知后再把结果注入对话**，
  期间继续推进别的步骤；**禁止**用 `job_output wait:true` 长时间占用一个回合 —— 用户看到的是"卡住"，而且他一发言等待就被打断
  （2026-09-13 用户明确要求："要跑长进程就直接后台等待，跑完了注入到对话框"）。
  只有"下一步动作依赖该结果"时才 `wait:true`，且给短超时（几十秒级），超时就先去做别的。
- 子代理：大面改动 / 独立研究交给 subagent，一个子代理只做一件事。
- 完成前验证：说清"改前 vs 改后"差异并给证据（结果 / 日志），别用口头结论。
- 要求优雅：拒绝 hacky；改动最小化，只改必要文件。
- 自主修 bug：收到即修；CI 失败先尝试自动修复，复杂则上报由用户定。
- **收尾必查后台任务**：每轮/任务收尾前盘点后台任务——仍相关的先收结果再结束；已无关的立即 job_kill；不得遗留运行中的 watcher/轮询/子任务（completed 属终态无需处理）。

## 5. 任务管理（tasks/*.md 增量规则）

- `tasks/todo.md`：每个新任务以顶级 `# 标题` 追加末尾；**不得修改/删除已有内容**。
  结构：背景 → `## 任务清单`（`- [ ] n. [模块]：…`）→ `## Review`（`YYYY-MM-DD HH:MM: 备注 (commit …)`）。
  每次 push 后补 commit hash。
- **清单勾选与登记即时化（防攒到收尾）**：每完成一个清单项**立即**勾选（`- [ ]`→`- [x]`）并在 Review/commit 备注该 commit；不得收尾统一补勾。任务登记时同步写入 `tasks/docs/任务台账.md`（活跃列表），收尾并验证后移出。收尾自检：仍存在未勾项且无原因说明时**不得宣称完成**，先补正。
- `tasks/docs/经验与教训.md`（仅本机，不入库；原 `tasks/lessons.md` 并入）：新条目追加到文末"## 使用说明"之前（模板保留在顶部）；格式 `## [日期] <类型>` + 问题描述 / 根因分析 / 教训 / 预防措施；附 `**commit**: …`。
- 本地 `tasks/todo.md` 已较大（~111 KB）：每迭代收尾将已完成任务区折叠为 `<details>`（不改旧条目文字），结论提炼 1–3 行追加进 `tasks/docs/文档更新日志.md`，防止无界膨胀。

## 6. 代码提交与分支

- 格式 `<type>: <subject>`（feat/fix/docs/style/refactor/perf/test/chore）+ 要点正文；**英文**。
- 目标分支恒为 `main`；**GitHub Actions 只在发版时运行**（2026-09-12 起）：`release.yml` 仅 `v*` tag / 手动 dispatch 触发，其 `gate` job 复用 `ci.yml`（`workflow_call`：cargo check + cargo test）作为发布前门禁；`push main` / PR **不再触发任何 workflow**（日常门禁走本地 WSL 代理，见 §7）。
- 版本号统一在根 `Cargo.toml [workspace.package]`。
- 目标 remote 恒为 `github`（CGG888/OmniIPTV_Engine）；`origin`（git.mtoo.vip:8443）是过期旧镜像，**禁止向其 push**；推送前用 `git remote -v` 核对目标。
- 禁止把 token/密码写入 remote URL 或任何入库文件；一律使用 credential helper（manager/store）；发现泄露立即吊销并更换。
- **推送前置（红线，2026-09-12 起）**：`git push` 前必须①本地门禁通过；②按**改动类型**决定是否还要**实体机验收**：
  - **纯文档**（`*.md` / `docs/**` / `tasks/**`）→ 免门禁、免验收、免出包，**可直接推**；
  - **工具改动**（`tools/**`、`.githooks/**`、`.github/**`、`.claude/**` 等**不进产物**的路径）→ 只跑 `sync → cargo check`（**不出包**，Rust 没动时包与上版逐字节等同），**免**实体机验收；
  - **文档+代码 / 纯代码**（含 `src`、`packaging`、`web_api`、`Cargo.toml` 等进产物的路径）→ 门禁（`sync → check → **test**`）**+ 实体机验收**都过才可推。
  test 是门禁的一环（不再是纯手动按钮），策略由 `--gate-test` 决定：`product`（默认，只有进产物的改动才跑）/ `always`（一律跑）/ `never`（不跑）；**test 不通过就不会出包**。
  由入库的 `.githooks/pre-push` 强制（每个 clone 执行一次 `git config core.hooksPath .githooks`；判定唯一来源是 agent 的 `GET /push-check`，fail-closed）；
  验收入口：DSH 左侧栏「WSL 门禁」→「去完整面板验收」（勾清单 + 设备/固件/备注，全部勾上才可通过）。
  逃生口 `git push --no-verify` 仅在明知后果时使用。
- **推送后的"CI 自查"已取消，改由 WSL 门禁插件接管（2026-09-12 起）**：日常 `push main` **不触发任何 workflow**
  （`ci.yml` 只有 `workflow_call` / `workflow_dispatch`，`release.yml` 只绑 `v*` tag），所以**推完没有 CI 要等** ——
  唯一的门禁就是本地 WSL 门禁（§7），判定证据是 agent 的 `GET /push-check`（`OK` / `NO <原因>`）。
  交付与验收都在 DSH 左侧栏「WSL 门禁」里完成：门禁链与实时进度、错误分类、产物（出包后自动拉回本地）、实体机验收卡片。
  **不再装载任何 CI 自查技能**：`.claude/skills/github-actions-ci-selfcheck` 已废弃（文件仅作历史留存，不是流程事实源，
  也不要再按它执行）；流程事实源 = 本文件 §6/§7 + `tools/dsh-wsl-agent/README.md`。
- **更新（2026-09-20，用户指示）**：GitHub 侧已是**自托管 runner**（`[self-hosted, linux, x64, omni-170]`，不吃额度），
  故 `.github/workflows/ci.yml` 加回 `push: branches: [main]`（`paths-ignore` 忽略纯文档）；**用户明确"本地门禁可以不用走，
  直接在 GitHub 上进行"**。因此上一条的"推完没有 CI 要等"不再成立：**push 后要读 `check`/`test` 两个 job 的结论**
  （`GET /gh-log?sha=<sha>`），红了当轮修完再推。本地 WSL 门禁仍可用（含出包与实体机验收卡），但**不再是唯一门禁**；
  发版链路（`v*` tag → `release.yml` → `gate` 复用 `ci.yml`）不变。
- **更新（2026-10-03，用户指示）**：**不再使用自托管 runner，全部 job 改用 GitHub 官方托管 `ubuntu-latest`**
  （`release.yml` 5 个 job + `ci.yml` 2 个 job）。随之移除的自托管适配：LAN Gitea 镜像四级兜底检出（→ `actions/checkout@v4`）、
  两份 workflow 的 `RUSTUP_DIST_SERVER`/`RUSTUP_UPDATE_ROOT=rsproxy.cn`、`ci.yml` 的 `./.cargo/config.toml` 国内 crates 源
  （托管 runner 在 Azure 出口，直连 github.com / static.rust-lang.org / crates.io），OpenWrt SDK 镜像顺序改为官方源优先。
  ⚠️ **托管 runner 计分钟数**（私有库按额度）：`ci.yml` 的 `push: branches: [main]` 现在是**真成本**，要省额度就删掉那段 `push:`。
  另：`release.yml` 里**已没有 `gate` job**（2026-09-18 按用户要求移除，发版链路不再复用 `ci.yml`），上一条里"gate 复用 ci.yml"是旧事实。
  `self-hosted-smoke.yml` 仍是自托管冒烟（仅手动触发），与本次切换无关，保留不动。
- **发布产物红线（2026-10-03 事故：`Failed to CreateArtifact: Artifact storage quota has been hit`）**：
  **发版产物不得依赖 Actions artifact 存储**。私有库 artifact 额度只有 500 MB，仓库曾堆到 268 个 / 1064.9 MiB ⇒
  `actions/upload-artifact` 全失败 ⇒ build job 红 ⇒ release job 被 skip ⇒ **tag 发版永远发不出去**（编译其实早已成功）。
  现行做法：`resolve` 建 **draft release**（id 经 job outputs 传递）→ 各 build job 把 tar.gz 直传成 **Release 资产**（不占 artifact 配额）
  → `release` job 汇总 `sha256sums.txt` 后 `PATCH draft=false` 发布；artifact 只留 `retention-days: 1` + `continue-on-error: true` 的调试副本。
  **红线**：收尾**不得**改回 `softprops/action-gh-release` —— draft 按 tag 查不到（404），而同一个 tag **允许存在多个 Release**
  （重复创建返回 201，不是 `already_exists`）⇒ "查不到就新建"会把资产分裂到两个 Release；必须按 id 直接 `PATCH`。
- **发版（以及任何自动化失败）的 GitHub 运行日志，由 WSL 侧拉取**：打 `v*` tag（或手动 dispatch）触发
  `release.yml`（其 `gate` job 复用 `ci.yml`：`cargo check` + `cargo test`）。查错**不用 gh、不用任何外部工具/技能**：
  完整面板「回查」区每个 run 旁的**「日志」按钮** → `GET /gh-log?run=<id>`（或 `?sha=<sha>`，自动挑该提交的 run；
  优先失败的），agent 用 credential store 里的 token 取该 run 的 job/step 结论 + 关键错误行 + 日志尾部，
  原文落盘 `.tmp/gh-logs/<run>/`（`report.md` 可直接读给 AI/人看）。
  `failure/cancelled` 必须读日志定位、修复后重打 tag，**不得只依赖用户回报**；发版产物以 GitHub artifact 为准。

## 7. 变更纪律

- 最小必要修改。
- 涉及行为/API 的事实性改动，同步更新 `tasks/docs/开发参考.md` 或对照报告。
- 引用一致性：本文件与入库文档的相对路径必须指向**仓库内已跟踪**文件；仅本机文件（`tasks/todo.md`、`docs/*` 等）须标注"仅本机，不入库"。
- 新增的方案/计划类 md 一律存放于 `docs/`（本机，不入库），不 commit、不 push。
- **仅本机文档清单（永不入库，禁止 `git add -f`，已在 `.gitignore` 显式列出）**：`tasks/todo.md`、`tasks/docs/开发参考.md`、`tasks/docs/文档更新日志.md`、`tasks/docs/经验与教训.md`、`tasks/docs/任务台账.md`、`tasks/docs/多运营商数据驱动方案.md`、`tasks/docs/央视命名规范.md`、`tasks/docs/对外播放入口符号化与统一入口方案（v1）.md`、`tasks/docs/质量探测_第1轮状态与后续计划.md`、`tasks/docs/EPG与台标统一标准.md`。`tasks/docs/` 下仍入库的只有 `使用参考.md`、`地区支持说明.md`、`回看客户端兼容矩阵.md`。拦截双保险：普通 `git add` 被 `.gitignore` 拒绝，`git add -f` 被 `.githooks/pre-commit` 拒绝（列出暂存区命中路径并退出 1；仅 `git commit --no-verify` 可绕过，禁止使用）。
- **md 时间戳规范**：任何 `.md` 内容被修改后，须在文件末尾维护一行 `> 最后更新：YYYY-MM-DD HH:MM`；
  `tasks/*.md` 新条目与 `tasks/docs/文档更新日志.md` 记录同样写全日期+时间。
- 变更描述从简：描述 / 变更内容 / 测试情况（CI 通过 + 必要验证）。
- **本地编译门禁（红线）**：由 `tools/dsh-wsl-agent/agent/wsl-agent.mjs`（**随插件包发布**，见插件 README）监视 HEAD，**本地提交后**（插件默认 `--auto-on commit`，可改 push/manual）或 push 后**自动**执行 `sync → cargo check`；
  进产物的改动再跑 `test`、按配置 `build <arch>`，**工具改动只到 check、不出包**，**纯文档直接跳过**（判定口径见 §6 推送前置）；
  门禁红的阶段**立即中断整轮**（fail-fast，后面的阶段标 skipped），必须当轮修完再继续，不得带着未验证的改动推进。CI 只作二道门禁（tag / 手动 dispatch 触发，省 Actions 额度）。
  **流水线形状（阶段化，2026-09-12 起）**：`sync`（独占第一步，打源码包）→ `check` → `test`（各自成组、**串行 barrier**：共用同一份 cargo target 锁，并行只会互相等）→ `build <arch>…`（**并行扇出**：各架构各有 `target/<triple>`，互不抢锁）。
  并发上限 `--max-parallel`（默认 2，WSL1 高并发写文件会随机 ENOENT）；并行扇出时 `CARGO_BUILD_JOBS` 按"同时几个 build"分摊（`--cargo-jobs` 默认 4 是总量），**同一架构绝不允许两个 build 同时跑**（同名产物会互相删）。
  **这些参数都在插件设置里可改**（左栏「WSL 门禁」→ 设置 → 运行参数：并行上限/ cargo 并发 / 面板刷新 / 自动门禁轮询 / 远端产物保留 / 单任务超时 / 无输出超时，越界自动夹回范围），
  改完自动重启该工作区的服务生效；侧栏「运行参数（生效）」一行显示运行中的实际值，可当场核对。改这些不用动命令行。
  面板按阶段显示进度（「当前任务」卡的阶段徽标 + 每个阶段一行历史），`/status` 的 `run.stages` 是"门禁跑到哪一步"的唯一答案。
  启动：`node tools/dsh-wsl-agent/agent/wsl-agent.mjs --port 18080 --auto --auto-arch mipsel`（仅绑 127.0.0.1 + token）；多加一个架构时可用 `--max-parallel 2` 并行出包；
  查看/读错：面板 `http://127.0.0.1:18080/?token=…`、`GET /status|/errors|/tail?n=200|/artifacts`、`POST /watch {on,arch}`。
  面板状态**每 10s 周期刷新一次**（`--refresh-interval`，只对打开 SSE 的面板有意义；侧栏走 HTTP 轮询）——
  否则"他处 push / GitHub 新 run"这类**外部变化不产生事件**，界面会一直停在旧状态直到手动刷新。
  **性能红线（2026-09-13 卡顿事故）**：`/status` 会**现取**、**不得加时间窗缓存**（刚 commit 完立刻读状态时，
  缓存会让 `commit.kind` 停在上一拍 → 门禁判错改动类型，实测被 `e2e-accept-artifacts` 否掉 12 项）；
  也**不得在状态构造里对归档每一行 fork git**（曾 49 行 × 1 次 `git rev-parse` = 每次 `/status` 3.2–10.8s，
  侧栏 2.5s 一poll → 整页卡死）。省时间靠"缓存 sha→全 sha 的解析 + 按行签名记忆判定"，不靠缓存状态。
  **慢接口一律"快路径 + 后台刷新"**：`/artifacts` TTL 内回快照且同一拍的并发请求共用同一次 WSL 刷新（`--artifacts-ttl`，`&force=1` 现列；
  晚到的强制刷新要在在飞那次落地后**再补一次**，否则会拿到"请求之前"的列表）、远端保留策略的删包与产物删除**异步批量**执行
  （一批一次 WSL 调用，不再逐个 `execFileSync`）、`/pull` **流式**写 `.part` 再 rename；`/health` **先回旧值再后台刷新**（`--health-ttl`，`&force=1` 等新鲜的 `du`），
  而 build 前的磁盘硬闸用便宜的 `df` **现测**（不许只看几小时前的缓存）；侧栏轮询自适应（有任务 2s / 空闲 5s），
  按钮点击**立即反馈**"已下发"并当场刷一拍。**写操作先整份校验再动手**（删产物名单里有非法名就整体 400，绝不"删掉前两个再报错"）；
  插件「重启服务」要**等到锁释放**再起新实例（固定 sleep 会让新实例读到自己还活着的锁）。
  新增慢接口时照此办理，别让页面/事件循环等它。
  **GitHub 访问通道**（设置页「GitHub 访问通道」，`--gh-mode/--gh-proxy/--gh-mirror/--gh-wsl-proxy`）：
  直连慢或被墙时可走本地代理（CONNECT 隧道）或公共镜像；实测口径见插件 README 与 `GET /net`（面板「测试 GitHub 通道」）。
  **红线**：带 token 的 API **只走直连/本地代理，永不经过公共镜像**（实测镜像会剥掉 `Authorization` 并改用它自己的 token，
  私有库经镜像必然 404）；镜像只用于公开下载，跨 host 重定向一律剥掉 `Authorization`。
  **推送凭据（按仓库，2026-09-13）**：粒度 = **仓库**（`host/owner/repo`，不要另设地址 —— 匹配必须与 `git push` 的
  `protocol/host/path` 一致，实测 git 的 path 匹配逐字符精确）；来源 = **系统 git 凭据**（Windows 凭据管理器/DPAPI 或
  `%USERPROFILE%\.git-credentials`）；**绑定 = 拉起 git 凭据**（`POST /token-bind` → GCM 原生窗口），
  **推送由本插件执行**（`POST /push`，先过与 pre-push 同一套判定，再 `git push github <ref>`，token 经一次性 0600 文件、`finally` 删）。
  **红线**：token **永不经过浏览器/`/config`/`/status`/SSE/日志/argv/父进程 env**，对外只给**指纹**（`sha256` 前 8 位）；
  无凭据或**同 host 有多条 host 级凭据（歧义）**时必须 **fail-closed**，绝不拿别的仓库的 token 去推。
  **PAT 必须有 `workflow` scope（否则任何 workflow 改动都推不上去）**：实测 2026-09-20 —— 插件 `POST /push` 报
  `! [remote rejected] HEAD -> main (refusing to allow a Personal Access Token to create or update workflow .github/workflows/ci.yml without workflow scope)`；
  而同一台机器上手工 `git push` 却能过，因为**同 host 有两条 host 级 CGG888 凭据**（指纹 `56d5c24f` / `37221185`：
  Windows 凭据管理器一条、`~/.git-credentials` 一条）**scope 不同、选中的那条不同**。两条凭据必须一致（同一条带
  `workflow` 的 PAT），或删掉过期那条；否则"改 `.github/**` 的提交"会出现"手工能推、插件推不了"的诡异分工。
  **验收 → 自动推送 → 删远端包 → 反馈（2026-09-13）**：面板点「验收通过」即视为**同意推送 + 同意回收远端包**
  （设置项 `autoPushOnAccept` 默认开）：agent 自动跑与 `POST /push` 相同的路径（先过 push-check），结果写进 `acceptance.push`；
  随后**把验收快照里的远端包从 WSL `dist/` 删掉**（`acceptance.remoteDeleted`；**本地那份保留**，
  它是"验收过的那个包"的证据），**推送失败不回滚验收、也不阻止删远端**，只在面板/反馈里给原因。
  **工作区（AI/人）必须主动读反馈**：每轮开始、以及每次门禁/验收/推送状态变化后，
  先 `GET /feedback?plain=1`（侧栏「查看反馈」同源），按每条 `next[]` 继续 ——
  `pushed` → 视需要发版（先 `GET /release/preflight?tag=`）/ 写 changelog 与台账 / 下一个任务；
  `push-blocked` → 修凭据或环境后 `POST /push`；`accept-failed` → 按 reason 修代码重走（新 commit → 门禁 → 出包 → 再验收）。
  处理完 `POST /feedback-ack`；**不要**等用户口头转述。DSH 插件无法向会话注入消息（已核实），
  所以反馈靠"**队列 + 本规则 + 面板未读徽标**"三件套，任何会话都按此执行。
  **产物与删除许可（2026-09-13）**：产物列表 = **WSL `dist/` ∪ 本地拉回目录**（远端被"保留 N 个"轮转掉时行继续可见并标「仅本地」）——
  「保留最近 N 个」是磁盘策略（只看远端行），**不是**用户删除。**删除许可 = 该产物对应的提交已通过实体机验收**：
  `POST /artifact-delete` 对 local/remote/both 一视同仁，名单里有一个没许可就 **403 + 逐个原因、一个都不删**（fail-closed）。
  **验收对象只限"改了代码且门禁通过"的提交**（用户口径 2026-09-13）：纯文档/工具改动（产物与上版等同）与
  **门禁没过**的提交（规则是"**再提一个新提交修正后重推**"，不推也不验）**都不是验收对象** —— 它们不进入待验收、
  也不受删除许可约束（产物直接可删）；门禁没过的提交**不得**被 `settleAcceptance` 记成"待验收"（否则它的包永远删不掉），
  而且**读取（`/status`）与载入状态文件时都要按现规则归一**（旧版留下的"FAIL + 待验收"必须在界面上消失 ——
  实测用户点名 `2be6716`：它被 `1d31504` 修正后重推，本身既不用推也不用验）。
  面板行内删除按钮据此置灰/放行、清理弹窗列出「跳过 N 个（原因）」。**验收对象靠点选**：产物行 / 回查行 / 验收卡胶囊都能选，
  **产物行按文件名里的 sha 选**（不是 HEAD）。**手动推送**在回查表每行，**只对 HEAD 开放**（不满足则置灰 + 给原因），
  走的就是 `POST /push`；表头有「只看未推送」过滤。
  **推送 refspec 红线**：`watch.ref`（`github/main`）是**远端跟踪引用**，推送必须推 `HEAD:refs/heads/<归一后的分支名>` ——
  直接 `git push github github/main` 会把跟踪引用推成远端的 `refs/remotes/github/main` 垃圾引用、`main` 一动不动，
  而且 pre-push 会把它当"新分支"只校验末端（绕过逐提交判定）（2026-09-13 实测事故）。一次性凭据文件的路径含空格时
  **必须带引号**（git 会再拆一次词），且文件里要写**带 path 的那条**（否则 `useHttpPath=true` 下 store 匹配不到）。
  **给人/AI 的手工命令一律带仓库锚点**：用 `git -C "<仓库根>" push github main`（面板复制按钮与 `/release/preflight` 都给这个），
  **不要**给裸 `git push github main` —— 它作用于"当前 shell 所在的仓库"，在别的工作区里会报
  `fatal: ambiguous argument 'github/main'` / `error: No such remote 'github'`（用户实测踩过）。
  **本机 Windows 是 1809（17763）→ 只能 WSL1**：编译须限并发（脚本内已 `CARGO_BUILD_JOBS=4`，WSL1 高并发写文件会随机 ENOENT）。

## 8. 常见陷阱速记（细节以 docs 为准）

- 配置热重载未启动：改 config.toml 需重启进程，勿承诺"自动热加载"。
- `[splice]`、`[server.security]`（仅指它自己的 `cors_enabled`/`allowed_origins`/`rate_limit_rpm`；**管理鉴权的 `admin_token_mode`/`admin_token` 在 `[server]`，已接线**）、`[timeshift]` 的**三模 Router**（`default_mode`/`local_rolling`/`http_template`）、
  `[epg]`、部分 `[logging]`、`igmp_version / igmp_join_delay_ms / auto_fallback` 仅解析
  （`[timeshift]` 的 **seek 侧已接线**：`seek_name/seek_end_name/seek_offset/default_timezone`，见下条）。
  **`[qos]` 已接线（2026-12-29）**：RTSP 抖动缓冲 + HTTP-TS 连续性 + 组播 FEC 旁路（`fec_enabled` 默认关），见 `web_api/src/qos.rs`。
- **运营商 FCC（`/rtp/…?fcc=<ip>:<port>`，电信制式）已接线**（2026-09-12，见 `开发参考.md` §FCC）；
  华为制式 FCC 与 `qos_engine` 的**本地 GOP 快刷**（同名 "FCC"）仍是库实现未接入数据通路。
- 时移需**拆两半**看：**seek 侧已接线**（`[timeshift] seek_name/seek_end_name/seek_offset/default_timezone` →
  `web_api/src/seek.rs`，作用于 `/http/*` 与 `/rtsp/*`）；**三模 Router（`default_mode`/`local_rolling`/`http_template`）仍未接线**
  （`TimeshiftRouter` 只有构造、无 `.route()` 调用点）。
- EPG 摄取为库实现未接入数据通路；IGMP 仅 v2 classic join；QoS（抖动缓冲 / FEC / TS 连续性）已接线（2026-12-29）。
- 核心网络仅 Linux（nix/splice）：Windows 下 workspace 编译失败属预期。

---

> 最后更新：2026-12-30 17:45
