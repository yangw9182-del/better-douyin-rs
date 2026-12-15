//! better-douyin Rust 实现：本地 axum 服务 + 桌面 WebView 外壳（薄入口）。
//!
//! 用法：
//! - 双击 exe 或 `cargo run`：启动本地服务并打开桌面窗口；
//! - `--headless`：只起服务（浏览器访问 http://127.0.0.1:39143）。
//!
//! Release 版不要控制台窗口：`windows` 子系统让进程不分配控制台。理由很
//! 实际——有控制台就会多一个 `conhost.exe`（实测 7.1MB 私有内存），而它
//! 会被算进本应用的进程树内存里。`--headless` 场景本来就是被别的终端拉起
//! 来的，不需要自己再开一个窗口。
//!
//! ★ 只保留「桌面专属」的启动顺序（DPI、登录子进程、单实例、窗口）。所有业务
//! 模块和 `serve()` 都已搬到 lib（`better_douyin`），这样 Android 能编出 `.so`
//! 复用同一份后端代码，见 `src/lib.rs` 与 `src/android.rs`。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Android 上没有 bin：进程由 Java 侧的 `System.loadLibrary` + JNI 拉起，真正的入口
// 是 `src/android.rs`。这里只留一个空 `main`，让 `cargo check --all-targets` 在
// android target 上也能编过（CI 只 `--lib`，但本地会连 bin 一起检查）。
#[cfg(target_os = "android")]
fn main() {
    eprintln!("better-douyin: Android 版入口在 src/android.rs（JNI），本 bin 不适用");
}

#[cfg(not(target_os = "android"))]
use better_douyin::{login, server, shell, single_instance, DEFAULT_PORT};

/// 声明进程为 Per-Monitor V2 DPI 感知。
///
/// ★ 2026-12-06「界面错位 / 登录窗打不开」的真正根因（用户报，实测确认）：
/// 没有这个声明时宿主进程是 **DPI-unaware**，Windows 会把它的窗口坐标/尺寸按
/// 系统缩放（本机 125%）**虚拟化**成逻辑值；而 WebView2 子进程自己读 exe 的
/// 外部清单、默认按 Per-Monitor V2 处理 —— 于是两边单位不一致：
///   - 宿主 `GetClientRect` 报 1600x1000（物理），tao 的 `monitor.size()` 却报
///     1536x864（虚拟化后的逻辑值），我原来的窗口钳制因此从未触发；
///   - WebView2 按 DPR 1.25 把 1604x1002 CSS 布局绘制成 **2005x1253** 的设备位图，
///     而真实客户区只有 1600x1000 —— 右侧和底部各被切掉约 20%。
/// 表现就是「界面错位」，登录窗同样被切掉二维码区域，用户体感是「登录打不开」。
///
/// 必须在**任何窗口创建之前**调用，且优先用 Per-Monitor V2（Win10 1703+ 才有
/// `SetProcessDpiAwarenessContext`），退化为 `SetProcessDpiAwareness` /
/// `SetProcessDPIAware` 以兼容老系统。返回 false 只代表 API 不可用，不影响启动。
#[cfg(target_os = "windows")]
#[cfg(not(target_os = "android"))]
fn enable_dpi_awareness() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
        fn SetProcessDPIAware() -> i32;
    }
    // -4 = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
    const PER_MONITOR_V2: isize = -4;
    unsafe {
        if SetProcessDpiAwarenessContext(PER_MONITOR_V2) != 0 {
            return;
        }
        // 老系统没有 V2：退回 system-aware，至少不会让宿主和 WebView2 单位错位。
        let _ = SetProcessDPIAware();
    }
}

#[cfg(not(target_os = "windows"))]
fn enable_dpi_awareness() {}

/// 解析运行参数：`--headless` 不创建窗口。
#[cfg(not(target_os = "android"))]
fn headless_mode() -> bool {
    std::env::args().any(|a| a == "--headless" || a == "--server")
}

#[cfg(not(target_os = "android"))]
fn main() -> anyhow::Result<()> {
    // 必须在创建任何窗口/WebView2 之前声明 DPI 感知，否则窗口尺寸与页面光栅
    // 会按两套单位各算一遍（见 `enable_dpi_awareness` 的长注释）。
    enable_dpi_awareness();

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

    let web_dir = better_douyin::paths::web_dir();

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
    server::spawn_server(web_dir, port);

    let url = format!("http://127.0.0.1:{port}");
    if !server::wait_for_server(&url, 60) {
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
