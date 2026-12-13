//! 本地配置：读取/保存 config.json（与 Python 版字段保持兼容）。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub sec_uid: String,
    pub nickname: String,
    pub avatar_thumb: String,
    pub cookie: String,
    pub is_valid: bool,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            sec_uid: String::new(),
            nickname: String::new(),
            avatar_thumb: String::new(),
            cookie: String::new(),
            is_valid: true,
        }
    }
}

pub fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("douyin_download")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub cookie: String,
    pub current_user_profile: serde_json::Value,
    pub base_dir: String,
    pub download_quality: String,
    pub max_concurrent: u32,
    pub filename_template: String,
    pub folder_name_template: String,
    pub auto_create_folder: bool,
    pub download_live_photo_video: bool,
    pub download_live_photo_image: bool,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub proxy: Option<String>,
    pub ssl_verify: bool,
    pub accounts: Vec<Account>,
    pub current_sec_uid: String,
    pub im_friend_sec_user_ids: Vec<String>,
    pub im_friend_include_all_users: bool,
    pub im_friend_refresh_interval_seconds: u32,
    /// 私信关系签名参数（与 Python 版 `relation_signer` 兼容；通常从 Cookie 解析）。
    pub relation_signer: Option<serde_json::Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cookie: String::new(),
            current_user_profile: serde_json::json!({}),
            base_dir: default_download_dir().to_string_lossy().to_string(),
            download_quality: "auto".into(),
            max_concurrent: 3,
            filename_template: "{title}".into(),
            folder_name_template: "{author}".into(),
            auto_create_folder: true,
            download_live_photo_video: true,
            download_live_photo_image: true,
            proxy: None,
            ssl_verify: true,
            accounts: Vec::new(),
            current_sec_uid: String::new(),
            im_friend_sec_user_ids: Vec::new(),
            im_friend_include_all_users: false,
            im_friend_refresh_interval_seconds: 30,
            relation_signer: None,
        }
    }
}

impl Config {
    /// WebView2 用户数据目录：持久化后 HTTP/GPU 缓存可复用，避免每次启动重建。
    pub fn webview_data_dir() -> PathBuf {
        let dir = Self::path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("webview2_data");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    pub fn path() -> PathBuf {
        // 优先级：可执行文件同级 config.json → 当前工作目录 config.json（开发期）。
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let exe_config = exe_dir.join("config.json");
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

    pub fn load() -> Self {
        let path = Self::path();
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Config>(&text).unwrap_or_default(),
            Err(_) => Config::default(),
        };
        if Self::purge_auth_tickets_enabled() && cfg.sanitize_auth_tickets() {
            cfg.save_best_effort();
        }
        cfg
    }

    /// 是否允许启动时清票：`BD_PURGE_AUTH_TICKETS=1` 才开。
    ///
    /// ★ 2026-12-07：默认关闭。`sanitize_auth_tickets` 会**永久删除** config 里的
    /// `bd_ticket_guard_*` / `bd-web-sign-*`。这些票是登录窗口当场采到的、与
    /// `sessionid` **同批**的凭证；删掉之后如果登录窗没有立刻重新采到（用户已登录、
    /// 不会再打开登录窗），这份 Cookie 就永远缺票，服务端对每个请求都回
    /// `status_code=8 用户未登录` —— 用户看到的就是「登录了连点赞都点不了」。
    ///
    /// 「旧票不能跨批」这条约束的正确落点是 `merge_device_cookies`（唯一把上一批
    /// 配置往新会话里灌的入口），不该在每次启动时对用户数据做破坏性清理。
    fn purge_auth_tickets_enabled() -> bool {
        matches!(std::env::var("BD_PURGE_AUTH_TICKETS").ok().as_deref(), Some("1"))
    }

    /// 启动自愈（2026-12-06）：把混在 Cookie 里的**旧批认证票**清掉。
    ///
    /// 事故现场：`cookie` 里同时有 2026-12-06 22:14 签发的 `sessionid`（60 天）和
    /// 2026-11-29 的 `bd_ticket_guard_server_data`（旧票 `hash.HeANUL…`）。旧票是
    /// 上一版 `merge_device_cookies` 把认证票当「设备 Cookie」从旧配置续传进来的。
    /// 新会话每次带旧票发请求，服务端判重放 → 两分钟内 `profile/self` 变
    /// `status_code=8 用户未登录`，所有写接口（私信 cmd 609/100、点赞、收藏）
    /// 全部 `INVALID_REQUEST` / `KICK`，而用户看到的现象是「登录了还是发不出去」。
    ///
    /// 清掉之后只是「这一批没票」，页面里的 `cryptoSDK` 会重新给一份，`login_probe.js`
    /// 把它写回 `dy_relation_signer`；比带着旧票把会话烧掉安全得多。
    ///
    /// 返回是否发生了改动（改动就该落盘）。
    pub fn sanitize_auth_tickets(&mut self) -> bool {
        if self.cookie.trim().is_empty() {
            return false;
        }
        let mut kept: Vec<&str> = Vec::new();
        let mut dropped: Vec<String> = Vec::new();
        for item in self.cookie.split(';') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            match item.split_once('=') {
                Some((name, _)) if crate::login_api::is_auth_ticket_cookie(name) => {
                    dropped.push(name.trim().to_string());
                }
                Some(_) => kept.push(item),
                None => {}
            }
        }
        if dropped.is_empty() {
            return false;
        }
        dropped.sort();
        dropped.dedup();
        eprintln!(
            "[config] 已清除 {} 项旧批认证票（{}）：旧票配新会话会被服务端判重放并作废登录态",
            dropped.len(),
            dropped.join(",")
        );
        self.cookie = kept.join("; ");
        true
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&Self::path())
    }

    /// 落盘到指定路径（`save` 的可测版本）。
    ///
    /// ★ 2026-12-13 巡检：`save()` 的 `Result` 在 13 个调用点全是 `let _ = cfg.save();`
    /// —— 一次被吞掉的写失败意味着「设置页提示已保存，重启后设置全丢」。
    /// 分开成 `save_to` 是为了能在单测里喂一个必定失败的路径，锁住
    /// 「失败必须变成 Err，不能被吞掉」这条契约。
    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        write_json_atomic(path, &serde_json::to_value(self)?)
    }

    /// 尽力落盘：失败只记日志，不影响当前请求。
    ///
    /// 给「配置只是缓存/可重建」的场景用（IM 好友 ID 缓存、设备 Cookie 补齐）。
    /// 与 `save_or_err_text` 的区别是这里失败不改变返回给用户的结果 ——
    /// 但**至少留下日志**，不能像原来的 `let _ = cfg.save();` 那样彻底静默。
    pub fn save_best_effort(&self) {
        if let Err(err) = self.save_to(&Self::path()) {
            tracing::warn!("config 落盘失败（尽力而为）: {err}");
        }
    }

    /// 落盘，失败时回一句能直接展示给用户的话。
    ///
    /// ★ 2026-12-13 巡检：写操作 handler 里全是 `let _ = cfg.save();`。磁盘满、
    /// 配置文件被别的程序锁住、目录权限变了 —— 任何一种写失败都被吞掉，界面照样
    /// 回 `success:true, "配置已保存"`，用户重启后发现设置全丢（内存里改过、
    /// 磁盘上没改）。返回 `Some(msg)` 表示这次没写成，调用方必须把它当失败上报。
    pub fn save_or_err_text(&self) -> Option<String> {
        let path = Self::path();
        match self.save_to(&path) {
            Ok(()) => None,
            Err(err) => {
                tracing::error!("config 落盘失败（{}）: {err}", path.display());
                Some(format!("配置没能写入磁盘（{}）：{err}", path.display()))
            }
        }
    }

    pub fn cookie_set(&self) -> bool {
        !self.cookie.trim().is_empty()
    }

    /// 配置接口返回给前端的形状（与 Python 版 /api/config 对齐）。
    pub fn to_public_json(&self, app_version: &str) -> serde_json::Value {
        serde_json::json!({
            "cookie_set": self.cookie_set(),
            "download_dir": self.base_dir,
            "download_root": self.base_dir,
            "download_roots": [self.base_dir.clone()],
            "cookie_preview": if self.cookie_set() { format!("{}...", &self.cookie.chars().take(12).collect::<String>()) } else { String::new() },
            "download_quality": self.download_quality,
            "download_live_photo_video": self.download_live_photo_video,
            "download_live_photo_image": self.download_live_photo_image,
            "max_concurrent": self.max_concurrent,
            "proxy": self.proxy,
            "ssl_verify": self.ssl_verify,
            "filename_template": self.filename_template,
            "folder_name_template": self.folder_name_template,
            "auto_create_folder": self.auto_create_folder,
            "im_friend_sec_user_ids": self.im_friend_sec_user_ids,
            "im_friend_include_all_users": self.im_friend_include_all_users,
            "im_friend_refresh_interval_seconds": self.im_friend_refresh_interval_seconds,
            "app_version": app_version,
            "accounts": self.accounts.iter().map(|a| serde_json::json!({
                "sec_uid": a.sec_uid,
                "nickname": a.nickname,
                "avatar_thumb": a.avatar_thumb,
                "is_valid": a.is_valid,
            })).collect::<Vec<_>>(),
            "current_sec_uid": self.current_sec_uid,
        })
    }

    /// 前端 POST /api/config 的部分更新。
    pub fn apply_patch(&mut self, patch: &serde_json::Value) {
        if let Some(v) = patch.get("download_dir").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                self.base_dir = v.to_string();
            }
        }
        if let Some(v) = patch.get("download_quality").and_then(|v| v.as_str()) {
            self.download_quality = v.to_string();
        }
        if let Some(v) = patch.get("max_concurrent").and_then(|v| v.as_u64()) {
            self.max_concurrent = (v as u32).clamp(1, 16);
        }
        if let Some(v) = patch.get("filename_template").and_then(|v| v.as_str()) {
            self.filename_template = v.to_string();
        }
        if let Some(v) = patch.get("folder_name_template").and_then(|v| v.as_str()) {
            self.folder_name_template = v.to_string();
        }
        if let Some(v) = patch.get("auto_create_folder").and_then(|v| v.as_bool()) {
            self.auto_create_folder = v;
        }
        if let Some(v) = patch.get("download_live_photo_video").and_then(|v| v.as_bool()) {
            self.download_live_photo_video = v;
        }
        if let Some(v) = patch.get("download_live_photo_image").and_then(|v| v.as_bool()) {
            self.download_live_photo_image = v;
        }
        if patch.get("proxy").is_some() {
            self.proxy = patch
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        // ★ 2026-12-04 全量 bug 排查：`ssl_verify` 有字段、有默认值、也在
        // `to_public_json` 里对外暴露，但 `apply_patch` 里**没有分支** ——
        // 设置页那个「SSL 证书校验」开关存进去的 `ssl_verify:false` 被静默丢弃，
        // 于是勾掉之后对任何请求都不生效。补上。
        if let Some(v) = patch.get("ssl_verify").and_then(|v| v.as_bool()) {
            self.ssl_verify = v;
        }
        if let Some(v) = patch.get("im_friend_include_all_users").and_then(|v| v.as_bool()) {
            self.im_friend_include_all_users = v;
        }
        if let Some(arr) = patch.get("im_friend_sec_user_ids").and_then(|v| v.as_array()) {
            self.im_friend_sec_user_ids = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(v) = patch
            .get("im_friend_refresh_interval_seconds")
            .and_then(|v| v.as_u64())
        {
            self.im_friend_refresh_interval_seconds = (v as u32).clamp(10, 300);
        }
        if patch.get("relation_signer").is_some() {
            self.relation_signer = patch
                .get("relation_signer")
                .filter(|v| v.is_object())
                .cloned();
        }
    }
}

/// Python 版把 proxy 写成空字符串，这里统一当 None。
fn empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

pub fn write_json_atomic(path: &Path, value: &serde_json::Value) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 落盘成功要真的能读回来（`save_to` 是 `save` 的可测版本）。
    #[test]
    fn save_to_writes_a_reloadable_file() {
        let dir = std::env::temp_dir().join(format!("bd_cfg_save_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        let mut cfg = Config::default();
        cfg.base_dir = r"D:\下载\测试".to_string();
        cfg.max_concurrent = 7;
        cfg.save_to(&path).expect("save_to 必须成功");

        let text = std::fs::read_to_string(&path).expect("文件必须存在");
        let loaded: Config = serde_json::from_str(&text).expect("必须能反序列化");
        assert_eq!(loaded.base_dir, cfg.base_dir);
        assert_eq!(loaded.max_concurrent, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 落盘失败必须变成 Err，不能被 `save()` 的调用点静默吞掉。
    ///
    /// 回归锁（2026-12-13）：13 个调用点原来都是 `let _ = cfg.save();`。
    /// 这里把 path 指到一个**已存在的目录**上：末端的 `rename` 必然失败。
    #[test]
    fn save_to_reports_failure_instead_of_swallowing_it() {
        let dir = std::env::temp_dir().join(format!("bd_cfg_fail_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        // 目标本身是目录 → tmp 文件写好后 rename 到目录上会失败。
        let bad_path = dir.clone();
        let cfg = Config::default();
        assert!(
            cfg.save_to(&bad_path).is_err(),
            "写到目录路径上必须报错，绝不能回 Ok"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
