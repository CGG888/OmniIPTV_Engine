# 第三方 EPG 与台标全局统一标准

> 目标：EPG 与台标的**接入、匹配、展示**规则全局统一，地区差异只允许存在于门户抓取适配层；运营商新增地区无需重复适配匹配/台标/叠加逻辑。
> 范围：所有 `epg_providers`（`operator` / `xmltv` / `diyp`）、台标管线（`logo_template` / 官方台标 / 库内复用 / 托管下载）、导出（`/epg.xml`、`/iptv.m3u`）。
> 状态：标准草案（含需确认项），未改动代码。数据采集：2026-12-26（广东 `192.168.88.254`、湖南 `12.12.12.254` 实机）。

## 1. 统一频道标识（三层，全局一致）

| 标识 | 定义 | 用途 | 示例 |
|---|---|---|---|
| `canonical_key` | `channel_match_key` / `canonical_channel_key` 产出；去分隔符、保留 `+`/`K`/地区词 | **全局唯一频道标识**：导出 `tvg-id`、EPG key 归一、台标 key 派生、跨地区合并 | `CCTV1`、`CCTV5+`、`CCTV164K`、`湖南卫视`、`CGTN英语` |
| `operator_id` | 门户/feed 原始标识（湖南 importId、广东 EDS ChannelID、第三方 feed id） | 运营商 EPG 精确匹配、回看绑定、源追踪；仅存 `epg_channel_id` / `import_key` / `epg_aliases.epg_key` | `201500000063` |
| `display_name` | 统一命名规范（见《央视命名规范》） | 展示、导出 `tvg-name`、分组判定 | `CCTV-1综合` |

规则：

1. 任何地区接入都必须把门户频道映射到 `canonical_key`；`tvg-id` 输出一律为 `canonical_key`（**不**输出 importId）。
2. `operator_id` 永不参与跨地区标识、台标 key 与显示名。
3. 同一 `canonical_key` 在不同地区代表同一频道；源（组播/单播/FCC/回看）按地区叠加，不新建频道。

## 2. EPG 接入与匹配（全局统一）

### 2.1 统一匹配器（替换现有两套规则）

所有 provider（`operator` / `xmltv` / `diyp`）走同一优先级链，命中即停：

| 顺序 | 匹配依据 | 说明 |
|---|---|---|
| 1 | 手工别名 | `epg_aliases.source='manual'`（人工绑定，最高优先，锁定不被自动覆盖） |
| 2 | `operator_id` 精确匹配 | 门户/feed id ↔ 本机 `epg_channel_id` / `import_key` |
| 3 | `canonical_key` 匹配 | 双方各自归一后比较 |
| 4 | `display_key` 匹配 | 去噪显示名（去空白、小写、去 `频道`/`-测试` 后缀） |
| 5 | 无匹配 | 记入「未覆盖」清单，不写入 |

现状不一致（需统一）：

| 环节 | `xmltv` 现状 | `operator` 现状 | 统一后 |
|---|---|---|---|
| 归一函数 | `norm_key`（alphanumeric 归一） | `display_key` + `canonical_channel_key` | 统一 `canonical_key` + `display_key` 两级 |
| id 匹配 | feed `tvg-id` ↔ 本机 tvg-id | 无（仅名字；湖南待加 importId） | 统一 `operator_id` 精确匹配（第 2 步） |
| 结果持久化 | `epg_aliases`（auto/manual + confidence） | 直接写 `epg_cache`，不落 alias | 统一落 `epg_aliases`（auto 可被 manual 覆盖） |

### 2.2 入库与 key 归属

- 入库：`epg_cache(channel_id, program_name, start_time, end_time, description, provider, date)`，唯一键 `(channel_id, provider, start_time)`，重复即 upsert（现状保留）。
- `channel_id` 存 **feed/provider 侧 key**（保持 provider 内部一致）；展示与导出统一经 `canonical_key_map`（`epg_channel_id` + `epg_aliases`）归一到本机 `canonical_key`（现状已具备，需扩展到 operator）。
- 时区：入库统一按 provider `timezone`（缺省 `+08:00`）；导出按引擎本地时区。

### 2.3 展示与叠加（全局统一，不按地区）

- 叠加规则：`overlay_programs` —— 按 `priority` 升序（数字小者胜），高优先占先，低优先被裁剪到未覆盖时段；同 priority 按 `start_time`。
- 默认优先级：`operator` = `-100`（官方占先）；第三方 `xmltv`/`diyp` = `0` 起（可配）。
- 导出窗口：`/epg.xml` 用 `past_days`（≥7）与 `prefetch_days`（未来）；全国一套配置，不按地区。
- 联动：`sync_after_source`（官方源抓取成功后自动排队运营商 EPG → 启用联动的第三方源）保持全局语义。

## 3. 台标映射（全局统一）

### 3.1 key 派生

- 唯一 key：`logo_key = canonical 短名`（图标集命名，如 `CCTV1`、`CCTV5+`、`湖南卫视`）。
- **禁止**用 importId / 地区标识生成 key（现状湖南 `{key}` 展开为 importId → 全部 404）。
- 候选兜底：`规范名 → 图标集别名` 列表按序尝试（例：`CGTN纪录` → `CGTN纪录`/`CGTN记录`/`CGTNDOC`；`CCTV-4中文国际欧洲` → `CCTV4欧洲`/`CCTV4EUO`），命中即缓存到 `logo_registry`。

### 3.2 来源优先级（全局一致，不按地区）

| 顺序 | 来源 | 说明 |
|---|---|---|
| 1 | 手动编辑 | 人工上传/指定后锁定，自动流程不再覆盖 |
| 2 | `logo_template` | 第三方图标库；变量 `{key}`=canonical 短名、`{id}`=`tvg-id`、`{name}`=显示名 |
| 3 | 官方台标 | 门户 `LogoURL` / `LogoImg` / `ChannelLogo` |
| 4 | 库内复用 | `reused_logo`（历史已解析） |
| 5 | 无 | `logo_registry.status='missing'` |

### 3.3 托管与命名

- `std_key = sanitize_std_key(canonical_key)`（小写、保留字母数字/CJK/`._-`、禁 `..`、≤180）。
- 现状用**显示名**生成 `std_key`（广东实机 `/logos/cctv-1综合.png`）→ 改名会漂移；建议统一 `canonical_key`（需确认是否迁移旧文件）。
- 状态机：`pending` / `ok` / `missing` / `retry`；`src_url`、`bytes`、`err`、`at_ms` 记录在 `logo_registry`。

## 4. 冲突校验要求（统一，导入/抓取后执行）

| 校验项 | 判定 | 处理 |
|---|---|---|
| 重复频道 | 多个 `logical_channels` 归一到同一 `canonical_key` | 报告，不自动合并；提供「合并等价源/合并重复频道」入口（已有 `/api/channels/normalize`） |
| 一 key 多频道（provider 侧） | 同一 feed/门户 key 命中多个本机频道 | 报告冲突；仅写最高置信度，其余列为候选 |
| 一频道多 key | 同一 provider 下多个 feed key 命中同一频道 | 取最高置信度；其余记为候选 alias，不写入 |
| EPG 未覆盖 | 频道在任何 provider 下无节目 | 计入 `missing`（`/api/epg/overview` 已提供按天/按分组矩阵） |
| 时间重叠 | 跨 provider 节目时段重叠 | 按 priority 裁剪（现状），统计被裁剪行数 |
| 台标缺失/冲突 | 同 `canonical_key` 多个源 URL，或下载失败 | 取优先级最高源；失败记 `err` 并进入 `retry` |
| 命名不合规 | 显示名/分组未归一 | 报告并给出建议值（不静默改写） |

## 5. 地区适配边界

| 层 | 允许地区差异 | 禁止 |
|---|---|---|
| 门户抓取适配 | ✅ `portal_region` 决定协议（广东 EDS/OAuth、湖南 ZTE/芒果 JSON）、频道清单、EPG 接口、官方台标字段 | — |
| 频道标识 / 命名 / 分组 | ❌ | 统一 `canonical_key`、统一命名规范、统一 `auto_group` |
| EPG 匹配 / 入库 / 叠加 / 导出 | ❌ | 统一匹配器、统一 `epg_cache`、统一 priority 语义 |
| 台标 key / 优先级 / 托管 | ❌ | 统一 `logo_key`、统一优先级、`logo_registry` |
| 配置 | ❌ | `past_days`/`prefetch_days`/priority/`logo_template`/别名表全国一套 |

新增地区只需实现一个适配器：`门户 → 统一频道模型{canonical_key, operator_id, display_name, group, official_logo, sources, epg_programs}`。

## 6. 分组统一（湖南按广东标准）

广东实机标准分组（9 组，219 频道）：`央视` 27、`卫视` 47、`4K频道` 14、`央视网台` 17、`付费频道` 23、`少儿频道` 10、`教育频道` 7、`体育频道` 15、`地方台` 59。

湖南本机非标准分组（历史 M3U 导入带入，需归一）：

| 现状分组 | 数量 | 归一（`auto_group`） |
|---|---|---|
| `4K/超高清` | 3 | `4K频道` |
| `湖南` | 11 | 逐条判定：卫视 / 地方台 / 少儿频道 / 教育频道 / 付费频道 |
| `市级台` | 23 | `地方台` |
| `县级台` | 28 | `地方台` |
| `数字付费` | 7 | `付费频道`（按 `is_paid_channel` 判定） |
| `港台` | 2 | 含「卫视」→ `卫视`，否则 `地方台` |
| `少儿` | 1 | `少儿频道` |

湖南**官方抓取**（`group_rule=auto`）已按 `auto_group` 产出标准分组；门户 `categoryId` 不参与分组。

## 7. 现状差异与迁移清单

| 项 | 现状 | 统一后 | 影响 |
|---|---|---|---|
| `tvg-id` | 广东 canonical；湖南 importId | 全部 canonical | 导出、播放 key、第三方播放器 |
| EPG 匹配 | xmltv `norm_key` / operator `display_key` 两套 | 统一匹配器（§2.1） | 覆盖数、alias 落库 |
| operator alias | 不落 `epg_aliases` | 统一落库 | 可观测性、手工纠错 |
| 台标 key | 湖南 importId（404）；广东 canonical | 统一 canonical 短名 + 别名兜底 | 台标可用性 |
| `std_key` | 显示名 sanitize | `canonical_key` sanitize | 广东已有 `/logos/*.png` 路径 |
| 分组 | 湖南含 7 个非标准分组 | 9 个标准分组 | 导出 `group-title`、播放器分组 |

## 8. 需确认项

1. `tvg-id` 是否全国改 `canonical_key`（`epg_channel_id`/`import_key` 保留 operator_id）？
2. 统一匹配器是否替换现有 `norm_key`/`display_key` 两套逻辑？是否保留旧 alias（`epg_aliases` 现有行如何迁移）？
3. operator EPG 是否落 `epg_aliases`（auto/manual + confidence）？
4. `std_key` 是否从显示名改为 `canonical_key`（广东已托管文件是否迁移/兼容旧 URL）？
5. 手动台标与手动 alias 是否锁定（自动流程不再覆盖）？
6. 湖南 7 个非标准分组是否执行一次性归一迁移？重复频道是否合并（`/api/channels/normalize`）？
7. 未匹配 feed key 是否保留为「候选」供人工绑定（当前直接丢弃）？
8. 冲突校验报告的落地形式：导入/抓取响应字段、控制台页面，还是独立 `/api/validate` 端点？

## 9. 代码落地建议（待确认后实施）

| 位置 | 建议 |
|---|---|
| 新增 `web_api/src/channel_identity.rs` | `canonical_key()`、`display_key()`、`operator_id` 匹配、别名候选、统一匹配器 `match_channel()` |
| `core_logic/src/epg_xmltv.rs` | `associate_channels` 改用统一匹配器；operator 抓取结果同样落 `epg_aliases` |
| `web_api/src/epg_operator.rs` | 去掉匹配层地区分支（保留抓取层 `portal_region` 分派）；`fetch_hunan`/`fetch_gd` 共用匹配与入库 |
| `web_api/src/iptv_interface.rs` | `logo_key` 纯数字 tvg-id 回退台名 + 别名兜底；`tvg_id` 输出 canonical |
| `core_logic/src/logo_store.rs` | `std_key` 改用 canonical（保留旧键兼容映射） |
| 新增校验 | 导入/抓取后统一冲突校验，输出报告（重复频道/未覆盖/一 key 多频道/命名不合规） |

## 10. 本次实施决策（2026-12-26）

已实施（低风险高收益，不动历史数据）：

| 项 | 决策 | 说明 |
|---|---|---|
| EPG 未来节目 | ✅ 实施 | `hunan_portal::playbill_url` 增加 `afterDay`；窗口 = 过去 `past_days.clamp(7,14)`（上限 8）+ 未来 7，合计 ≤15；单测覆盖 clamp |
| 匹配统一 | ✅ 实施 | `resolve_target` 增加 `portal_id` 优先（命中 `epg_channel_id`），再走 display/canonical 名字兜底；广东传空 id（行为不变）；单测覆盖重名场景 |
| 台标 key | ✅ 实施 | `logo_key` 在 tvg-id 为纯数字（importId）时改用 `channel_match_key(门户台名)`，修复湖南 `{key}` 全部 404；非数字 id 与空 id 行为不变 |
| 冲突校验端点 | ⏸ 不做 | 复用现有 `/api/epg/overview`（覆盖矩阵）与 `/api/channels/normalize`（合并重复） |
| 未匹配 feed key | ⏸ 保持丢弃 | 避免引入未绑定数据；后续可加候选清单 |

暂不实施（需数据迁移或会改变既有绑定，风险高于收益）：

| 项 | 决策 | 原因 |
|---|---|---|
| `tvg-id` 全国改 canonical | ⏸ 不做 | 会改变导出与播放 key；匹配层已用 `operator_id` 优先，跨地区识别不再依赖 tvg-id |
| `std_key` 改 canonical | ⏸ 不做 | 广东已托管 `/logos/<显示名>.png`，迁移会断链 |
| 统一匹配器替换 xmltv `norm_key` | ⏸ 不做 | 第三方 XMLTV 匹配行为变化风险大；本次只统一 operator 侧 |
| operator 落 `epg_aliases` | ⏸ 不做 | 需迁移与 UI 支持，后续迭代 |
| 手动台标/alias 锁定 | ⏸ 保持现状 | manual 已在 `epg_aliases` 优先；台标手动编辑已失效 registry |
| 分组归一迁移 | ⏸ 不做 | 仅湖南官方抓取按广东 `auto_group` 标准产出；历史导入分组不动 |
| 重复频道合并 | ⏸ 不做 | 由用户通过「合并重复频道」显式执行 |
