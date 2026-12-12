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
| 运营商 FCC 快速换台（`?fcc=<ip>:<port>`） | ✅ 已接线（电信 / 中兴制式）；单播突发与组播是同一路编码流，交接窗口只要缺帧就丢弃并等下一个随机访问帧（宁可一次约 2 秒冻结，也不把坏窗口交给解码器）；`?fcc_handover=live` 为不追平模式 |
| Web 控制台 / 状态页 / REST / WebSocket | ✅ 已接线：编译期内嵌 `/console`、`/status`、`/ws` |
| EPG（抓取、XMLTV 导出、台标本地托管） | ✅ 已接线，由 `[epg].enabled` 总开关门控（默认关） |
| M3U 导入 / 导出（`/iptv.m3u`、`/iptv.json`） | ✅ 已接线 |
| 回看标签（导入 / 导出） | ✅ 已接线：`catchup` / `catchup-source` / `catchup-days` 随源保存，`/iptv.m3u`、`/iptv.json` 原样输出；模板只把 origin 换成引擎，播放器占位符 `${(b)…}`/`${(e)…}` 保留。**回看能力来自运营商**：引擎只解析、生成与代理，不录制历史节目。同一频道的**每条条目（含组播行）都写同一份回看模板**，`catchup-days` 取门户值与 **7 天**的较大值；多单播源时按质量（UHD → HD → SD，同级取存储顺序第一条）选回看链接。清单没给模板时可选 `[timeshift] catchup_fallback`（默认关）给单播源合成参数段 |
| IPTV 接口（运营商 EDS 鉴权抓取） | ✅ 已接线：EDS 302 → OAuth `authorize`（EncryToken）→ `token` 交换 → `getchannellistHWCTC.jsp`，用运营商账号 + 机顶盒 MAC 直取门户频道清单（实机 181 条）；解析组播/单播源与质量标签、生成标准 M3U、`fetch?apply=1` 整域替换入库 |
| 状态页播放会话 | ✅ 已接线：组播订阅与单播/回看合并成一张表，**直播 / 时移 / 回看**三态、1-based 源序号、流格式（TS-over-RTP / RTSP·RTP-over-TCP / TS-over-HTTP），可按客户端断开单播会话 |
| 本地 GOP 快刷、RTP Jitter Buffer、SMPTE 2022-1 FEC | ⚠️ 仅 `qos_engine` 库代码，**不是主二进制依赖、不在发布产物内**，未接入取流路径 |
| 时移三模 Router、本地滚动录制 | ⚠️ 库实现未接线（回看 seek 参数重写已接线） |

> 逐配置键的“已接线 / 仅解析”真值见 `config.toml.example` 内的 NOTE 标注。
> 现役 Web UI 是引擎内嵌页；`frontend/`（Vue 3 骨架）不参与构建，改动不进产物。

## 回看与时移

回看 / 时移的能力**来自运营商门户**，引擎不录制、不存储历史节目，只做解析、生成与代理：

1. **抓取 / 导入时拿到模板**：门户页 `CTCSetConfig('Channel', …)` 里的时段回看地址解析成源级 `catchup` / `catchup-source` / `catchup-days`；手动导入的 M3U 也保留这些属性（其它未识别的 `#EXTINF` 属性一并保留）。
2. **导出的列表让播放器知道怎么回看**：`/iptv.m3u` 给同一频道的**每条条目**（组播行也写）输出 `catchup="default"` + `catchup-source="<引擎地址>/rtsp/…&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}"` + `catchup-days="7"`。模板只把 origin 换成引擎，播放器占位符原样保留；同一频道有多个单播源时按质量（UHD → HD → SD，同级取存储顺序第一条）挑一条作回看链接。
3. **播放时**：播放器把 `${(b)…}` / `${(e)…}` 换成正起止时间，请求 `/rtsp/…` 或 `/http/…`；引擎按普通单播代理转发到运营商时移服务器（`[timeshift] seek_*` 仅在需要改写参数时介入）。`/status` 按时间参数判定：起点是今天 → **时移**，起点早于今天 → **回看**。
4. **窗口**：`catchup-days` 取门户 `TimeShiftLength` 与 **7 天**的较大值；超出运营商实际保留期的请求会被上游拒绝 —— 这是运营商策略，引擎补不了。
5. **时效**：单播 / 回看地址里的 `accountinfo`（含抓取时刻与本机出口 IP）会过期，通常按天失效；因此 IPTV 接口的 apply 采用**整域替换**（先删本接口域旧源再写入）。组播地址长期不变，过期只会影响单播，重新抓取一次即可。
6. **播放器要求**：需要支持 `catchup` / `catchup-source` 模板的 IPTV 播放器（SrcBox、Televizo 等）；VLC 一类普通播放器不读这两个属性，只能直播。播放器自己也会缓存 EPG（SrcBox 约 12 小时、缓存里不含过期判断），换了 EPG 或看不到回看列表时先清播放器缓存。
7. **未接线**：`[timeshift]` 三模（HTTP 模板 / RTSP 桥接 / SSD 本地滚动）与本地录制仍是库实现 —— 引擎不能“自己录、自己回看”。

## 常见问题

| 现象 | 排查顺序 |
|------|----------|
| 列表里没有回看徽标 / 播放器不给回看 | ① 该频道门户是否提供时移（`TimeShiftLength`>0）；② 播放器是否支持 `catchup-source`；③ 播放器 EPG 缓存是否是旧的 |
| 回看点了没反应 / 报错 | ① 时段是否超出运营商保留期；② `accountinfo` 是否过期（重抓接口即可）；③ `/status` 里该请求是否出现在“单播 / 回看”表 |
| 单播 / 回看突然全部失效 | 单播地址带时效，重抓该 IPTV 接口（整域替换会清掉旧源） |
| 4K 频道 FCC 换台时卡一下 | 修好花屏后的预期代价：等下一个 IDR（约 2 秒）；要更短的冻结需要另做“交接点对齐到帧边界” |
| EPG 空 / 台标缺失 | ① EPG 总开关与抓取任务；② 台标模板 `{key}` 是否命中图标库命名；③ 播放器缓存 |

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

**用运营商 IPTV 账号从零跑通（推荐路径）**

1. 控制台「对外接口」→ 新建接口：获取方式选**运营商鉴权**，填账号、密码、机顶盒 MAC，绑定网卡填 IPTV 专网口（如 `pppoe-IPTV`），先点「测试鉴权」确认链路（应返回门户地址、频道数）。
2. 「保存并抓取」→ 得到标准 M3U 预览（可「预览原始列表」复制）；确认频道数、质量标签（`组播-HD-50fps` 一类）与回看字段。
3. 「导入频道库」→ 到「频道管理」核对频道、多源、回看徽章；到「EPG / 台标」打开 EPG 并选台标模板（如 `https://gcore.jsdelivr.net/gh/taksssss/tv/icon/{key}.png`）。
4. 播放器订阅 `http://<主机>:8080/iptv.m3u`：EPG 头已指向 `/epg.xml`，台标走 `/logos`。IPTV 接口可设置定时抓取（默认按天），单播 `accountinfo` 过期后重抓即恢复。

**命令行参数**

| 参数 | 说明 |
|------|------|
| `-c, --config <PATH>` | 配置文件路径（默认 `config.toml`；文件不存在则用内置默认值启动） |
| `-b, --bind <ADDR>` | 覆盖 `[server]` 的监听地址，如 `0.0.0.0:8080` |
| `-d, --debug` | 调试日志 |
| `--db-repair` | 修复损坏的 SQLite 库（原文件另存为 `<path>.corrupt-<时间戳>`） |

## 部署

### OpenWrt 一键安装（推荐）

安装脚本放在仓库里：[`packaging/openwrt/install.sh`](packaging/openwrt/install.sh)。它是唯一真源——不作为 Release 资产、也不由 Actions 生成，所以一次失败的发版不会留下过期脚本。

**仓库已公开，一条命令**（路由器自带 `uclient-fetch`；有 `curl` 时把 `uclient-fetch -q -O -` 换成 `curl -fsSL` 即可）：

```sh
uclient-fetch -q -O - https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh | sh
```

脚本是**交互式**的，第一次运行依次问：

1. **GitHub 访问方式**：1) 直连 2) `gh-proxy.com` 3) `ghfast.top`（国内线路建议选 2 或 3）；
2. 自动**检查环境**（`opkg`/`apk`、设备架构、下载工具）；
3. **已安装过**时提示当前版本，确认后按更新处理（配置与数据库保留）；
4. 取**最新版本**（也可输入别的版本号），列出**将安装的资产**，确认后下载 → 校验 `sha256` → 装包 → 迁移配置 → 重启服务。

非交互（脚本/自动化）：

```sh
uclient-fetch -q -O /tmp/omniiptv-install.sh https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh
sh /tmp/omniiptv-install.sh -y -m ghfast -v 0.1.6        # 免交互、走镜像、锁版本
sh /tmp/omniiptv-install.sh --check -m ghfast            # 只列出会装哪些资产
```

常用参数：`-m direct|ghproxy|ghfast`（访问方式）、`-v <版本>`（锁版本）、`--check`（只看计划）、`--no-luci`（只装引擎）、`-y`（不提问）、`--allow-unverified`（清单缺 sha256 时放行）、`-b <url>`（局域网镜像）。

**路由器彻底连不上 GitHub**：在任一台能上网的机器上把 Release 资产（`*.ipk`/`*.apk` 与 `sha256sums.txt`）放进一个目录并起 HTTP 服务，让路由器从镜像装：

```sh
# 那台机器
python3 -m http.server 8099
# 路由器
sh /tmp/omniiptv-install.sh -b http://<那台机器>:8099 -v 0.1.6 -m direct
```

装好之后，LuCI 的「服务 → OmniIPTV」也能检查更新并升级：API 依次尝试**直连 → `ghfast.top` → `gh-proxy.com` → `ghproxy.com`**；公开仓库无需 token，私有 fork 才需要把带 `repo` 权限的 PAT 写进 `/etc/omniiptv/update.token`（`chmod 600`）。升级会校验 Release 资产的 sha256 `digest`，再替换二进制、迁移配置并重启服务。

### OpenWrt 手动安装

产物是 musl 静态二进制，解压即用，配置在 `/etc/omniiptv/config.toml`：

```sh
tar -C / -xzf omniiptv-engine-<版本>-openwrt-<架构>.tar.gz
/etc/init.d/omniiptv-engine enable
/etc/init.d/omniiptv-engine start
```

也可以用包管理器装 `.ipk`（opkg）或 `.apk`（apk-tools 3，OpenWrt 25.12+），版本号与 Release 一致。

- 预编译包由 GitHub Actions 输出，见 [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases)；
  `release.yml` 的 `ALL_TARGETS` 覆盖 `amd64 / x86_32 / arm64 / armv7 / armv6 / armv5`（MIPS 24kec 由独立 job 出包），
  发版时按 `targets` 输入选择 `core`（默认）或 `full`。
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
| 对外接口（运营商抓取） | `/api/iptv/interfaces`(+CRUD)、`/api/iptv/interfaces/preview`、`/api/iptv/interfaces/auth-test`、`/api/iptv/interfaces/:id/fetch?apply=1&replace=1` |
| 播放会话 | `POST /api/stream/disconnect-unicast`（按客户端断开单播 / 回看） |
| 健康与状态 | `/api/health`、`/api/status`、`/api/diag`、`/api/metrics`（Prometheus） |
| 频道 | `/api/channels`(+CRUD、`/switch`、`/stream`、`/dedupe-sources`)、`/api/import/m3u` |
| 配置 | `/api/config`、`/api/config/file`(+`backups`/`restore`/`default`/`fields`)、`/api/settings`、`/api/network/interfaces` |
| EPG | `/api/epg/match`、`/api/epg/program`、`/api/epg/coverage`、`/api/epg/admin/*`、`/api/epg/capacity` |
| 日志 | `/api/logs` |

> 完整字段与调用方式见 [`tasks/docs/开发参考.md`](tasks/docs/开发参考.md)（开发期权威文档）。

## 播放器接入方式

播放器只需要下面这些**只读、免令牌**的地址（控制台与状态页是给人看的，不需要给播放器）：

| 接法 | 地址 | 说明 |
|------|------|------|
| **M3U 订阅（推荐）** | `http://<主机>:8080/iptv.m3u` | 一个频道多条源（组播在前、单播在后），带 `tvg-id` / `tvg-logo` / `group-title`、质量标签与回看标签；`/iptv.m3u8` 同义 |
| M3U 变体 | `/iptv.m3u?simple=1`、`/iptv.m3u?name=indexed` | 精简属性 / 同名源追加序号 |
| JSON 列表 | `/iptv.json` | TVBox、影视壳风格：`name` / `url` / `logo` / `group` / `tvg` / `sources[]` |
| EPG | `/epg.xml`（或 `/epg.xml.gz`） | XMLTV；M3U 头里已写 `x-tvg-url`，多数播放器会自动取；DIYP 类播放器用 `/epg?ch=频道&date=YYYY-MM-DD` |
| 台标 | `/logos/<key>` | 本地托管（`[epg.logo] mode = "local"` 时），M3U 的 `tvg-logo` 直接指向这里 |

回看 / 时移：列表里同一频道的**每条条目**（含组播行）都写了 `catchup="default"` + `catchup-source` + `catchup-days`（窗口取运营商 `TimeShiftLength` 与 7 天较大值），播放器按 `catchup-source` 的 `${(b)…}` / `${(e)…}` 模板展开时间后走引擎的 `/rtsp/*` 或 `/http/*`。

### XTream Codes 兼容（方案，尚未实现）

不少播放器（TiviMate、IPTV Pro、Sparkle 等）更习惯"Xtream Codes 账号"接法：只填服务器地址 + 用户名 + 密码。标准协议要求四个入口：

| 入口 | 用途 | 计划映射 |
|------|------|----------|
| `/player_api.php?username=&password=` | 认证 + `get_live_categories` / `get_live_streams`（含 `get_short_epg`） | `stream_id` = 频道 id，`category_id` = 频道分组，`epg_channel_id` = `tvg-id`，`tv_archive` / `tv_archive_duration` 由该频道的回看源推导 |
| `/get.php?username=&password=&type=m3u_plus&output=ts` | 生成 M3U（同上字段） | 复用现有 M3U 导出，只把播放地址换成 `/live/{user}/{pass}/{id}.ts` |
| `/xmltv.php?username=&password=` | XMLTV EPG | 直接复用 `/epg.xml`（可选 `prev_days` / `next_days`） |
| `/live/{user}/{pass}/{id}.ts` | 播放地址 | 302 到 `/stream/{id}`（个别播放器不跟 302 时再改为反代） |

> 现状：**未实现**。落地前需要先确认三件事：①凭据来源（控制台生成一对随机只读账号，还是复用 `admin_token`？）；②播放地址用 302 还是反代；③是否要一并支持 `m3u.json` / `txt` 这两种非标准列表（我们已有 `/iptv.json`，纯文本列表可以加 `?format=txt`）。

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

> 最后更新：2026-12-12 19:50
