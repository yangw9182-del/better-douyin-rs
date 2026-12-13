//! 下载任务：任务表、命名规则、文件落盘。
//!
//! 前端拿的是 `/api/tasks` 的轮询结果（浏览器桥没有 Socket.IO 推送），
//! 所以这里只维护内存状态，字段名对齐 Python 版 task_routes 的序列化形状。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Pending,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Downloading => "downloading",
            TaskStatus::Paused => "paused",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

/// 一个下载任务。单个作品一个任务；批量下载把多个作品塞进同一任务里顺序跑。
pub struct Task {
    pub id: String,
    pub title: String,
    pub filename: String,
    pub status: TaskStatus,
    pub progress: f64,
    pub total_files: u32,
    pub completed_files: u32,
    pub failed_files: u32,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub save_path: String,
    pub aweme_id: String,
    pub author: String,
    pub media_type: String,
    pub is_batch: bool,
    pub error_message: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub paused: Arc<AtomicBool>,
    pub cancelled: Arc<AtomicBool>,
}

impl Task {
    pub fn new(id: String, title: String, save_path: String) -> Self {
        Self {
            id,
            filename: title.clone(),
            title,
            status: TaskStatus::Pending,
            progress: 0.0,
            total_files: 1,
            completed_files: 0,
            failed_files: 0,
            total_bytes: 0,
            downloaded_bytes: 0,
            save_path,
            aweme_id: String::new(),
            author: String::new(),
            media_type: "video".into(),
            is_batch: false,
            error_message: String::new(),
            start_ms: now_ms(),
            end_ms: 0,
            paused: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "task_id": self.id,
            "title": self.title,
            "filename": self.filename,
            "display_name": self.title,
            "status": self.status.as_str(),
            "progress": self.progress,
            "overall_progress": self.progress,
            "total_files": self.total_files,
            "total_videos": if self.is_batch { Value::from(self.total_files) } else { Value::Null },
            "completed_files": self.completed_files,
            "processed": self.completed_files,
            "failed_files": self.failed_files,
            // ★ 2026-12-14 巡检：前端 `tf()`（`web/assets/index-B4PgFG0T.js`）读的是
            //   `t.failed != null ? t.failed : t.failed_count`
            // 和 `t.error_msg`，而这里只发 `failed_files` / `error_message`。
            // 于是「失败 N」那个橙色小标签**永远不显示**（值恒 undefined），
            // 批量任务里失败的个数对用户完全不可见。两个别名是给前端的契约字段，
            // 老名字保留给别处的消费方。
            "failed": self.failed_files,
            "failed_count": self.failed_files,
            "error_msg": self.error_message.clone(),
            "file_index": (self.completed_files + 1).min(self.total_files.max(1)),
            "file_total": self.total_files,
            "total_size": self.total_bytes,
            "downloaded_size": self.downloaded_bytes,
            "save_path": self.save_path,
            "aweme_id": self.aweme_id,
            "author": self.author,
            "media_type": self.media_type,
            "isBatch": self.is_batch,
            "error": if self.error_message.is_empty() { Value::Null } else { Value::from(self.error_message.clone()) },
            "error_message": self.error_message,
            "start_time": self.start_ms,
            "end_time": if self.end_ms > 0 { Value::from(self.end_ms) } else { Value::Null },
        })
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 批量任务收尾时给前端的状态。
///
/// ★ 2026-12-14 巡检：这条判定原来内联在 `download_api::batch_download` 里，
/// 三个分支的取舍是刻意的，抽出来是为了能用单测锁住：
///
/// - **取消优先**：用户按了取消，即使已经下好几个也不能报 `completed`，
///   否则界面会把它画成绿色「完成」，用户以为没下完的也下完了；
/// - **一个都没成功 → `failed`**：`succeeded == 0` 时没有任何可打开的文件，
///   报 `completed` 会让「打开位置」指向一个不存在的路径；
/// - **部分成功 → 仍然 `completed`**：下到 7/10 个不该整批判成失败（否则
///   `downloads-view` 会把它归进「错误」桶、藏起那 7 个已下载的文件、逼用户
///   整批重下）。失败的个数由 `failed_files` / `failed` / `failed_count`
///   单独带出去，界面上是「完成 + 失败 N」的橙色小标签。
pub fn batch_final_status(cancelled: bool, succeeded: u32) -> TaskStatus {
    if cancelled {
        TaskStatus::Cancelled
    } else if succeeded == 0 {
        // 一个都不可用（含「循环一次没跑」这种 `total == 0` 的退化情形）：
        // 没有文件落地，就别报成功。
        TaskStatus::Failed
    } else {
        TaskStatus::Completed
    }
}

/// 批量任务进度百分比。`total == 0` 时返回 0.0，避免 `0/0` 算出 NaN
/// 再被 `serde_json` 序列化成 `null` 让前端进度条直接消失。
pub fn batch_progress(processed: u32, total: u32) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (processed as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
}

#[derive(Default)]
pub struct DownloadManager {
    tasks: RwLock<BTreeMap<String, Arc<RwLock<Task>>>>,
}

impl DownloadManager {
    pub async fn insert(&self, task: Task) -> Arc<RwLock<Task>> {
        let id = task.id.clone();
        let handle = Arc::new(RwLock::new(task));
        self.tasks.write().await.insert(id, handle.clone());
        handle
    }

    pub async fn list(&self) -> Vec<Value> {
        let handles: Vec<Arc<RwLock<Task>>> = {
            let guard = self.tasks.read().await;
            guard.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            out.push(handle.read().await.to_json());
        }
        out.sort_by(|a, b| {
            let ta = a.get("start_time").and_then(|v| v.as_i64()).unwrap_or(0);
            let tb = b.get("start_time").and_then(|v| v.as_i64()).unwrap_or(0);
            tb.cmp(&ta)
        });
        out
    }

    pub async fn get(&self, id: &str) -> Option<Arc<RwLock<Task>>> {
        self.tasks.read().await.get(id).cloned()
    }

    pub async fn remove(&self, id: &str) -> bool {
        self.tasks.write().await.remove(id).is_some()
    }

    /// 保留最近的 200 条已完成/失败记录，避免无限增长。
    pub async fn prune(&self) {
        let finished: Vec<(String, i64)> = {
            let guard = self.tasks.read().await;
            let handles: Vec<(String, Arc<RwLock<Task>>)> =
                guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            drop(guard);
            let mut items = Vec::new();
            for (id, handle) in handles {
                let task = handle.read().await;
                if matches!(
                    task.status,
                    TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
                ) {
                    items.push((id, task.end_ms));
                }
            }
            items
        };
        if finished.len() <= 200 {
            return;
        }
        let mut sorted = finished;
        sorted.sort_by_key(|(_, end)| *end);
        let drop_count = sorted.len() - 200;
        let mut guard = self.tasks.write().await;
        for (id, _) in sorted.into_iter().take(drop_count) {
            guard.remove(&id);
        }
    }
}

pub fn new_task_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let suffix: String = (0..8)
        .map(|_| {
            let n: u8 = rng.gen_range(0..16);
            format!("{:x}", n)
        })
        .collect();
    format!("{}-{}", Local::now().format("%Y%m%d%H%M%S"), suffix)
}

// ---------------------------------------------------------------------------
// 命名规则
// ---------------------------------------------------------------------------

/// 模板字段，对齐 Python 版 filename_builder.template_fields。
pub fn template_fields(
    desc: &str,
    aweme_id: &str,
    author: &str,
    media_type: &str,
    create_time: i64,
) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    fields.insert("title".into(), collapse_ws(desc));
    fields.insert("aweme_id".into(), aweme_id.trim().to_string());
    fields.insert("author".into(), collapse_ws(author));
    fields.insert("media_type".into(), media_type.trim().to_string());

    let mut date = String::new();
    let mut time = String::new();
    if let Some(ts) = normalize_timestamp(create_time) {
        if let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) {
            let local = dt.with_timezone(&Local);
            date = local.format("%Y%m%d").to_string();
            time = local.format("%Y%m%d_%H%M%S").to_string();
        }
    }
    fields.insert("date".into(), date);
    fields.insert("time".into(), time);
    fields
}

fn collapse_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_timestamp(value: i64) -> Option<i64> {
    if value <= 0 {
        return None;
    }
    // 抖音给的是秒；超过 1e12 的按毫秒处理。
    Some(if value > 1_000_000_000_000 { value / 1000 } else { value })
}

pub fn render_template(
    template: &str,
    fields: &BTreeMap<String, String>,
    fallback: &str,
) -> String {
    let text = if template.trim().is_empty() {
        fallback
    } else {
        template.trim()
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        match tail.find('}') {
            Some(end) => {
                let key = &tail[..end];
                match fields.get(key) {
                    Some(value) => out.push_str(value),
                    None => {
                        out.push('{');
                        out.push_str(key);
                        out.push('}');
                    }
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 去掉 Windows 不允许的字符，并压缩空白。
pub fn sanitize_component(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let collapsed = collapse_ws(&cleaned);
    let trimmed = collapsed.trim_matches(|c: char| c == ' ' || c == '.' || c == '_');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 截断到 120 字符 / 180 字节（Windows 整路径限 260，留余量）。
pub fn truncate_component(value: &str, fallback: &str) -> String {
    let mut out: String = value.chars().take(120).collect();
    while out.len() > 180 {
        out.pop();
    }
    let trimmed = out.trim_end_matches(|c: char| c == ' ' || c == '.' || c == '_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 依据配置模板算出最终保存路径。
pub fn resolve_save_path(
    config: &Config,
    payload: &Value,
    media_type: &str,
    index: usize,
    total: usize,
) -> PathBuf {
    let desc = payload.get("desc").and_then(|v| v.as_str()).unwrap_or("");
    let aweme_id = payload
        .get("aweme_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let author = payload
        .get("author_name")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("author")
                .and_then(|a| a.get("nickname"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("未知作者");
    let create_time = payload
        .get("create_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let fields = template_fields(desc, aweme_id, author, media_type, create_time);
    let title_fallback = if desc.trim().is_empty() {
        aweme_id.to_string()
    } else {
        desc.to_string()
    };
    let filename = truncate_component(
        &sanitize_component(
            &render_template(&config.filename_template, &fields, "{title}"),
            &title_fallback,
        ),
        "无标题",
    );

    let root = if config.base_dir.trim().is_empty() {
        crate::config::default_download_dir()
    } else {
        PathBuf::from(&config.base_dir)
    };

    let mut dir = root;
    if config.auto_create_folder {
        let folder = truncate_component(
            &sanitize_component(
                &render_template(&config.folder_name_template, &fields, "{author}"),
                author,
            ),
            author,
        );
        dir = dir.join(folder);
    }

    let extension = if media_type == "image" { "jpg" } else { "mp4" };
    // 批量下载时同一 desc 可能重名，追加序号。
    let stem = if total > 1 {
        format!("{}_{:02}", filename, index + 1)
    } else {
        filename
    };
    unique_path(dir.join(format!("{}.{}", stem, extension)))
}

/// 撞名时追加 `_1`、`_2`…
fn unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for index in 1..1000 {
        let candidate = parent.join(format!("{}_{}.{}", stem, index, ext));
        if !candidate.exists() {
            return candidate;
        }
    }
    path
}

// ---------------------------------------------------------------------------
// 下载执行
// ---------------------------------------------------------------------------

/// 按设置页「下载质量」挑地址；`auto`/`highest`/图片走原逻辑，其余档位
/// 在 `video.bit_rate[]` 里按上限重挑（见 `format::select_video_url_for_quality`）。
pub fn pick_media_url_for_quality(payload: &Value, wanted: &str, quality: &str) -> String {
    let q = quality.trim().to_ascii_lowercase();
    let by_quality = wants_quality_tier(&q);
    if wanted != "image" && by_quality {
        if let Some(video) = payload.get("video") {
            let url = crate::format::select_video_url_for_quality(video, &q);
            if !url.is_empty() {
                return url;
            }
        }
    }
    pick_media_url(payload, wanted)
}

/// 这个档位是否需要按 `bit_rate[]` 重挑（`auto`/`highest` 沿用原选流结果）。
fn wants_quality_tier(quality: &str) -> bool {
    matches!(
        quality,
        "h264" | "4k" | "2k" | "1080p" | "720p" | "480p" | "smallest"
    )
}

/// 挑一个可下载地址：优先 media_urls 里明确标 type 的，否则退回 video 字段。
pub fn pick_media_url(payload: &Value, wanted: &str) -> String {
    if let Some(list) = payload.get("media_urls").and_then(|v| v.as_array()) {
        for item in list {
            let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if url.is_empty() {
                continue;
            }
            if wanted == "image" && kind == "image" {
                return url.to_string();
            }
            if wanted == "video" && kind != "image" {
                return url.to_string();
            }
        }
        for item in list {
            if let Some(url) = item.get("url").and_then(|v| v.as_str()) {
                if !url.is_empty() {
                    return url.to_string();
                }
            }
        }
    }
    if let Some(video) = payload.get("video") {
        let key = if wanted == "image" { "cover" } else { "play_addr" };
        if let Some(node) = video.get(key) {
            let url = crate::format::first_url(node);
            if !url.is_empty() {
                return url;
            }
        }
    }
    if wanted == "image" {
        return payload
            .get("cover_url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    }
    String::new()
}

/// 流式下载一个文件，边下边更新任务进度；支持暂停与取消。
pub async fn download_to_file(
    http: &reqwest::Client,
    url: &str,
    target: &Path,
    task: &Arc<RwLock<Task>>,
    referer: &str,
    on_chunk: impl Fn(u64) + Send,
) -> anyhow::Result<u64> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    // ★ 2026-12-04：断点续传重试。以前一次网络抖动（`error decoding response body`、
    // `connection reset`）就把整个任务判 failed，用户得手动重下。现在最多试 3 轮，
    // 每轮从已写入的字节数用 `Range: bytes=<written>-` 续上；只有服务端明确不支持
    // Range（回 200 而不是 206）时才从头重来。
    let mut written: u64 = 0;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
        }
        // 每轮重新检查取消/暂停，避免在重试里绕过用户操作。
        {
            let guard = task.read().await;
            if guard.cancelled.load(Ordering::Relaxed) {
                let _ = tokio::fs::remove_file(target).await;
                anyhow::bail!("cancelled");
            }
        }
        match download_once(http, url, target, task, referer, written, &on_chunk).await {
            Ok(rest) => {
                // `download_once` 已把「起始偏移 + 本轮字节」写进任务进度，
                // 直接取它，避免续传轮次把偏移漏加一次。
                written = task.read().await.downloaded_bytes;
                let _ = rest;
                return Ok(written);
            }
            Err(err) => {
                let msg = err.to_string();
                if msg == "cancelled" {
                    anyhow::bail!("cancelled");
                }
                // 重试前把已写入的字节数同步给任务进度，下一轮从这儿续。
                let guard = task.read().await;
                written = guard.downloaded_bytes;
                drop(guard);
                last_err = Some(err);
            }
        }
    }
    match last_err {
        Some(err) => Err(err),
        None => Ok(written),
    }
}

/// 单轮传输。`start_offset > 0` 时带 `Range` 续传并追加写。
/// 返回本轮写入的字节数。服务端忽略 Range（回 200）时已从头重写整个文件，
/// 调用方把 `written` 当成「本轮字节数」即可。
async fn download_once(
    http: &reqwest::Client,
    url: &str,
    target: &Path,
    task: &Arc<RwLock<Task>>,
    referer: &str,
    start_offset: u64,
    on_chunk: &impl Fn(u64),
) -> anyhow::Result<u64> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let mut request = http
        .get(url)
        .header(reqwest::header::REFERER, referer)
        .header(reqwest::header::USER_AGENT, crate::http::UA)
        // ★ 下载是「字节原样写盘」，绝不能要压缩体：不显式要 identity 时
        // reqwest 会协商 gzip/br，一旦 CDN 的压缩流被截断或与 content-length
        // 对不上就报 `error decoding response body`（实测 3 次里偶发 1 次），
        // 而下载内容本身没坏 —— 是解压层把整个任务判成失败。
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    if start_offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={start_offset}-"));
    }
    let response = request.send().await?;
    let status = response.status();
    if !status.is_success() && status.as_u16() != 206 {
        anyhow::bail!("HTTP {status}");
    }
    let resumed = status.as_u16() == 206 && start_offset > 0;
    let mut file = if resumed {
        use tokio::io::AsyncSeekExt;
        // ★ 必须用「只写 + seek + set_len」，**不能用 `append(true)`**：
        // Windows 的 `FILE_APPEND_DATA` 与 Linux 的 `O_APPEND` 都会忽略 seek，
        // 写入永远落在文件末尾。上一轮失败时文件里可能已多写了最多 300ms 的字节
        // （进度每 300ms 才落一次），若用 append 续传就会把这些字节再写一遍，
        // 得到一个「中间重复一段」的坏文件。先截断到续传点再写，才是真的续传。
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .open(target)
            .await?;
        f.set_len(start_offset).await?;
        f.seek(std::io::SeekFrom::Start(start_offset)).await?;
        f
    } else {
        tokio::fs::File::create(target).await?
    };
    let mut stream = response.bytes_stream();
    let mut round_bytes: u64 = 0;
    let mut last_flush = Instant::now();
    while let Some(chunk) = stream.next().await {
        let (cancelled, paused) = {
            let guard = task.read().await;
            (
                guard.cancelled.load(Ordering::Relaxed),
                guard.paused.load(Ordering::Relaxed),
            )
        };
        if cancelled {
            let _ = file.flush().await;
            drop(file);
            let _ = tokio::fs::remove_file(target).await;
            anyhow::bail!("cancelled");
        }
        if paused {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let guard = task.read().await;
                if guard.cancelled.load(Ordering::Relaxed) {
                    drop(guard);
                    let _ = file.flush().await;
                    drop(file);
                    let _ = tokio::fs::remove_file(target).await;
                    anyhow::bail!("cancelled");
                }
                if !guard.paused.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        round_bytes += chunk.len() as u64;
        on_chunk(chunk.len() as u64);
        // 每 300ms 落一次进度，避免高频写锁。
        if last_flush.elapsed() >= Duration::from_millis(300) {
            let mut guard = task.write().await;
            guard.downloaded_bytes = start_offset + round_bytes;
            last_flush = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);
    {
        let mut guard = task.write().await;
        guard.downloaded_bytes = start_offset + round_bytes;
    }
    Ok(round_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 批量收尾判定：取消优先、零成功必须失败、部分成功仍算完成（靠
    /// `failed` 字段单独带失败数）。
    ///
    /// 回归锁（2026-12-14）：这段判定以前内联在 `download_api::batch_download`，
    /// 而「挑不到媒体地址」的分支既不记 `failed_files` 也不推进进度 —— 10 个
    /// 作品里 9 个挑不到地址、1 个成功，任务照样报 `completed` 且失败数为 0。
    #[test]
    fn batch_final_status_is_cancelled_first_then_failed_when_nothing_landed() {
        assert_eq!(
            batch_final_status(true, 5),
            TaskStatus::Cancelled,
            "用户按了取消，下了 5 个也只能报取消"
        );
        assert_eq!(
            batch_final_status(false, 0),
            TaskStatus::Failed,
            "一个都没落地，不能报成功"
        );
        assert_eq!(
            batch_final_status(false, 3),
            TaskStatus::Completed,
            "部分成功仍算完成，失败数走 failed 字段"
        );
    }

    /// `total == 0` 不能算出 NaN —— `serde_json` 会把 NaN 序列化成 `null`，
    /// 前端 `rf()` 就退回按 `processed/total` 重算，进度条直接消失。
    #[test]
    fn batch_progress_never_nan() {
        assert_eq!(batch_progress(0, 0), 0.0);
        assert_eq!(batch_progress(3, 10), 30.0);
        assert_eq!(batch_progress(10, 10), 100.0);
        assert_eq!(batch_progress(11, 10), 100.0, "越界要夹紧");
        assert!(batch_progress(1, 3).is_finite());
    }

    /// 前端 `tf()` 读 `t.failed ?? t.failed_count` 与 `t.error_msg`，
    /// `failed_files` 这个老名字它根本不看。少了别名 → 「失败 N」标签永不显示。
    #[test]
    fn task_json_carries_the_field_names_the_frontend_reads() {
        let mut task = Task::new("id".into(), "标题".into(), "C:/tmp".into());
        task.is_batch = true;
        task.total_files = 4;
        task.completed_files = 3;
        task.failed_files = 1;
        task.error_message = "HTTP 403".into();
        let out = task.to_json();
        assert_eq!(out.get("failed").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(out.get("failed_count").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(
            out.get("error_msg").and_then(|v| v.as_str()),
            Some("HTTP 403")
        );
        // 老名字保留，别处消费方还在用。
        assert_eq!(out.get("failed_files").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(
            out.get("error_message").and_then(|v| v.as_str()),
            Some("HTTP 403")
        );
        assert_eq!(out.get("status").and_then(|v| v.as_str()), Some("pending"));
    }

    /// 没有失败时，`error_msg` 必须是空串而不是 `null`：前端做 `.trim()`，
    /// `null.trim()` 会抛 TypeError 把整个任务卡片渲染炸掉。
    #[test]
    fn empty_error_message_is_an_empty_string_not_null() {
        let task = Task::new("id".into(), "标题".into(), "C:/tmp".into());
        let out = task.to_json();
        assert_eq!(out.get("error_msg").and_then(|v| v.as_str()), Some(""));
        assert_eq!(out.get("failed").and_then(|v| v.as_u64()), Some(0));
    }

    #[test]
    fn render_replaces_known_tokens() {
        let mut fields = BTreeMap::new();
        fields.insert("title".to_string(), "标题".to_string());
        fields.insert("author".to_string(), "作者".to_string());
        assert_eq!(
            render_template("{author}/{title}_{aweme_id}", &fields, "x"),
            "作者/标题_{aweme_id}"
        );
    }

    #[test]
    fn sanitize_strips_illegal_chars() {
        assert_eq!(sanitize_component("a/b:c*d", "fallback"), "a_b_c_d");
        assert_eq!(sanitize_component("   ", "fallback"), "fallback");
        assert_eq!(sanitize_component("..", "fallback"), "fallback");
    }

    /// 续传必须真的「从断点接着写」，不能变成追加。
    /// 回归的是一个真实踩过的坑：早先用 `append(true)` 打开文件，
    /// Windows 的 `FILE_APPEND_DATA` 会让 `seek` 失效，续传等于把
    /// 上一轮残留的尾巴再写一遍，得到中间重复一段的坏文件。
    #[tokio::test]
    async fn resume_truncates_to_offset_before_writing() {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("bd_resume_{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("resume.mp4");
        // 模拟「上一轮写到 100 字节，但进度只记到 50 字节」的中间态。
        let mut f = tokio::fs::File::create(&target).await.unwrap();
        f.write_all(&vec![0xAAu8; 100]).await.unwrap();
        drop(f);

        let start_offset = 50u64;
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .await
            .unwrap();
        f.set_len(start_offset).await.unwrap();
        f.seek(std::io::SeekFrom::Start(start_offset)).await.unwrap();
        f.write_all(&vec![0xBBu8; 60]).await.unwrap();
        f.flush().await.unwrap();
        drop(f);

        let got = tokio::fs::read(&target).await.unwrap();
        assert_eq!(got.len(), 110, "续传后总长应是 50 + 60，不是 100 + 60");
        assert_eq!(&got[..50], &vec![0xAAu8; 50][..]);
        assert_eq!(&got[50..], &vec![0xBBu8; 60][..]);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn pick_media_url_prefers_matching_type() {
        let payload = json!({
            "media_urls": [
                {"type": "image", "url": "https://x/img.jpg"},
                {"type": "video", "url": "https://x/vid.mp4"}
            ]
        });
        assert_eq!(pick_media_url(&payload, "video"), "https://x/vid.mp4");
        assert_eq!(pick_media_url(&payload, "image"), "https://x/img.jpg");
    }

    fn tiered_payload() -> Value {
        json!({
            "media_type": "video",
            "media_urls": [{"type": "video", "url": "https://x/highest.mp4"}],
            "video": {
                // 真实结构：`res_enum` 是档位标签，横屏时 height 等于它，
                // 竖屏时 height 是长边（720p 竖屏 height=1280）。
                "bit_rate": [
                    {"is_h265": 0, "format": "mp4", "bit_rate": 900000,
                     "play_addr": {"height": 1080, "width": 1920, "res_enum": 1080,
                                   "url_list": ["https://x/1080.mp4"]}},
                    {"is_h265": 0, "format": "mp4", "bit_rate": 400000,
                     "play_addr": {"height": 1280, "width": 720, "res_enum": 720,
                                   "url_list": ["https://x/720.mp4"]}},
                    {"is_h265": 0, "format": "mp4", "bit_rate": 150000,
                     "play_addr": {"height": 1024, "width": 576, "res_enum": 540,
                                   "url_list": ["https://x/480.mp4"]}}
                ]
            }
        })
    }

    #[test]
    fn quality_tier_caps_height() {
        let p = tiered_payload();
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "1080p"),
            "https://x/1080.mp4"
        );
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "720p"),
            "https://x/720.mp4"
        );
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "480p"),
            "https://x/480.mp4"
        );
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "smallest"),
            "https://x/480.mp4"
        );
        // 档位比所有可用档都高 → 退回最高可用，而不是空地址。
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "4k"),
            "https://x/1080.mp4"
        );
    }

    #[test]
    fn quality_auto_keeps_original_pick() {
        let p = tiered_payload();
        assert_eq!(
            pick_media_url_for_quality(&p, "video", "auto"),
            "https://x/highest.mp4"
        );
        assert_eq!(
            pick_media_url_for_quality(&p, "video", ""),
            "https://x/highest.mp4"
        );
        // 图片永远走原逻辑，不受视频档位影响。
        let img = json!({
            "media_urls": [{"type": "image", "url": "https://x/img.jpg"}],
            "video": {"bit_rate": []}
        });
        assert_eq!(
            pick_media_url_for_quality(&img, "image", "720p"),
            "https://x/img.jpg"
        );
    }
}
