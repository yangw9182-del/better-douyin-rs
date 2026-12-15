//! better-douyin 的库入口：桌面（Windows/Linux 桌面壳）与 Android（JNI + WebView）
//! 共用同一份后端代码。
//!
//! 拆分理由：原来所有模块都声明在 `main.rs`，只有 bin，没有 lib，Android 那边就
//! 编不出 `.so`。现在：
//!   · 业务模块全在 lib 里（`pub mod`），编译成 `rlib` 给 bin 用、`cdylib` 给 Android 用；
//!   · `main.rs` 退化成桌面薄入口（DPI、单实例、登录子进程、`shell::run`）；
//!   · `android.rs` 是 JNI 出口，起同一个 `server::serve`。
//!
//! 桌面专属模块（`shell` / `login` / `gpu_reclaim` / `single_instance`）依赖
//! wry/tao/WebView2 或 Win32 API，Android 上直接不参与编译。

pub mod action_api;
pub mod api;
pub mod bili;
pub mod collect_folders;
pub mod comment_image;
pub mod comment_links;
pub mod comment_mentions;
pub mod config;
pub mod download_api;
pub mod downloads;
pub mod format;
pub mod group_api;
pub mod http;
pub mod im;
pub mod im_api;
pub mod im_proto;
pub mod im_sticker;
pub mod im_upload;
pub mod im_ws;
pub mod job_object;
pub mod live;
pub mod live_api;
pub mod live_ws;
pub mod login_api;
pub mod notice_seen;
pub mod notices;
pub mod page_proxy;
pub mod paths;
pub mod perf;
pub mod posts_newer;
pub mod read_api;
pub mod report_api;
pub mod server;
pub mod share;
pub mod sign;
pub mod socket_io;
pub mod watch_store;

// 桌面外壳：wry/tao 窗口、托盘、文件对话框、WebView2 权限补丁。
#[cfg(not(target_os = "android"))]
pub mod gpu_reclaim;
#[cfg(not(target_os = "android"))]
pub mod login;
#[cfg(not(target_os = "android"))]
pub mod shell;
#[cfg(not(target_os = "android"))]
pub mod single_instance;

// Android 入口：JNI 导出 + 目录/端口初始化。
#[cfg(target_os = "android")]
pub mod android;

/// 后端默认监听端口（`PORT` 环境变量可覆盖）。
pub const DEFAULT_PORT: u16 = 39143;
