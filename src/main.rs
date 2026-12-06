//! better-douyin Rust 实现：本地 axum 服务 + WebView2 外壳。
//!
//! 用法：
//! - 双击 exe 或 `cargo run`：启动本地服务并打开桌面窗口；
//! - `--headless`：只起服务（浏览器访问 http://127.0.0.1:39143）。
//!
//! Release 版不要控制台窗口：`windows` 子系统让进程不分配控制台。理由很
//! 实际——有控制台就会多一个 `conhost.exe`（实测 7.1MB 私有内存），而它
//! 会被算进本应用的进程树内存里。`--headless` 场景本来就是被别的终端拉起
//! 来的，不需要自己再开一个窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod action_api;
mod api;
mod config;
mod download_api;
mod downloads;
mod format;
mod gpu_reclaim;
mod http;
mod im;
mod job_object;
mod im_api;
mod im_proto;
mod im_ws;
mod notices;
mod page_proxy;
mod perf;
mod report_api;
mod login;
mod login_api;
mod shell;
mod sign;
mod single_instance;
mod socket_io;
mod watch_store;

use std::net::SocketAddr;
use std::sync::Arc;

use tower_http::services::{ServeDir, ServeFile};

const DEFAULT_PORT: u16 = 39143;

/// 解析运行参数：`--headless` 不创建窗口。
fn headless_mode() -> bool {
    std::env::args().any(|a| a == "--headless" || a == "--server")
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    // 登录子进程：只开抖音登录窗口，采完 Cookie 回传主进程后自动退出。
    // 必须在起服务线程之前判断，否则子进程会跟主进程抢同一个端口。
    if login::login_mode_requested() {
        login::run_login_window(login::login_port(), login::login_timeout())?;
        return Ok(());
    }

    // 验证子进程：只开抖音滑块验证窗口，完成后把新 Cookie 回传主进程。
    if login::verify_mode_requested() {
        login::run_verify_window(
            login::login_port(),
            login::verify_target_url(),
            login::verify_timeout(),
        )?;
        return Ok(());
    }

    // 单实例保护：只挡 GUI 主实例。
    //
    // 两个反例必须放行，所以这一步刻意放在 login / verify 子进程判断**之后**：
    //   · `--login` / `--verify` 子进程是主实例自己要拉的，被挡住就登不了录；
    //   · `--headless` 常被开发机当作纯后端跑，和 GUI 并存是合法用法。
    //
    // 等待 25 秒而不是立即退出，是为了配合 `shell::restart_self`：自愈拉起
    // 新实例时旧实例还在走退出流程（实测最长十几秒），直接判定「已存在」
    // 会让自动重启彻底失效。
    let _single_instance = if headless_mode() {
        None
    } else {
        match single_instance::acquire(25_000) {
            Some(guard) => Some(guard),
            None => {
                eprintln!("[main] 已有实例在运行，本次启动退出");
                return Ok(());
            }
        }
    };

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let web_dir = if exe_dir.join("web").join("index.html").exists() {
        exe_dir.join("web")
    } else {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web")
    };

    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);

    // 自动重启时（见 shell::restart_self）新实例会和旧实例短暂并存：旧实例刚被
    // 判定 WebView2 已死、正在退出，端口还被它占着。这里等它一小会儿，
    // 避免新实例因为 `TcpListener::bind` 拿不到端口而直接失败退出（那会变成
    // 「重启后什么都没了」，比黑屏更糟）。
    if let Some(ms) = std::env::var("BD_RESTART_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        let ms = ms.min(20_000);
        eprintln!("[main] 自动重启：等待上一个实例释放端口 {ms}ms");
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    // 后端跑在独立线程的 tokio 运行时里，主线程留给 tao 事件循环（Windows 要求 GUI 在主线程）。
    let web_dir_for_server = web_dir.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("create tokio runtime");
        if let Err(err) = runtime.block_on(serve(web_dir_for_server, port)) {
            eprintln!("服务启动失败: {err:#}");
            std::process::exit(1);
        }
    });

    let url = format!("http://127.0.0.1:{port}");
    if !wait_for_server(&url, 60) {
        anyhow::bail!("后端在 60 秒内未就绪");
    }
    println!("better-douyin-rs: {url}");

    if headless_mode() {
        // 无窗口模式：主线程仅保持存活。
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }

    // `shell::run` 内部的 `EventLoop::run` 返回类型是 `!`（永不返回），
    // 所以下面的代码永远执行不到 —— 退出清理（静音 / 杀子进程 / 落盘）
    // 全部在 `shell::teardown` 里，由 `ControlFlow::Exit` 的分支调用。
    let shell_result = shell::run(url);
    shell_result?;
    Ok(())
}

async fn serve(web_dir: std::path::PathBuf, port: u16) -> anyhow::Result<()> {
    let state = Arc::new(api::AppState::new().await?);
    // 性能采样线程：仅本进程用 powershell 采进程树，结果缓存供 /api/perf 读取。
    crate::perf::start();
    // 本地观看进度库：后台去抖落盘线程（内存立即生效，磁盘最多晚约 6 秒）。
    crate::watch_store::start();
    // 私信长连接：后台持续接收抖音推送，通过 Socket.IO 广播给前端。
    crate::im_ws::start(state.clone());
    // 动作代理窗空闲回收：常驻代理窗占 380~880MB，写操作低频，空闲 5 分钟就关掉省内存
    // （下次写操作由 `ensure_action_proxy` 自动冷启，实测 7~8s）。
    crate::page_proxy::start_idle_reaper();
    let static_files = ServeDir::new(&web_dir).fallback(ServeFile::new(web_dir.join("index.html")));

    let app = api::router(state)
        .fallback_service(static_files)
        .layer(tower_http::cors::CorsLayer::permissive())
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
                    eprintln!("[main] 端口 {port} 暂时不可用（{err}），等待重试");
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

/// 轮询 `/api/health` 直到后端可用（窗口不能比后端先加载）。
fn wait_for_server(base: &str, timeout_secs: u64) -> bool {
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
