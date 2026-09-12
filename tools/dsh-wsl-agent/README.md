# dsh-wsl-agent

把 `tools/wsl-agent.mjs` 从「每次对话里开一个后台任务」变成**每个工作区一份的常驻服务**，
由 DSH 主进程托管，并在**左侧栏**给一个入口，可启动 / 停止 / 重启。

## 为什么能"用主进程"而不是对话里的后台进程

DSH 里 `dsh web` 挂载**一棵**插件树，整个 GUI（含全部对话）就是**一个 Node 进程**。
会话是进程内的 scope，不是进程。profile patch 插入的插件行**只挂载一次**，
生命周期 = 该进程 —— 所以这里托管的 wsl-agent 跨全部对话存活，也不随对话结束而消失。

边界（刻意的）：重启 `dsh web` 才会丢；换个端口再开一个 `dsh web` 是另一个进程，会有另一份。

## 文件

| 文件 | 作用 |
|---|---|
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

> 未验证项：`dsh plugin add file:<本地目录>` 之后 bundle 行的 `name` 能否解析到被链接的包。
> 本包的**宿主半就是包根导出**（`exports["."]`），照 `@liustack/modlens` 的先例，这是能走通的形式。
> 若解析失败，退路是手工在 `~/.dsh/profiles/web/cordis.patch.yml` 加一行：

```yaml
- insert:
    - id: dsh-wsl-agent
      name: 'dsh-wsl-agent'
```

## 设置（推荐：在面板里改）

打开左栏「WSL 门禁」→ 面板底部 **设置**，可改：自动门禁开关、`autoRef`、`autoArch`、
`trustedHosts`、以及**工作区列表（增删）**。保存即生效（工作区增删会立即起停对应服务），
**不用重启 `dsh web`**。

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
        workspaces:
          - name: omni-iptv-engine
            root: 'D:\github\OmniIPTV Engine\omni-iptv-engine'
            wslRepo: omni-build        # WSL 侧的构建副本名（$HOME/<wslRepo>）
            auto: true                 # 自动门禁：只在 push 推进 autoRef 后触发
            autoRef: github/main
            autoArch: mipsel           # 可空
```

## 安全（两条必须知道的）

1. **本部署的 webserver 开在 `0.0.0.0`**（`~/.dsh/profiles/web/cordis.patch.yml` 里为局域网访问刻意开的），
   而 wsl-agent 绑 `127.0.0.1`。所以面板**不能**裸 iframe 指 `127.0.0.1:<port>`（局域网客户端上那是客户端自己），
   一切都走宿主的 `/wsl-agent/*` **反向代理**。这也顺带实现了「工作区中的都能调用」。
2. 自定义路由挂在你自己的 webserver 上，框架的信任围栏只覆盖 `/api`，所以本插件
   **自带一份围栏**（`host-core.js` 的 `checkTrust`，复刻 `@deepseek-ai/dsh-client-connection`
   的 `api-request-trust` 语义：Host 必须是回环或 `trustedHosts`，且 Origin/Referer/Sec-Fetch-Site
   出现时必须同源）。**它不是鉴权层**；真正的票据是 wsl-agent 自己的 per-workspace token，
   而那个 token **只由宿主半读取并注入到代理请求头里，不下发给浏览器**。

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

## 卸载

```powershell
dsh plugin --profile web remove dsh-wsl-agent
```

卸载时 `ctx.effect` 的 disposer 会 `terminate()` 并 `waitForExit()` 收掉托管的子进程
（`patchReload: live` 热重挂 fiber 时也走同一路径，不会重复派生）。

## 触发方式（--auto-on / 面板里的"触发方式"）

| 值 | 行为 | 适用 |
|---|---|---|
| `push`（默认） | 只有 **push 成功**推进了 `autoRef`、且本地正处在该提交上才跑 | 以远端为唯一真相 |
| `commit` | **本地 commit** 后就跑（改文件不算） | 提交即验 |
| `manual` | **什么都不自动触发**，只用面板的「本地门禁」按钮 | 完全手动掌控 |

**推荐的本地优先流程**（也是加这个开关的原因）：把触发方式设成 `push`，先点
**「本地门禁（不推送）」** —— 它在当前 HEAD 上跑同一条流水线（`sync → check → build <arch>`），
**不需要 push**；编译通过后再 `git push`。若此时工作树是干净的，该提交会被记为"已门禁"，
push 后**不会**为同一个提交再跑一整轮编译；工作树有未提交改动则会提示 you 需要重跑。

面板还提供 `cargo check` 与 `停止任务`；要跑 test / 单独某架构的 build / 清理，用「打开完整面板」。

## 本地门禁端点

`POST /wsl-agent/gate`（或经插件反代 `POST /wsl-agent/proxy/gate?ws=<key>`）——
在当前 HEAD 上跑完整门禁流水线，任务名为 `gate(<sha7>)`，与自动触发的 `auto(<sha7>)` 区分得开。

## 三种流程怎么选（对应面板里的触发方式）

| 你的流程 | 触发方式 | 做法 |
|---|---|---|
| ① 本地与 GitHub 同步，跑门禁和编译 | `push` | 什么都不用点：push 成功后自动跑一轮 |
| ② **本地先门禁和编译，全过了再推** | `push`（默认） | 先点「本地门禁」→ 通过 → 再 `git push` |
| ③ 只手动 | `manual` | 只用「本地门禁」「cargo check」「build <arch>」 |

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

1. 点 **「本地门禁（全流程 check+build）」** —— 它就是 `sync → check → build <架构>`，
   架构取「附加架构」设置，未配则默认 `mipsel`（`--gate-arch` 可改）。
2. 全绿之后再 `git push`。因为本地门禁已在**干净工作树**上证明了这份源码能编译，
   该提交会被记为「已门禁」，**push 后不会再重复跑一遍**。
3. **GitHub 侧 push 不跑任何东西**：本仓库 `ci.yml` 只有 `workflow_call` / `workflow_dispatch`，
   `release.yml` 只绑 `v*` tag —— 推 main 不触发 workflow（已核实）。
4. **发版时**在 GitHub 上跑一次全流程（打 tag 即触发 `release.yml` 的 gate）；
   本地这边发版通常只需「拉回产物」，要出别的架构再单独点 build。

> 面板里「触发方式」的 ①/②/③ 就是对应这三种用法；上表把机制名换成了流程名，避免歧义。