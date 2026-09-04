# 核心业务编排层 —— 多源无缝降级熔断 (Failover) 与 SQLite FTS5 / Levenshtein 智能台标 EPG 清洗引擎

# 第四阶段：核心业务编排层 —— 多源无缝降级熔断 (Failover) 与 SQLite FTS5 / Levenshtein 智能台标 EPG 清洗引擎

在完成了底层的零拷贝传输（阶段一）、极速切台（阶段二）和抗丢包 QoS（阶段三）后，OmniIPTV Engine 迎来了中枢大脑：**第四阶段 —— 核心业务编排层**。

本阶段主要解决两大生产痛点：


1. **物理源脆弱性**：运营商组播源经常发生断流、黑屏或长时间卡死，系统必须具备毫秒级多源无缝降级熔断（Failover）能力，且切源过程对下游客户端完全透明（不断开 TCP 连接）。
2. **数据脏乱差**：各地 IPTV 导出的 M3U 列表频道命名千奇百怪（如 `[高清] CCTV-1(测试版)_V`），必须通过 **SQLite FTS5 全文检索与 Levenshtein 编辑距离算法** 实现智能化清洗、归类与台标/EPG 自动绑定。


---

## 一、 模块一：多源无缝熔断降级引擎 (`core_engine/src/failover.rs`)

该模块维护一个频道的**主备源链（Primary -> Backup 1 -> Backup 2）**。后台健康监测协程（Health Watchdog）实时听取数据流的吞吐情况，一旦主源超时无数据，瞬间原子切换到备用源，而向下输出的管道流保持连续。

```rust
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{self, Duration, Instant};
use tracing::{error, info, warn};

#[derive(Clone, Debug)]
pub enum StreamSourceType {
    Multicast { addr: std::net::Ipv4Addr, port: u16, interface: std::net::Ipv4Addr },
    Http { url: String },
}

#[derive(Clone, Debug)]
pub struct PhysicalSource {
    pub id: u32,
    pub priority: u8, // 数值越小优先级越高
    pub source_type: StreamSourceType,
}

pub struct FailoverOrchestrator {
    sources: Vec<PhysicalSource>,
    current_index: usize,
    timeout_threshold: Duration,
}

impl FailoverOrchestrator {
    pub fn new(mut sources: Vec<PhysicalSource>, timeout_ms: u64) -> Self {
        // 按优先级升序排列 (Priority 0 为绝对主力源)
        sources.sort_by_key(|s| s.priority);
        Self {
            sources,
            current_index: 0,
            timeout_threshold: Duration::from_millis(timeout_ms),
        }
    }

    /// 获取当前生效的主力物理源
    pub fn get_active_source(&self) -> Option<&PhysicalSource> {
        self.sources.get(self.current_index)
    }

    /// 触发熔断切换：平滑漂移到下一个可用的备用源
    pub fn switch_to_next_backup(&mut self) -> bool {
        if self.sources.is_empty() {
            return false;
        }
        
        let old_index = self.current_index;
        self.current_index = (self.current_index + 1) % self.sources.len();
        
        if self.current_index != old_index {
            warn!(
                "Primary stream stalled! Failover triggered. Switched from source index {} to backup index {}",
                old_index, self.current_index
            );
            true
        } else {
            false
        }
    }

    /// 带有看门狗监控的拉流熔断包装器
    pub async fn monitor_and_feed<F, Fut>(
        &mut self,
        mut feed_generator: F,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnMut(PhysicalSource) -> Fut,
        Fut: std::future::Future<Output = Result<usize, std::io::Error>>,
    {
        loop {
            let active_source = match self.get_active_source() {
                Some(s) => s.clone(),
                None => return Err("No available physical sources left in pool.".into()),
            };

            info!("Connecting to physical source ID: {}...", active_source.id);
            
            let mut last_packet_time = Instant::now();
            let (tx, mut rx) = watch::channel(());

            // 启动独立异步协程：监控该源的数据活性
            let timeout_limit = self.timeout_threshold;
            let watchdog_handle = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if last_packet_time.elapsed() > timeout_limit {
                        let _ = tx.send(());
                        break;
                    }
                }
            });

            // 执行拉流主循环
            let feed_result = feed_generator(active_source).await;

            watchdog_handle.abort();

            match feed_result {
                Ok(bytes_read) if bytes_read > 0 => {
                    last_packet_time = Instant::now();
                }
                _ => {
                    // 发生断流或读取错误，立刻触发 Failover 切换备用源
                    error!("Source disconnected or stalled. Initiating emergency failover...");
                    self.switch_to_next_backup();
                    time::sleep(Duration::from_millis(200)).await; // 缓冲防抖
                }
            }
        }
    }
}
```


---

## 二、 模块二：SQLite FTS5 与 Levenshtein 智能台标 EPG 清洗引擎 (`core_engine/src/epg_matcher.rs`)

为了让形形色色的杂乱台名（如 `CCTV-1超高清`、`CCTV1 HD`、`中央一台`）归一化并正确匹配国家标准的 EPG 节目单与台标库，本模块利用 **SQLite 内置的 FTS5 全文检索** 结合自定义的高性能 **Levenshtein 编辑距离算法** 进行模糊智能对齐。

```rust
use rusqlite::{params, Connection, Result};
use std::cmp;

pub struct EpgMatcher {
    conn: Connection,
}

impl EpgMatcher {
    pub fn new_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        
        // 1. 创建标准频道元数据基准表
        conn.execute(
            "CREATE TABLE standard_channels (
                id INTEGER PRIMARY KEY,
                standard_name TEXT NOT NULL,
                logo_url TEXT NOT NULL
            )",
            [],
        )?;

        // 2. 创建基于 FTS5 的高性能全文检索虚拟表
        conn.execute(
            "CREATE VIRTUAL TABLE channels_fts USING fts5(standard_name, content='standard_channels', content_rowid='id')",
            [],
        )?;

        // 初始化一些国家标准台基准数据
        conn.execute("INSERT INTO standard_channels (id, standard_name, logo_url) VALUES (1, 'CCTV-1 综合', '/logos/cctv1.png')", [])?;
        conn.execute("INSERT INTO standard_channels (id, standard_name, logo_url) VALUES (2, 'CCTV-5 体育', '/logos/cctv5.png')", [])?;
        conn.execute("INSERT INTO standard_channels (id, standard_name, logo_url) VALUES (3, '湖南卫视', '/logos/hunan.png')", [])?;
        
        // 同步更新 FTS5 索引
        conn.execute("INSERT INTO channels_fts(channels_fts, rowid, standard_name) VALUES('rebuild', 1, 'CCTV-1 综合')", [])?;

        Ok(Self { conn })
    }

    /// 高性能 Levenshtein 字符串编辑距离计算（用于微小拼写差异模糊匹配）
    pub fn levenshtein_distance(s1: &str, s2: &str) -> usize {
        let v1: Vec<char> = s1.chars().collect();
        let v2: Vec<char> = s2.chars().collect();
        let len1 = v1.len();
        let len2 = v2.len();
        
        let mut matrix = vec![vec![0; len2 + 1]; len1 + 1];

        for (i, row) in matrix.iter_mut().enumerate().take(len1 + 1) {
            row[0] = i;
        }
        for j in 0..=len2 {
            matrix[0][j] = j;
        }

        for i in 1..=len1 {
            for j in 1..=len2 {
                let cost = if v1[i - 1] == v2[j - 1] { 0 } else { 1 };
                matrix[i][j] = cmp::min(
                    cmp::min(matrix[i - 1][j] + 1, matrix[i][j - 1] + 1),
                    matrix[i - 1][j - 1] + cost,
                );
            }
        }
        matrix[len1][len2]
    }

    /// 核心智能清洗与归一化绑定算法
    pub fn match_and_clean_channel(&self, raw_input_name: &str) -> (String, String) {
        // Step A: 基础文本清洗（利用正则表达式或基础字符串清洗规则，去除无用修饰符）
        let cleaned_name = raw_input_name
            .replace("高清", "")
            .replace("超高清", "")
            .replace("4K", "")
            .replace("测试版", "")
            .replace(['[', ']', '(', ')', '_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<&str>>()
            .join(" ");

        // Step B: 优先利用 SQLite FTS5 进行关键词全文检索
        let mut stmt = match self.conn.prepare("SELECT standard_name, logo_url FROM standard_channels WHERE standard_name MATCH ?") {
            Ok(s) => s,
            Err(_) => return (cleaned_name.clone(), "/logos/default.png".to_string()),
        };

        let query_str = format!("\"{}\"", cleaned_name);
        let mut rows = match stmt.query(params![query_str]) {
            Ok(r) => r,
            Err(_) => return (cleaned_name.clone(), "/logos/default.png".to_string()),
        };

        if let Ok(Some(row)) = rows.next() {
            let std_name: String = row.get(0).unwrap_or_default();
            let logo: String = row.get(1).unwrap_or_default();
            return (std_name, logo);
        }

        // Step C: 若 FTS5 未能完全精准命中，采用 Levenshtein 编辑距离矩阵在候选池中计算最小距离
        let mut best_match = ("未归类频道".to_string(), "/logos/default.png".to_string());
        let mut min_distance = usize::MAX;

        let mut all_stmt = self.conn.prepare("SELECT standard_name, logo_url FROM standard_channels").unwrap();
        let mut all_rows = all_stmt.query([]).unwrap();

        while let Ok(Some(row)) = all_rows.next() {
            let std_name: String = row.get(0).unwrap();
            let logo: String = row.get(1).unwrap();
            
            let dist = Self::levenshtein_distance(&cleaned_name, &std_name);
            if dist < min_distance {
                min_distance = dist;
                best_match = (std_name, logo);
            }
        }

        // 如果容忍度在合理范围内（例如编辑距离小于 5），则认为智能匹配成功
        if min_distance <= 5 {
            best_match
        } else {
            (raw_input_name.to_string(), "/logos/default.png".to_string())
        }
    }
}
```


---

## 三、 第四阶段生产级核心落地避障指南


1. **Failover 过程中的"防抖防抖"机制（Flapping Prevention）**：

* **隐患**：如果主源和备用源在网卡交界处由于某种物理干扰频繁交替抖动，会导致网关在极短时间内反复重连，造成客户端画面像幻灯片一样崩溃。
* **对策**：在 `FailoverOrchestrator` 中引入**冷却期倒计时（Cooldown Period，例如切源后强制锁定 10 秒钟内不准再次盲目回切）**，确保系统在选定新源后至少稳定运行一段时间。


2. **SQLite 并发写锁竞争优化**：

* **隐患**：EPG 智能清洗和多源状态更新如果高频并发写入 SQLite 内存/磁盘数据库，容易引发 `database is locked` 错误。
* **对策**：为 SQLite 开启 **WAL 模式（Write-Ahead Logging）**，允许多个读操作和一个写操作并发执行，彻底保障高并发后台管理时的稳定性。