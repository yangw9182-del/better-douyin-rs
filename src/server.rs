//! 本地 axum 服务：桌面壳和 Android 都调这里的 `serve`。
//!
//! 从 `main.rs` 搬出来的原因：`main.rs` 现在只是桌面薄入口，Android 那边走
//! `android.rs` 的 JNI 出口，两边需要一个共用、可被 lib 导出的启动函数。

use std::net::SocketAddr;
use std::sync::Arc;

use tower_http::services::{ServeDir, ServeFile};

/// 起服务直到进程结束。
///
/// `web_dir` 是前端静态资源目录（`index.html` 所在），`port` 是本机监听端口。
pub async fn serve(web_dir: std::path::PathBuf, port: u16) -> anyhow::Result<()> {
    let state = Arc::new(crate::api::AppState::new().await?);
    // 性能采样线程：仅本进程用 powershell 采进程树，结果缓存供 /api/perf 读取。
    // Android 上没有 powershell，`perf` 自身会返回空数据（不影响其他功能）。
    crate::perf::start();
    // 本地观看进度库：后台去抖落盘线程（内存立即生效，磁盘最多晚约 6 秒）。
    crate::watch_store::start();
    // 私信长连接：后台持续接收抖音推送，通过 Socket.IO 广播给前端。
    crate::im_ws::start(state.clone());
    // 动作代理窗空闲回收：常驻代理窗占 380~880MB，写操作低频，空闲 5 分钟就关掉省内存
    // （下次写操作由 `ensure_action_proxy` 自动冷启，实测 7~8s）。
    // Android 上没有 CDP 代理窗，这里只在桌面端启动。
    #[cfg(not(target_os = "android"))]
    crate::page_proxy::start_idle_reaper();
    // 官方播放历史补报：代理窗因别的原因热起来时，把「窗口没跑时跳过」的条目补发。
    crate::report_api::start_pending_flush(tokio::runtime::Handle::current());
    let static_files = ServeDir::new(&web_dir).fallback(ServeFile::new(web_dir.join("index.html")));

    // 跨站来源判据要知道本进程真正监听的端口（`PORT` 可覆盖默认 39143）。
    crate::api::set_origin_port(port);

    let app = crate::api::router(state)
        .fallback_service(static_files)
        // ★ 2026-12-13：原来这里是 `CorsLayer::permissive()`（`Allow-Origin: *`）。
        // 本服务的 WebView 里同时跑着**抖音自己的页面**（登录窗 / 验证窗 /
        // 动作代理窗都是 `https://www.douyin.com`），`*` 让那些页面里的任何脚本
        // 都能跨源读走本机 API 的响应（配置、下载目录、观看历史、好友列表……），
        // 而且 CORS 本来也拦不住跨站**写**请求（`text/plain` 表单 POST 是简单
        // 请求，不触发预检）。改成只回显本应用自己的 Origin；拒绝的请求不带
        // CORS 头，浏览器自己就会挡掉响应。入口侧的硬拦截在
        // `api::local_origin_guard`（连副作用一起挡）。
        //
        // 静态资源同源加载不受影响；`--headless` 下浏览器访问
        // `http://127.0.0.1:39143` 也就是这个 origin。
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::AllowOrigin::predicate(
                    // 参数类型交给 trait 约束推导，避免手写 `http` crate 的类型
                    // 在 axum / tower-http 之间对不上。
                    move |origin, _parts| {
                        origin
                            .to_str()
                            .map(|o| crate::api::origin_allowed(o, port))
                            .unwrap_or(false)
                    },
                ))
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any)
                // `Expose-Headers: *` 本身不构成访问权限 —— 没有
                // `Access-Control-Allow-Origin` 时浏览器一律拦掉整个响应，
                // 所以这里保持宽松，前端要读 `x-bd-upstream-status`。
                .expose_headers(tower_http::cors::Any),
        )
        .layer(tower_http::trace::TraceLayer::new_for_http());

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    // 端口可能被「正在退出的上一个实例」短时间占着（自动重启场景），重试到 30 秒。
    let mut listener = None;
    for attempt in 0..60u32 {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(err) if attempt < 59 => {
                if attempt == 0 {
                    eprintln!("[server] 端口 {port} 暂时不可用（{err}），等待重试");
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    let listener = listener.expect("bind 循环保证有 listener");
    axum::serve(listener, app).await?;
    Ok(())
}

/// 在新线程里起一个 tokio 运行时跑 `serve`，端口立即返回给调用方。
///
/// 桌面壳需要「先知道 URL 再建窗口」，Android 需要「立刻返回端口给 WebView」，
/// 两边都是同一个模式，所以收在这里。
pub fn spawn_server(web_dir: std::path::PathBuf, port: u16) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("[server] 创建 tokio 运行时失败: {err}");
                return;
            }
        };
        if let Err(err) = runtime.block_on(serve(web_dir, port)) {
            eprintln!("[server] 服务启动失败: {err:#}");
        }
    });
}

/// 轮询 `/api/health` 直到后端可用（窗口不能比后端先加载）。
pub fn wait_for_server(base: &str, timeout_secs: u64) -> bool {
    let url = format!("{base}/api/health");
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    while std::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(&url).send() {
            if resp.status().is_success() {
                return true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    false
}
