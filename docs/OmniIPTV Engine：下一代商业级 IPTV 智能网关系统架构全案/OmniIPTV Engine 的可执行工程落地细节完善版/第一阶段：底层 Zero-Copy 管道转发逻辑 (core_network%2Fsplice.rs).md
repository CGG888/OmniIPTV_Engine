# 第一阶段：底层 Zero-Copy 管道转发逻辑 (core_network/splice.rs)

太棒了。既然是"逐步完善"，我们就按照系统的数据流向，从最底层、也是决定整个网关性能天花板的基础模块开始：**第一步：底层 Zero-Copy（零拷贝）内核态转发引擎**。

这个模块是整个系统的"发动机"。一旦跑通，你的网关单核就能轻松扛住千兆甚至万兆的 IPTV 流量。


---

### 第一阶段：底层 Zero-Copy 管道转发逻辑 (`core_network/splice.rs`)

#### 1. 模块定位与核心难点

传统代理（如 `udpxy`）的工作流是：`内核态 (网卡接包) -> 用户态 (程序内存) -> 内核态 (发给网卡)`，这个过程中涉及两次 CPU 内存拷贝，一旦码率偏高就会占用大量 CPU。 我们要利用 Linux 特有的 `splice()` 系统调用，在内核中建立一条 **"直通管道（Pipe）"**，数据完全不需要进入应用程序的内存（用户态）。

**核心挑战**：


1. **异步非阻塞 (Async I/O)**：`splice` 默认是阻塞的，必须结合 Tokio 框架的事件轮询（Epoll），否则会卡死整个线程。
2. **Pipe 缓冲区扩容**：Linux 默认 Pipe 大小只有 64KB，跑高码率 4K 视频时容易丢包，必须动态扩容。
3. **RTP 头部剥离**：如果输入流是 RTP（带 12 字节头部），必须在零拷贝的过程中巧妙地"剔除"这 12 字节，只把后面的纯 TS 流发给客户端。

#### 2. Rust 核心代码实现蓝图

在 `core_network/src/splice.rs` 中，我们要实现如下逻辑：

```rust
use nix::fcntl::{fcntl, FcntlArg, splice, SpliceFFlags};
use std::os::fd::{AsRawFd, RawFd};
use std::io::{self, Read};
use tokio::io::unix::AsyncFd;
use tokio::net::{TcpStream, UdpSocket};

/// 动态修改 Pipe 容量 (提升 4K 视频并发下的吞吐量)
fn set_pipe_capacity(pipe_fd: RawFd, size: i32) -> nix::Result<()> {
    fcntl(pipe_fd, FcntlArg::F_SETPIPE_SZ(size))?;
    Ok(())
}

/// 核心零拷贝推流任务
/// udp_socket: 已经加入 IGMP 组播组的套接字
/// tcp_stream: HTTP 客户端连接 (如 TiviMate)
/// is_rtp: 是否需要剥离 12 字节 RTP 头
pub async fn zero_copy_forward(
    udp_socket: UdpSocket,
    mut tcp_stream: TcpStream,
    is_rtp: bool,
) -> io::Result<()> {
    // 1. 发送 HTTP 直播流响应头给播放器
    let http_header = "HTTP/1.1 200 OK\r\n\
                       Content-Type: video/mp2t\r\n\
                       Connection: keep-alive\r\n\
                       Cache-Control: no-cache\r\n\
                       \r\n";
    
    // 注意：这里是常规拷贝发送 Header
    tokio::io::AsyncWriteExt::write_all(&mut tcp_stream, http_header.as_bytes()).await?;

    // 2. 在 Linux 内核中创建单向数据管道 (Pipe)
    let (pipe_read, pipe_write) = nix::unistd::pipe().expect("Failed to create pipe");
    
    // 将 Pipe 容量扩大到 1MB (应对瞬时高网络抖动)
    let _ = set_pipe_capacity(pipe_write.as_raw_fd(), 1024 * 1024);

    // 将 FD 转换为 Tokio 可感知的异步 FD，防止阻塞线程池
    let async_udp_fd = AsyncFd::new(udp_socket.as_raw_fd())?;
    let async_tcp_fd = AsyncFd::new(tcp_stream.as_raw_fd())?;

    // 设置 splice 标志位：非阻塞，并且提示内核尝试移动内存页而不是拷贝
    let flags = SpliceFFlags::SPLICE_F_NONBLOCK | SpliceFFlags::SPLICE_F_MOVE;

    loop {
        // --- 步骤 A: 从 UDP 零拷贝注入到 Pipe ---
        let mut udp_guard = async_udp_fd.readable().await?;
        
        let spliced_in = match udp_guard.try_io(|inner| {
            let res = splice(
                inner.as_raw_fd(), None, 
                pipe_write.as_raw_fd(), None, 
                65536, // 一次最多读 64KB
                flags
            );
            match res {
                Ok(n) => Ok(n),
                Err(nix::errno::Errno::EAGAIN) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Err(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
            }
        }) {
            Ok(Ok(0)) => break, // EOF
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue, // 让出 CPU，等待下一次事件
        };

        // --- 步骤 B: 剥离 RTP 头部 (如果开启) ---
        // RTP 头固定 12 字节，我们从 pipe 的读取端通过常规 read 读掉这 12 字节丢弃
        let mut data_to_forward = spliced_in;
        if is_rtp && data_to_forward > 12 {
            let mut junk = [0u8; 12];
            unsafe {
                libc::read(pipe_read.as_raw_fd(), junk.as_mut_ptr() as *mut libc::c_void, 12);
            }
            data_to_forward -= 12;
        }

        // --- 步骤 C: 从 Pipe 零拷贝抽出到 TCP ---
        let mut written_total = 0;
        while written_total < data_to_forward {
            let mut tcp_guard = async_tcp_fd.writable().await?;
            
            match tcp_guard.try_io(|inner| {
                let res = splice(
                    pipe_read.as_raw_fd(), None,
                    inner.as_raw_fd(), None,
                    data_to_forward - written_total,
                    flags
                );
                match res {
                    Ok(n) => Ok(n),
                    Err(nix::errno::Errno::EAGAIN) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                    Err(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
                }
            }) {
                Ok(Ok(0)) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "Client disconnected")),
                Ok(Ok(n)) => written_total += n,
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }

    // 关闭 Pipe
    let _ = nix::unistd::close(pipe_read.as_raw_fd());
    let _ = nix::unistd::close(pipe_write.as_raw_fd());
    
    Ok(())
}
```

#### 3. 核心"避坑"机制解析 (Why we do it this way)

* `**tokio::io::unix::AsyncFd**` **的包裹是灵魂**：你绝对不能在异步框架里直接调用裸的 `splice`，否则一旦 UDP 没有数据包到来，这个系统调用会把 Tokio 的工作线程挂起（线程饥饿）。使用 `AsyncFd::new()` 和 `try_io` 机制，能在底层没有数据时，干净利落地让出执行权（Yield）。
* **关于 RTP 头的巧妙处理**：我们并没有把数据读到内存里去切割字符串！而是让 UDP 包进入内核 Pipe 后，使用 `libc::read` 从 Pipe 中**悄悄"偷走"前 12 个字节丢进黑洞**，然后剩下的大段净荷（Payload）继续用 `splice` 原封不动地滑进 TCP。这保证了即便是剥离 RTP 头，其核心 TS 视频流依旧是 **0 次内存拷贝**。


---

现在，系统的"输油管道"已经铺设完毕且极其高效。下一步，我们将进入整个工程最有技术含量的部分，也就是解决切台卡顿的 **第二阶段：FCC（Fast Channel Change）极速切台与本地 GOP / IDR 环形爆刷引擎**，准备好继续探讨这个模块的算法实现细节了吗？