//! Android 入口：Java 侧 `System.loadLibrary("better_douyin")` 之后调这里的 JNI 函数。
//!
//! 分工：
//!   · Rust 负责整个后端（axum + 抖音/B 站业务 + 本地静态资源），监听 127.0.0.1；
//!   · Java 只负责一个 Activity + WebView，加载 `http://127.0.0.1:<port>`；
//!   · 前端仍然是 `web/` 里那套 React 产物（Java 首次启动时从 APK assets 拷到
//!     `filesDir/web`）。
//!
//! 为什么不用 wry 的 Android 后端：wry 在 Android 上要求由 Android 侧创建
//! WebView 并 `JNI_OnLoad` 注册，等于还是得写 Java；而且本项目真正跑业务的是
//! 那个 axum 服务，WebView 只是个壳，用哪种 WebView 绑定都一样，直接用系统
//! WebView 最省事（不用背一份 WebKit 构建）。
//!
//! ★ 能力差异（与桌面版相比）：
//!   · 依赖 Edge 远程调试端口(9233)那套「在真实页面里代打」的功能（点赞/评论/
//!     私信/直播/浏览器扫码登录）在 Android 上没有对应环境，运行时会直接报错；
//!   · 只读、搜索、下载（`sign.rs` 是纯 Rust 的 a_bogus 实现）完全可用；
//!   · 登录走「设置页粘贴 Cookie」。

use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use jni::objects::{JClass, JString};
use jni::sys::jint;
use jni::JNIEnv;

/// 已经启动过就不再重复起（Activity 重建 / 配置变更时 Java 仍可能再调一次）。
static STARTED: OnceLock<u16> = OnceLock::new();

/// 日志文件句柄（`filesDir/better-douyin.log`）。
static LOG_FILE: OnceLock<std::sync::Mutex<std::fs::File>> = OnceLock::new();

fn init_log(path: PathBuf) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = LOG_FILE.set(std::sync::Mutex::new(file));
    }
}

fn log_line(msg: &str) {
    // Android 上 `println!` 会进 logcat，但用户看不到；写文件便于装机后排查。
    println!("{msg}");
    if let Some(file) = LOG_FILE.get() {
        if let Ok(mut f) = file.lock() {
            let _ = writeln!(f, "{msg}");
            let _ = f.flush();
        }
    }
}

fn jstring_to_string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    env.get_string(s).ok().map(|v| v.into())
}

/// `nativeInit(filesDir, externalFilesDir)`：
/// 告诉 Rust 侧数据目录（可写）、下载目录，以及前端资源在哪。
///
/// 必须在 `nativeStartServer` 之前调用。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yangw9182_betterdouyin_MainActivity_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    files_dir: JString,
    external_dir: JString,
) {
    let files = jstring_to_string(&mut env, &files_dir).unwrap_or_default();
    let external = jstring_to_string(&mut env, &external_dir).unwrap_or_default();

    if files.is_empty() {
        log_line("[android] nativeInit 拿到的 filesDir 为空，退回 app 私有默认路径");
    }

    let data = if files.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(files)
    };
    crate::paths::set_data_dir(data.clone());
    init_log(data.join("better-douyin.log"));

    if !external.is_empty() {
        crate::paths::set_download_dir(PathBuf::from(external));
    }

    // panic 也要留痕：Android 上 panic 直接 abort，logcat 里只有一行信号名。
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("[android] panic: {info}");
        eprintln!("{msg}");
        log_line(&msg);
    }));

    log_line(&format!("[android] nativeInit data={:?}", data));
}

/// `nativeStartServer(port)`：起后端，返回真正监听的端口。
///
/// 重复调用返回第一次的端口（幂等）；端口被占时 `serve` 内部会重试 30 秒。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yangw9182_betterdouyin_MainActivity_nativeStartServer(
    _env: JNIEnv,
    _class: JClass,
    port: jint,
) -> jint {
    if let Some(started) = STARTED.get() {
        return *started as jint;
    }
    let port = if port > 0 && port < 65536 {
        port as u16
    } else {
        crate::DEFAULT_PORT
    };
    let web_dir = crate::paths::web_dir();
    log_line(&format!(
        "[android] nativeStartServer port={port} web_dir={:?}",
        web_dir
    ));
    if !web_dir.join("index.html").exists() {
        log_line("[android] 警告：web/index.html 不存在，前端会 404（assets 没拷过去？）");
    }
    crate::server::spawn_server(web_dir, port);
    let _ = STARTED.set(port);
    port as jint
}
