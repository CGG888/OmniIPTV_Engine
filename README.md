<p align="center">
  <img src="logo-horizontal.svg" alt="OmniIPTV Engine" width="400">
</p>

<p align="center">
  <b>把运营商 IPTV 的组播和单播，变成任何播放器都能直接打开的 HTTP 流</b><br>
  <sub>一个静态二进制 · 一个端口 · OpenWrt 与 Linux 通用</sub><br>
  <sub>单台设备多网口、多运营商线路同时接入与并行处理：每条线路独立绑定抓取 / 组播 / 单播 / FCC 网卡，各自鉴权、抓取、生成源并同时播放</sub><br>
  <sub>适用条件：各线路已接入对应运营商 IPTV 专网且网卡可达、账号与机顶盒鉴权有效；内置 17 个门户档案与 8 种认证类型，覆盖 14 个省级行政区 214 个已支持地区条目（电信 12 省 147 城、移动 2 省 34 城、联通 2 省 17 城、广电 1 省 16 城）；广东东莞 / 广州、湖南常德、海南已有实机验证，其余地区默认开放匹配待当地验证；未内置地区可按 Issue #4 反馈；FCC 仅电信中兴制式已接线；未绑定线路的请求回退全局网络配置</sub>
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
| 📡 | **组播转 HTTP** | `/rtp/` `/udp/` `/live/`（兼容 udpxy 写法）：共享组播接收 → 每订阅者管道 → 出向 `splice()` 半零拷贝；单观众可走 socket 直连快路径；对外只开一个端口 |
| 🔁 | **单播 / 回看代理** | `/http/*` `/rtsp/*`（含 RTSP 302 边缘跳转跟随、interleaved 模式）转发非敏感请求头并剥离会话认证头；回看参数按配置重写（`playseek` / `starttime`+`endtime` 等），支持接口级 seek profile、模板校验与源级 `catchup-supported` 声明；`/status` 区分直播 / 时移 / 回看并显示改写明细 |
| 🔗 | **符号播放与双轨导出** | `/play/<频道key>[/<源key>][/<HLS子路径>]` 稳定 key（不随重排、重抓、改名或账号轮换漂移），运营商地址与 `accountinfo`/`rrsip`/`fcc` 由引擎服务端注入；M3U / JSON / TXT 导出保留 `play` 与 `legacy` 双轨，`?style=legacy\|play` 可切换，6 个入口各有独立开关（关闭=404） |
| 🛡️ | **多源容错与统一源平面** | no-data 看门狗自动切源 + 熔断 / 防抖；一个频道可挂多条源（组播在前、单播在后），支持质量排序、服务地区筛选与去重；**RTSP / HTTP-TS / HLS 单播源纳入频道级共享取流**（多观众复用同一上游、HLS 清单短 TTL 缓存、回放位置隔离），统一健康状态输出到 `/api/diag` 的 `streaming.sources[]`，单播源异常同样触发自动切源并关闭旧共享上游 |
| ⚡ | **运营商 FCC 快速换台** | `/rtp/…?fcc=<ip>:<port>`（电信 / 中兴制式）：单播预热 + 组播预加入无缝交接，交接窗口缺帧就丢弃等下一个 IDR，避免把坏窗口交给解码器；交接过程与结果可观测：`/api/diag` 的 `streaming.channels[].fcc`（阶段）、`streaming.fcc`（请求/无缝/有缺口/被拒绝/中断次数与交接耗时 avg/max）及 FCC 上下行流量 |
| 📶 | **弱网播放 QoS（可选）** | RTSP 交织 RTP 抖动缓冲（乱序重排 + 缺口超时释放）、HTTP-TS 连续性检测（丢包/重复统计）、组播 SMPTE 2022-1 FEC 旁路（`[qos] fec_enabled` 默认关，需运营商侧支持）；指标见 `/api/diag` 的 `streaming.qos`（jitter / ts / upstream 连接与 TTFB / sharing / fec）与 `channels[].fec_*` |
| 🏢 | **运营商门户鉴权抓取** | 内置 **17 个门户档案 / 8 种认证类型**（`eds_oauth_des3` / `json_inventory_v1` / `zte_iptvepg_des` / `zte_sh_smg` / `hwctc_3des` / `noauth_json` / `portal_login` / `epg_only`）：广东电信 EDS/OAuth（`gd`，全省 21 地市）、湖南电信 JSON 专网门户（`hn`，免账号，全省 14 市州）、四川电信（`sc`，21 地市州匹配）、海南电信（`hi`，19 市县统一 `hi` 档案，已专网实测）、上海电信（`sh`，SMG/4K 两段认证）、广东移动（`gdcm`，免认证 JSON，21 地市）、北京联通（`bj-unicom`，Portal 登录，1 市）、山东联通（`sd-unicom`，HWCTC/HWCU，16 市）、山东广电 EPG-only（`sd-epg`，16 市）、河北电信（`he-telecom`，HWCTC，11 市）、湖北电信（`hb-telecom`，Portal 登录，17 市州）、江苏电信（`js-telecom`，动态 Portal，13 市）、江苏移动（`js-mobile`，免认证 JSON，13 市）、重庆电信（`cq-telecom`，HWCTC，1 市）、贵州电信（`gz-telecom`，Portal/frameset，9 市州）、江西电信（`jx-telecom`，HWCTC，11 市）、吉林电信（`jl-telecom`，HWCTC，9 市州）→ 标准 M3U；控制台新增运营商来源改为省份 / 城市 / 运营商三级联动自动匹配档案；统一抓取传输层（显式代理 > 环境代理 > 直连、代理认证、TLS 策略、超时重试、代理不可用直连回退，`OMNI_FETCH_*` 可覆盖），运营商门户不走代理；自动识别门户 FCC（官方接口跟随门户公告自动更新）与回看模板，支持按 `interval_min` 定时重抓并替换频道库；频道名称归一化、重复频道合并与九组重分组；实机验证与限制见[地区支持说明](tasks/docs/地区支持说明.md) |
| 🗓️ | **EPG 与台标** | 运营商 EPG Provider（自动关联官方 EDS / 湖南门户接口、优先级最高）叠加第三方 XMLTV 补缺，支持每 Provider 定时抓取与随官方源联动；`/epg.xml(.gz)`、DIYP `/epg`、本地台标托管 `/logos/<key>` 与台标自动补抓（拼写变体重试；补全源可配置或继承同地区官方台标模板） |
| 📺 | **播放列表** | `/iptv.m3u`（`/iptv.m3u8` 同义）、`/iptv.json`、`/iptv.txt`（`频道名,URL` 纯文本，支持分组头开关）；支持 `?style=legacy\|play`、`?region=<地区码>`、`?base=`，M3U 另有 `?simple=1` / `?name=indexed`；对外接口页按 M3U / JSON / TXT 分子 Tab；导出标签默认 `$运营商-模式-画质`（如 `$电信-组播-HD`），规则可配（`export_label_enabled` / `export_label_template`，占位符 `{operator}` `{tag}` `{mode}` `{quality}` `{qname}`）；导出支持 `?operator=` / `?line=` 按运营商或线路筛选（缺元数据的源默认剔除，`include_untagged=1` 保留） |
| 🏷️ | **画质标签与探测（探测默认关闭）** | 每源尾标统一 `<运营商>-<模式>-<画质>`（如 `电信-组播-HD`；无运营商时省略为 `组播-HD`，不含帧率）：抓取 / 导入已带标签直接使用，无标签源通过流内 SPS 实测补缺（H.264 / HEVC 原生解析，支持组播 / RTSP 单播 / FCC 快启 / HLS）；`POST /api/channels/:id/quality-probe` 与批量端点默认只补缺、`?all=1` 全量重测（原标签保留为 `portal_tag`）；`[network] quality_probe_enabled` / `quality_probe_timeout_ms` / `quality_probe_concurrency` 可在设置页热调；启动时自动把旧 `<模式>-<画质>-<NN>fps` 尾标规范化为新格式 |
| 🎞️ | **视频快照（默认关闭）** | 播放器在播放地址带 `X-Request-Snapshot: 1` / `Accept: image/jpeg` / `?snapshot=1` 返回 JPEG 预览图，失败自动回落播放流；需外置 `ffmpeg`，`[snapshot]` 可调并发、超时、缓存与缩放 |
| 🖥️ | **控制台 / 状态页** | `/console` 管频道（编辑、编辑锁、合并重复频道）、运营商鉴权与定时抓取、EPG / 台标、播放与网络设置（含流资源约束）、配置备份恢复；`/status` 看实时播放会话、流量、设备负载与回看改写；二者编译期内嵌 |
| 🔒 | **安全边界** | 管理鉴权 `off` / `write`（默认） / `all`，未配置 token 时受保护请求 fail-closed；接口列表/详情、预览与导出脱敏；匿名上游仅允许公网目标（可配 `upstream_private_allowlist` CIDR 白名单），DNS/重定向后复验，剥离 `Cookie` / `Authorization` / `Proxy-Authorization`，`max_concurrent_upstreams=128`；Key 模式（`play`）可隐藏原始上游凭据；日志敏感 query 打码 |
| 🧩 | **OpenWrt 集成** | LuCI「服务 → OmniIPTV」壳：起停、自启、改端口、看 token、检查更新 / 在线升级、卸载；`.ipk`（opkg / iStoreOS）与 `.apk`（OpenWrt 25.12+）双格式；静态 musl 二进制；一键安装脚本与局域网镜像 / 离线目录回退 |

## 🧪 实测与支持环境

| 地区 / 运营商 | 支持状态 | 说明 |
|---|---|---|
| **广东东莞电信**（主测试线路） | ✅ 实机验证 | 中兴制式 EDS/OAuth（账号 + 密码 + 机顶盒 MAC）：运营商鉴权抓取、频道库自动更新、组播 + FCC 起播、回看 / 时移、EPG 与台标；接口「服务地区」填 `DG`，导出可用 `?region=DG`；实测门户返回 181 个频道 |
| **广东广州电信** | ✅ 支持（与东莞共用广东电信 EDS 入口） | 华为 HWCTC（EC6108V9，`stbType=EC6108V9_pub_gdydx_toEPG`）：抓包观测链路为 `authLoginHWCTC.jsp` → `ValidAuthenticationHWCTC.jsp` → `getchannellistHWCTC.jsp`，未观测到 `oauth/v2`；最近抓取 182 个频道，库内 222 频道 / 447 条源（组播 265 + 单播 RTSP 182），EPG 180/222、台标 128/222 待补；接口填账号 / 密码 / 机顶盒 MAC，**服务地区填 `GZ`**（导出 `?region=GZ`），需要单独入口时可在「EDS 地址」覆盖；`bind_interface` 指向 IPTV 口（IPoE）；抓包仅含请求方向，EDS 302 / 鉴权响应侧为间接验证 |
| **广东其他 19 地市电信** | 🟡 已开放匹配 | `gd` 全省 21 地市已开放电信匹配；其他地市需按当地线路自测 |
| **广东移动（全省 21 地市）** | 🟡 已开放匹配，适配器已实现 | 档案 `gdcm`（`noauth_json` 免认证 JSON：`getAllChannel2.json` + 备用 `getAllChannel.json`；EPG `/epg/api/channel/<code>` 走第三方 XMLTV/DIYP）；21 地市默认启用（`supported=1`），待当地实机验证 |
| **湖南常德电信** | ✅ 实机验证 | 中兴 / 芒果专网 JSON 门户（`portal_region=hn`，免账号，需 `bind_interface` 指向 IPTV 专网口 `10.255.9.200`）：官方频道清单 210 个（常德市 + 9 区县 `areaCode` 合并）、EPG 试抓 76 条 / 2 天、官方台标 `logoImg`；组播播放、FCC 快启、回看 / 时移通过；自动刷新待持续观察 |
| **湖南其他 13 市州电信** | 🟡 已开放匹配 | `hn` 全省 14 市州已开放电信匹配；其他市州需补当地 `areaCode` / 门户核实与线路自测 |
| **湖南常德移动 / 联通** | ⛔ 占位未开放 | 目录占位条目（`supported=0`），可在控制台「运营商数据」编辑对应条目打开「已支持」并配置档案后自测 |
| **四川全省 21 地市州电信** | 🟡 仅匹配开放，认证适配待接入 | 内置 `sc` 档案并开放全省匹配（默认回退成都 `510100`），沿用现有 `eds_oauth_des3` 端点配置；四川电信实际为 HWCTC/EDS（3DES-ECB 8 位 key、`getTvodData.jsp` EPG），专用档案与实机验证尚未完成，暂不能视为可用抓取通道 |
| **海南 · 全省 19 个市县电信** | ✅ 已专网实测（贡献者 PR #6） | 内置 `hi` 档案与 `zte_iptvepg_des` 适配器（DES-ECB Authenticator：`getencrypttoken.jsp → auth.jsp → funcportalauth.jsp`、`jsSetConfig('Channel')`、`prevueList.jsp` EPG）；全省 19 个市县（海口 / 三亚 / 三沙 / 儋州及 15 个县级市县）已开放并统一引用 `hi` 档案；贡献者 @stackia 在海南电信专网实测并通过 PR #6 修复 GBK 频道名、`ChannelSDP` 单播回看源、FCC 识别与 EPG 并发 / 过期重登录；回看需放行 `10.255.0.0/16`，升级后需重抓频道 / EPG |
| **上海 · 上海（`SH/310100`）** | 🟡 已开放匹配，适配器待实机验证 | 内置 `sh` 档案与 `zte_sh_smg` 适配器（`4kLogAuth.do → ottauth` AES-128-ECB/MD5 + RSA PKCS1v15 签名 → `funcportalauth.jsp`、`channelArray` / `epg7getChannelByAjax.jsp`）；`SH/310100` 电信地区已启用匹配，`rsa_private_key_pem` 需在档案配置填入，仍需上海电信专网实测确认；当前不可视为已实机验证的抓取通道 |
| **北京 · 北京联通（1 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `bj-unicom`（`portal_login` 配置驱动：登录 → `channelAcquire` JSON 频道 → `getPlayURL4UIOS` / `schedules`）；默认启用（`supported=1`），登录路径 / 字段需按当地抓包校准，待实机验证 |
| **山东 · 山东联通（16 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `sd-unicom`（`hwctc_3des`，HWCTC/HWCU 路径：`authLoginHWCU.jsp → getchannellistHWCU.jsp`）；`key_source=fixed`、`key_mode=des8` 需填 `fixed_key`；16 市默认启用，待实机验证 |
| **山东 · 山东广电（16 市，EPG-only）** | 🟡 已开放匹配，EPG-only | 档案 `sd-epg`（`epg_only`）：频道抓取不适用，配置 `epg_xmltv_url` 后由 EPG 算子拉取 XMLTV 入库，也可作外部 XMLTV / DIYP provider；16 市默认启用，待实机验证 |
| **河北 · 河北电信（11 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `he-telecom`（`hwctc_3des`，固定 key `000000` / `999999`）；11 市默认启用，待实机验证 |
| **湖北 · 湖北电信（17 市州）** | 🟡 已开放匹配，适配器已实现 | 档案 `hb-telecom`（`portal_login` 配置驱动，`platform_base=121.60.255.6:8080`：登录 → 频道 JSON）；17 市州默认启用，路径 / 字段需按当地抓包校准，待实机验证 |
| **江苏 · 江苏电信（13 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `js-telecom`（`portal_login` 动态 Portal / Session：登录 → 频道 JSON）；13 市默认启用，路径 / 字段需按当地抓包校准，待实机验证 |
| **江苏 · 江苏移动（13 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `js-mobile`（`noauth_json` 免认证 JSON）；需补 `channels_url`，13 市默认启用，待实机验证 |
| **重庆 · 重庆电信（1 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `cq-telecom`（`hwctc_3des`，STB `EC6108V9U`）；默认启用，待实机验证 |
| **贵州 · 贵州电信（9 市州）** | 🟡 已开放匹配，适配器已实现 | 档案 `gz-telecom`（`portal_login` frameset 门户：抓包参数直取 `frameset_builder.jsp` 并解析 `jsSetConfig` / `CTCSetConfig`）；9 市州默认启用，路径 / 字段需按当地抓包校准，待实机验证 |
| **江西 · 江西电信（11 市）** | 🟡 已开放匹配，适配器已实现 | 档案 `jx-telecom`（`hwctc_3des`，`key_source=password`，ITV 密码补 0 到 24 字节）；11 市默认启用，待实机验证 |
| **吉林 · 吉林电信（9 市州）** | 🟡 已开放匹配，适配器已实现 | 档案 `jl-telecom`（`hwctc_3des`，STB `EC6108V9`，接口 / 参数待按地市补充）；9 市州默认启用，待实机验证 |
| **广东东莞 / 广州联通** | ⛔ 占位未开放 | 目录占位条目（`supported=0`），可在控制台「运营商数据」编辑对应条目打开「已支持」并配置档案后自测 |
| **其他省份 / 地市 / 运营商** | ⛔ 未内置适配 | 电信 / 联通 / 移动 / 广电等平台差异大；可在接口中填当地 `eds_url`、`dns_server`、`service_region` 自测，并按 [Issue #4](https://github.com/CGG888/OmniIPTV_Engine/issues/4) 的 L0–L8 分层方法提交脱敏体检报告 |

> 截至 2027-01-01，代码已内置 **17 个门户档案**（`gd` / `hn` / `sc` / `hi` / `sh` / `gdcm` / `bj-unicom` / `sd-unicom` / `sd-epg` / `he-telecom` / `hb-telecom` / `js-telecom` / `js-mobile` / `cq-telecom` / `gz-telecom` / `jx-telecom` / `jl-telecom`）与 **8 种认证类型**（`eds_oauth_des3` / `json_inventory_v1` / `zte_iptvepg_des` / `zte_sh_smg` / `hwctc_3des` / `noauth_json` / `portal_login` / `epg_only`）；全国省市目录共 14 个省级行政区 218 条地区条目，其中 **214 条 `supported=1`**（电信 12 省 147 城、移动 2 省 34 城、联通 2 省 17 城、广电 1 省 16 城），4 条占位 `supported=0`（广东东莞 / 广州联通、湖南常德移动 / 联通，可在控制台「运营商数据」编辑地区条目打开「已支持」开关启用）。新增档案与地区条目默认启用，适配器已实现但除广东 / 湖南 / 海南已有实机验证记录外，其余地区仍待当地线路实测与档案配置校准（`portal_login` 路径 / 字段、`noauth_json` 的 `channels_url`、`hwctc_3des` 的 EDS / key、`epg_only` 的 `epg_xmltv_url` 等）。广东电信 IPTV（天翼高清 / 粤TV）各地市共用默认 EDS 入口 `http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL`，按账号选择「服务地区」即可隔离导出；东莞（中兴）与广州（华为 HWCTC）制式差异及实测细节见 [Issue #4 评论 #1](https://github.com/CGG888/OmniIPTV_Engine/issues/4#issuecomment-7950583360)。未列出的地区不代表技术上不可配置，但未经本项目实机验证；完整状态、限制与未接线项见[地区支持说明](tasks/docs/地区支持说明.md)（同步自 [Issue #5](https://github.com/CGG888/OmniIPTV_Engine/issues/5)）。可用能力随地区、机顶盒制式、IPTV 专网 / VLAN 与运营商策略而异；华为制式 FCC、时移三模路由等未接线项见下节。

## ⚠️ 能力边界

不说"支持一切"，这里写清楚哪些是真正接进数据通路的：

| 已接线 | 仅解析 / 库实现，未接线 |
|---|---|
| 组播 / 单播 / 回看代理（含组播回看参数 409 明确拒绝、RTSP 302 跟随、回看诊断）、符号 `/play` 与稳定 key、M3U / JSON / TXT 双轨导出与 6 个入口开关、多源容错与统一源平面（RTSP / HTTP-TS / HLS 共享上游、统一健康 `streaming.sources[]`、单播源自动切源）、FCC（电信·中兴制式，含 `streaming.fcc` 聚合诊断）、运营商门户鉴权抓取（17 档案 / 8 认证类型）与定时更新、运营商 EPG 优先叠加与第三方补缺、频道归一化 / 合并重复频道 / 九组重分、视频快照（需外置 `ffmpeg`，默认关闭）、公开媒体流资源守护（空闲 / 最低吞吐）、管理 API 鉴权 / 脱敏 / SSRF 边界 / 上游并发硬上限、画质标签（抓取优先 + SPS 探测补缺）、EPG 导出与台标本地托管（运行时设置优先于 `config.toml`，保存时校验目录）、弱网 QoS（RTSP 抖动缓冲 / HTTP-TS 连续性 / 可选 SMPTE 2022-1 FEC，`[qos] fec_enabled` 默认关）、控制台与状态页、LuCI 壳与安装 / 升级脚本 | 华为制式 FCC、时移三模 Router（`default_mode` / `local_rolling` / `http_template`）、`[splice]` 调参、`[server.security]` 的 CORS 与限流（配置仅回显，不改变行为；启动时打印 WARN）、部分 `[logging]` 键、`igmp_version` / `igmp_join_delay_ms` / `auto_fallback` 等 IGMP 调参 |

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
sh /tmp/omniiptv-install.sh -y -m ghfast -v 0.1.13   # 免交互、走镜像、锁版本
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

导出地址保留 `legacy` 与 `play` 两种风格：`?style=legacy|play` 可强制指定；不带时跟随 `[playback] export_style`（默认 `legacy`=引擎代理的运营商原始地址/参数：组播 `/rtp/`、HTTP 单播 `/http/`、RTSP 单播 `/rtsp/`）；`play`=`/play/<频道key>[/<源key>]` 短地址（隐藏运营商地址/账号参数，需 `symbolic_enabled=true`，用 `?style=play` 或显式 `export_style="play"` 启用；显式 play 下匿名访问 `?style=legacy` 返回 403，需管理员 token）。控制台「对外接口」提供 6 个入口（M3U/JSON/TXT × 默认/Key 模式）并各有独立开关。

M3U / JSON / TXT 支持 `?style=legacy|play`、`?region=<地区码>`（旧账号服务地区筛选）、`?operator=` / `?line=` / `?profile=` / `?province=` / `?city=` / `?include_untagged=1` 与 `?base=`；M3U 另有 `?simple=1` 简版、`?name=indexed`，TXT 支持 `?group=0` 关闭分组头。回看需要播放器支持 `catchup` / `catchup-source` 模板（SrcBox、Televizo 等），细节见 [使用参考](tasks/docs/使用参考.md)。

## ⚙️ 配置要点

- 配置 `config.toml`（打包版 `/etc/omniiptv/config.toml`），数据目录 `/var/lib/omniiptv`（勿放 NAND），日志 `/var/log/omniiptv`。
- 多网卡网关必须设 `unicast_interface`（指向 IPTV 专网口），组播走 `multicast_interface`。
- 改 `config.toml` 后需**重启进程**；控制台「设置」页里的网络热参数与端口可即时生效（保存后按提示重启）。
- 管理鉴权在 `[server] admin_token_mode`（`off` / `write` / `all`），默认 `write` 且未配置 token 时受保护请求 fail-closed；建议在控制台「设置 → 服务器 / 网络参数」生成高强度 `admin_token` 并按需设为 `all`。
- 地方补全源必须绑定运营商线路（清单从外部公网拉取，播放按线路走专网网卡；抓取源落库 `operator/line_id/line_key`，仅补全对应运营商+线路的频道）；运营商官方源在控制台「IPTV 接口」添加：选择省份 / 城市 / 运营商三级联动自动匹配门户档案，按档案鉴权类型填写账号 / 密码 / 机顶盒 MAC / STBID / Authenticator 等；广东电信默认 EDS 为 `eds.iptv.gd.cn:8082`，**广州填服务地区 `GZ`、东莞填 `DG`**；湖南电信选 `hn`（专网免账号，`bind_interface` 指向 IPTV 口）；当前内置 17 个门户档案、8 种认证类型，214 个地区条目默认开放匹配，其他地区可在控制台「运营商数据」查看支持状态、编辑地区条目打开支持开关或配置档案，详见[地区支持说明](tasks/docs/地区支持说明.md)。
- 可选 `[playback]`（默认 `symbolic_enabled = true`、`export_style = "legacy"`、`include_https = false`）：默认导出引擎代理的原始地址（HTTP/RTSP 单播分别走 `/http/`、`/rtsp/`）；`play` 模式提供 `/play/<频道key>[/<源key>]` 符号播放地址并隐藏运营商地址/账号参数，用 `?style=play` 或显式 `export_style = "play"` 启用。控制台「对外接口」可按入口独立开关 6 种导出。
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
| [地区支持说明](tasks/docs/地区支持说明.md) | 已支持地区 / 运营商、匹配范围、配置对应关系、限制条件与反馈方式（同步 Issue #4 / #5） |
| [开发参考](tasks/docs/开发参考.md) | API 全清单、config 结构、CLI、代码地图 |
| [iStore 上架与发版联动](packaging/istore/README.md) | 手动勾选 `sync_istore` 后提交包/元数据 PR、PAT 配置、包名架构与故障处理 |
| [CHANGELOG](CHANGELOG.md) | 版本变更 |
| [Releases](https://github.com/CGG888/OmniIPTV_Engine/releases) | 各架构产物与 sha256 清单 |

## 📄 开源许可

本项目基于 **GNU General Public License v2.0（GPL v2）** 开源，完整协议见 [LICENSE](LICENSE)：可商用部署与销售含本软件的硬件；分发或修改时必须公开对应源代码，且不得闭源后再销售。

---

> 最后更新：2026-12-31 18:10
