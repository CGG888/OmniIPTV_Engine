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
- [ ] 7. 提交推送 main → GitHub Actions 编译验证

# OmniIPTV Engine — M3U 导入聚合 + /console 控制台

> 让引擎"认识频道"（DB 存在逻辑频道+多源），policy 同频道准入才能生效。
> 用户已确认：M3U 同名多 URL 聚合为多源频道；控制台载体=引擎内置 /console
> 独立页；需要频道删除功能。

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
- [ ] 5. 提交推送 main → GitHub Actions 编译验证

## Review

- 2026-09-05: 首次 CI（release build amd64）报 1 处编译错误 E0382（ws_console 中
  Arc<AppState> 移入 inner 后再次使用）→ 已 clone 修复并推送 81ec45b，复测中。
- 遗留说明：仓库存在大量既有 unused/ dead_code warning（与本改动无关），CI 无
  deny(warnings)，不影响通过。
- 后续优化方向：per-client 位速率、WS 推送模式、可选鉴权 token、页面嵌入 Vue 控制台。
