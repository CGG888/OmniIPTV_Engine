# Rust 核心零拷贝网络转发模块 —— 工程落地详尽代码框架

# 第一阶段：Rust 核心零拷贝网络转发模块 —— 工程落地详尽代码框架

本阶段将构建 **OmniIPTV Engine** 的底层引擎 `core_network`。该模块负责直接处理 Linux 网卡层的组播数据加入（IGMP）、内核态零拷贝管道（`splice`）以及 RTP 包头的高效剥离。


---

## 一、 项目依赖配置 (`Cargo.toml`)

采用 Rust Workspace 架构，在根目录或 `core_network` 子包中配置如下依赖项，确保能够精细化调用系统内核接口：

```toml
[package]
name = "omni_core_network"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1.38", features = ["full"] }
nix = { version = "0.29", features = ["fs", "fcntl", "unistd", "net"] }
socket2 = { version = "0.5", features = ["all"] }
libc = "0.2"
tracing = "0.1"
tracing-subscriber = "0.3"
```


---

## 二、 模块一：IGMP 组播加入与生命周期管理 (`src/igmp.rs`)

该模块利用 `socket2` 库将 UDP Socket 绑定到指定的物理网卡（如 `eth1`），并向运营商光猫发送加入组播组（IGMP Join）的指令。

```rust
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tracing::info;

/// 创建并加入组播组的 UDP Socket
pub fn create_multicast_socket(
    multicast_ip: Ipv4Addr,
    port: u16,
    interface_ip: Ipv4Addr,
) -> std::io::Result<UdpSocket> {
    // 1. 创建标准 IPv4 UDP Socket
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;

    // 2. 允许端口复用（允许多个服务绑定同一组播端口）
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;

    // 3. 绑定本地网段与端口
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    socket.bind(&bind_addr.into())?;

    // 4. 加入组播组并绑定指定物理网卡
    socket.join_multicast_v4(&multicast_ip, &interface_ip)?;

    // 5. 设置为非阻塞模式，交由 Tokio 异步引擎接管
    socket.set_nonblocking(true)?;

    info!(
        "Successfully joined multicast group: {} on interface: {}",
        multicast_ip, interface_ip
    );

    // 6. 转换为 Tokio 的 UdpSocket
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket)
}
```


---

## 三、 模块二：内核态零拷贝与 RTP 剥离转发 (`src/splice.rs`)

该模块利用 Linux 的 `splice()` 系统调用，在内核态构建管道（Pipe），实现数据从 UDP 网卡到 TCP 客户端的"零 CPU 拷贝"传输，并在通道中剥离 12 字节 RTP 头。

```rust
use nix::fcntl::{fcntl, FcntlArg, splice, SpliceFFlags};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use tokio::io::AsyncWriteExt;
use tokio::io::unix::AsyncFd;
use tokio::net::{TcpStream, UdpSocket};
use tracing::{error, info};

/// 动态调整 Linux 内核管道容量（增大缓冲区以防高码率卡顿）
fn set_pipe_capacity(pipe_fd: RawFd, size: i32) -> nix::Result<()> {
    fcntl(pipe_fd, FcntlArg::F_SETPIPE_SZ(size))?;
    Ok(())
}

/// 核心零拷贝推流任务
pub async fn zero_copy_forward(
    udp_socket: UdpSocket,
    mut tcp_stream: TcpStream,
    is_rtp: bool,
) -> io::Result<()> {
    // 1. 下发标准 HTTP 直播流头部
    let http_header = "HTTP/1.1 200 OK\r\n\
                       Content-Type: video/mp2t\r\n\
                       Connection: keep-alive\r\n\
                       Cache-Control: no-cache\r\n\
                       \r\n";
    tcp_stream.write_all(http_header.as_bytes()).await?;

    // 2. 创建内核管道 (Pipe)
    let (pipe_read, pipe_write) = nix::unistd::pipe().map_err(|e| {
        io::Error::new(io::ErrorKind::Other, format!("Failed to create pipe: {}", e))
    })?;

    // 将管道容量扩展至 1MB
    let _ = set_pipe_capacity(pipe_write.as_raw_fd(), 1024 * 1024);

    // 3. 封装为 Tokio 异步文件描述符
    let async_udp_fd = AsyncFd::new(udp_socket.as_raw_fd())?;
    let async_tcp_fd = AsyncFd::new(tcp_stream.as_raw_fd())?;

    let flags = SpliceFFlags::SPLICE_F_NONBLOCK | SpliceFFlags::SPLICE_F_MOVE;

    loop {
        // --- 步骤 A: 从 UDP 零拷贝注入到 Pipe ---
        let mut udp_guard = async_udp_fd.readable().await?;

        let spliced_in = match udp_guard.try_io(|inner| {
            let res = splice(
                inner.as_raw_fd(),
                None,
                pipe_write.as_raw_fd(),
                None,
                65536,
                flags,
            );
            match res {
                Ok(n) => Ok(n),
                Err(nix::errno::Errno::EAGAIN) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Err(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
            }
        }) {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                error!("Splice in error: {}", e);
                return Err(e);
            }
            Err(_would_block) => continue,
        };

        // --- 步骤 B: 剥离 RTP 头部 (如果开启) ---
        let mut data_to_forward = spliced_in;
        if is_rtp && data_to_forward > 12 {
            let mut junk = [0u8; 12];
            unsafe {
                libc::read(pipe_read.as_raw_fd(), junk.as_mut_ptr() as *mut libc::c_void, 12);
            }
            data_to_forward -= 12;
        }

        // --- 步骤 C: 从 Pipe 零拷贝抽出到 TCP 客户端 ---
        let mut written_total = 0;
        while written_total < data_to_forward {
            let mut tcp_guard = async_tcp_fd.writable().await?;

            match tcp_guard.try_io(|inner| {
                let res = splice(
                    pipe_read.as_raw_fd(),
                    None,
                    inner.as_raw_fd(),
                    None,
                    data_to_forward - written_total,
                    flags,
                );
                match res {
                    Ok(n) => Ok(n),
                    Err(nix::errno::Errno::EAGAIN) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                    Err(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
                }
            }) {
                Ok(Ok(0)) => {
                    info!("Client disconnected normally.");
                    let _ = nix::unistd::close(pipe_read);
                    let _ = nix::unistd::close(pipe_write);
                    return Ok(());
                }
                Ok(Ok(n)) => written_total += n,
                Ok(Err(e)) => {
                    error!("Splice out error: {}", e);
                    return Err(e);
                }
                Err(_would_block) => continue,
            }
        }
    }

    let _ = nix::unistd::close(pipe_read);
    let _ = nix::unistd::close(pipe_write);
    Ok(())
}
```


---

## 四、 模块三：第一阶段测试入口 (`src/main.rs`)

将上述组件串联，启动一个本地 HTTP 代理服务，用于验证组播拉流与零拷贝转发：

```rust
mod igmp;
mod splice;

use std::net::Ipv4Addr;
use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 初始化日志系统
    tracing_subscriber::fmt::init();

    info!("Starting OmniIPTV Engine - Phase 1 (Zero-Copy Core)...");

    // 配置测试参数（实际工程中由配置文件读取）
    let multicast_ip: Ipv4Addr = "239.1.1.1".parse()?;
    let multicast_port: u16 = 8000;
    let local_bind_ip: Ipv4Addr = "192.168.1.100".parse(); // 连接光猫的本机网卡 IP

    // 启动监听 HTTP 代理端口
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    info!("Proxy server listening on http://0.0.0.0:8080/live.ts");

    loop {
        let (tcp_stream, remote_addr) = listener.accept().await?;
        info!("Accepted client connection from: {}", remote_addr);

        // 为每个客户端建立独立的组播套接字与零拷贝管道
        let udp_socket = igmp::create_multicast_socket(
            multicast_ip,
            multicast_port,
            local_bind_ip,
        )?;

        tokio::spawn(async move {
            if let Err(e) = splice::zero_copy_forward(udp_socket, tcp_stream, true).await {
                error!("Forwarding task ended with error: {}", e);
            }
        });
    }
}
```