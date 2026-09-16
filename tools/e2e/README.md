# e2e 靶场（本地四类源，不依赖运营商）

> 目的：让"统一源平面"相关的每一项改动都能**本地回归**，而不是拿真运营商源碰运气。
> 背景与验收判据见工作区根报告《统一源平面开工TODO（v10优先级路线）.md》与 `tasks/todo.md` 登记块（T-01）。
> 引擎只在 Linux 上可运行（`core_network` 依赖 nix/splice）；脚本本身任何有 Python 3 的地方都能跑。

## 组成

| 脚本 | 作用 | 覆盖的验收项 |
|---|---|---|
| `gen_ts.py` | 合成**单节目 MPEG-TS**：PAT + PMT + 一个 H.264 视频 PID；含 PCR、每 PID 连续计数器、每 GOP 一个 IDR（`00 00 00 01 65`） | 判定/剥头（T-05）、FCC 环 IDR 检测（T-21）、QoE 计数（T-22） |
| `send_udp.py` | 把 TS 以**裸 UDP TS**或 **RTP v2(PT 33) 封装**发到组播组或单播地址，可限速/循环 | `/udp/`、`udp://` 兼容（T-02/03/04）、裸 TS vs RTP 判定（T-05） |
| `fake_rtsp.py` | **极简 RTSP/1.0 服务端**：OPTIONS/DESCRIBE/SETUP/PLAY/GET_PARAMETER/TEARDOWN；支持 TCP interleaved 与 UDP 两种传输，`--mode auto|tcp|udp` 控制是否只接受其中一种 | RTSP 透传（T-06）：`auto` 复现"引擎要 UDP 却读 TCP"的失败；修好后两种模式都能过 |
| `fake_fcc.py` | **电信制式 FCC 靶场**：假 FCC 服务器（FMT2/3 信令 + 单播按时间表高速补发 + 可选 FMT4 + 收 FMT5 停推）**加上**同内容的组播实时源（与单播**共用同一 RTP 序号空间**），另有 `--verify <引擎URL>` 模式读引擎输出、按 TS 里嵌的内容序号判定切换缺口 | 运营商 FCC 起播 → 组播切换是否**无损**（`缺失 0 / 重复 0`）；媒体端口重探；FMT4 缺失时的兜底 || `fake_hls.py` | **极简 HLS 源**：master/media 播放列表 + 分片；`--absolute`（绝对 URI）、`--signed`（签名 URL，query 被改动即 403）、`--live`（滚动窗口）、`--catchup`（把 `playseek=` 等原样回显到分片 URI） | HLS 透传（T-07/T-08）、清单轮询（T-15）、时间参数透传（T-09） |

## 快速开始

```bash
cd tools/e2e

# 1) 裸 UDP TS 组播（引擎侧用 http://<引擎>:<port>/udp/239.1.1.1:5140 或 /rtp/…）
python3 send_udp.py --group 239.1.1.1 --port 5140 --iface-addr <IPTV口地址> --loop

# 2) RTP 封装组播（同一封装判定的另一半）
python3 send_udp.py --group 239.1.1.1 --port 5141 --rtp --mbps 8 --loop

# 3) 单播 UDP（裸 TS）
python3 send_udp.py --host 127.0.0.1 --port 5000 --loop

# 4) RTSP：先按"真实服务器"跑，修 transport 后再跑"只接受 interleaved"
python3 fake_rtsp.py --port 8554 --mode auto
python3 fake_rtsp.py --port 8554 --mode tcp      # 引擎若不发 interleaved=0-1 会收到 461

# 5) HLS：相对/绝对 URI + 签名 + 回看回显
python3 fake_hls.py --port 8080 --absolute --signed
python3 fake_hls.py --port 8080 --catchup       # 然后请求 /media.m3u8?playseek=20240101120000-20240101130000
```

引擎侧对应入口：

```
/udp/<ip:port>            组播/单播 UDP（T-02）
/rtp/<ip:port>            同上（既有）
/rtsp/<host:port>/<path>  RTSP 单播（T-06）
/http/<host:port>/<path>  HTTP/HLS（T-07/T-08）
http://engine:port/stream/<id>?playseek=…   回看参数透传（T-09）
```

## 判定方法（每项的"通过"长什么样）

1. **四类源可播**：`ffprobe`/播放器能出画面；或引擎日志出现对应 join/session 与字节增长。
2. **共享达标**：`/api/diag` 中同一源的 `upstream_sessions` 不随观众数增长（Continuous live 目标=1；HLS 看 `fetches`，T-15 落地后才有）。
3. **状态统一**：`/api/diag` 每条 `streaming.channels[]` 都带 `source_kind / position / verdict / upstream_sessions / last_data_secs_ago / last_reason`（T-00 已交付）。
4. **语义正确**：HLS 响应的 `Content-Type` 是 `application/vnd.apple.mpegurl`（不是 `video/mp2t`）；`--signed` 模式下分片请求不被 403（证明引擎没增删 query）；`--catchup` 模式下回显行出现客户端原始 `playseek=`。
5. **失败可解释**：`--mode udp` 下引擎应给出明确错误而不是挂起（T-10）。


## FCC 切换靶场（`fake_fcc.py`）

FCC 的"无损切换"只能靠**同一路内容在两条通路上对齐**来验证，而 FCC 的机制本身就是"同一路流从过去某点高速补发"，所以本机可以精确复现：

```bash
# 1) 起靶场（FCC 信令 + 组播实时源 + 单播突发）
python3 fake_fcc.py --bind 127.0.0.1 --fcc-port 15970 --media-port 15000 \
  --group 239.255.42.42 --mcast-port 5140 --iface-addr <接收网卡IP> \
  --lag-ms 1000 --burst-mbps 6 --mbps 3

# 2) 引擎拉流（配置里 multicast_interface 指向同一块网卡；fcc_interface 指 lo，
#    因为靶场信令在 127.0.0.1）
#    multicast_interface = "<网卡>"  fcc_interface = "lo"
# 3) 校验（读引擎输出，16 秒）
python3 fake_fcc.py --verify "http://127.0.0.1:18099/rtp/239.255.42.42:5140?fcc=127.0.0.1:15970" --seconds 16
```

**判据**：校验器输出 `缺失 0 个包，重复 0 个包`（`exit 0`），且引擎日志出现
`handover: SEAMLESS`。任一不满足即为回归 —— 引擎侧还会打印
`handover window opens: burst delivered seq … / multicast at seq … / first multicast seq …`
用于定位是"序号空间不对齐"还是"突发没追上"。

**注意**（读源码时容易踩）：

* 单播发送必须按**时间表**而不是"每包 sleep"：Python 的 sleep 粒度足以把 6 Mbps 拖到
  2.4 Mbps（低于实时码率），突发就永远追不上，测的会变成兜底路径而不是会合路径；
* 目标位置必须从**固定起点基线**算，不能从"当次发送游标"算（后者把已发送量与时钟进度
  重复计入，突发出现在实时前 375 个包就停）；
* 组播发送要**逐包推进游标**，不能按 `live_index(now)` 采样（线程被抢占时会跳包，
  把靶场的抖动记成引擎丢包）；
* 组播 group 请用不与现网冲突的地址（脚本里用 `239.255.42.42`），且只在实验网卡上跑。

### 一键回归（五个形态）

```bash
bash tools/e2e/fcc-regress.sh          # 先重建再跑（在 WSL 内）
bash tools/e2e/fcc-regress.sh nobuild  # 只跑，用已有二进制
```

> 在 WSL 里跑要先 `cp` 到 /tmp 并去掉 CR：**不要**经 PowerShell 复制（PS 5.1 按 GBK
> 读无 BOM 的 UTF-8 再写回，注释里的全角括号尾字节会把换行吃掉，脚本语法直接崩）。

| 形态 | 参数 | 覆盖的风险 |
|---|---|---|
| `normal` | 默认 | 两路都带 PSI、突发追平实时 → 会合路径 |
| `nopsi` | `--mcast-no-psi` | 组播不带 PSI → 引擎在切换点补 PAT/PMT |
| `field` | `--burst-stop-short-ms 550 --trickle-mbps 2.2` | 现场形态：突发补不完 + 细水长流 → 冻结参照会合 |
| `slow` | 同上 + `--read-delay-ms 40` | 慢读客户端（≈1.6MB/s）→ 冲刷不丢帧（现场曾丢 64 帧 = 花屏） |
| `reorder` | `--swap-pairs` | 组播源侧**相邻 RTP 包互换**（运营商多路径/整形常见）→ 稳态重排窗口必须救回而不是丢帧 |

判据：每例 `缺失 0`（允许 ≤3 个重复 = 补发的 PSI 副本/切换边界帧，脚本会打印重复位置并
标注是否集中在切换边界），引擎日志里 `flush: … queue N frames (… expected N)` 的
**N == expected**（缓冲段连续，说明组播在缓冲窗口内没丢包），且 `reorder` 例
`/api/diag` → `data.streaming.channels[].reorder_recovered_total > 0`（证明换序包真的被
救回；干净形态应为 **0**，因为起播收集不计入）。五个都过 = FCC 切换 + 切换后稳态在本地
可复现的范围内无损。

### 背压 / 稳态形态（`tools/e2e/fcc-deep.sh`）

现场"纯组播也丢帧、rtp2httpd 不丢"的等价形态，回答的是**引擎有没有在客户端背压时丢帧**：

| 形态 | 参数 | 判据 |
|---|---|---|
| `deep` | 现场量级 9.37 Mbps + 突发只补到距实时 1.3s + 3.88 Mbps 细水长流；客户端在握手点**停读 2.5s** | `缺失 0`、`SEAMLESS`、`reorder lost=0`、`pending_drops=0`（帧进欠帧队列、按序补发；rx 线程不阻塞 → 接收缓冲不溢出） |
| `pure` | **纯组播**（URL 不带 `?fcc=`）9.37 Mbps；客户端每 600 ms 抖停 300 ms | 同上 —— 这就是"单独播放组播也丢帧"的复现档 |

两档都依赖靶场自身的两个"真实网络"属性：组播发送端**非阻塞发送并计数丢弃**（环回背压会
把"引擎不读"变成"内容延迟"，测不出缺陷），以及校验器能模拟**停读**（`--pause-at-ms/--pause-ms`）
与**周期性抖动**（`--stall-every-ms/--stall-ms`）。日志里假服务器的 `组播发送端已丢弃 N 个包`
说明**靶场自己**丢包了，此时该轮结论不成立，需降码率重跑。

### 长跑：切换后"中途停摆"（`tools/e2e/fcc-long-run.sh`）

```bash
bash tools/e2e/fcc-long-run.sh            # 先重建，跑 90 秒
bash tools/e2e/fcc-long-run.sh nobuild 150
```

FCC 起播 → 切组播后连续读取 90 秒，判据是**读取期间 0 次停顿**（默认 >1.0s 记一次，
最长停顿达到 2s 即失败），并打印引擎侧最终 `frames_sent`（应跨过 32767）。
为什么需要独立一档：曾经有个缺陷只在**切换后 30 秒以上**才出现（冻结参照 + 16 位
序号比较把直播帧判成"更旧"，见 `经验与教训.md`），21 秒的用例永远绿。读取器
`tools/e2e/long_reader.py` 也可单独用：`python3 long_reader.py <url> [秒数] [gap秒]`。

### 单播 / 回看会话（`tools/e2e/unicast-catchup-e2e.sh`）

不断组播，而是打 `/http/*` 单播代理 —— 用假上游（`tools/e2e/fake_upstream.py`，一个播放列表 +
分片）验证与"单播/回看"面板相关的三件事：

```bash
bash tools/e2e/unicast-catchup-e2e.sh          # 先重建再跑（WSL 内）
bash tools/e2e/unicast-catchup-e2e.sh nobuild  # 用已有二进制
```

| 检查 | 判据 |
|---|---|
| `[server] unicast_session_idle_secs` 往返 | 表单（`/api/config/file/fields`）与运行生效值（`/api/diag` → `settings.unicast_session_idle_secs`）一致 |
| 回看 / 直播标记 + 一次播放一行 | 回看播放列表 + **ZTE 分片**（只有 `ztestarttime`/`zteendtime`/`prog_time`）→ `mode=catchup`；直播（空值 `starttime=`）+ 直播分片 → `mode=live`；每路播放**只有 1 行**且 `requests=2`（列表+分片合并） |
| 空闲值**热生效** + 真的驱动保留 | `PUT` 改成 120 → 无需重启，`/api/diag` 立刻 120、磁盘同步；改回 5 → 8 秒无请求后会话行消失 |

退出码汇总一行 `会话标记/一行=… 热生效=… 空闲到期=…（0 = 通过）`，可直接进回归脚本。
## 说明与边界

- 这些脚本产出的是**合成内容**：只保证 TS 结构、同步字、连续计数器、IDR NAL 模式正确，**不含真实可解码视频**。
  需要真实画面时，用 `--ts` 指向一个真实录制的 `.ts` 文件即可（脚本对输入文件没有格式假设）。
- 不要在公网接口上跑 `send_udp.py`（组播会灌到该网段）；测试请限定在 IPTV 口或 loopback。
- 脚本不参与 `cargo check`；改动它们不需要 CI，但改动引擎代码仍需走 CI（AGENTS §0.1 禁止本地构建）。

> 最后更新：2026-09-16 00:42
