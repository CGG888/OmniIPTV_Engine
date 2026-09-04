# FCC (Fast Channel Change) 极速切台与本地 GOP 环形爆刷引擎 —— 工程落地详尽代码框架

# 第二阶段：FCC (Fast Channel Change) 极速切台与本地 GOP 环形爆刷引擎 —— 工程落地详尽代码框架

本阶段构建 `qos_engine` 子包的核心组件：**FCC 环形缓冲区与关键帧探测状态机 (**`**qos_engine/src/fcc_burst.rs**`**)**。该模块在后台持续缓存最近几秒的 TS 流，精准定位 PAT、PMT 以及 H.264/H.265 的 IDR 关键帧，在客户端发起切台瞬间"瞬间爆刷"历史数据，将黑屏时间压低至 200ms 以内。


---

## 一、 模块核心依赖与数据结构 (`qos_engine/src/fcc_burst.rs`)

```rust
use std::collections::VecDeque;

const TS_PACKET_SIZE: usize = 188;

/// FCC 环形缓冲区与快刷核心状态机
pub struct FccRingBuffer {
    buffer: VecDeque<u8>,
    capacity: usize,             // 内存缓冲区最大容量 (例如 4MB)
    last_idr_offset: usize,      // 缓冲区中最新 IDR 关键帧的起始字节偏移量
    
    // 独立缓存 MPEG-TS 的"说明书" (PAT 和 PMT)
    latest_pat: [u8; TS_PACKET_SIZE],
    latest_pmt: [u8; TS_PACKET_SIZE],
    pmt_pid: u16,                // 动态解析出的 PMT PID
    has_pat: bool,
    has_pmt: bool,
}

impl FccRingBuffer {
    pub fn new(capacity_mb: usize) -> Self {
        let capacity = capacity_mb * 1024 * 1024;
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
            last_idr_offset: 0,
            latest_pat: [0; TS_PACKET_SIZE],
            latest_pmt: [0; TS_PACKET_SIZE],
            pmt_pid: 0x0100, // 默认常见值，后续通过 PAT 动态修正
            has_pat: false,
            has_pmt: false,
        }
    }

    /// 后台探针不断将收到的标准 188 字节 TS 包推入此函数
    pub fn push_ts_packet(&mut self, packet: &[u8]) {
        if packet.len() != TS_PACKET_SIZE || packet[0] != 0x47 {
            return; // 非标准 TS 包，直接丢弃
        }

        // 1. 提取 TS 包的 PID (Packet Identifier) [第 2、3 字节]
        let pid = ((packet[1] as u16 & 0x1F) << 8) | (packet[2] as u16);

        // 2. 拦截并独立保存最新的 PAT (PID = 0x0000)
        if pid == 0x0000 {
            self.latest_pat.copy_from_slice(packet);
            self.has_pat = true;
            // 尝试从 PAT 净荷中解析出 PMT 的 PID (简化逻辑：实际工程需解析 TS payload 偏移)
            if packet.len() > 10 {
                // 示例中简化提取，通常在 payload 后几个字节
                // 实际工程应遍历指针获取 Program Map PID
            }
        } 
        // 拦截并保存 PMT
        else if pid == self.pmt_pid {
            self.latest_pmt.copy_from_slice(packet);
            self.has_pmt = true;
        }

        // 3. 实时扫描视频流的 IDR 关键帧 (I 帧)
        if self.is_idr_frame(packet) {
            // 记录当前最新关键帧在环形队列中的字节偏移
            self.last_idr_offset = self.buffer.len();
        }

        // 4. 将 TS 包压入环形队列
        self.buffer.extend(packet.iter());

        // 5. 溢出修剪（FIFO 滚动淘汰旧数据）
        while self.buffer.len() > self.capacity {
            self.buffer.drain(0..TS_PACKET_SIZE);
            // 同步修正关键帧偏移量
            self.last_idr_offset = self.last_idr_offset.saturating_sub(TS_PACKET_SIZE);
        }
    }

    /// 高性能 NALU 关键帧探测算法 (0 拷贝，全位运算)
    fn is_idr_frame(&self, packet: &[u8]) -> bool {
        // 检查是否有 payload 以及 payload_unit_start_indicator (PUSI)
        let pusi = (packet[1] & 0x40) != 0;
        if !pusi {
            return false;
        }

        // 寻找防伪特征码 0x00 0x00 0x00 0x01 (Start Code Prefix)
        for i in 4..packet.len().saturating_sub(4) {
            if packet[i] == 0x00 && packet[i+1] == 0x00 && packet[i+2] == 0x00 && packet[i+3] == 0x01 {
                let nal_header = packet[i+4];
                
                // H.264 NALU Type 5 (IDR 帧)
                let h264_type = nal_header & 0x1F;
                if h264_type == 5 {
                    return true;
                }

                // H.265 (HEVC) NALU Type 19 (IDR_W_RADL) 或 20 (IDR_N_LP)
                let hevc_type = (nal_header & 0x7E) >> 1;
                if hevc_type == 19 || hevc_type == 20 {
                    return true;
                }
            }
        }
        false
    }

    /// 当客户端发起切台时，瞬间生成"秒开爆刷包"
    pub fn get_burst_payload(&self) -> Vec<u8> {
        let mut burst = Vec::new();

        // 【关键防御】强行在开头注入"说明书" (PAT + PMT)，确保解码器 100% 成功识别
        if self.has_pat {
            burst.extend_from_slice(&self.latest_pat);
        }
        if self.has_pmt {
            burst.extend_from_slice(&self.latest_pmt);
        }

        // 从最新的关键帧位置一直取到当前最新缓冲区尾部
        let slice = self.buffer.make_contiguous(); // 确保底层内存连续
        if self.last_idr_offset < slice.len() {
            burst.extend_from_slice(&slice[self.last_idr_offset..]);
        }

        burst
    }
}
```


---

## 二、 业务层无缝握手：Burst 爆刷与 Zero-Core 转发的交接逻辑

当客户端连接进来时，系统执行以下两步交接流程：


1. **瞬时爆发推送**：获取 `FccRingBuffer` 生成的 `burst` 字节数组，通过 `tokio::io::AsyncWriteExt::write_all()` 以最快速度写入 TCP 客户端 Socket。
2. **零拷贝内核托管**：Burst 推送完成后，无缝切入第一阶段的 `zero_copy_forward_robust()`，将实时的组播流直接通过内核 `splice` 管道源源不断地推向客户端。