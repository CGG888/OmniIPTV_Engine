<p align="center">
  <img src="logo-horizontal.svg" alt="OmniIPTV Engine" width="400">
</p>

<p align="center">
  <b>把运营商 IPTV 的组播和单播，变成任何播放器都能直接打开的 HTTP 流</b><br>
  <sub>一个静态二进制 · 一个端口 · OpenWrt 与 Linux 通用</sub>
</p>

<p align="center">
  <a href="https://github.com/CGG888/OmniIPTV_Engine/releases/latest"><img src="https://img.shields.io/github/v/release/CGG888/OmniIPTV_Engine?style=flat-square&label=release" alt="release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--2.0-blue?style=flat-square" alt="license"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-1.98.1-orange?style=flat-square" alt="rust"></a>
  <img src="https://img.shields.io/badge/openwrt-opkg%20%7C%20apk-1f8f3a?style=flat-square" alt="openwrt">
  <img src="https://img.shields.io/badge/arch-amd64%20%C2%B7%20x86__32%20%C2%B7%20arm64%20%C2%B7%20armv7%20%C2%B7%20mipsel-6e7681?style=flat-square" alt="arch">
</p>

<p align="center">
  <a href="https://cgg888.github.io/OmniIPTV_Engine/">官网与部署指南</a> ·
  <a href="DISCLAIMER.md">使用须知</a> ·
  <a href="CONTRIBUTING.md">参与贡献</a> ·
  <a href="tasks/docs/使用参考.md">使用参考</a> ·
  <a href="tasks/docs/开发参考.md">开发参考</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="https://github.com/CGG888/OmniIPTV_Engine/issues">问题反馈</a>
</p>

家庭 / 小型场景的 IPTV 智能网关。它站在**机顶盒的位置**登录运营商门户、拿到频道与回看地址，
再把组播和单播统一转成普通 HTTP，VLC、电视、手机、TVBox 直接就能看。

## ✨ 功能一览

| | 能力 | 说明 |
|---|------|------|
| 📡 | **组播转 HTTP** | `/rtp/` `/udp/` `/live/`（兼容 udpxy 写法）：用户态收包 → 每订阅者管道 → 出向 `splice()` 半零拷贝，对外只开一个端口 |
| 🔁 | **单播 / 回看代理** | `/http/*` `/rtsp/*` 转发非敏感播放器请求头并剥离会话认证头；回看参数按配置重写，`/status` 区分直播 / 时移 / 回看 |
| 🛡️ | **多源容错** | no-data 看门狗自动切源 + 熔断 / 防抖；一个频道可挂多条源（组播在前、单播在后） |
| ⚡ | **运营商 FCC 快速换台** | `/rtp/…?fcc=<ip>:<port>`（电信 / 中兴制式）：交接窗口缺帧就丢弃等下一个 IDR——宁可一次约 2 秒冻结，也不把坏窗口交给解码器 |
| 🏢 | **运营商门户抓取** | EDS 鉴权（账号 + 机顶盒 MAC）→ `getchannellistHWCTC` 频道清单 → 标准 M3U；支持**按间隔自动重抓并替换频道库** |
| 🖥️ | **控制台 / 状态页** | `/console` 管频道、接口与播放源，`/status` 看实时会话与资源占用，二者编译期内嵌 |
| 📺 | **播放列表与 EPG** | `/iptv.m3u`、`/iptv.json`、`/epg.xml`（XMLTV）、`/epg`（DIYP 兼容）、台标本地托管 `/logos` |
| 🔒 | **管理鉴权** | `off` / `write` / `all` 三档，`?admin_token=` / Cookie / UA 三种载体；页面本身免 token |
| 🧩 | **OpenWrt 集成** | LuCI「服务 → OmniIPTV」壳：起停、自启、改端口、看 token、检查更新与升级；`.ipk` / `.apk` 双格式 |

## 🧪 实测环境

| 地区 / 运营商 | 已验证 | 备注 |
|---|---|---|
| **广东东莞电信** | 运营商鉴权抓取（181 频道）、**频道库自动更新**、组播 + FCC 起播、回看 / 时移、EPG 与台标 | 主测试线路。自动更新按接口的 `interval_min` 到点重抓并应用，`0` 表示只手动；手动「抓取」= 抓取后直接应用 |
| **湖南常德电信** | 组播播放、FCC 快速起播、回看 / 时移 | 该线路未涉及运营商鉴权抓取与自动更新 |

> 可用能力随地区、机顶盒制式与运营商策略而异；华为制式 FCC、时移三模路由等尚未接线，见下节。

## ⚠️ 能力边界

不说"支持一切"，这里写清楚哪些是真正接进数据通路的：

| 已接线 | 仅解析 / 库实现，未接线 |
|---|---|
| 组播 / 单播 / 回看代理、FCC（电信·中兴制式）、EDS 鉴权抓取与自动刷新、EPG 导出与台标本地托管、多源自动切换、管理鉴权、控制台与状态页、LuCI 壳与安装/升级脚本 | 华为制式 FCC、时移三模 Router（`default_mode` / `local_rolling` / `http_template`）、QoS（FEC / Jitter）、`[splice]` 调参、CORS 与限流、部分 `[logging]` 键、`igmp_version` 等 IGMP 调参 |

逐键口径以 `config.toml.example` 的 NOTE 与 [开发参考](tasks/docs/开发参考.md) 为准。

## 🚀 快速开始

### OpenWrt 一键安装（推荐）

```sh
uclient-fetch -q -O - https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh | sh
```

脚本是交互式的，依次会问：

1. **GitHub 访问方式**：1) 直连 2) `gh-proxy.com` 3) `ghfast.top`（国内通常选 2 或 3）；
2. 自动检查 `opkg` / `apk`、设备架构与下载工具；
3. 已安装过时提示当前版本，确认后按**更新**处理（配置与数据库保留）；
4. 取最新版本（也可指定版本号）→ 列资产 → 下载 → 校验 `sha256` → 装包 → 迁移配置 → 重启服务。

非交互（脚本 / 自动化）与预演：

```sh
uclient-fetch -q -O /tmp/omniiptv-install.sh https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh
sh /tmp/omniiptv-install.sh -y -m ghfast -v 0.1.11   # 免交互、走镜像、锁版本
sh /tmp/omniiptv-install.sh --check -m ghfast        # 只列出会装哪些资产，不安装
```

参数：`-m direct|ghproxy|ghfast`、`-v <版本>`、`--check`、`--no-luci`、`-y`、`--allow-unverified`、`-b <url>`（局域网镜像，路由器完全连不上 GitHub 时用）。
无终端（cron / CI）时脚本不会提问，直接走 GitHub 官方源装最新版。装好后 LuCI 的「服务 → OmniIPTV」也能检查更新并升级（API 依次尝试直连 → ghfast.top → gh-proxy.com → ghproxy.com）。

如果当前版本的 LuCI「检查更新 / 安装更新」无法完成升级（仍显示旧版本的升级成功提示、最新版下安装按钮仍可点击、点击无响应或请求超时），请直接运行本脚本并用 `-v <版本>` 指定目标版本。脚本会按设备架构下载引擎与 LuCI 包、校验 SHA-256 后更新，保留配置与数据库；升级到 `v0.1.10` 或更高版本后再使用 LuCI 页面的一键升级。

### 手动安装

产物是 musl 静态二进制与标准包，版本号与 [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases) 一致：

```sh
# tar.gz（配置在 /etc/omniiptv/config.toml）
tar -C / -xzf omniiptv-engine-<版本>-openwrt-<架构>.tar.gz
/etc/init.d/omniiptv-engine enable
/etc/init.d/omniiptv-engine start

# 或包管理器：.ipk（opkg ≤ 24.10 / iStoreOS）
opkg install omniiptv-engine_<版本>_<架构>.ipk luci-app-omniiptv_<版本>_all.ipk

# .apk（apk-tools 3，OpenWrt 25.12+）：Release 资产名中的架构为 x86_64 / aarch64_generic / noarch
apk add --allow-untrusted ./omniiptv-engine-<版本>-r0-<架构>.apk ./luci-app-omniiptv-<版本>-r0-noarch.apk
```

发版矩阵默认 `core`（amd64 / x86_32 / arm64 / armv7 出 tar.gz + ipk/apk）与独立 MIPS job；MIPS 用 OpenWrt SDK 自行编译（`packaging/openwrt/`）。

普通 tag 发版只发布本仓库的 GitHub Release，不再自动向 iStore 或其他仓库提交。iStore 同步保留为
**手动、显式选择加入**：由维护者在 Actions 手动触发工作流并勾选 `sync_istore` 后，才校验 x86_64、aarch64 的
ipk/apk 与图标、元数据，再以独立分支 PR 分别提交到 `istoreos/istore-repo`（软件包，目标 `pending`）和
`istoreos/openwrt-app-meta`（应用元数据，目标 `main`）。自动化只写 fork 分支、不直推上游也不自动合并；
上游审核合并后才在 iStore 上架。历史上已发布的旧资产不改名。维护者配置、产物映射和手动提交说明见
[iStore 上架与发版联动](packaging/istore/README.md)。

### Linux（systemd）与源码构建

```sh
systemd-sysusers packaging/systemd/omniiptv-engine.sysusers
install -m755 target/release/omniiptv-engine /usr/local/bin/
install -m644 packaging/systemd/omniiptv-engine.service /etc/systemd/system/
install -d /etc/omniiptv && install -m644 config.toml /etc/omniiptv/config.toml
systemctl daemon-reload && systemctl enable --now omniiptv-engine
```

源码构建依赖 Linux（`splice()`、IGMP）与 `rust-toolchain.toml` 固定的 Rust 版本：`cargo build --release`，再把 `config.toml.example` 复制为 `config.toml` 并改网卡。

## 📺 播放器接入

| 接法 | 地址 | 说明 |
|------|------|------|
| **M3U 订阅（推荐）** | `http://<主机>:8080/iptv.m3u` | 多源、质量标签、回看标签齐全；`/iptv.m3u8` 同义 |
| JSON 列表 | `/iptv.json` | TVBox / 影视壳风格 |
| TXT 列表 | `/iptv.txt` | 纯文本 `频道名,URL`，默认 `分组,#genre#`；不支持回看/台标/EPG |
| EPG | `/epg.xml`（或 `/epg.xml.gz`） | XMLTV；M3U 头里已写 `x-tvg-url` |

导出地址保留 `legacy` 与 `play` 两种风格：`?style=legacy|play` 可强制指定；不带时跟随 `[playback] export_style`（默认 `play`=`/play/<频道key>[/<源key>]` 短地址，隐藏运营商地址/账号参数，需 `symbolic_enabled=true`）；`legacy`=引擎代理的运营商原始地址/参数（显式配置 `export_style="legacy"` 或关闭 `symbolic_enabled` 才匿名输出；默认 play 下匿名访问 `?style=legacy` 返回 403，需管理员 token）。控制台「对外接口」提供 6 个入口（M3U/JSON/TXT × 默认/Key 模式）并各有独立开关。

回看需要播放器支持 `catchup` / `catchup-source` 模板（SrcBox、Televizo 等），细节见 [使用参考](tasks/docs/使用参考.md)。

## ⚙️ 配置要点

- 配置 `config.toml`（打包版 `/etc/omniiptv/config.toml`），数据目录 `/var/lib/omniiptv`（勿放 NAND），日志 `/var/log/omniiptv`。
- 多网卡网关必须设 `unicast_interface`（指向 IPTV 专网口），组播走 `multicast_interface`。
- 改 `config.toml` 后需**重启进程**；控制台「设置」页里的网络热参数与端口可即时生效（保存后按提示重启）。
- 管理鉴权在 `[server] admin_token_mode`（`off` / `write` / `all`），控制台「设置 → 服务器 / 网络参数」可切换并一键生成 token。
- 可选 `[playback]`（默认 `symbolic_enabled = true`、`export_style = "play"`、`include_https = false`）：提供 `/play/<频道key>[/<源key>]` 符号播放地址，默认导出短地址（运营商地址/账号参数由引擎注入、不再出现在列表）。旧地址与 `legacy` 原始地址导出始终保留：把 `export_style` 设为 `"legacy"` 即可显式启用匿名 legacy（也可由管理员 token 预览 `?style=legacy`）。控制台「对外接口」可按入口独立开关 6 种导出。
- 公开媒体数据面资源约束：`[network] stream_idle_timeout_secs`（默认 30 秒，0 关闭）、`stream_slow_min_kbps`（默认 32 kbit/s，0 关闭）、`stream_slow_grace_secs`（默认 15 秒）；只按无进展/滑动窗口平均吞吐断开慢或死客户端，合法直播长连接不会因总时长被误杀。

回看 / 时移、常见问题、接口一览、架构与鉴权细节见 [使用参考](tasks/docs/使用参考.md)。

## 📖 文档

| 文档 | 内容 |
|------|------|
| [使用须知与免责声明](DISCLAIMER.md) | 合法授权边界、部署安全、AI 辅助排障须知、风险与责任限制 |
| [贡献指南](CONTRIBUTING.md) | 开发环境、构建与测试、提交 / PR 规范、脱敏清单 |
| [行为准则](CODE_OF_CONDUCT.md) | 社区期望、不可接受的行为、举报与处理 |
| [安全政策](SECURITY.md) | 支持版本、私下报告漏洞、研究边界、部署加固建议 |
| [使用参考](tasks/docs/使用参考.md) | 回看 / 时移、常见问题、接口一览、架构、配置详解 |
| [开发参考](tasks/docs/开发参考.md) | API 全清单、config 结构、CLI、代码地图 |
| [iStore 上架与发版联动](packaging/istore/README.md) | 手动勾选 `sync_istore` 后提交包/元数据 PR、PAT 配置、包名架构与故障处理 |
| [CHANGELOG](CHANGELOG.md) | 版本变更 |
| [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases) | 各架构产物与 sha256 清单 |

## 📄 开源许可

本项目基于 **GNU General Public License v2.0（GPL v2）** 开源，完整协议见 [LICENSE](LICENSE)：可商用部署与销售含本软件的硬件；分发或修改时必须公开对应源代码，且不得闭源后再销售。

---

> 最后更新：2026-12-25 16:36
