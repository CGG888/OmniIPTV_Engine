<p align="center">
  <img src="logo-horizontal.svg" alt="OmniIPTV Engine" width="420">
</p>

# OmniIPTV Engine

**家庭 / 小型场景的 IPTV 智能网关**：把运营商的组播与单播（含回看）转成普通 HTTP，供 VLC、电视、手机直接播放；自带 Web 控制台与状态页，一条命令装进 OpenWrt 路由。

[![License: GPL v2](https://img.shields.io/badge/License-GPL--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.98.1-orange.svg)](rust-toolchain.toml)
[![Releases](https://img.shields.io/github/v/release/CGG888/OmniIPTV_Engine?label=release)](https://github.com/CGG888/OmniIPTV_Engine/releases)

## ✨ 核心功能

- 📡 **组播转 HTTP**：`/rtp/`、`/udp/`、`/live/`（兼容 udpxy 写法）。入向用户态收包 → 每订阅者管道 → 出向 `splice()`（半零拷贝），公网只暴露一个端口。
- 🔁 **单播 / 回看代理**：`/http/*`、`/rtsp/*`，播放器请求头全量透传；回看时间参数可按配置重写；`/status` 区分直播 / 时移 / 回看。
- 🛡️ **多源容错**：no-data 看门狗自动切源 + 熔断 / 防抖；一个频道可挂多条源（组播在前、单播在后）。
- ⚡ **运营商 FCC 快速换台**：`/rtp/…?fcc=<ip>:<port>`（电信 / 中兴制式，实机验证）。交接窗口缺帧就丢弃等下一个 IDR —— 宁可一次约 2 秒冻结，也不把坏窗口交给解码器。
- 🏢 **运营商门户抓取**：EDS 鉴权（账号 + 机顶盒 MAC）→ `getchannellistHWCTC` 频道清单（实机 181 条）→ 标准 M3U，含质量标签、多源与回看模板。
- 🖥️ **Web 控制台 / 状态页 / REST / WebSocket**：编译期内嵌，`/console` 管频道、接口与播放源，`/status` 看实时播放会话与资源占用。
- 📺 **播放列表与 EPG**：`/iptv.m3u`、`/iptv.json`、`/epg.xml`（XMLTV）、`/epg`（DIYP）、台标本地托管（`/logos`）。
- 🔒 **管理鉴权**：`off | write | all` 三档，`?admin_token=` / Cookie / UA 三种载体；页面本身免 token。

> 逐配置键的"已接线 / 仅解析"以 `config.toml.example` 的 NOTE 为准。

## 🚀 快速开始

### OpenWrt 一键安装（推荐）

```sh
uclient-fetch -q -O - https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh | sh
```

脚本是交互式的，依次问：

1. **GitHub 访问方式**：1) 直连 2) `gh-proxy.com` 3) `ghfast.top`（国内建议 2 或 3）；
2. 自动检查 `opkg` / `apk`、设备架构与下载工具；
3. 已安装过时提示当前版本，确认后按更新处理（配置与数据库保留）；
4. 取最新版本（也可指定版本号）→ 列资产 → 下载 → 校验 `sha256` → 装包 → 迁移配置 → 重启服务。

非交互（脚本 / 自动化）：

```sh
uclient-fetch -q -O /tmp/omniiptv-install.sh https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh
sh /tmp/omniiptv-install.sh -y -m ghfast -v 0.1.6    # 免交互、走镜像、锁版本
sh /tmp/omniiptv-install.sh --check -m ghfast        # 只列出会装哪些资产
```

参数：`-m direct|ghproxy|ghfast`、`-v <版本>`、`--check`、`--no-luci`、`-y`、`--allow-unverified`、`-b <url>`（局域网镜像，路由器完全连不上 GitHub 时用）。
装好后 LuCI 的「服务 → OmniIPTV」也能检查更新并升级（API 依次尝试直连 → ghfast.top → gh-proxy.com → ghproxy.com）。

### 手动安装

产物是 musl 静态二进制 / 标准包，版本号与 [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases) 一致：

```sh
# tar.gz（配置在 /etc/omniiptv/config.toml）
tar -C / -xzf omniiptv-engine-<版本>-openwrt-<架构>.tar.gz
/etc/init.d/omniiptv-engine enable
/etc/init.d/omniiptv-engine start

# 或包管理器：.ipk（opkg）/ .apk（apk-tools 3，OpenWrt 25.12+）
opkg install omniiptv-engine_<版本>_<架构>.ipk luci-app-omniiptv_<版本>_all.ipk
```

发版矩阵默认 `core`（amd64 / x86_32 / arm64 / armv7 出 tar.gz + ipk/apk）与独立 MIPS job；MIPS 需自行用 OpenWrt SDK 编译（`packaging/openwrt/`）。

### Linux（systemd）与源码构建

```sh
systemd-sysusers packaging/systemd/omniiptv-engine.sysusers
install -m755 target/release/omniiptv-engine /usr/local/bin/
install -m644 packaging/systemd/omniiptv-engine.service /etc/systemd/system/
install -d /etc/omniiptv && install -m644 config.toml /etc/omniiptv/config.toml
systemctl daemon-reload && systemctl enable --now omniiptv-engine
```

源码构建依赖 Linux（`splice()`、IGMP 等）与 `rust-toolchain.toml` 固定的 Rust 版本：`cargo build --release`，然后 `cp config.toml.example config.toml` 并改网卡。

## 📺 播放器接入

| 接法 | 地址 | 说明 |
|------|------|------|
| **M3U 订阅（推荐）** | `http://<主机>:8080/iptv.m3u` | 多源、质量标签、回看标签齐全；`/iptv.m3u8` 同义 |
| JSON 列表 | `/iptv.json` | TVBox / 影视壳风格 |
| EPG | `/epg.xml`（或 `/epg.xml.gz`） | XMLTV；M3U 头里已写 `x-tvg-url` |

回看需要支持 `catchup` / `catchup-source` 模板的播放器（SrcBox、Televizo 等），细节见 [使用参考](tasks/docs/使用参考.md)。

## ⚙️ 配置要点

- 配置 `config.toml`（打包版 `/etc/omniiptv/config.toml`），数据目录 `/var/lib/omniiptv`（勿用 NAND），日志 `/var/log/omniiptv`。
- 多网卡网关必须设 `unicast_interface`（指向 IPTV 专网口），组播走 `multicast_interface`。
- 改 `config.toml` 后需**重启进程**；控制台「设置」页的若干项可即时生效。
- 管理鉴权在 `[server] admin_token_mode`（`off` / `write` / `all`），控制台「设置 → 服务器 / 网络参数」可切换与一键生成 token。

完整说明（回看 / 时移、常见问题、接口一览、架构、鉴权细节）见 [使用参考](tasks/docs/使用参考.md)。

## 📖 文档

| 文档 | 内容 |
|------|------|
| [使用参考](tasks/docs/使用参考.md) | 回看 / 时移、常见问题、接口一览、架构、配置详解 |
| [开发参考](tasks/docs/开发参考.md) | API 全清单、config 结构、CLI、代码地图 |
| [CHANGELOG](CHANGELOG.md) | 版本变更 |
| [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases) | 各架构产物与 sha256 清单 |

## 📄 开源许可

本项目基于 **GNU General Public License v2.0（GPL v2）** 开源，完整协议见 [LICENSE](LICENSE)：可商用部署与销售含本软件的硬件；分发或修改时必须公开对应源代码，且不得闭源后再销售。

---

> 最后更新：2026-12-13 00:30
