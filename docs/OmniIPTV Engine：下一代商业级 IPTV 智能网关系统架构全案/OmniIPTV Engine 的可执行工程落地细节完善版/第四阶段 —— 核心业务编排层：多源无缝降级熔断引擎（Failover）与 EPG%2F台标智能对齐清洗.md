# 第四阶段 —— 核心业务编排层：多源无缝降级熔断引擎（Failover）与 EPG/台标智能对齐清洗

当底层传输（Zero-Copy、FCC、FEC）构筑起坚如磐石的网络通道后，我们迎来了整个系统的**业务中枢与智能化大脑：第四阶段 —— 核心业务编排层：多源无缝降级熔断引擎（Failover）与 EPG/台标智能对齐清洗** (`core_logic/channel_manager.rs` & `core_logic/epg_matcher.rs`)。


---

### 第四阶段：核心业务编排与智能清洗引擎

#### 1. 模块定位与核心难点

在实际的 IPTV 运维中，运营商的物理源经常面临以下问题：

* **突发性断流**：某个组播源（如 `udp://239.1.1.1:8000`）毫无征兆地卡死或黑屏。
* **命名极度混乱**：扫出的频道名字五花八门（如 `CCTV-1综合(高清)`、`cctv1_hd`、`cctv 1`），播放器无法识别 EPG。
* **解决方案**：引入"逻辑频道与物理源解耦（Logical vs Physical）"架构，并利用大厂标准的算法实现智能对齐与无缝热备切流。


---

#### 2. 多源无缝降级切流引擎 (`core_logic/channel_manager.rs`)

##### 架构设计逻辑：


1. **逻辑频道（Logical Channel）**：对外暴露一个统一的频道 ID（如 CCTV-1），对应一个固定的拉流地址（如 `/live/cctv1.ts`）。
2. **物理源矩阵（Physical Streams）**：每个逻辑频道可以绑定多个物理源并设定优先级：

* **Priority 1 (主力源)**：本地电信组播。
* **Priority 2 (备用源 A)**：联通单播备份。
* **Priority 3 (备用源 B)**：互联网开源直播源。


3. **无缝熔断（Seamless Failover）**：

* 后台守护线程以 200ms 的频率对当前活跃源进行"探针心跳（零数据包到达或码率归零）"。
* 一旦主源连续 3 次心跳异常，网关触发熔断，**在 0.5 秒内无缝切换到备用源**。
* 结合第二阶段的 RingBuffer，**客户端完全感知不到断流，不会弹出"播放错误"或转圈**。

##### Rust 核心切流控制状态机：

```rust
use tokio::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum SourceStatus {
    Healthy,
    Degraded,
    Dead,
}

pub struct StreamMonitor {
    stream_id: u32,
    url: String,
    last_packet_time: Instant,
    status: SourceStatus,
}

impl StreamMonitor {
    /// 探针检测循环：若超过 1 秒没有 TS 数据包注入，则标记为 Dead
    pub async fn check_health(&mut self) -> SourceStatus {
        let elapsed = self.last_packet_time.elapsed();
        if elapsed > Duration::from_secs(1) {
            self.status = SourceStatus::Dead;
        } else if elapsed > Duration::from_millis(400) {
            self.status = SourceStatus::Degraded;
        } else {
            self.status = SourceStatus::Healthy;
        }
        self.status.clone()
    }
}
```


---

#### 3. FTS5 + Levenshtein 智能台标与 EPG 绑定引擎 (`core_logic/epg_matcher.rs`)

手动给几百个乱码频道对齐 EPG 和台标是一场噩梦。OmniIPTV 引入 **SQLite FTS5（全文检索）** 与 **Levenshtein（编辑距离算法）**，实现自动化清洗。

##### 工作流：


1. **模糊匹配池**：内置中国广电标准频道名称库（如 `CCTV-1 综合`、`湖南卫视`、`浙江卫视`）。
2. **相似度计算**：当扫网得到一个残缺名称（如 `cctv-1-hd-bt`），系统利用 Levenshtein 算法计算其与标准库的距离。
3. **自动化绑定**：距离低于阈值的频道自动打上 `tvg-id="cctv1"` 标签，并从内置缓存库中拉取高清 SVG/WebP 台标。

##### SQL 核心清洗与检索语句：

```sql
-- 利用 SQLite FTS5 全文检索模块快速模糊初筛
CREATE VIRTUAL TABLE epg_standard_fts USING fts5(channel_name, tvg_id, logo_url);

-- 查询与抓取名称最匹配的标准 EPG 节点
-- (在 Rust 中结合 fuzzy-matcher 或 levenshtein 库对结果二次精准打分)
SELECT tvg_id, logo_url 
FROM epg_standard_fts 
WHERE epg_standard_fts MATCH ? 
ORDER BY rank 
LIMIT 1;
```


---

#### 4. 数据库表结构的联动闭环

为了支撑多源绑定与智能清洗，系统的 SQLite 必须具备如下关联关系：

```sql
-- 1. 物理流源表 (存放所有扫描到的原始地址及健康度)
CREATE TABLE physical_streams (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    raw_url TEXT NOT NULL UNIQUE,
    bitrate_kbps INT DEFAULT 0,
    status TEXT DEFAULT 'ACTIVE',
    last_checked_at DATETIME
);

-- 2. 对外暴露的逻辑频道表 (最终在 M3U 中呈现)
CREATE TABLE logical_channels (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_num INT NOT NULL,
    name TEXT NOT NULL,          -- 洗净后的标准名称 (如 CCTV-1 综合)
    tvg_id TEXT,                 -- 绑定的 EPG 标识
    logo_url TEXT                -- 台标地址
);

-- 3. 多源绑定关系表 (实现主备切换的权重桥梁)
CREATE TABLE channel_stream_mappings (
    logical_channel_id INT NOT NULL,
    physical_stream_id INT NOT NULL,
    priority INT DEFAULT 1,      -- 1 为主力，2 为备用
    FOREIGN KEY(logical_channel_id) REFERENCES logical_channels(id) ON DELETE CASCADE,
    FOREIGN KEY(physical_stream_id) REFERENCES physical_streams(id) ON DELETE CASCADE
);
```


---

### 五、 必须重视的工程边界条件与"避坑"指南 (Core Logic 篇)


1. **主备源反复横跳的"震荡（Flapping）"现象**：

* **风险**：如果主源和备用源的信号都在临界点波动，系统会在 1 秒内不停地在"主源 $\to$ 备用源 $\to$ 主源"之间切换，导致播放器崩溃。
* **执行对策**：引入**迟滞计数器（Hysteresis）与冷却时间**。当触发降级切到备用源后，**必须在至少 30 秒内锁死在备用源上**，即使主源在第 5 秒恢复了也不允许立刻切回去，确保画面绝对平稳。


2. **EPG 命名陷阱（地方台重名冲突）**：

* **风险**：全国有很多个叫"新闻频道"的台，如果只靠模糊匹配，很容易把"台州新闻"错配成"北京新闻"。
* **执行对策**：匹配引擎必须引入**地域特征权重**（例如根据用户在配置中填写的省份/城市代码，优先匹配带有该地域前缀的台）。


---

至此， OmniIPTV Engine 的底层传输、画质增强、多源高可用与核心业务清洗已经全部构建完毕。

接下来，我们将进入最后一个收官模块：**第五阶段 —— 全局回看/时移兼容层（三模架构：模板重写、RTSP PLTV桥接、本地 SSD 滚动录制）与 Web 运维控制台架构**。