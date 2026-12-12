# 更新日志

面向使用者的版本说明。发版时 `release.yml` 会取本文对应版本的段落作为 Release 说明，
所以**每个版本的标题必须写成 `## [<版本号>] - <日期>`**，段落正文用 Markdown 列表即可。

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

> 最后更新：2026-12-12 19:05
