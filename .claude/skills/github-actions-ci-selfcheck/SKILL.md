---
name: github-actions-ci-selfcheck
description: （已废弃，2026-09-12）原 push→CI 自查流程技能。日常 push main 已不触发任何 workflow，流程改由 WSL 门禁插件负责；本文件仅作历史留存，不应被引用为流程事实源。触发场景（历史）：推送后自查 GitHub Actions 至终态并交付产物。
---

# GitHub Actions CI Self-Check（OmniIPTV Engine 项目技能）

> ## ⚠️ 已废弃（2026-09-12 起）—— 不要按本文件执行
>
> 日常 `push main` / PR **已不触发任何 workflow**（`ci.yml` 只有 `workflow_call` / `workflow_dispatch`；
> `release.yml` 只绑 `v*` tag + 手动 dispatch），所以"push 后等 CI 自查"这个场景**本身已不存在**。
> 现在的流程事实源是：
> - **AGENTS.md §6/§7** —— 推送前置 = 本地 WSL 门禁 + 按改动类型的实体机验收；判定唯一来源是 agent 的 `GET /push-check`；
> - **`tools/dsh-wsl-agent/README.md`** —— DSH 左侧栏「WSL 门禁」插件：门禁链/实时进度/错误分类/产物/验收卡片；
> - 发版（tag → `release.yml`）时的 CI 结果自查见 `tasks/docs/开发参考.md`「发版 CI 结果自查（仅发版需要）」。
>
> 本文件**仅作历史留存**（记录当年 push→CI 自查的分阶段做法），不再是流程依据，也不应被任何文档引用为事实源。

适用范围（历史）：本仓库（OmniIPTV_Engine）。仓库红线以根目录 `AGENTS.md` 为准（§5 文档/台账、§6 提交与 CI 自查、§7 变更纪律）；凭据唯一来源为本机 `~/.git-credentials`，token 只进进程环境，禁止写入文件/URL，禁止向第三方镜像发送认证流量。

工具位置约定：本技能依赖的本地工具位于**仓库的上一级 `.tmp/`**（与 `omni-iptv-engine/` 平级，不入库），即 `../.tmp/`；若缺失按文末「工具自举」重建。

## 1) Phase 0 — 触发判定
- 用 `git diff <prev>..HEAD --name-only` 判定是否含代码/内嵌 UI（`cargo`、`web_api/assets/**`、图标/品牌等）。仅文档（`*.md`、`docs/**`、`tasks/**`）→ CI 不触发，**不启 watcher**，直接走 §6 收尾。
- 记录**完整 40 位** head_sha（短 sha 会查不到 run）。

## 2) 网络路由（Ping 前置 + 分级兜底）
沙箱禁 ICMP → 用 TCP/TLS 轻量请求测 RTT（每候选超时 ≤4s、总预算 ≤10s），取“成功 + 最小 RTT”。

- 候选顺序：**① 直连 → ② 本地代理 `127.0.0.1:10808` → ③ gh-proxy 公共镜像**（按 RTT 最优；镜像：`https://gh-proxy.org/`、`https://v4.gh-proxy.org`、`https://v6.gh-proxy.org`、`https://cdn.gh-proxy.org/`、`https://axisnow.gh-proxy.org/`；用法=镜像前缀+原 URL）。
- **认证流（Actions run/artifacts/logs，私有仓库）只走 ①/②**；③ 公共镜像仅用于免认证读取。① ② 皆不通且任务需要认证 → **停止自动轮询，回报用户人工确认**（不把 token 送镜像）。
- 探测结果按 (repo, 目标) 缓存约 5–10 分钟；失败自动切次优线路。

## 3) Watcher（后台 job，勿前台阻塞）
优先 gh（`../.tmp/tools/gh/bin/gh.exe`）：
- 封装 `../.tmp/gh_wrap.ps1`：读 `~/.git-credentials` 最长 github token → `GITHUB_TOKEN` 注入 → **直连优先，失败自动走代理 10808** 重试一次。
- `../.tmp/ci_watch_gh.ps1 -Sha <full-sha>`：`gh api .../actions/runs?head_sha=` + `--jq ... @tsv` 轮询至全部 completed；输出 run/结论、产物、`RUN_PAGE`；结果落盘 `../.tmp/ci_last_result.txt`。
- 回退 `../.tmp/ci_watch.py`（python urllib + 代理 10808）。
- 同一 (repo, sha) 不重复起 job；启动新 watcher 前 kill 旧任务。

## 4) 失败处置（不打扰用户）
- `gh run view <id> --log-failed`（经 gh_wrap）；超长日志按 step 分块、`--json`/annotation 优先，避免撑爆上下文。
- 修复 → 重推 → 回到 §1。限速/5xx → 指数退避（20s→60s→120s）；403 → 提示补 token 权限。

## 5) Success 交付（模板，commit id 必带）
`commit <short>/<full>` + `CI run <id> success` + `Build run <id>` + 产物名/artifact id + `RUN_PAGE` 链接 + 部署步骤（OpenWrt：覆盖 `/usr/local/bin/omniiptv-engine` → `/etc/init.d/omniiptv-engine restart`）+ 验证清单。**弹出询问用户本地验证**；未收到 OK 前不得宣称完成。

## 6) 收尾（AGENTS §5/§7）
- 任务清单项**随完成即时勾选**（`- [ ]`→`- [x]`）并备注 commit，不攒到收尾；用户验证 OK 后：`tasks/todo.md`（仅本机）补 Review(commit+时间)——**若仍存在未勾项且无原因说明，不得宣称完成**；`tasks/docs/文档更新日志.md` 追加行；`tasks/docs/开发参考.md` 同步事实；`tasks/docs/经验与教训.md` 记教训；被改 `.md` 维护末尾 `> 最后更新：YYYY-MM-DD HH:MM`。
- 收尾必盘点后台 job：无关即 kill、相关先收结果；不留 running/stopping。
- 提交英文 `type: subject`；目标 remote 恒为 `github`。

## 7) 工具自举（../.tmp 不入库，缺失即重建）
- gh 缺失：python+代理下载官方 `gh_*_windows_amd64.zip` 解压到 `../.tmp/tools/gh`。
- `gh_wrap.ps1`/`ci_watch_gh.ps1`/`ci_watch.py` 缺失：按上述要点重建（直连→代理→镜像分级、TSV 解析、结果落盘）。
- 环境陷阱：PowerShell 5.1 脚本需 UTF-8 BOM；native 参数含逗号要整串引号；顶层 JSON 数组用 `gh api --jq @tsv` 解析。

## 8) 流程自检（阶段边界，防过程偏差）
- 每个阶段边界（实施每笔 commit 前 / push 前 / CI 终态 / 收尾）重锚定：AGENTS §4–§6 + `tasks/todo.md` 最新清单勾选态；发现偏差先纠正再前进。
- 量化兜底：距上次自锚 ≥ 20 回合（重输出回合按 10 计）或上下文 ~50% 时重读 AGENTS §4–§6（不整读）；阶段边界与事件触发仍整读。
- 清单项**随完成即时勾选**并备注 commit；用户转向方案/语义时先回 AGENTS+任务清单登记，再动实现。
- 收尾时若存在未勾项且无原因说明 → **不得宣称完成**，先补正（与 AGENTS §5「收尾自检」一致）。

> 最后更新：2026-09-12 23:30（标记废弃：日常推送改由 WSL 门禁插件接管，本技能不再被引用）
