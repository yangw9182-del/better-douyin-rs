//! 直播相关的 HTTP 接口：房间流地址、弹幕轮询、福袋、分类/分区列表。
//!
//! 这一层只做「解析入参 → 调用 `crate::live` → 包成前端约定的 JSON」，协议细节都在
//! `crate::live` 里（那里的纯函数带单测）。
//!
//! ★ 轮询游标是**服务端状态**：抖音的 `/webcast/im/fetch/` 每次都要把上一批的
//! `cursor` 与 `internal_ext` 带上，丢了就等于从头开始。所以这里按 `room_id` 维护
//! 一组 `LivePoller`，前端只要反复打同一个接口即可。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::live;

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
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

fn int_of(payload: &Value, keys: &[&str], default: i64) -> i64 {
    for key in keys {
        if let Some(v) = payload.get(*key) {
            if let Some(n) = v.as_i64() {
                return n;
            }
            if let Some(n) = v.as_str().and_then(|s| s.parse().ok()) {
                return n;
            }
        }
    }
    default
}

/// 轮询器表。进程内全局，按 room_id 区分；同一房间的并发轮询由 `Mutex` 串行化
/// （cursor 必须串行推进，并发请求只会互相覆盖）。空闲超过 5 分钟的条目在下次
/// 访问时被清掉，避免转发室换行时无限增长。
fn pollers() -> &'static Mutex<HashMap<String, (live::LivePoller, i64)>> {
    static POLLERS: OnceLock<Mutex<HashMap<String, (live::LivePoller, i64)>>> = OnceLock::new();
    POLLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

const POLLER_TTL_SECS: i64 = 300;

fn message_json(message: &live::LiveMessage) -> Value {
    json!({
        "id": message.id.to_string(),
        "user": message.user,
        "text": message.text,
        "gift_count": message.gift_count,
        "badges": message.badges.iter().map(|b| json!({
            "kind": b.kind,
            "label": b.label,
        })).collect::<Vec<_>>(),
        "lottery": {
            "id": message.lottery.id.to_string(),
            "draw_at": message.lottery.draw_at,
            "prize": message.lottery.prize,
        },
    })
}

async fn client_or_fail(
    state: &SharedState,
) -> Result<crate::http::DouyinClient, Response> {
    match state.client().await {
        Some(client) => Ok(client),
        None => Err(fail("请先设置Cookie")),
    }
}

/// 按 web_rid 拿直播间信息（含全部码率档位与 HLS/FLV 地址）。
async fn live_room(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    if web_rid.is_empty() {
        return fail("缺少 web_rid");
    }
    let client = match client_or_fail(&state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match live::live_room(&client, &web_rid).await {
        Ok(info) => {
            let mut body = info.to_json();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("success".into(), Value::Bool(true));
            }
            ok(body)
        }
        Err(err) => fail(err),
    }
}

/// 拉一批直播弹幕。同一房间反复调用即持续轮询（游标在服务端保存）。
async fn live_messages(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    let room_id = str_of(&payload, &["room_id", "roomId"]);
    if room_id.is_empty() {
        return fail("缺少 room_id（先用 /api/live_room 拿到）");
    }
    let client = match client_or_fail(&state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let key = room_id.clone();
    // ★ 轮询必须串行：cursor 是这条流的水位线。做法是「把轮询器从表里取出来」而不是
    // 在 await 期间握着锁 —— `std::sync::MutexGuard` 不是 Send，握到 await 里
    // axum 的 handler future 就不满足 Send，编译直接过不去；而且同一房间两个并发
    // 请求也会互相等待。取出后用「后写回」的方式保住游标，取不到的并发请求从头开始，
    // 是能接受的退化（参考项目本身也是单房间串行调用）。
    let taken = {
        let mut guard = pollers().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = now_secs();
        guard.retain(|_, (_, last)| now - *last <= POLLER_TTL_SECS);
        guard.remove(&key)
    };
    let mut poller = match taken {
        Some((poller, _)) => poller,
        None => live::LivePoller::new(&web_rid, &room_id),
    };
    let result = poller.poll(&client).await;

    match result {
        Ok((messages, wait)) => {
            if let Ok(mut guard) = pollers().lock() {
                guard.insert(key, (poller, now_secs()));
            }
            let out: Vec<Value> = messages.iter().map(message_json).collect();
            ok(json!({
                "success": true,
                "messages": out,
                "wait_ms": wait.as_millis() as u64,
            }))
        }
        // 出错就把游标丢掉：下一次从头开始，别拿一个可能已失效的水位线继续。
        Err(err) => fail(err),
    }
}

/// 当前进行中的福袋（没有就 `id: "0"`）。
async fn live_lottery(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let room_id = str_of(&payload, &["room_id", "roomId"]);
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    if room_id.is_empty() {
        return fail("缺少 room_id");
    }
    let client = match client_or_fail(&state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let room = live::LiveRoomInfo {
        room_id,
        web_rid,
        ..Default::default()
    };
    match live::live_lottery(&client, &room).await {
        Ok(lottery) => ok(json!({
            "success": true,
            "id": lottery.id.to_string(),
            "draw_at": lottery.draw_at,
            "prize": lottery.prize,
        })),
        Err(err) => fail(err),
    }
}

/// 直播分类导航（抓不到就回内置默认值，永远有内容）。
async fn live_categories(State(state): State<SharedState>) -> Response {
    let categories = match state.client().await {
        Some(client) => live::live_categories(&client).await,
        None => live::default_live_categories(),
    };
    let list: Vec<Value> = categories.iter().map(|c| c.to_json()).collect();
    ok(json!({ "success": true, "data": list }))
}

/// 某个分区下的直播间列表。不传 partition 就是首页推荐。
async fn live_partition_rooms(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let parent = live::LivePartition {
        id: str_of(&payload, &["partition_id", "partitionId"]),
        kind: int_of(&payload, &["partition_type", "partitionType"], 4),
        title: String::new(),
    };
    let sub = live::LivePartition {
        id: str_of(&payload, &["sub_partition_id", "subPartitionId"]),
        kind: int_of(&payload, &["sub_partition_type", "subPartitionType"], 1),
        title: String::new(),
    };
    let offset = int_of(&payload, &["offset"], 0);
    let count = int_of(&payload, &["count"], 15).clamp(1, 50);
    let client = match client_or_fail(&state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if parent.id.is_empty() {
        return fail("缺少 partition_id（首页推荐暂未接入，请先选一个分类）");
    }
    match live::live_partition_rooms(&client, &parent, &sub, offset, count).await {
        Ok((rooms, next_offset)) => {
            let list: Vec<Value> = rooms.iter().map(|r| r.to_json()).collect();
            ok(json!({
                "success": true,
                "data": list,
                "offset": next_offset,
                "has_more": next_offset > offset && !list.is_empty(),
            }))
        }
        Err(err) => fail(err),
    }
}

/// 直播首页推荐流（`/webcast/feed/`，走 www 域，不是 live 域）。
async fn live_home_rooms(State(state): State<SharedState>) -> Response {
    let client = match client_or_fail(&state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match live::live_home_rooms(&client).await {
        Ok(rooms) => {
            let list: Vec<Value> = rooms.iter().map(|r| r.to_json()).collect();
            ok(json!({ "success": true, "data": list, "has_more": !list.is_empty() }))
        }
        Err(err) => fail(err),
    }
}

/// 从手机分享过来的文案/链接解析直播间号（`live.douyin.com/123`、`v.douyin.com/xxx`、
/// 或者一整段带 `【主播昵称】` 的分享文案）。
///
/// 这一步不需要 Cookie：分享落地页是公开的，所以**不经过 `client_or_fail`**
/// —— 用户还没登录时也应该能看到「这是谁的直播」。
async fn live_share(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let text = str_of(&payload, &["text", "url", "share", "content"]);
    if text.is_empty() {
        return fail("请粘贴直播分享链接或文案");
    }
    // 用当前生效的网络选项（代理/证书校验与其它请求一致，否则同一台机器上
    // 别的接口能通、这个接口不通）。
    let net = state.net.read().await.clone();
    match crate::share::resolve_live_share(&net, &text).await {
        Ok(share) => ok(json!({
            "success": true,
            "web_rid": share.web_rid,
            "room_id": share.room_id,
            "author": share.nickname,
        })),
        Err(err) => fail(err),
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/live_room", post(live_room))
        .route("/api/live_messages", post(live_messages))
        .route("/api/live_lottery", post(live_lottery))
        .route("/api/live_categories", get(live_categories))
        .route("/api/live_partition_rooms", post(live_partition_rooms))
        .route("/api/live_home_rooms", get(live_home_rooms))
        .route("/api/live_share", post(live_share))
}
