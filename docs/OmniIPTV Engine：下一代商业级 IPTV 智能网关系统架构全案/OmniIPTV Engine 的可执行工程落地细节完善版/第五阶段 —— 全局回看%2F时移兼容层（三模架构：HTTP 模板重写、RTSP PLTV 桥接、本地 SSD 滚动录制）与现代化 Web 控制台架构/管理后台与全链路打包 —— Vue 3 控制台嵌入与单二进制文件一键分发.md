# 管理后台与全链路打包 —— Vue 3 控制台嵌入与单二进制文件一键分发

# 第五阶段：管理后台与全链路打包 —— Vue 3 控制台嵌入与单二进制文件一键分发

作为 **OmniIPTV Engine** 演进的最后一块拼版，第五阶段将前四阶段打造的"硬核底层引擎"（零拷贝、FCC、QoS、Failover）封装为具有现代化人机交互界面的成品软件。通过 **Axum 异步 Web 框架 +** `**rust-embed**` **静态资源内嵌 + Vue 3 现代管理后台**，实现真正的"拿来即用、零外部依赖、单二进制分发"。


---

## 一、 后端静态资源嵌入与 SPA 路由网关 (`omni_web/src/server.rs`)

利用 `rust-embed` 宏，在编译时将前端 Vue 3 编译产物（`dist/` 目录）直接压榨进 Rust 的二进制文件内部。同时实现单页应用（SPA）的路径回退处理。

### 1. 核心依赖配置 (`Cargo.toml`)

```toml
[dependencies]
axum = "0.7"
rust-embed = { version = "8.5", features = ["axum-ex"] }
mime_guess = "2.0"
tokio = { version = "1.38", features = ["full"] }
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
```

### 2. 嵌入式 Web 服务器与 SPA 路由托管实现

```rust
use axum::{
    body::Body,
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};

// 在编译时将 frontend/dist 目录完整打包进二进制文件
#[derive(RustEmbed)]
#[folder = "frontend/dist/"]
struct Asset;

pub async fn create_web_server() -> Router {
    Router::new()
        // API 路由组
        .route("/api/v1/channels", get(get_channels_handler))
        .route("/api/v1/sources/switch", post(switch_source_handler))
        .route("/api/v1/metrics", get(get_metrics_handler))
        // 静态文件与 SPA 兜底路由
        .fallback(get(static_handler))
}

/// 静态资源分发与单页应用（SPA）重定向处理器
async fn static_handler(uri: Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match Asset::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            Response::builder()
                .header(header::CONTENT_TYPE, mime.as_ref())
                .body(Body::from(content.data.into_owned()))
                .unwrap()
        }
        None => {
            // SPA 路由回退：若找不到指定文件，统一返回 index.html 交由前端 Vue Router 处理
            match Asset::get("index.html") {
                Some(content) => Response::builder()
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from(content.data.into_owned()))
                    .unwrap(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }
}

// ==================== API 桩函数示例 ====================

#[derive(Serialize)]
struct ChannelInfo {
    id: u32,
    name: String,
    logo: String,
    active_source_id: u32,
    status: String,
}

async fn get_channels_handler() -> Json<Vec<ChannelInfo>> {
    Json(vec![
        ChannelInfo {
            id: 1,
            name: "CCTV-1 综合".to_string(),
            logo: "/logos/cctv1.png".to_string(),
            active_source_id: 101,
            status: "Healthy".to_string(),
        }
    ])
}

#[derive(Deserialize)]
struct SwitchRequest {
    channel_id: u32,
    source_id: u32,
}

async fn switch_source_handler(Json(payload): Json<SwitchRequest>) -> impl IntoResponse {
    // 调用第四阶段的 Failover 管理器进行平滑切源
    StatusCode::OK
}

async fn get_metrics_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "cpu_usage_percent": 1.2,
        "memory_mb": 24.5,
        "active_clients": 6,
        "total_bandwidth_mbps": 42.8
    }))
}
```


---

## 二、 前端控制台架构设计 (Vue 3 + Vite + TailwindCSS)

前端采用轻量化、现代化的组合式 API（Composition API）设计，不引入臃肿的组件库，保证打包体积和加载速度达到极致。

### 1. 前端目录结构规范

```text
frontend/
├── src/
│   ├── assets/        # 静态图标与样式
│   ├── components/    # 公共组件（NavBar, StatusCard）
│   ├── views/
│   │   ├── Dashboard.view.vue   # 实时流状态监控与总体带宽看板
│   │   ├── Channels.view.vue    # EPG 智能清洗结果与频道映射表
│   │   └── Sources.view.vue     # 物理源健康度与主备源权重调节
│   ├── App.vue
│   └── main.js
├── index.html
├── package.json
└── vite.config.js
```

### 2. 核心控制面板功能模块

* **实时监控大盘 (**`**Dashboard**`**)**：展示当前在线连接数、实时吞吐量（Mbps）、各频道的 FEC 丢包纠错率曲线。
* **智能清洗与映射管理 (**`**Channels**`**)**：展示第四阶段 SQLite 清洗后的标准台名与自定义 M3U 订阅源的映射关系，支持一键重新触发 FTS5 全文检索匹配。
* **物理源熔断控制台 (**`**Sources**`**)**：直观查看主源（Priority 0）与备用源的健康状态，支持手动强行切源或调整超时熔断阈值。


---

## 三、 跨平台交叉编译与一键分发工作流 (`Makefile` / CI)

由于 OmniIPTV Engine 往往需要部署在形态各异的硬件上（如 **x86_64 软路由**、**ARM64 树莓派/Armbian**、**群晖 NAS** 甚至是 **OpenWrt 路由器 MIPS 架构**），必须具备完善的交叉编译能力。

### 1. 自动化编译脚本 (`Makefile`)

```makefile
.PHONY: all frontend backend build-all clean

all: build-all

# 1. 编译前端 Vue 3
frontend:
	cd frontend && npm install && npm run build

# 2. 编译后端 Rust 并内嵌静态资源
backend-linux-x86: frontend
	cargo build --release --target x86_64-unknown-linux-gnu

backend-linux-arm64: frontend
	cargo build --release --target aarch64-unknown-linux-gnu

backend-openwrt-mips: frontend
	cargo build --release --target mipsel-unknown-linux-musl

# 3. 产物统一打包
build-all: backend-linux-x86 backend-linux-arm64
	mkdir -p dist_output
	cp target/x86_64-unknown-linux-gnu/release/omni_iptv_engine dist_output/omni-iptv-x86_64
	cp target/aarch64-unknown-linux-gnu/release/omni_iptv_engine dist_output/omni-iptv-arm64
	@echo "Build complete! Single binaries are stored in dist_output/"

clean:
	cargo clean
	rm -rf frontend/dist dist_output
```


---

## 四、 工业级打包分发的最后防线：静态链接与 `musl`

为了确保编译出来的单二进制文件能够在任何精简版 Linux 系统（如 Alpine、各类嵌入式 OpenWrt）上直接运行而\*\*不报错提示 `libc.so.6 version not found**`：

* 推荐在编译 Linux 目标时优先选择 `**musl**` **静态链接工具链**（例如 `--target x86_64-unknown-linux-musl`）。
* 这样产出的最终文件是一个**不依赖任何动态库、自带全部运行时的纯净二进制文件**，直接通过 `scp` 传到路由器的 `/usr/bin/` 目录并赋予执行权限即可完美运行。