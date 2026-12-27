# dsh-wsl-agent

把 WSL 构建门禁从「每次对话里开一个后台任务」变成**每个工作区一份的常驻服务**，
由 DSH 主进程托管，并在**左侧栏**给一个入口，可启动 / 停止 / 重启。

**agent 由插件自带**（`agent/wsl-agent.mjs`，见 `package.json` 的 `files.agent`）：插件包是**自治**的 ——
目标工作区里**不需要**有 `tools/wsl-agent.mjs` 也能被托管（这是"上传到 DSH 插件仓库后装上就能用"的前提）。
老仓库里若还有那份副本，只作为**回退**（包内找不到时才用），侧栏「agent 来源」一行会写明当前用的是哪一份 ——
插件与 agent 版本必须匹配，混用会出怪问题（例如设置改了不生效）。

## 为什么能"用主进程"而不是对话里的后台进程

DSH 里 `dsh web` 挂载**一棵**插件树，整个 GUI（含全部对话）就是**一个 Node 进程**。
会话是进程内的 scope，不是进程。profile patch 插入的插件行**只挂载一次**，
生命周期 = 该进程 —— 所以这里托管的 wsl-agent 跨全部对话存活，也不随对话结束而消失。

边界（刻意的）：重启 `dsh web` 才会丢；换个端口再开一个 `dsh web` 是另一个进程，会有另一份。

## 文件

| 文件 | 作用 |
|---|---|
| `agent/wsl-agent.mjs` | **真正的 agent**（单文件 Node 服务，在 WSL 里跑门禁/出包/验收/日志）。随插件一起发布；老仓库里的 `tools/wsl-agent.mjs` 只作回退 |
| `lib/host-core.js` | **纯逻辑、可单测**：工作区键、端口派生（与 agent 同一套 FNV-1a）、锁文件即服务句柄、信任围栏、spawn spec |
| `lib/index.js` | 宿主半：cordis 接线 —— 注册 `/wsl-agent/*` 路由、用 `ctx.subprocess.spawn` 托管子进程、生命周期收尾 |
| `lib/client.js` | 浏览器半：手写 lazy-CJS（**无需打包器**），注册 `main` + `sidebar.panellist` 左栏入口与主面板 |
| `cordis.patch.yml` | profile 层：把插件行 insert 进插件树 |

## 安装（profile 层）

本仓库路径含空格，`dsh plugin add file:<路径>` 会失败：pnpm 在空格处把 spec 切断。
**不要绕道 junction** —— 更正规也更可靠的是直接把它写进 profile 依赖（JSON 字符串不会被 argv 拆开），
再用 pnpm 正常安装：

```powershell
$p = "$env:USERPROFILE\.dsh\profiles\web\package.json"
$j = Get-Content $p -Raw | ConvertFrom-Json
$j.dependencies.'dsh-wsl-agent' = 'link:D:/github/OmniIPTV Engine/omni-iptv-engine/tools/dsh-wsl-agent'
if ($j.dsh.profile.bundles -notcontains 'dsh-wsl-agent') { $j.dsh.profile.bundles = @($j.dsh.profile.bundles) + 'dsh-wsl-agent' }
# ★ 必须写成无 BOM 的 UTF-8：DSH 用 JSON.parse 读这个文件，BOM 会让它直接报错
[IO.File]::WriteAllText($p, ($j | ConvertTo-Json -Depth 12), [Text.UTF8Encoding]::new($false))

cd "$env:USERPROFILE\.dsh\profiles\web"
dsh plugin --profile web install
```

**务必用 `link:` 而不是 `file:`**，这是本项目踩过的最大一个坑：

- `link:` → `node_modules/dsh-wsl-agent` 是指向本仓库的 junction，**改插件源码后重启 `dsh web` 即是新代码**。
- `file:` → pnpm 会把它**拷成快照**。之后无论你改多少次源码、重启多少次，跑的都还是**安装那一刻**的旧代码。
  我正是这样白追了一轮"幽灵 bug"：明明修好了 `lib/index.js`，重启后行为却纹丝不动。

新增 bundle 层改变了启动组合，装完需重启一次 `dsh web`。装完在 **Settings → Plugins** 应能看到 `dsh-wsl-agent`。

> **独立发布**：本包已**自治**（`files` 含 `agent/`），所以它可以直接作为一个仓库/包发布 ——
> 使用者把插件指向任意仓库即可（那个仓库里**不需要**有 agent 脚本）。
> 发布前要做的两件小事：把 `package.json` 的 `private` 改为 `false`（并可补 `repository`），
> 以及**保持插件与 agent 版本一致**（布局变化与 agent 行为变化都认作 minor，例如插件 `0.2.0` 内含 agent `0.2.0`）。

> 未验证项：`dsh plugin add file:<本地目录>` 之后 bundle 行的 `name` 能否解析到被链接的包。
> 本包的**宿主半就是包根导出**（`exports["."]`），照 `@liustack/modlens` 的先例，这是能走通的形式。
> 若解析失败，退路是手工在 `~/.dsh/profiles/web/cordis.patch.yml` 加一行：

```yaml
- insert:
    - id: dsh-wsl-agent
      name: 'dsh-wsl-agent'
```

## 设置（推荐：在面板里改）

打开左栏「WSL 门禁」→ 面板底部 **设置**，可改：自动门禁开关、触发方式、`autoRef`、
构建架构、**门禁里的 test 策略**、**运行参数**（见下表）、**验收清单**、**部署提示**、`trustedHosts`、
以及**工作区列表（增删）**。保存即生效（工作区增删会立即起停对应服务；**运行参数/策略变化会重启该工作区的服务**，
因为 agent 只在启动时读 argv），**不用重启 `dsh web`**。

**运行参数**（以前只有命令行旗标，现在设置页就能改；越界会被**夹回范围**，不会写坏配置）：

| 设置项 | 旗标 | 默认 | 范围 | 说明 |
|---|---|---|---|---|
| 并行上限（个） | `--max-parallel` | 2 | 1–4 | 同时跑几个 `build <arch>`（各架构各有 target 目录才真省时间；**同架构永不并行**） |
| cargo 并发总量 | `--cargo-jobs` | 4 | 1–32 | 所有在跑的 build 加起来用多少核，按"同时几个"自动分摊（WSL1 建议 ≤4） |
| 面板刷新（毫秒） | `--refresh-interval` | 10000 | 2000–600000 | 周期广播状态；外部变化（他处 push / GitHub 新 run）不产生事件，没有它就得手动刷页面 |
| 自动门禁轮询（毫秒） | `--auto-interval` | 15000 | 1000–600000 | 多久查一次"该不该自动跑门禁"，只影响触发时机 |
| 远端产物保留（个） | `--keep-artifacts` | 5 | 0–50 | WSL 侧 `dist/` 按时间保留几个包，超出自动删（0 = 不清理） |
| 单任务超时（秒） | `--job-timeout` | 1800 | 60–86400 | 一个任务最长跑多久，超时终止 |
| 无输出超时（秒） | `--idle-timeout` | 600 | 30–86400 | 多久没输出就判定卡死并终止 |
| 体积预算（字节） | `--size-budget-bytes` | 0 | 0–256MiB | **二进制体积上限**，超了就把该 build 阶段判红（与 CI 的 `release.yml` 同一把尺子；默认 0 = 关闭，2026-12-27 关闭 amd64 体积预算） |
| CI 日志保留（个） | `--keep-gh-logs` | 10 | 0–100 | `.tmp/gh-logs/` 按时间保留几个 run 的原始日志（0 = 不清理） |
| 产物列表 TTL（毫秒） | `--artifacts-ttl` | 4000 | 0–60000 | `/artifacts` 多久内直接回快照：列产物要现起一次 WSL（实测 ~10s），面板/验收会连着问（0 = 每次现列） |
| 磁盘体检 TTL（毫秒） | `--health-ttl` | 60000 | 0–3600000 | `/health` 多久内算"新鲜"；过期后**先回旧值再后台刷新**（`du` 要十几秒） |

设置页每项下面都写着"范围 + 旗标"，保存后侧栏的「运行参数（生效）」一行会显示**运行中的实际值**，
所以"改了到底生效没有"可以当场核对。

### 慢接口的语义（为什么它们不再"卡住"）

| 接口 | 语义 | 说明 |
|---|---|---|
| `/status` | **每次现取**（不缓存） | 门禁决策依赖"刚 commit 完立刻看到 HEAD"；省时间靠"不逐行 fork git"，不靠缓存状态 |
| `/artifacts` | TTL 内回快照；**同一拍**的并发请求共用同一次 WSL 刷新；晚到的 `&force=1` 会在在飞的那次落地后**再补一次**（保证看到"我请求之后"的改动）；`&force=1` 还会等远端保留策略的删包完成 | 回包带 `at`/`ageMs`/`cached`/`refreshing`；远端清理的删包走异步 `wslSpawn`（过去 `execFileSync` 会堵事件循环） |
| `/pull` | 盘符目录走 WSL 直接 `cp` 到 `/mnt/<drive>/.../.part`，核对字节数后 rename；非盘符路径退回流式 `cat` 同样严格校验 | 修掉 WSL1 `cat` stdout 管道截断到 6 MiB 的问题；历史半截本地文件会被重拉修复，大小不符一律删除并报错 |
| `/health` | **先回旧值 + 后台刷新**（`&force=1` 才等新鲜的） | 回包带 `ageMs`/`stale`/`refreshing`；build 前的磁盘硬闸另用便宜的 `df` **现测**（不再只看几小时前的缓存） |
| `/doctor`、`/net` | 显式动作，走 60s 缓存 | 面板按钮/设置页触发，不需要"永远最新" |

## GitHub 访问通道（代理 / 镜像）

直连 GitHub 慢或被墙时，agent 可以走**本地代理**（CONNECT 隧道）或**公共镜像**。设置页「GitHub 访问通道」
里可改，点「测试 GitHub 通道」当场实测（每条通道各打一枪 + 逐个候选镜像节点），结果也写进 `/status.net`。

| 设置项 | 旗标 | 默认 | 说明 |
|---|---|---|---|
| 通道模式 | `--gh-mode` | `auto` | `auto`（直连优先，失败自动退到本地代理）· `direct` · `proxy`（只走代理）· `mirror`（公开下载走镜像） |
| 本地代理 | `--gh-proxy` | `http://127.0.0.1:10808` | 本地代理（Clash/V2Ray 之类）。**留空 = 不用代理**（显式空串真的关掉，不会回落默认值） |
| 公共镜像 | `--gh-mirror` | `https://gh-proxy.org/` | 公共镜像根，`<镜像>/<原 GitHub 绝对地址>`。**留空 = 不用镜像** |
| 候选镜像节点 | `--gh-mirror-nodes` | gh-proxy 官方 8 个节点 | 「测试 GitHub 通道」逐个实测的清单（逗号分隔） |
| 单次超时（秒） | `--gh-timeout` | 20 | 单次 GitHub HTTP 超时（网络探测不该拖住门禁） |
| 门禁也走代理 | `--gh-wsl-proxy` | 关 | 在 **WSL 内的门禁命令**里 `export http(s)_proxy`，供 `cargo`/`rustup`/SDK 下载使用（WSL1 与 Windows 共用网络栈，`127.0.0.1:10808` 直达） |

### 红线：带 token 的 API **永不经过镜像**

**实测（2026-09-13）**：gh-proxy 系镜像会**剥掉 `Authorization` 头**，改用**它自己的 token** 打 GitHub
（未认证请求也返回 `core.limit=5000`）。于是：

| 探测 | 直连 / 本地代理 | 镜像 |
|---|---|---|
| 带真 token 问**私有库** `CGG888/OmniIPTV_Engine` | `200` | **`404`**（镜像用的是它自己的权限） |
| 带**故意写错**的 token 问 `/rate_limit` | `401` | `200`（说明 Authorization 被剥掉） |

所以本插件的口径是：**API（带 token）只走直连或本地代理**；镜像**只服务公开下载**
（`github.com` / `raw.githubusercontent.com` / `codeload.github.com` / `gist*` 这些 host），
API 请求的 URL 根本不会套镜像前缀（`probe-net.mjs` 里用本地镜像桩钉住了这条不变量）。
另外 GitHub 日志接口会 302 到第三方签名 URL，**跨 host 重定向一律剥掉 `Authorization`**（既防泄密，也因为签名 URL 不接受它）。

### 本机实测（2026-09-13，仅供参考；网络环境不同结果会不同）

| 通道 | API（带 token） | raw 4.7 KB | Release 4.6 MB |
|---|---|---|---|
| `127.0.0.1:10808` 代理 | **407 ms** | **228 ms** | **0.95 MB/s** |
| 直连 | 1805 ms | 1205 ms | 0.37 MB/s |
| `gh-proxy.org` / `cdn.gh-proxy.org` / `axisnow.gh-proxy.org` | 439–2041 ms | 542–718 ms | 0.65–0.78 MB/s |
| `v4.` / `v6.` / `gh-proxy.com` 主站 | 时通时超时（15–20 s） | 不稳 | 不稳 |
| `ghproxy.net` / `ghfast.top` | **403**（不放行 api 路径） | 1.2–1.7 s | 0.53–0.70 MB/s |

本机 10808 比直连快 2.5–4 倍，所以 `auto` 之外也可以直接把模式设成 `proxy`。
直连不通时推送用现成参数：`git -c http.proxy=http://127.0.0.1:10808 -c https.proxy=http://127.0.0.1:10808 push github main`
（`/net` 会把这段参数一并回给你）。

## 推送凭据（**按仓库**）与 `POST /push`

**token 从不在插件设置里填、也从不经过浏览器**：它存在**系统 git 凭据**里（Windows 凭据管理器 = DPAPI，或明文
`%USERPROFILE%\.git-credentials`），插件只持有"引用 + 指纹"。

| 设置项 | 旗标 | 默认 | 说明 |
|---|---|---|---|
| 按仓库的凭据表 | `--gh-creds` | `{}` | JSON：`{"github.com/owner/repo": {"source":"auto\|env\|file\|manager\|store", "ref":"变量名或路径"}}`。**只有引用，没有 token** |
| 绑定写到 | `--gh-cred-helper` | `manager` | 新绑定写进哪个后端：`manager`（凭据管理器/DPAPI，推荐）或 `store`（明文文件） |
| 凭据文件 | `--gh-cred-file` | `%USERPROFILE%\.git-credentials` | 明文 store 文件位置（读兜底 + `store` 后端写入） |

**仓库键**用远端身份（`host/owner/repo`，小写、去 `.git`）——**不要另设别的地址**：凭据匹配必须与 `git push` 发出的
`protocol/host/path` 一致。实测 git 的 path 匹配是**逐字符精确**的（大小写、`.git`、尾斜杠任一不同都命中不到），
所以绑定时会一次写**多个变体**（远端原样 / 去 `.git` / 小写 / 小写去 `.git`），远端两种写法都能命中。

**解析顺序**（fail-closed）：显式配置（env/file/manager/store）→ git 凭据链 → store 精确 path 条目 → `env:GITHUB_TOKEN` →
store 的 host 级兜底（**仅当该 host 只有一条**时才用，并带告警）→ 都没有就明确拒绝。
**同 host 有多条 host 级凭据时直接判 `ambiguous` 并拒绝**（本机现状就是 2 条）——拿错 token 会推到别的仓库去，
这是选"按仓库"的核心收益。

| 端点 | 说明 |
|---|---|
| `GET /tokens` | 每仓库的凭据状态：`{ok, repo, source, fp(sha256 前 8 位), warn}` + 明文 store 条目的 host/path/用户/指纹。**永不回真值**；`&force=1` 重新问一次 git，`&plain=1` 纯文本 |
| `POST /token-bind` | **绑定 = 拉起 git 凭据**：`{repo?, repoRaw?, helper?}` → 跑 `git credential fill`（允许交互 → **GCM 弹原生窗口**让你登录/粘贴），成功后写到所选后端。本机命令行也可用 `{mode:"stdin", secret, username}`（值只进 git，不回显） |
| `POST /token-clear` | `{repo?, repoRaw?, helper?}` → `git credential reject`（含各 path 变体） |
| `POST /push` | `{ref?}` → **先过与 pre-push 钩子同一套判定**（不过就 409 + 原因），再 `git push github HEAD:refs/heads/<branch>`：token 经一次性 0600 凭据文件传给 git，`finally` 删除；输出做凭据样式脱敏；成功/失败都写日志（日志里只有 repo/ref/指纹）。远端不是 https（如本地裸库）时不需要凭据。**`ref`/`watch.ref` 里的 `github/main` 是远端跟踪引用，会被归一成分支名 `main`**（直接拿它当 refspec 源会把 `refs/remotes/github/main` 推成远端垃圾引用、而 `main` 一动不动 —— 2026-09-13 实测事故）；本地在别的分支上却往目标分支推会被拦下 |
| `POST /push-cleanup` | 一次性修复入口：清掉远端上 `refs/remotes/<远端名>/*` 的**垃圾引用**（上面那个 bug 的产物）。**只删这一个写死的模式**，不接受任意 ref 名；先 `ls-remote` 列出再逐个删，结果进日志 |

| `GET  /feedback` | **工作区反馈队列**（`?since=<id>`、`&plain=1`）：验收通过→自动推送的结果、推送未完成的原因、验收打回的原因等；每条含 `{id, at, kind, sha, summary, detail, next[]}`。有界 50 条、**持久化（重启不丢）** |
| `POST /feedback-ack` | `{id}` 或 `{all:true}`：工作区处理完打勾，`/status.feedback.unacked` 随之归零 |

### 验收 → 自动推送 → 删除远端包 → 反馈给工作区

**点「验收通过」= 同意推送 + 同意回收远端包**（设置项 `autoPushOnAccept`，默认开、可关）：
1. 记录验收 `passed`；2. **自动推送**（与 `POST /push` 同路径：`push-check` 判定 → 解析该仓库凭据 → `git push github <ref>`）；
3. 结果写进 `acceptance.push = {ok, blocked, at, ref, summary, fp}`；**推送失败不回滚验收**（验收≠推送），面板显示原因 + 可重试；
4. **远端包同步删除**：验收记录里的产物快照从 WSL `dist/` 里删掉（`acceptance.remoteDeleted = {at, count, names}`），
   **本地那份保留**（删除要人手动点，且同样要许可 —— 见下节）；删除在推送之后执行，推送失败也照删（许可只取决于验收）；
5. 发反馈：`pushed` / `push-blocked`（含远端删除了几个）；验收打回则 `accept-failed`（带原因 + 最近失败任务的错误分类）与建议下一步。

**手工推送命令一律带 `-C "<仓库>"`**：面板「复制命令」给的是 `git -C "<仓库根>" push github main`（`/status.pushCmd` 同源），
`/release/preflight` 的 `plan`/`fix` 也一样。**不要再用裸 `git push github main`** —— 它推的是"当前 shell 所在的那个仓库"，
在别的工作区里跑会得到 `fatal: ambiguous argument 'github/main'` + `error: No such remote 'github'`（用户实测就是这么被坑的：
在只有 `origin` 的另一个工作区里执行了它）。

**工作区怎么"收到"**：DSH 插件拿不到"往会话注入消息"的服务（已核实），所以用三件套 —— `GET /feedback?plain=1`（AI/人直接读）
+ AGENTS §7 规则（每轮开始或状态变化后先读、处理完 `ack`）+ 面板「工作区反馈」行（未读数 + 最新一条，按钮「查看反馈 / 反馈标记已读」）。

### 产物：远端 ∪ 本地、**删除许可**、点选验收、手动推送

- **列表 = WSL `dist/` ∪ 本地拉回目录**（`--pull-dir`）。每行带 `remote`/`local`/`localOnly`/`sizeMatch`：
  远端那份被「保留最近 N 个」轮转掉、而本地还留着时，行**继续留在列表里并标「仅本地」**（未验收的包绝不能凭空消失）；
  「保留最近 N 个」只是**磁盘策略**，不是这里的用户删除，且只统计远端行（本地那份不受影响）。
- **删除许可（红线）= 该产物对应的提交已通过实体机验收**：`POST /artifact-delete` 对 local/remote/both **一视同仁**，
  名单里只要有一个没许可就 **403 + `denied[]`（逐个给原因）**，**一个都不删**（与"先整份校验再动手"同一纪律）。
  fail-closed 只剩一种：**名字里有 sha、但归档里没有这条**（不清来路的包）→ 不许删；
  **名字里根本没有 sha** = 与任何验收都无关（手动塞进 dist/ 的文件、测试夹具的产物）→ 不是验收对象，**直接可删**。
  面板据此把行内「删除…」置灰或放行（原因写在 `title`），清理弹窗把它们列成 **「跳过 N 个（原因）」** 并禁用三个范围按钮。
- **不是验收对象的产物可以直接删**（用户口径 2026-09-13 —— 只有"改了代码的产物"才是验收对象）：
  | 提交类型 | 验收 | 产物的删除许可 |
  |---|---|---|
  | 纯文档 / 工具改动 | 免（产物与上版逐字节等同） | **直接可删**（`state=exempt`；面板验收列显示「免验收」） |
  | 门禁**没过**（fail/stopped）或还没门禁记录 | 不进入待验收 —— 规则是"**再提一个新提交修正后重推**"，这类提交不推也不验 | **直接可删**（`state=nogate`） |
  | 产物名里没有 commit sha | 与验收无关 | **直接可删**（`state=unlinked`） |
  | 进产物且门禁通过 → 待验收 | 必须 | **不可删**（它在等实体机结论，删掉就把待验收这件事抹掉） |
  | 进产物且验收通过 | 已验 | 可删 |
  | 进产物但**人工打回** | 未通过 | 不可删（它是"哪里没通过"的证据，修完重出包再删） |
  面板在这一行的「验收」列会写明属于哪种；点它时验收卡也会解释"为什么这里不需要/不能操作"。
  **旧状态会自动归一**：验收态不只在"任务结算"时判 —— **读取（`/status`/`/commits`）与载入状态文件时都按现规则重算**，
  所以旧版留下的"门禁 FAIL 却挂着待验收"不会再出现（回查表会显示 FAIL + 「不需验收」，产物删除也随之放行）。
- **点选验收对象**（决定验收卡片在验哪个提交）：点「按 commit 回查」的**行**、点**产物行**、点验收卡上的**胶囊**
  都行；**产物行按文件名里的 sha 选**（不是当前 HEAD）。选中的提交若没有验收记录，卡片会说明原因而不是悄悄换成别的提交。
- **手动推送**：回查表每行一颗「推送」，**只对 HEAD 开放**（推历史要强推/新分支，面板不做），不满足时置灰并把原因写在 `title`；
  表头有「只看未推送」过滤。它走的就是 `POST /push`（同一条判定 + 同一条凭据路径）。

**安全四条**：① 控制类路由默认**仅回环**（`allowLanControl=false` 时局域网连写都进不来）；② 不进 argv / 父进程 env / 日志 / 配置文件；
③ `GET /config`、`/status`、SSE 只给**指纹**；④ 无凭据时 **fail-closed**，绝不复用别的仓库的 token。

**两个"路径里带空格"的坑（都实测踩过，改回去就废）**：`-c credential.helper=store --file=<路径>` 的值会被 git
**再按 shell 规则拆词**，路径含空格（本仓库 `D:\github\OmniIPTV Engine\…`）时必须带引号（`.tmp/probe-credmatch.mjs`
把这条钉住了）；而且一次性凭据文件里要写**带 path 的那一条**（`…/owner/repo.git`）—— 只写 host 级条目时，
`credential.useHttpPath=true` 下 git 请求带 path、store 匹配不到 host-only 条目，会退化成交互认证并报
`could not read Username …: terminal prompts disabled`。


两点必须知道：

- **门禁策略（开关 / 触发方式 / autoRef / 构建架构）对「所有工作区」一起生效** —— 保存时插件会把顶层这 4 项
  写进每个工作区（每个工作区仍是各自独立的常驻服务）。早先只在顶层改、而工作区自己那份优先级更高，
  于是面板上会出现"表单说出包 `amd64,mipsel`、上面那行设置却说不出包"的自相矛盾。
- **默认值 = "没设置过"的行为**：`auto=false`、`trigger=commit`、`autoArch=''`（只 `sync → check`，**不出包**）。
  旧版本默认是 `auto=true / push / mipsel`，也就是"什么都没设"也会在每次 push 后自动打一个包；
  这一版改成显式选择。已经保存过配置的不会被动值 —— 想切到新默认，点设置页的 **「恢复默认」** 再保存。
- **架构留空 = 不出包**（不是"用默认架构"）。`--auto-arch ''` 与"完全不传 `--auto-arch`"是两回事：
  后者才会回落到 `--gate-arch`（默认 `mipsel`），这只为手工起 agent 的场景保留。

配置优先级：**面板保存的值 > profile 里 config 写的值 > 内置默认**。
落盘位置：`$DSH_HOME/wsl-agent.json`（不在仓库里，随 DSH 状态一起走）。

## 配置（YAML，仍支持）

也可以继续在 profile 补丁里给插件的 `config` 写默认值（面板没保存过时生效）：

```yaml
- insert:
    - id: dsh-wsl-agent
      name: 'dsh-wsl-agent'
      config:
        # 局域网访问时，把对外用的 authority 写进来；不写则只信任回环
        trustedHosts: ['192.168.88.108:3080']
        # 门禁策略默认值（对下面所有工作区生效；面板保存过则以面板为准）
        auto: false                # 默认关：没设置过就不自动跑
        trigger: commit            # commit = 本地提交就验（推之前）；push = 推完再验
        autoArch: ''               # 留空 = 只门禁不出包；填 mipsel / amd64,mipsel 才出包
        gateTest: product          # 门禁里的 test：always / product（进产物才跑）/ never
        allowLanControl: false     # 控制类路由是否允许局域网调用（默认 **false**，见下节"安全"）
        # 运行参数（也可只在面板设置里改；不写就用内置默认）
        maxParallel: 2             # 并行 build 上限（同架构永不并行）
        cargoJobs: 4               # 所有在跑的 build 加起来的 cargo 并发总量
        refreshMs: 10000           # 面板状态周期刷新（毫秒）
        autoIntervalMs: 15000      # 自动门禁轮询间隔（毫秒）
        keepArtifacts: 5           # WSL 侧 dist/ 保留几个包（0 = 不清理）
        jobTimeoutSec: 1800        # 单任务超时（秒）
        idleTimeoutSec: 600        # 无输出超时（秒）
        workspaces:
          - name: omni-iptv-engine
            root: 'D:\github\OmniIPTV Engine\omni-iptv-engine'
            wslRepo: omni-build      # WSL 侧的构建副本名（$HOME/<wslRepo>）
```

## 安全（三条必须知道的）

1. **本部署的 webserver 开在 `0.0.0.0`**（`~/.dsh/profiles/web/cordis.patch.yml` 里为局域网访问刻意开的），
   而 wsl-agent 绑 `127.0.0.1`。所以面板**不能**裸 iframe 指 `127.0.0.1:<port>`（局域网客户端上那是客户端自己），
   一切都走宿主的 `/wsl-agent/*` **反向代理**。这也顺带实现了「工作区中的都能调用」。
2. 自定义路由挂在你自己的 webserver 上，框架的信任围栏只覆盖 `/api`，所以本插件
   **自带一份围栏**（`host-core.js` 的 `checkTrust`，复刻 `@deepseek-ai/dsh-client-connection`
   的 `api-request-trust` 语义：Host 必须是回环或 `trustedHosts`，且 Origin/Referer/Sec-Fetch-Site
   出现时必须同源）。**它不是鉴权层**。
3. **控制类路由默认只允许本机（`127.0.0.1`）调用**（`controlAccess`，2026-09-13 加，安全审计 A1/A2/B6）。
   `trustedHosts` 里写了局域网 authority（那是给"**看**面板"用的）时，局域网仍然只能只读
   （`GET /list`、`GET /config`），**不能**保存设置、起停服务、读 agent 状态、拉 CI 日志 ——
   因为这些动作等于本机的构建/验收权限。确实需要局域网控制就显式打开
   `allowLanControl: true`（设置页有开关与风险提示），**风险自负**。
   另外 wsl-agent 自己的 per-workspace token 由宿主半读取并注入代理请求头，
   **不再随 `/status` 下发给浏览器**（带 token 的 URL 只在显式 `?withToken=1` 时给；锁文件里那份是本机服务句柄）。
   注入面：`wslRepo` 与工作区 `root` 会拼进 WSL 命令行，因此都过白名单（非法值**拒绝启动**而不是静默兜底），
   Windows 路径一律单引号引用。

> 为什么自带围栏而不是 import：`@deepseek-ai/dsh-client-connection` **不在 profile 的 node_modules 里**
> （它被内联进 shell bundle），profile 插件解析不到它。`dsh-better-sidebar` 也是自带 `src/trust-fence.ts`。

## 路由

| 路由 | 说明 |
|---|---|
| `GET  /wsl-agent/list` | 工作区列表 + 运行状态（**不含 token**） |
| `GET  /wsl-agent/config` | 当前配置 + 落盘路径 |
| `POST /wsl-agent/config` | 保存配置并立即生效（写 `$DSH_HOME/wsl-agent.json`） |
| `POST /wsl-agent/start` | `{key}` → 派生并托管 |
| `POST /wsl-agent/stop` | `{key}` → 停托管实例；外部实例也一并停 |
| `POST /wsl-agent/restart` | `{key}` |
| `ANY  /wsl-agent/proxy/*?ws=<key>` | 反代到该工作区的 agent（token 由宿主注入） |

任何对话都可以直接调，例如：

```powershell
curl "http://127.0.0.1:3080/wsl-agent/list"
curl "http://127.0.0.1:3080/wsl-agent/proxy/status?ws=<key>"
```

## 实体机验收（推送前置）

出包成功只说明"编得过"，不说明"在路由器上跑得起来"。所以推送前多了一道人工确认：

```
本地 commit → 门禁(sync→check→test) → 出包(build <arch>…) → 【待验收】→ 人工在实体机上试
                                                      → 通过 → 自动推送 + 删除远端包 + 反馈给工作区（本地包保留）
                                                      → 打回 → 禁止推送，修完新 commit 重走
```
（多个架构时 `build` 是**并行扇出**的，见下节「触发方式」里的流水线形状。）

**按改动类型决定要走到哪一步**（判定按文件路径，与产物是否受影响对齐）：

| 改动类型 | 路径 | 门禁 check | 出包 build | 实体机验收 |
|---|---|---|---|---|
| **纯文档** | `*.md`、`docs/**`、`tasks/**` | 免 | 免 | 免（可直接推） |
| **工具改动** | `tools/**`、`.githooks/**`、`.github/**`、`.claude/**` | 跑 | **免**（Rust 没动，包与上版逐字节等同） | **免** |
| **文档+代码 / 纯代码** | `src`、`packaging`、`web_api`、`Cargo.toml` … | 跑 | 按配置 | **必须** |

**怎么验收**：完整面板最上方「实体机验收」卡片（待验收时整卡描边高亮；要验哪个提交用**产物行 / 回查行 / 卡片胶囊**点选）——
产物清单 → 「拉回产物」→ 按部署提示装到路由器 → 勾满**测试清单**、填设备/固件/备注
→ `✅ 验收通过`：随后 agent **自动推送**，推送结果与「远端包已删除几个」都直接写在卡片里
（远端包随验收删除，本地产物保留 —— 要清就在产物卡点「删除」，只有已验收的包才可删）。
清单与部署提示都在**设置**里可改。打回必须写原因，会连同 sha 一起写进日志。

**AI 参与**：AI 推送前会先读 `GET /push-check?sha=HEAD`，`OK` 才推；否则它拒绝推并说明缺什么。
你口头说"验收通过了"，AI 可以据你的话调 `POST /accept` 代记（`by` 标明来源）后再推 ——
人工反馈始终是一个显式动作，AI 不会自己认定通过。

**强制**：`.githooks/pre-push`（已入库）逐个校验推送范围内的每个提交，fail-closed：
agent 没在跑 / 没 token / 没 curl 全部拦下。每个 clone 启用一次：

```powershell
git config core.hooksPath .githooks
```

逃生口 `git push --no-verify`（会留在 shell 历史里，属于"我知道我在跳过什么"）。

验收相关端点（都挂在工作区 agent 上，经 `/wsl-agent/proxy/…?ws=<key>` 访问）：

| 端点 | 说明 |
|---|---|
| `GET  /push-check?sha=<sha>` | 能否推送 + 原因（`&plain=1` 返回纯文本 `OK/NO <原因>`，供钩子用） |
| `GET  /push-check?from=&to=` | **整段判定**：范围内每个提交逐个按类型判（纯文档自动放行），第一个不满足的**点名**返回；>200 个提交直接拒绝分批推。pre-push 钩子走这条（旧写法"提交多了只查末端"能被绕过） |
| `GET  /acceptance?sha=<sha>` | 同上（别名，语义化读取） |
| `POST /accept` | `{sha,state:passed\|failed,checks,note,reason,device,firmware}` 写验收结论；`state=passed` 会顺带**自动推送 + 删除远端包**，回包带 `remoteDeleted[]` 与 `pushed{}` |
| `GET  /status` | 运行态快照（含 `run.stages` 阶段进度、`runningList`、`gate`、`limits`、**`net`（GitHub 通道，只回缓存不探测）**）。**url 不含 token**；要带 token 的 URL 用 `?withToken=1` |
| `POST /shutdown` | **优雅退出**（token 保护）：插件「停止服务」先调它（结束进程组 / 落盘 / **释放锁**），超时才硬杀 —— Windows 上 `process.kill` 只有 TerminateProcess，直接杀会让 agent 的收尾逻辑永远不执行 |
| `GET  /gh-log?run=<id>` | **由本地 WSL 侧**拉取该 GitHub run 的日志报告（job/step 结论 + 关键错误行 + 尾部），`&tail=<n>` 调尾部行数、`&save=0` 不落盘 |
| `GET  /gh-log?sha=<sha>` | 按提交定位：自动挑该提交的 run（**优先失败的**）；没有 run 时返回可读说明（日常 push 不触发 workflow） |
| `GET  /artifacts` | 产物列表 = **WSL `dist/` ∪ 本地拉回目录**（每行带 `remote`/`local`/`localOnly`/`sizeMatch`/`del{ok,reason}`）：`&force=1` 强制现列；**TTL 内直接回快照**、同一拍的并发请求共用同一次 WSL 刷新；回包带 `at`/`ageMs`/`cached`/`refreshing`。"远端只保留最近 N 个"的删包动作**异步**执行（只看远端行、只删远端那份），且 **`&force=1` 会等它删完**（否则会看到"列表说删了、盘上还在"） |
| `POST /pull` | `{name?}` 把产物拉回本地：默认经 WSL 直接 `cp` 到 Windows `.part` 再核对字节数并 rename（不走 stdout 管道，避免 WSL1 截断）；非盘符路径才退回流式 `cat`。大小不符会删除 `.part` 并计入 `failures`，已存在的截断文件会自动重拉修复 |
| `POST /artifact-delete` | `{name\|names, scope:local\|remote\|both}` **先整份校验再动手**（非法名 → 400；**没通过验收 → 403 + `denied[]` 原因**；两种情况都**一个都不删**）。远端删除**一批一次** WSL 调用 |
| `GET  /health` | **磁盘守护**：WSL 根分区余量 + `target`/`dist`/rustup 占用 + 阈值 + 建议；**先回旧值再后台刷新**（回包带 `ageMs`/`stale`/`refreshing`，`&force=1` 才等新鲜的 `du`）。根分区不足时 **build 会拒绝启动**（判定用**现测的 `df`**，不吃老缓存）；`&plain=1` 纯文本 |
| `GET  /doctor` | **环境自检**：WSL/rustc/工具链 pin/clippy·rustfmt/交叉 target/zig/cargo-zigbuild/musl 包装/zstd/OpenWrt SDK/并发上限/远端/token/陈旧树 + **GitHub 通道**（`gh-access` 按 mode 判是否必须有可用通道；`gh-proxy`/`gh-mirror` 在对应模式下才作硬判）；失败项带可复制 hint；`&plain=1` 纯文本 |
| `GET  /net` | **GitHub 通道现场实测**：三条通道（直连/本地代理/镜像）各打一枪 + `&nodes=1` 逐个实测候选镜像节点，给出耗时表、最快的节点、以及直连不通时给 git 用的 `gitProxyArgs`；`&plain=1` 纯文本、`&force=1` 绕过 60s 缓存。结果同时进 `/status.net` 供面板显示 |
| `GET  /release/preflight?tag=vX.Y.Z` | **发版预检**（打 tag 前跑）：版本一致 / tag 是否已存在 / 该提交已推送 / 工作树干净 / 门禁+验收结论 / 体积预算 / CI 目标架构 / token；返回 `blockers`+`warnings`+`oks`+`plan`，`&plain=1` 纯文本 |

## 卸载

```powershell
dsh plugin --profile web remove dsh-wsl-agent
```

卸载时 `ctx.effect` 的 disposer 会 `terminate()` 并 `waitForExit()` 收掉托管的子进程
（`patchReload: live` 热重挂 fiber 时也走同一路径，不会重复派生）。

## 触发方式（--auto-on / 面板里的"触发方式"）

| 值 | 行为 | 适用 |
|---|---|---|
| `push` | 只有 **push 成功**推进了 `autoRef`、且本地正处在该提交上才跑 | 以远端为唯一真相 |
| `commit`（默认） | **本地 commit** 后就跑（改文件不算）—— 推之前就能发现问题 | 提交即验，配合"本地全绿才推" |
| `manual` | **什么都不自动触发**，只用面板的「本地门禁」按钮 | 完全手动掌控 |

**出不出包由"构建架构"决定，与触发方式无关**：架构为空时自动/手动门禁都只跑门禁链、不出包；
勾了架构才会在 `check`（进产物的改动还有 `test`）通过后跑 `build <arch>`。
**`test` 是门禁的一环**（不再是纯手动按钮），策略由设置里的「门禁里的 test」决定：
`product`（默认，只有进产物的改动才跑）/ `always`（一律跑）/ `never`（不跑）—— **test 不通过就不会出包**。

**流水线形状（阶段化）**：`sync`（独占第一步，把 Windows 工作树打成包解到 WSL 仓库）→ `check` → `test`
（各自成组、**串行 barrier**：共用同一份 cargo target 锁，并行只会互相等）→ `build <arch>…`（**并行扇出**：
各架构各有 `target/<triple>`，互不抢锁）。所以链要读成 `sync → check → test → build amd64 ∥ build mipsel`，
`∥` 就是"会同时跑"。并发上限 `--max-parallel`（默认 2；WSL1 高并发写文件会随机 ENOENT），
并行的 build 会按"同时几个"分摊 `CARGO_BUILD_JOBS`（`--cargo-jobs` 默认 4 是总量），**同一架构不会有两个 build 同时跑**。
任一阶段红 → **立即中断整轮**（fail-fast：已在跑的让它跑完，没轮到的标 skipped），不会带着红去出包。
**每个阶段在历史里各占一行**（动作 = `auto(<sha7>) check`、`auto(<sha7>) build mipsel`…），
于是"哪一步慢 / 哪一步红"都有各自的耗时与错误；整条链的名字写在流水线的开始日志里。
「当前任务」卡把阶段状态画成一排徽标（✔ 通过 / ⟳ 运行中 / ✖ 失败 / ⊘ 跳过），并行扇出时
**每个在跑的阶段都有自己的一行**（不会只显示一个）。

**面板状态每 10s 自我刷新一次**（`--refresh-interval`，只对打开着完整面板的 SSE 连接有意义；侧栏走 HTTP 轮询）。
早先只在"事件发生的时刻"推状态 —— 你在别的终端 push、GitHub 上跑出新 run 这类**外部变化不产生事件**，
界面就一直停在旧状态（"已推送"迟迟不亮、run 链接不出来），非得手动刷新页面。

**GitHub 链接**：面板里**每个 commit 字段都可点**（状态卡、最近任务、产物行、错误汇总、回查表）。
链接用**全 40 位 sha**（本仓库是私有库，缩写 sha 拼 `/commit/<sha>/checks` 这类子路径解析不了 → 404）；
"跑了哪几次自动化、结果如何"由 agent 走认证 API 取（token 在运行时从 git 的 credential store 读，**不落盘、不进日志**），
拿到就逐个列出真实 run 链接 + 结论，拿不到就退回通用页并如实标注，**不假装有 run**。

**GitHub 运行日志（发版排错也在 WSL 侧）**：日常 push 不触发 workflow，所以"等 CI"这件事已经不存在；
真正需要看 GitHub 的场合是**发版**（tag → `release.yml`）或任何自动化失败 —— 这时**不用 gh、也不用任何外部工具/技能**：
在完整面板「回查」区，每个 run 链接旁有 **「日志」** 按钮，点开就是一份可读报告：
run 元信息（状态/event/branch/sha/链接）→ 每个 job 的**全部 step** 及其结论（✔/✖/⊘）→ 失败 job 的**关键错误行**
（`##[error]` / `error[E…]` / `panicked at` …）→ 该 job 日志的**尾部若干行**。
原始日志按 job 落盘 `.tmp/gh-logs/<run>/<job>.txt`，报告落 `report.md`（AI 可直接读）。
命令行等价物：`GET /gh-log?run=<id>`，或用提交定位 —— `GET /gh-log?sha=<sha>`（自动挑该提交的 run，**优先失败的**）。
GitHub 的日志接口返回 zip（且匿名请求 403），agent 用 credential store 的 token 取回后自行解压（内置极简 ZIP 解析，无额外依赖）。

**推荐的本地优先流程**：触发方式设成 `commit`（或直接用 `manual` 手动点），先点
**「本地门禁」** —— 它在当前 HEAD 上跑同一条流水线，**不需要 push**；通过后再 `git push`。
若此时工作树是干净的，该提交会被记为"已门禁"，push 后**不会**为同一个提交再跑一整轮编译；
工作树有未提交改动则会提示需要重跑。

面板还提供 `cargo check` 与 `停止任务`；要跑 test / 单独某架构的 build / 清理，用「打开完整面板」。

## 本地门禁端点

`POST /wsl-agent/gate`（或经插件反代 `POST /wsl-agent/proxy/gate?ws=<key>`）——
在当前 HEAD 上跑门禁流水线，任务名 `gate(<sha7>) sync→check[→build <arch>]`，
与自动触发的 `auto(<sha7>) …` 区分得开。

## 三种流程怎么选（对应面板里的触发方式）

| 你的流程 | 触发方式 | 做法 |
|---|---|---|
| ① 本地与 GitHub 同步，跑门禁和编译 | `push` | 什么都不用点：push 成功后自动跑一轮 |
| ② **本地先门禁和编译，全过了再推** | `commit`（默认） | 本地一 commit 就自动验；或点「本地门禁」→ 通过 → 再 `git push` |
| ③ 只手动 | `manual` | 只用「本地门禁」「cargo check」「build <arch>」 |

**注意 ① 与 ② 的顺序**：`push` 是**推完才验**，`commit` 才是**验完再推**。想走"本地全绿才推"就必须用
`commit`（或 `manual`），选 `push` 等于把验证放在了推送之后。

**关于流程②的一个关键点**：如果本地门禁是在**干净工作树**上跑过、且跑的就是那个提交，那么它已经证明了
这份源码能编译通过 —— push 之后再跑一遍是**同一份源码的同一轮编译，不会多出任何信息**。
所以本地门禁成功时会把该提交记为「已门禁」，随后的 push **不会**重复跑；工作树有未提交改动时会提示
「push 后仍会重新跑一遍」，因为那时本地门禁测的并不是你要推的东西。

因此**发布版本时**剩下的动作不是"再门禁一次"，而是**用任务区的 build 跑目标架构**（amd64/arm64/armv7/mipsel）
并「拉回产物」——门禁（sync→check）与出包（build）是两件事。

## 时间显示

锁文件里的 `startedAt` 是 UTC（`toISOString()`），面板已按**浏览器本地时区**显示，不会再差 8 小时。

## 推荐流程（按使用者的实际需求）

**本地跑完整流程，全过才推；GitHub 只在发版时跑一次。**

1. 点 **「本地门禁（sync → check[→ build <架构>]）」**（按钮上会写全当前设置会跑什么），
   架构取「构建架构」设置；**留空 = 只门禁不出包**，勾了才出包（旧版会兜底 `mipsel`，已改）。
2. 全绿之后再 `git push`。因为本地门禁已在**干净工作树**上证明了这份源码能编译，
   该提交会被记为「已门禁」，**push 后不会再重复跑一遍**。
3. **GitHub 侧 push 不跑任何东西**：本仓库 `ci.yml` 只有 `workflow_call` / `workflow_dispatch`，
   `release.yml` 只绑 `v*` tag —— 推 main 不触发 workflow（已核实）。
4. **发版时**在 GitHub 上跑一次全流程（打 tag 即触发 `release.yml` 的 gate）；
   本地这边发版通常只需「拉回产物」，要出别的架构再单独点 build。

> 面板里「触发方式」的 ①/②/③ 就是对应这三种用法；上表把机制名换成了流程名，避免歧义。

> 最后更新：2026-09-13 06:55