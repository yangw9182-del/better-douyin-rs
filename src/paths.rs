//! 运行期路径解析（桌面 exe 同级目录 / Android 应用私有目录）。
//!
//! 桌面端一直是「exe 放在哪，config.json、web/ 就在哪」，因为 zip 解压即用。
//! Android 上进程没有「exe 同级目录」这个概念（`current_exe()` 返回的是
//! `/system/bin/app_process64`），所有可写文件必须落在应用私有目录里。所以这里
//! 抽出一层：Java 侧在 `nativeInit` 里把 `filesDir` / `externalFilesDir` 传进来，
//! 之后 `Config::path()`、`web_dir()`、默认下载目录全部从 `paths` 取。
//!
//! 桌面端不调用 `set_data_dir`，行为与改动前完全一致（`data_dir()` 返回 None
//! 时所有函数退回 `current_exe` 那一套）。

use std::path::PathBuf;
use std::sync::OnceLock;

/// 应用私有根目录（Android `filesDir`）。桌面端永远为空。
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
/// 用户可见的下载根目录（Android `externalFilesDir`）。
static DOWNLOAD_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 设置数据目录。重复调用只保留第一次（JNI 理论上只会调一次，防御性处理）。
pub fn set_data_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DATA_DIR.set(dir);
}

/// 设置默认下载目录；不设时下载目录落在 `data_dir/downloads`。
pub fn set_download_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DOWNLOAD_DIR.set(dir);
}

/// Android 上返回 Java 传进来的私有根目录，桌面端返回 None。
pub fn data_dir() -> Option<&'static PathBuf> {
    DATA_DIR.get()
}

/// 默认下载目录；未显式设置时返回 None，交给调用方兜底。
pub fn download_dir() -> Option<&'static PathBuf> {
    DOWNLOAD_DIR.get()
}

/// exe 同级目录（桌面）；Android 上是私有数据目录。
pub fn base_dir() -> PathBuf {
    if let Some(dir) = DATA_DIR.get() {
        return dir.clone();
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `config.json` 的落地位置。
///
/// 桌面端保持老逻辑：exe 同级 > 当前工作目录 config.json > exe 同级（新建）。
/// Android 上固定为 `data_dir/config.json`。
pub fn config_path() -> PathBuf {
    if let Some(dir) = DATA_DIR.get() {
        return dir.join("config.json");
    }
    let exe_config = base_dir().join("config.json");
    if exe_config.exists() {
        return exe_config;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_config = cwd.join("config.json");
        if cwd_config.exists() {
            return cwd_config;
        }
    }
    exe_config
}

/// 前端静态资源目录（`index.html` 所在的 `web/`）。
///
/// 桌面端：exe 同级 `web/` > 编译期 `CARGO_MANIFEST_DIR/web`
/// （`cargo run` 开发时用）。
/// Android：`data_dir/web`（Java 侧首次启动时从 APK assets 拷过来）。
pub fn web_dir() -> PathBuf {
    if let Some(dir) = DATA_DIR.get() {
        let candidate = dir.join("web");
        if candidate.join("index.html").exists() {
            return candidate;
        }
    }
    let exe_web = base_dir().join("web");
    if exe_web.join("index.html").exists() {
        return exe_web;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web")
}
