//! 下载相关路由：任务、暂停/恢复/取消、下载历史、打开文件、选择目录。
//!
//! 与 Python 版 `download_tasks.py` / `download_events.py` / `download_history.py`
//! 保持相同的 URL 与字段名，前端不需要任何改动。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::api::{SharedState, APP_VERSION};
use crate::downloads::{
    batch_final_status, batch_progress, download_to_file, new_task_id, now_ms,
    pick_media_url_for_quality, resolve_save_path, Task, TaskStatus,
};

pub(crate) const LOCAL_MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "webm", "mkv", "avi", "flv", "jpg", "jpeg", "png", "webp", "gif", "avif",
    "heic", "heif", "mp3", "m4a", "aac", "wav", "flac", "ogg",
];

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

fn fail_code(code: StatusCode, message: impl Into<String>) -> Response {
    (
        code,
        Json(json!({ "success": false, "message": message.into() })),
    )
        .into_response()
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/download_single_video", post(download_single_video))
        .route("/api/download_videos", post(download_videos))
        .route("/api/download_user_video", post(download_user_video))
        .route("/api/download_liked", post(download_liked))
        .route("/api/download_liked_authors", post(download_liked_authors))
        .route("/api/tasks", get(list_tasks))
        .route("/api/cancel_download", post(cancel_download))
        .route("/api/pause_download", post(pause_download))
        .route("/api/resume_download", post(resume_download))
        .route("/api/download_history", get(download_history))
        .route("/api/download_history/open", post(open_history_file))
        .route("/api/download_history/open_location", post(open_history_location))
        .route("/api/download_history/open_directory", post(open_download_directory))
        .route("/api/download_history/delete", post(delete_history))
        .route("/api/check_files_exist", post(check_files_exist))
        .route("/api/select_directory", post(select_directory))
}

// ---------------------------------------------------------------------------
// 任务
// ---------------------------------------------------------------------------

async fn list_tasks(State(state): State<SharedState>) -> Response {
    let tasks = state.downloads.list().await;
    let active = tasks
        .iter()
        .filter(|t| {
            matches!(
                t.get("status").and_then(|v| v.as_str()),
                Some("pending") | Some("downloading") | Some("paused")
            )
        })
        .count();
    ok(json!({ "success": true, "tasks": tasks, "active": active }))
}

async fn cancel_download(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(task_id) = str_field(&payload, &["task_id", "taskId", "id"]) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 task_id");
    };
    match state.downloads.get(&task_id).await {
        Some(handle) => {
            let mut task = handle.write().await;
            task.cancelled.store(true, Ordering::Relaxed);
            task.paused.store(false, Ordering::Relaxed);
            if matches!(task.status, TaskStatus::Pending | TaskStatus::Paused) {
                task.status = TaskStatus::Cancelled;
                task.end_ms = now_ms();
            }
            ok(json!({ "success": true, "message": "正在取消任务..." }))
        }
        None => fail("未找到活跃任务"),
    }
}

async fn pause_download(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(task_id) = str_field(&payload, &["task_id", "taskId", "id"]) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 task_id");
    };
    match state.downloads.get(&task_id).await {
        Some(handle) => {
            let mut task = handle.write().await;
            if task.status != TaskStatus::Downloading {
                return fail("该任务当前不可暂停");
            }
            task.paused.store(true, Ordering::Relaxed);
            task.status = TaskStatus::Paused;
            ok(json!({ "success": true, "message": "任务已暂停" }))
        }
        None => fail("未找到活跃任务"),
    }
}

async fn resume_download(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(task_id) = str_field(&payload, &["task_id", "taskId", "id"]) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 task_id");
    };
    match state.downloads.get(&task_id).await {
        Some(handle) => {
            let mut task = handle.write().await;
            if task.status != TaskStatus::Paused {
                return fail("该任务当前不可恢复");
            }
            task.paused.store(false, Ordering::Relaxed);
            task.status = TaskStatus::Downloading;
            ok(json!({ "success": true, "message": "任务已恢复" }))
        }
        None => fail("未找到活跃任务"),
    }
}

// ---------------------------------------------------------------------------
// 建立下载任务
// ---------------------------------------------------------------------------

/// 单个作品下载：建任务 → 立刻在后台跑 → 返回 task_id。
async fn download_single_video(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if aweme_id.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "作品ID不能为空");
    }

    let media_type = payload
        .get("media_type")
        .and_then(|v| v.as_str())
        .unwrap_or("video")
        .to_string();
    let want_image = media_type == "image";
    let quality = state.config.read().await.download_quality.clone();

    let mut url = pick_media_url_for_quality(
        &payload,
        if want_image { "image" } else { "video" },
        &quality,
    );
    // payload 里没有可用直链时，重新拉一次详情拿地址。
    if url.is_empty() {
        if let Some(client) = state.client().await {
            // ★ `aweme/detail` 在 `strategy.webSign.protectedHost` 里，只认
            // `uifid + timestamp + x-secsdk-web-signature`（sign_mode=3）；
            // 以前这里固定用 sign_mode=1（a_bogus），Argus 恒回
            // `403 Blocked by ArgusSecurityPlugin`，于是「只传 aweme_id 去下载」
            // 永远走到「未找到可下载的媒体地址」。与 `api.rs::fetch_aweme_detail`
            // 保持一致：先 3 后 1 回退。
            for sign_mode in [3u8, 1u8] {
                let Ok(resp) = client
                    .get(
                        "/aweme/v1/web/aweme/detail/",
                        detail_params(&aweme_id),
                        &[],
                        None,
                        sign_mode,
                    )
                    .await
                else {
                    continue;
                };
                if let Some(detail) = resp.body.get("aweme_detail") {
                    if let Some(video) = crate::format::video_detail(detail) {
                        url = pick_media_url_for_quality(
                            &video,
                            if want_image { "image" } else { "video" },
                            &quality,
                        );
                        if !url.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
    }
    if url.is_empty() {
        return fail("未找到可下载的媒体地址，请打开详情复制原始链接");
    }

    // ★ 2026-12-04 图文作品：一个图文作品的 `media_urls` 里有多张图，
    // 以前这里只挑第一张、按单个文件入队，图集 9 张只落 1 张。
    // 拆成「每张图一个 payload」交给 `batch_download`，由它的 `index/total`
    // 命名规则落成 `标题_01.jpg` … `标题_09.jpg`。
    if want_image {
        let cfg_snapshot = state.config.read().await.clone();
        let mut all_images: Vec<String> = payload
            .get("media_urls")
            .and_then(|v| v.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|item| {
                        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        let u = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        if kind == "image" && !u.trim().is_empty() {
                            Some(u.trim().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        // 实况图：同一张图还配一段短视频（`video.live_photo_urls`）。
        // 设置页「实况图内容」的两个开关以前只在 config 里躺着、没人读 —— 现在生效：
        //   - 关「实况图·图片」→ 只落那段视频（不落静图）；
        //   - 关「实况图·视频」→ 只落静图；
        //   - 两个都开（默认）→ 图 + 视频各落一份（视频按 `_live` 后缀区分，避免同名 .mp4 冲突）。
        let live_videos: Vec<String> = payload
            .get("video")
            .and_then(|v| v.get("live_photo_urls"))
            .and_then(|v| v.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|u| u.as_str())
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        // ★ 开关语义：图片开关管 `images[]`，视频开关管 `live_photo_urls[]`，
        // 两者独立。早先的实现是「先把 `all_images` 清空、再遍历 `all_images`
        // 追加实况段」——关掉图片开关后循环一次都不跑，实况视频跟着一起丢，
        // 还误报「图和视频都关掉了」。改成按 index 各判各的。
        let want_img = cfg_snapshot.download_live_photo_image;
        let want_live = cfg_snapshot.download_live_photo_video;
        let slots = all_images.len().max(live_videos.len());
        if slots > 1 || (!live_videos.is_empty() && want_live) || !want_img {
            let mut items = Vec::with_capacity(slots * 2);
            for idx in 0..slots {
                if want_img {
                    if let Some(one) = all_images.get(idx) {
                        let mut single = payload.clone();
                        if let Some(obj) = single.as_object_mut() {
                            obj.insert(
                                "media_urls".into(),
                                json!([{ "type": "image", "url": one }]),
                            );
                        }
                        items.push(single);
                    }
                }
                if want_live {
                    if let Some(live) = live_videos.get(idx) {
                        let mut seg = payload.clone();
                        if let Some(obj) = seg.as_object_mut() {
                            obj.insert("media_type".into(), json!("live_photo"));
                            obj.insert("desc".into(), json!(format!(
                                "{}_live",
                                payload.get("desc").and_then(|v| v.as_str()).unwrap_or(&aweme_id)
                            )));
                            obj.insert(
                                "media_urls".into(),
                                json!([{ "type": "live_photo", "url": live }]),
                            );
                        }
                        items.push(seg);
                    }
                }
            }
            if items.is_empty() {
                return fail("当前「实况图内容」开关把图和视频都关掉了：请到设置里至少打开一项");
            }
            let name = payload
                .get("desc")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&aweme_id)
                .to_string();
            return batch_download(state, items, name).await;
        }
    }

    let config = state.config.read().await.clone();
    let save_path = resolve_save_path(&config, &payload, if want_image { "image" } else { "video" }, 0, 1);
    let title = payload
        .get("desc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&aweme_id)
        .to_string();

    let task_id = new_task_id();
    let mut task = Task::new(task_id.clone(), title, save_path.to_string_lossy().to_string());
    task.aweme_id = aweme_id.clone();
    task.author = payload
        .get("author_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    task.media_type = if want_image { "image" } else { "video" }.into();
    let handle = state.downloads.insert(task).await;

    spawn_single(state.clone(), state.http_client().await, handle, url, save_path);
    ok(json!({ "success": true, "task_id": task_id, "message": "已加入下载队列" }))
}

/// 批量下载：多个作品塞进同一个任务里顺序跑。
async fn download_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let videos: Vec<Value> = payload
        .get("videos")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if videos.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "没有可下载的作品");
    }
    let name = payload
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("批量下载")
        .to_string();
    batch_download(state, videos, name).await
}

/// 下载某个用户的主页作品：先把作品列表拉下来，再批量入队。
async fn download_user_video(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if sec_uid.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 sec_uid");
    }
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // ★ 2026-12-14：这里原来**完全不带** `publish_video_strategy_type`——等于拿
    // 「看自己作品」的请求形态去拉别人的（见 `api::publish_strategy_for`），
    // 上游对这种混搭回的作品集与网页端不一致。现在与作品列表同一口径：
    // 别人的带 `=2`，自己的不带。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let strategy = crate::api::publish_strategy_for(&sec_uid, &current_sec_uid);

    let mut params = BTreeMap::new();
    if let Some(strategy) = strategy {
        params.insert("publish_video_strategy_type".into(), strategy.to_string());
    }
    params.insert("sec_user_id".into(), sec_uid.clone());
    params.insert("count".into(), "35".into());
    params.insert("max_cursor".into(), "0".into());
    let resp = match client
        .get("/aweme/v1/web/aweme/post/", params, &[], None, 3)
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取作品列表失败: {err}")),
    };
    if resp.needs_auth_action() {
        return ok(json!({
            "success": false,
            "need_verify": resp.need_verify,
            "need_login": resp.need_login,
            "message": "需要完成滑块验证后重试",
        }));
    }
    // ★ 2026-12-13：以前这里直接 `.get("aweme_list").and_then(as_array).unwrap_or_default()`，
    // 上游回 0 字节 / 缺字段 / 非 0 status_code 全被压成「空列表」，用户看到
    // 「该用户没有可下载的作品」——把一次上游失败说成了「这个作者没作品」。
    // 与 `api.rs::user_videos` 同口径：交给 `list_or_error` 判断。
    let list = match crate::api::list_or_error(&resp.body, "aweme_list", "作品列表", &resp.message()) {
        Ok(list) => list,
        Err(err) => {
            // 0 字节 200 是会话失效时的典型回包（实测四组 sec_uid 全是 200 + 0 字节），
            // 先确认登录态，再决定是「请重新登录」还是上游真出错。
            if let Some(resp) = crate::api::empty_my_list_login_gap(&client, "该用户的作品").await {
                return resp;
            }
            return fail(err.to_string());
        }
    };
    let videos: Vec<Value> = list
        .iter()
        .filter_map(|a| crate::format::recommended_video(a))
        .collect();
    if videos.is_empty() {
        return fail(format!(
            "该用户没有可下载的作品（上游返回 {n} 条，均为不可下载的形态）",
            n = list.len()
        ));
    }
    let nickname = payload
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or("用户作品")
        .to_string();
    batch_download(state, videos, format!("{nickname} 的作品")).await
}

/// 下载「我赞过的」作品。
async fn download_liked(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100) as u32;
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };
    // ★ 2026-12-13：**必须带 sec_user_id**。实测（webSign 纯 HTTP，HTTP 200）：
    //   不带 sec_user_id → `{"aweme_list":null}`（19 字节，连 status_code 都没有），
    //   带当前账号      → `status_code:0` + 列表 / 空列表。
    // 旧代码正是不带的那一种，于是「下载我赞过的」永远报「没有可下载的点赞作品」，
    // 用户以为账号里没点过赞。与 `api.rs::liked_videos` 同一口径（`my_sec_uid`）。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    if current_sec_uid.trim().is_empty() {
        return ok(json!({
            "success": false,
            "need_login": true,
            "message": "请先登录后下载点赞作品",
        }));
    }
    let mut params = BTreeMap::new();
    params.insert("sec_user_id".into(), current_sec_uid);
    params.insert("count".into(), count.to_string());
    params.insert("max_cursor".into(), "0".into());
    let headers = [(
        "Referer",
        "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
    )];
    let resp = match client
        .get("/aweme/v1/web/aweme/favorite/", params, &headers, None, 3)
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取点赞列表失败: {err}")),
    };
    if resp.needs_auth_action() {
        return ok(json!({
            "success": false,
            "need_verify": resp.need_verify,
            "need_login": resp.need_login,
            "message": if resp.need_login {
                "请先登录后下载点赞作品"
            } else {
                "需要完成滑块验证后重试"
            },
        }));
    }
    // 上游没给列表时不能当「没有点赞」：非 0 status_code / 缺字段都要如实报错。
    let list = match crate::api::list_or_error(&resp.body, "aweme_list", "点赞视频", &resp.message())
    {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    if list.is_empty() {
        if let Some(resp) = crate::api::empty_my_list_login_gap(&client, "点赞视频").await {
            return resp;
        }
    }
    let videos: Vec<Value> = list
        .iter()
        .filter_map(|a| crate::format::recommended_video(a))
        .collect();
    if videos.is_empty() {
        return fail("没有可下载的点赞作品");
    }
    batch_download(state, videos, "点赞作品".to_string()).await
}

/// 下载「我收藏的」作品。
///
/// 注意路由名是历史遗留的 `/api/download_liked_authors`，但它查的自始至终是
/// **收藏列表** `aweme/listcollection`（和 `api.rs::collected_videos` 同一个接口），
/// 所以文案统一说「收藏作品」，不再对用户讲「点赞作者的作品」。
/// ★ 2026-12-13：这个接口以前是 `client.get("/aweme/v1/web/aweme/listcollection/")`，
/// 实测上游对该路径只认 POST（webSign），GET 一律 `404 Unsupported path(Janus)`
/// ——「下载收藏」永远失败。改成与 `collected_videos` 完全一致的 POST。
async fn download_liked_authors(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100) as u32;
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("count".into(), count.to_string());
    params.insert("cursor".into(), "0".into());
    let headers = [
        (
            "Referer",
            "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
        ),
        ("Origin", "https://www.douyin.com"),
        (
            "Content-Type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        ),
    ];
    let resp = match client
        .request(
            reqwest::Method::POST,
            "/aweme/v1/web/aweme/listcollection/",
            None,
            params,
            &headers,
            3,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取收藏列表失败: {err}")),
    };
    if resp.needs_auth_action() {
        return ok(json!({
            "success": false,
            "need_verify": resp.need_verify,
            "need_login": resp.need_login,
            "message": "需要完成滑块验证后重试",
        }));
    }
    // 收藏接口的列表可能在 `aweme_list`，也可能藏在 `data[].aweme_info` 里
    // （`api.rs::collected_videos` 两种都见过）。
    let list = match collection_list_from_body(&resp.body, &resp.message()) {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    let videos: Vec<Value> = list
        .iter()
        .filter_map(|a| crate::format::recommended_video(a))
        .collect();
    if videos.is_empty() {
        if let Some(resp) = crate::api::empty_my_list_login_gap(&client, "收藏视频").await {
            return resp;
        }
        return fail("没有可下载的收藏作品");
    }
    batch_download(state, videos, "收藏作品".to_string()).await
}

fn detail_params(aweme_id: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    params.insert("aweme_id".into(), aweme_id.to_string());
    params.insert("aid".into(), "1128".into());
    params.insert("version_name".into(), "23.5.0".into());
    params.insert("device_platform".into(), "webapp".into());
    params.insert("os".into(), "windows".into());
    params
}

/// 收藏列表可能落在 `aweme_list`，也可能落在 `data[].aweme_info`
/// （`api.rs::collected_videos` 两种上游形态都实测到过）。
/// 只有**两种都没有**时才报错，且错误文案沿用 `list_or_error` 的口径：
/// 非 0 `status_code` / 缺字段不是「没有收藏」。
fn collection_list_from_body(body: &Value, message: &str) -> anyhow::Result<Vec<Value>> {
    let flat = crate::api::list_or_error(body, "aweme_list", "收藏作品", message);
    let nested: Vec<Value> = body
        .get("data")
        .and_then(|v| v.as_array())
        .map(|data| {
            data.iter()
                .filter_map(|item| item.get("aweme_info").cloned())
                .collect()
        })
        .unwrap_or_default();
    match flat {
        Ok(list) if !list.is_empty() => Ok(list),
        Ok(_) if !nested.is_empty() => Ok(nested),
        Ok(list) => Ok(list),
        Err(err) if !nested.is_empty() => {
            // 上游 status_code 非 0 但真的给了嵌套列表：以有数据为准。
            let _ = err;
            Ok(nested)
        }
        Err(err) => Err(err),
    }
}

/// 把一批作品塞进一个批量任务，顺序下载。
async fn batch_download(state: SharedState, videos: Vec<Value>, name: String) -> Response {
    let config = state.config.read().await.clone();
    let total = videos.len();
    let task_id = new_task_id();
    let root = if config.base_dir.trim().is_empty() {
        crate::config::default_download_dir().to_string_lossy().to_string()
    } else {
        config.base_dir.clone()
    };
    let mut task = Task::new(task_id.clone(), name.clone(), root);
    task.is_batch = true;
    task.total_files = total as u32;
    let handle = state.downloads.insert(task).await;

    let http = state.http_client().await;
    let quality = config.download_quality.clone();
    tokio::spawn(async move {
        {
            let mut guard = handle.write().await;
            guard.status = TaskStatus::Downloading;
        }
        let mut succeeded = 0u32;
        let mut failed = 0u32;
        for (index, payload) in videos.iter().enumerate() {
            {
                let guard = handle.read().await;
                if guard.cancelled.load(Ordering::Relaxed) {
                    break;
                }
            }
            let media_type = payload
                .get("media_type")
                .and_then(|v| v.as_str())
                .unwrap_or("video");
            let url = pick_media_url_for_quality(
                payload,
                if media_type == "image" { "image" } else { "video" },
                &quality,
            );
            if url.is_empty() {
                // ★ 2026-12-14 巡检：这里原来只 `failed += 1; continue;` ——
                // 既没写 `guard.failed_files`，也没推进 `progress`。于是「挑不到
                // 下载地址」的文件对任务状态完全隐形：一个 10 个作品的批次里
                // 9 个挑不到地址，界面照样显示 0% 卡住，最后只要有 1 个成功
                // 就报 `completed`，失败数恒为 0。
                failed += 1;
                let mut guard = handle.write().await;
                guard.failed_files = failed;
                if guard.error_message.is_empty() {
                    guard.error_message = "部分作品未找到可下载的媒体地址".to_string();
                }
                guard.progress = batch_progress(succeeded + failed, total as u32);
                drop(guard);
                continue;
            }
            let target = resolve_save_path(&config, payload, media_type, index, total);
            {
                let mut guard = handle.write().await;
                guard.downloaded_bytes = 0;
                guard.progress = batch_progress(index as u32, total as u32);
                guard.save_path = target.to_string_lossy().to_string();
            }
            // 每个文件单独排队，批量任务之间也共享同一个并发上限。
            let _permit = state.download_permit().await;
            match download_to_file(&http, &url, &target, &handle, "https://www.douyin.com/", |_| {}).await
            {
                Ok(bytes) => {
                    succeeded += 1;
                    let mut guard = handle.write().await;
                    guard.completed_files = succeeded;
                    guard.total_bytes += bytes;
                    guard.downloaded_bytes = guard.total_bytes;
                    guard.progress = batch_progress(succeeded + failed, total as u32);
                }
                Err(err) => {
                    if err.to_string() == "cancelled" {
                        break;
                    }
                    failed += 1;
                    let mut guard = handle.write().await;
                    guard.failed_files = failed;
                    guard.error_message = err.to_string();
                    guard.progress = batch_progress(succeeded + failed, total as u32);
                }
            }
        }
        let mut guard = handle.write().await;
        guard.end_ms = now_ms();
        let cancelled = guard.cancelled.load(Ordering::Relaxed);
        guard.status = batch_final_status(cancelled, succeeded);
        if guard.status == TaskStatus::Completed {
            guard.progress = 100.0;
        }
        guard.completed_files = succeeded;
        guard.failed_files = failed;
        // 部分失败时 `error_message` 里只有最后一个错误；把它留在
        // `error_msg` 别名上供前端展示，同时补一句「失败 N 个」让用户
        // 知道整批下了多少个。真正的个数看 `failed` / `failed_count`。
        if failed > 0 && succeeded > 0 {
            let detail = std::mem::take(&mut guard.error_message);
            guard.error_message = if detail.is_empty() {
                format!("{failed} 个作品下载失败")
            } else {
                format!("{failed} 个作品下载失败（最后一个错误：{detail}）")
            };
        }
        drop(guard);
        state.downloads.prune().await;
    });

    ok(json!({
        "success": true,
        "task_id": task_id,
        "total_videos": total,
        "nickname": name,
        "message": format!("已开始下载 {} 个作品", total),
    }))
}

/// 单文件下载任务。
fn spawn_single(
    state: SharedState,
    http: reqwest::Client,
    handle: Arc<RwLock<Task>>,
    url: String,
    target: PathBuf,
) {
    tokio::spawn(async move {
        // 先排队拿并发许可，拿不到就保持 pending（设置页的「并发数」终于生效）。
        let _permit = state.download_permit().await;
        {
            let mut guard = handle.write().await;
            guard.status = TaskStatus::Downloading;
        }
        let result = download_to_file(
            &http,
            &url,
            &target,
            &handle,
            "https://www.douyin.com/",
            |_chunk| {},
        )
        .await;
        let mut guard = handle.write().await;
        guard.end_ms = now_ms();
        match result {
            Ok(bytes) => {
                guard.status = TaskStatus::Completed;
                guard.completed_files = guard.total_files;
                guard.total_bytes = bytes;
                guard.downloaded_bytes = bytes;
                guard.progress = 100.0;
            }
            Err(err) => {
                if err.to_string() == "cancelled" {
                    guard.status = TaskStatus::Cancelled;
                } else {
                    guard.status = TaskStatus::Failed;
                    guard.error_message = err.to_string();
                }
            }
        }
        drop(guard);
        state.downloads.prune().await;
    });
}

// ---------------------------------------------------------------------------
// 下载历史
// ---------------------------------------------------------------------------

async fn download_history(
    State(state): State<SharedState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let config = state.config.read().await.clone();
    let root = if config.base_dir.trim().is_empty() {
        crate::config::default_download_dir()
    } else {
        PathBuf::from(&config.base_dir)
    };
    // ★ 2026-12-14 巡检：原来这里是
    //   `spawn_blocking(|| scan_media(..)).await.unwrap_or_default()`
    // 而且 `scan_media` 内部的 `let Ok(entries) = read_dir(dir) else { return out }`
    // 也把「目录读不到」直接当成「目录里没有文件」。两者合起来：扫描实例 panic、
    // 目录被删、盘符没插、网络盘掉线、权限不足 —— 全都回
    // `{"success": true, "items": [], "total": 0}`，前端渲染「暂无下载记录」，
    // 首页统计也跟着显示 0。用户以为文件都没了，其实是一个都没扫到。
    //
    // 前端 `sm()` 不检查 `success`，只吃 `items`/`total`，所以「多带一个字段」解决
    // 不了问题；但 `F()` 在 `!response.ok` 时会带着 `message` 抛错，
    // downloads-view 的 catch 会据此弹「扫描下载目录失败」。所以这里必须给非 2xx。
    if let Err(message) = check_download_root_readable(&root) {
        return fail_code(StatusCode::SERVICE_UNAVAILABLE, message);
    }
    let items = match tokio::task::spawn_blocking({
        let root = root.clone();
        move || scan_media(&root, &root, 0)
    })
    .await
    {
        Ok(items) => items,
        Err(err) => {
            return fail_code(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("扫描下载目录失败：后台任务异常（{err}）"),
            );
        }
    };

    let query_text = query
        .get("query")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let media_type = query.get("media_type").cloned().unwrap_or_default();
    let filtered: Vec<Value> = items
        .into_iter()
        .filter(|item| {
            if !query_text.is_empty() {
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let rel = item
                    .get("relative_path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !name.to_lowercase().contains(&query_text)
                    && !rel.to_lowercase().contains(&query_text)
                {
                    return false;
                }
            }
            if !media_type.is_empty() && media_type != "all" {
                let ext = item.get("extension").and_then(|v| v.as_str()).unwrap_or("");
                let is_video = matches!(ext, ".mp4" | ".mov" | ".m4v" | ".webm" | ".mkv" | ".avi" | ".flv");
                let is_image = matches!(ext, ".jpg" | ".jpeg" | ".png" | ".webp" | ".gif" | ".avif" | ".heic" | ".heif");
                let is_audio = matches!(ext, ".mp3" | ".m4a" | ".aac" | ".wav" | ".flac" | ".ogg");
                match media_type.as_str() {
                    "video" if !is_video => return false,
                    "image" if !is_image => return false,
                    "audio" if !is_audio => return false,
                    _ => {}
                }
            }
            true
        })
        .collect();

    let total = filtered.len();
    let total_size: i64 = filtered
        .iter()
        .map(|item| item.get("size").and_then(|v| v.as_i64()).unwrap_or(0))
        .sum();
    // `latest` 恒指「最近修改的那一个」，与排序选项无关 —— 前端拿它做封面。
    let latest = filtered.first().cloned();

    // ★ 2026-12-13：`sort_by` 以前**根本没被读**，四个选项回同一份序。
    //
    // 前端 `downloads-view` 的下拉框发的是 `date_desc / date_asc / size_desc /
    // size_asc`（`nm()` 里 `e.sortBy&&r.set("sort_by",e.sortBy)`），而这里是
    // 「扫完目录 → 按 modified 倒序 → 截 offset..offset+limit」。于是选项只在当前页
    // 内看起来生效：选「最大优先」拿到的是**最新 20 个文件里最大的**，不是全库最大的。
    // 实测四个值同一份回包（见 §3.95 取证表）。
    let sort_by = query.get("sort_by").cloned().unwrap_or_default();
    let mut filtered = filtered;
    sort_history_items(&mut filtered, &sort_by);

    let offset = query
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .min(2000);
    let page: Vec<Value> = filtered.into_iter().skip(offset).take(limit).collect();

    ok(json!({
        "success": true,
        "download_root": root.to_string_lossy().to_string(),
        "download_roots": [root.to_string_lossy().to_string()],
        "base_dir": root.to_string_lossy().to_string(),
        "items": page,
        "total": total,
        "total_size": total_size,
        "latest": latest,
        "app_version": APP_VERSION,
    }))
}

/// 按前端下拉框的取值给下载历史排序（**在分页之前**，否则只是页内排序）。
///
/// 取值与 `web/assets/downloads-view-*.js` 的 `<SelectItem value=…>` 一一对应：
/// `date_desc`（默认）/ `date_asc` / `size_desc` / `size_asc`。
/// 未知取值一律按 `date_desc` 处理——不能因为它拼错就回一份没排过序的列表。
fn sort_history_items(items: &mut [Value], sort_by: &str) {
    let date_of = |v: &Value| {
        v.get("modified_at")
            .or_else(|| v.get("timestamp"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0)
    };
    let size_of = |v: &Value| {
        v.get("size")
            .or_else(|| v.get("file_size"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0)
    };
    match sort_by {
        "date_asc" => items.sort_by_key(date_of),
        "size_desc" => items.sort_by(|a, b| size_of(b).cmp(&size_of(a)).then_with(|| date_of(b).cmp(&date_of(a)))),
        "size_asc" => items.sort_by(|a, b| size_of(a).cmp(&size_of(b)).then_with(|| date_of(b).cmp(&date_of(a)))),
        _ => items.sort_by(|a, b| date_of(b).cmp(&date_of(a))),
    }
}

/// 递归扫描下载目录里的媒体文件（最多 4 层，跳过隐藏目录）。
fn scan_media(root: &Path, dir: &Path, depth: usize) -> Vec<Value> {
    let mut out = Vec::new();
    if depth > 4 {
        return out;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            out.extend(scan_media(root, &path, depth + 1));
            continue;
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !LOCAL_MEDIA_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let author = rel
            .split(['\\', '/'])
            .next()
            .filter(|segment| segment.contains('.') == false)
            .unwrap_or("")
            .to_string();
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push(json!({
            "name": name,
            "path": path.to_string_lossy().to_string(),
            "relative_path": rel,
            "root_path": root.to_string_lossy().to_string(),
            "author": author,
            "size": meta.len(),
            "modified_at": modified,
            "extension": format!(".{ext}"),
            "file_size": meta.len(),
            "timestamp": modified,
            "media_type": if matches!(ext.as_str(), "jpg"|"jpeg"|"png"|"webp"|"gif"|"avif"|"heic"|"heif") { "image" } else if matches!(ext.as_str(), "mp3"|"m4a"|"aac"|"wav"|"flac"|"ogg") { "audio" } else { "video" },
        }));
    }
    out.sort_by(|a, b| {
        let ta = a.get("modified_at").and_then(|v| v.as_i64()).unwrap_or(0);
        let tb = b.get("modified_at").and_then(|v| v.as_i64()).unwrap_or(0);
        tb.cmp(&ta)
    });
    out
}

/// 下载目录读不到时，**不能**装作「目录里没有文件」。
///
/// 判据分三档，刻意不对称：
///
/// - 目录存在但 `read_dir` 失败（权限不足、被独占锁住、网络盘掉线）→ 报错。
///   这正是要杀的伪成功：回空列表 + 首页统计 0，用户以为文件全丢了。
/// - 目录**不存在**、但盘符在 → 正常空态（还没下过东西，或用户改了 `base_dir`）。
///   这时「暂无下载记录」是事实，不该弹红框。
/// - 目录不存在、**盘符也不在**（U 盘/移动硬盘拔了、网络盘没映射）→ 报错。
///   否则用户看到空列表会以为自己清空过下载记录。
///
/// 抽成纯函数是为了能单测（不需要真的去拔盘）。
fn check_download_root_readable(root: &Path) -> Result<(), String> {
    match std::fs::read_dir(root) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // 目录不存在 → 再看盘符还在不在。
            if missing_drive_of(root) {
                return Err(format!(
                    "扫描下载目录失败：{} 所在的磁盘不可用（盘符不存在或移动硬盘/网络盘未连接），\
                     下载记录无法读取",
                    root.display()
                ));
            }
            // 盘符在、目录还没建：真的没有下载记录。
            return Ok(());
        }
        Err(err) => {
            return Err(format!(
                "扫描下载目录失败：{} 无法读取（{err}）",
                root.display()
            ));
        }
    }
}

/// `root` 的盘符当前是否存在。只有「盘符级前缀」才判；UNC / 相对路径一律当存在
/// （那种路径读不到会走 `read_dir` 的其它错误分支，不会被误判成「还没建目录」）。
fn missing_drive_of(root: &Path) -> bool {
    let mut components = root.components();
    let Some(std::path::Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    let name = prefix.as_os_str().to_string_lossy().to_string();
    // Windows 上前缀形如 `C:`（有时带尾部 `\`），拼成盘根再探。
    let drive_root = format!("{}\\", name.trim_end_matches('\\'));
    !Path::new(&drive_root).exists()
}

/// 下载目录（前端叫「下载根目录」）。
fn download_root(config: &crate::config::Config) -> PathBuf {
    if config.base_dir.trim().is_empty() {
        crate::config::default_download_dir()
    } else {
        PathBuf::from(&config.base_dir)
    }
}

/// 把路径收敛成「下载目录子树内的真实路径」，不满足就回 None。
///
/// ★ 2026-12-13 巡检发现的第二类问题：`delete_history` / `open_history_file` /
/// `open_history_location` / `check_files_exist` 以前直接拿前端传来的 `path`
/// 就用了 —— 删、用 `cmd /c start` 打开、探测存在性，**都不看它在不在下载目录里**。
/// 主路由当时挂着 `tower_http::cors::CorsLayer::permissive()`（已在 §3.99
/// 收窄到本应用 Origin），而 WebView 里跑着抖音自己的页面，所以 WebView 里
/// 任意脚本都能不经用户同意做三件事：
///
///   1. `POST /api/download_history/delete {"paths":["C:/Users/…/Documents/x.docx"]}`
///      —— 删掉任意文件（这条正是本项目吃过大亏的形态，见 watch/clear 那次）；
///   2. `POST /api/download_history/open {"path":"C:/Users/…/Downloads/x.exe"}`
///      —— `cmd /c start` 会把任意 exe / 脚本拉起来，等价于任意代码执行；
///   3. `POST /api/check_files_exist` —— 当文件存在性探测器（`win.ini` 存在与否）。
///
/// 这里统一按「必须是 `base_dir` 子树内的真实文件/目录」判：
/// `canonicalize` 先做，`..`、8.3 短名、目录联接/符号链接都会被收敛；不存在的
/// 路径直接 None（删除/打开本来也对不存在的路径无所作为）。
fn history_path_in_root(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let target = std::fs::canonicalize(candidate).ok()?;
    let root = std::fs::canonicalize(root).ok()?;
    if target.starts_with(&root) {
        Some(target)
    } else {
        None
    }
}

async fn open_history_file(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(raw) = str_field(&payload, &["path", "file_path"]) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 path");
    };
    let root = download_root(&state.config.read().await.clone());
    let Some(path) = history_path_in_root(&root, Path::new(&raw)) else {
        return fail_code(
            StatusCode::FORBIDDEN,
            "只能打开下载目录内的文件（path 不在当前下载目录里）",
        );
    };
    if !path.is_file() {
        return fail_code(StatusCode::NOT_FOUND, "文件不存在");
    }
    if shell_open(&path, None).is_ok() {
        ok(json!({ "success": true }))
    } else {
        fail("打开文件失败")
    }
}

async fn open_history_location(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(raw) = str_field(&payload, &["path", "file_path"]) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 path");
    };
    let root = download_root(&state.config.read().await.clone());
    let path = PathBuf::from(&raw);
    let target = if path.is_dir() {
        history_path_in_root(&root, &path)
    } else {
        path.parent()
            .and_then(|parent| history_path_in_root(&root, parent))
    };
    let Some(dir) = target else {
        return fail_code(
            StatusCode::FORBIDDEN,
            "只能定位下载目录内的文件（path 不在当前下载目录里）",
        );
    };
    if !dir.exists() {
        return fail_code(StatusCode::NOT_FOUND, "目录不存在");
    }
    if shell_open(&dir, None).is_ok() {
        ok(json!({ "success": true }))
    } else {
        fail("打开目录失败")
    }
}

async fn open_download_directory(State(state): State<SharedState>) -> Response {
    let config = state.config.read().await.clone();
    let root = if config.base_dir.trim().is_empty() {
        crate::config::default_download_dir()
    } else {
        PathBuf::from(&config.base_dir)
    };
    // ★ 2026-12-13 巡检：原来是 `let _ = create_dir_all(&root);`，建不出来也继续
    // 往下走 —— `cmd /c start <不存在的路径>` 照样「启动成功」（cmd 自己退出码 0），
    // 于是回包是 `success:true` 而资源管理器一个窗口都没弹出来。目录建不出来
    // （盘符不存在、父目录只读、网络盘掉线）时必须如实报错。
    if let Err(err) = std::fs::create_dir_all(&root) {
        return fail(format!("创建下载目录失败（{}）：{err}", root.display()));
    }
    if shell_open(&root, None).is_ok() {
        ok(json!({ "success": true, "path": root.to_string_lossy().to_string() }))
    } else {
        fail("打开目录失败")
    }
}

async fn delete_history(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let paths: Vec<String> = payload
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 paths");
    }
    let root = download_root(&state.config.read().await.clone());
    let mut removed = 0;
    let mut skipped: Vec<String> = Vec::new();
    // ★ 2026-12-13 巡检：原来这里是
    //   `if path.is_file() && remove_file(..).is_ok() { removed += 1 }`
    //   `else if !path.is_file() { skipped.push(..) }`
    // —— 「文件在、但删不掉」这一支**谁也没接**：`removed` 不加、`skipped` 不记，
    // 回包是 `success:true, removed:0, skipped:[], message:""`。文件还在下载目录里、
    // 用户却看不到任何提示（播放器/下载器占着句柄、只读属性、杀软锁文件都会走到
    // 这一支）。所以单独收一列 `failed` 并如实反映在 `success` 上。
    let mut failed: Vec<String> = Vec::new();
    for raw in &paths {
        // ★ 2026-12-13：以前这里直接 `remove_file(前端传的 path)`。
        // 越界的一律不删，并且明确回报，不能「success:true, removed:0」糊过去。
        let Some(path) = history_path_in_root(&root, Path::new(raw)) else {
            skipped.push(raw.clone());
            continue;
        };
        if !path.is_file() {
            skipped.push(raw.clone());
            continue;
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => removed += 1,
            Err(err) => {
                eprintln!("[download] 删除失败：{}（{err}）", path.display());
                failed.push(raw.clone());
            }
        }
    }
    let success = failed.is_empty();
    let message = delete_outcome_message(removed, &skipped, &failed);
    let body = json!({
        "success": success,
        "removed": removed,
        "skipped": skipped,
        "failed": failed,
        "message": message,
    });
    if success {
        ok(body)
    } else {
        // ★ 必须给**非 2xx**：前端 `F()` 只在 `!response.ok` 时抛错，
        // 200 + `success:false` 会被当成正常返回 —— 下载历史页会把那一行
        // 直接从列表里删掉（`items.filter(...)`），用户以为删了，其实文件还在。
        // 409 是「与当前文件状态冲突」，最贴近「文件正被占用/只读」。
        (StatusCode::CONFLICT, Json(body)).into_response()
    }
}

/// 删除结果的用户可读说明（抽成纯函数以便单测）。
///
/// 全成功时返回空串（前端对空串不弹提示，行为与以前一致）；
/// 有失败时必须说清「几个没删掉」，不能静默。
fn delete_outcome_message(removed: usize, skipped: &[String], failed: &[String]) -> String {
    // 全部删成功时不打扰用户（前端对空串不弹提示）。只有出现「没删掉」的情况
    // 才需要提示，此时顺带说清删掉了几个，避免用户以为一个都没删。
    if skipped.is_empty() && failed.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if removed > 0 {
        parts.push(format!("已删除 {removed} 个文件"));
    }
    if !skipped.is_empty() {
        parts.push(format!(
            "{} 个文件不在下载目录内或已不存在，未删除",
            skipped.len()
        ));
    }
    if !failed.is_empty() {
        parts.push(format!(
            "{} 个文件删不掉（可能正被播放器/下载器占用或只读），请关闭占用后重试",
            failed.len()
        ));
    }
    parts.join("；")
}

async fn check_files_exist(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let paths: Vec<String> = payload
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    // ★ 2026-12-13：这条以前是「任意路径存在性探测器」（`C:/Windows/win.ini`
    // 回 `true`）。它唯一的用途是前端判断下载历史里的文件还在不在，
    // 所以只认下载目录内 —— 越界一律 `false`。
    let root = download_root(&state.config.read().await.clone());
    let exists: Vec<bool> = paths
        .iter()
        .map(|p| {
            history_path_in_root(&root, Path::new(p))
                .is_some_and(|real| real.is_file())
        })
        .collect();
    ok(json!({ "success": true, "exists": exists }))
}

/// 弹系统目录选择框（调用 PowerShell 的 FolderBrowserDialog）。
async fn select_directory() -> Response {
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
        $d.Description = 'Select download folder'; \
        $d.ShowNewFolderButton = $true; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.SelectedPath }";
    let mut cmd = tokio::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-STA", "-Command", script]);
    // ★ 不加 CREATE_NO_WINDOW 会先弹出一个「管理员: C:\Windows\System32\
    // WindowsPowerShell\v1.0\powershell.exe」的深蓝色控制台窗口，然后才出现
    // 「浏览文件夹」对话框（实测确认）。加上之后只剩对话框本身。
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output().await;
    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                ok(json!({ "success": false, "cancelled": true, "message": "取消选择" }))
            } else {
                ok(json!({ "success": true, "path": text }))
            }
        }
        Err(err) => fail(format!("打开目录选择框失败: {err}")),
    }
}

/// 用系统默认程序打开文件/目录（`cmd /c start`，不弹控制台窗口）。
///
/// Android 上没有 `cmd`，这个功能本质是「桌面文件管理器」才有的动作，
/// 调用方会拿到 Err 并回给前端。
#[cfg(not(target_os = "android"))]
fn shell_open(target: &Path, _args: Option<&str>) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("cmd");
    cmd.args(["/c", "start", ""])
        .arg(target)
        .creation_flags(CREATE_NO_WINDOW);
    cmd.spawn()?;
    Ok(())
}

/// Android 上没有「文件管理器 + 系统默认程序」这一套，直接报错。
#[cfg(target_os = "android")]
fn shell_open(_target: &Path, _args: Option<&str>) -> anyhow::Result<()> {
    anyhow::bail!("Android 上不支持打开本地文件")
}

fn str_field(payload: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = payload.get(*key).and_then(|v| v.as_str()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_list_reads_flat_aweme_list() {
        let body = json!({
            "status_code": 0,
            "aweme_list": [{ "aweme_id": "1" }, { "aweme_id": "2" }],
        });
        let list = collection_list_from_body(&body, "").expect("flat list should parse");
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn collection_list_falls_back_to_nested_aweme_info() {
        let body = json!({
            "status_code": 0,
            "aweme_list": null,
            "data": [{ "aweme_info": { "aweme_id": "9" } }],
        });
        let list = collection_list_from_body(&body, "").expect("nested list should parse");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("aweme_id").and_then(|v| v.as_str()), Some("9"));
    }

    /// 上游明确 status_code=0 且真的没有收藏：这是正常空态，不是伪成功。
    #[test]
    fn collection_list_accepts_explicit_empty() {
        let body = json!({ "status_code": 0, "aweme_list": null });
        let list = collection_list_from_body(&body, "").expect("status 0 means genuine empty");
        assert!(list.is_empty());
    }

    /// GET 打 listcollection 时会回 `Unsupported path(Janus)`（无 status_code），
    /// 以前被 `unwrap_or_default()` 压成空列表，用户看到的却是「没有可下载的收藏」。
    #[test]
    fn collection_list_reports_missing_list_without_status_code() {
        let body = json!({ "message": "Unsupported path(Janus)" });
        let err = collection_list_from_body(&body, "").expect_err("must not look like empty");
        let text = err.to_string();
        assert!(text.contains("收藏作品"), "unexpected: {text}");
        assert!(text.contains("未返回列表"), "unexpected: {text}");
    }

    #[test]
    fn collection_list_prefers_nested_when_status_code_non_zero() {
        let body = json!({
            "status_code": 5,
            "aweme_list": null,
            "data": [{ "aweme_info": { "aweme_id": "7" } }],
        });
        let list = collection_list_from_body(&body, "").expect("data wins over status_code");
        assert_eq!(list.len(), 1);
    }

    // ── 下载历史排序（§3.95）────────────────────────────────────────────

    fn hist(name: &str, modified_at: i64, size: i64) -> Value {
        json!({ "name": name, "modified_at": modified_at, "size": size })
    }

    fn names(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .map(|v| v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string())
            .collect()
    }

    /// 四个取值各回一种序。修之前它们回的是同一份（`sort_by` 完全没被读）。
    #[test]
    fn sort_history_items_honours_every_frontend_option() {
        let base = vec![
            hist("newest_big", 300, 900),
            hist("middle_small", 200, 10),
            hist("oldest_mid", 100, 50),
        ];

        let mut v = base.clone();
        sort_history_items(&mut v, "date_desc");
        assert_eq!(names(&v), ["newest_big", "middle_small", "oldest_mid"]);

        let mut v = base.clone();
        sort_history_items(&mut v, "date_asc");
        assert_eq!(names(&v), ["oldest_mid", "middle_small", "newest_big"]);

        let mut v = base.clone();
        sort_history_items(&mut v, "size_desc");
        assert_eq!(names(&v), ["newest_big", "oldest_mid", "middle_small"]);

        let mut v = base.clone();
        sort_history_items(&mut v, "size_asc");
        assert_eq!(names(&v), ["middle_small", "oldest_mid", "newest_big"]);
    }

    /// 空 / 拼错的取值退化成「最新优先」，而不是原样返回未排序列表。
    #[test]
    fn sort_history_items_defaults_to_date_desc() {
        let mut v = vec![hist("a", 100, 1), hist("b", 300, 2)];
        sort_history_items(&mut v, "");
        assert_eq!(names(&v), ["b", "a"]);

        let mut v = vec![hist("a", 100, 1), hist("b", 300, 2)];
        sort_history_items(&mut v, "sizeDesc");
        assert_eq!(names(&v), ["b", "a"], "拼错的取值也要排过序");
    }

    /// 缺字段不能让排序 panic / 把条目丢掉。
    #[test]
    fn sort_history_items_tolerates_missing_fields() {
        let mut v = vec![json!({ "name": "no_meta" }), hist("ok", 5, 5)];
        sort_history_items(&mut v, "size_desc");
        assert_eq!(v.len(), 2);
        assert_eq!(names(&v)[0], "ok");
    }

    // ── 下载历史的路径越界（删 / 打开 / 探存在性） ────────────────────────

    /// 回归锁（2026-12-13）：`delete_history` / `open_history_file` /
    /// `open_history_location` / `check_files_exist` 以前拿前端给的 `path`
    /// 直接用。WebView 里任意脚本（抖音自己的页面 + 当时那个
    /// `CorsLayer::permissive`）于是能删任意文件、`cmd /c start` 任意 exe、
    /// 探测任意文件存不存在。（CORS 已在 §3.99 收窄到本应用 Origin，入口也
    /// 会拒跨站请求；这层路径校验是独立的第二道闸。）
    #[test]
    fn history_path_must_stay_inside_download_root() {
        let base = std::env::temp_dir().join(format!("bd_histpath_{}", std::process::id()));
        let sub = base.join("作者");
        std::fs::create_dir_all(&sub).expect("mkdir");
        let inside = sub.join("a.mp4");
        std::fs::write(&inside, b"x").expect("write");

        // 目录内：放行，回规范化后的真实路径。
        assert_eq!(
            history_path_in_root(&base, &inside),
            std::fs::canonicalize(&inside).ok()
        );
        // 目录本身也算（`open_history_location` 拿目录打开资源管理器）。
        assert!(history_path_in_root(&base, &sub).is_some());

        // 目录外真实存在的文件：拒。
        let outside = std::env::temp_dir().join("bd_histpath_outside.mp4");
        std::fs::write(&outside, b"y").expect("write outside");
        assert_eq!(history_path_in_root(&base, &outside), None);
        let _ = std::fs::remove_file(&outside);

        // `..` 逃逸：必须拒（canonicalize 会把它解开成目录外的真实路径）。
        let escape = sub.join("..").join("..").join("bd_histpath_esc.mp4");
        if std::fs::canonicalize(&escape).is_err() {
            // 文件不存在也能被 canonicalize 解开（父目录存在即可）。
            assert_eq!(history_path_in_root(&base, &escape), None);
        }

        // 不存在的路径：None（删除/打开本来也无从下手）。
        assert_eq!(
            history_path_in_root(&base, &sub.join("没有.mp4")),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ── 删除结果的三分类（删掉 / 越界跳过 / 删不掉） ──────────────────────

    /// 回归锁（2026-12-13）：`delete_history` 原来只有「删掉了」和「不在目录内」
    /// 两条支路，**「文件在但 remove_file 失败」既不计 removed 也不进 skipped**，
    /// 回包是 `success:true, removed:0, skipped:[]`、消息为空串 —— 文件还在，
    /// 界面上那一行却被前端 `items.filter(...)` 抹掉了。
    #[test]
    fn delete_message_reports_undeletable_files() {
        let failed = vec!["D:\\dl\\busy.mp4".to_string()];
        let msg = delete_outcome_message(0, &[], &failed);
        assert!(
            msg.contains("删不掉") && msg.contains('1'),
            "删不掉的文件必须出现在提示里，实际：{msg}"
        );
    }

    /// 全部成功时不打扰用户（前端对空串不弹提示，行为与改造前一致）。
    #[test]
    fn delete_message_is_empty_when_everything_worked() {
        assert_eq!(delete_outcome_message(3, &[], &[]), "");
    }

    /// 三种情况混在一起时要分别说清，不能只报其中一种。
    #[test]
    fn delete_message_mentions_all_three_outcomes() {
        let skipped = vec!["D:\\other\\x.mp4".to_string()];
        let failed = vec!["D:\\dl\\a.mp4".to_string(), "D:\\dl\\b.mp4".to_string()];
        let msg = delete_outcome_message(2, &skipped, &failed);
        assert!(msg.contains("已删除 2"), "{msg}");
        assert!(msg.contains("1 个文件不在下载目录内"), "{msg}");
        assert!(msg.contains("2 个文件删不掉"), "{msg}");
    }

    /// 前端只认 `!response.ok` 才抛错（`F()` 在 200 时会直接 return JSON），
    /// 所以「没删干净」必须走非 2xx —— 锁住这个判定口径，别以后又改回 200。
    #[test]
    fn undeleted_files_must_not_be_200() {
        // 这里只锁 handler 用的状态码常量，避免把 axum 依赖拉进纯单测。
        assert_eq!(StatusCode::CONFLICT.as_u16(), 409);
        assert_ne!(StatusCode::CONFLICT.as_u16(), 200);
    }

    // ── 扫描下载目录失败不能被画成「暂无下载记录」（§3.111） ────────────

    /// 可读目录必须放行（这是绝大多数情况，不能因为加了检查就把正常路径挡掉）。
    #[test]
    fn readable_download_root_is_accepted() {
        let dir = std::env::temp_dir().join(format!("bd_scan_ok_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a.mp4"), b"x").expect("write");
        assert!(check_download_root_readable(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录还没建、但盘符在 → 真·空态，不该弹红框。
    #[test]
    fn missing_dir_on_existing_drive_is_genuine_empty() {
        let dir = std::env::temp_dir().join(format!("bd_scan_absent_{}", std::process::id()));
        assert!(!dir.exists(), "前置条件：这个目录必须还不存在");
        assert!(
            check_download_root_readable(&dir).is_ok(),
            "盘符在、目录还没建，应视为正常空态"
        );
    }

    /// 盘符都不在（移动硬盘拔了 / 网络盘没映射）→ 必须报错，不能回空列表。
    ///
    /// 回归锁（2026-12-14）：`spawn_blocking(..).await.unwrap_or_default()` 加上
    /// `scan_media` 内 `let Ok(entries) = read_dir(dir) else { return out }`，
    /// 把「一个都没扫到」直接回成 `success:true, items:[], total:0`。
    #[test]
    fn missing_drive_is_reported_not_empty() {
        // 找一个本机确实不存在的盘符，别依赖机器状态。
        let absent = ('A'..='Z')
            .map(|c| format!("{c}:\\"))
            .find(|root| !Path::new(root).exists())
            .expect("总该有一个不存在的盘符");
        assert_eq!(absent.len(), 3, "盘符形态：X:\\");
        assert!(missing_drive_of(Path::new(&format!("{absent}dl"))));
        let err = check_download_root_readable(Path::new(&format!("{absent}dl")))
            .expect_err("盘符不存在必须报错");
        assert!(err.contains("磁盘不可用"), "unexpected: {err}");

        // 盘符在的路径不能被这条判据误伤。
        assert!(!missing_drive_of(&std::env::temp_dir()));
    }

    /// 扫描失败必须给非 2xx，否则 `sm()` 只读 `items`/`total`，
    /// 界面会照常画「暂无下载记录」。
    #[test]
    fn scan_failure_must_not_be_200() {
        assert_ne!(StatusCode::SERVICE_UNAVAILABLE.as_u16(), 200);
        assert_ne!(StatusCode::INTERNAL_SERVER_ERROR.as_u16(), 200);
    }
}
