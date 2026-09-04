# OmniIPTV Engine 完整分步实施计划

**版本**: v1.0  
**更新**: 2026-08-12  
**基于文档**: docs/ 目录下所有原始文档

---

> ⚠️ **状态校准（2026-08-12）**：本文件中的 `✅ 阶段 N 产出/验收` 多指"该产出
> 清单已编写完成"，**不代表能力已接入实际运行链路**。逐阶段真实完成度请以
> `OmniIPTV_Engine_执行计划.md` 顶部的"执行状态总览"为准（该表已于 2026-08-12
> 按代码现实修正）。简言之：主链路（config→SQLite→API→IGMP→HTTP 转发、
> /metrics）可端到端运行；splice 零拷贝未实现（用户态转发）；QoS/FCC/Failover
> 看门狗/时移为库代码未接线；MSE 预览已删除。

---

## 📋 执行计划总览

| 阶段 | 名称 | 工期 | 优先级 | 验收标准 |
|------|------|------|--------|----------|
| **阶段 0** | 项目初始化 | 0.5 天 | P0 | 可编译的空项目 |
| **阶段 1** | 底层网络管道 | 1 周 | P0 | VLC 播放组播转 HTTP |
| **阶段 2** | FCC 极速切台 | 2 周 | P0 | 切台 < 200ms |
| **阶段 3** | QoS 传输增强 | 2 周 | P0 | 1% 丢包无花屏 |
| **阶段 4** | 核心业务编排 | 2 周 | P0 | 多源无缝切换 |
| **阶段 5** | 回看/时移+控制台 | 1 周 | P1 | 回看进度条拖动 |
| **阶段 7 (部分)** | MSE 直播预览 | 1 周 | P1 | Web 后台预览（已取消/删除） |

---

## 🏗️ 阶段 0：项目初始化与目录结构

**工期**: 0.5 天 | **优先级**: P0

### 0.1 创建 Rust Workspace 项目结构

根据文档 `omni-iptv-engine/` 目录结构：

```
omni-iptv-engine/
├── Cargo.toml                      # Workspace 配置
├── core_network/                   # 子包: 底层网络与零拷贝
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── igmp.rs                 # IGMP v2/v3 状态机
│       ├── splice.rs               # Linux 内核态 Zero-Copy
│       └── probe.rs                # 组播/单播探针
├── qos_engine/                     # 子包: 传输层与画质增强
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── fec.rs                  # SMPTE 2022-1 FEC
│       ├── rtp_reorder.rs          # Jitter Buffer
│       └── fcc_burst.rs            # GOP 环形快刷
├── core_logic/                     # 子包: 核心业务
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── timeshift.rs            # 回看/时移
│       ├── channel_manager.rs      # 多源 Failover
│       └── epg_matcher.rs          # EPG 清洗
├── web_api/                        # 子包: API
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── main.rs                 # 入口点
│       ├── routes.rs               # Axum 路由
│       ├── m3u_exporter.rs         # M3U/XMLTV
│       └── ws_console.rs           # WebSocket
├── frontend/                       # 前端 (Vue3)
│   ├── package.json
│   └── src/
└── config.toml.example             # 配置文件模板
```

### 0.2 配置 Cargo.toml 依赖

```toml
# Workspace Cargo.toml
[workspace]
members = ["core_network", "qos_engine", "core_logic", "web_api"]

[workspace.package]
version = "0.1.0"
edition = "2021"
authors = ["OmniIPTV Team"]

[workspace.dependencies]
tokio = { version = "1.38", features = ["full"] }
nix = { version = "0.29", features = ["fs", "fcntl", "unistd", "net"] }
socket2 = { version = "0.5", features = ["all"] }
axum = "0.7"
sqlx = { version = "0.8", features = ["sqlite", "runtime-tokio"] }
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "json"] }
tracing-appender = "0.2"
notify = "6.1"
toml = "0.8"
serde = { version = "1.0", features = ["derive"] }
thiserror = "1.0"
anyhow = "1.0"
```

### 0.3 创建 config.toml 配置模板

严格遵循原始文档参数：

```toml
# 完整配置见 1/config.toml.example
[system]
bind_addr = "0.0.0.0:8080"
data_dir = "/var/lib/omniiptv"
log_level = "info"

[network]
iptv_interface = "eth1"
igmp_version = 3
igmp_leave_delay_s = 10
zero_copy_enabled = true
recv_buffer_size = 16777216

[qos]
fcc_mode = "LOCAL_BURST"
fcc_gop_buffer_mb = 4
fec_enabled = true
fec_jitter_buffer_pkts = 32     # 可配置 16-64，默认 32

[timeshift.local_rolling]
enabled = true
storage_path = "/mnt/nvme_ssd/timeshift"
chunk_size_mb = 128
retention_hours = 72
write_buffer_size_kb = 4096
```

### 0.4 初始化 Git 仓库

```bash
cd omni-iptv-engine
git init
git add .
git commit -m "Initial commit: OmniIPTV Engine project structure"
```

### ✅ 阶段 0 产出

- [ ] Rust Workspace 项目结构
- [ ] Cargo.toml 依赖配置
- [ ] config.toml 配置模板
- [ ] Git 仓库初始化

---

## 🔧 阶段 1：底层 Zero-Copy 管道转发 (Sprint 1)

**工期**: 1 周 | **优先级**: P0 | **验收**: VLC 播放组播转 HTTP，CPU 极低

### 1.1 core_network/igmp.rs - IGMP Join/Leave

**依据**: 文档一.2, 文档1-2

```rust
// 核心功能
pub fn create_multicast_socket(config: &MulticastConfig) -> std::io::Result<UdpSocket>

// 关键参数 (来自文档)
MulticastConfig {
    multicast_ip: Ipv4Addr,   // 组播地址
    port: u16,                // 端口
    interface_ip: Ipv4Addr,   // 绑定网卡 IP
    recv_buffer_size: 16MB,   // 接收缓冲区
    multicast_ttl: 64,        // TTL
}

// IGMP 版本自动降级
socket.join_multicast_v4(&multicast_ip, &interface_ip)?;  // 优先 v3
// 失败则降级 v2

// IGMP Leave 延迟 (igmp_leave_delay_s = 10)
```

### 1.2 core_network/splice.rs - splice() 零拷贝

**依据**: 文档一.2, 文档1-2

```rust
pub async fn zero_copy_forward(
    udp_socket: UdpSocket,
    tcp_stream: TcpStream,
) -> io::Result<()>

// 关键实现
// 1. Pipe 扩容至 1MB (文档明确要求)
fcntl(pipe_fd, FcntlArg::F_SETPIPE_SZ(1024 * 1024));

// 2. AsyncFd 封装 (防止阻塞 Tokio 线程)
let async_udp_fd = AsyncFd::new(udp_socket.as_raw_fd())?;
let async_tcp_fd = AsyncFd::new(tcp_stream.as_raw_fd())?;

// 3. splice 标志位
SpliceFFlags::SPLICE_F_NONBLOCK | SpliceFFlags::SPLICE_F_MOVE
```

### 1.3 深坑修复: FD 泄漏防护

**依据**: 文档1-3 "两个必须填补的隐蔽深坑"

```rust
// 使用 OwnedFd (Rust 1.69+) 实现 RAII
struct SafePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}
// OwnedFd 在 Drop 时自动调用 close()

// 不再使用裸 RawFd + 手工 close()
```

### 1.4 深坑修复: RTP 字节错位

**依据**: 文档1-3

```rust
// 国内 99% 为纯 TS 流，is_rtp = false
// 如果 is_rtp = true，退化为用户态解析（性能略低但 100% 正确）

if is_rtp {
    // RTP 模式：退化为用户态读取，切 12 字节，再写 TCP
    rtp_forward_with_userland_strip(udp_socket, tcp_stream).await
} else {
    // TS 模式：纯内核 splice 零拷贝
    zero_copy_forward(udp_socket, tcp_stream).await
}
```

### 1.5 core_network/probe.rs - 组播探针

**依据**: 文档一.2

```rust
// Raw Socket UDP 扫描可用组播源
pub async fn probe_multicast(
    start_ip: Ipv4Addr,
    end_ip: Ipv4Addr,
    ports: &[u16],
) -> Vec<DiscoveredSource>
```

### 1.6 CLI 入口 + 配置加载

**依据**: 文档五.1

```rust
use clap::Parser;

#[derive(Parser, Debug)]
struct Args {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,
    
    #[arg(long)]
    daemon: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config = Phase1Config::from_file(args.config)?;
    // ...
}
```

### 1.7 日志系统

**依据**: 文档盲区.4

```rust
// 使用 tracing-appender 按天轮转
use tracing_appender::rolling::{RollingFileAppender, Rotation};

let file_appender = RollingFileAppender::new(
    Rotation::DAILY,
    "/var/log/omniiptv",
    "omni_iptv.log",
);
let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
std::mem::forget(guard);

// 生产环境日志级别 info，调试用 debug
```

### 1.8 健康检查端点

```rust
// GET /health
async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "healthy",
        "uptime": start_time.elapsed().as_secs()
    }))
}
```

### ✅ 阶段 1 产出

- [ ] core_network/igmp.rs - IGMP Join/Leave
- [ ] core_network/splice.rs - splice() 零拷贝
- [ ] core_network/probe.rs - 组播探针
- [ ] FD 泄漏防护 (RAII SafePipe)
- [ ] RTP 字节对齐处理
- [ ] CLI 入口
- [ ] 日志系统
- [ ] 健康检查端点

### ✅ 阶段 1 验收测试

```bash
# 1. 编译
cargo build --release -p core_network

# 2. 运行
./target/release/omni_iptv --config config.toml

# 3. VLC 测试
# 打开 VLC，输入 http://127.0.0.1:8080/live/1.ts

# 4. 验证 CPU 占用极低 (< 5% @ 100Mbps)
```

---

## ⚡ 阶段 2：FCC 极速切台引擎 (Sprint 2)

**工期**: 2 周 | **优先级**: P0 | **验收**: 切台 < 200ms，TiviMate 秒开出图

### 2.1 qos_engine/fcc_burst.rs - GOP 环形缓冲

**依据**: 文档二, 文档2-2

```rust
// 配置参数 (来自文档)
fcc_gop_buffer_mb = 4  // 每频道 4MB GOP 缓存

// 核心结构
pub struct FccRingBuffer {
    buffer: Vec<u8>,           // 环形缓冲区
    capacity: usize,           // 4MB
    write_pos: usize,          // 写位置
    latest_pat: Vec<u8>,       // 最新 PAT
    latest_pmt: Vec<u8>,       // 最新 PMT
}

// PAT/PMT 必须先于 IDR 帧发送
pub fn get_burst_payload(&self) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&self.latest_pat);  // 先 PAT
    payload.extend_from_slice(&self.latest_pmt);  // 再 PMT
    payload.extend_from_slice(&self.latest_idr);  // 最后 IDR 数据
    payload
}
```

### 2.2 TS PAT/PMT 动态解析

**依据**: 文档2-3 "三个深度的盲区与优化空间"

```rust
// 动态解析 PAT，提取真实 PMT PID（不硬编码 0x0100）
fn parse_pat(ts_packet: &[u8]) -> Option<u16> {
    // PAT Payload 中包含 program_number -> PMT_PID 映射
    // 需要解析循环体，动态提取
}

// PMT PID 不固定（如 0x0100, 0x0101, 0x0200 等）
```

### 2.3 PAT/PMT 强制注入

**依据**: 文档二.2

```rust
// 必须先发送"说明书"，播放器才能解析音视频
// 如果漏掉 PAT/PMT，播放器无法解码

// get_burst_payload() 组装顺序：
// 1. 强制先注入 PAT (PID=0)
// 2. 注入 PMT (从 PAT 中动态提取的 PID)
// 3. 注入 IDR 帧数据
```

### 2.4 多客户端 Arc<Mutex> 共享

**依据**: 文档2-3

```rust
// 多台电视同时看同一频道时，多个 Tokio 任务会并发调用
use std::sync::{Arc, Mutex};

pub struct FccManager {
    buffers: RwLock<HashMap<u32, Arc<Mutex<FccRingBuffer>>>>,
}

impl FccManager {
    pub fn get_buffer(&self, channel_id: u32) -> Arc<Mutex<FccRingBuffer>> {
        // 线程安全共享
    }
}
```

### 2.5 深坑修复: PCR 时间戳修正

**依据**: 文档2-3

```rust
// 切台瞬间 Burst 给播放器的历史数据，其 PCR 是几秒前的时间戳
// 部分播放器收到突变时钟基准后会认为时间倒流，导致画面卡死

// 解决方案：在 TS 包头的 adaptation_field 中设置 Discontinuity Indicator
fn set_discontinuity_indicator(ts_packet: &mut [u8]) {
    // adaptation_field_length >= 2 时，第 5 个字节的 bit0 = 1
}
```

### 2.6 深坑修复: 音频 PES 头部补齐

**依据**: 文档2-3

```rust
// 如果切台处刚好腰斩了某个超长音频 PES 包（如 AC3）
// 播放器首发声音会发出爆音或前几秒没声音

// 解决方案：在 IDR 帧起始位置主动向前回退 10 个 TS 包
pub fn get_burst_payload_with_audio(&self) -> Vec<u8> {
    let mut payload = self.latest_pat.clone();
    payload.extend_from_slice(&self.latest_pmt);
    
    // 向前回退 10 个包，确保音频 PES 头部完整
    let start_idx = self.latest_idr_start.saturating_sub(10 * 188);
    payload.extend_from_slice(&self.buffer[start_idx..self.latest_idr_end]);
    
    payload
}
```

### 2.7 深坑修复: TCP 发送缓冲区处理

**依据**: 文档2-3

```rust
// Burst 3MB 历史数据时，如果 Wi-Fi 质量差，TCP Socket 缓冲区会满
// 导致 EAGAIN/WouldBlock，卡死 Tokio 线程

// 解决方案：使用 write_all() 让 epoll 自己处理 TCP 拥塞控制
// 不要强行同步死等

loop {
    match tcp_stream.write_all(&data[written..]).await {
        Ok(_) => break,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            tokio::task::yield_now().await;
            continue;
        }
        Err(e) => return Err(e),
    }
}
```

### ✅ 阶段 2 产出

- [ ] qos_engine/fcc_burst.rs - GOP 环形缓冲
- [ ] PAT/PMT 动态解析
- [ ] PAT/PMT 强制注入
- [ ] 多客户端线程安全共享
- [ ] PCR 时间戳修正
- [ ] 音频 PES 头部补齐
- [ ] TCP 发送缓冲区处理

### ✅ 阶段 2 验收测试

```bash
# TiviMate 切台测试
# 1. 观看频道 A
# 2. 快速切到频道 B
# 3. 验证出图时间 < 200ms，无黑屏/花屏
```

---

## 📡 阶段 3：QoS 传输增强 (Sprint 2 并行)

**工期**: 2 周 | **优先级**: P0 | **验收**: 1% 丢包无花屏

### 3.1 qos_engine/rtp_reorder.rs - Jitter Buffer

**依据**: 文档三, 文档3-2

```rust
// 配置参数 (来自文档)
fec_jitter_buffer_pkts = 32  // 可配置 16-64，默认 32

// 核心实现
pub struct RtpReorderBuffer {
    buffer: BTreeMap<u16, RtpPacket>,  // 红黑树自动排序
    expected_seq: u16,
    max_size: usize,                    // 16-32 包
}

// u16 溢出回环处理 (RFC 1982)
fn seq_diff(seq: u16, expected: u16) -> i16 {
    let diff = ((seq as i32) - (expected as i32)) as i16;
    diff
}
```

### 3.2 深坑修复: RFC 1982 序列号回环

**依据**: 文档3-2

```rust
// 简单 i16 减法在跨越 65535→0 边界时会出错
// 必须使用 RFC 1982 半环空间比较算法

fn is_newer_than(seq: u16, expected: u16) -> bool {
    let diff = seq.wrapping_sub(expected) as i16;
    diff > 0 && diff < 32768
}

fn is_older_than(seq: u16, expected: u16) -> bool {
    let diff = expected.wrapping_sub(seq) as i16;
    diff > 0 && diff < 32768
}
```

### 3.3 深坑修复: 双端口时间同步

**依据**: 文档3-2

```rust
// 主媒体流 (8000) 与 FEC 校验包 (8002/8004) 走独立端口
// 时钟偏斜 (skew) 可达 ±20ms

// 解决方案：Matrix Window Synchronizer
pub struct MatrixWindowSynchronizer {
    media_window: BTreeMap<u64, Timestamp>,  // 媒体流时间戳
    fec_window: BTreeMap<u64, Timestamp>,    // FEC 流时间戳
    max_drift_ms: i64 = 30,                  // 允许 30ms 偏斜
}

// FEC 等待超时 30ms 后强制解码
```

### 3.4 qos_engine/fec.rs - SMPTE 2022-1 FEC

**依据**: 文档三, 文档3-2

```rust
// 二维 XOR 矩阵纠错
// 数学原理: A ⊕ B ⊕ C = D → 丢失的 B = A ⊕ C ⊕ D

pub struct FecMatrixDecoder {
    matrix_l: usize,   // 行数 (FEC 矩阵列数)
    matrix_d: usize,   // 列数 (FEC 矩阵行数)
}

// FEC 端口配置
fec_media_port = 8000   // 主媒体流
fec_port_l = 8002       // 列 FEC
fec_port_d = 8004       // 行 FEC
```

### 3.5 深坑修复: 4K 高码率内存

**依据**: 文档3-2

```rust
// 20-40Mbps 码率下每帧都 Vec::new() 会压垮分配器

// 解决方案：使用 bytes::Bytes 零拷贝引用计数
use bytes::{Bytes, BytesMut};

pub struct RtpPacket {
    data: Bytes,   // 零拷贝引用计数
    seq: u16,
    timestamp: u64,
}

// 不要使用 Vec<u8>，每次分配都会触发堆操作
```

### 3.6 深坑修复: 丢包死等

**依据**: 文档3-2

```rust
// 当某包永久丢失时，Jitter Buffer 在 expected_seq 处永远卡死

// 解决方案：Watchdog 看门狗，超 40ms 强制推进窗口
pub struct JitterBuffer {
    last_output_time: Instant,
    watchdog_timeout: Duration = Duration::from_millis(40),
}

impl JitterBuffer {
    fn check_watchdog(&mut self) {
        if self.last_output_time.elapsed() > self.watchdog_timeout {
            // 强制弹出最旧的包并推进 expected_seq
            self.force_advance();
        }
    }
}
```

### ✅ 阶段 3 产出

- [ ] qos_engine/rtp_reorder.rs - Jitter Buffer (16-32 包)
- [ ] RFC 1982 序列号回环处理
- [ ] 双端口时间同步
- [ ] qos_engine/fec.rs - SMPTE 2022-1 FEC
- [ ] bytes::Bytes 零拷贝
- [ ] Watchdog 丢包死等保护

### ✅ 阶段 3 验收测试

```bash
# 弱网模拟测试
# 1. 使用 tc 命令模拟 1% 丢包
tc qdisc add dev eth0 root netem loss 1%

# 2. VLC 播放
# 3. 验证无马赛克、无花屏
```

---

## 🔀 阶段 4：核心业务编排层 (Sprint 3)

**工期**: 2 周 | **优先级**: P0 | **验收**: 多源无缝切换，EPG 智能清洗

### 4.1 core_logic/channel_manager.rs - Failover

**依据**: 文档四, 文档4-2

```rust
// 主备源链
pub struct ChannelSource {
    url: String,           // 组播地址或单播 URL
    priority: u8,          // 1=主力, 2+=备用
    health: SourceHealth,
}

pub struct FailoverOrchestrator {
    sources: Vec<ChannelSource>,  // Primary → Backup1 → Backup2
    current_index: usize,
}

// 看门狗监控协程 (500ms 轮询间隔)
async fn watchdog_loop(&self) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if self.is_current_source_failed() {
            self.switch_to_next_backup().await;
        }
    }
}

// 切换后 200ms 防抖延时
tokio::time::sleep(Duration::from_millis(200)).await;
```

### 4.2 深坑修复: PTS/PCR 时间戳断层

**依据**: 文档4-2

```rust
// 主备源切换时时间戳跳变，导致播放器认为时间倒流而卡死黑屏

// 解决方案 1：设置 TS 包头 Discontinuity Indicator
fn set_discontinuity_indicator(ts_packet: &mut [u8]) {
    // adaptation_field 中设置相关位
}

// 解决方案 2（进阶）：PTS/DTS 线性平滑修正
fn adjust_timestamp(ts_packet: &mut [u8], offset: i64) {
    // 对 PTS/DTS 加上偏移量，实现平滑过渡
}
```

### 4.3 深坑修复: 雪崩死循环

**依据**: 文档4-2

```rust
// 主备 1/2/3 全部瘫痪时，Failover 编排器会无限轮询重试

// 解决方案：熔断机制
pub struct CircuitBreaker {
    failure_count: AtomicUsize,
    last_failure_time: Instant,
    cooldown: Duration = Duration::from_secs(300),  // 5 分钟冷却
    max_failures: usize = 3,
}

impl CircuitBreaker {
    fn is_open(&self) -> bool {
        // 1 分钟内连续失败 3 次则进入冷却
        self.failure_count.load(Ordering::SeqCst) >= self.max_failures
            && self.last_failure_time.elapsed() < Duration::from_secs(60)
    }
    
    fn record_failure(&mut self) {
        self.failure_count.fetch_add(1, Ordering::SeqCst);
        self.last_failure_time = Instant::now();
    }
}

// 终极兜底：推送"信号中断"循环 TS 画面
```

### 4.4 core_logic/epg_matcher.rs - EPG 清洗

**依据**: 文档四, 文档4-2

```rust
// 三层清洗策略
pub struct EpgMatcher {
    // Step A: 基础文本清洗
    fn normalize(&self, name: &str) -> String {
        name.replace("高清", "")
            .replace("超高清", "")
            .replace("4K", "")
            .replace("测试版", "")
            // 去除各种括号和特殊字符
    }
    
    // Step B: SQLite FTS5 精确匹配
    // 注意：必须使用 tokenize='trigram' 才能正确处理中文
}

CREATE VIRTUAL TABLE epg_fts USING fts5(
    name,
    channel_id,
    tokenize='trigram'  // 中文分词必须
);

// Step C: Levenshtein 编辑距离兜底 (最大容忍距离 ≤ 5)
fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    // DP 矩阵 O(mn)
}
```

### 4.5 深坑修复: FTS5 中文分词

**依据**: 文档4-2

```rust
// 默认 FTS5 基于英文空格分词，中文完全失效

// 必须指定 trigram 分词器
CREATE VIRTUAL TABLE epg_fts USING fts5(
    name,
    channel_id,
    tokenize='trigram'
);

// SQL 查询示例
SELECT * FROM epg_fts WHERE epg_fts MATCH '中央';
```

### 4.6 SQLite WAL 模式

**依据**: 文档4-2

```rust
// 多读单写并发，提升性能

sqlx::query("PRAGMA journal_mode=WAL")
    .execute(&pool)
    .await?;
```

### 4.7 配置热重载

**依据**: 文档盲区.3

```rust
// 使用 notify 库监听配置文件变化
let mut watcher = RecommendedWatcher::new(
    move |res| tx.blocking_send(res).ok(),
    Config::default(),
)?;
watcher.watch(&config_path, notify::Recursive::NonRecursive)?;
```

### ✅ 阶段 4 产出

- [ ] core_logic/channel_manager.rs - Failover 编排器
- [ ] PTS/PCR 时间戳断层修复
- [ ] 雪崩死循环保护 (熔断机制)
- [ ] core_logic/epg_matcher.rs - EPG 清洗
- [ ] FTS5 中文 trigram 分词
- [ ] SQLite WAL 模式
- [ ] 配置热重载

### ✅ 阶段 4 验收测试

```bash
# 1. 主源故障测试
#    拔掉主源网线，验证自动切到备源，播放不中断

# 2. EPG 清洗测试
#    导入混乱的频道名，验证自动清洗为标准名称
```

---

## ⏪ 阶段 5：回看/时移 + Web 控制台 (Sprint 4)

**工期**: 1 周 | **优先级**: P1 | **验收**: 回看进度条拖动，单二进制分发

### 5.1 core_logic/timeshift.rs - 三模时移路由

**依据**: 文档五

```rust
pub enum TimeshiftMode {
    // 模式 1: HTTP 模板重写
    HttpTemplate {
        template: String,  // "http://xxx?btime={btime}&etime={etime}"
    },
    // 模式 2: RTSP 桥接
    RtspBridge {
        rtsp_url: String,
    },
    // 模式 3: 本地 SSD 滚动录制
    LocalRolling {
        storage_path: String,
        chunk_size_mb: u32,
        retention_hours: u32,
    },
}

pub struct TimeshiftRouter;

impl TimeshiftRouter {
    pub fn route(&self, channel_id: u32, playseek: &str) -> Response {
        // 根据频道配置选择模式
    }
}
```

### 5.2 深坑修复: SSD 写保护

**依据**: 文档盲区.1, 文档五

```rust
// 20 频道 × 24h 写入，普通 SSD 数月耗尽 TBW

// 解决方案：内存 tmpfs 缓冲 4MB 后再顺序大块落盘
let write_buffer = Arc::new(Mutex::new(BufWriter::new(
    File::create(temp_path)?
)));

// 积累到 4MB (write_buffer_size_kb = 4096) 再 flush
buffer.write_all(&data)?;
if buffer.total_bytes() >= 4 * 1024 * 1024 {
    buffer.flush()?;
}

// SSD 切片策略：每 5 分钟一个 .ts 文件
// 超过 retention_hours 后 FIFO 淘汰
```

### 5.3 web_api/routes.rs - API 路由

**依据**: 文档一.3

```rust
// 终端播放器专用接口
GET /playlist.m3u           # 播放列表
GET /epg.xml                # 节目单
GET /live/:channel_id.ts    # 直播拉流
GET /timeshift/:channel_id.ts?playseek=...  # 回看

// 管理控制台接口
POST /api/scan/start        # 启动组播扫描
WS /api/scan/progress       # 扫描进度 WebSocket
PUT /api/channels/mapping   # 保存频道映射
```

### 5.4 frontend/ - Vue3 控制台

**依据**: 文档五

```rust
// 技术栈: Vue 3 + Vite + TailwindCSS + Radix UI

// 主要视图
Dashboard.view.vue    // 实时带宽、连接数、FEC 统计
Channels.view.vue     // EPG 清洗结果、频道映射
Sources.view.vue      // 物理源健康度、手动切源
```

### 5.5 rust-embed 打包

**依据**: 文档五, 文档5-2

```rust
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "frontend/dist/"]
struct Asset;

async fn static_handler(uri: Uri) -> impl IntoResponse {
    match Asset::get(uri.path().trim_start_matches('/')) {
        Some(content) => Response::builder()
            .header("Content-Type", mime_type(uri.path()))
            .body(content.data.into()),
        None => Response::builder()
            .status(404)
            .body("Not found".into()),
    }
}

// SPA 路由回退
fallback(get(static_handler))
```

### 5.6 深坑修复: musl 静态链接

**依据**: 文档5-2

```dockerfile
FROM rust:1.75 as builder
WORKDIR /app
RUN apt-get update && apt-get install -y pkg-config libssl-dev

# 使用 musl 静态链接
RUN cargo build --release --target x86_64-unknown-linux-musl

FROM alpine:3.19
RUN apk add --no-cache ca-certificates tzdata
COPY --from=builder /app/target/x86_64-unknown-linux-musl/release/omni_iptv /usr/local/bin/
EXPOSE 8080
CMD ["omni_iptv"]
```

### 5.7 深坑修复: 缓存雪崩

**依据**: 文档5-2

```rust
// Vite Asset Hashing 自动变更文件名
// 修复后前端 JS/CSS 文件名包含 hash，浏览器会重新请求

// debug 模式代理到本地 Vite 开发服务器
// release 模式才启用 rust-embed
```

### 5.8 深坑修复: 高频轮询性能损耗

**依据**: 文档5-2

```rust
// 升级为 Axum WebSocket 双向长连接
// 后端每秒主动推送一次结构化 JSON

use axum::extract::ws::{WebSocket, Message};

async fn ws_handler(ws: WebSocket) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let metrics = collect_metrics();
                ws.send(Message::Text(serde_json::to_string(&metrics)?)).await?;
            }
            _ = ws.recv() => {}
        }
    }
}
```

### 5.9 Systemd 服务配置

**依据**: 文档5-2

```ini
[Unit]
Description=OmniIPTV Engine
After=network.target

[Service]
Type=simple
User=root
WorkingDirectory=/opt/omni_iptv
ExecStart=/opt/omni_iptv/omni_iptv /opt/omni_iptv/config.toml
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
```

### 5.10 交叉编译脚本

**依据**: 文档五

```makefile
# OpenWrt MIPS/ARM 交叉编译
backend-linux-x86:     x86_64-unknown-linux-gnu
backend-linux-arm64:   aarch64-unknown-linux-gnu
backend-openwrt-mips:  mipsel-unknown-linux-musl
```

### ✅ 阶段 5 产出

- [ ] core_logic/timeshift.rs - 三模时移路由
- [ ] SSD 写保护 (4MB 内存缓冲)
- [ ] web_api/routes.rs - API 路由
- [ ] frontend/ - Vue3 控制台
- [ ] rust-embed 打包
- [ ] musl 静态链接
- [ ] WebSocket 实时推送
- [ ] Systemd 服务配置
- [ ] 交叉编译脚本

### ✅ 阶段 5 验收测试

```bash
# 1. 回看测试
#    观看频道 -> 暂停 5 分钟 -> 拖动进度条回看
#    验证流畅播放

# 2. 单二进制分发测试
#    在 OpenWrt 路由器上运行
#    验证零依赖运行
```

---

## 📺 阶段 7 (部分): MSE 直播预览

**工期**: 1 周 | **优先级**: P1 | **验收**: Web 后台预览频道画面

### 7.1 后端 HLS 转封装

**依据**: 文档六.1

```rust
// 当管理员点击预览时，后端将实时 TS 流转换为 HLS

pub async fn start_hls_preview(
    channel_id: u32,
    output_path: &Path,
) -> Result<String> {
    // 使用 ffmpeg 或纯 Rust 内存转封装
    // 生成 .m3u8 和 .ts 切片
    
    let m3u8_url = format!("/preview/{}/index.m3u8", channel_id);
    Ok(m3u8_url)
}
```

### 7.2 前端 MSE 播放

```javascript
// 使用 Media Source Extensions 播放
const video = document.getElementById('preview');
const mediaSource = new MediaSource();

video.src = URL.createObjectURL(mediaSource);

mediaSource.addEventListener('sourceopen', async () => {
    const sourceBuffer = mediaSource.addSourceBuffer('video/mp2t');
    
    // 通过 WebSocket 接收 TS 切片
    ws.onmessage = (event) => {
        sourceBuffer.appendBuffer(event.data);
    };
});
```

### ✅ 阶段 7 (部分) 产出

- [ ] 后端 HLS 转封装模块
- [ ] WebSocket 实时流推送
- [ ] 前端 MSE 播放器

---

## 🔒 阶段 6：生产环境加固 (贯穿各阶段)

**工期**: 持续 | **优先级**: P0

### 6.1 法律合规与免责声明

**依据**: 文档盲区.1

```rust
// 启动时打印免责声明
info!("===========================================");
info!("OmniIPTV Engine - 免责声明");
info!("本软件仅限以下用途:");
info!("1. 自建合规信源的家庭内部共享");
info!("2. 运营商合法授权测试网关");
info!("未经授权分发商业内容可能违法。");
info!("===========================================");
```

### 6.2 RPS/RFS 网卡配置

**依据**: 文档盲区.2

```bash
# /etc/sysctl.d/99-omni-iptv.conf
echo "fffffff" > /sys/class/net/eth0/queues/rx-0/rps_cpus
net.core.rmem_max = 16777216
```

### 6.3 FD / 内存限制

```rust
// 资源保护
pub struct ResourceLimits {
    max_clients: 100,
    max_fd: 65535,
    max_memory_bytes: 512 * 1024 * 1024,
}
```

---

## 📊 TODO 清单汇总

| 阶段 | 任务数 | 优先级 |
|------|--------|--------|
| 阶段 0 | 4 | P0 |
| 阶段 1 | 8 | P0 |
| 阶段 2 | 7 | P0 |
| 阶段 3 | 6 | P0 |
| 阶段 4 | 7 | P0 |
| 阶段 5 | 10 | P1 |
| 阶段 6 | 3 | P0 |
| 阶段 7 (部分) | 3 | P1 |
| **总计** | **48** | |

---

## ✅ 确认事项 (2026-08-11，2026-08-12 校准)

| 问题 | 确认结果 |
|------|----------|
| Jitter Buffer 大小 | ✅ **可配置** (16-64，默认 32) |
| Phase 7 高阶功能 | 🔴 **已取消**——MSE 预览仅占位实现，文件已删除（2026-08-12） |
| 数据库选择 | ⚠️ **实际仅 SQLite**——sqlx 声明含 PG/MySQL features，但 `[database] backend` 校验拒绝非 sqlite；代码注释明确"only sqlite is supported" |
| 前端技术栈 | ⚠️ **Vue 3 + Vite + TailwindCSS**——package.json 无 Radix UI 依赖（README/计划宣称含 Radix，与事实不符，已修正 README） |

---

## 🚀 执行状态

| 阶段 | 状态 | 进度 |
|------|------|------|
| 阶段 0 | 🚧 进行中 | 项目初始化 |
| 阶段 1 | ⏳ 待开始 | - |
| 阶段 2 | ⏳ 待开始 | - |
| 阶段 3 | ⏳ 待开始 | - |
| 阶段 4 | ⏳ 待开始 | - |
| 阶段 5 | ⏳ 待开始 | - |
| 阶段 6 | ⏳ 待开始 | - |
| 阶段 7 | ⏳ 待开始 | - |

---

*执行计划版本: v1.1*
*更新时间: 2026-08-11*
*基于文档: docs/ 目录下所有原始文档*
