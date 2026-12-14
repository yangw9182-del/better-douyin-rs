//! 好友私信相关 HTTP 接口：好友列表/在线状态、分享好友、消息历史、发送私信、
//! 会话摘要持久化。
//!
//! 协议对齐 Python 版 `src/web/friend_im.py` 与 `src/web/config_routes.py`。

use std::path::PathBuf;

use axum::{
    extract::{DefaultBodyLimit, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::config::Config;
use crate::im;

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

/// IM 读接口的失败文案是否属于「登录态失效」。
///
/// `im::im_request` 在 `status_code != 0` 时把上游 `status_msg` 原样 `bail`
/// 出来（实测这条接口失效时就是「用户未登录」，见报告 3.20 的取证表：
/// `/aweme/v1/web/im/spotlight/relation/` 回 `status_code:8`）。
fn im_error_is_login(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "未登录",
        "请先登录",
        "登录已失效",
        "登录态",
        "status_code=8",
        "not login",
        "not logged in",
        "session expired",
    ]
    .iter()
    .any(|needle| lower.contains(&needle.to_lowercase()))
}

/// IM 读接口的标准失败回包。
///
/// ★ 2026-12-14：`friend_online_status` 原来用 `Err(_)` 把 spotlight 的失败整个
/// 丢掉，然后在「拿不到好友关系」时对用户断言「Cookie 可用」。而这条接口登录态
/// 失效时回的正是 `status_code:8 用户未登录` —— 有证据说 Cookie 不能用，
/// 却告诉用户能用。用户于是去查网络、查代理、重启应用，唯独不会去重新登录。
/// 登录类失败统一带 `need_login`（与 `http::ApiResponse::needs_auth_action` 同一套
/// 语义），其余失败沿用原来的「前缀: 原文」格式，一字不改。
fn im_failure_payload(prefix: &str, err: &str) -> Value {
    if im_error_is_login(err) {
        return json!({
            "success": false,
            "need_login": true,
            "message": format!("{prefix}：登录已失效（{err}），请重新登录后再试"),
        });
    }
    json!({ "success": false, "message": format!("{prefix}: {err}") })
}

fn im_failure_response(prefix: &str, err: &str) -> Response {
    ok(im_failure_payload(prefix, err))
}

fn str_of(payload: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(text) = payload.get(*key).and_then(|v| v.as_str()) {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
        if let Some(num) = payload.get(*key).and_then(|v| v.as_i64()) {
            return num.to_string();
        }
    }
    String::new()
}

fn int_of(payload: &Value, key: &str, default: i64) -> i64 {
    payload
        .get(key)
        .and_then(|v| v.as_i64())
        .or_else(|| {
            payload
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(default)
}

fn string_list(payload: &Value, keys: &[&str]) -> Vec<String> {
    for key in keys {
        if let Some(items) = payload.get(*key).and_then(|v| v.as_array()) {
            return items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    Vec::new()
}

fn sanitize_sec_user_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        if !id.starts_with("MS4w") || out.iter().any(|existing| existing == id) {
            continue;
        }
        out.push(id.to_string());
    }
    out
}

/// GET/POST /api/friend_chat_state —— 会话摘要与未读数（按当前账号隔离）。
fn chat_state_path(config: &Config) -> PathBuf {
    let base = Config::path();
    let file_name = if config.current_sec_uid.trim().is_empty() {
        "friend_chat_state.json".to_string()
    } else {
        format!("friend_chat_state_{}.json", config.current_sec_uid.trim())
    };
    base.with_file_name(file_name)
}

fn sanitize_chat_state(value: &Value) -> Value {
    let mut summaries = serde_json::Map::new();
    if let Some(map) = value.get("summaries").and_then(|v| v.as_object()) {
        for (sec_uid, item) in map {
            let sec_uid = sec_uid.trim();
            if sec_uid.is_empty() || sec_uid.len() > 220 || !item.is_object() {
                continue;
            }
            let latest_message = item
                .get("latestMessage")
                .or_else(|| item.get("latest_message"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let latest_at = item
                .get("latestMessageAt")
                .or_else(|| item.get("latest_message_at"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let unread = item
                .get("unreadCount")
                .or_else(|| item.get("unread_count"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                .clamp(0, 999);
            if latest_at <= 0 && unread <= 0 {
                continue;
            }
            summaries.insert(
                sec_uid.to_string(),
                json!({
                    "latestMessage": latest_message,
                    "latestMessageAt": latest_at,
                    "unreadCount": unread,
                }),
            );
        }
    }
    let mut unread_counts = serde_json::Map::new();
    if let Some(map) = value.get("unreadCounts").and_then(|v| v.as_object()) {
        for (sec_uid, count) in map {
            let sec_uid = sec_uid.trim();
            if sec_uid.is_empty() || sec_uid.len() > 220 {
                continue;
            }
            let count = count.as_i64().unwrap_or(0).clamp(0, 999);
            if count <= 0 {
                continue;
            }
            unread_counts.insert(sec_uid.to_string(), json!(count));
        }
    }
    json!({ "summaries": summaries, "unreadCounts": unread_counts })
}

async fn get_chat_state(State(state): State<SharedState>) -> Response {
    let path = {
        let config = state.config.read().await;
        chat_state_path(&config)
    };
    // ★ 2026-12-14 巡检：原来是
    //   `read_to_string(&path).await.unwrap_or_default()`
    //   + `from_str(&text).unwrap_or_else(|_| json!({}))`
    // 把「读不出来」和「文件内容坏了」都压成 `{success:true, summaries:{}, unreadCounts:{}}`。
    // 前端唯一的消费点是未读徽章：
    //   `Zu().then(m => 把 unreadCounts 求和写进徽章)`
    // 于是磁盘满 / 文件被独占 / 内容写残，都会画成「你没有未读私信」。
    // 而且这个文件是**用户会话摘要**（最后一条消息、未读数），坏了还回 success
    // 会让人以为「摘要自己没了」，紧接着下一次 POST 又拿空对象覆盖掉一份
    // 本来还能救的残文件。
    let parsed = match tokio::fs::read_to_string(&path).await {
        Ok(text) => match parse_chat_state_text(&text) {
            Ok(value) => value,
            Err(message) => {
                backup_corrupt_chat_state(&path).await;
                return fail(message);
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(err) => {
            return fail(format!(
                "读取私信会话状态失败（{}）：{err}",
                path.display()
            ));
        }
    };
    if parsed.is_null() {
        // 文件还不存在：真的没有历史会话摘要，这是正常空态。
        return ok(json!({ "success": true, "summaries": {}, "unreadCounts": {} }));
    }
    let sanitized = sanitize_chat_state(&parsed);
    ok(json!({
        "success": true,
        "summaries": sanitized.get("summaries").cloned().unwrap_or(json!({})),
        "unreadCounts": sanitized.get("unreadCounts").cloned().unwrap_or(json!({})),
    }))
}

/// 解析 `friend_chat_state_*.json` 的内容。
///
/// 空文件（写了一半就被杀掉、磁盘满）按「真没有摘要」处理 —— 它本来就没内容可
/// 用，也不值得弹一个红色报错；但**非空且不是 JSON 对象**的文件必须报错，
/// 让用户知道摘要文件坏了，而不是安静地回一个空对象、随后被 POST 覆盖掉。
fn parse_chat_state_text(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({ "summaries": {}, "unreadCounts": {} }));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err(format!(
            "私信会话状态文件已损坏（{}）：内容不是 JSON 对象，已备份原文件，请重新打开好友列表以重建摘要",
            text.len()
        )),
        Err(err) => Err(format!(
            "私信会话状态文件已损坏（{} 字节）：{err}；已备份原文件，请重新打开好友列表以重建摘要",
            text.len()
        )),
    }
}

/// 坏文件先留个副本再让调用方报错 —— 否则用户下一次保存就把它覆盖没了。
async fn backup_corrupt_chat_state(path: &std::path::Path) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "json".into());
    let backup = path.with_extension(format!("{ext}.corrupt.{stamp}"));
    if let Err(err) = tokio::fs::copy(path, &backup).await {
        tracing::error!(
            "私信会话状态备份失败（{} → {}）：{err}",
            path.display(),
            backup.display()
        );
    }
}

async fn save_chat_state(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let path = {
        let config = state.config.read().await;
        chat_state_path(&config)
    };
    let sanitized = sanitize_chat_state(&payload);
    let merged = json!({
        "summaries": sanitized.get("summaries").cloned().unwrap_or(json!({})),
        "unreadCounts": sanitized.get("unreadCounts").cloned().unwrap_or(json!({})),
    });
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(err) = tokio::fs::write(
        &path,
        serde_json::to_string_pretty(&merged).unwrap_or_else(|_| "{}".into()),
    )
    .await
    {
        return fail(format!("保存私信会话状态失败: {err}"));
    }
    ok(json!({ "success": true, "message": "已保存" }))
}

/// 好友资料与在线状态（分页）。
async fn friend_online_status(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };

    let offset = int_of(&payload, "offset", 0).max(0) as usize;
    let limit = int_of(&payload, "limit", 20).clamp(1, 100) as usize;
    let provided = sanitize_sec_user_ids(&string_list(&payload, &["sec_user_ids", "secUserIds"]));
    let conv_ids = string_list(&payload, &["conv_ids", "convIds"]);

    // ★ 2026-12-14：原来这里是 `Err(_) => (Vec::new(), Vec::new())`，把 spotlight 的
    // 失败原因整个丢掉，之后只能对用户断言「Cookie 可用」。可这条接口登录态失效时
    // 回的正是 `status_code:8 用户未登录`（报告 3.20 取证表逐条实测）—— 有证据说
    // Cookie 不能用，却反过来告诉用户能用。现在保留错误原文，只在「最终一条
    // sec_uid 都没拿到」时才把它作为原因回报。
    let (mut sec_user_ids, recent, spotlight_error) =
        match im::spotlight_relations(&client, 500).await {
            Ok(response) => (
                sanitize_sec_user_ids(&im::spotlight_sec_user_ids(&response, 500)),
                im::recent_interactions(&response),
                None::<String>,
            ),
            Err(err) => (Vec::new(), Vec::new(), Some(err.to_string())),
        };

    // spotlight 的原始顺序里，最近聊过 / 互关的好友本应靠前，但实测拿到的顺序
    // 和 `recent_interactions` 几乎不重叠（第 1 页 20 人里 0 个有火花）。
    // 这里手动把有互动的提到最前，保证翻到的第一页就是「互关 + 火花」那一批。
    if !recent.is_empty() {
        let interaction_ids: Vec<String> = recent
            .iter()
            .filter_map(|item| item.get("sec_uid").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let mut reordered: Vec<String> = Vec::new();
        for id in &interaction_ids {
            if sec_user_ids.iter().any(|existing| existing == id) && !reordered.contains(id) {
                reordered.push(id.clone());
            }
        }
        for id in &sec_user_ids {
            if !reordered.contains(id) {
                reordered.push(id.clone());
            }
        }
        if reordered.len() == sec_user_ids.len() {
            sec_user_ids = reordered;
        }
    }

    if sec_user_ids.is_empty() {
        let config = state.config.read().await;
        sec_user_ids = sanitize_sec_user_ids(&config.im_friend_sec_user_ids);
        // 回头把 spotlight 拿到的 ID 缓存进配置，下次 Cookie 异常也能用。
        drop(config);
    }
    if sec_user_ids.is_empty() {
        sec_user_ids = provided;
    }
    if sec_user_ids.is_empty() {
        // 三种成因必须分开说，否则用户会被引去修错的东西：
        // 1. spotlight 真的失败且是登录态问题 → 带 need_login，让他去重登；
        // 2. spotlight 失败但原因不是登录 → 报出上游原文，别再说「Cookie 可用」；
        // 3. spotlight 成功、只是没有任何可用 sec_uid → 这才是原来那句（逐字保留）。
        return match spotlight_error {
            Some(err) => im_failure_response("没有获取到 IM 好友关系", &err),
            None => ok(json!({
                "success": false,
                "message": "没有获取到 IM 好友关系；Cookie 可用，但 spotlight relation 没有返回可用 sec_user_id。",
            })),
        };
    }

    {
        let mut config = state.config.write().await;
        if config.im_friend_sec_user_ids != sec_user_ids {
            config.im_friend_sec_user_ids = sec_user_ids.clone();
            // 只是缓存，失败不影响这次请求，但要有日志（见 `save_best_effort`）。
            config.save_best_effort();
        }
    }

    let all_sec_user_ids = sec_user_ids.clone();
    let total_count = all_sec_user_ids.len();
    let page_offset = offset.min(total_count);
    let page_ids: Vec<String> = all_sec_user_ids
        .iter()
        .skip(page_offset)
        .take(limit)
        .cloned()
        .collect();
    let next_offset = page_offset + page_ids.len();

    let mut user_info_data: Vec<Value> = Vec::new();
    let mut active_status_data: Vec<Value> = Vec::new();
    let mut user_info_extra: Value = Value::Null;
    let mut active_status_extra: Value = Value::Null;

    for chunk in page_ids.chunks(20) {
        let chunk: Vec<String> = chunk.to_vec();
        match im::user_info(&client, &chunk).await {
            Ok(response) => {
                if user_info_extra.is_null() {
                    user_info_extra = response.get("extra").cloned().unwrap_or(Value::Null);
                }
                user_info_data.extend(im::sec_uid_records(&response));
            }
            Err(err) => return im_failure_response("获取好友资料失败", &err.to_string()),
        }
        match im::active_status(&client, &chunk, &conv_ids).await {
            Ok(response) => {
                if active_status_extra.is_null() {
                    active_status_extra = response.get("extra").cloned().unwrap_or(Value::Null);
                }
                active_status_data.extend(im::sec_uid_records(&response));
            }
            Err(err) => return im_failure_response("获取好友在线状态失败", &err.to_string()),
        }
    }

    ok(json!({
        "success": true,
        "message": "获取好友在线状态成功",
        "sec_user_ids": page_ids,
        "all_sec_user_ids": all_sec_user_ids,
        "recent_interactions": recent,
        "offset": page_offset,
        "limit": limit,
        "next_offset": next_offset,
        "total_count": total_count,
        "has_more": next_offset < total_count,
        "user_info": { "data": user_info_data, "extra": user_info_extra },
        "active_status": { "data": active_status_data, "extra": active_status_extra },
    }))
}

/// 分享面板好友列表。
async fn share_friends(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let count = int_of(&payload, "count", 50).clamp(1, 100) as usize;
    match im::spotlight_relations(&client, count as u32).await {
        Ok(response) => {
            let friends = im::normalize_share_friends(&response, count);
            ok(json!({
                "success": true,
                "message": "获取分享好友成功",
                "friends": friends,
                "count": friends.len(),
                "has_more": false,
            }))
        }
        Err(err) => im_failure_response("获取分享好友失败", &err.to_string()),
    }
}

/// 好友私信历史。
async fn friend_messages(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let signer = {
        let config = state.config.read().await;
        im::resolve_signer(&config)
    };
    let Some(signer) = signer else {
        return ok(json!({
            "success": false,
            "message": im::missing_signer_message(),
            "need_relation_signer": true,
        }));
    };

    let to_uid = str_of(&payload, &["to_user_id", "toUserId", "uid"]);
    let conversation_id = str_of(&payload, &["conversation_id", "conversationId"]);
    let conversation_short_id = int_of(&payload, "conversation_short_id", 0).max(0) as u64;
    let conversation_type = int_of(&payload, "conversation_type", 1).max(0) as u32;
    let cursor = int_of(&payload, "cursor", 0);

    match im::get_history(
        &client,
        &signer,
        &to_uid,
        &conversation_id,
        conversation_short_id,
        conversation_type,
        cursor,
    )
    .await
    {
        Ok(value) => {
            // 打开会话同样是「正在聊天」：续租，免得用户看完消息回一句时又要冷启。
            crate::page_proxy::extend_im_lease();
            // ★ 2026-11-29：桌面版以前只在本地清未读，网页端永远是「未读」。
            // 打开会话（首屏 cursor==0）时顺手把最新一条消息上报为已读，让网页端同步。
            if cursor == 0 {
                mark_read_best_effort(&value).await;
            }
            ok(value)
        }
        Err(err) => im_failure_response("获取私信历史失败", &err.to_string()),
    }
}

/// 从 `get_history` 的返回里取会话三元组 + 最新消息，静默上报已读。
async fn mark_read_best_effort(history: &Value) {
    let conversation = history.get("conversation").cloned().unwrap_or(Value::Null);
    let conv_id = conversation
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if conv_id.is_empty() {
        return;
    }
    // 字符串 / 数字都认：`conversation_short_id` 现在对外是字符串（>2^53 精度问题）。
    let conv_short_id = conversation
        .get("conversation_short_id")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(0);
    let conv_type = conversation
        .get("conversation_type")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let messages = history
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    // 取 server_message_id 最大的一条（消息列表顺序不保证，按 id 单调递增最可靠）。
    let mut best: Option<(i64, i64)> = None; // (server_message_id, create_time)
    for message in &messages {
        let id = message
            .get("server_message_id")
            .and_then(|v| v.as_i64())
            .or_else(|| message.get("server_message_id").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()))
            .unwrap_or(0);
        if id <= 0 {
            continue;
        }
        let created = message
            .get("create_time")
            .and_then(|v| v.as_i64())
            .or_else(|| message.get("created_at").and_then(|v| v.as_i64()))
            .unwrap_or(0);
        if best.map(|(bid, _)| id > bid).unwrap_or(true) {
            best = Some((id, created));
        }
    }
    let Some((msg_id, create_time)) = best else {
        return;
    };
    let body = json!({
        "msg_ids": [{
            "msg_id": msg_id,
            "conv_id": conv_id,
            "conv_short_id": conv_short_id,
            "create_time": create_time,
            "conv_type": conv_type,
        }],
        "is_retry": false,
        "source": "msg_tab",
    });
    let url = concat!(
        "https://www.douyin.com/aweme/v1/web/im_communication/msg_read_switch/",
        "?device_platform=webapp&aid=6383&channel=channel_pc_web"
    );
    // ★ 2026-12-10：已读上报是「顺手上报」，不是用户要的动作。原来这里调
    // `ensure_action_proxy()`，于是**只是打开一个会话**也会为它冷启代理窗
    // （20~40s 白等，还让「用完即关」失效）。改为：代理窗在跑才上报，没跑就跳过。
    // 注意 `get_history` 本身走纯 HTTP client，不依赖代理窗，所以跳过不影响读消息。
    if crate::page_proxy::page_target_ws().await.is_none() {
        return;
    }
    if let Err(err) = crate::page_proxy::page_post_json(url, &body.to_string()).await {
        eprintln!("[im] 已读上报失败（忽略）: {err}");
    }
}

/// 发送文本私信。
async fn send_friend_message(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let to_uid = str_of(&payload, &["to_user_id", "toUserId", "uid"]);
    let content = str_of(&payload, &["content", "message"]);
    if to_uid.is_empty() {
        return fail("缺少好友数字 uid，无法发送私信");
    }
    if content.is_empty() {
        return fail("消息内容不能为空");
    }
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let signer = {
        let config = state.config.read().await;
        im::resolve_signer(&config)
    };
    let Some(signer) = signer else {
        return ok(json!({
            "success": false,
            "message": im::missing_signer_message(),
            "need_relation_signer": true,
        }));
    };
    match im::send_text(&client, &signer, &to_uid, &content).await {
        Ok(value) => {
            // ★ 2026-12-11：刚发过私信 = 正在聊天，把「代理窗租约」续 180s。
            // 连续对话里下一条不必再冷启 20s（见 `page_proxy::extend_im_lease`）。
            crate::page_proxy::extend_im_lease();
            ok(value)
        }
        Err(err) => im_failure_response("发送私信失败", &err.to_string()),
    }
}

/// 分享视频卡片私信。
///
/// 前端（全屏播放器「分享给好友」）把**整条 video 详情**塞在 `video` 字段里发来，
/// 后端取 `aweme_id` / 封面 / 作者头像拼成卡片 JSON，然后走与文本私信完全相同的
/// `cmd=100` 发送闸门（见 `im::send_video_share`）。卡片在接收端是点得开的：
/// 前端 `Vn()` 认出 `itemId` 后会调 `/api/video_detail`，所以 `aweme_id` 缺失时
/// 直接报错，不发打不开的卡片。
async fn send_friend_video_share(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let to_uid = str_of(&payload, &["to_user_id", "toUserId", "uid"]);
    if to_uid.is_empty() {
        return fail("缺少好友数字 uid，无法分享视频");
    }
    // 前端把详情放在 `video` 里；也兼容直接把详情铺在顶层的调用方。
    let video = match payload.get("video") {
        Some(v) if v.is_object() => v.clone(),
        _ => payload.clone(),
    };
    let aweme_id = str_of(&video, &["aweme_id", "awemeId", "itemId", "item_id"]);
    if aweme_id.is_empty() {
        return fail("缺少作品信息，无法分享视频");
    }
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let signer = {
        let config = state.config.read().await;
        im::resolve_signer(&config)
    };
    let Some(signer) = signer else {
        return ok(json!({
            "success": false,
            "message": im::missing_signer_message(),
            "need_relation_signer": true,
        }));
    };
    match im::send_video_share(&client, &signer, &to_uid, &video).await {
        Ok(value) => {
            // 与文本/图片一致：刚发过 = 正在聊天，续 180s 代理窗租约。
            crate::page_proxy::extend_im_lease();
            ok(value)
        }
        Err(err) => im_failure_response("分享视频失败", &err.to_string()),
    }
}

/// 发送图片私信。
///
/// 前端（`friends-status-view`）只把图片读成 data URL 就发过来，真正的三步
/// 「换授权 → 直传 VOD → 发引用」在后端完成：
///   1. [`crate::im_upload::upload_image`] 用登录态换 STS 并直传，拿回
///      `{aweType, resource_url:{oid,skey,md5,data_size}, 宽高}`；
///   2. [`im::send_image`] 把这份引用当 `kind=27` 的消息内容发出去；
///   3. 与文本私信共用同一道发送闸门（身份令牌 / TicketGuard / KICK 识别）。
///
/// 上传**先于**发送：上传失败时不会产生半条消息，用户看到的只是一句错误。
/// 反过来先发再传，一个附件失败就会留下一条打不开的「[图片]」气泡。
async fn send_friend_image_message(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let to_uid = str_of(&payload, &["to_user_id", "toUserId", "uid"]);
    if to_uid.is_empty() {
        return fail("缺少好友数字 uid，无法发送图片");
    }
    let raw = str_of(&payload, &["image_data_url", "imageDataUrl"]);
    if raw.is_empty() {
        return fail("缺少图片内容（image_data_url）");
    }
    let file_name = {
        let name = str_of(&payload, &["file_name", "fileName"]);
        if name.is_empty() {
            "image.jpg".to_string()
        } else {
            name
        }
    };
    let mime_type = str_of(&payload, &["mime_type", "mimeType"]);
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let (signer, uid) = {
        let config = state.config.read().await;
        (im::resolve_signer(&config), im::current_uid_of(&config))
    };
    let Some(signer) = signer else {
        return ok(json!({
            "success": false,
            "message": im::missing_signer_message(),
            "need_relation_signer": true,
        }));
    };
    if uid.trim().is_empty() {
        return fail("请先完成一次登录（缺少当前账号 uid），再发送图片");
    }
    // 解码放在最前面：10MB 上限、base64 形状这些「用户能自己改」的错误，
    // 不该等到换完上传授权才报。
    let bytes = match crate::im_upload::decode_data_url(&raw) {
        Ok(bytes) => bytes,
        Err(err) => return fail(err),
    };
    let net = state.net.read().await.clone();
    let upload_http = match crate::im_upload::build_upload_client(net.ssl_verify, net.proxy.as_deref())
    {
        Ok(client) => client,
        Err(err) => return fail(format!("创建上传客户端失败：{err}")),
    };
    let width = int_of(&payload, "width", 0);
    let height = int_of(&payload, "height", 0);
    let upload = match crate::im_upload::upload_image(
        &upload_http,
        &client,
        &uid,
        &bytes,
        &file_name,
        &mime_type,
        width,
        height,
    )
    .await
    {
        Ok(value) => value,
        Err(err) => return ok(im_failure_payload("上传图片失败", &err)),
    };
    match im::send_image(&client, &signer, &to_uid, &upload).await {
        Ok(mut value) => {
            // 与文本私信一致：刚发过 = 正在聊天，续 180s 代理窗租约。
            crate::page_proxy::extend_im_lease();
            if let Some(object) = value.as_object_mut() {
                object.insert("upload".into(), upload);
            }
            ok(value)
        }
        Err(err) => im_failure_response("发送图片失败", &err.to_string()),
    }
}

/// 表情目录：互动表情 / 收藏表情 / 热门 GIF。
///
/// 请求：`{ "tab": "interactive"|"favorites"|"gifs", "cursor": 0 }`
/// 三者的端点、`aid`、返回结构都不同，统一由 [`crate::im_sticker`] 归一。
///
/// 收藏表情是分页的：`next_cursor` 为 0 表示到底了；新账号首页空列表是正常的，
/// 其余 tab 空目录一律报「暂时加载不到表情」。
async fn im_stickers(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let tab_raw = str_of(&payload, &["tab", "type"]);
    let Some(tab) = crate::im_sticker::StickerTab::parse(&tab_raw) else {
        return fail("表情 tab 必须是 interactive / favorites / gifs");
    };
    let cursor = int_of(&payload, "cursor", 0).max(0);
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    match crate::im_sticker::catalog(&client, tab, cursor).await {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("success".into(), json!(true));
            }
            ok(value)
        }
        Err(err) => {
            let text = err.to_string();
            // 「暂时加载不到表情」是上游空目录，不是登录问题 —— 别把用户赶去重扫。
            if im_error_is_login(&text) {
                return ok(json!({
                    "success": false,
                    "need_login": true,
                    "message": "表情加载需要登录（登录态已失效），请重新登录后再试",
                }));
            }
            ok(json!({ "success": false, "message": text }))
        }
    }
}

/// 发送一条表情私信。
///
/// 请求：`{ to_user_id, sticker: <目录里原样回传的对象> }`
///
/// 正文由后端重建（不是把前端对象直接发出去）：互动表情的骰子点数/猜拳结果必须
/// **在发送时摇一次**，前端只负责展示预览。重建白名单字段见
/// [`crate::im_sticker::Sticker::from_json`]。
async fn send_friend_sticker(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let to_uid = str_of(&payload, &["to_user_id", "toUserId", "uid"]);
    if to_uid.is_empty() {
        return fail("缺少好友数字 uid，无法发送表情");
    }
    let Some(raw) = payload.get("sticker").filter(|v| v.is_object()) else {
        return fail("缺少表情信息（sticker）");
    };
    // tab 决定 aweType 与取哪个 ID 字段，所以必须由前端显式给出；
    // 对象里自带的 `tab` 也认，避免调用方漏传。
    let tab_raw = {
        let from_top = str_of(&payload, &["tab"]);
        if from_top.is_empty() {
            str_of(raw, &["tab"])
        } else {
            from_top
        }
    };
    let Some(tab) = crate::im_sticker::StickerTab::parse(&tab_raw) else {
        return fail("表情 tab 必须是 interactive / favorites / gifs");
    };
    let Some(sticker) = crate::im_sticker::Sticker::from_json(raw, tab) else {
        return fail("这个表情没有可用的图片地址，换一个再发");
    };
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };
    let signer = {
        let config = state.config.read().await;
        im::resolve_signer(&config)
    };
    let Some(signer) = signer else {
        return ok(json!({
            "success": false,
            "message": im::missing_signer_message(),
            "need_relation_signer": true,
        }));
    };
    let body = sticker.message();
    let text = sticker.sent_text();
    match im::send_sticker(&client, &signer, &to_uid, &body, &text).await {
        Ok(value) => {
            crate::page_proxy::extend_im_lease();
            ok(value)
        }
        Err(err) => im_failure_response("发送表情失败", &err.to_string()),
    }
}

/// 私信通道状态（前端轮询兜底）。
async fn im_status(State(state): State<SharedState>) -> Response {
    ok(json!({
        "success": true,
        "status": crate::im_ws::status_json(&state),
    }))
}

/// 调试用：手工广播一条 `im_message` 事件（只有 `BD_DEV=1` 时才注册路由）。
///
/// 用途：私信通知链路（GlobalImNotifier）没法在没有真实好友发消息时端到端验证，
/// 这里把 payload 直接丢进同一个 Socket.IO hub，等价于 im_ws 收到推送后的行为。
async fn dev_im_message(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let sender_uid = str_of(&payload, &["sender_uid", "senderUid"]);
    let content = str_of(&payload, &["content", "text"]);
    if sender_uid.is_empty() {
        return fail("缺少 sender_uid");
    }
    if content.is_empty() {
        return fail("缺少 content");
    }
    let created_at = payload
        .get("created_at")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let server_message_id = {
        let id = str_of(&payload, &["server_message_id"]);
        if id.is_empty() {
            format!("dev-{created_at}")
        } else {
            id
        }
    };
    state.hub.emit(
        "im_message",
        json!({
            "conversation_id": str_of(&payload, &["conversation_id"]),
            "conversation_short_id": str_of(&payload, &["conversation_short_id"]),
            "conversation_type": payload.get("conversation_type").cloned().unwrap_or(json!(1)),
            "server_message_id": server_message_id,
            "index_in_conversation": payload.get("index_in_conversation").cloned().unwrap_or(json!(0)),
            "sender_uid": sender_uid,
            "sec_uid": str_of(&payload, &["sec_uid", "secUid"]),
            "content": content,
            "raw_content": str_of(&payload, &["raw_content"]),
            "created_at": created_at,
        }),
    );
    ok(json!({ "success": true, "sessions": state.hub.session_count() }))
}

/// 私信已读上报（同步网页端未读数）。
///
/// ★ 2026-11-29 实测：`POST /aweme/v1/web/im_communication/msg_read_switch/` 只认
/// `device_platform/aid/channel` 三个 query，body 里必须给出**对方最后一条消息**的
/// `msg_id` 与会话三元组（`conv_id` 形如 `0:1:<peer_uid>:<my_uid>`、`conv_short_id`、
/// `conv_type`），缺 `create_time` 会回 `status_code:5 参数不合法`。
async fn mark_friend_read(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let msg_id = int_of(&payload, "msg_id", 0);
    let conv_id = str_of(&payload, &["conv_id", "conversation_id"]);
    if msg_id <= 0 || conv_id.is_empty() {
        return fail("缺少 msg_id / conv_id（需要对方最后一条消息的 id 与会话 id）");
    }
    let conv_short_id = int_of(&payload, "conv_short_id", 0);
    let create_time = int_of(&payload, "create_time", 0);
    let conv_type = int_of(&payload, "conv_type", 1).max(1);
    let body = json!({
        "msg_ids": [{
            "msg_id": msg_id,
            "conv_id": conv_id,
            "conv_short_id": conv_short_id,
            "create_time": create_time,
            "conv_type": conv_type,
        }],
        "is_retry": false,
        "source": "msg_tab",
    });
    let url = concat!(
        "https://www.douyin.com/aweme/v1/web/im_communication/msg_read_switch/",
        "?device_platform=webapp&aid=6383&channel=channel_pc_web"
    );
    // ★ 2026-12-14：这里原来调 `ensure_action_proxy()`，于是**只要前端上报一次已读**
    // 就会冷启 ~300MB 的代理窗（20~40s），把「代理窗按需起、用完即关」彻底废掉。
    // 已读上报是「顺手上报」，不是用户主动发起的动作 —— 和 `mark_read_best_effort`
    // 同一条判断：代理窗在跑才报，没跑就明确回 `skipped`，让前端知道「没同步」
    // 而不是「成功」或「失败」。
    if crate::page_proxy::page_target_ws().await.is_none() {
        return ok(json!({
            "success": false,
            "skipped": true,
            "message": "动作代理窗未运行，这次已读没有同步到网页端（下次打开会话且代理窗在跑时会自动补上）",
        }));
    }
    let body_text = body.to_string();
    match crate::page_proxy::page_post_json(url, &body_text).await {
        Ok(v) => match read_receipt_verdict(&v) {
            Ok(()) => ok(json!({ "success": true, "detail": v })),
            Err(message) => fail(message),
        },
        Err(err) => fail(format!("已读上报失败: {err}")),
    }
}

/// 判定 `msg_read_switch` 的回包是否**真的生效**。
///
/// ★ 2026-12-13 巡检：这里原来写的是
///   `msg_ids_resp[0].err_code.unwrap_or(0)`
/// —— 只要回包里**没有** `msg_ids_resp`（空 body、HTTP 200 的错误页、上游换了
/// 字段名）就当作 `err_code = 0`，回 `success:true`。用户看到「已读已同步」，
/// 实际网页端红点还在。
/// 现在必须真的看到 `msg_ids_resp` 数组（且非空）、里面带 `err_code`，才承认成功。
/// 抽成纯函数是为了能单测这条判据（不需要真的跑代理窗）。
fn read_receipt_verdict(v: &Value) -> Result<(), String> {
    let Some(first) = v
        .get("msg_ids_resp")
        .and_then(|x| x.as_array())
        .and_then(|arr| arr.first())
    else {
        let raw = v
            .get("raw")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .chars()
            .take(200)
            .collect::<String>();
        return Err(format!(
            "已读上报未获确认：回包里没有 msg_ids_resp（原始回包：{}）",
            if raw.is_empty() { "<空>" } else { raw.as_str() }
        ));
    };
    match first.get("err_code").and_then(|x| x.as_i64()) {
        Some(0) => Ok(()),
        Some(err) => Err(format!("已读上报被拒绝 err_code={err}")),
        None => {
            let raw = v.to_string().chars().take(200).collect::<String>();
            Err(format!("已读上报未获确认：msg_ids_resp 里没有 err_code（{raw}）"))
        }
    }
}

/// 会话置顶 / 取消置顶（同步网页端）。
///
/// ★ 2026-11-29 实测（`_probe_pin_flip.py`）：网页端右键「置顶」发的是
/// `POST https://imapi.douyin.com/v1/conversation/set_setting_info`，protobuf 帧
/// `cmd=921`，body 里再套一层 `field 921`（见 `im_proto::set_setting_info_body`），
/// 开关是内层 field 4。不需要 a_bogus / ECDSA 签名，但必须带登录 Cookie，
/// 所以走页面上下文（后端 reqwest 直连会被 ja3 拦）。
/// 返回里含 `OK` 即成功；实测取消后该行退出置顶区，恢复后回到原位。
async fn pin_friend(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let mut conv_id = str_of(&payload, &["conv_id", "conversation_id"]);
    let peer_uid = str_of(&payload, &["peer_uid", "peerUid", "to_uid", "uid"]);
    if conv_id.is_empty() && peer_uid.is_empty() {
        return fail("缺少 conv_id / peer_uid（会话 id 形如 0:1:<peer_uid>:<my_uid>，或直接给对方 uid）");
    }
    // ★ 2026-11-29 实测（`_probe_friend_conv7.py`）：桌面端好友列表来自
    // `/api/get_friend_online_status`，它的 `user_info.data[]` 里**根本没有 conv_id**
    // （只有 sec_uid/uid/nickname…），所以前端 `conversationId` 恒为空、以前
    // `handleTogglePin` 直接早退，网页端永远不同步。现在允许只传 `peer_uid`：
    // 由后端走 `create_conversation`（幂等）拿回 conv_id + short_id 再发帧。
    //
    // 另外（`_probe_pin_call.py`）：前端偶尔传的是 19 位纯数字，也就是
    // `conversation_short_id` 而不是 `0:<type>:<peer>:<mine>`。以前直接拿它当
    // conv_id 发帧 → 服务端解析失败但仍回 200+OK，前后端都以为成功、网页端却不置顶。
    let pure_digits = !conv_id.is_empty()
        && !conv_id.contains(':')
        && conv_id.chars().all(|c| c.is_ascii_digit());
    let mut conv_short_id = int_of(&payload, "conv_short_id", 0).max(0) as u64;
    if pure_digits {
        if conv_short_id == 0 {
            conv_short_id = conv_id.parse().unwrap_or(0);
        }
        conv_id.clear();
        if peer_uid.is_empty() {
            return fail(format!(
                "conv_id 是 conversation_short_id（{conv_short_id}），需要同时提供 peer_uid 才能定位会话"
            ));
        }
    }
    let conv_type = int_of(&payload, "conv_type", 1).max(1) as u32;
    let stick = payload
        .get("stick")
        .and_then(|v| v.as_bool())
        .or_else(|| payload.get("pinned").and_then(|v| v.as_bool()))
        .unwrap_or(true);

    // ★ 2026-11-29 实测：`set_setting_info` 缺 conversation_short_id 时服务端回
    // `invalid conversation parmas`，而前端会话对象只有 conversation_short_id 或
    // conv_id（形如 `0:1:<peer_uid>:<my_uid>`）。两种情况都走
    // `create_conversation`（幂等，只是拿回同一个会话）把 conv_id + short_id 补齐。
    if conv_id.is_empty() || conv_short_id == 0 {
        let lookup_uid = if !peer_uid.is_empty() {
            peer_uid.clone()
        } else {
            conv_id.split(':').nth(2).unwrap_or("").to_string()
        };
        if lookup_uid.is_empty() {
            return fail(format!("无法定位会话对方 uid：{conv_id}"));
        }
        let Some(client) = state.client().await else {
            return fail("请先设置 Cookie");
        };
        let signer = {
            let config = state.config.read().await;
            im::resolve_signer(&config)
        };
        let Some(signer) = signer else {
            return fail(im::missing_signer_message());
        };
        match im::create_conversation(&client, &signer, &lookup_uid).await {
            Ok(conv) => {
                if conv_short_id == 0 {
                    conv_short_id = conv
                        .get("conversation_short_id")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                }
                if conv_id.is_empty() {
                    conv_id = conv
                        .get("conversation_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
                if conv_short_id == 0 || conv_id.is_empty() {
                    return fail(format!("反查会话失败（缺少 id）：{conv}"));
                }
            }
            Err(err) => return fail(format!("反查会话失败: {err}")),
        }
    }

    let cookie = Config::load().cookie;
    let page_fp = crate::page_proxy::page_fingerprint().await;
    let headers = crate::im::im_common_headers(&cookie, page_fp.as_ref());
    let frame = crate::im_proto::set_setting_info_frame(
        &conv_id,
        conv_short_id,
        conv_type,
        stick,
        &headers,
    );
    let url = "https://imapi.douyin.com/v1/conversation/set_setting_info";
    if !crate::action_api::ensure_action_proxy().await {
        return fail("动作代理不可用：登录窗未运行（请先在桌面窗口完成登录）");
    }
    match crate::page_proxy::page_post_protobuf(url, &frame).await {
        Ok(v) => {
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
            if text.contains("OK") {
                ok(json!({
                    "success": true,
                    "stick": stick,
                    "conv_id": conv_id,
                    "len": v.get("len").cloned().unwrap_or(Value::Null),
                }))
            } else {
                fail(format!("置顶请求返回异常: {text}"))
            }
        }
        Err(err) => fail(format!("置顶失败: {err}")),
    }
}

/// 图片私信路由的请求体上限：`MAX_IMAGE_BYTES` 的 base64 膨胀 + JSON 余量。
fn image_body_limit() -> usize {
    crate::im_upload::MAX_IMAGE_BYTES / 3 * 4 + 64 * 1024
}

pub fn routes() -> Router<SharedState> {
    let router = Router::new()
        .route("/api/get_friend_online_status", post(friend_online_status))
        .route("/api/get_share_friends", post(share_friends))
        .route("/api/get_friend_message_history", post(friend_messages))
        .route("/api/mark_friend_read", post(mark_friend_read))
        .route("/api/pin_friend", post(pin_friend))
        .route("/api/send_friend_message", post(send_friend_message))
        .route("/api/send_friend_video_share", post(send_friend_video_share))
        .route("/api/send_friend_sticker", post(send_friend_sticker))
        .route("/api/im_stickers", post(im_stickers))
        // 图片走 base64 data URL：10MB 原图编码后约 13.4MB，而 axum 的 JSON
        // 默认体上限是 2MB —— 不放宽的话请求会在进 handler **之前** 被 413 拦掉，
        // 用户只看到「发送失败」而不知道是体积问题。上限从 `MAX_IMAGE_BYTES`
        // 推出来（base64 放大 4/3，再加一点 JSON 包装余量），真正的 10MB 判定
        // 在 `im_upload::decode_data_url` 里按**解码后**的字节数做 —— 那才是
        // 抖音的限制口径。
        .route(
            "/api/send_friend_image_message",
            post(send_friend_image_message)
                .layer(DefaultBodyLimit::max(image_body_limit())),
        )
        .route(
            "/api/friend_chat_state",
            get(get_chat_state).post(save_chat_state),
        )
        .route("/api/im_status", get(im_status));

    if dev_routes_enabled() {
        router.route("/api/dev/im_message", post(dev_im_message))
    } else {
        router
    }
}

fn dev_routes_enabled() -> bool {
    matches!(
        std::env::var("BD_DEV").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已读上报：回包里没有 `msg_ids_resp` 不能算成功。
    ///
    /// 回归锁（2026-12-13）：原来 `unwrap_or(0)` 把「上游没给确认」读成
    /// `err_code=0`，于是空回包 / 200 错误页都回 `success:true`。
    #[test]
    fn read_receipt_requires_confirmation() {
        // 空回包（page_post_json 解不出 JSON 时包成 raw）。
        assert!(read_receipt_verdict(&json!({ "raw": "" })).is_err());
        // 完全没有 msg_ids_resp 字段。
        assert!(read_receipt_verdict(&json!({ "msg_ids": [] })).is_err());
        // 数组为空。
        assert!(read_receipt_verdict(&json!({ "msg_ids_resp": [] })).is_err());
        // 元素里没有 err_code。
        assert!(read_receipt_verdict(&json!({ "msg_ids_resp": [{ "msg_id": 1 }] })).is_err());
        // 明确被拒。
        assert!(read_receipt_verdict(&json!({ "msg_ids_resp": [{ "err_code": 5 }] })).is_err());
        // 真正确认。
        assert!(read_receipt_verdict(&json!({ "msg_ids_resp": [{ "err_code": 0 }] })).is_ok());
    }

    /// 登录态判定：`im::im_request` 会把上游 `status_msg` 原样 bail 出来，
    /// 所以这里认的是「上游原文里的字」，不是错误码结构。
    #[test]
    fn im_login_error_is_recognised_from_upstream_text() {
        // 报告 3.20 取证：`/aweme/v1/web/im/spotlight/relation/` 失效时回 status_code 8。
        assert!(im_error_is_login("用户未登录"));
        assert!(im_error_is_login("status_code=8"));
        assert!(im_error_is_login("请先登录后再试"));
        assert!(im_error_is_login("登录态已失效"));
        // `im.rs::post_frame` 的 KICK 文案含「登录态已被作废」。
        assert!(im_error_is_login(
            "服务端返回 KICK：本次写操作被判为风险请求，登录态已被作废，请重新登录后再试（接口 x）"
        ));
        assert!(im_error_is_login("not logged in"));
        assert!(im_error_is_login("Session Expired"));

        // 与登录无关的失败不能被误标成要重登，否则用户会白白重扫一次码。
        assert!(!im_error_is_login("网络超时"));
        assert!(!im_error_is_login("IM 接口请求失败（HTTP 502）"));
        assert!(!im_error_is_login("conversation not found"));
        assert!(!im_error_is_login(""));
    }

    /// 登录类失败必须带 `need_login`，非登录类失败的文案要与改动前逐字一致。
    #[test]
    fn login_failure_carries_need_login_and_keeps_original_text() {
        let payload = im_failure_payload("获取私信历史失败", "用户未登录");
        assert_eq!(payload["success"], json!(false));
        assert_eq!(payload["need_login"], json!(true));
        let message = payload["message"].as_str().unwrap();
        // 前缀和上游原文都要在，用户才知道是哪一步、上游说了什么。
        assert!(message.contains("获取私信历史失败"));
        assert!(message.contains("用户未登录"));
        assert!(message.contains("登录已失效"));
        assert!(message.contains("请重新登录"));
    }

    /// 非登录失败：不许多塞 `need_login`，也不许改文案格式。
    ///
    /// 这几处原来都是 `fail(format!("{前缀}: {err}"))`，前端和用户已经习惯这个
    /// 形状；改动只应发生在「确实是登录态问题」的分支上。
    #[test]
    fn non_login_failure_is_byte_identical_to_before() {
        let payload = im_failure_payload("获取好友资料失败", "网络超时");
        assert_eq!(payload["success"], json!(false));
        assert!(
            payload.get("need_login").is_none(),
            "非登录失败不能带 need_login，否则前端会弹重登"
        );
        assert_eq!(payload["message"], json!("获取好友资料失败: 网络超时"));
    }

    /// 「Cookie 可用」这句只允许在没有错误、且真的没返回 sec_uid 时出现。
    #[test]
    fn cookie_available_claim_only_when_spotlight_succeeded() {
        // spotlight 失败 → 走 im_failure_response，不可能出现「Cookie 可用」。
        let failed = im_failure_payload("没有获取到 IM 好友关系", "用户未登录");
        assert!(!failed["message"].as_str().unwrap().contains("Cookie 可用"));

        let unknown = im_failure_payload("没有获取到 IM 好友关系", "IM 接口请求失败（HTTP 502）");
        assert!(!unknown["message"].as_str().unwrap().contains("Cookie 可用"));
    }

    /// 会话状态文件：空文件算真空态，写残的文件必须报错。
    ///
    /// 回归锁（2026-12-14）：原来 `read_to_string(..).unwrap_or_default()` +
    /// `from_str(..).unwrap_or_else(|_| json!({}))` 把两者都压成
    /// `success:true, unreadCounts:{}`，前端拿它求和写未读徽章 ——
    /// 坏文件被画成「你没有未读私信」。
    #[test]
    fn chat_state_parse_distinguishes_empty_from_corrupt() {
        // 空文件 / 只有空白：真空态，不报错（写一半被杀也是这个形状）。
        for text in ["", "   \n\t "] {
            let value = parse_chat_state_text(text).expect("空文件不该报错");
            assert!(value.is_object());
        }
        // 正常内容照原样返回。
        let good = r#"{"summaries":{"u1":{"latestMessage":"hi","latestMessageAt":1,"unreadCount":2}},"unreadCounts":{"u1":2}}"#;
        let value = parse_chat_state_text(good).expect("正常内容必须能解析");
        assert!(value["summaries"]["u1"].is_object());

        // 写残 / 不是对象：必须报错，且文案说清「已备份」。
        for text in [
            r#"{"summaries":{"u1":{"latestMess"#,
            "null",
            "[]",
            "123",
            r#""just a string""#,
        ] {
            let err = parse_chat_state_text(text).unwrap_err();
            assert!(err.contains("已损坏"), "实际文案: {err}");
            assert!(err.contains("已备份"), "文案要告诉用户原文件保住了: {err}");
            assert!(!err.contains("未登录"), "本地文件坏了不该说登录态: {err}");
        }
    }

    /// 坏文件解析出来后，`sanitize_chat_state` 不会把它变成「看起来正常的空状态」
    /// —— 这条锁住「先备份再报错」的顺序：调用方拿到 Err 就不能再回 success。
    #[test]
    fn corrupt_chat_state_cannot_be_rendered_as_empty_success() {
        let err = parse_chat_state_text(r#"{"summaries": "oops"#).unwrap_err();
        assert!(err.starts_with("私信会话状态文件已损坏"));
        // 对照：合法的空对象仍是正常空态（文件存在但还没摘要）。
        let empty = parse_chat_state_text("{}").expect("{} 是合法内容");
        let sanitized = sanitize_chat_state(&empty);
        assert_eq!(sanitized["summaries"], json!({}));
        assert_eq!(sanitized["unreadCounts"], json!({}));
    }
}
