# 更新日志

面向使用者的版本说明。发版时 `release.yml` 会取本文对应版本的段落作为 Release 说明，
所以**每个版本的标题必须写成 `## [<版本号>] - <日期>`**，段落正文用 Markdown 列表即可。

## [0.1.8] - 2026-12-20

### 修复

- **LuCI 点「安装更新」报 `XHR request timed out`，升级却在后台继续**：下载和安装改由独立后台任务执行，
  按钮只负责立即启动任务；页面持续显示下载量、校验、安装与重启进度。原来同步等待整段下载，
  超过 rpcd 的 30 秒请求时限后界面误报失败，但孤立进程仍可能替换程序并重启服务。
  下载失败、校验失败、归档无效或新程序不可运行时会清理临时文件并保留或回滚原程序，含令牌的临时请求配置也不再遗留。
  如果启动请求的 XHR 超时但后台任务在运行，页面以任务状态为准，不再误报失败。

### 升级提示

- 使用 `0.1.6` / `0.1.7` 且遇到升级页超时的设备，请用安装脚本升级到 `0.1.8`（或手动替换 LuCI 插件包）后再使用页面一键升级；
  更新器自身在旧版里有同步等待缺陷，不能仅靠页面上的一次重试消除。

## [0.1.7] - 2026-12-20

### 修复

- **FCC 单播切组播的花屏、画面定住与时间戳跳变**：单播健康时先稳定播放约 8 秒，再选择干净的切换点进入组播；
  组播有丢包时保留可用的完整前缀帧和缓冲的关键帧后缀，压缩跨缺口的媒体时钟，并同步修正 PES、PCR 时间戳与连续性计数器。
  同时修正切点时钟基准与状态页的 FCC 活动标签。
- **控制台保存元数据偶发 404**：同时支持 `PATCH /api/channels/:id` 与兼容入口
  `PATCH /api/channels/:id/meta`，并补齐路由级回归测试。
- **新装配置一启动就提示 schema drift**：示例配置补齐 `[meta] schema_version` 与
  `timeshift.catchup_fallback` 默认值，并增加示例与运行时 schema 不漂移测试。
- **无法创建部分 IPTV 接口**：补齐接口记录的创建时间字段，修复插入失败。
- **便携包解压兼容性**：归档根目录可遍历、属主归一化，安装说明可直接读取。
- **安装脚本取不到最新版本或下载缓存名不匹配**：最新版查询增加无需 API 的兜底，缓存使用本地文件名，
  并补齐首次请求前的认证配置文件。

### 新增与改进

- **地区化频道与地方补全**：IPTV 接口区分官方与补充角色，支持按地区或仅凭地址导入地方补全；补全条目不再局限于单一
  `group-title`，按频道名归入央视、卫视、4K、地方、少儿、广州、深圳等分组，`CCTV-5` 与 `CCTV-5+` 保持独立。
- **多来源隔离与回看导出**：官方与补充来源按接口角色、归属、地区隔离；FCC 与回看模板按来源保存、继承和导出，
  不再把一个来源的设置串到同频道的其他来源。
- **编辑意图与安全匹配**：刷新和补全尊重显式锁定的频道元数据；接口刷新保留上次成功应用状态并防止重复并发导入；
  自动切换可按策略选源，接口删除、换角色或换服务地区时只回收自己拥有的来源。
- **日常使用文档**：新增完整使用参考与更简洁的 README，部署与脚本升级入口保持可查。

### 升级提示

- 从 `0.1.6` 或更早版本升级可直接使用 LuCI 检查更新或运行安装脚本并指定 `-v 0.1.7`，数据库与配置会保留。
- 旧配置若有 schema 警告，可用 `omniiptv-engine --config-migrate` 备份并补齐；新装示例已对齐当前 schema，
  不需要再手工补 `[meta]` 与 `catchup_fallback`。
- EPG 默认抓取时刻与新建 IPTV 接口的 `interval_min` 默认值保持原有行为；本次没有改变这两项默认值。

## [0.1.6] - 2026-12-12

### 新增

- **LuCI 控制台可一键升级**：`检查更新` 走 GitHub Release API，拿到版本号、资产地址与 sha256 后可直接安装；
  支持 `直连 → ghfast.top → gh-proxy.com → ghproxy.com` 多通道回退，国内线路不再需要一个能直连 GitHub 的机器。
- **私有仓库令牌**：把带 `repo` 权限的 PAT 写进 `/etc/omniiptv/update.token`（`chmod 600`），
  检查更新与下载资产都走带 `Authorization` 的 API 请求；令牌只放进请求头，绝不发给公共镜像。
- **`.apk` 打包**（apk-tools 3，OpenWrt 25.12+）与 `.ipk` 并列输出，`install.sh` 按设备的包管理器自动选择。
- **多架构发版**：`amd64 / x86_32 / arm64 / armv7 / armv6 / armv5` 再加上独立的 `mipsel_24kc`，
  每个架构同时产出 `tar.gz` 与包管理器产物，统一汇总 `sha256sums.txt`。

### 修复

- **升级会把引擎换成 init 脚本**：发布 tar.gz 里 `/etc/init.d/omniiptv-engine` 与 `/usr/local/bin/omniiptv-engine`
  同名，旧逻辑用 `find | head -n1` 选中了前者，升级后服务直接起不来。现在优先固定路径、校验 ELF 魔数，
  替换后跑 `--version` 冒烟，失败自动回滚 `.prev`。
- **慢链路下载被 HTTP/2 重置**：`curl: (92) HTTP/2 stream 1 reset by server`。资产下载改走 HTTP/1.1 并带 3 次重试。
- **镜像前缀被静默跳过**：旧代码用空前缀表示直连，shell 分词会直接吞掉，导致"镜像列表"里永远没有直连；
  改为 `direct` 命名映射。
- **没有匹配资产时脚本中止**：`set -e` 下 `grep -o` 无匹配会退出，改为容忍空结果并给出可读错误。
- **LuCI 服务控制按钮无效**：`ui` 的点击回调里 `this` 不是元素，改用 `e.currentTarget`。
- **设置页保存端口后引擎不重启**：保存非热更新字段后自动重启并等待引擎恢复；新增「重启引擎」按钮
  （`POST /api/admin/restart`，进程内拉起 init 脚本，实测约 2 秒后恢复响应）。

### 变更

- 配置新增 `[meta] schema_version`；`omniiptv-engine --config-check` 报告缺失/未知键，`--config-migrate` 补齐并备份，
  `--config-export` 输出规范化配置。旧配置恢复、升级迁移都能对齐到当前 schema。
- `omniiptvctl` 增加 `upgrade-check / upgrade / check / migrate` 子命令，LuCI 页面与命令行行为一致。

### 安装

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh && sh /tmp/omniiptv-install.sh -v 0.1.6
```

详细步骤（镜像、私有仓库、手动安装）见 [README 的部署一节](README.md#部署)。

## [0.1.5] - 2026-12-12

### 新增

- **OpenWrt 管理壳**：LuCI「服务 → OmniIPTV」页面（运行状态、启停/自启、管理令牌、访问端口、
  升级/卸载、命令行等价入口），服务由 procd 托管。
- **`omniiptvctl`**：`status / start / stop / restart / enable / disable / version / token / url / set-port / check / migrate`，
  LuCI 与命令行共用同一套实现。
- **配置 schema 治理**：`[meta] schema_version`、`--config-check`、`--config-migrate`、`--config-export`。
- **FCC 全链路**：运营商 FCC 地址自动发现（手工配置 → 门户播报 → 媒体地址推导）、
  `?fcc=` 注入、渠道管理 FCC 字段、导入/导出/播放一致。
- **频道分组**：央视 / CGTN / 卫视 / 港澳 / 地方 / 广东 / 4K / 少儿 / 其他，导入时自动归类。

### 修复

- 频道编辑对话框丢失元数据、EPG 列缺失。
- 时移 refetch 后回落、FCC 地址为空导致组播起播慢。

> 最后更新：2026-12-20 01:42
