<!--
  请用简体中文填写；代码注释保持英文。
  一个 PR 聚焦一件事，说明改了什么、为什么，以及影响面和验证证据。
  不要粘贴真实账号密码、机顶盒 MAC、accountinfo、admin_token、Cookie/token、真实订阅或回看地址。
  未修复的安全漏洞请按 SECURITY.md 私下报告，不要公开提 PR 暴露细节。
-->

## 变更说明

- 关联 Issue：Closes #
- 变更类型（勾选适用项）：
  - [ ] `feat`：新功能 / 能力增强
  - [ ] `fix`：缺陷修复
  - [ ] `docs`：文档 / 官网
  - [ ] `refactor` / `perf` / `style`：重构、性能或样式
  - [ ] `test`：测试补充或调整
  - [ ] `chore`：打包、CI、工具或依赖

**改了什么、为什么：**

<!-- 简要说明动机、实现思路与关键取舍；一行说明不清时补充上下文。 -->

## 影响范围

- 涉及功能（勾选适用项）：
  - [ ] 组播转发（`/rtp/` `/udp/` `/live/`、IGMP join、`splice`）
  - [ ] 单播 / 回看代理（`/http/` `/rtsp/`、回看参数重写、RTSP 302 跟随）
  - [ ] 运营商 FCC 快速换台（电信 / 中兴制式）
  - [ ] 符号播放与稳定 key（`/play`）
  - [ ] 多源容错、看门狗与自动切源（`[failover]`）
  - [ ] 播放列表导出（`/iptv.m3u|m3u8|json|txt`、`?style|region|base`）
  - [ ] 运营商接口鉴权与抓取（EDS / OAuth / simple、定时刷新）
  - [ ] EPG / 节目单（`/epg.xml`、`/epg`、覆盖率与容量）
  - [ ] 台标补抓与本地托管（`/logos`）
  - [ ] 视频快照 / 预览图（`[snapshot]`，依赖外置 `ffmpeg`）
  - [ ] 控制台 `/console` 或状态页 `/status`
  - [ ] 管理鉴权 / REST API / 安全边界
  - [ ] OpenWrt 打包、安装脚本、LuCI 与升级
  - [ ] 文档 / 官网
  - [ ] 其他：

- 兼容性与运行影响（勾选适用项并说明）：
  - [ ] 新增 / 修改配置键或默认值（须同步 `config.toml.example`、示例与文档）
  - [ ] 改动 REST API / WebSocket / 导出格式
  - [ ] 改变默认行为或兼容性（请说明迁移、回滚与降级方式）
  - [ ] 涉及数据库结构或数据迁移
  - [ ] 需要重启进程 / 重新抓取频道 / 重抓 EPG / 清理播放器缓存
  - [ ] 界面变化（请附脱敏后的改动前后截图）
  - [ ] 无用户可见影响

- 风险等级：<!-- 低 / 中 / 高；说明依据与最坏影响，纯文档可写“低（仅文档）” -->
- 未接线 / 仅解析能力说明：<!-- 若涉及华为 FCC、时移三模、QoS、[splice]、CORS/限流、部分 logging/IGMP/EPG 键、XTream Codes 等，请明确未将其描述为已实现；否则写“不涉及”。 -->

## 测试与验证

> [!NOTE]
> CI（Linux / Rust 1.98.1）当前只运行下方 `cargo check` 与 `cargo test` 两步；**没有** `cargo fmt --check`、clippy 或 sanitizer 门禁。`omni_qos_engine` 尚未接线被整包排除，另有 5 个既有失败用例被显式跳过——不要通过删除断言、加 `#[ignore]` 或大范围格式化来“让门禁变绿”。外部 PR **不会自动触发** GitHub Actions，由维护者在评审时评估并运行验证；合入 `main` 后再走 CI 与发布 / 实机验证流程。

- [ ] `cargo check --workspace --all-targets --locked` 通过
- [ ] `cargo test --workspace --locked --exclude omni_qos_engine -- --skip ...` 通过
- [ ] 实际环境验证（代码改动）：已记录设备 / 架构 / 固件或发行版、版本与 commit、操作步骤与观察结果；未验证部分如实说明
- [ ] 控制台 / 状态页改动已实际刷新页面验证（注意浏览器缓存）；涉及界面变化时已附脱敏截图
- [ ] 仅文档改动：已核对命令、路径与链接，并在修改的 `.md` 文末维护 `> 最后更新：YYYY-MM-DD HH:MM`

```bash
# 提交前自测命令（Linux / WSL2；不要在 Windows 原生 PowerShell 运行）
cargo check --workspace --all-targets --locked

cargo test --workspace --locked --exclude omni_qos_engine -- \
  --skip epg_matcher::tests::test_match_channel \
  --skip epg_matcher::tests::test_normalize \
  --skip epg_xmltv::tests::ingest_filters_and_is_idempotent \
  --skip logo_store::tests::sanitize_keeps_safe_names_only \
  --skip logo_store::tests::upsert_and_list_registry
```

**验证记录：**

<!-- 贴出关键结果（如 N passed / N failed）、实机验证步骤与结论；未跑或失败项说明原因。 -->

## 审查与合并自查

- [ ] 分支基于最新 `main` 并已 rebase；提交信息为英文 `<type>: <subject>`，一个 PR 聚焦一件事
- [ ] 已同步相关文档（如 `README.md`、`CONTRIBUTING.md`、`tasks/docs/使用参考.md`、配置示例）；新增官方文档已更新 README 导航；正式开发参考 / 任务台账 / 文档更新日志 / 发版说明由维护者合入后同步
- [ ] 新增或修复的行为附有可独立运行的单元测试或最小复现；涉及真实组播、FCC、EDS 门户或外网 EPG 的测试已标为可选 / 手工，不依赖外网或真实账号
- [ ] 已核对实现现状：未把库代码 / 仅解析配置描述为“已接线”，也未在文档中只写“已支持”而省略前置条件或限制
- [ ] 未提交构建产物、个人配置、日志、数据库或编辑器临时文件；未无故修改 `Cargo.lock`；如新增或升级依赖，已说明理由、许可证与验证情况
- [ ] 已对 diff、日志、截图和示例完成脱敏：无真实账号密码、机顶盒 MAC、`accountinfo`、`admin_token`、Cookie / token、订阅与回看地址、公网 IP 或他人隐私
- [ ] AI 辅助的改动已由本人理解、审查并实际验证，能够承担正确性责任
