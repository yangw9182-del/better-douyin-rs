//! 本地「观看进度库」——合集进度 / 单条视频进度 / 播放历史。
//!
//! ## 为什么不是数据库（sqlite / sled）
//! `Cargo.toml` 里没有 `rusqlite` / `sled`，本轮约束是**不加需要联网下载的
//! crate**。而这里的真实数据规模是「一个人在本机看过的片子」：几百到几千条，
//! 单条字段不到 10 个。JSON 全量序列化 2000 条约 400KB、实测 <5ms；
//! 常驻内存是一个 `HashMap`，读取是 O(1) 内存查表，**比 sqlite 起连接、
//! 比 sled 开 LSM 更省**（sqlite 常驻还要几 MB page cache）。
//! 所以：**内存索引 + 去抖落盘 JSON + 原子写**。
//!
//! ## 与网页版隔离
//! 文件名 `bd_local_watch_v1.json`（`bd_` 前缀 + 独立文件名），落在应用数据
//! 目录（与 `config.json` 同级），**不碰任何 WebView2 站点存储 / localStorage**，
//! 网页版抖音的数据与它互不可见。
//!
//! ## 落盘策略（三条硬约束）
//! 1. **去抖**：内存立即更新，磁盘由后台线程按 `FLUSH_DEBOUNCE`(=5s) 合并落盘；
//!    5 秒内的多次更新只写一次。`FLUSH_TICK`(=1s) 检查一次，所以最坏延迟
//!    约 6 秒 < 10 秒上限。
//! 2. **原子写**：先写 `*.json.tmp` 再 `rename`（Windows 的 `MoveFileEx`
//!    带替换语义），崩溃时最多丢最后一次增量，不会得到半截损坏的 JSON。
//! 3. **上限淘汰**：超过 `MAX_ENTRIES`(=2000) 条时按 `updated_at` 淘汰最旧，
//!    文件不会无限膨胀。
//!
//! 进程退出前 `flush_now()`（`main.rs` 在窗口关闭后调用）补一次落盘。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::SharedState;

/// 落盘文件名：`bd_` 前缀 + `local` 语义，明确区分于网页版数据。
const FILE_NAME: &str = "bd_local_watch_v1.json";

/// 文件版本号：将来改结构时可以靠它做迁移。
const FILE_VERSION: u32 = 1;

/// 单文件最大条目数（超出按 `updated_at` 淘汰最旧）。
const MAX_ENTRIES: usize = 2000;

/// 去抖窗口：距上次落盘不足这个时间就继续攒着。
const FLUSH_DEBOUNCE: Duration = Duration::from_secs(5);

/// 后台检查间隔：最坏落盘延迟 ≈ TICK + DEBOUNCE。
const FLUSH_TICK: Duration = Duration::from_secs(1);

/// 一条记录。几种 `kind` 共用同一个结构（字段精简，序列化快）：
/// - `mix`：合集进度，`id` = mix_id，`index` = 看到第几集，`aweme_id` = 那一集
/// - `mixep`：★逐集进度，`id` = `mix_id|aweme_id`（分隔符 `|`），`index` = 集下标(0 基)
/// - `video`：单条视频进度，`id` = aweme_id
/// - `history`：播放历史，`id` = aweme_id，同一 id 只留最新一条
///
/// `mixep` 是给「合集播放历史面板」用的：抖音官方的合集进度只有一个「当前第 N 集」，
/// 你在推荐流里刷到第 6 集就会把它冲掉，于是第 3 集看了一半这件事永久丢失。
/// 逐集记一条才能真正回答「哪些看完了、哪一集停在 50%」。
/// 体积代价：一条约 120 字节（title/cover 留空），40 集的合集 ≈ 5KB，
/// 和已有 2000 条上限、5 秒去抖批量落盘完全在一个量级，不需要新存储引擎。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchEntry {
    /// "mix" | "video" | "history"
    pub kind: String,
    /// mix_id 或 aweme_id
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cover: String,
    /// 合集里的第几集（0 基）；非合集为 0
    #[serde(default)]
    pub index: i64,
    /// 当前正在看的这一条 aweme_id（合集进度用它做续播定位）
    #[serde(default)]
    pub aweme_id: String,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub duration_ms: i64,
    /// 毫秒时间戳：淘汰排序 / 「上次看到」判断都靠它
    pub updated_at: i64,
}

impl WatchEntry {
    fn key(&self) -> String {
        key_of(&self.kind, &self.id)
    }
}

fn key_of(kind: &str, id: &str) -> String {
    // \u{1} 不可能出现在 kind / id 里，作为分隔符不会误合并。
    format!("{kind}\u{1}{id}")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 磁盘文件形状：`{"v":1,"t":<ms>,"entries":[...]}`
#[derive(Serialize, Deserialize)]
struct FileShape {
    #[serde(default)]
    v: u32,
    #[serde(default)]
    t: i64,
    #[serde(default)]
    entries: Vec<WatchEntry>,
}

struct Inner {
    map: HashMap<String, WatchEntry>,
    /// 每次变更 +1；落盘后把 `flushed_seq` 追平，两者不等即「有脏数据」。
    seq: u64,
    flushed_seq: u64,
    last_flush: Instant,
    loaded: bool,
}

impl Inner {
    fn dirty(&self) -> bool {
        self.seq != self.flushed_seq
    }
}

static STORE: OnceLock<Mutex<Inner>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

fn file_path() -> PathBuf {
    // 与 config.json 同目录（可执行文件同级，开发期回退到 CWD）——即「应用数据目录」。
    crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(FILE_NAME)
}

fn store() -> &'static Mutex<Inner> {
    STORE.get_or_init(|| {
        Mutex::new(Inner {
            map: HashMap::new(),
            seq: 0,
            flushed_seq: 0,
            // 起点回拨一个去抖窗口：首次有脏数据时立刻可写。
            last_flush: Instant::now() - FLUSH_DEBOUNCE * 2,
            loaded: false,
        })
    })
}

/// 首次访问时把磁盘内容读进内存。读失败（首次运行 / 文件损坏）当作空库，
/// **绝不因为读失败而覆盖已有文件**：只有真正发生写入才会落盘。
fn ensure_loaded(inner: &mut Inner) {
    if inner.loaded {
        return;
    }
    inner.loaded = true;
    let path = file_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    match serde_json::from_str::<FileShape>(&text) {
        Ok(shape) => {
            inner.map.reserve(shape.entries.len());
            for entry in shape.entries {
                if entry.id.is_empty() || entry.kind.is_empty() {
                    continue;
                }
                let key = entry.key();
                // 同一 key 重复时保留 updated_at 更新的那条。
                match inner.map.get(&key) {
                    Some(old) if old.updated_at >= entry.updated_at => {}
                    _ => {
                        inner.map.insert(key, entry);
                    }
                }
            }
        }
        Err(err) => {
            // 损坏文件另存一份，别把用户数据直接丢掉。
            let backup = path.with_extension(format!("json.corrupt.{}", now_ms()));
            let _ = std::fs::rename(&path, &backup);
            tracing::warn!("watch_store: 解析 {FILE_NAME} 失败（{err}），已另存为 {backup:?}");
        }
    }
}

/// upsert 一条记录（内存立即生效，落盘去抖）。
pub fn upsert(mut entry: WatchEntry) -> WatchEntry {
    if entry.updated_at <= 0 {
        entry.updated_at = now_ms();
    }
    let key = entry.key();
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard);
    guard.map.insert(key, entry.clone());
    guard.seq += 1;
    evict_if_needed(&mut guard);
    entry
}

/// 超过上限时按 `updated_at` 淘汰最旧的一批。
fn evict_if_needed(inner: &mut Inner) {
    if inner.map.len() <= MAX_ENTRIES {
        return;
    }
    let overflow = inner.map.len() - MAX_ENTRIES;
    let mut keys: Vec<(String, i64)> = inner
        .map
        .iter()
        .map(|(k, v)| (k.clone(), v.updated_at))
        .collect();
    keys.sort_by_key(|(_, ts)| *ts);
    for (key, _) in keys.into_iter().take(overflow) {
        inner.map.remove(&key);
    }
}

/// 删除一条：`kind` 为空时按 id 跨类别删除。
pub fn remove_entry(kind: &str, id: &str) -> usize {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard);
    let mut removed = 0usize;
    if kind.is_empty() {
        for k in ["mix", "video", "history"] {
            if guard.map.remove(&key_of(k, id)).is_some() {
                removed += 1;
            }
        }
    } else if guard.map.remove(&key_of(kind, id)).is_some() {
        removed = 1;
    }
    // 删合集（或按 id 跨类删）时，把它名下的逐集进度一并带走，
    // 否则 `mixep` 行会变成没有父级的孤儿，永远没人再读它。
    if kind.is_empty() || kind == "mix" {
        let prefix = format!("mixep\u{1}{id}|");
        let before = guard.map.len();
        guard.map.retain(|k, _| !k.starts_with(&prefix));
        removed += before - guard.map.len();
    }
    if removed > 0 {
        guard.seq += 1;
    }
    removed
}

/// 清空：`kind` 为空时清掉全部三类。
///
/// ★ 2026-12-13：**清空之前先把现有文件另存一份**。
/// 起因是一次真实的误删：`POST /api/local/watch/clear` 带空 body
/// （`kind` 缺省 = 清空全部）把 1259 条播放记录（合集进度 / 逐集进度 /
/// 历史）一次性抹掉，而 `write_atomic` 直接覆盖同名文件，磁盘上连一份
/// 可恢复的中间态都没留下 —— 事后 WinFR 在整盘上也没找到可恢复的副本。
/// 「清空」本身是用户主动操作，不该被禁止；但它必须是**可后悔**的。
/// 返回（删掉几条，备份文件路径）。
///
/// `removed == 0` 时不动磁盘、也不产生备份文件，路径为 `None`——这样
/// 前端对空库重复点「清空」不会刷出一堆空备份。
pub fn clear(kind: &str) -> (usize, Option<PathBuf>) {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard);
    let targets: Vec<WatchEntry> = select_for_clear(&guard.map, kind)
        .into_iter()
        .cloned()
        .collect();
    if targets.is_empty() {
        return (0, None);
    }
    let backup = backup_before_clear(&targets, kind);
    if kind.is_empty() {
        guard.map.clear();
    } else {
        guard.map.retain(|_, v| v.kind != kind);
        if kind == "mix" {
            guard.map.retain(|_, v| v.kind != "mixep");
        }
    }
    let removed = targets.len();
    guard.seq += 1;
    (removed, backup)
}

/// 算出 `clear(kind)` 会动到哪些条目。抽成纯函数是为了能在单测里直接跑，
/// 不必碰真实数据目录（`clear` 会走全局单例 + 真文件）。
fn select_for_clear<'a>(map: &'a HashMap<String, WatchEntry>, kind: &str) -> Vec<&'a WatchEntry> {
    map.values()
        .filter(|v| {
            if kind.is_empty() {
                true
            } else if kind == "mix" {
                // 清合集顺带清空它的逐集进度（见 `remove_entry` 的说明）。
                v.kind == "mix" || v.kind == "mixep"
            } else {
                v.kind == kind
            }
        })
        .collect()
}

/// 把即将被清掉的条目录成一个可回灌的备份文件：
/// `<数据目录>/bd_local_watch_v1.json.cleared.<毫秒>.<kind|all>`。
///
/// 格式与主文件完全一致（`{"v":1,"t":…,"entries":[…]}`），所以恢复时
/// 直接改名回 `bd_local_watch_v1.json` 即可，不需要额外工具。
/// 写失败只记日志、**不阻断清空**：清空是用户点了确认的操作，不能因为
/// 备份失败就装作没清。返回实际写成的路径（失败为 `None`）。
fn backup_before_clear(entries: &[WatchEntry], kind: &str) -> Option<PathBuf> {
    let path = file_path();
    let suffix = if kind.is_empty() { "all" } else { kind };
    let backup = path.with_extension(format!("json.cleared.{}.{}", now_ms(), suffix));
    let shape = FileShape {
        v: FILE_VERSION,
        t: now_ms(),
        entries: entries.to_vec(),
    };
    match serde_json::to_string(&shape) {
        Ok(text) => match std::fs::write(&backup, text.as_bytes()) {
            Ok(()) => {
                tracing::info!(
                    "watch_store: 清空 {suffix} 前已备份 {} 条到 {backup:?}",
                    entries.len()
                );
                Some(backup)
            }
            Err(err) => {
                tracing::warn!("watch_store: 清空前备份失败（{backup:?}）：{err}");
                None
            }
        },
        Err(err) => {
            tracing::warn!("watch_store: 清空前序列化失败：{err}");
            None
        }
    }
}

/// 列表查询：按 `updated_at` 倒序（最近看的在前）。
pub fn list(kind: &str, limit: usize) -> Vec<WatchEntry> {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard);
    let mut items: Vec<WatchEntry> = guard
        .map
        .values()
        .filter(|v| kind.is_empty() || v.kind == kind)
        .cloned()
        .collect();
    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    if limit > 0 && items.len() > limit {
        items.truncate(limit);
    }
    items
}

/// 内存里的条目数（诊断用）。
pub fn count() -> usize {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard);
    guard.map.len()
}

/// 立刻落盘（进程退出前 / 测试用）。返回是否真的写了文件。
pub fn flush_now() -> bool {
    flush_if_dirty(true)
}

/// 落盘。`force=true` 时忽略去抖窗口。
fn flush_if_dirty(force: bool) -> bool {
    let (snapshot, seq) = {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut guard);
        if !guard.dirty() {
            return false;
        }
        if !force && guard.last_flush.elapsed() < FLUSH_DEBOUNCE {
            return false;
        }
        let snapshot: Vec<WatchEntry> = guard.map.values().cloned().collect();
        let seq = guard.seq;
        // 先记时间戳再写：写的时候如果又来了新请求，seq 会再次超过 flushed_seq。
        guard.last_flush = Instant::now();
        (snapshot, seq)
    };

    let shape = FileShape {
        v: FILE_VERSION,
        t: now_ms(),
        entries: snapshot,
    };
    let path = file_path();
    let result = write_atomic(&path, &shape);

    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok(()) => {
            if guard.flushed_seq < seq {
                guard.flushed_seq = seq;
            }
            true
        }
        Err(err) => {
            tracing::warn!("watch_store: 落盘失败（{err}），下个周期重试");
            false
        }
    }
}

/// 原子写：`*.json.tmp` → `rename`（同名覆盖）。
fn write_atomic(path: &std::path::Path, shape: &FileShape) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    // 紧凑序列化（非 pretty）：2000 条约 400KB，字符串化 <5ms。
    let text = serde_json::to_string(shape).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 启动后台落盘线程（幂等）。由 `main.rs` 在起服务时调用一次。
pub fn start() {
    if STARTED.set(()).is_err() {
        return;
    }
    // 先触发一次加载，让首次写入前磁盘内容已在内存里。
    {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut guard);
    }
    std::thread::Builder::new()
        .name("bd-watch-flush".into())
        .spawn(|| loop {
            std::thread::sleep(FLUSH_TICK);
            let due = {
                let guard = store().lock().unwrap_or_else(|e| e.into_inner());
                guard.dirty() && guard.last_flush.elapsed() >= FLUSH_DEBOUNCE
            };
            if due {
                flush_if_dirty(false);
            }
        })
        .ok();
}

pub fn routes() -> Router<SharedState> {
    // 同一路径的多个方法必须挂在同一条 .route() 上——axum 对重复路径会 panic。
    Router::new()
        .route(
            "/api/local/watch",
            get(list_handler).post(upsert_handler).delete(delete_handler),
        )
        .route("/api/local/watch/clear", post(clear_handler))
}

/// `GET /api/local/watch?kind=mix|video|history&limit=`
async fn list_handler(Query(query): Query<HashMap<String, String>>) -> Response {
    let kind = query.get("kind").cloned().unwrap_or_default();
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let entries = list(&kind, limit);
    Json(json!({
        "success": true,
        "kind": kind,
        "count": entries.len(),
        "entries": entries,
    })).into_response()
}

#[derive(Deserialize)]
struct UpsertBody {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cover: String,
    #[serde(default)]
    index: i64,
    #[serde(default)]
    aweme_id: String,
    #[serde(default)]
    position_ms: i64,
    #[serde(default)]
    duration_ms: i64,
    #[serde(default)]
    updated_at: i64,
}

fn valid_kind(kind: &str) -> bool {
    matches!(kind, "mix" | "mixep" | "video" | "history")
}

/// `POST /api/local/watch` upsert 一条。
async fn upsert_handler(Json(body): Json<UpsertBody>) -> Response {
    if !valid_kind(&body.kind) {
        return Json(json!({ "success": false, "message": "kind 必须是 mix / mixep / video / history" })).into_response();
    }
    if body.id.trim().is_empty() {
        return Json(json!({ "success": false, "message": "id 不能为空" })).into_response();
    }
    // 进度不去管非法负值，只做一次向下钳制。
    let entry = upsert(WatchEntry {
        kind: body.kind,
        id: body.id.trim().to_string(),
        title: body.title,
        cover: body.cover,
        index: body.index.max(0),
        aweme_id: body.aweme_id,
        position_ms: body.position_ms.max(0),
        duration_ms: body.duration_ms.max(0),
        updated_at: body.updated_at,
    });
    Json(json!({ "success": true, "entry": entry })).into_response()
}

/// `DELETE /api/local/watch?id=&kind=`
async fn delete_handler(Query(query): Query<HashMap<String, String>>) -> Response {
    let id = query.get("id").cloned().unwrap_or_default();
    if id.trim().is_empty() {
        return Json(json!({ "success": false, "message": "id 不能为空" })).into_response();
    }
    let kind = query.get("kind").cloned().unwrap_or_default();
    let removed = remove_entry(&kind, id.trim());
    Json(json!({ "success": true, "removed": removed })).into_response()
}

#[derive(Deserialize, Default)]
struct ClearBody {
    #[serde(default)]
    kind: Option<String>,
}

/// `POST /api/local/watch/clear`（body 可选 `{"kind":"mix"}`）
///
/// 空 body / 空 `kind` 仍然是「清空全部」——前端「清空全部本机记忆」就是发 `{}`，
/// 这个语义不能改。但做了两件事让它可后悔、可诊断：
///   1. 清空之前落一份 `<文件名>.cleared.<ms>.<kind|all>` 备份（见 `clear`）；
///   2. 响应里回 `backup` 路径，删了多少条就回多少条；
///   3. `kind` 拼错（比如 `"videos"`）不再假装成功回 `removed:0`，而是明确报错。
async fn clear_handler(body: Option<Json<ClearBody>>) -> Response {
    let kind = body
        .and_then(|Json(b)| b.kind)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !kind.is_empty() && !valid_kind(&kind) {
        return Json(json!({
            "success": false,
            "message": format!("kind 必须是 mix / mixep / video / history，或留空清空全部（收到 {kind}）"),
        }))
        .into_response();
    }
    let (removed, backup) = clear(&kind);
    Json(json!({
        "success": true,
        "removed": removed,
        "kind": kind,
        "backup": backup.map(|p| p.to_string_lossy().to_string()),
    }))
    .into_response()
}

/// 前端初始化时可能想先看一眼总量。
#[allow(dead_code)]
pub fn stats() -> Value {
    json!({ "count": count(), "max": MAX_ENTRIES, "file": file_path().to_string_lossy() })
}

/// 路由辅助：把 `State` 用上（axum 0.8 的 handler 不需要 state 时也允许省略，
/// 这里保留签名一致性交给 `api::router` 合并）。
#[allow(dead_code)]
pub type WatchRouter = Router<SharedState>;

#[allow(dead_code)]
fn _state_marker(_: State<SharedState>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_keeps_newest() {
        let mut inner = Inner {
            map: HashMap::new(),
            seq: 0,
            flushed_seq: 0,
            last_flush: Instant::now(),
            loaded: true,
        };
        for i in 0..(MAX_ENTRIES + 10) {
            let entry = WatchEntry {
                kind: "history".into(),
                id: format!("a{i}"),
                title: String::new(),
                cover: String::new(),
                index: 0,
                aweme_id: String::new(),
                position_ms: 0,
                duration_ms: 0,
                updated_at: i as i64,
            };
            inner.map.insert(entry.key(), entry);
        }
        evict_if_needed(&mut inner);
        assert_eq!(inner.map.len(), MAX_ENTRIES);
        // 最旧的 a0..a9 应被淘汰
        assert!(!inner.map.contains_key(&key_of("history", "a0")));
        assert!(inner.map.contains_key(&key_of("history", &format!("a{}", MAX_ENTRIES + 9))));
    }

    fn entry(kind: &str, id: &str) -> WatchEntry {
        WatchEntry {
            kind: kind.into(),
            id: id.into(),
            title: String::new(),
            cover: String::new(),
            index: 0,
            aweme_id: String::new(),
            position_ms: 0,
            duration_ms: 0,
            updated_at: 1,
        }
    }

    #[test]
    fn select_for_clear_empty_kind_takes_everything() {
        let mut map = HashMap::new();
        map.insert(key_of("mix", "m1"), entry("mix", "m1"));
        map.insert(key_of("mixep", "m1|3"), entry("mixep", "m1|3"));
        map.insert(key_of("video", "v1"), entry("video", "v1"));
        map.insert(key_of("history", "h1"), entry("history", "h1"));
        assert_eq!(select_for_clear(&map, "").len(), 4);
    }

    #[test]
    fn select_for_clear_mix_takes_mixep_too() {
        let mut map = HashMap::new();
        map.insert(key_of("mix", "m1"), entry("mix", "m1"));
        map.insert(key_of("mixep", "m1|3"), entry("mixep", "m1|3"));
        map.insert(key_of("video", "v1"), entry("video", "v1"));
        map.insert(key_of("history", "h1"), entry("history", "h1"));
        let selected = select_for_clear(&map, "mix");
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(|v| v.kind == "mix" || v.kind == "mixep"));
    }

    #[test]
    fn select_for_clear_single_kind_leaves_others() {
        let mut map = HashMap::new();
        map.insert(key_of("mix", "m1"), entry("mix", "m1"));
        map.insert(key_of("video", "v1"), entry("video", "v1"));
        map.insert(key_of("history", "h1"), entry("history", "h1"));
        let selected = select_for_clear(&map, "video");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].kind, "video");
    }

    /// 备份文件必须是能直接改名回主文件就生效的形状——
    /// 这是「可后悔」的唯一保证（2026-12-13 那次误删就栽在无备份上）。
    #[test]
    fn clear_backup_roundtrips_through_file_shape() {
        let mut map = HashMap::new();
        map.insert(key_of("history", "h1"), entry("history", "h1"));
        map.insert(key_of("video", "v1"), entry("video", "v1"));
        let targets: Vec<WatchEntry> = select_for_clear(&map, "").into_iter().cloned().collect();
        let shape = FileShape {
            v: FILE_VERSION,
            t: now_ms(),
            entries: targets,
        };
        let text = serde_json::to_string(&shape).unwrap();
        let back: FileShape = serde_json::from_str(&text).unwrap();
        assert_eq!(back.entries.len(), 2);
        assert!(back.entries.iter().any(|v| v.kind == "history" && v.id == "h1"));
        assert!(back.entries.iter().any(|v| v.kind == "video" && v.id == "v1"));
    }
}
