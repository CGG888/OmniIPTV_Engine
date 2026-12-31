# 更新日志

面向使用者的版本说明。发版时 `release.yml` 会取本文对应版本的段落作为 Release 说明，
所以**每个版本的标题必须写成 `## [<版本号>] - <日期>`**，段落正文用 Markdown 列表即可。

## [0.1.14] - 2027-01-01

### 运营商数据与门户适配器（重点）

- **门户档案扩至 17 个、认证类型扩至 8 种**：在原有 `gd` / `hn` / `sc` / `hi` / `sh` 基础上新增
  `gdcm`（广东移动）、`bj-unicom`（北京联通）、`sd-unicom`（山东联通）、`sd-epg`（山东广电 EPG-only）、
  `he-telecom`（河北电信）、`hb-telecom`（湖北电信）、`js-telecom`（江苏电信）、`js-mobile`（江苏移动）、
  `cq-telecom`（重庆电信）、`gz-telecom`（贵州电信）、`jx-telecom`（江西电信）、`jl-telecom`（吉林电信）；
  新增认证类型 `hwctc_3des`（华为 HWCTC/HWCU 3DES-EDE3-ECB / DES-ECB）、`noauth_json`（免认证 JSON 清单）、
  `portal_login`（配置驱动登录 → 会话 / 令牌 → 频道 JSON / SetConfig）、`epg_only`（EPG-only XMLTV）。
- **地区覆盖**：共 14 个省级行政区、218 条地区条目，其中 **214 条 `supported=1`**（电信 12 省 147 城、
  移动 2 省 34 城、联通 2 省 17 城、广电 1 省 16 城），4 条占位 `supported=0`（广东东莞 / 广州联通、
  湖南常德移动 / 联通，可在控制台「运营商数据」编辑地区条目打开「已支持」开关）。新增档案与地区默认启用，
  适配器已实现；除已有实机记录的广东 / 湖南 / 海南外，其余档案仍需按当地线路补充配置并实测（如
  `portal_login` 登录路径 / 字段、`noauth_json` 的 `channels_url`、`hwctc_3des` 的 EDS / key、`epg_only` 的 `epg_xmltv_url`）。
- **海南电信（`hi`）**：贡献者 PR #6 的修复随本版本发布（GBK 频道名、`ChannelSDP` 单播回看源、FCC 识别、
  EPG 并发与过期重登录）；全省 19 个市县统一引用 `hi` 档案并开放匹配；回看需配置
  `[network] upstream_private_allowlist = ["10.255.0.0/16"]`，升级后需重抓频道与 EPG。
- **上海 / 四川**：`SH/310100` 已开放匹配（`sh` / `zte_sh_smg`，需配置 `rsa_private_key_pem`，待专网实测）；
  四川 21 个地市州已开放匹配（`sc` 仍为 `eds_oauth_des3` 占位，四川 HWCTC 专用档案与 EPG 适配待接入）。
- **控制台「运营商数据」**：新增使用说明（数据源 URL 更新 / 导出 / 导入数据包、地区支持开关与新增条目指引）；
  新增运营商来源的省份 / 城市 / 运营商改为三级联动并自动匹配门户档案（新建 / 编辑每次变更都联动），
  命中暂不支持或无地区条目时弹窗引导到「运营商数据」编辑地区条目打开「已支持」开关。

### 补全源网络路径与线路绑定

- **补全源抓取恒走外部公网**：抓取客户端强制不绑定专网抓取网卡与门户 DNS；历史补全源行中的
  `bind_interface` / `dns_server` 由启动迁移清空，保留线路绑定；创建 / 更新时传入非空抓取网卡或 DNS 返回 400。
- **补全源必须绑定唯一运营商线路**：线路绑定只用于播放出口、频道合并与 FCC / 台标继承；无法解析或存在多线路
  歧义时直接报错，并校验线路具备可用的组播 / 单播 / FCC 播放网卡。播放侧显式 `line_id` 对应线路缺失 / 停用时
  fail-closed，不再按位置回退其他线路；补全源抓取时剥离旧 URL 的 `iface@` 前缀与 `fcc_iface=`。
- **控制台补全源表单**：线路绑定必选（未选时保存拦截），卡片展示关联线路、拉取网络（外部公网）与播放网络
  （线路专网网卡）；播放出口按源元数据与线路绑定解析（`line_bindings`），兼容旧 URL 前缀。

### 导出、FCC 与控制台

- **M3U 默认导出风格改为 `legacy`**：默认 `/iptv.m3u` 输出引擎代理地址（组播 `/rtp/`、HTTP 单播 `/http/`、
  RTSP 单播 `/rtsp/`），并补充 HTTP / RTSP 单播导出测试；Key 模式改为显式 `?style=play` 或
  `[playback] export_style = "play"` 启用（显式 play 下匿名 `?style=legacy` 仍返回 403，可用管理员 token 预览）。
- **官方接口 FCC 自动更新**：官方接口抓取时门户公告的 FCC 地址 / 端口优先于已存值并自动写回（`portal` 来源
  覆盖旧值，`derived` 仅在空时填充，补全源手填值仍优先）；湖南常德实测人为改错后抓取自动恢复门户公告值。
- **运营商鉴权页**：「＋ 新增运营商来源」按钮移到「刷新列表」右侧；输入表单默认隐藏，新增 / 编辑显示、
  取消 / 保存后隐藏（与线路绑定编辑器一致）；启用开关默认关闭；抓取 / 导入 / 预览结果移到来源列表与编辑表单
  之间的公共区域，表单隐藏时也能看到结果信息。
- **修复与兼容**：`portal_login` 的 `jsSetConfig` 单引号值转义、海南地区补全、上海 / 四川匹配开放、
  质量探测与网卡吞吐统计口径修正、播放出口元数据重构、站点支持地区页与文档同步（README 实测与支持环境改为
  官网链接优先，能力边界迁移至官网部署指南）。

### 安装包与发布

- 安装脚本、LuCI 一键升级与资产命名与 `v0.1.13` 一致，支持从 `v0.1.13` 直接升级；升级保留
  `/etc/omniiptv/config.toml` 与数据库。
- 升级提示：本版本默认导出风格为 `legacy`；如现有配置已显式写 `export_style = "play"` 则保持不变。
  启动迁移会清空补全源行遗留的抓取网卡 / 门户 DNS，但保留线路绑定；海南 / 上海 / 四川与新增档案的验证状态
  与配置要求见支持地区页与地区支持说明。
- 已知限制：华为制式 FCC、时移三模 Router 未接线；`[server.security]` 的 CORS 与限流仅解析；四川 HWCTC
  专用适配未接入；新增档案适配器已实现但尚未逐地实机验证。

在路由器 SSH 中执行（脚本会按设备架构下载引擎与 LuCI 包，校验 SHA-256 后更新，保留配置与数据库）：

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh
sh /tmp/omniiptv-install.sh -v 0.1.14
```

国内网络访问 GitHub 较慢时可改用镜像：`sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.14`。

本次仅通过 **CGG888/OmniIPTV_Engine 本仓库的 GitHub Release** 发布，不向 iStore 或其他仓库、其他体系同步；
不覆盖或移动已有的 `v0.1.13` 及更早标签与资产。

### 感谢名单

本次版本参考、适配或受益于以下公开仓库与贡献者（排名不分先后）：

**海南电信专网实测与修复**

- [stackia/hainan-telecom-iptv-updater](https://github.com/stackia/hainan-telecom-iptv-updater) — 海南电信专网实测与 [PR #6](https://github.com/CGG888/OmniIPTV_Engine/pull/6) 修复随本版发布：GBK 频道名、`ChannelSDP` 单播回看源、FCC 识别、EPG 并发与过期重登录

**广东 / 湖南 / 上海 / 四川既有地区参考**

- [guitarzsr](https://github.com/guitarzsr) — 广州电信线路实测报告（Issue #4 评论 #1，华为 HWCTC 链路参考）
- [denymz/sh-tel-iptv-spider](https://github.com/denymz/sh-tel-iptv-spider) — 上海电信 SMG/4K 两段认证与 EPG 接口参考（`sh` / `zte_sh_smg` 适配与地区开放）
- [zongki/sh-telecom-iptv-openwrt](https://github.com/zongki/sh-telecom-iptv-openwrt) — 上海电信档案配置、凭据字段与 EPG 补齐参考
- [zongki/sh-telecom-iptv](https://github.com/zongki/sh-telecom-iptv) — 上海电信认证流程与接口参考
- [pcg562240/pcg-iptv](https://github.com/pcg562240/pcg-iptv) — 上海电信与广东移动子能力参考（`sh` / `gdcm` 档案补齐）
- [ihipop/Shanghai-IPTV](https://github.com/ihipop/Shanghai-IPTV) — 上海电信播放列表与 FCC 地址形态参考
- [mytv-android/IPTV-channels](https://github.com/mytv-android/IPTV-channels) — 四川电信 HWCTC/EDS 认证与 EPG 调研参考（`sc` 匹配开放）
- [jiang7177/sciptv-channels](https://github.com/jiang7177/sciptv-channels) — 四川电信 HWCTC/EDS 与 EDS 探测参考
- [suzukua/iptv-cd-telecom](https://github.com/suzukua/iptv-cd-telecom) — 成都电信播放列表与地址形态参考

**2027-01-01 新增门户档案参考（按地区 / 运营商）**

- [melody0709/cmcc_iptv_auto_py](https://github.com/melody0709/cmcc_iptv_auto_py) — 广东移动免认证 JSON 频道清单与 EPG 参考（`gdcm` / `noauth_json`）
- [FishBossTca/CMCC-IPTV](https://github.com/FishBossTca/CMCC-IPTV) — 广东移动免认证 JSON 清单参考（`gdcm`）
- [terryz89/iptv-gateway](https://github.com/terryz89/iptv-gateway) — 北京联通登录、`channelAcquire` 频道与节目单参考（`bj-unicom` / `portal_login`）
- [plsy1/shandong-unicom-iptv](https://github.com/plsy1/shandong-unicom-iptv) — 山东联通认证与 HWCU 流程参考（`sd-unicom` / `hwctc_3des`）
- [sggc/SDU-IPTV-Mock](https://github.com/sggc/SDU-IPTV-Mock) — 山东联通认证模拟与 HWCU 参数参考
- [plsy1/epg](https://github.com/plsy1/epg) — 山东联通 EPG 来源参考
- [sggc/SD-EPG](https://github.com/sggc/SD-EPG) — 山东多源 EPG 聚合与 XMLTV 输出参考（`sd-epg` / `epg_only`）
- [sggc/SDU-IPTV-PRO](https://github.com/sggc/SDU-IPTV-PRO) — 山东联通 / 移动 / 电信播放列表整理参考
- [plsy1/iptv](https://github.com/plsy1/iptv) — 山东联通频道与 EPG 参考
- [xinjiawei/iptv](https://github.com/xinjiawei/iptv) — 河北电信 HWCTC 3DES 与固定 key 参考（`he-telecom`）
- [czmayue2008/IPTV-channels-hebei-allinone](https://github.com/czmayue2008/IPTV-channels-hebei-allinone) — 河北电信频道 / EPG 与认证流程参考
- [liuyi888-beep/hubei-telecom-iptv-gateway-opensource](https://github.com/liuyi888-beep/hubei-telecom-iptv-gateway-opensource) — 湖北电信 Portal 登录、会话与频道接口参考（`hb-telecom` / `portal_login`）
- [dahounet/hubeitelecom-iptv-collector-m3u-tool](https://github.com/dahounet/hubeitelecom-iptv-collector-m3u-tool) — 湖北电信多令牌鉴权与采集流程参考
- [Primovist/CTJSIPTV-Release](https://github.com/Primovist/CTJSIPTV-Release) — 江苏电信动态 Portal / Session 与频道接口参考（`js-telecom`）
- [justinguo7777/jsydiptv](https://github.com/justinguo7777/jsydiptv) — 江苏移动免认证数据与播放列表参考（`js-mobile` / `noauth_json`）
- [gy520187/cqiptv](https://github.com/gy520187/cqiptv) — 重庆电信 HWCTC 3DES 与频道 / EPG 参考（`cq-telecom`）
- [JazzyZhao/GuiZhouTelecom_iptv](https://github.com/JazzyZhao/GuiZhouTelecom_iptv) — 贵州电信 frameset 门户与 `jsSetConfig` 解析参考（`gz-telecom`）
- [kunxiang1/ctc-iptv](https://github.com/kunxiang1/ctc-iptv) — 江西电信 HWCTC 3DES（key=密码）与 EPG 接口参考（`jx-telecom`）
- [VergilGao/Telecom-IPTV-Mock](https://github.com/VergilGao/Telecom-IPTV-Mock) — 吉林电信认证流程参考（`jl-telecom`，接口参数待补）
- [cc201008/spider-tv](https://github.com/cc201008/spider-tv) — 未标注地区电信 DES-ECB / 移动 JSON 研究参考（尚未落地为独立档案）
- [zzzz0317/beijing-unicom-iptv-playlist](https://github.com/zzzz0317/beijing-unicom-iptv-playlist) — 北京联通频道 / EPG 与认证线索参考
- [zzzz0317/beijing-unicom-iptv-playlist-sniffer](https://github.com/zzzz0317/beijing-unicom-iptv-playlist-sniffer) — 北京联通 UserToken 嗅探参考（辅助）

也特别感谢所有在 Issue #4 / #5 反馈线路信息、提交 PR 与实测报告的朋友：这些来自一线环境的观察，帮助我们把更多地区的数据与适配器整理进本版本。

## [0.1.13] - 2026-12-31

### 多运营商与多线路（重点）

- **数据驱动的多运营商架构**：新增门户档案 `portal_profiles`（内置 `gd` 广东、`hn` 湖南、`sc` 四川、`hi` 海南、`sh` 上海）、
  地区目录 `portal_regions`（含全国省市目录 `region_catalog`）与线路绑定 `line_bindings`；支持 4 种认证类型
  `eds_oauth_des3` / `json_inventory_v1` / `zte_iptvepg_des` / `zte_sh_smg`。控制台「多运营商支持」可增改档案 / 地区 / 线路、
  测试鉴权、发布与回滚，并支持数据包导出 / 导入。
- **单台设备多网口、多运营商线路同时接入与并行处理**：每条线路（`line_key` / `name` / `fallback_policy`）独立绑定抓取 / 组播 /
  单播 / FCC 网卡；抓取生成的源 URL 写入 `rtp://<网卡>@<ip>:<port>` 与 `fcc_iface=`，导出保留前缀，前置服务器与 axum
  组播入口按线路网卡 join / FCC，`/play` 播放目录路由携带 `iface` / `fcc_iface`。`strict` 严格线路要求各角色网卡齐全且档案
  一致，未绑定线路的请求回退全局 `[network]` 配置（全局网卡仅作兜底）。
- **旧配置自动迁移**：启动时将旧单线路官方接口与全局网卡幂等迁移为 `line_bindings`（必要时创建 `legacy-{id}`），回填接口的
  线路 / 地区 / 运营商；`[portal].legacy_migration` 可关闭迁移，配置 schema 升至 v2。
- **运营商数据独立更新**：`POST /api/portal/data/update` 支持内置刷新、URL 拉取与内联数据包，带校验、快照回滚与并发锁；
  自定义地区不被内置刷新覆盖，禁止停用仍被线路绑定的档案；`/api/diag` 增加 `operator_mode`（单 / 多运营商、运营商与线路）。
- **控制台**：设置页重组为「服务器」「网络」「多运营商支持」；新增运营商数据页（筛选、卡片式线路绑定、运营商透明 Logo、
  网卡下拉、同步关系编辑、完整字段帮助）；鉴权表单动态读取已支持城市并按档案渲染，支持选择线路绑定自动回填地区与网卡。

### 源归属、线路对齐与导出

- 抓取源落库运营商 / 档案 / 省市 / 线路 / 接口 / 角色等归属字段（旧源按 `owner=interface:<id>` 回退）；补全源可显式指定或
  继承同服务地区唯一官方源的运营商与线路，导入合并与 FCC / 台标继承按运营商 + 线路门控。
- **质量标签统一**：默认改为 `{operator}-{mode}-{quality}`（如 `$电信-组播-HD`，无运营商时省略为 `组播-HD`）；旧 `{tag}`
  模板自动迁移；导出新增 `?operator=` / `?line=` / `?profile=` / `?province=` / `?city=` / `?include_untagged=1` 筛选，
  默认全量导出并回填运营商。
- `/api/diag` 源与播放行补充运营商 / 线路 / 接口名：补全源对齐到同线路启用官方接口的接口名与线路信息（不再把导入 M3U URL
  当作接口名）；总览播放行、频道管理源徽标、状态页与对外接口页同步显示运营商与线路。

### 地区支持

- 广东 21 地市、湖南 14 市州、四川 21 地市州电信匹配范围统一开放全省；新增 `sc` 内置档案（默认回退成都 `510100`，沿用现有
  `eds_oauth_des3` 端点配置，HWCTC 专用认证与 EPG 适配待接入）。
- **新增海南、上海电信认证适配器**：
  - 海南 `zte_iptvepg_des`：DES-ECB Authenticator（密码补 0 至 8 字节）→ `getencrypttoken.jsp → auth.jsp → funcportalauth.jsp`
    （`X-Frame-UserToken`）→ `frameset_builder.jsp`（`jsSetConfig('Channel')`）→ `prevueList.jsp` EPG。
  - 上海 `zte_sh_smg`：`4kLogAuth.do → ottauth`（AES-128-ECB / MD5(`123456`) JSON Authenticator）→ `epgform/index.jsp`
    → 负载均衡 → `funcportalauth.jsp`（Token 插 `37AE` + RSA PKCS1v15 签名）→ `channelArray` / `epg7getChannelByAjax.jsp`。
  - 接口表新增 `stb_sn` / `stb_ip` / `stb_type` / `stb_authenticator` 字段与控制台输入；`HI`（海口 / 三亚 / 三沙 / 儋州）与
    `SH/310100` 预置为 `supported=0`，待当地 IPTV 专网实机验证后开放，当前不可视为可用抓取通道。
- 同步更新 README、地区支持说明与 Issue #4 / #5，明确 5 个内置档案、4 种认证类型与各省开放 / 验证状态。

### 播放、源平面与弱网 QoS

- **单播源健康与共享上游统一**：新增 `source_plane` 模块，HTTP-TS / HLS / RTSP 统一共享上游、回放位置键有界、看门狗检查最近
  观看的单播失败并自动切源，空闲 / 出错释放共享上游；修复 HTTP 单播连接识别（authority 归一化、会话绑定复用、1xx / 空行
  容忍解析、统一探测传输）。
- **弱网 QoS 接线**：`qos_engine` 的 RTSP 抖动缓冲、HTTP-TS 连续性检测与 SMPTE 2022-1 FEC 接入直播播放（`[qos] fec_enabled`
  仍默认关闭）；指标见 `/api/diag` 的 `streaming.sources` / `streaming.qos`，`/api/config` 标记 `qos.wired=true`。
- **FCC 诊断聚合**：`/api/diag` 的 `streaming.fcc` 统计无缝 / 降级 / 拒绝 / 中止结果与交接时长均值 / 最大值。
- 修复：前端服务器不再把客户端半关闭（如 PotPlayer 请求后 `shutdown(SHUT_WR)`）传给后端导致零字节响应；代理剥离管理
  token 时保留 query 分隔符。

### 导出、台标与配置修复

- `/iptv.m3u` MIME 协商：浏览器与 `?raw=1` 返回 `text/plain` 便于直接查看，PotPlayer / VLC / Kodi / ffmpeg / TVBox / DIYP /
  mpv 等已知播放器固定返回 `audio/x-mpegurl`，附 `Content-Disposition: inline; filename=iptv.m3u`，并记录每次抓取的
  UA / Accept / 查询便于排查远程打开失败。
- 台标目录：运行时设置 `epg.logo.dir` 保存时校验存在且可写，启动时对覆盖 / 缺失目录打印 WARN，`/logos/*` 404 记录原因；
  控制台提示运行时设置优先于 `config.toml` 并显示生效目录。
- `[server.security]` 未接线的 CORS / 限流键启动时打印 WARN；精简 sqlx 特性（仅保留 SQLite）。

### 安装包与发布

- 安装脚本、LuCI 一键升级与资产命名与 `v0.1.12` 一致，支持从 `v0.1.12` 直接升级；升级保留 `/etc/omniiptv/config.toml`
  与数据库；配置 schema 升至 v2，旧单线路网卡自动迁移（`[portal].legacy_migration=true`）。
- 已知限制：华为制式 FCC、时移三模 Router 未接线；`[server.security]` 的 CORS 与限流仍仅解析；四川 HWCTC 专用适配未接入；
  海南 / 上海适配器已实现但地区 `supported=0` 待专网实测；联通 / 移动暂无内置认证。

### 升级提示（重要）

> **如果当前版本的 LuCI「检查更新 / 安装更新」无法完成升级，请不要反复点击页面按钮，直接在路由器 SSH 中使用脚本升级。**

在路由器 SSH 中执行（脚本会按设备架构下载引擎与 LuCI 包，校验 SHA-256 后更新，保留配置与数据库）：

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh
sh /tmp/omniiptv-install.sh -v 0.1.13
```

国内网络访问 GitHub 较慢时可改用镜像：`sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.13`。

升级前建议备份 `/etc/omniiptv` 与 `/var/lib/omniiptv`。本版本首次启动会把旧单线路官方接口与全局网卡迁移为线路绑定
（`[portal].legacy_migration` 默认开启），并自动把旧导出标签模板 `{tag}` 迁移为新默认 `{operator}-{mode}-{quality}`；
海南 / 上海地区默认未开放，不影响现有广东 / 湖南 / 四川配置。

本次仅通过 **CGG888/OmniIPTV_Engine 本仓库的 GitHub Release** 发布，不向 iStore 或其他仓库、其他体系同步；
不覆盖或移动已有的 `v0.1.12` 及更早标签与资产。

### 感谢名单

本次发版参考、适配或受益于以下公开仓库与贡献者（排名不分先后）：

- [@stackia/hainan-telecom-iptv-updater](https://github.com/stackia/hainan-telecom-iptv-updater) — 海南电信 `iptvepg` 认证、频道与 EPG 流程参考（`zte_iptvepg_des` 适配）
- [@denymz/sh-tel-iptv-spider](https://github.com/denymz/sh-tel-iptv-spider) — 上海电信 SMG/4K 两段认证与 EPG 接口参考（`zte_sh_smg` 适配）
- [@mytv-android/IPTV-channels](https://github.com/mytv-android/IPTV-channels) — 四川电信 HWCTC/EDS 认证与 EPG 调研参考
- [@jiang7177/sciptv-channels](https://github.com/jiang7177/sciptv-channels) — 四川电信 HWCTC/EDS 与 EDS 探测参考
- [@suzukua/iptv-cd-telecom](https://github.com/suzukua/iptv-cd-telecom) — 成都电信播放列表与地址形态参考
- [@zzzz0317/beijing-unicom-iptv-playlist](https://github.com/zzzz0317/beijing-unicom-iptv-playlist) — 北京联通频道 / EPG 与认证线索参考
- [@zzzz0317/beijing-unicom-iptv-playlist-sniffer](https://github.com/zzzz0317/beijing-unicom-iptv-playlist-sniffer) — 北京联通 UserToken 嗅探参考（辅助）
- [@plsy1/iptv](https://github.com/plsy1/iptv) — 山东联通频道与 EPG 参考
- [@plsy1/shandong-unicom-iptv](https://github.com/plsy1/shandong-unicom-iptv) — 山东联通认证模拟参考（辅助）
- [@plsy1/epg](https://github.com/plsy1/epg) — 山东联通 EPG 来源参考（辅助）
- [@sggc/SDU-IPTV-PRO](https://github.com/sggc/SDU-IPTV-PRO) — 山东联通 / 移动 / 电信播放列表整理参考
- [@sggc/SD-EPG](https://github.com/sggc/SD-EPG) — 山东 EPG 来源参考（辅助）
- [@ihipop/Shanghai-IPTV](https://github.com/ihipop/Shanghai-IPTV) — 上海电信播放列表与 FCC 地址形态参考
- [@guitarzsr](https://github.com/guitarzsr) — 广州电信线路实测报告（Issue #4 评论 #1）
- [@stackia](https://github.com/stackia) — 海南电信专网实测与适配器修复（[PR #6](https://github.com/CGG888/OmniIPTV_Engine/pull/6)：GBK 频道名、`ChannelSDP` 回看源、FCC 识别、EPG 并发与过期重登录；合并于 v0.1.13 发布后，将随下一版本提供）

也特别感谢 @stackia：在真实的海南电信 IPTV 专网环境里完成实测，并提交 PR #6 修复频道名解码、回看源、FCC 识别与 EPG 重登录等问题。这些来自一线环境的观察和如实记录的遗留问题，帮我们补上了自己难以覆盖的一环。

## [0.1.12] - 2026-12-28

### 画质标签与探测

- **每源画质尾标统一为 `<模式>-<画质>`（不含帧率）**：抓取 / 导入已带标签的源直接使用抓取结果（零流量）；没有标签的源
  （第三方源、补充清单无 `tag=`、手工导入）通过流内 SPS 实测补缺，支持 H.264 / HEVC 原生解析，覆盖组播、RTSP 单播（TCP 交织）、
  FCC 快启与 HLS 清单跟随。
- 新增 `POST /api/channels/:id/quality-probe` 与批量 `POST /api/channels/quality-probe`：默认只补缺，`?all=1` 全量重测并以实测
  覆盖 `extra.tag`（原抓取 / 导入标签保留为 `extra.portal_tag`）。
- 新增 `[network] quality_probe_enabled`（默认 `false`）/ `quality_probe_timeout_ms`（2000）/ `quality_probe_concurrency`（2），
  控制台设置页与对外接口页保存即时生效。
- 探测护栏：SPS 宽高合理区间 160×120–8192×4320（解析与落库双层）、组播探测 4 MiB 字节上限、0 字节 500 ms 快失败；
  探测结果不再写入或展示帧率。
- **启动迁移**：旧默认形态 `<模式>-<画质>-<NN>fps` 尾标自动规范化为 `<模式>-<画质>`，原文保留到 `portal_tag` 并清除历史
  `extra.fps`；自定义标签与坏数据行保持不动，迁移幂等。
- 源类型显式化：`sources[].source_type`（`multicast` / `unicast`，旧数据自动推断）；回看 / 时移只在单播源上选择，导出按条目
  匹配画质（同画质 > 最高画质 > 任意可回看单播）。

### 运营商门户与抓取

- **新增湖南常德电信门户抓取**：接口新增「服务地区」（`portal_region`，默认 `gd`，可选 `hn`），湖南为中兴 / 芒果 JSON 门户
  （专网免账号），支持区域频道合并、门户 FCC 地址、单播偏移、官方台标与 UTC 回看模板；广东 EDS/OAuth 路径不变。
- **统一抓取传输层**：所有抓取入口共用一个客户端工厂——显式代理 > 环境代理 > 直连，支持代理认证、TLS 策略（默认严格，
  可选 CA 包或显式跳过校验）、连接与总超时、幂等重试与退避，以及配置代理不可用时的直连回退；运营商门户始终不走代理，
  第三方源 / 台标 / 远程列表遵循环境代理（可用 `OMNI_FETCH_*` 覆盖）。
- 修复自 `0.1.11` 起控制台回填可能把已保存的机顶盒 MAC 覆盖成密码掩码、导致广东抓取 `invalid_mac` 的问题：更新时拒绝畸形
  MAC 与掩码占位符。
- 湖南运营商 EPG 支持抓取未来日期（`afterDay`，单侧 ≤14 天、跨度 ≤15 天），按门户 `importId` 优先匹配频道，数字 `importId`
  的台标 key 回退规范频道名。

### 台标

- 补全源可配置或继承同服务地区的官方台标模板（`supplement_logo_templates`）；冲突的官方模板不继承。
- 台标下载失败按常见拼写变体重试：CCTV 前缀有无 / 大小写、UHD 频道号保留、超高清后缀、类别词补全、省份前缀与去省；
  已存储地址始终最先尝试，命中变体后回写频道 logo 供后续直接使用。

### 播放、FCC 与导出

- 修复自网关 HTTP 组播地址（`http://<本机>:<端口>/(rtp|udp|live)/...?fcc=`）在播放目录中直接走组播 / FCC 路径，不再绕回
  自身 HTTP 代理。
- FCC 改进：单播突发按频道单飞（30 秒 TTL，并发第二连接直接走普通组播）、组播 join 失败发送 FMT5 并复位、客户端中途离开
  发送 FMT5、交接空洞前先交付干净前缀并在下一个直播 IDR 重锚、结束阶段判定改为实测峰值 + 连续两个慢窗口，`/status` 仅在
  真正进入组播或完成交接时上报阶段 3。
- 手工 M3U 导入：单播孪生 `-u` `tvg-id` 归并为同一频道身份（多源合并）；导出保留未识别的 EXTINF 属性，组播源不再被选为
  回看目标；播放目录解包自网关 `http://` 地址，`/play` 直达运营商。

### 控制台与配置

- 对外接口页把订阅地址拆为 M3U / JSON / TXT 三个独立子 Tab；新增导出标签规则（预设组合 + 自定义模板 + 实时预览，
  `export_label_enabled` / `export_label_template`，占位符 `{tag}` `{mode}` `{quality}` `{qname}`，最多 80 字符、禁 `$`；
  默认 `{tag}` 与旧版逐字节一致），作用于 M3U 全量与 JSON keyed 导出。
- 频道编辑弹窗改为组播 / 单播源分区堆叠，FCC 移到 EPG 别名下方；源行显示尾标与实测宽高 / 编码，支持 `＋标签` 手工设置 /
  清空与工具栏「补缺探测 / 全量重测」。
- 修复控制台因重复源 URL 拦截保存（东莞 126/219 个频道无法保存）：保留「至少一个源」校验，移除重复拦截（后端本就把重复
  URL 视为独立源）。
- 修复 `PUT /api/config/file/fields` 白名单缺少 `stream_idle_timeout_secs` / `stream_slow_min_kbps` / `stream_slow_grace_secs`
  导致控制台保存报「节 [network] 不支持键」的问题。

### 安装包与发布

- 发布工作流关闭 amd64 二进制体积预算门禁（`SIZE_BUDGET_BYTES=0`），体积报告与 `cargo bloat` 归因仍保留。
- 安装脚本、LuCI 一键升级与资产命名与 `v0.1.11` 一致，支持从 `v0.1.11` 直接升级；升级保留 `/etc/omniiptv/config.toml`
  与数据库。

### 升级提示（重要）

> **如果当前版本的 LuCI「检查更新 / 安装更新」无法完成升级，请不要反复点击页面按钮，直接在路由器 SSH 中使用脚本升级。**

在路由器 SSH 中执行（脚本会按设备架构下载引擎与 LuCI 包，校验 SHA-256 后更新，保留配置与数据库）：

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh
sh /tmp/omniiptv-install.sh -v 0.1.12
```

国内网络访问 GitHub 较慢时可改用镜像：`sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.12`。

升级前建议备份 `/etc/omniiptv` 与 `/var/lib/omniiptv`。本版本启动时会自动把旧 `<模式>-<画质>-<NN>fps` 尾标迁移为新格式
（原文保留为 `portal_tag`）；`[network] quality_probe_*` 默认关闭，按需在控制台设置页开启。

已知限制：湖南电信上游不提供时移窗口，导出条目仍按门户声明带 `catchup` 标签时，播放器回看可能失败，可将相关源置为
`catchup_supported=false`。

本次仅通过 **CGG888/OmniIPTV_Engine 本仓库的 GitHub Release** 发布，不向 iStore 或其他仓库、其他体系同步；
不覆盖或移动已有的 `v0.1.11` 及更早标签与资产。

## [0.1.11] - 2026-12-25

### 播放与导出

- **新增符号播放入口 `/play/<频道key>[/<源key>]` 与稳定 key**：频道/源 key 持久化且不随重排、重抓、改名或账号轮换漂移；
  多源按质量排序、单源省略源段，HLS 子路径经 key 重写；运营商地址与 `accountinfo`/`rrsip`/`fcc` 等参数由引擎服务端注入。
- **M3U / JSON / TXT 双轨导出**：默认 `[playback] symbolic_enabled=true`、`export_style="play"`、`include_https=false`；
  支持 `?style=legacy|play` 与 6 个入口独立开关（关闭返回 404），`/iptv.txt` 支持两种风格。默认 `play` 下匿名
  `?style=legacy` 返回 403；配置显式 `export_style="legacy"` 或 `symbolic_enabled=false` 时匿名 legacy 可用，管理员 token 可预览。
- 修复组播条目回看参数被静默降级为直播：组播条目的 `catchup-source` 改用绝对回看模板，`/rtp|/udp|/live/*` 携带非空回看参数返回
  `409` 并记录 WARN；补齐回看改写诊断（`/api/diag` + 状态页明细）、模板校验与脱敏预览、https 不参与回看、接口级 seek profile、
  源级回看声明（`catchup-supported` / `catchup-window-days`）。

### 频道、导入与 EPG

- **频道归一化与去重**：统一处理全角 `＋`、画质/帧率/色域/测试名称噪声，`CCTV-5` 与 `CCTV-5+` 严格隔离、`CCTV-14` 归入央视；
  官方抓取与地方补全按别名聚类去重且重复运行幂等。
- `POST /api/channels/normalize` 支持合并重复频道与重分组，控制台频道管理新增「合并重复频道」入口（dry-run 预览 + 确认写入），
  尊重元数据锁与手工分组；九组顺序为：央视 → 卫视 → 4K频道 → 央视网台 → 付费频道 → 少儿频道 → 教育频道 → 体育频道 → 地方台。
- **运营商 EPG**：新增自动关联官方 EDS 接口的运营商 EPG Provider（优先级 `-100` 叠在第三方之前、第三方补缺），支持固定间隔抓取、
  随官方源联动抓取链、行内编辑；新增 `/api/epg/overview`，EPG 页面重做为状态/数据源/折叠维护区。

### 安全与媒体资源约束

- **管理 API 默认加固**：`admin_token_mode="write"` 默认保护写方法与敏感读取，未配置 token 时 fail-closed；接口列表/详情、
  抓取预览与导出输出脱敏（`••••••••` 占位，编辑留空保留原值）；请求日志与错误信息中的敏感 query 打码。
- **匿名上游边界**：匿名 HTTP/RTSP 上游仅允许公网地址（显式 `upstream_private_allowlist` 除外），DNS/重定向后重新校验；
  上游请求无条件剥离 `Cookie`、`Authorization`、`Proxy-Authorization`；新增 `max_concurrent_upstreams=128` 并发硬上限（超限 429）。
- **公开媒体数据面资源守护**：新增 `[network] stream_idle_timeout_secs=30`、`stream_slow_min_kbps=32`、`stream_slow_grace_secs=15`，
  按无进展空闲与宽限期后 5 秒滑动窗口平均吞吐断开慢/死客户端，不限制合法直播总时长；单观众直连与共享管道均按实际客户端发送进度计量。

### 控制台与界面

- 控制台新增频道合并/重分组入口、网络设置中的媒体流资源约束字段，对外接口页同步默认 `play` 与 legacy 门控说明；
  修复对外接口预览重复打开多个标签页。
- EPG / 台标页面在局部范围内重新打磨视觉层级、密度、触控与窄屏布局，保留所有行内编辑、筛选与分页操作。

### 安装包与升级

- 仓库已公开：LuCI「检查更新 / 安装更新」与 `install.sh` 可直接匿名访问 Release API 与资产，无需令牌；脚本、LuCI 提示与文档中
  过时的访问限制说明已清理（仍保留可选的 `/etc/omniiptv/update.token` 以兼容需要认证的 fork 或更高 API 配额）。
- 包含 `v0.1.10` 的 **LuCI 升级状态修复**（任务身份、防止旧终态回放、孤儿任务判定、同版本禁用安装），并支持从 `v0.1.10`
  直接升级到本版本。
- `install.sh` 支持 `-b http://<host>:<port>` 局域网资产镜像、`--check` 预演与 `sha256sums.txt` 校验；`.ipk`（opkg / iStoreOS）
  与 `.apk`（OpenWrt 25.12+）并行发布，升级保留 `/etc/omniiptv/config.toml` 与数据库。

### 升级提示（重要）

> **如果当前版本的 LuCI「检查更新 / 安装更新」无法完成升级（一直显示旧版本的成功提示、已是最新版本但安装按钮仍可点击、
> 点击无响应或请求超时），请不要反复点击页面按钮，直接在路由器 SSH 中使用脚本升级。**

在路由器 SSH 中执行（脚本会按设备架构下载引擎与 LuCI 包，校验 SHA-256 后更新，保留 `/etc/omniiptv/config.toml` 与数据库）：

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh
sh /tmp/omniiptv-install.sh -v 0.1.11
```

国内网络访问 GitHub 较慢时可改用镜像：`sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.11`。
升级完成后，请重新打开 LuCI 的“服务 → OmniIPTV → 升级”检查版本，再使用页面的一键更新功能。

升级前请注意：新版本默认导出为 `play` 短地址（如需匿名 legacy 请显式配置 `export_style="legacy"` 或 `symbolic_enabled=false`）；
`[server] admin_token_mode` 默认 `write` 且未配置 token 时管理读写 fail-closed，建议配置 `admin_token` 并按需设为 `all`；
`[network] stream_*` 默认值为 30 / 32 / 15。建议升级前备份 `/etc/omniiptv` 与 `/var/lib/omniiptv`。

本次仅通过 **CGG888/OmniIPTV_Engine 本仓库的 GitHub Release** 发布，不向 iStore 或其他仓库、其他体系同步；
不覆盖或移动已有的 `v0.1.10` 及更早标签与资产。

## [0.1.10] - 2026-12-22

### 修复

- **修复 LuCI 长期显示旧的升级成功提示，以及已是最新版本时“安装更新”仍可点击的问题。**
  根因是 `v0.1.9` 及更早版本的 LuCI 包在界面中回放了没有任务身份的旧终态记录；仅清一次临时文件不能避免再次出现。
- 升级状态现在带任务身份、时间戳、目标版本与格式版本：旧版或不匹配当前引擎版本的终态不再展示，
  终态按任务只确认一次，失去后台任务的孤儿任务会在宽限期后转为失败，不再永久显示为“正在升级”。
- LuCI 将“检查更新”的结果与轮询状态分开处理：显示“已是最新版本 0.1.10”时安装按钮禁用；
  只有检查到更高的可用版本且当前没有进行中的任务时才能安装。安装升级 LuCI 包会清理历史终态通知。
- 此补丁只包含 LuCI 升级状态修复、对应测试与发布文档更新，不修改播放、频道、EPG、快照或用户配置格式。

### 升级提示（重要）

> **如果你正在使用 `v0.1.9` 或更早版本，且 LuCI 的“检查更新 / 安装更新”无法完成升级，
> 请改用脚本升级，不要反复点击页面上的“安装更新”。**
>
> 无法升级的典型表现：升级完成后仍显示旧版本的成功提示、已是最新版本但“安装更新”按钮仍可点击、
> 点击无响应，或请求超时。`v0.1.9` 的 GitHub Release 资产中仍是带旧提示问题的 LuCI 包，
> 因此建议这些设备直接用下面的脚本升级到 `v0.1.10`。

在路由器 SSH 中执行（指定 `v0.1.10`，脚本会按设备架构下载引擎与 LuCI 包，校验 SHA-256 后更新，
保留 `/etc/omniiptv/config.toml` 与数据库）：

```sh
curl -fsSL https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/main/packaging/openwrt/install.sh \
  -o /tmp/omniiptv-install.sh
sh /tmp/omniiptv-install.sh -v 0.1.10
```

国内网络访问 GitHub 较慢时可改用镜像：`sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.10`。
升级完成后，请重新打开 LuCI 的“服务 → OmniIPTV → 升级”检查版本，再使用页面的一键更新功能。

本次仍仅通过 **CGG888/OmniIPTV_Engine 本仓库的 GitHub Release** 发布，不向 iStore 或其他仓库、其他体系同步；
不覆盖或移动已有的 `v0.1.9` 标签与资产。

## [0.1.9] - 2026-12-22

### 发布范围

- **仅 OmniIPTV_Engine 本仓库 GitHub Release**：普通 tag 发版不再自动向 iStore、其他仓库或平台提交，也不会部署你的路由器。
- iStore 同步改为维护者在 Actions **手动触发并显式勾选 `sync_istore`** 才运行；本次未触发外部同步。

### 运营商鉴权与定时抓取

- 设置里的「IPTV 接口」改为 **运营商鉴权**：官方来源只需 IPTV 账号、密码与机顶盒 MAC，固定使用 `eds` 运营商鉴权，
  不再要求查找门户地址；旧版直连官方来源仍可回显，编辑保存后迁移为运营商鉴权。
- 地方补全来源继续使用标准 M3U 地址，也可启用与官方来源一致的 **定时抓取**（按间隔分钟自动抓取并导入，填 `0` 仅手动）。
- 来源卡改为直接显示角色、鉴权方式、抓取频率、上次/下次抓取时间与成功状态；密码/账号保持脱敏，编辑留空不覆盖已保存密码。
- 高级配置默认收起，来源新增/编辑更紧凑；修复频道卡片「更多」菜单在自动刷新后残留，以及编辑弹窗关闭按钮无效。

### 视频快照

- 修复部分 **4K / 10-bit HDR 频道截图色彩异常**：在处理器的 `ffmpeg_args` 之后、缩放之前自动注入
  `setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709` 色彩修正，不要求用户手工重写滤镜链。
- 视频快照说明补充外置 `ffmpeg` 与常用参数：`-hwaccel none` 兼容性选项、解码性能、并发/超时/缓存 TTL、
  帧缩放及 `ffmpeg_args` 不要重复写冲突滤镜等注意事项；具体参数以控制台解码器说明为准。
- 快照与状态页「实时诊断」的摘要、CPU/内存/播放带宽趋势、订阅会话诊断一起重排，窄屏改为可读的诊断卡。

### 频道、EPG 与台标

- **频道管理可编辑**：名称、分组、台标地址、`tvg-id`、来源元数据与显式锁定可手工补全；支持手动填写/清空台标并锁定。
- EPG / 台标清单可直达补全缺失台标；完善台标状态（ok / 待处理 / 无 URL / 下载失败）与本地托管目录说明。
- 公开台标路径为 `GET /logos/<std_key>`；EPG、M3U、JSON 与运维工具箱入口同步给出标准对外路径。
- EPG Provider、台标注册表与覆盖率表在窄屏下改为标签化卡片，不再挤压成逐字竖排；设置页的开关统一为一致的滑钮样式。

### 控制台与文档

- 按照 **Oil UI 开源版 0.37.0** 的设计规范统一中性软表面视觉，覆盖控制台、状态页、GitHub Pages 站点与安装包文档；
  支持浅色/深色与四套配色，移动端导航、焦点、滚动与可读性一并调整。
- 总览重排为对齐的等宽栅格：当前播放全宽，实时流量与设备负载等高，来源自动更新 / EPG / 台标进度并列；
  活跃异常以可操作的提醒呈现，连接与三路播放技术细节折叠保留。
- GitHub Pages 的 **配置手册** 重写为按 TOML 节逐项检索的详细说明，区分已接线、仅解析与未接线字段，并补充
  视频快照、台标、认证、升级与故障排查。
- 修复运营商鉴权页在亮色/暗色主题下残留的独立紫色渐变标题，统一为全局中性标题层级。

### 安装包与升级

- iStoreOS / OpenWrt 安装包完善升级、卸载生命周期：清理卸载后的空目录时不触碰共享文件，为 apk 挂载卸载与引擎升级/卸载前钩子，并补充生命周期回归测试。
- `luci-app-omniiptv` 新增 **LinkEaseFull** 桌面清单与标准桌面项，仅清理自己拥有的旧链接；此项有 ipk/apk 生命周期测试，但未宣称所有第三方桌面环境均已实机验收。
- LuCI 页面随安装包提供；本次只发布本仓库资产，未向 iStore 或其他应用商店提交，是否存在于第三方商店取决于其索引。
- 升级建议先备份 `/etc/omniiptv`（含 `config.toml`）与 `/var/lib/omniiptv` 数据目录；具体支持矩阵与已知限制以对应 Release 资产和安装脚本为准。

### 升级提示

- 从 `0.1.8` 或更早版本升级可直接使用 LuCI 检查更新，或运行安装脚本并指定 `-v 0.1.9`；旧版本的部分 IPTV 来源会在重新保存后迁移。
- 视频快照修复依赖外置 `ffmpeg`；若未安装，快照接口会回退到正常播放流或返回明确错误，不影响直播播放。
- 旧版本的书签仍可继续访问 `/console`、`/status`、`/epg.xml`、`/iptv.m3u` 与 `/logos/<std_key>`；新增功能不改变配置热重载边界：修改 `config.toml` 后仍按原说明重启。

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
- **可选 API 令牌**：访问受限 fork 或提高 GitHub API 配额时，可把带 `repo` 权限的 PAT 写进 `/etc/omniiptv/update.token`（`chmod 600`），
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

详细步骤（镜像、手动安装）见 [README 的部署一节](README.md#部署)。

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

> 最后更新：2026-12-25 16:36
