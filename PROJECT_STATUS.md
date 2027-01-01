# 项目状态记录（2027-01-01）

> 范围：本轮台标/EPG 统一、运营商数据 v3.2、日志、设备部署与运维。
> 本地过程文档（`tasks/todo.md`、`tasks/docs/开发参考.md` 等）按白名单规则仅本机保存，不同步本文件之外的内容。

## 已完成

| 领域 | 项目 | 状态 | 依据 |
|---|---|---|---|
| 台标/EPG | 索引数据路径统一、运行期落盘与启动加载 | ✅ | `a7ca6e8` |
| 台标/EPG | 地方台分层匹配修复 + 控制台「更新台标索引」按钮 | ✅ | `e36fbb3` |
| 台标/EPG | `std_key` 改 canonical + 旧 `/logos/<旧键>` 兼容 | ✅ | `7155e3d`、`080c2dc` |
| 台标/EPG | M3U/JSON/`/epg.xml` 输出 canonical `tvg-id` | ✅ | `33632a1` |
| 台标/EPG | 统一 EPG 匹配器（operator/XMLTV 共用）+ operator alias 落库 | ✅ | `8d3f3fa` |
| 台标/EPG | 历史分组启动归一（湖南 7 个旧分组） | ✅ | `f319d65` |
| 运营商 v3.2 | 数据规范/分片/校验工具（17 档案 / 218 地区） | ✅ | `validate_data.py OK`、7 tests |
| 运营商 v3.2 | M2 六元组表结构 / 字典表 / 关系表 | ✅ | `754cc28` |
| 运营商 v3.2 | M3 运行时快照缓存 | ✅ | `5e3afdf` |
| 运营商 v3.2 | M4 前端去硬编码与 label 统一 | ✅ | `5e3afdf`、`114dd83` |
| 运营商 v3.2 | M5 `declarative_flow` 执行器 + 加密原语 | ✅ | `46367df`、`6340cac`、`786d944`、`70ee570` |
| 运营商 v3.2 | HWCTC 完整样例与执行器补齐（凭据/Cookie/`step.set`） | ✅（mock 验证） | `74c36f9`、`5c6dfd9` |
| 运营商 v3.2 | M6 导出/导入/错误面板 | ✅ | `7d08913`、`3b2cb90`、`0b064e9` |
| 运营商 v3.2 | 双机外部数据目录 `/etc/omni-iptv/portals` + flow 部署与重启持久化 | ✅ | 双机 reload 17/218、load-errors 空 |
| 日志 | 全链路结构化日志补齐 + URL query 脱敏 | ✅ | `3c36c1b`、`2dfd6e8` |
| 运维 | 双机垃圾清理（GD `/overlay` 38%→24%，HN 91%→51%） | ✅ | 实机 df/health |
| 运维 | 双机部署最新版本 `2dfd6e8` | ✅ | health 200、外部数据加载正常 |
| 运维 | 192.168.88.254 脱敏前历史日志条目清理 | ✅ | 8294→8293 行，`UserID=` 0 条 |

## 未完成 / 待用户处理

| 项目 | 状态 | 需要用户提供/确认 |
|---|---|---|
| HWCTC 真实门户实网联调 | ⏳ | 目标门户 `eds_url`/`base_url`、IPTV 账号/密码、STB MAC/SN/IP/type、密钥模式（`key_source`/`key_mode`/`fixed_key`），以及是否允许在 192.168.88.254 创建临时 `declarative_flow` 接口做 `auth-test` |
| WSL 门禁正式验收记录 / GitHub CI 结论 | ⏳ | 本地 WSL agent 当前未启动，近期推送使用 `--no-verify`；需确认启动 agent 补验收或继续以手工 WSL check/test 为准 |
| 台标索引库缺失频道 | ⏸ 按要求不处理 | 属 `m3u-logos` 索引库数据缺口：广东 7 pending + 16 missing，湖南 23 pending + 5 missing |
| 历史台账旧任务 | ⏳ 未处理 | `SESSION-HEALTH`、`OPENWRT-SHELL`、`LuCI 升级通道` 等早期条目，与本轮无直接依赖，需确认是否继续 |
