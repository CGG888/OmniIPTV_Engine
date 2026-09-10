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
| `fake_hls.py` | **极简 HLS 源**：master/media 播放列表 + 分片；`--absolute`（绝对 URI）、`--signed`（签名 URL，query 被改动即 403）、`--live`（滚动窗口）、`--catchup`（把 `playseek=` 等原样回显到分片 URI） | HLS 透传（T-07/T-08）、清单轮询（T-15）、时间参数透传（T-09） |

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

## 说明与边界

- 这些脚本产出的是**合成内容**：只保证 TS 结构、同步字、连续计数器、IDR NAL 模式正确，**不含真实可解码视频**。
  需要真实画面时，用 `--ts` 指向一个真实录制的 `.ts` 文件即可（脚本对输入文件没有格式假设）。
- 不要在公网接口上跑 `send_udp.py`（组播会灌到该网段）；测试请限定在 IPTV 口或 loopback。
- 脚本不参与 `cargo check`；改动它们不需要 CI，但改动引擎代码仍需走 CI（AGENTS §0.1 禁止本地构建）。
