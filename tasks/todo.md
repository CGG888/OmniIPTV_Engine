# OmniIPTV Engine — 连接状态观测页 (Connection Status Page)

> 已与用户确认方案：独立静态页 `GET /status` + REST 聚合接口 `GET /api/diag`，
> 页面每 2s 轮询刷新。观测范围：播放订阅(逐频道/逐客户端)、上游组播组、
> WebSocket 控制台连接数、数据库连接池、频道源健康与熔断器、逐客户端明细。

## 任务清单

- [x] 1. `core_network/src/channel.rs`：订阅记录 peer、逐频道统计(packets/bytes/dropped)、
       生命周期/流格式对外快照 `RegistrySnapshot` / `ChannelSnapshot` / `SubscriberInfo`
- [x] 2. `core_network/src/splice_server.rs`：`subscribe(peer)`、`start_front_server`
       返回 `Arc<ChannelRegistry>` 供 web_api 共享
- [x] 3. `core_logic/src/channel_manager.rs`：熔断器状态 + 频道/源健康快照接口
- [x] 4. `web_api/src/state.rs`：AppState 增加 streaming_registry / ws_connections / public_addr
- [x] 5. `web_api/src/ws_console.rs`：控制台连接计数
- [x] 6. `web_api/src/handlers.rs` + `routes.rs`：`GET /api/diag` 聚合 JSON
- [x] 7. `web_api/src/status_page.rs`：独立静态 HTML 状态页 + `GET /status` 路由
- [x] 8. `src/main.rs`：把 registry/public_addr 组装进 AppState
- [x] 9. 提交推送 main → GitHub Actions cargo check 验证

## Review

- 2026-xx: 提交推送触发 CI，待观察 cargo check 结果。
- 后续优化方向：per-client 位速率、WS 推送模式、可选鉴权 token、页面嵌入 Vue 控制台。
