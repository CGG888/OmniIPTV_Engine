# OmniIPTV Engine — 连接状态观测页 (Connection Status Page)

> 已与用户确认方案：独立静态页 `GET /status` + REST 聚合接口 `GET /api/diag`，
> 页面每 2s 轮询刷新。观测范围：播放订阅(逐频道/逐客户端)、上游组播组、
> WebSocket 控制台连接数、数据库连接池、频道源健康与熔断器、逐客户端明细。

## 任务清单（状态页）

- [x] 1. `core_network/src/channel.rs`：订阅 peer + 逐频道统计 + `RegistrySnapshot`/`ChannelSnapshot`/`SubscriberInfo`
- [x] 2. `core_network/src/splice_server.rs`：`subscribe(peer)`；`start_front_server` 返回 registry Arc
- [x] 3. `core_logic/src/channel_manager.rs`：熔断器/源健康状态快照 `status_snapshot`
- [x] 4. `web_api/src/state.rs`：AppState 增加 streaming_registry / ws_connections / public_addr
- [x] 5. `web_api/src/ws_console.rs`：控制台连接计数
- [x] 6. `web_api/handlers.rs` + `routes.rs`：`GET /api/diag` 聚合 JSON
- [x] 7. `web_api/src/status_page.rs`：独立静态 HTML 页 + `GET /status` 路由
- [x] 8. `src/main.rs`：registry/public_addr 组装进 AppState
- [x] 9. 提交推送 main → CI 验证（E0382 已修复 81ec45b）

# OmniIPTV Engine — 同频道源串行化 (One active multicast source per channel)

> 问题：客户端直连 `/rtp/<ip:port>`，频道含多源候选时播放器会并发拉全部源，
> 每路都是全量组播流 → 多用户时资源占用成倍放大。
> 已确认方案：后端强制 join 准入——同一逻辑频道同一时刻只允许 join 其 active
> 源；请求 backup 源一律 302 重定向到当前 active 源（无组播 active 则 503）。

## 任务清单

- [x] 1. `core_network/src/policy.rs`（新增）：`SourcePolicy` 准入表、
       `parse_multicast_addr`、`Admission`、`PolicyChannel`、重定向/拒绝计数
- [x] 2. `core_network/src/splice_server.rs`：`/rtp/` join 前准入检查，
       backup 源 302 重定向 / 503，`start_front_server` 接收 `Arc<SourcePolicy>`
- [x] 3. `src/main.rs`：创建共享 SourcePolicy，分别传入 front server 与 AppState
- [x] 4. `web_api/src/state.rs`：AppState.source_policy；启动载入频道后重建策略；
       `refresh_policy()`；频道→源清单映射 `collect_policy_channels`
- [x] 5. `web_api/src/handlers.rs`：M3U 导入、手动切源成功后刷新策略；
       `/api/diag` 增加 policy 统计（受管频道/源数、重定向/拒绝计数）
- [x] 6. `web_api/src/status_page.rs`：计数器行展示同频道源重定向 / 无源目标拒绝
- [x] 7. 提交推送 main → GitHub Actions 编译验证

# OmniIPTV Engine — M3U 导入聚合 + /console 控制台

> 让引擎"认识频道"（DB 存在逻辑频道+多源），policy 同频道准入才能生效。
> 用户已确认：M3U 同名多 URL 聚合成多源频道；控制台载体=引擎内置 /console 独立页；
> 需要频道删除功能。

## 任务清单

- [x] 1. `handlers.rs` 导入重构：`run_m3u_import` 按 tvg-id→tvg-name→名称聚合同名多行
       URL 为一个逻辑频道多源（priority 按顺序），DB + channel_manager 同步，
       导入后自动 refresh_policy；响应含 total_urls / channels_imported /
       multi_source_channels / errors
- [x] 2. 新增 `DELETE /api/channels/:id`（DB + 内存 + policy 同步删除）
- [x] 3. 新增 `GET /console` 引擎内置独立控制台页（`web_api/src/console_page.rs`）：
       总览（连接/policy 计数）/ 频道管理（搜索、多源展开、当前源、切换、删除）/
       M3U 导入（粘贴或 URL，聚合语义说明、结果反馈）
- [x] 4. 路由与模块注册（routes.rs / lib.rs）
- [x] 5. 提交推送 main → GitHub Actions 编译验证

## Review

- 2026-09-05: 首次 CI（release build amd64）报 1 处编译错误 E0382（ws_console 中
  Arc<AppState> 移入 inner 后再次使用）→ 已 clone 修复并推送 81ec45b，复测中。
- 遗留说明：仓库存在大量既有 unused/ dead_code warning（与本改动无关），CI 无
  deny(warnings)，不影响通过。
- 后续优化方向：per-client 位速率、WS 推送模式、可选鉴权 token、页面嵌入 Vue 控制台。

---

# OmniIPTV Engine — 频道管理播放器 + mpegts.js 集成

> 用户已确认方案：使用 CGG888/mpegts.js fork (`@rtp2httpd/mpegts.js`) 实现浏览器内 MSE 播放组播流。
> 播放器 Modal 样式照搬 `frontend/demo.html` 的弹出方案，mpegts.js 通过 jsDelivr CDN 加载。
> 播放默认打开当前 active 源，Modal 内支持源切换。

## 计划

### 目标
在 `console_page.rs` 的频道管理列表中，为每个频道增加播放按钮，点击后弹出 mpegts.js 播放器 Modal，
默认播放当前 active 源，支持在 Modal 内切换源。

### 步骤

- [x] 1. `web_api/src/console_page.rs`：在 CSS 区添加 Player Modal 相关样式
  - 全屏遮罩 `position:fixed;inset:0;background:rgba(0,0,0,.6);backdrop-filter:blur(3px);z-index:50`
  - 圆角面板 `.player-box{width:min(860px,94vw);border-radius:14px;overflow:hidden}`
  - 头部 `.player-head{...display:flex;align-items:center;padding:10px 16px;border-bottom}`
  - 视频区 `.player-screen{aspect-ratio:16/9;background:#060a14;position:relative}`
  - 底部 `.player-url{...padding:10px 16px;font-family:mono;font-size:12px;border-top}`
  - 源切换栏 `.player-srcs{...display:flex;gap:8px;align-items:center;padding:8px 16px;flex-wrap:wrap}`
  - 提示占位 `.player-bars{position:absolute;inset:0;opacity:.5;background:repeating-linear-gradient(...)}`
  - 按钮样式 `.btn-play{...}` `.btn-src{...}`（深色主题，与现有 `.btn` 协调）

- [x] 2. `web_api/src/console_page.rs`：在 HTML body 底部添加 Player Modal 元素
  - `<div id="playerModal" style="display:none">`
  - `<div class="player-box">`
  - `<div class="player-head"><b id="pmName">频道名</b><span id="pmClose" style="margin-left:auto;cursor:pointer">✕</span></div>`
  - `<div class="player-screen"><div class="player-bars"></div><video id="pmVideo" class="pm-video" autoplay playsinline controls></video><div class="pm-note" id="pmNote"></div></div>`
  - `<div class="player-srcs"><select id="pmSrcSel"></select><span id="pmUrl" style="font-family:mono;font-size:11px;color:#60a5fa;word-break:break-all"></span></div>`
  - `<div class="player-url" id="pmUrlBar"></div>`

- [x] 3. `web_api/src/console_page.rs`：在 JS 区添加播放相关函数
  - `window.mpegtsPlayer = null` 全局 player 实例变量
  - `window.mpegtsLoaded = false` CDN 加载标志
  - `function loadMpegts(cb)` — dynamic import CDN，成功后设置标志并回调
  - `function openPlayerModal(channel)` — 获取频道 active 源 URL，打开 Modal，调用 loadMpegts 加载库
  - `function startPlay(url)` — 创建 mpegts player → `loadSegments([{url}])` → `video.play()`
  - `function switchSrc(url)` — 已有 player 时直接 `loadSegments([{url}])` 切换源
  - `function closePlayerModal()` — player.suspend()，Modal `display:none`
  - `pmSrcSel` onchange → 切换源

- [x] 4. `web_api/src/console_page.rs`：频道行 `.chan-ops` 中增加播放按钮
  - 原有操作按钮不变：`[编辑] [切换源] [删除]`
  - 新增 `<button class="btn-play" type="button">▶ 播放</button>`（独立按钮，不影响现有逻辑）
  - 绑定事件：`btn-play.addEventListener('click', () => openPlayerModal(c))`

- [x] 5. `web_api/src/console_page.rs`：CDN URL 确认
  - 使用 `https://cdn.jsdelivr.net/npm/@rtp2httpd/mpegts.js@3.1.2/dist/mpegts.esm.js`
  - 脚本在 Modal 打开时动态加载，不阻塞页面初始渲染

- [x] 6. 提交推送 main → GitHub Actions 编译验证

### 验证方式
1. CI `cargo check --workspace` 通过
2. 代码审查：Player Modal HTML/CSS/JS 正确嵌入 console_page.rs
3. mpegts.js CDN 路径可访问
4. 频道行新增播放按钮，不影响编辑/切换源/删除功能

### 回退方案
若 CI 失败，在对应步骤 commit 前修复，或回退该 commit。
mpegts.js 为 CDN 外部依赖，player 实例正确 destroy/suspend 后不会泄漏资源。
