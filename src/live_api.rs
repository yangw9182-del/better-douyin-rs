//! 直播相关的 HTTP 接口：房间流地址、弹幕轮询、福袋、分类/分区列表。
//!
//! 这一层只做「解析入参 → 调用 `crate::live` → 包成前端约定的 JSON」，协议细节都在
//! `crate::live` 里（那里的纯函数带单测）。
//!
//! ★ 轮询游标是**服务端状态**：抖音的 `/webcast/im/fetch/` 每次都要把上一批的
//! `cursor` 与 `internal_ext` 带上，丢了就等于从头开始。所以这里按 `room_id` 维护
//! 一组 `LivePoller`，前端只要反复打同一个接口即可。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::live;
use crate::live_ws;

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

/// 需要给出 HTTP 状态码的失败（目前只有 HLS 转发用：上游 403 要和本地 400 分开，
/// 否则前端无法区分「链接过期」和「参数写错」）。
fn fail_code(code: StatusCode, message: impl Into<String>) -> Response {
    let mut resp = Json(json!({ "success": false, "message": message.into() })).into_response();
    *resp.status_mut() = code;
    resp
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
///
/// ★ 推送优先：这个房间的 WS 信道一旦连上（`live_ws`），这里就直接读本地缓冲，
/// **不打上游**。连不上/断了/签名失败时才退回 HTTP 轮询 —— 两条路对前端是同一个
/// 接口、同一份 `{messages, wait_ms}`，前端一行都不用改。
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

    // ① 已经有信道并且还活着：直接吐缓冲。空消息是正常情况（这 2 秒没人说话），
    //    不能用「空 = 没连上」来判断，否则会退化成每个 tick 都多打一次轮询。
    if let Some(channel) = live_ws::channel(&room_id) {
        if channel.live() {
            let messages = channel.drain();
            return ok(json!({
                "success": true,
                "source": "ws",
                "messages": messages.iter().map(message_json).collect::<Vec<_>>(),
                "wait_ms": 2000,
            }));
        }
    } else if !web_rid.is_empty() {
        // ② 还没有信道：用匿名 Cookie 起一条（签名走页面，失败只记账不报错）。
        let cookie = live::enter_cookie(&client, false).await;
        if let Some(channel) = live_ws::ensure_channel(&room_id, &web_rid, cookie) {
            if channel.live() {
                let messages = channel.drain();
                return ok(json!({
                    "success": true,
                    "source": "ws",
                    "messages": messages.iter().map(message_json).collect::<Vec<_>>(),
                    "wait_ms": 2000,
                }));
            }
        }
    }

    // ③ 兜底：原来的 HTTP 轮询。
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
                "source": "poll",
                "messages": out,
                "wait_ms": wait.as_millis() as u64,
            }))
        }
        // 出错就把游标丢掉：下一次从头开始，别拿一个可能已失效的水位线继续。
        Err(err) => fail(err),
    }
}

/// 直播推送信道的诊断快照（哪个房间连着、重连了几次、最后一条错误）。
async fn live_ws_status() -> Response {
    ok(live_ws::status_json())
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

/// 把播放列表里的一条 URI 改写成走本服务的转发地址。
///
/// 用 `url::Url::join` 解析：`line` 可能是相对路径（`seg-1.ts`、`/stage/xxx.ts`），
/// 也可能已经是绝对地址（CDN 常直接下发绝对 URL）；join 对两者都正确。
///
/// `inherit_query` 控制是否把 base 的查询串补到结果上：`Url::join("seg-1.ts")`
/// 会把 base 的 `?expire=…&sign=…` 一起丢掉，而抖音 CDN 的分片/子播放列表
/// 必须带这份签名（少了就 403），所以分片行要补（`true`）；`#EXT-X-KEY` 的
/// 密钥 URI 是独立资源，上游按路径取，补上反而会对不上（`false`）。
fn relay_url(base: &str, target: &str, inherit_query: bool) -> String {
    let relative = !target.contains("://") && !target.starts_with("//");
    let absolute = match url::Url::parse(base).and_then(|b| b.join(target)) {
        Ok(mut url) => {
            if inherit_query && relative && url.query().is_none() {
                if let Ok(base_url) = url::Url::parse(base) {
                    if let Some(query) = base_url.query() {
                        url.set_query(Some(query));
                    }
                }
            }
            url.to_string()
        }
        // 解析不了就原样保留：宁可让播放器自己去试，也不要把一条本来可用的
        // 相对路径抹成空串。
        Err(_) => return target.to_string(),
    };
    format!("/api/live_hls?url={}", urlencoding::encode(&absolute))
}

/// 改写标签行里的 `URI="..."`（`#EXT-X-KEY` / `#EXT-X-MAP` / `#EXT-X-MEDIA` /
/// `#EXT-X-I-FRAME-STREAM-INF` 都可能带这个属性）。
fn rewrite_attributes(line: &str, base: &str) -> String {
    let mut out = String::with_capacity(line.len() * 2);
    let mut rest = line;
    while let Some(pos) = rest.find("URI=\"") {
        let (head, tail) = rest.split_at(pos + 5);
        out.push_str(head);
        match tail.find('"') {
            Some(end) => {
                out.push_str(&relay_url(base, &tail[..end], false));
                out.push('"');
                rest = &tail[end + 1..];
            }
            // 引号没闭合：这行本身坏了，原样吐出去，交给播放器报错。
            None => {
                out.push_str(tail);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 把一份 m3u8 里**所有**取流地址改写成走本服务。
///
/// 为什么必须整体改写：直播 CDN 的拉流地址带 `expire` 签名且**绑定 Referer**，
/// 浏览器里直接 `<video src=hls>` 或 hls.js 直连都会因为 Referer/CORS 被拒；
/// 而相对路径（分片、子播放列表）只有按播放列表自己的 base 解析才对得上。
/// 逐行改写后，前端拿到的是一个只有相对地址的播放列表，所有请求都回到本机。
pub fn rewrite_playlist(text: &str, base: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            out.push_str(&rewrite_attributes(trimmed, base));
        } else {
            out.push_str(&relay_url(base, trimmed, true));
        }
        out.push('\n');
    }
    out
}

/// 直播 HLS 转发：`/api/live_hls?url=<绝对地址>`。
///
/// 前端（hls.js）只看到本机地址，所有上游请求由这里发出：
///   · 主播放列表 / 子播放列表 → 读成文本，逐行改写成 `relay_url` 后返回；
///   · 分片 / 密钥 → 原样字节流转发（不缓冲，直播分片可以很大）。
///
/// 上游主机必须过 `/api/media/proxy` 的同一份白名单（`api::media_proxy_host`），
/// 否则这条路由就是第二个任意 URL 代理 —— 它比 media/proxy 更危险，因为不设
/// Range 上限、还会把整段响应流式吐回给调用方。
async fn live_hls(
    State(state): State<SharedState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let Some(url) = query.get("url").cloned().filter(|u| !u.is_empty()) else {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 url 参数");
    };
    if let Err((code, message)) = crate::api::media_proxy_host(&url) {
        return fail_code(code, message);
    }

    let http = state.http_client().await;
    let upstream = match http
        .get(url.as_str())
        .header(header::USER_AGENT, crate::http::UA)
        .header(header::REFERER, "https://live.douyin.com/")
        .header(header::ACCEPT, "*/*")
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return fail_code(StatusCode::BAD_GATEWAY, format!("上游请求失败: {err}"));
        }
    };
    let status = upstream.status();
    if !status.is_success() {
        let code = status.as_u16();
        return fail_code(
            StatusCode::BAD_GATEWAY,
            format!("上游拉流地址不可用（HTTP {code}，链接可能已过签名有效期）"),
        );
    }

    // 播放列表判定：路径以 `.m3u8` 结尾，或上游自己说是 mpegurl，或正文以
    // `#EXTM3U` 开头。三者取或 —— 有的 CDN 路径不带扩展名。
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let path_is_playlist = url::Url::parse(&url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
        .unwrap_or(false);

    if path_is_playlist || content_type.contains("mpegurl") || content_type.contains("m3u8") {
        let body = match upstream.text().await {
            Ok(t) => t,
            Err(err) => {
                return fail_code(StatusCode::BAD_GATEWAY, format!("读取播放列表失败: {err}"));
            }
        };
        if !body.trim_start().starts_with("#EXTM3U") {
            return fail_code(
                StatusCode::BAD_GATEWAY,
                "上游返回的不是播放列表（可能是签名过期后的错误页）",
            );
        }
        let rewritten = rewrite_playlist(&body, &url);
        let mut resp = Response::new(Body::from(rewritten));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl; charset=utf-8"),
        );
        // 播放列表每次请求都要看到最新的分片序列，绝不能缓存。
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }

    // 分片 / 密钥：流式透传，不落内存。
    let mut resp = Response::new(Body::empty());
    if let Some(value) = upstream.headers().get(header::CONTENT_TYPE) {
        resp.headers_mut().insert(header::CONTENT_TYPE, value.clone());
    }
    if let Some(value) = upstream.headers().get(header::CONTENT_LENGTH) {
        resp.headers_mut()
            .insert(header::CONTENT_LENGTH, value.clone());
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    *resp.body_mut() = Body::from_stream(upstream.bytes_stream());
    resp
}

// ─────────────────────── 直播间写操作：发评论 / 礼物 ───────────────────────
//
// 这两个动作和别的写操作不一样：它们**只能在 `live.douyin.com/<web_rid>` 这个页面
// 自己的上下文里发出**（同源 + 页面脚本签的 `rpc-persist-webcast-trace-id`）。
// 所以走 `page_proxy::live_page_eval`（它负责把代理窗临时导航进直播间），而不是
// `page_fetch`（那是 www 那一族）。参考实现：MyDouyin `internal/dy/live_comment.go`
// 与 `live_gifts.go`。

/// 直播评论字数上限（与网页版一致，按**字符**算不是字节）。
const LIVE_COMMENT_LIMIT: usize = 50;

/// 把值当成 JS 字面量嵌进模板。用 `serde_json` 序列化，引号/反斜杠/控制字符全都安全。
fn js_lit(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

fn js_num(n: i64) -> String {
    n.to_string()
}

/// 按 `__NAME__` 占位符替换模板参数。
///
/// 为什么不用 `format!`：这段 JS 里到处是 `{}`，`format!` 要求每个花括号都转义，
/// 一旦漏一个就是编译错误，而且改 JS 时极易踩。占位符替换读起来与 JS 原文一致。
fn fill_template(mut template: String, pairs: &[(&str, String)]) -> String {
    for (key, value) in pairs {
        template = template.replace(&format!("__{key}__"), value);
    }
    template
}

/// 发一条直播评论。
async fn live_comment(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    let room_id = str_of(&payload, &["room_id", "roomId"]);
    let text = str_of(&payload, &["text", "content"]);
    if web_rid.is_empty() || room_id.is_empty() {
        return fail("缺少 web_rid / room_id（先用 /api/live_room 拿到）");
    }
    if room_id.parse::<u64>().map(|n| n == 0).unwrap_or(true) {
        return fail("room_id 不合法（必须是数字）");
    }
    let text = text.trim().to_string();
    let chars = text.chars().count();
    if chars == 0 || chars > LIVE_COMMENT_LIMIT {
        return fail(format!("请输入 1 到 {LIVE_COMMENT_LIMIT} 个字"));
    }

    // 参考实现 `SendLiveComment`：参数全在 query，`Content-Type: application/json`
    // 但 body 为空（页面原样就是这么发的，改成 form body 反而会被拒）。
    let body_js = fill_template(
        r#"
        const webRID = __WEB_RID__, roomID = __ROOM_ID__, text = __TEXT__;
        if (location.origin !== 'https://live.douyin.com' || location.pathname !== '/' + webRID ||
            document.readyState !== 'complete' || typeof window.bdms !== 'object') {
          return JSON.stringify({error: '直播间还没准备好，稍后再试一次'});
        }
        const url = new URL('/webcast/room/chat/', location.origin);
        const source = window.__INVISIBLE_QUERY__ || {};
        url.search = new URLSearchParams({
          aid: '6383', app_name: 'douyin_web', live_id: '1', device_platform: 'web',
          language: navigator.language, enter_from: source.enter_from_merge || '',
          cookie_enabled: String(navigator.cookieEnabled), screen_width: String(screen.width),
          screen_height: String(screen.height), browser_language: navigator.language,
          browser_platform: navigator.platform, room_id: roomID, content: text, type: '0'
        }).toString();
        return await new Promise(resolve => {
          const req = new XMLHttpRequest();
          req.open('GET', url.href);
          req.withCredentials = true;
          req.timeout = 8000;
          req.setRequestHeader('Content-Type', 'application/json');
          req.onload = () => resolve(JSON.stringify({http: req.status, body: req.responseText}));
          req.onerror = req.ontimeout = req.onabort = () => resolve('{}');
          req.send();
        });
        "#
        .to_string(),
        &[
            ("WEB_RID", js_lit(&web_rid)),
            ("ROOM_ID", js_lit(&room_id)),
            ("TEXT", js_lit(&text)),
        ],
    );

    // ★ 写操作不重试（与参考实现一致：`SendLiveComment` 明确 never retries a write）。
    // eval 失败就是「没发出去」，重发一条可能变成两条。
    let reply = match crate::page_proxy::live_page_eval(&web_rid, &body_js).await {
        Ok(v) => v,
        Err(err) => return fail(err),
    };
    let uncertain = "没收到抖音的发送确认，请先看互动栏再决定要不要重发";
    let http = reply.get("http").and_then(|v| v.as_i64()).unwrap_or(0);
    let raw = reply.get("body").and_then(|v| v.as_str()).unwrap_or("");
    if http != 200 {
        return fail(uncertain);
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return fail(uncertain),
    };
    let Some(code) = parsed.get("status_code").and_then(|v| v.as_i64()) else {
        return fail(uncertain);
    };
    if code != 0 {
        // 服务端给了 prompts/toast 就原样转述（那是最准的原因），否则按已知码翻译。
        let data = parsed.get("data").cloned().unwrap_or(Value::Null);
        for key in ["prompts", "toast"] {
            if let Some(reason) = data.get(key).and_then(|v| v.as_str()) {
                let reason = reason.trim();
                if !reason.is_empty() {
                    let clipped: String = reason.chars().take(100).collect();
                    return fail(clipped);
                }
            }
        }
        let msg = match code {
            50001 => "你在这个直播间被禁言了".to_string(),
            50008 => "评论超出抖音的字数限制".to_string(),
            _ => format!("抖音未接受评论（{code}）"),
        };
        return fail(msg);
    }
    let msg_id = parsed
        .get("data")
        .and_then(|d| d.get("msg_id_str"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let content = parsed
        .get("data")
        .and_then(|d| d.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or(&text);
    let nickname = parsed
        .get("data")
        .and_then(|d| d.get("user"))
        .and_then(|u| u.get("nickname"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    ok(json!({
        "success": true,
        "message": "评论已发出",
        "msg_id": msg_id,
        "content": content,
        "nickname": nickname,
    }))
}

/// 礼物目录：读直播间礼物栏当前可送的那几个（名称 + 单价）。
///
/// 为什么从 DOM 里读而不是打接口：礼物目录接口要 `webcast/gift/list` 一族参数
/// （含房间内会话态），而页面的礼物栏**已经**把这些过滤好了（`isToAnchor`、锁定、
/// 粉丝团专属、改名/特效礼物全被排除）。参考实现的做法一致，且它要求「页面上显示
/// 的名字/价格与道具字段一致」才算数 —— 这一条我们也照抄，避免送出一个用户没看到的
/// 礼物。
async fn live_gifts(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    if web_rid.is_empty() {
        return fail("缺少 web_rid");
    }
    let body_js = r#"
        const gifts = [];
        const seen = new Set();
        for (const el of document.querySelectorAll('[data-e2e="gifts-container"] .gift_item_gift_bar')) {
          let fiber = el[Object.keys(el).find(k => k.startsWith('__reactFiber$'))];
          while (fiber && !(fiber.memoizedProps && fiber.memoizedProps.gift)) fiber = fiber.return;
          const props = fiber && fiber.memoizedProps;
          const gift = props && props.gift;
          if (!gift || props.isToAnchor !== true || gift.type !== 1 || gift.lockStatus !== 0 ||
              gift.fansClubLevel || gift.honorLevel || gift.namingAvatar || gift.afterSendAction ||
              !Number.isSafeInteger(gift.id) || gift.id <= 0 || !Number.isSafeInteger(gift.price) ||
              gift.price <= 0 || typeof gift.name !== 'string' || !gift.name.trim() || seen.has(gift.id)) continue;
          const labels = el.innerText.split('\n').map(s => s.trim());
          if (!labels.includes(gift.name) || !labels.includes(gift.price + '钻')) continue;
          seen.add(gift.id);
          gifts.push({id: gift.id, name: gift.name, price: gift.price});
        }
        return JSON.stringify({gifts});
        "#
    .to_string();
    let reply = match crate::page_proxy::live_page_eval(&web_rid, &body_js).await {
        Ok(v) => v,
        Err(err) => return fail(err),
    };
    let gifts = reply
        .get("gifts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if gifts.is_empty() {
        // 空目录是正常情况（主播没开启礼物 / 页面还没渲染出礼物栏），不是错误。
        return ok(json!({
            "success": true,
            "data": [],
            "message": "抖音暂未提供可送礼物（主播可能没开礼物，或礼物栏还没加载出来）",
        }));
    }
    ok(json!({ "success": true, "data": gifts }))
}

/// 送一个礼物。`price` 必须与目录里的一致 —— 前端点选时拿到的就是这个值，
/// 传上来只做**核对**，不用于下单（下单价格以页面目录为准，见参考实现注释）。
async fn live_gift_send(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let web_rid = str_of(&payload, &["web_rid", "webRid", "rid"]);
    let room_id = str_of(&payload, &["room_id", "roomId"]);
    let owner_id = str_of(&payload, &["owner_id", "ownerId", "anchor_id"]);
    let gift_id = int_of(&payload, &["gift_id", "giftId", "id"], 0);
    let price = int_of(&payload, &["price"], 0);
    let name = str_of(&payload, &["name", "gift_name"]);
    if web_rid.is_empty() {
        return fail("缺少 web_rid");
    }
    for (label, value) in [("room_id", &room_id), ("owner_id", &owner_id)] {
        match value.parse::<u64>() {
            Ok(n) if n > 0 => {}
            _ => return fail(format!("主播或直播间信息不完整（缺 {label}，先用 /api/live_room 拿到）")),
        }
    }
    if gift_id <= 0 || price <= 0 || name.is_empty() {
        return fail("请选择礼物（先调 /api/live_gifts 拿目录）");
    }

    // 参考实现的三道前置校验照抄：
    //  1. 目录里当前还有这个礼物，且**价格/名字都没变**（页面会随主播改价刷新）；
    //  2. `window.bdms` 必须在（页面埋点对象，缺了说明页面没起全，送礼必被拒）；
    //  3. 价格以目录为准 —— 所以这里只把 price 拿来核对，不参与请求体。
    let body_js = fill_template(
        r#"
        const webRID = __WEB_RID__, roomID = __ROOM_ID__, ownerID = __OWNER_ID__;
        const confirmed = {id: __GIFT_ID__, price: __PRICE__, name: __NAME__};
        if (location.origin !== 'https://live.douyin.com' || location.pathname !== '/' + webRID ||
            document.readyState !== 'complete') {
          return JSON.stringify({error: '直播间还没准备好，稍后再试一次'});
        }
        const gifts = [];
        const seen = new Set();
        for (const el of document.querySelectorAll('[data-e2e="gifts-container"] .gift_item_gift_bar')) {
          let fiber = el[Object.keys(el).find(k => k.startsWith('__reactFiber$'))];
          while (fiber && !(fiber.memoizedProps && fiber.memoizedProps.gift)) fiber = fiber.return;
          const props = fiber && fiber.memoizedProps;
          const gift = props && props.gift;
          if (!gift || props.isToAnchor !== true || gift.type !== 1 || gift.lockStatus !== 0 ||
              gift.fansClubLevel || gift.honorLevel || gift.namingAvatar || gift.afterSendAction ||
              !Number.isSafeInteger(gift.id) || gift.id <= 0 || !Number.isSafeInteger(gift.price) ||
              gift.price <= 0 || typeof gift.name !== 'string' || !gift.name.trim() || seen.has(gift.id)) continue;
          const labels = el.innerText.split('\n').map(s => s.trim());
          if (!labels.includes(gift.name) || !labels.includes(gift.price + '钻')) continue;
          seen.add(gift.id);
          gifts.push({id: gift.id, name: gift.name, price: gift.price});
        }
        const current = gifts.find(g => g.id === confirmed.id);
        if (!current || current.price !== confirmed.price || current.name !== confirmed.name) {
          return JSON.stringify({error: '礼物或价格已变化，请刷新礼物列表后重新选择'});
        }
        if (typeof window.bdms !== 'object') return JSON.stringify({error: '直播间还没准备好，稍后再试一次'});
        const source = window.__INVISIBLE_QUERY__ || {};
        const url = new URL('/webcast/gift/send/', location.origin);
        url.search = new URLSearchParams({
          aid: '6383', app_name: 'douyin_web', live_id: '1', device_platform: 'web',
          language: navigator.language, enter_from: source.enter_from_merge || '',
          cookie_enabled: String(navigator.cookieEnabled), screen_width: String(screen.width),
          screen_height: String(screen.height), browser_language: navigator.language,
          browser_platform: navigator.platform
        }).toString();
        const body = new URLSearchParams({
          room_id: roomID, to_room_id: roomID, to_user_id: ownerID, room_anchor_id: ownerID,
          to_user_ids: '', send_type: '4', send_scene: '1', gift_source: '0', buff_level: '0',
          gift_id: String(current.id), price: String(current.price), count: '1',
          extra: JSON.stringify({total_count: 1}),
          tags_extra: JSON.stringify({
            gift_source: 'gift_bar', enter_from_merge: source.enter_from_merge || '',
            enter_method: source.enter_method || '', is_client: false
          })
        }).toString();
        return await new Promise(resolve => {
          const req = new XMLHttpRequest();
          req.open('POST', url.href);
          req.withCredentials = true;
          req.timeout = 8000;
          req.setRequestHeader('Content-Type', 'application/x-www-form-urlencoded');
          req.setRequestHeader('rpc-persist-webcast-trace-id',
            (crypto && crypto.randomUUID) ? crypto.randomUUID() : String(Date.now()) + Math.random());
          req.onload = () => resolve(JSON.stringify({http: req.status, body: req.responseText}));
          req.onerror = req.ontimeout = req.onabort = () => resolve('{}');
          req.send(body);
        });
        "#
        .to_string(),
        &[
            ("WEB_RID", js_lit(&web_rid)),
            ("ROOM_ID", js_lit(&room_id)),
            ("OWNER_ID", js_lit(&owner_id)),
            ("GIFT_ID", js_num(gift_id)),
            ("PRICE", js_num(price)),
            ("NAME", js_lit(&name)),
        ],
    );

    // 送礼同样是**不可重试**的写操作：没拿到回执只能说「未确认」，再发一次就是送两份。
    let reply = match crate::page_proxy::live_page_eval(&web_rid, &body_js).await {
        Ok(v) => v,
        Err(err) => return fail(err),
    };
    let unconfirmed = "未收到送礼确认，请核对礼物记录或钻石余额";
    let http = reply.get("http").and_then(|v| v.as_i64()).unwrap_or(0);
    let raw = reply.get("body").and_then(|v| v.as_str()).unwrap_or("");
    if http != 200 {
        return fail(unconfirmed);
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return fail(unconfirmed),
    };
    let Some(code) = parsed.get("status_code").and_then(|v| v.as_i64()) else {
        return fail(unconfirmed);
    };
    match code {
        0 => ok(json!({ "success": true, "message": format!("已送出 {name}") })),
        40001 => fail("钻石余额不足"),
        other => fail(format!("抖音未接受送礼（{other}）")),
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
        .route("/api/live_hls", get(live_hls))
        .route("/api/live_comment", post(live_comment))
        .route("/api/live_gifts", post(live_gifts))
        .route("/api/live_gift_send", post(live_gift_send))
        .route("/api/live_ws_status", get(live_ws_status))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://pull-hls.douyincdn.com/stage/123_abc/index.m3u8?expire=1790000000&sign=deadbeef";

    #[test]
    fn playlist_rewrites_segments_relative_and_absolute() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:2.0,\nseg-1.ts\n#EXTINF:2.0,\n/stage/123_abc/seg-2.ts\n";
        let out = rewrite_playlist(text, BASE);
        // 两条分片都必须变成本机转发地址，且保留原始 base 的查询串（签名）。
        assert_eq!(out.matches("/api/live_hls?url=").count(), 2);
        assert!(out.contains("expire%3D1790000000"), "签名参数丢失: {out}");
        assert!(!out.contains("\nseg-1.ts"), "相对路径没被改写: {out}");
        // 相对路径按播放列表自身的目录解析，绝对路径按站点根解析。
        let decoded = percent_decode(&out);
        assert!(
            decoded.contains("https://pull-hls.douyincdn.com/stage/123_abc/seg-1.ts"),
            "{decoded}"
        );
        assert!(
            decoded.contains("https://pull-hls.douyincdn.com/stage/123_abc/seg-2.ts"),
            "{decoded}"
        );
    }

    #[test]
    fn playlist_rewrites_tag_uri_attributes() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1\n#EXT-X-MAP:URI=\"https://pull-hls.douyincdn.com/init.mp4\"\n#EXTINF:1,\nseg.ts\n";
        let out = rewrite_playlist(text, BASE);
        let decoded = percent_decode(&out);
        // URI 属性里的地址被换掉，但 METHOD / IV 这些属性必须原样保留。
        assert!(decoded.contains("METHOD=AES-128"), "{decoded}");
        assert!(decoded.contains("IV=0x1"), "{decoded}");
        // 注意断言对象是 `decoded`（整份输出先做过 %XX 还原），所以里面看到的是
        // 明文 URL，不能再写 `https%3A%2F%2F` 那种编码形式。
        assert!(
            decoded.contains("/api/live_hls?url=https://pull-hls.douyincdn.com/stage/123_abc/key.bin"),
            "{decoded}"
        );
        assert!(
            decoded.contains("/api/live_hls?url=https://pull-hls.douyincdn.com/init.mp4"),
            "{decoded}"
        );
    }

    #[test]
    fn playlist_keeps_broken_uri_quotes_as_is() {
        // 引号没闭合的行不能吞掉后续内容，也不能把整份播放列表吃掉。
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"unterminated\n#EXTINF:1,\nseg.ts\n";
        let out = rewrite_playlist(text, BASE);
        assert!(out.contains("#EXTINF:1,"), "{out}");
        assert!(out.contains("/api/live_hls?url="), "{out}");
    }

    #[test]
    fn relay_url_keeps_unparseable_target() {
        // base 坏了也不要返回空串：前端拿到空地址会静默黑屏，比报错更难查。
        assert_eq!(relay_url("::not a url::", "seg.ts", true), "seg.ts");
    }

    /// 回归锁：Js 字面量必须经 `serde_json` 序列化，不能让用户输入直接拼进模板。
    ///
    /// 直播评论正文是**用户输入**，里面完全可能出现引号、反斜杠、换行、`</script>`。
    /// 直接拼进 JS 模板会就地变成语法错误（页面 eval 直接抛错），更坏的情况是能
    /// 改变页面语义。这条测试把三种典型输入钉死。
    #[test]
    fn js_literal_escapes_user_text() {
        assert_eq!(js_lit(r#"a"b"#), r#""a\"b""#);
        assert_eq!(js_lit("a\\b"), r#""a\\b""#);
        assert_eq!(js_lit("a\nb"), r#""a\nb""#);
        // 中文/emoji 原样保留（不做 \u 转义，读日志时还能看懂）。
        assert_eq!(js_lit("你好😀"), "\"你好😀\"");
        assert_eq!(js_num(-5), "-5");
    }

    /// 模板替换必须把**所有**同名占位符都换掉，且不会误伤只前缀相同的键。
    #[test]
    fn fill_template_replaces_every_occurrence() {
        let out = fill_template(
            "a __X__ b __X__ c __XY__".to_string(),
            &[("X", "\"1\"".to_string()), ("XY", "\"2\"".to_string())],
        );
        assert_eq!(out, "a \"1\" b \"1\" c \"2\"");
    }

    /// 评论长度按**字符**算。参考实现是 `utf8.RuneCountInString`，一个汉字算 1 个；
    /// Rust 的 `.len()` 是字节数（汉字 3 字节），拿它判会平白砍掉三分之二的长度。
    #[test]
    fn comment_limit_counts_chars_not_bytes() {
        let text = "一".repeat(LIVE_COMMENT_LIMIT);
        assert_eq!(text.chars().count(), LIVE_COMMENT_LIMIT);
        assert!(text.len() > LIVE_COMMENT_LIMIT * 2, "汉字是 3 字节，byte len 不该等于字数");
        let over = "一".repeat(LIVE_COMMENT_LIMIT + 1);
        assert!(over.chars().count() > LIVE_COMMENT_LIMIT);
    }

    /// 测试里用：把 `%XX` 还原成人眼可读的 URL，方便断言。
    fn percent_decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}
