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

## 安装

```powershell
# 1) 装成本地 profile 层（file: 指向本目录）
dsh plugin --profile web add file:"D:\github\OmniIPTV Engine\omni-iptv-engine\tools\dsh-wsl-agent"

# 2) 新增 bundle 层改变了启动组合，需要重启一次 dsh web 才生效
#    （之后只改本插件源码/补丁属 patchReload: live 范围，热重挂即可）
```

装完在 **Settings → Plugins** 应能看到 `dsh-wsl-agent`，状态 `active`。

> 未验证项：`dsh plugin add file:<本地目录>` 之后 bundle 行的 `name` 能否解析到被链接的包。
> 本包的**宿主半就是包根导出**（`exports["."]`），照 `@liustack/modlens` 的先例，这是能走通的形式。
> 若解析失败，退路是手工在 `~/.dsh/profiles/web/cordis.patch.yml` 加一行：

```yaml
- insert:
    - id: dsh-wsl-agent
      name: 'dsh-wsl-agent'
```

## 配置

默认自动取**本插件所在仓库**作为一个工作区。要显式配置，在 profile 补丁里给插件的 `config`：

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
