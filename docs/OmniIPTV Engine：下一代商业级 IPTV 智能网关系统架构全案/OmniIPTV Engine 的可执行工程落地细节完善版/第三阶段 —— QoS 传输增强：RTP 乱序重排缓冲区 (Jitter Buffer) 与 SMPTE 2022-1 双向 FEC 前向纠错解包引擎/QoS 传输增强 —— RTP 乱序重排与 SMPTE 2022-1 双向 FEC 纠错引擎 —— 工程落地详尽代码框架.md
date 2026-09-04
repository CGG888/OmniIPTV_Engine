# QoS 传输增强 —— RTP 乱序重排与 SMPTE 2022-1 双向 FEC 纠错引擎 —— 工程落地详尽代码框架

# 第三阶段：QoS 传输增强 —— RTP 乱序重排与 SMPTE 2022-1 双向 FEC 纠错引擎 —— 工程落地详尽代码框架

在前两阶段攻克了性能（Zero-Copy）与切台速度（FCC）后，我们迎来了保障画质稳定的护城河：**第三阶段 ——** `**qos_engine**` **子包的 QoS 传输增强模块**。

当 IPTV 流量经过复杂的家用 Wi-Fi、多级交换机或跨网段传输时，经常会发生**数据包乱序（Reordering）与**突发丢包（Packet Loss）。本阶段的代码规划旨在用纯 Rust 实现高性能的 **RTP 抖动缓冲区（Jitter Buffer）** 以及 **SMPTE 2022-1 (ProMPEG CoP#3) 二维矩阵异或纠错算法**。


---

## 一、 模块一：RTP 抖动缓冲区与乱序重排 (`qos_engine/src/rtp_reorder.rs`)

由于 UDP 传输的不可靠性，后发先至的现象屡见不鲜。我们利用 Rust 标准库的 `BTreeMap`（底层基于红黑树，自带自动排序能力）实现一个高效的乱序重排队列。

```rust
use std::collections::BTreeMap;

pub struct RtpPacket {
    pub sequence_number: u16,
    pub timestamp: u32,
    pub payload: Vec<u8>,
}

pub struct RtpReorderBuffer {
    buffer: BTreeMap<u16, RtpPacket>,
    max_size: usize,      // 缓冲区最大容量（防止因严重丢包导致死锁）
    expected_seq: u16,    // 当前期望收到的下一个序列号
    initialized: bool,
}

impl RtpReorderBuffer {
    pub fn new(max_size: usize) -> Self {
        Self {
            buffer: BTreeMap::new(),
            max_size,
            expected_seq: 0,
            initialized: false,
        }
    }

    /// 压入新收到的 RTP 包，自动重排，并弹出已经连续的完美包序列
    pub fn push_and_pop(&mut self, packet: RtpPacket) -> Vec<RtpPacket> {
        let seq = packet.sequence_number;

        if !self.initialized {
            self.expected_seq = seq;
            self.initialized = true;
        }

        // 核心防回环：处理 u16 序列号溢出（65535 跃迁回 0）
        let diff = ((seq as i32) - (self.expected_seq as i32)) as i16;

        // 如果包实在太旧（迟到太久，说明错过了发送窗口），直接抛弃防内存污染
        if diff < -1000 {
            return vec![];
        }

        // 插入 BTreeMap，自动按 sequence_number 升序排列
        self.buffer.insert(seq, packet);
        let mut ready_packets = Vec::new();

        // 连续性提取：只要期望的序号存在，就安全卸载到输出队列
        while let Some(pkt) = self.buffer.remove(&self.expected_seq) {
            ready_packets.push(pkt);
            self.expected_seq = self.expected_seq.wrapping_add(1);
        }

        // 【安全防死锁机制】如果因为中间某个包彻底丢了导致缓冲区满，强制向前推进窗口
        if self.buffer.len() >= self.max_size {
            if let Some((&min_seq, _)) = self.buffer.iter().next() {
                self.expected_seq = min_seq;
                while let Some(pkt) = self.buffer.remove(&self.expected_seq) {
                    ready_packets.push(pkt);
                    self.expected_seq = self.expected_seq.wrapping_add(1);
                }
            }
        }

        ready_packets
    }
}
```


---

## 二、 模块二：SMPTE 2022-1 双向矩阵 FEC 解码器 (`qos_engine/src/fec.rs`)

SMPTE 2022-1 标准通过引入二维矩阵（行 $L \times$ 列 $D$）以及**异或运算（XOR）**，在接收端实现"无中生有"的丢包恢复能力。

```rust
pub struct FecMatrixDecoder {
    rows: usize, // 矩阵行数 L
    cols: usize, // 矩阵列数 D
}

impl FecMatrixDecoder {
    pub fn new(rows: usize, cols: usize) -> Self {
        Self { rows, cols }
    }

    /// 核心 XOR 异或纠错计算函数：
    /// 当某一个媒体包丢失时，利用收到的其余同组包与 FEC 校验包异或，完美还原丢失的数据！
    pub fn restore_missing_packet(
        &self, 
        received_packets: &[&[u8]], 
        fec_parity: &[u8]
    ) -> Vec<u8> {
        // 动态分配与校验包同等长度的恢复缓冲区
        let mut restored = vec![0u8; fec_parity.len()];
        
        // 1. 率先将 FEC 校验包内容复制进恢复区
        restored.copy_from_slice(fec_parity);

        // 2. 将同组内所有"侥幸存活"收到的正常包依次进行异或运算 (XOR)
        // 数学原理：若 A ^ B ^ C = D，则丢失的 B = A ^ C ^ D
        for pkt in received_packets {
            for (r, &p) in restored.iter_mut().zip(pkt.iter()) {
                *r ^= p;
            }
        }
        
        // 返回被凭空算回来的完美 TS/RTP 数据包
        restored
    }
}
```


---

## 三、 第三阶段的工程落地闭环与"避坑"指南


1. **延迟与抗丢包的平衡（Jitter Buffer 尺寸控制）**：

* **坑点**：如果把 `max_size` 设得太大（比如 200 个包），虽然抗丢包能力极强，但会导致直播画面产生 **200\~500ms 的视音频延迟**（看球赛时邻居家已经欢呼了，你家还没踢进）。
* **对策**：在局域网组播或专线环境中，Jitter Buffer 的大小建议严格控制在 **16 至 32 个包** 之间，既能消化微小网络抖动，又确保零感知延迟。


2. **运营商 FEC 矩阵参数碎片化**：

* **坑点**：不同省份（如中国电信 vs 中国联通）的 OLT 设备的 FEC 行列参数配置完全不同（有的 $L=5, D=10$，有的 $L=20, D=5$）。
* **对策**：不要在代码中写死参数，必须在第四阶段的数据库表 `physical_streams` 中预留 `fec_matrix_l` 与 `fec_matrix_d` 字段，允许在后台 Web 界面根据当地实际情况灵活调整。


---

至此，第三阶段（传输增强与抗丢包）的代码蓝图已经完整搭建完毕。接下来您可以选择进入第四阶段：**业务中枢与智能清洗（多源 Failover 熔断机制与 SQLite FTS5 / Levenshtein 台标 EPG 自动绑定引擎）**。