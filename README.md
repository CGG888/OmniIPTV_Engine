<p align="center">
  <img src="logo-horizontal.svg" alt="OmniIPTV Engine" width="420">
</p>

# OmniIPTV Engine

**面向家庭 / 小型场景的 IPTV 智能网关**：把运营商的组播与单播源转成普通 HTTP，供 VLC、电视、手机直接播放；自带 Web 控制台。

[![License: GPL v2](https://img.shields.io/badge/License-GPL--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.98.1-orange.svg)](rust-toolchain.toml)

---

## 能力与现状

| 能力 | 现状 |
|------|------|
| 组播转 HTTP（`/rtp/`、`/udp/`、`/live/`） | ✅ 已接线：公网单端口（front server）；入向用户态收包 → 每订阅者管道 → 出向 `splice()` 到 TCP（半零拷贝） |
| 单播 / 回看代理（`/http/*`、`/rtsp/*`） | ✅ 已接线：播放器请求头全量透传；回看时间参数可按配置重写 |
| 多源容错 | ✅ 已接线：no-data 看门狗自动切源 + 熔断 / 防抖 |
| 运营商 FCC 快速换台（`?fcc=<ip>:<port>`） | ✅ 已接线（电信 / 中兴制式） |
| Web 控制台 / 状态页 / REST / WebSocket | ✅ 已接线：编译期内嵌 `/console`、`/status`、`/ws` |
| EPG（抓取、XMLTV 导出、台标本地托管） | ✅ 已接线，由 `[epg].enabled` 总开关门控（默认关） |
| M3U 导入 / 导出（`/iptv.m3u`、`/iptv.json`） | ✅ 已接线 |
| 回看标签（导入 / 导出） | ✅ 已接线：M3U 的 `catchup` / `catchup-source` / `catchup-days` 导入时保留（不再丢弃），控制台频道列表显示「回看」徽章，`/iptv.m3u`、`/iptv.json` 对**单播**源重新生成这些标签；模板只把 origin 换成引擎，播放器占位符 `${(b)…}`/`${(e)…}` 原样保留。其它未识别的 `#EXTINF` 属性也一并保留。**纯组播频道不生成任何回放标签**；清单没给模板时可选 `[timeshift] catchup_fallback`（默认关）按 `seek_name`/`seek_end_name` 给单播源自动合成 |
| 本地 GOP 快刷、RTP Jitter Buffer、SMPTE 2022-1 FEC | ⚠️ 仅 `qos_engine` 库代码，**不是主二进制依赖、不在发布产物内**，未接入取流路径 |
| 时移三模 Router、本地滚动录制 | ⚠️ 库实现未接线（回看 seek 参数重写已接线） |

> 逐配置键的“已接线 / 仅解析”真值见 `config.toml.example` 内的 NOTE 标注。
> 现役 Web UI 是引擎内嵌页；`frontend/`（Vue 3 骨架）不参与构建，改动不进产物。

## 架构

```text
播放器 ──HTTP──> front server（公网唯一端口，出向 splice()）
                   ├── /rtp/ /udp/ /live/  → IGMP join + 组播收流
                   └── 其余请求 ──> 内嵌 axum（仅 127.0.0.1）
                                      ├── REST / WebSocket + 内嵌 /console /status
                                      ├── SQLite（sqlx）
                                      └── 单播 /http/ /rtsp/ 代理
```

| Crate | 职责 |
|-------|------|
| `src` | 主二进制：CLI、日志、启动编排 |
| `core_network` | IGMP join、组播收流、front server、splice 转发、FCC 信令、源准入策略 |
| `web_api` | Axum REST / WebSocket、内嵌控制台与状态页、EPG 管理、导入导出 |
| `core_logic` | 配置解析、数据库迁移、故障转移、EPG 匹配、时移参数处理 |
| `qos_engine` | Jitter Buffer / FEC / GOP 快刷（库实现，未接入运行路径） |

## 快速开始

**依赖**：Linux（依赖 `splice()`、IGMP 等系统调用，**Windows 无法编译**）+ Rust（版本由 `rust-toolchain.toml` 固定）。

```bash
cargo build --release

cp config.toml.example config.toml
# 按你的网络修改 multicast_interface / unicast_interface（多网卡网关必设后者）

./target/release/omniiptv-engine --config config.toml
```

启动后：

- 控制台 `http://<主机>:8080/console` —— 导入 M3U、管理频道、看设置
- 播放器直接用 `http://<主机>:8080/rtp/239.77.0.119:5146`（`/udp/` 为 udpxy 兼容写法）

**命令行参数**

| 参数 | 说明 |
|------|------|
| `-c, --config <PATH>` | 配置文件路径（默认 `config.toml`；文件不存在则用内置默认值启动） |
| `-b, --bind <ADDR>` | 覆盖 `[server]` 的监听地址，如 `0.0.0.0:8080` |
| `-d, --debug` | 调试日志 |
| `--db-repair` | 修复损坏的 SQLite 库（原文件另存为 `<path>.corrupt-<时间戳>`） |

## 部署

### OpenWrt（预编译包）

产物是 musl 静态二进制，解压即用，配置在 `/etc/omniiptv/config.toml`：

```sh
tar -C / -xzf omniiptv-engine-<版本>-openwrt-<架构>.tar.gz
/etc/init.d/omniiptv-engine enable
/etc/init.d/omniiptv-engine start
```

- 预编译包由 GitHub Actions 输出，见 [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases)。
  **当前 `release.yml` 仅启用 `amd64`**，其余架构（x86_32 / arm64 / armv7 / armv6 / armv5）已在 `ALL_TARGETS` 中注释，验证通过后取消注释即可恢复。
- **MIPS（ramips / ath79 等）**：Rust stable 不再提供 MIPS 预编译 std，自动化无法出包。请用 OpenWrt SDK 源码编译 —— 把 `packaging/openwrt/` 下的 `Makefile` 与 `omniiptv-engine.init` 放入 SDK 的 `package/omniiptv-engine/`，执行 `make package/omniiptv-engine/compile`；打包细节见 `packaging/openwrt/package-static.sh`。

### Linux（systemd）

```sh
systemd-sysusers packaging/systemd/omniiptv-engine.sysusers      # 创建 omniiptv 服务账号
install -m755 target/release/omniiptv-engine /usr/local/bin/
install -m644 packaging/systemd/omniiptv-engine.service /etc/systemd/system/
install -d /etc/omniiptv && install -m644 config.toml /etc/omniiptv/config.toml
systemctl daemon-reload && systemctl enable --now omniiptv-engine
```

## 配置

配置模板见 [`config.toml.example`](config.toml.example)（每个键都带接线状态 NOTE）。几个要点：

- **默认路径**：配置 `config.toml`（打包版在 `/etc/omniiptv/config.toml`），数据目录 `/var/lib/omniiptv`（SQLite 库与台标），日志目录 `/var/log/omniiptv`。数据目录请放在可写存储上，勿用 NAND 闪存。
- **网卡**：`multicast_interface` 走组播；`unicast_interface` 决定单播 / 回看的出网网卡（多网卡网关必须指向 IPTV 专网口，否则上游只应答专网源 IP）；`fcc_interface` 供运营商 FCC 使用。
- **生效时机**：直接改 `config.toml` 需**重启进程**（唯一例外：`igmp_leave_delay_ms` 经控制台保存后即时热更新）。
- **在线调整**：控制台「设置」页可改自动切源看门狗、熔断、日志级别（进程内即时生效，重启回退），以及若干开关与 EPG 总开关（持久化到数据库）。
- **管理鉴权**：`[server] admin_token_mode = off | write | all`（默认 `off`；**键在 `[server]`，不在 `[server.security]`**）。`write` 拦所有写方法与敏感读（`/api/config*`、`/api/logs*`、`/api/diag*`、`/api/status`、`/api/settings`、`/api/plugins*`，外加两个非写方法但不安全的入口 `GET /api/import*` 与 `/ws`）；`all` 再加拦其余读接口（频道、接口列表、metrics、EPG 查询等）。**两个页面本身（`/console`、`/status`）在任何模式下都免 token**：登录弹窗就在页面里，拦掉页面会让登出后再也进不来（真实踩过的坑）。token 三载体：`?admin_token=`、Cookie `omniiptv_admin_token`、UA `OMNITOKEN/<token>`；控制台 / 状态页右上角「管理员登录」会把它写进本机 Cookie。播放与导出接口始终免 token。控制台「设置 → 服务器 / 网络参数 → 管理鉴权」可直接切换模式、填写或**一键生成**随机 token（令牌不回显；开启时会先确认并把新令牌存进当前浏览器 Cookie，保存后仍需重启进程生效）。
- **未接线小节**：`[splice]`、`[qos]`、`[server.security]` 的 CORS / 限流、`[timeshift]` 三模 Router、`[epg]` 部分键 —— 改了不会改变行为，勿按“配了就生效”预期。

## 接口一览

| 类别 | 路径 |
|------|------|
| 页面 | `/console`（控制台）、`/status`（连接状态）、`/ws`（WebSocket 推送） |
| 播放 | `/stream/:id`、`/rtp/:addr`、`/udp/:addr`、`/live/:addr`、`/http/*addr`、`/rtsp/*addr` |
| 导出 | `/iptv.m3u`、`/iptv.m3u8`、`/iptv.json`、`/epg.xml(.gz)`、`/epg`(DIYP)、`/logos/*` |
| 健康与状态 | `/api/health`、`/api/status`、`/api/diag`、`/api/metrics`（Prometheus） |
| 频道 | `/api/channels`(+CRUD、`/switch`、`/stream`、`/dedupe-sources`)、`/api/import/m3u` |
| 配置 | `/api/config`、`/api/config/file`(+`backups`/`restore`/`default`/`fields`)、`/api/settings`、`/api/network/interfaces` |
| EPG | `/api/epg/match`、`/api/epg/program`、`/api/epg/coverage`、`/api/epg/admin/*`、`/api/epg/capacity` |
| 日志 | `/api/logs` |

> 完整字段与调用方式见 [`tasks/docs/开发参考.md`](tasks/docs/开发参考.md)（开发期权威文档）。

## 文档

| 文档 | 内容 |
|------|------|
| [`tasks/docs/开发参考.md`](tasks/docs/开发参考.md) | API 全清单、config 结构、CLI、代码地图 |
| [`tasks/docs/任务台账.md`](tasks/docs/任务台账.md) | 当前迭代与活跃任务 |
| [`tasks/docs/文档更新日志.md`](tasks/docs/文档更新日志.md) | 变更历史 |
| `docs/配置文件与已实现功能对照分析报告.md` | 逐配置键接线真值（**仅本机，不入库**） |

## 许可证

本项目基于 **GNU General Public License v2.0（GPL v2）** 开源，完整协议见 [LICENSE](LICENSE)。

- ✅ 可商用：企业内部部署、基于本软件提供收费转码 / 咨询服务、销售含本软件的硬件
- ⚠️ 分发或修改时必须公开对应源代码，且不得闭源后再销售

> 以上为通俗摘要，权利义务以 [LICENSE](LICENSE) 原文为准。

---

> 最后更新：2026-10-15 17:51
