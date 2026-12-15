//! 互动类动作与只读补充接口：点赞/收藏/关注、通知、评论回复、合集、混剪列表。

use std::collections::BTreeMap;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::{SharedState, APP_VERSION};
use crate::http::DouyinClient;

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
        .route("/api/video_like", post(video_like))
        .route("/api/video_collect", post(video_collect))
        .route("/api/video_dislike", post(video_dislike))
        .route("/api/user_follow", post(user_follow))
        .route("/api/get_notices", post(get_notices))
        .route("/api/get_comment_replies", post(get_comment_replies))
        .route("/api/get_collected_mixes", post(get_collected_mixes))
        .route("/api/get_mix_videos", post(get_mix_videos))
        .route("/api/get_author_mixes", post(get_author_mixes))
        .route("/api/author_mixes", post(get_author_mixes))
        .route("/api/comment_digg", post(comment_digg))
        // 带图评论要收 base64 data URL：10MB 原图编码后约 13.4MB，而 axum 默认
        // JSON 体上限是 2MB —— 不放宽的话请求会在进 handler **之前**被 413 拦掉，
        // 用户只看到「发布失败」。上限与私信图片同一口径（见 `im_upload`）。
        .route(
            "/api/comment_publish",
            post(comment_publish).layer(DefaultBodyLimit::max(comment_body_limit())),
        )
        // ★ 2026-11-20：页面上下文动作代理（不走纯 HTTP，避免 Argus 烧会话）。
        .route("/api/action_via_page", post(action_via_page))
        // 前端 `Ru()` 用 GET 调重启（`F("/api/restart_app")` 未带 method），
        // 早先只注册了 POST ⇒ 更新对话框里「立即重启」必然 405 报「重启失败」。
        .route(
            "/api/restart_app",
            axum::routing::get(restart_app).post(restart_app),
        )
}

/// 页面上下文动作代理的统一入口：把写操作放进 douyin.com 页面上下文执行。
///
/// 请求体：`{ "action": "digg"|"collect"|"follow"|"comment_digg"|"comment_publish"|"danmaku_publish", ...动作参数 }`。
/// 说明：纯 HTTP 仿写写请求必被 Argus 弹滑块并烧会话（多轮实测），
/// 页面内 fetch 则 status_code:0 且会话存活（watcher v14 实测 PASS）。
/// 代理窗按需存在（--login BD_LOGIN_ACTION_PROXY=1），缺失时本路由自动拉起，
/// 所以「窗口被空闲回收后的第一次写」也能成功。
async fn action_via_page(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let action = payload
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // 未知动作先在门口挡掉（400），不要走代理冷启再报错。
    if !is_known_page_action(&action) {
        return fail_code(StatusCode::BAD_REQUEST, format!("未知动作: {action}"));
    }

    // ★★ 2026-12-12 实测缺陷：本路由原先直接调 `page_proxy::*`，**没有冷启兜底**。
    // 代理窗按需回收（空闲 5s）后，用户点「发送弹幕 / 发评论 / 点赞」的第一次请求
    // 必然回「动作代理不可用：登录窗未运行」——发弹幕实测就是这个形态，提示文案还
    // 让用户「先在桌面窗口完成登录」，而实际上已经登录了，纯属误导。
    // 改成和 /api/video_like 等写接口同一条 `via_page_ensure`（缺窗先拉起、等就绪、
    // 重试一次），并统一走 `page_action_response` 的 need_login / need_verify 分档。
    let result = via_page_ensure(&payload, &action).await;
    page_action_response(result)
}

/// 未登录/需验证/被风控拦截的统一响应。
///
/// 第三类 `blocked` 是后加的：抖音对一部分接口（作品列表、收藏、合集）会直接回
/// `403 Blocked by ArgusSecurityPlugin Signature Not Found`。那不是「没登录」也不是
/// 「要过滑块」——用户坐在验证窗口里等滑块，永远等不到，点「已完成验证」也永远不通过。
/// 这类必须单独告诉前端「接口被风控拦截」，不能让用户白折腾。
fn auth_error(resp: &crate::http::ApiResponse) -> Response {
    if resp.blocked {
        return ok(json!({
            "success": false,
            "blocked": true,
            "message": "抖音风控拦截了该接口（签名校验未通过），稍后重试或换个账号/网络再试",
        }));
    }
    if resp.need_login {
        return ok(json!({
            "success": false,
            "need_login": true,
            "message": "请先登录，再继续操作",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    ok(json!({
        "success": false,
        "need_verify": true,
        "message": "需要完成滑块验证后重试",
        "verify_url": resp.verify_url.clone().unwrap_or_else(|| "https://www.douyin.com/".into()),
    }))
}

fn bool_field(payload: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(value) = payload.get(*key) {
            if let Some(b) = value.as_bool() {
                return Some(b);
            }
            if let Some(s) = value.as_str() {
                return Some(matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
            }
            if let Some(n) = value.as_i64() {
                return Some(n != 0);
            }
        }
    }
    None
}

fn str_field(payload: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = payload.get(*key).and_then(|v| v.as_str()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// 评论发布时的 @ 提及列表。
///
/// 前端只传「勾了谁」，偏移由后端按最终文本现算（见 `comment_mentions`）。
/// 三种写法都认，都是数组：
/// `[{"user_id":"1","sec_uid":"MS4w","nickname":"阿明"}]`、`["阿明"]`、
/// `[{"name":"阿明","uid":"1"}]`。
fn mentions_field(payload: &Value) -> Vec<crate::comment_mentions::PublishMention> {
    use crate::comment_mentions::PublishMention;
    let Some(list) = payload
        .get("mentions")
        .or_else(|| payload.get("mention_list"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            let (user_id, sec_uid, nickname) = if let Some(name) = item.as_str() {
                (String::new(), String::new(), name.trim().to_string())
            } else {
                (
                    str_field(item, &["user_id", "userId", "uid", "id"]),
                    str_field(item, &["sec_uid", "secUid", "sec_user_id"]),
                    str_field(item, &["nickname", "name", "user_name"]),
                )
            };
            if nickname.is_empty() || (user_id.is_empty() && sec_uid.is_empty()) {
                return None;
            }
            Some(PublishMention {
                user_id,
                sec_uid,
                nickname,
            })
        })
        .collect()
}

/// 确保动作代理窗（CDP 9233）在跑；不在就拉起并等它就绪。
///
/// ⑧ 合集「有时打开没视频」的根因：`get_mix_videos` 原来直接调
/// `page_proxy::page_fetch_get`，代理窗没运行时拿到 Err 就静默回退纯 HTTP
/// （sign_mode=1 无 webSign）→ Argus 403 → 前端只看到 `blocked` / 空列表。
/// 写操作走 `via_page_ensure` 时本来就有拉起逻辑，这里抽出来给读接口复用。
///
/// 返回 true = 代理窗可用（原本就在跑，或拉起成功）。
pub(crate) async fn ensure_action_proxy() -> bool {
    if crate::page_proxy::page_target_ws_blocking().is_some() {
        return true;
    }
    // ★ 2026-12-09：用户正在扫码的登录窗绝不能为「起代理窗」让路 ——
    // 旧实现这里无条件 cancel_login_child()，用户开着登录窗时一旦有读/写接口
    // 触发代理冷启，扫码窗就被杀掉（表现为「登录页反复消失/刷新」）。
    // 代理窗按需再起；扫码机会只有一次，优先保登录窗。
    if crate::login_api::user_login_window_running() {
        eprintln!("[action] 用户登录窗正在运行，跳过动作代理冷启（避免杀掉扫码窗口）");
        return false;
    }
    crate::login_api::cancel_login_child();
    // ★ 2026-12-09：冷启期间禁止空闲回收插手（空闲阈值 5s，回收线程 1s 一跳，
    // 否则刚 spawn 出的窗会在「窗在跑但 LAST_USE 还是 None」时被杀掉）。
    crate::page_proxy::set_proxy_spawning(true);
    // 失败的每一条早退路径都必须清标记，否则回收线程会被永久禁掉（代理窗再也
    // 回收不了）。所以用个 guard 兜住所有 return。
    struct SpawnFlagGuard;
    impl Drop for SpawnFlagGuard {
        fn drop(&mut self) {
            crate::page_proxy::set_proxy_spawning(false);
        }
    }
    let _flag = SpawnFlagGuard;
    if crate::login_api::spawn_action_proxy(7200).is_none() {
        return false;
    }
    // 最多等 ~40s：CDP 9233 target 出现 + 页面加载 + Cookie 种入。
    let mut ok = false;
    for _ in 0..80 {
        if crate::page_proxy::page_target_ws_blocking().is_some() {
            crate::page_proxy::mark_proxy_use();
            ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if ok {
        // 页面刚起来可能还没带登录态，稍等片刻再执行。
        //
        // ★ 2026-12-09 实测：这段等待本身就会超过空闲阈值，SPAWNING 必须盖住它，
        // 否则回收线程会在等待里把刚拉起的窗杀掉 —— 日志形态就是
        // `已注入 58 条 Cookie` 紧接 `代理窗空闲 5s，已回收`，随后写请求回
        // 「动作代理不可用：登录窗未运行」。等完再 touch 并清标记。
        //
        // 等待从 5s 降到 1.5s：门禁（`page_fetch` 里的 SDK 轮询）自己会等到页面
        // 真正就绪，这里只需盖住「Cookie 注入刚发起、还没落库」那一小段。
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        crate::page_proxy::mark_proxy_use();
    }
    // SPAWNING 由 `_flag` 的 Drop 清掉（见上）。
    ok
}

/// 页面代理执行；代理窗缺失时自动拉起（复用登录窗机制 + CookieManager 注入 HttpOnly
/// 会话）等就绪后重试一次。绝不回退纯 HTTP —— 纯 HTTP 写请求必被 Argus 烧会话。
async fn via_page_ensure(payload: &Value, action: &str) -> Result<Value, String> {
    match call_page_proxy(action, payload).await {
        Ok(v) => Ok(v),
        Err(msg) if msg.contains("动作代理不可用") => {
            if !ensure_action_proxy().await {
                // 保留「动作代理不可用」前缀：前端靠它把 `need_action_proxy` 打开并
                // 提示「稍后重试」，换成别的文案这条信号就丢了。
                //
                // 另一种 false 是「用户正在扫码登录，代理窗主动让路」——
                // 那时不是超时，也不是真的要用户重新登录，文案必须分开，
                // 否则用户会以为刚扫的码白扫了。
                let why = if crate::login_api::user_login_window_running() {
                    "动作代理不可用：登录窗正在打开，请等登录完成后重试"
                } else {
                    "动作代理不可用：代理窗启动超时，请稍后重试"
                };
                return Err(why.to_string());
            }
            call_page_proxy(action, payload).await
        }
        Err(msg) => Err(msg),
    }
}

/// 评论路由的请求体上限：`MAX_COMMENT_IMAGE_BYTES` 的 base64 膨胀 + JSON 余量。
///
/// 与 `im_api::image_body_limit` 同一算法；两处都从各自的「解码后字节上限」
/// 推出来，改常量时不会出现「一个路由放得下、另一个 413」。
fn comment_body_limit() -> usize {
    crate::comment_image::MAX_COMMENT_IMAGE_BYTES / 3 * 4 + 64 * 1024
}

/// 允许通过 `/api/action_via_page` 分发的动作白名单。
///
/// 与 `call_page_proxy` 的 match 分支必须一一对应：漏一个 = 那个动作永远 400；
/// 多一个 = 白名单放行后落到 `other =>` 分支报「未知动作」（无害但多余）。
fn is_known_page_action(action: &str) -> bool {
    matches!(
        action,
        "digg"
            | "collect"
            | "dislike"
            | "follow"
            | "comment_digg"
            | "comment_publish"
            | "danmaku_publish"
            // ★ 2026-12-14 补齐参考实现剩余的写动作：
            //   · `watch_later`   = SetWatchLater（加入/移出稍后再看）
            //   · `recommend`     = SetRecommended（推荐给朋友 / 取消）
            //   · `danmaku_delete`= DeleteDanmaku（撤回自己的弹幕）
            | "watch_later"
            | "recommend"
            | "danmaku_delete"
    )
}

fn call_page_proxy<'a>(
    action: &'a str,
    payload: &'a Value,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>> {
    let aweme_id = str_field(payload, &["aweme_id", "awemeId"]);
    Box::pin(async move {
        match action {
            "digg" => crate::page_proxy::digg(&aweme_id, bool_field(payload, &["liked"]).unwrap_or(true)).await,
            "collect" => {
                // `aweme_type`：参考实现 `SetSaved` 带这个参数（图文 = 68）。
                // 老调用方不发就按 0（视频）处理，行为不变。
                let aweme_type = payload
                    .get("aweme_type")
                    .or_else(|| payload.get("awemeType"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                crate::page_proxy::collect(
                    &aweme_id,
                    bool_field(payload, &["collected"]).unwrap_or(true),
                    aweme_type,
                )
                .await
            }
            "dislike" => crate::page_proxy::dislike(&aweme_id).await,
            "follow" => {
                let uid = str_field(payload, &["user_id", "userId", "sec_uid", "secUid"]);
                crate::page_proxy::follow(&uid, bool_field(payload, &["follow"]).unwrap_or(true)).await
            }
            "comment_digg" => {
                let cid = str_field(payload, &["comment_id", "commentId"]);
                crate::page_proxy::comment_digg(&aweme_id, &cid, bool_field(payload, &["liked"]).unwrap_or(true)).await
            }
            "comment_publish" => {
                let text = str_field(payload, &["text"]);
                let mentions = mentions_field(payload);
                // 配图：handler 已经把上传结果（ImageX uri/宽高/格式）塞进
                // `image` 字段；这里转成发布接口要的四个表单参数。
                // 参考实现缺了 `paste_edit_method` / `one_level_comment_rank`
                // 会「评论发出去但图不显示」，所以由 `page_proxy` 一并补。
                let image = payload.get("image").cloned().unwrap_or(Value::Null);
                let image = crate::comment_image::CommentImage {
                    uri: str_field(&image, &["uri"]),
                    width: image
                        .get("width")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0),
                    height: image
                        .get("height")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0),
                    format: str_field(&image, &["format"]),
                };
                let pairs = if image.uri.is_empty() {
                    Vec::new()
                } else {
                    image.publish_pairs()
                };
                crate::page_proxy::comment_publish(
                    &aweme_id,
                    &text,
                    &str_field(payload, &["reply_id"]),
                    &str_field(payload, &["reply_to_reply_id"]),
                    &mentions,
                    &pairs,
                )
                .await
            }
            "danmaku_publish" => {
                let offset = payload.get("offset_time").and_then(|v| v.as_i64()).unwrap_or(0);
                crate::page_proxy::danmaku_publish(&aweme_id, &str_field(payload, &["text"]), offset).await
            }
            // ★ 2026-12-14：参考实现 `SetWatchLater`。默认 `on=true`（加入），
            // 前端移出时传 `on:false`。两条路径都幂等，重试安全。
            "watch_later" => {
                let on = bool_field(payload, &["on", "add", "in_watch_later"]).unwrap_or(true);
                crate::page_proxy::watch_later_set(&aweme_id, on).await
            }
            // 参考实现 `SetRecommended`（`familiar/recommend/submit|cancel`）。
            "recommend" => {
                let on = bool_field(payload, &["on", "recommended"]).unwrap_or(true);
                crate::page_proxy::set_recommended(&aweme_id, on).await
            }
            // 撤回自己的弹幕。⚠️ 破坏性：只由用户在前端显式点「撤回」时调用，
            // 自动化巡检**不得**拿它探测（danmaku_id 缺失时直接 400 挡掉）。
            "danmaku_delete" => {
                let danmaku_id = str_field(payload, &["danmaku_id", "danmakuId"]);
                if danmaku_id.is_empty() {
                    return Err("danmaku_id 不能为空".to_string());
                }
                crate::page_proxy::danmaku_delete(&danmaku_id).await
            }
            _ => Err(format!("未知动作: {action}")),
        }
    })
}

/// 页面代理结果的统一响应映射：成功带 via_page 标记；失败按文案分 need_login /
/// need_verify / 代理缺失。
fn page_action_response(result: Result<Value, String>) -> Response {
    match result {
        Ok(mut v) => {
            v.as_object_mut().map(|m| m.insert("via_page".into(), json!(true)));
            ok(v)
        }
        Err(msg) => {
            if msg.contains("status_code=8") || msg.contains("未登录") {
                return ok(json!({
                    "success": false,
                    "need_login": true,
                    "via_page": true,
                    "message": msg,
                }));
            }
            if msg.contains("滑块") || msg.contains("验证") || msg.contains("风控") {
                return ok(json!({
                    "success": false,
                    "need_verify": true,
                    "via_page": true,
                    "message": msg,
                }));
            }
            ok(json!({
                "success": false,
                "via_page": true,
                "message": msg,
                "need_action_proxy": msg.contains("动作代理不可用"),
            }))
        }
    }
}

/// 点赞/取消点赞。★ 2026-11-20：改走页面上下文代理（纯 HTTP 必烧会话）。
async fn video_like(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    if str_field(&payload, &["aweme_id", "awemeId"]).is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "作品ID不能为空");
    }
    page_action_response(via_page_ensure(&payload, "digg").await)
}

/// 收藏/取消收藏。★ 2026-11-20：改走页面上下文代理。
async fn video_collect(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    if str_field(&payload, &["aweme_id", "awemeId"]).is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "作品ID不能为空");
    }
    page_action_response(via_page_ensure(&payload, "collect").await)
}

/// 「不感兴趣」上报：把用户的负反馈回传给抖音，让推荐算法自己收敛，
/// 而不是只在前端本地记一个集合（那样刷到同类内容不会变少）。
///
/// 抖音网页版对这个动作的接口没有公开文档，这里按点赞（digg）同族路径推断：
/// `POST /aweme/v1/web/commit/item/dislike/`，参数 `aweme_id` + `item_type=0`。
/// 上报失败不影响本地体验：前端仍会本地标记并把这条从推荐流里过滤掉，
/// 所以这里失败只回报 success=false，不弹错。
async fn video_dislike(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    if str_field(&payload, &["aweme_id", "awemeId"]).is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "作品ID不能为空");
    }
    // 负反馈是 fire-and-forget；页面上下文代理失败也只是本地兜底，不弹错。
    match via_page_ensure(&payload, "dislike").await {
        Ok(mut v) => {
            v.as_object_mut().map(|m| m.insert("via_page".into(), json!(true)));
            ok(v)
        }
        Err(msg) => ok(json!({ "success": false, "message": msg })),
    }
}

/// 关注/取消关注。★ 2026-11-20：改走页面上下文代理。
async fn user_follow(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    if str_field(&payload, &["user_id", "userId", "sec_uid", "secUid"]).is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 user_id");
    }
    page_action_response(via_page_ensure(&payload, "follow").await)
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

/// 从 `notice/` 回包里取出通知原始数组，失败时返回**非空**的错误文案。
///
/// 约定（与 `api::list_or_error`、`parse_reply_comments` 同口径）：
/// - 有 `notice_list_v2` / `notice_list` 数组 → 用它，即使 `status_code` 非零
///   （上游偶尔在非零状态里也带数据，不该丢掉）；
/// - 没有数组但 `status_code == 0` → 真的没有通知，返回空列表；
/// - 非零 `status_code` → 报错，文案必须带上状态码，**上游 `status_msg` 为空时
///   也不能回空串**（旧实现 `fail(resp.message())` 就会回 `{"message":""}`）；
/// - 连 `status_code` 都没有 → 请求形态不对，同样报错，不许当成「没有通知」。
fn notices_list_from_body(body: &Value, message: &str) -> Result<Vec<Value>, String> {
    for key in ["notice_list_v2", "notice_list"] {
        if let Some(list) = body.get(key).and_then(|v| v.as_array()) {
            return Ok(list.clone());
        }
    }
    match body.get("status_code").and_then(|v| v.as_i64()) {
        Some(0) => Ok(Vec::new()),
        Some(code) => Err(format!("获取通知失败（status_code={code}）{}", crate::api::status_suffix(message))),
        // 这里**不**提「登录态失效」：真正的未登录 / 要验证已被调用方的
        // `needs_auth_action()` 拦走，走到这一步只能是上游回包异常。
        // 乱说登录态会让前端 `Os()` 命中「登录」而弹「请登录」，
        // 把用户引去白白重扫一遍码。
        None => Err(format!(
            "获取通知失败：上游未返回通知列表（响应缺少 status_code，可能是接口临时异常，请稍后重试）{}",
            crate::api::status_suffix(message)
        )),
    }
}

/// 通知列表。`notice_list_v2` 是抖音新版结构，字段与 Python 版一致地原样透传。
async fn get_notices(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(10)
        .clamp(1, 50);
    let max_time = payload
        .get("max_time")
        .or_else(|| payload.get("maxTime"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let min_time = payload
        .get("min_time")
        .or_else(|| payload.get("minTime"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let notice_group = payload
        .get("notice_group")
        .or_else(|| payload.get("noticeGroup"))
        .and_then(|v| v.as_i64())
        .unwrap_or(960);

    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先设置 Cookie" }));
    };

    let mut params = BTreeMap::new();
    params.insert("is_new_notice".into(), "1".into());
    // 只读不写：原来的 1 会让服务端在每次拉列表后就地标记已读，
    // 用户只是打开消息浮层、根本没点开通知，红点就消失了 —— 不能再传 1。
    // 需要真正标记已读时由前端显式调用 mark_notice_read（参数 ok=1）。
    params.insert("is_mark_read".into(), "0".into());
    params.insert("notice_group".into(), notice_group.to_string());
    params.insert("count".into(), count.to_string());
    params.insert("min_time".into(), min_time.to_string());
    params.insert("max_time".into(), max_time.to_string());

    match client
        .get("/aweme/v1/web/notice/", params, &[("Referer", "https://www.douyin.com/")], None, 1)
        .await
    {
        Ok(resp) => {
            if resp.needs_auth_action() {
                return auth_error(&resp);
            }
            // ★ 2026-12-14：原来这里是「status_code != 0 → fail(resp.message())」
            // 加「列表缺字段 → unwrap_or_default()」。两处都会骗人：
            // 1. `status_msg` 为空时 `fail("")` 回 `{"success": false, "message": ""}`；
            //    前端 `p(e.message || "获取通知失败")` 保住了界面不空白，但用户
            //    只得到一句没有原因的「获取通知失败」，连 status_code 都看不到，
            //    没法判断是接口临时抽风还是真出事；
            // 2. 上游回一个没有 `notice_list_v2` 的短残包（别处实测就是
            //    `{"aweme_list":null}` 这种几十字节形状）在这里被 `unwrap_or_default()`
            //    压成空数组 → `success:true, notices:[], unread_count:0`；
            //    前端 `Ax()` 只在 `success` 时写未读徽章，于是「没取到通知」
            //    被画成「没有新通知」并顺手清掉红点。
            // 判据与 `api::list_or_error` / `parse_reply_comments` 对齐：
            // 有数组就用；`status_code` 明确为 0 才算「真的没有通知」；
            // 其余（非零、或根本没有 `status_code`）一律报错。
            let raw = match notices_list_from_body(&resp.body, &resp.message()) {
                Ok(list) => list,
                Err(message) => return fail(message),
            };
            // 抖音返回的是原始 notice_list_v2，前端要的是归一化结构，必须整形后再给。
            let (notices, unread) = crate::notices::format_notices(&raw);
            let cursor = resp
                .body
                .get("min_time")
                .or_else(|| resp.body.get("max_time"))
                .cloned()
                .unwrap_or(Value::Null);
            ok(json!({
                "success": true,
                "notices": notices,
                "unread_count": unread,
                "cursor": cursor,
                "has_more": resp.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
            }))
        }
        Err(err) => fail(format!("获取通知失败: {err}")),
    }
}

/// 解析 `comment/list/reply/` 的响应体。
///
/// 约定与 `api::parse_comments_body` 一致：**有 `comments` 数组就用**（即使
/// `status_code` 非零，只要带可用数据也不误伤）；没有数组且 `status_code` 非零
/// 就是失败，必须报错，不能把「没拿到数据」说成「这条评论没有回复」。
///
/// 为什么这条要单独写一份：`get_comment_replies` 在 `action_api` 里，而
/// `parse_comments_body` 的文案是「获取评论失败」。这里有两点不同：
/// 1. 文案要说「获取回复」，用户点的是「展开 N 条回复」；
/// 2. 上游现在是空 body（见调用处的取证表），`http::finish` 合成出的
///    `status_code` 是 HTTP 状态 200，不是 0 —— 必须整条判失败。
fn parse_reply_comments(body: &Value, message: &str) -> anyhow::Result<Vec<Value>> {
    if let Some(list) = body.get("comments").and_then(|v| v.as_array()) {
        return Ok(list.iter().map(crate::format::comment_item).collect());
    }
    let status_code = body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
    if status_code == 200 && message.contains("请求失败") {
        // http::finish 对「HTTP 200 + 0 字节」合成的就是这个形状。
        // 报 status_code=200 对用户毫无意义，直接说明现象。
        anyhow::bail!(
            "获取回复失败：抖音返回了空响应（该接口当前不可用，评论列表里的回复数可能仍然可用）"
        );
    }
    if status_code != 0 {
        anyhow::bail!(
            "获取回复失败（status_code={status_code}）{}",
            crate::api::status_suffix(message)
        );
    }
    Ok(Vec::new())
}

async fn get_comment_replies(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let aweme_id = str_field(&payload, &["aweme_id", "awemeId"]);
    let comment_id = str_field(&payload, &["comment_id", "commentId"]);
    if aweme_id.is_empty() || comment_id.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 aweme_id 或 comment_id");
    }
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(6)
        .clamp(1, 50);
    let cursor = payload
        .get("cursor")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // ★ 2026-12-04 修复：与 Python 版 `src/api/comment_readers.py` 的
    // `get_comment_replies()` 对齐。原来这里漏了 `aweme_id` 与 `pc_img_format`
    // 两个参数：只带 `item_id` 时上游照样 200，但 `comments` 恒为空数组，
    // 于是前端「展开 N 条回复」永远展不开。
    let mut params = BTreeMap::new();
    params.insert("item_id".into(), aweme_id.clone());
    params.insert("aweme_id".into(), aweme_id.clone());
    params.insert("comment_id".into(), comment_id.clone());
    params.insert("cursor".into(), cursor.to_string());
    params.insert("count".into(), count.to_string());
    params.insert("pc_img_format".into(), "webp".into());
    params.insert("item_type".into(), "0".into());

    let referer = format!("https://www.douyin.com/video/{aweme_id}");
    match client
        .get(
            "/aweme/v1/web/comment/list/reply/",
            params,
            &[
                ("Origin", "https://www.douyin.com"),
                ("Referer", referer.as_str()),
                ("sec-fetch-site", "same-site"),
            ],
            Some("https://www-hj.douyin.com"),
            // ★ 2026-12-04 修复：这里原来传 1（sign_detail 签名），而 reply 类接口
            // 只认 sign_reply 签名（sign_mode=2，见 sign.rs:308 `sign_for_uri` 的
            // 「含 reply 走 reply 模式」规则）。签名模式不匹配时上游不报错，而是
            // 回一个 200 + 空 comments，前端因此永远「展开不了回复」。
            2,
        )
        .await
    {
        Ok(resp) => {
            if resp.needs_auth_action() {
                return auth_error(&resp);
            }
            // ★ 2026-12-13 修复（与 §3.82 的 `get_comments` 同一类伪成功）：
            // 上游对这个接口现在恒回 **HTTP 200 + 0 字节 body**。`http::finish`
            // 会把空 body 合成为 `{"status_code":200,"status_msg":"请求失败",...}`，
            // 而 `needs_auth_action()` 为 false（既非未登录也非要验证），于是旧代码
            // 一路走到 `.get("comments").and_then(as_array).unwrap_or_default()`，
            // 把「一个字节都没拿到」渲染成 `success:true, comments:[], total:0`。
            // 用户点「展开 N 条回复」永远是空的，且看不出任何异常。
            //
            // 取证（2026-12-13，真实 cid `7714716579677848377`，`comment/list` 里
            // `reply_comment_total` 明确是 9）：
            // | 形态 | 结果 |
            // | --- | --- |
            // | www-hj + a_bogus(reply 模式) | 200 / 0 字节 |
            // | www-hj + a_bogus(detail 模式) | 200 / 0 字节 |
            // | www-hj + webSign（uifid+timestamp+md5 三件套） | 200 / 0 字节 |
            // | www.douyin.com 同 host | 200 / 0 字节 |
            // | 补 fp/verifyFp/uifid/webid + x-secsdk-csrf-token | 200 / 0 字节 |
            // | 换 `level` / `insert_ids` / `whale_cut_token` / `reply_id` / `item_type=1` | 200 / 0 字节 |
            // | POST（参数走 form body） | 200 / 0 字节 |
            // | 代理窗页面内同源 fetch（真实登录态） | 200 / 0 字节 |
            // 对照：同一连接、同一签名方式打 `comment/list/` 正常回 52 KB +
            // `comments[0].cid` 就是那个 cid。所以这不是「少传了某个参数」，
            // 而是该接口当前的线上语义就是空响应 —— 我们无法凭空补出数据。
            // 既然拿不到，就必须如实报错，不能继续伪成功。
            let comments = match parse_reply_comments(&resp.body, &resp.message()) {
                Ok(list) => list,
                Err(err) => return fail(err.to_string()),
            };
            ok(json!({
                "success": true,
                "comments": comments,
                "total": resp.body.get("total").cloned().unwrap_or(Value::from(0)),
                "cursor": resp.body.get("cursor").cloned().unwrap_or(Value::from(0)),
                "has_more": resp.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
            }))
        }
        Err(err) => fail(format!("获取回复失败: {err}")),
    }
}

/// 收藏合集列表。
async fn get_collected_mixes(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let cursor = payload
        .get("cursor")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    let mut params = BTreeMap::new();
    params.insert("cursor".into(), cursor.to_string());
    params.insert("count".into(), count.to_string());
    // ★ 2026-12-13：**必须带 sec_user_id，且必须带收藏页 Referer**。实测这四种形态
    // （同一 Cookie、webSign 签名、同一秒内连打）：
    // | 参数 | 上游回包 |
    // | --- | --- |
    // | 无 sec_user_id + 无 Referer | `status_code:0, status_msg:"blocked"`（115 B） |
    // | 无 sec_user_id + 有 Referer | `status_code:5, "参数不合法"`（113 B） |
    // | 有 sec_user_id + 有 Referer | `status_code:3002279, "该用户已将收藏列表设为私密…"`（136 B） |
    // 旧代码两样都没有，拿到的正好是最坏的那一种：`status_code:0` + `mix_infos:null`
    // → `.unwrap_or_default()` → `success:true, data:[]`
    // → 用户看到「你没有收藏任何合集」，其实连请求都没被上游认真处理。
    // 对齐 web 端：收藏合集是「我自己的」，sec_user_id 用当前登录账号（与 `my_sec_uid`
    // 同口径），Referer 用收藏页那条（Python 版 `mix_service.py` 也是这条）。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    if !current_sec_uid.is_empty() {
        params.insert("sec_user_id".into(), current_sec_uid);
    }
    let headers = [(
        "Referer",
        "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
    )];

    match client
        .get("/aweme/v1/web/mix/listcollection/", params, &headers, None, 3)
        .await
    {
        Ok(resp) => {
            if resp.needs_auth_action() {
                return auth_error(&resp);
            }
            let raw = match resp
                .body
                .get("mix_infos")
                .or_else(|| resp.body.get("mix_list"))
                .and_then(|v| v.as_array())
            {
                Some(list) => list.clone(),
                // 没有数组：先挡掉「上游根本没认这次请求」的那种伪 0。
                None if resp.message().eq_ignore_ascii_case("blocked") => {
                    return fail("获取收藏合集失败：上游拒绝了该请求（签名/Referer 不匹配）");
                }
                // 其余交给统一分档：`status_code:0` + 无列表 = 真的没有收藏合集；
                // `3002279`（收藏列表设为私密）/`5`（参数不合法）必须报错。
                None => match crate::api::list_or_error(
                    &resp.body,
                    "mix_infos",
                    "收藏合集",
                    &resp.message(),
                ) {
                    Ok(list) => list,
                    Err(err) => return fail(err.to_string()),
                },
            };
            let items: Vec<Value> = raw
                .iter()
                .map(|mix| {
                    // ★ 2026-12-02 Bug 1：这里原来只发 `cover` / `statistics` 两个名字，
                    // 而前端 CollectedMixItem 读的是 `cover_url` / `statis` / `author` /
                    // `update_time` / `mix_type`。字段名对不上 → statis 恒为 undefined →
                    // episodeCount=0 → 每张合集卡封面都落到 fallback 文案「收藏合集」，
                    // 一屏十几张全一样，用户看到的就是「合集角标重复」。
                    // 同时这里原先只发 6 个字段，作者/更新时间/类型全丢。
                    // 统一对齐 get_author_mixes 的契约：双份别名 + 完整字段。
                    let cover =
                        crate::format::first_url(mix.get("cover_url").unwrap_or(&Value::Null));
                    // listcollection 上游对收藏合集恒不返回 statis（实测全 {}），
                    // 但 mix_info 里可能带 `statis`；两处都试，仍为空时下面是空对象。
                    let statis = mix
                        .get("statis")
                        .or_else(|| mix.get("statistics"))
                        .cloned()
                        .unwrap_or(json!({}));
                    json!({
                        "mix_id": crate::format::str_at(mix, "mix_id"),
                        "mix_name": crate::format::str_at(mix, "mix_name"),
                        "cover": cover,
                        "cover_url": cover,
                        "desc": crate::format::str_at(mix, "desc"),
                        "statis": statis,
                        "statistics": statis,
                        "author": mix.get("author").cloned().unwrap_or(json!({})),
                        "create_time": mix.get("create_time").cloned().unwrap_or(Value::from(0)),
                        "update_time": mix.get("update_time").cloned().unwrap_or(Value::from(0)),
                        "mix_type": mix.get("mix_type").cloned().unwrap_or(Value::from(0)),
                    })
                })
                .collect();
            if items.is_empty() {
                // 空列表还要排掉「会话失效」：`mix/listcollection` 在未登录时也可能
                // 回不出数据，而 `favorite`/`listcollection` 这类接口会话失效时的
                // 空响应与真实空列表无法区分（见 api.rs 的 empty_my_list_login_gap）。
                if let Some(resp) = crate::api::empty_my_list_login_gap(&client, "收藏合集").await
                {
                    return resp;
                }
            }
            ok(json!({
                "success": true,
                "data": items,
                "cursor": resp.body.get("cursor").cloned().unwrap_or(Value::from(0)),
                "has_more": resp.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
            }))
        }
        Err(err) => fail(format!("获取合集失败: {err}")),
    }
}

/// 合集 id 是否为上游认得的形态：纯数字、15~24 位（真实 snowflake 是 19 位）。
///
/// 只做形态校验，不校验存在性 —— 目的是拦住 `"0"` / `"abc"` 这类注定空转的输入，
/// 让它们立刻 400，而不是把整条降级链（webSign → 冷启动代理窗 → 3 次页面重试 →
/// sign_mode 3/1 各一轮）走满 45.7 秒再回一个空列表。
fn valid_mix_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().all(|c| c.is_ascii_digit())
        && (15..=24).contains(&id.len())
}

/// 某个合集里的作品列表。
async fn get_mix_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let series_id = str_field(&payload, &["series_id", "seriesId", "mix_id", "mixId"]);
    if series_id.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 series_id");
    }
    // ★ 2026-12-13：非法 id 不要进降级链。
    //
    // 实测 `mix_id:"0"` 要 **45.7 秒**才回一个空列表：webSign 拿不到 → 冷启动作代理窗 →
    // 页面上下文重试 3 次（每次隔 1.5s）→ 再按 sign_mode 3/1 各打一轮，每一层都是
    // 「成功但空」，于是整条链走满。真实合集 id 是 19 位 snowflake，纯数字；
    // 不满足就直接 400，省掉一次 45 秒空转。
    if !valid_mix_id(&series_id) {
        return fail_code(StatusCode::BAD_REQUEST, "合集 id 不合法");
    }
    let count = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let cursor = payload
        .get("cursor")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    let mut params = BTreeMap::new();
    params.insert("mix_id".into(), series_id.clone());
    params.insert("cursor".into(), cursor.to_string());
    params.insert("count".into(), count.to_string());

    // ★ 2026-11-22：合集视频列表优先走页面上下文 GET —— 纯 HTTP（sign_mode=1 无
    // webSign）打 /aweme/v1/web/mix/aweme/ 被 Argus 403（实测 success:False），
    // 页面 fetch 天然绕过（author_mixes 同款方案已验证）。
    // ★ 2026-11-29：**先走纯 HTTP 的 webSign（sign_mode=3）**，成本 0、不碰页面。
    //
    // 实测（`_probe_websign_mix.py`，直接用 config.json 的 cookie 复算）：
    //   `msg = "{uifid}_{ts}_{WEB_SIGN_SALT}_{query}"` 的 MD5 → 200、`aweme_list` **9 条**，
    //   与代理窗停在 `jingxuan` 上页面内 fetch 的结果完全一致。
    //
    // 为什么必须提前：⑧「有些有合集的却不显示」的根因就是这条链。代理窗为了省内存
    // 首屏/停放页被改成 `robots.txt`（纯文本），而 `mix/aweme` 需要页面里的 SPA
    // fetch 签名器（a_bogus / webSign 三件套）——纯文本页没有，于是
    // `403 Blocked by ArgusSecurityPlugin Uifid Not Found`，前端只看到 `blocked`
    // 或空列表。恢复停放页到 `jingxuan` 虽然能修，但内存会从 300MB 涨回 1330MB，
    // 与「资源占用优化到最低」冲突。纯 HTTP + webSign 同时满足两边。
    //
    // 失败（UIFID 缺失 / 被风控）才回落到页面 fetch，再回落到 sign_mode=1 老路径。
    let mut websign_err = String::new();
    match client
        .get(
            "/aweme/v1/web/mix/aweme/",
            params.clone(),
            &[("Referer", "https://www.douyin.com/")],
            None,
            3,
        )
        .await
    {
        Ok(resp) => {
            // ★ 2026-12-12：走 mix_items 而不是裸 recommended_video —— 后者拿不到
            // 顶层 `item_id_to_episode`，合集里每条视频就没有集数。
            let items = mix_items(&resp.body);
            if !items.is_empty() {
                eprintln!("[mix_videos] webSign 纯 HTTP 命中 {} 条，无需页面上下文", items.len());
                return ok(json!({
                    "success": true,
                    "data": items,
                    "cursor": resp.body.get("cursor").cloned().unwrap_or(Value::from(0)),
                    "has_more": resp.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
                }));
            }
            // ★ 2026-12-11：空列表要分两种，不能一律当「参数没热」去重试。
            //
            // 实测（15 个收藏合集逐个打 webSign）：13 个命中 4~15 条，响应里都带
            // `cursor` 与 `item_id_to_episode`；另 2 个（`7303058686602119219`
            // 「朱耳虫创建的合集」、`7188767021683705911`「《长视频小故事》」）
            // 回 `status_code:0` + `aweme_list: []`，**且整份 JSON 里没有 `cursor` 键**，
            // 连打 3 次都是 0 条，`mix/detail` 也是 `ids: []`、`updated_to_episode: 0`
            // —— 这个合集本身就是空的（或作者已设为不可见）。
            //
            // 旧实现把它当竞态：3 次页面 fetch（每次都要冷启代理窗 20~40s）+ 后续
            // 回退，实测同一个请求 **42.83s** 才回一个空列表。用户看到的就是
            // 「点开合集转圈快一分钟，然后什么都没有」。
            //
            // 判据用「有没有 `cursor` 键」而不是「列表为空」：真正被风控/未就绪的
            // 响应不会是 `status_code:0` 的完整成功体；而空合集恰好缺这个键。
            // 误判代价只是「该合集暂无视频」提前 40s 出现，仍然可以说清。
            if mix_empty_is_conclusive(&resp) {
                eprintln!(
                    "[mix_videos] 合集 {series_id} 服务端回空且无 cursor 键 → 判为真空合集，跳过页面重试"
                );
                return ok(json!({
                    "success": true,
                    "data": Vec::<Value>::new(),
                    "cursor": 0,
                    "has_more": false,
                    "empty": true,
                }));
            }
            // ★ 2026-12-13：`status_code:4` = 上游**不认这个 mix_id**（不存在 / 已删）。
            //
            // 实测（webSign 纯 HTTP，逐字）：`mix_id:"7199999999999999999"`、
            // `"7000000000000000001"`、`"123456789012345"`、真实 id 改末位
            // `"7703852540084881463"` 全部回 `{"aweme_list":null,"log_pb":{…},"status_code":4}`
            // —— HTTP 200、没有 `status_msg`、连打 3 次都一样，耗时 0.16~0.23s。
            // 而真实合集是 `status_code:0` + 带 `cursor`。
            //
            // 这类 id **格式合法**（19 位纯数字），`valid_mix_id` 拦不住；旧实现把它当
            // 「成功但空」，于是走满整条降级链：冷启动作代理窗 + 3 次页面重试（1.5s 间隔）
            // + sign_mode 3/1 各一轮，实测 **41.35s / 44.86s** 才回一个空列表。
            //
            // 判据只看 `status_code == 4`，但**不凭一次**定案：隔 300ms 再探两次，
            // 三次全是 4 才 404（共约 0.6s，仍比走满降级链的 41~45s 快两个数量级）。
            // 任何一次拿到列表就按瞬态处理，直接返回那批数据。
            if mix_not_found_is_conclusive(&resp) {
                let mut confirmed_missing = true;
                let mut recovered: Option<crate::http::ApiResponse> = None;
                for _ in 0..2 {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    match client
                        .get(
                            "/aweme/v1/web/mix/aweme/",
                            params.clone(),
                            &[("Referer", "https://www.douyin.com/")],
                            None,
                            3,
                        )
                        .await
                    {
                        Ok(r) if mix_not_found_is_conclusive(&r) => {}
                        Ok(r) => {
                            confirmed_missing = false;
                            recovered = Some(r);
                            break;
                        }
                        // 重探本身失败：不敢断言「不存在」，交回原降级链。
                        Err(_) => {
                            confirmed_missing = false;
                            break;
                        }
                    }
                }
                if confirmed_missing {
                    eprintln!(
                        "[mix_videos] 合集 {series_id} 连续 3 次 status_code=4 → 判为不存在/已删除，跳过降级链"
                    );
                    return fail_code(StatusCode::NOT_FOUND, "合集不存在或已删除");
                }
                if let Some(r) = recovered {
                    let retry_items = mix_items(&r.body);
                    if !retry_items.is_empty() {
                        eprintln!(
                            "[mix_videos] 重探命中 {} 条（首次 status_code=4 是瞬态）",
                            retry_items.len()
                        );
                        return ok(json!({
                            "success": true,
                            "data": retry_items,
                            "cursor": r.body.get("cursor").cloned().unwrap_or(Value::from(0)),
                            "has_more": r.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
                        }));
                    }
                }
            }
            websign_err = format!(
                "webSign 未取到列表: http {} {}",
                resp.status,
                resp.message()
            );
            eprintln!("[mix_videos] {websign_err}，回落页面上下文");
        }
        Err(err) => {
            websign_err = format!("webSign 失败: {err}");
            eprintln!("[mix_videos] {websign_err}，回落页面上下文");
        }
    }

    let page_url = format!(
        "https://www.douyin.com/aweme/v1/web/mix/aweme/?device_platform=webapp&aid=6383&channel=channel_pc_web&mix_id={}&cursor={}&count={}",
        urlencoding::encode(&series_id),
        cursor,
        count
    );
    // ★ 2026-11-25：代理窗没在跑时先拉起 —— 否则 page_fetch_get 直接 Err，
    // 静默回退纯 HTTP 被 Argus 判 blocked，用户看到「合集打开没视频」。
    if !ensure_action_proxy().await {
        eprintln!("[mix_videos] 动作代理窗拉起失败，回退 HTTP（大概率被风控拦截）");
    }
    // ★ 2026-11-25：代理窗刚拉起时页面还在导航，第一次 fetch 可能拿到空/失败（实测
    // 拉起后 16s 那次回 blocked，等页面 settle 再打就 15 条）。这里重试 3 次、每次隔
    // 1.5s，把启动竞态消化掉，避免直接落到会被风控拦的纯 HTTP 分支。
    const PAGE_FETCH_ATTEMPTS: usize = 3;
    let mut page_last_err = String::new();
    for attempt in 0..PAGE_FETCH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        match crate::page_proxy::page_fetch_get(&page_url).await {
            Ok(v) => {
                let target = &v;
                let http_status = target.get("http_status").and_then(|x| x.as_u64()).unwrap_or(0);
                let body = target.get("body").and_then(|x| x.as_str()).unwrap_or("");
                if http_status == 200 {
                    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                        let sc = parsed.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
                        if sc == 0 {
                            let items = mix_items(&parsed);
                            // ⑧ 合集「有时打开没视频」：页面上下文偶尔返回 status_code=0 但
                            // aweme_list 为空（参数还没热 / 抖音偶发空列表）。此时若直接返回
                            // 空数组，前端只会显示「该合集暂无视频」。改成重试/落到下面的 HTTP
                            // 分支再试，两条链路都空才认定为真空。
                            if !items.is_empty() {
                                return ok(json!({
                                    "success": true,
                                    "data": items,
                                    "cursor": parsed.get("cursor").cloned().unwrap_or(Value::from(0)),
                                    "has_more": parsed.get("has_more").cloned().unwrap_or(Value::Bool(false)),
                                }));
                            }
                            page_last_err =
                                "page fetch 返回空列表（status_code=0）".to_string();
                            eprintln!("[mix_videos] 第 {} 次 page fetch 空列表，重试", attempt + 1);
                            continue;
                        }
                    }
                }
                // 页面请求失败（未登录/网络）→ 重试，最后落到 HTTP 分支
                page_last_err = format!("page fetch 未走通: {v}");
                eprintln!("[mix_videos] 第 {} 次 page fetch 未走通，重试", attempt + 1);
            }
            Err(err) => {
                page_last_err = err.clone();
                eprintln!("[mix_videos] 第 {} 次 page fetch 不可用: {err}", attempt + 1);
            }
        }
    }
    eprintln!("[mix_videos] 页面上下文 {} 次均失败（{page_last_err}），回退 HTTP", PAGE_FETCH_ATTEMPTS);

    // ★ 回退分支同样要 webSign：`mix/aweme` 与 `aweme/post` 同属受保护接口族，
    // sign_mode=1（a_bogus）会被 Argus 403，回退也就等于白回退。
    //
    // ★ 2026-12-09：两种模式都要试，但**不能「谁先来就用谁」**：
    //   - 旧写法 `Ok(resp) if !needs_auth_action() => break` 会在「HTTP 200 +
    //     status_code 0 + 空列表」时立刻收工，永远轮不到 a_bogus 再试一把
    //     （与 ⑧「合集偶尔空列表」同一类症状）；
    //   - 旧写法还会用后一次 `Err` 覆盖前一次「有响应但需认证」的结果，
    //     最终提示从「被风控」退化成「网络错误」。
    // 这里按优先级保留**最优**响应：有列表 > 成功但空 > 需认证 > 错误。
    let mut best: Option<(u8, Result<crate::http::ApiResponse, String>)> = None;
    for sign_mode in [3u8, 1u8] {
        let attempt = client
            .get("/aweme/v1/web/mix/aweme/", params.clone(), &[], None, sign_mode)
            .await;
        let (rank, entry) = match attempt {
            Ok(resp) => {
                let rank = if resp.needs_auth_action() {
                    1
                } else if mix_items(&resp.body).is_empty() {
                    2
                } else {
                    3
                };
                (rank, Ok(resp))
            }
            Err(err) => (0, Err(err.to_string())),
        };
        if best.as_ref().map(|(r, _)| rank > *r).unwrap_or(true) {
            best = Some((rank, entry));
        }
    }
    let http_resp: anyhow::Result<crate::http::ApiResponse> = match best {
        Some((_, Ok(resp))) => Ok(resp),
        Some((_, Err(err))) => Err(anyhow::anyhow!(err)),
        None => Err(anyhow::anyhow!("无可用签名模式")),
    };
    match http_resp
    {
        Ok(resp) => {
            if resp.needs_auth_action() {
                return auth_error(&resp);
            }
            let items = mix_items(&resp.body);
            ok(json!({
                "success": true,
                "data": items,
                "cursor": resp.body.get("cursor").cloned().unwrap_or(Value::from(0)),
                "has_more": resp.body.get("has_more").cloned().unwrap_or(Value::Bool(false)),
            }))
        }
        Err(err) => fail(format!(
            "获取合集作品失败: {err}（webSign 首次尝试：{}）",
            if websign_err.is_empty() { "无" } else { &websign_err }
        )),
    }
}

/// 「webSign 回了空列表」是否已经是**终态**（真空合集），不必再花 40s 去试页面上下文。
///
/// 判据来自实测（15 个收藏合集逐个打）：正常合集回 `status_code:0` 且响应里带
/// `cursor` + `item_id_to_episode`；空合集回 `status_code:0`、`aweme_list: []`、
/// **整份 JSON 没有 `cursor` 键**，连打 3 次都一样，`mix/detail` 的 `ids` 也是空。
/// 而被风控/未登录的响应会带 `status_code != 0` 或 `needs_auth_action()`，不走这条。
fn mix_empty_is_conclusive(resp: &crate::http::ApiResponse) -> bool {
    resp.status == 200
        && !resp.needs_auth_action()
        && resp.body.get("status_code").and_then(Value::as_i64) == Some(0)
        && resp.body.get("cursor").is_none()
        && mix_items(&resp.body).is_empty()
}

/// 「上游不认这个 mix_id」是否已经是**终态**（合集不存在 / 已删除）。
///
/// 判据来自实测（webSign 纯 HTTP，逐字）：不存在的 id 恒回
/// `{"aweme_list":null,"log_pb":{…},"status_code":4}` —— HTTP 200、没有 `status_msg`、
/// 没有 `cursor`、连打 3 次都一样；真实合集是 `status_code:0` + 带 `cursor`。
/// 被风控/未登录会带 `needs_auth_action()`，不走这条。
fn mix_not_found_is_conclusive(resp: &crate::http::ApiResponse) -> bool {
    resp.status == 200
        && !resp.needs_auth_action()
        && resp.body.get("status_code").and_then(Value::as_i64) == Some(4)
}

/// 把 `mix/aweme` 的 `aweme_list` 归一成前端要的结构。
///
/// ★ 2026-12-12：`mix/aweme` 顶层有 `item_id_to_episode`（`{aweme_id: 集数}`，
/// 1 基），这是**权威集数**：`mix_info.statis.current_episode` 也带同样的值，
/// 但分页时偶尔缺失/滞后。这里用 map 覆盖一遍，前端就不必靠标题正则猜集数
/// （实测「AI宝藏工具」14 集标题里 0 集带「第N集」，正则方案必然失败）。
fn mix_items(body: &Value) -> Vec<Value> {
    let episode_map: std::collections::HashMap<String, i64> = body
        .get("item_id_to_episode")
        .and_then(|v| {
            // 上游可能是对象，也可能被序列化成 JSON 字符串（实测两种都出现过）。
            if v.is_object() {
                Some(v.clone())
            } else {
                v.as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
            }
        })
        .and_then(|v| v.as_object().cloned())
        .map(|map| {
            map.into_iter()
                .filter_map(|(k, v)| v.as_i64().map(|n| (k, n)))
                .collect()
        })
        .unwrap_or_default();
    body.get("aweme_list")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|aweme| {
                    let mut item = crate::format::recommended_video(aweme)?;
                    let aweme_id = item
                        .get("aweme_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if let Some(ep) = episode_map.get(&aweme_id).copied() {
                        if let Some(mix) = item.get_mut("mix_info").and_then(|v| v.as_object_mut()) {
                            mix.insert("episode".into(), Value::from(ep));
                        }
                    }
                    Some(item)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 某个作者（主页）的合集列表。
///
/// 前端 dm-author-mix 已实现 UI（作者主页「合集」Tab），本路由补齐后端：
/// 上游 `GET /aweme/v1/web/user/mix/listcollection/`，参数 `sec_user_id / count / cursor`。
/// 输出结构见下方 items 构造（`data: [{mix_id, mix_name, cover, cover_url, desc, statis,
/// statistics, author, create_time, update_time, mix_type}]`），与 `get_collected_mixes` 对齐。
async fn get_author_mixes(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let sec_uid = str_field(&payload, &["sec_uid", "secUid", "sec_user_id", "secUserId"]);
    if sec_uid.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 sec_uid");
    }
    let max_mixes = payload
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let Some(client) = state.client().await else {
        return fail_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // ★ 2026-12-14：与 `api.rs::user_videos` 同一口径 —— 看**自己的**作品
    // 不能带 `publish_video_strategy_type=2`（带了上游回 status_code=8，
    // 于是一个有合集的自己的账号在这个 Tab 上永远「没有合集」）。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let strategy = crate::api::publish_strategy_for(&sec_uid, &current_sec_uid);

    // ★ 2026-11-29：作者合集数据源换掉 listcollection。
    // 实测 /aweme/v1/web/mix/listcollection/ 语义是「收藏的合集」，抖音对普通作者一律回
    // status_code 3002279「该用户已将收藏列表设为私密，收藏的内容不可见」；
    // /aweme/v1/web/mix/list/ 对作者恒为空（total/mix_infos 都是 null）；
    // /aweme/v1/web/user/mix/list/ 与 /mix/series/list/ 都是 404（Unsupported path）。
    // 唯一可靠的路：先拉作者作品列表，从中聚合出 distinct mix_info.mix_id
    // （用户问的「有些有合集的但是不显示」正是这里——以前靠 listcollection 永远拿不到），
    // 再对每个 mix_id 打 /aweme/v1/web/mix/detail/ 补 desc / statis / author / update_time。
    let mut mix_ids: Vec<String> = Vec::new();
    let mut seen_mix: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut max_cursor: i64 = 0;
    let mut pages = 0usize;
    let mut first_page_ok = false;
    while pages < 5 && mix_ids.len() < max_mixes {
        pages += 1;
        let mut params = BTreeMap::new();
        if let Some(strategy) = strategy {
            params.insert("publish_video_strategy_type".into(), strategy.to_string());
        }
        params.insert("max_cursor".into(), max_cursor.to_string());
        params.insert("sec_user_id".into(), sec_uid.clone());
        params.insert("locate_query".into(), "false".into());
        params.insert("show_live_replay_strategy".into(), "1".into());
        params.insert("need_time_list".into(), "0".into());
        params.insert("time_list_query".into(), "0".into());
        params.insert("whale_cut_token".into(), String::new());
        params.insert("count".into(), "50".into());
        let resp = match client
            .get(
                "/aweme/v1/web/aweme/post/",
                params,
                &[("Referer", "https://www.douyin.com/")],
                None,
                3,
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                if pages == 1 {
                    return fail(format!("获取作者作品失败: {err}"));
                }
                break;
            }
        };
        if resp.needs_auth_action() {
            return auth_error(&resp);
        }
        // ★ 2026-12-13：会话失效时 `aweme/post` 回 200 + 0 字节（四组 sec_uid
        // 实测一致）。旧代码 `unwrap_or_default()` 把它压成空列表、`first_page_ok`
        // 置真，最终回 `success:true, data:[]` —— 用户看到的是「这个作者没有合集」。
        // 与 `api.rs::user_videos` 同口径：交给 `list_or_error` 判断。
        let list = match crate::api::list_or_error(
            &resp.body,
            "aweme_list",
            "作者作品",
            &resp.message(),
        ) {
            Ok(list) => list,
            Err(err) => {
                if pages == 1 {
                    if let Some(resp) =
                        crate::api::empty_my_list_login_gap(&client, "该作者的合集").await
                    {
                        return resp;
                    }
                    return fail(format!("获取作者作品失败: {err}"));
                }
                break;
            }
        };
        first_page_ok = true;
        if list.is_empty() {
            break;
        }
        for aweme in &list {
            let mix_info = match aweme.get("mix_info") {
                Some(v) if !v.is_null() => v,
                _ => continue,
            };
            let mix_id = crate::format::str_at(mix_info, "mix_id").to_string();
            if mix_id.is_empty() || !seen_mix.insert(mix_id.clone()) {
                continue;
            }
            mix_ids.push(mix_id);
            if mix_ids.len() >= max_mixes {
                break;
            }
        }
        let has_more = resp
            .body
            .get("has_more")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if has_more != 1 {
            break;
        }
        let next = resp
            .body
            .get("max_cursor")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if next <= max_cursor {
            break;
        }
        max_cursor = next;
    }

    if !first_page_ok {
        return fail("获取作者作品失败：作品列表不可用");
    }
    if mix_ids.is_empty() {
        return ok(json!({ "success": true, "data": [], "cursor": 0, "has_more": false }));
    }

    // 页面上下文可用性：mix/detail 纯 HTTP 会被 Argus 拦，统一走代理窗页面 fetch。
    if !ensure_action_proxy().await {
        eprintln!("[author_mixes] 动作代理窗拉起失败，mix/detail 可能拿不到详情");
    }

    let mut items: Vec<Value> = Vec::new();
    for mix_id in &mix_ids {
        let mut name = String::new();
        let mut cover = String::new();
        let mut desc = String::new();
        let mut statis = json!({});
        let mut author = json!({});
        let mut create_time = Value::from(0);
        let mut update_time = Value::from(0);
        let mut mix_type = Value::from(0);

        let page_url = format!(
            "https://www.douyin.com/aweme/v1/web/mix/detail/?device_platform=webapp&aid=6383&channel=channel_pc_web&mix_id={}",
            urlencoding::encode(mix_id)
        );
        let mut detail_ok = false;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
            let Ok(v) = crate::page_proxy::page_fetch_get(&page_url).await else {
                continue;
            };
            let http_status = v.get("http_status").and_then(|x| x.as_u64()).unwrap_or(0);
            let body = v.get("body").and_then(|x| x.as_str()).unwrap_or("");
            if http_status != 200 {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(body) else {
                continue;
            };
            let sc = parsed.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
            if sc != 0 {
                continue;
            }
            let Some(mi) = parsed.get("mix_info").filter(|v| !v.is_null()) else {
                continue;
            };
            name = crate::format::str_at(mi, "mix_name").to_string();
            cover = crate::format::first_url(mi.get("cover_url").unwrap_or(&Value::Null));
            desc = crate::format::str_at(mi, "desc").to_string();
            statis = mi
                .get("statis")
                .or_else(|| mi.get("statistics"))
                .cloned()
                .unwrap_or(json!({}));
            author = mi.get("author").cloned().unwrap_or(json!({}));
            create_time = mi.get("create_time").cloned().unwrap_or(Value::from(0));
            update_time = mi.get("update_time").cloned().unwrap_or(Value::from(0));
            mix_type = mi.get("mix_type").cloned().unwrap_or(Value::from(0));
            detail_ok = true;
            break;
        }
        if !detail_ok {
            eprintln!("[author_mixes] mix/detail 未取到 {mix_id}，仅用作品里的 mix_id 展示");
        }
        items.push(json!({
            "mix_id": mix_id,
            "mix_name": name,
            "cover": cover,
            "cover_url": cover,
            "desc": desc,
            "statis": statis,
            "statistics": statis,
            "create_time": create_time,
            "update_time": update_time,
            "mix_type": mix_type,
            "author": author,
        }));
    }

    ok(json!({
        "success": true,
        "data": items,
        "cursor": 0,
        "has_more": false,
    }))
}

/// 评论点赞。抖音该接口同样在 www-hj 域名下。
/// 评论点赞。★ 2026-11-20：改走页面上下文代理。
async fn comment_digg(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    if str_field(&payload, &["aweme_id", "awemeId"]).is_empty()
        || str_field(&payload, &["comment_id", "commentId"]).is_empty()
    {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 aweme_id 或 comment_id");
    }
    page_action_response(via_page_ensure(&payload, "comment_digg").await)
}

/// 发布评论。★ 2026-11-20：改走页面上下文代理（发评论风控最严，纯 HTTP 必烧会话）。
///
/// ★ 2026-12-14：支持**带图评论**。前端除了 `text` 还会带 `image_data_url`
/// （base64 data URL，也可以直接给裸 base64）与可选 `width`/`height`/`file_name`。
/// 顺序是「先传图、拿到了 uri 才发评论」：传图失败时评论一个字都不会发出去，
/// 用户看到的只是一句错误 —— 反过来会留下一条缺图的评论。
///
/// 只带图不带文字也是合法的（抖音允许纯图评论），所以 `text` 为空时
/// 只要给了图片就放行。
async fn comment_publish(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let aweme_id = str_field(&payload, &["aweme_id", "awemeId"]);
    if aweme_id.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "缺少 aweme_id 或 text");
    }
    let raw = str_field(&payload, &["image_data_url", "imageDataUrl"]);
    let text = str_field(&payload, &["text"]);
    if text.is_empty() && raw.is_empty() {
        return fail_code(StatusCode::BAD_REQUEST, "请输入评论内容或添加图片");
    }
    let mut payload = payload;
    if !raw.is_empty() {
        let bytes = match crate::im_upload::decode_data_url(&raw) {
            Ok(bytes) => bytes,
            Err(err) => return ok(json!({ "success": false, "message": err })),
        };
        let file_name = str_field(&payload, &["file_name", "fileName"]);
        let prepared = match crate::comment_image::prepare_comment_image(&bytes, &file_name) {
            Ok(prepared) => prepared,
            Err(err) => return ok(json!({ "success": false, "message": err })),
        };
        let uid = {
            let config = state.config.read().await;
            crate::im::current_uid_of(&config)
        };
        if uid.trim().is_empty() {
            return ok(json!({
                "success": false,
                "need_login": true,
                "message": "请先完成一次登录（缺少当前账号 uid），再发带图评论",
            }));
        }
        let net = state.net.read().await.clone();
        let (ssl_verify, proxy) = (net.ssl_verify, net.proxy.clone());
        let http = match crate::im_upload::build_upload_client(ssl_verify, proxy.as_deref()) {
            Ok(client) => client,
            Err(err) => return ok(json!({ "success": false, "message": format!("创建上传客户端失败：{err}") })),
        };
        let measured = crate::comment_image::CommentImage {
            uri: String::new(),
            width: prepared.width,
            height: prepared.height,
            format: prepared.format.clone(),
        };
        // ★ 上传必须先把代理窗拉起来：换凭证走的是**页面上下文** GET。
        if !ensure_action_proxy().await {
            return ok(json!({
                "success": false,
                "need_action_proxy": true,
                "message": "动作代理不可用：代理窗启动超时，请稍后重试",
            }));
        }
        let uploaded = match crate::comment_image::upload_comment_image(
            &http,
            &uid,
            &prepared.data,
            &prepared.file_name,
            measured,
        )
        .await
        {
            Ok(image) => image,
            Err(err) => {
                if err.contains(crate::comment_image::NEED_LOGIN) {
                    return ok(json!({
                        "success": false,
                        "need_login": true,
                        "message": "传图凭证已失效，请重新登录后再发带图评论",
                    }));
                }
                return ok(json!({ "success": false, "message": err }));
            }
        };
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "image".into(),
                json!({
                    "uri": uploaded.uri,
                    "width": uploaded.width,
                    "height": uploaded.height,
                    "format": uploaded.format,
                }),
            );
        }
    }
    page_action_response(via_page_ensure(&payload, "comment_publish").await)
}

/// 更新对话框的「立即重启」。
///
/// ★ 2026-12-13 巡检：这里原来只回一句 `success:true, "请手动重启程序使改动生效"`
/// 却什么也没做。前端 `Ru()` 的判定是 `if (e && e.success === !1) throw`，也就是
/// **只要不是明确的 false 就当成「已经重启」**，于是对话框写「已重启」、用户盯着
/// 一个其实还在跑旧代码的窗口。现在改成真的把重启请求投递进 tao 事件循环
/// （`shell::request_restart_soon`），并如实回报「受理 / 失败」。
///
/// 延迟 400ms 是留给这次 HTTP 响应先冲刷出去 —— 否则事件循环在响应写出前就把
/// 进程拆了，前端只会看到一个网络错误，而不是「重启中」。
async fn restart_app() -> Response {
    #[cfg(not(target_os = "android"))]
    match crate::shell::request_restart_soon(std::time::Duration::from_millis(400)) {
        Ok(()) => ok(json!({
            "success": true,
            "restarting": true,
            "message": "正在重启，窗口稍后重新出现",
            "version": APP_VERSION,
        })),
        // 无窗口的 `--headless` 模式、事件循环还没起来、或多窗口并发点击：
        // 都不能假装成功，前端要能把这个话说给用户听。
        Err(message) => fail(message),
    }

    // Android 没有能「重启自己」的窗口壳（Activity 由系统管），只能让用户手动
    // 关掉再打开。这里如实回报，前端会显示这条消息而不是「已重启」。
    #[cfg(target_os = "android")]
    ok(json!({
        "success": false,
        "restarting": false,
        "message": "Android 版暂不支持应用内重启，请手动关闭后重新打开",
        "version": APP_VERSION,
    }))
}

/// 供内部复用的详情拉取（与 api.rs 中的同名逻辑保持一致）。
#[allow(dead_code)]
async fn fetch_detail(client: &DouyinClient, aweme_id: &str) -> anyhow::Result<Value> {
    let resp = client
        .get("/aweme/v1/web/aweme/detail/", detail_params(aweme_id), &[], None, 1)
        .await?;
    if resp.needs_auth_action() {
        anyhow::bail!("Cookie 已失效或需要验证");
    }
    resp.body
        .get("aweme_detail")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("获取视频详情失败：{}", resp.message()))
}

#[cfg(test)]
mod mix_empty_tests {
    use super::*;
    use crate::http::ApiResponse;

    fn resp(status: u16, body: Value, blocked: bool) -> ApiResponse {
        ApiResponse {
            status,
            body,
            need_verify: false,
            need_login: false,
            blocked,
            verify_url: None,
        }
    }

    /// 实测样本：空合集 `7303058686602119219` 的 webSign 响应，逐字照抄。
    /// 没有 `cursor` 键 → 判为终态，不再花 40s 去试页面上下文。
    #[test]
    fn empty_mix_without_cursor_is_conclusive() {
        let body = json!({
            "aweme_list": [],
            "has_more": 0,
            "log_pb": {"impr_id": ""},
            "status_code": 0
        });
        assert!(mix_empty_is_conclusive(&resp(200, body, false)));
    }

    /// 正常合集样本（15 条）：带 `cursor` + `item_id_to_episode`，绝不能判成终态 ——
    /// 它根本不进这个分支（列表非空），但判据本身也必须说不。
    #[test]
    fn non_empty_mix_with_cursor_is_not_conclusive() {
        let body = json!({
            "aweme_list": [{"aweme_id": "1"}],
            "cursor": 15,
            "has_more": 1,
            "item_id_to_episode": {},
            "status_code": 0
        });
        assert!(!mix_empty_is_conclusive(&resp(200, body, false)));
    }

    /// 成功但空、却带 `cursor`：说明服务端「认这次请求」只是暂时没内容，
    /// 仍要给页面上下文一次机会（旧行为），不能提前判终态。
    #[test]
    fn empty_mix_with_cursor_is_not_conclusive() {
        let body = json!({"aweme_list": [], "cursor": 0, "has_more": 0, "status_code": 0});
        assert!(!mix_empty_is_conclusive(&resp(200, body, false)));
    }

    /// 被风控 / 非 200 / status_code != 0：必须继续走重试与回退，不能被当成「空合集」
    /// 静默回一个空列表给用户。
    #[test]
    fn auth_or_error_responses_are_never_conclusive() {
        let empty = json!({"aweme_list": [], "status_code": 0});
        assert!(!mix_empty_is_conclusive(&resp(200, empty.clone(), true)));
        assert!(!mix_empty_is_conclusive(&resp(403, empty.clone(), false)));
        let bad = json!({"aweme_list": [], "status_code": 8});
        assert!(!mix_empty_is_conclusive(&resp(200, bad, false)));
    }

    /// 回归锁（2026-12-13）：非法合集 id 必须在进入降级链之前被拦下。
    ///
    /// 实测 `mix_id:"0"` 白等 45.7s（webSign 失败 → 冷启代理窗 → 3 次页面重试 →
    /// sign_mode 3/1 各一轮，每层「成功但空」）。真实 id 是 19 位 snowflake。
    #[test]
    fn valid_mix_id_accepts_snowflake_and_rejects_junk() {
        assert!(valid_mix_id("7703852540084881462"), "19 位真实 id 必须放行");
        assert!(
            valid_mix_id("7303058686602119219"),
            "另一个真实合集 id 必须放行"
        );
        for bad in [
            "",
            "0",
            "abc",
            "12a4",
            " 7703852540084881462",
            "7703852540084881462\n",
            "1234567890123456789012345",
        ] {
            assert!(!valid_mix_id(bad), "非法 id 不该放行：{bad:?}");
        }
    }

    /// 回归锁（2026-12-13）：不存在的合法格式 mix_id 要立刻定案，不要再白等 45s。
    ///
    /// 实测（webSign 纯 HTTP，逐字）：`mix_id:"7199999999999999999"` /
    /// `"7000000000000000001"` / 真实 id 改末位 全部回
    /// `{"aweme_list":null,"log_pb":{…},"status_code":4}`，HTTP 200、0.16~0.23s；
    /// 旧实现把它当「成功但空」，走满降级链实测 41.35s / 44.86s。
    #[test]
    fn not_found_mix_is_conclusive() {
        // 逐字照抄的真实回包。
        let missing = json!({
            "aweme_list": null,
            "log_pb": {"impr_id": "20261213095243D918CF125FDFAB8BD225"},
            "status_code": 4
        });
        assert!(mix_not_found_is_conclusive(&resp(200, missing, false)));
    }

    /// 真实合集（status_code 0）、被风控（blocked）、空合集都不能被误判成「不存在」。
    #[test]
    fn other_mix_responses_are_not_not_found() {
        let real = json!({"aweme_list": [{"aweme_id": "1"}], "status_code": 0, "cursor": 15});
        assert!(!mix_not_found_is_conclusive(&resp(200, real, false)));
        let empty = json!({"aweme_list": null, "status_code": 0, "has_more": 0});
        assert!(!mix_not_found_is_conclusive(&resp(200, empty, false)));
        let sc4_blocked = json!({"status_code": 4});
        assert!(!mix_not_found_is_conclusive(&resp(
            200,
            sc4_blocked.clone(),
            true
        )));
        assert!(!mix_not_found_is_conclusive(&resp(403, sc4_blocked, false)));
    }

    /// 回归锁（2026-12-12）：发弹幕这条动作必须被白名单放行。
    ///
    /// 事故：前端「发送弹幕」实测回「动作代理不可用：登录窗未运行」并提示用户
    /// 「先在桌面窗口完成登录」——用户其实已经登录了。根因是 `/api/action_via_page`
    /// 直接调 `page_proxy::*`，代理窗被空闲回收后再没有冷启兜底。现在改用
    /// `via_page_ensure`，白名单必须覆盖所有真实动作，漏一个就等于该动作永远 400。
    #[test]
    fn danmaku_publish_is_a_known_page_action() {
        for action in [
            "digg",
            "collect",
            "dislike",
            "follow",
            "comment_digg",
            "comment_publish",
            "danmaku_publish",
        ] {
            assert!(is_known_page_action(action), "白名单漏了动作：{action}");
        }
        assert!(!is_known_page_action("danmaku_typo"));
        assert!(!is_known_page_action(""));
    }

    /// `comment/list/reply/` 现在恒回 HTTP 200 + 0 字节。`http::finish` 对它合成的
    /// 是 `{"status_code":200,"status_msg":"请求失败",...}`（逐字照抄该分支）。
    /// 旧代码把它渲染成 `{"success":true,"comments":[],"total":0}` —— 用户点
    /// 「展开 9 条回复」永远是空白，且没有任何错误提示。
    #[test]
    fn empty_body_reply_response_is_rejected() {
        let body = serde_json::json!({
            "status_code": 200,
            "status_msg": "请求失败",
            "message": "请求失败，请检查 Cookie 或稍后重试"
        });
        let err = parse_reply_comments(&body, "请求失败").unwrap_err().to_string();
        assert!(err.contains("获取回复失败"), "{err}");
        assert!(err.contains("空响应"), "要说明是空响应而不是让用户去查 Cookie：{err}");
    }

    /// 上游任何其它非零 `status_code` 同样必须报错，并带上原始状态码。
    #[test]
    fn non_zero_status_reply_body_is_rejected() {
        let body = serde_json::json!({"status_code": 5, "comments": null, "status_msg": "参数不合法"});
        let err = parse_reply_comments(&body, "参数不合法").unwrap_err().to_string();
        assert!(err.contains("status_code=5"), "{err}");
        assert!(err.contains("参数不合法"), "要把上游原话带给用户：{err}");
    }

    /// 真的拿到回复时必须照常放行（不误伤）。
    #[test]
    fn reply_body_with_comments_is_accepted() {
        let body = serde_json::json!({
            "status_code": 0,
            "comments": [{"cid": "r1", "text": "第一条回复", "user": {"nickname": "某人"}}],
            "total": 1,
            "has_more": 0
        });
        let list = parse_reply_comments(&body, "").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["text"], "第一条回复");
    }

    /// `status_code:0` 且没有 `comments`：正常的「这条评论确实没有回复」，
    /// 必须回空列表，不能报错。
    #[test]
    fn reply_body_without_comments_and_zero_status_is_empty() {
        let body = serde_json::json!({"status_code": 0, "total": 0, "has_more": 0});
        assert!(parse_reply_comments(&body, "").unwrap().is_empty());
    }

    /// 非零 status_code 但带可用数组：有数据就照常用（与 `parse_comments_body` 同口径）。
    #[test]
    fn reply_body_with_payload_under_non_zero_status_is_kept() {
        let body = serde_json::json!({
            "status_code": 2,
            "comments": [{"cid": "r1", "text": "照样能显示"}]
        });
        assert_eq!(parse_reply_comments(&body, "").unwrap().len(), 1);
    }

    /// 收藏合集：不传 `sec_user_id` 时上游回的就是这个 113 字节的「参数不合法」
    /// （2026-12-13 真机实测，逐字照抄）。旧代码 `.unwrap_or_default()` →
    /// `success:true, data:[]`，用户以为「我没有收藏任何合集」。
    #[test]
    fn collected_mixes_without_sec_user_id_is_rejected() {
        let body = serde_json::json!({
            "log_pb": {"impr_id": "202612131343155682166C847C7F01E04C"},
            "mix_infos": null,
            "status_code": 5,
            "status_msg": "参数不合法"
        });
        let err = crate::api::list_or_error(&body, "mix_infos", "收藏合集", "参数不合法")
            .unwrap_err()
            .to_string();
        assert!(err.contains("收藏合集"), "{err}");
        assert!(err.contains("status_code=5"), "{err}");
    }

    /// 收藏列表被设为私密：上游 `status_code:3002279` + 明确文案（实测逐字照抄）。
    /// 这条必须把平台原话带给用户，不能继续回空列表。
    #[test]
    fn collected_mixes_private_is_rejected_with_reason() {
        let body = serde_json::json!({
            "log_pb": {"impr_id": "202612131343161F105327383BE76CAB1A"},
            "mix_infos": null,
            "status_code": 3002279,
            "status_msg": "该用户已将收藏列表设为私密，收藏的内容不可见"
        });
        let err = crate::api::list_or_error(&body, "mix_infos", "收藏合集",
                                            "该用户已将收藏列表设为私密，收藏的内容不可见")
            .unwrap_err()
            .to_string();
        assert!(err.contains("3002279"), "{err}");
        assert!(err.contains("私密"), "要把上游原话带给用户：{err}");
    }

    /// 真的没有收藏合集：`status_code:0` + 空数组 = 正常空，不能报错。
    #[test]
    fn collected_mixes_empty_is_ok() {
        let body = serde_json::json!({"status_code": 0, "mix_infos": [], "has_more": 0});
        assert!(crate::api::list_or_error(&body, "mix_infos", "收藏合集", "")
            .unwrap()
            .is_empty());
    }

    /// 缺 sec_user_id **且**缺收藏页 Referer 时上游回的是
    /// `{"mix_infos":null,"status_code":0,"status_msg":"blocked"}`（115 B，实测逐字照抄）。
    /// 这是最坏的一种：`status_code:0` 让 `list_or_error` 判成「正常空列表」。
    #[test]
    fn collected_mixes_blocked_must_not_be_empty_success() {
        let body = serde_json::json!({
            "log_pb": {"impr_id": "202612131345397E817303C9E9AEEFD05F"},
            "mix_infos": null,
            "status_code": 0,
            "status_msg": "blocked"
        });
        // list_or_error 单看 body 会判成空列表，所以调用处必须先用 status_msg 挡掉。
        assert!(crate::api::list_or_error(&body, "mix_infos", "收藏合集", "blocked")
            .unwrap()
            .is_empty());
        let message = body
            .get("status_msg")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(message.eq_ignore_ascii_case("blocked"), "调用处据此提前报错");
    }

    /// `aweme/post` 在会话失效时回 200 + 0 字节，`http::finish` 把它合成这个形状。
    /// 旧代码在 `get_author_mixes` 里 `unwrap_or_default()`，于是「上游没给数据」
    /// 变成了 `success:true, data:[]`（= 这个作者没有合集）。
    #[test]
    fn author_mixes_empty_body_must_not_be_empty_success() {
        let body = serde_json::json!({
            "status_code": 200,
            "status_msg": "请求失败",
            "message": "请求失败，请检查 Cookie 或稍后重试"
        });
        // 旧路径（裸 and_then(as_array).unwrap_or_default()）会得到空列表：
        assert!(body.get("aweme_list").and_then(|v| v.as_array()).is_none());
        // 新路径必须报错，而不是回空列表：
        let err = crate::api::list_or_error(&body, "aweme_list", "作者作品", "请求失败")
            .expect_err("0-byte 响应不能当空列表");
        let text = err.to_string();
        assert!(text.contains("作者作品"), "unexpected: {text}");
        assert!(text.contains("200"), "unexpected: {text}");
    }
}

#[cfg(test)]
mod notices_list_tests {
    use super::*;

    /// 上游 `status_code != 0` 但 `status_msg` 是空串：旧实现 `fail(resp.message())`
    /// 回的是 `{"success": false, "message": ""}` —— 前端只能退化成「获取通知失败」，
    /// 连状态码都看不到。新文案必须永远非空且带状态码。
    #[test]
    fn non_zero_status_with_blank_message_is_not_blank_error() {
        let body = serde_json::json!({"status_code": 5, "status_msg": "", "notice_list_v2": null});
        let err = notices_list_from_body(&body, "").expect_err("非零状态码必须报错");
        assert!(!err.trim().is_empty(), "错误文案不能是空白");
        assert!(err.contains("获取通知失败"), "{err}");
        assert!(err.contains("status_code=5"), "状态码必须带给用户：{err}");
    }

    /// 连 `status_code` 都没有的短残包（别处实测就是 `{"aweme_list":null}` 这种
    /// 几十字节形状）：旧实现压成空数组 → `success:true, notices:[]`，前端
    /// `Ax()` 只在 success 时写未读徽章，「没取到」被画成「没有新通知」。
    /// 必须报错，且**不能**说成「登录态失效」—— 真未登录已经被调用方的
    /// `needs_auth_action()` 拦在前面，这么说会让用户白重扫码。
    #[test]
    fn missing_status_code_is_rejected_not_empty_success() {
        let body = serde_json::json!({"aweme_list": null});
        let err = notices_list_from_body(&body, "").expect_err("缺 status_code 不能当没有通知");
        assert!(err.contains("未返回通知列表"), "{err}");
        assert!(!err.contains("登录态"), "别把回包异常说成登录失效：{err}");
        assert!(!err.contains("重新登录"), "别把回包异常说成登录失效：{err}");
    }

    /// 上游**给了数组但为空** + 非零 `status_code`：故意仍按成功回空列表。
    ///
    /// 这是有意的非对称：键存在说明上游看懂了这次请求、只是没有通知可给；
    /// 若把它也判失败，一旦上游习惯性用非零状态码表示「没有新通知」，
    /// 通知页就会常驻一条红色报错、红点也永远清不掉。真正要杀的是
    /// 「键根本不存在的残包」那种伪成功。
    #[test]
    fn present_but_empty_list_is_still_genuinely_empty() {
        let body = serde_json::json!({"status_code": 5, "notice_list_v2": []});
        assert!(notices_list_from_body(&body, "").unwrap().is_empty());
    }

    /// `status_code:0` 且没有列表：这才是真的「没有通知」，必须回空列表而不是报错。
    #[test]
    fn zero_status_without_list_is_genuinely_empty() {
        let body = serde_json::json!({"status_code": 0, "has_more": 0});
        assert!(notices_list_from_body(&body, "").unwrap().is_empty());
    }

    /// 有列表就用（上游偶尔在非零状态下也带数据，不丢）。
    #[test]
    fn list_with_non_zero_status_is_kept() {
        let body = serde_json::json!({
            "status_code": 2,
            "notice_list_v2": [{"type": 1, "create_time": 1700000000}]
        });
        assert_eq!(notices_list_from_body(&body, "").unwrap().len(), 1);
    }

    /// 旧版字段名 `notice_list` 也要认，上游给的原话（status_msg）要透传。
    #[test]
    fn legacy_key_and_upstream_message_are_preserved() {
        let body = serde_json::json!({"status_code": 0, "notice_list": [{"type": 31}]});
        assert_eq!(notices_list_from_body(&body, "").unwrap().len(), 1);

        let body = serde_json::json!({"status_code": 3002279, "status_msg": "通知功能已关闭"});
        let err = notices_list_from_body(&body, "通知功能已关闭").unwrap_err();
        assert!(err.contains("3002279"), "{err}");
        assert!(err.contains("通知功能已关闭"), "上游原话要透传：{err}");
    }
}
