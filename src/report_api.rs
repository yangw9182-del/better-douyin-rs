//! 抖音官方「播放历史」上报（`/aweme/v1/web/history/write/`）。
//!
//! ## 为什么要这个模块（2026-11-29 实测定论）
//! 桌面版视频播放只写本机 `bd_local_watch_v1.json`，官方网页/APP 的「观看历史」
//! 永远看不到 —— 用户反馈「播放的视频不知道为什么抖音官方的历史里看不到」。
//!
//! ## 接口语义（页面上下文实测）
//! - 端点必须是 **`https://www-hj.douyin.com`** 这个辅助写域。用 `www.douyin.com`
//!   同路径恒回 `status_code:5 参数不合法`（带 X-Bogus 也一样）或 `8 用户未登录`。
//! - 参数全在 **body**（`application/x-www-form-urlencoded`）：
//!   `author_id` / `aweme_id` / `pre_item_id`（上一条）/ `pre_item_seen`。
//! - **URL query 全部可省**：二分实测「零参数 query」也是 `status_code:0`；逐个删
//!   `a_bogus`/`msToken`/`webid`/`uifid`/`verifyFp`/`fp` 无一影响。所以这里只需要
//!   域名 + body + 页面上下文的 `credentials:'include'`，不必复刻 34 个指纹参数，
//!   也就不需要 a_bogus 签名（页面里也没有暴露可调的 a_bogus 函数）。
//! - 写入后读 `https://www.douyin.com/aweme/v1/web/history/read/` 能立刻看到该
//!   aweme_id 排在第一 —— 这是「真的进了官方历史」的验收口径。
//!
//! ## 走页面上下文而不是纯 HTTP
//! 与 `page_proxy` 其余写接口同理：纯 HTTP 会被 Argus 判「非真实页面上下文」。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::extract::Query;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::page_proxy;

/// 官方历史写接口（辅助写域，注意是 `www-hj`）。
const HISTORY_WRITE: &str = "https://www-hj.douyin.com/aweme/v1/web/history/write/";
/// 官方历史读接口（自查用，主域）。
const HISTORY_READ: &str = "https://www.douyin.com/aweme/v1/web/history/read/\
                            ?device_platform=webapp&aid=6383&channel=channel_pc_web&count=20&cursor=0";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/history/write", post(write_handler))
        .route("/api/history/read", get(read_handler))
        .route("/api/history/pending", get(pending_handler))
}

/// `GET /api/history/pending` —— 补报队列自查（排了几条、代理窗在不在）。
async fn pending_handler() -> Response {
    let items: Vec<String> = {
        let q = pending().lock().unwrap_or_else(|e| e.into_inner());
        q.iter().cloned().collect()
    };
    Json(json!({
        "success": true,
        "count": items.len(),
        "proxy_running": page_proxy::page_target_ws_blocking().is_some(),
        "items": items,
    }))
    .into_response()
}

/// 待补报的官方历史（代理窗没跑时先攒着）。
///
/// ★ 2026-12-12：用户反馈「播放历史为什么仅本机显示，应该同步抖音官方的」。
/// 上报链路本来就是通的（页面上下文 POST `www-hj` 恒 `status_code:0`），但为了
/// 遵守「代理窗按需起、用完即关」，上报在代理窗没跑时会直接跳过 —— 而播放恰好
/// 大多数时候发生在「代理窗没跑」的时段，于是官方历史基本只有手动点赞那几条。
/// 修法不是为上报冷启（那会让「用完即关」失效），而是**攒起来补报**：跳过时入队，
/// 等代理窗因为别的原因（写操作/合集读取）热起来时，后台线程一次性补发。
/// 队列只在内存里（最多 [`PENDING_MAX`] 条），进程重启丢一次增量 —— 代价可接受，
/// 因为播放历史本来就是「印象级」数据，不值得为它落盘加一套持久化。
const PENDING_MAX: usize = 200;

fn pending() -> &'static Mutex<VecDeque<String>> {
    static Q: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// 入队（aweme_id + author_id + 前一条，按 write 的 body 顺序拼好）。
fn enqueue(body: String) {
    let mut q = pending().lock().unwrap_or_else(|e| e.into_inner());
    // 同一条重复排队没意义，靠 body 前缀里的 aweme_id 去重。
    let aweme = body
        .split("&aweme_id=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .unwrap_or("")
        .to_string();
    if !aweme.is_empty() && q.iter().any(|b| b.contains(&format!("aweme_id={aweme}&"))) {
        return;
    }
    if q.len() >= PENDING_MAX {
        q.pop_front();
    }
    q.push_back(body);
}

/// 后台补报线程（幂等；`main::serve` 调一次）。
///
/// 只在代理窗**已经在跑**的时候发：`page_target_ws_blocking()` 探一下，没有就
/// 睡到下一次 tick。补报本身不触发冷启，所以不会与「用完即关」打架。
pub fn start_pending_flush(handle: tokio::runtime::Handle) {
    std::thread::Builder::new()
        .name("history-pending".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(20));
            let has_work = pending()
                .lock()
                .map(|q| !q.is_empty())
                .unwrap_or(false);
            if !has_work {
                continue;
            }
            if crate::page_proxy::page_target_ws_blocking().is_none() {
                continue;
            }
            // 一次最多补 20 条，避免刚热起来的窗被补报独占；失败的（窗口中途被回收）
            // 重新入队，下一轮继续。
            let batch: Vec<String> = {
                let mut q = pending().lock().unwrap_or_else(|e| e.into_inner());
                let take = q.len().min(20);
                q.drain(..take).collect()
            };
            for (bi, body) in batch.iter().enumerate() {
                let result =
                    handle.block_on(crate::page_proxy::history_write(HISTORY_WRITE, body));
                match result {
                    Ok(_) => {}
                    Err(msg) => {
                        eprintln!("[history] 补报失败：{msg}");
                        // 失败的 + 这批还没发的一起塞回队列（顺序不变），
                        // 不能在会话/窗口抖动时把用户播过的条目吃掉。
                        for rest in batch.iter().skip(bi) {
                            enqueue(rest.clone());
                        }
                        if msg.contains("status_code=8") || msg.contains("未登录") {
                            // 会话失效：长退避 5 分钟。用户重新扫码后会话自愈，届时
                            // 这批发出去；在那之前每 20s 重试只是白烧请求、加速风控。
                            std::thread::sleep(Duration::from_secs(300));
                        }
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(1200));
            }
        })
        .ok();
}

/// `POST /api/history/write`
/// body: `{"aweme_id": "...", "author_id": "...", "pre_item_id": "...", "pre_item_seen": 0}`
/// 可选的 `media_type`/`aweme_type` 只用于随后的播放计数（图文 68）。
async fn write_handler(Json(payload): Json<Value>) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if aweme_id.is_empty() {
        return Json(json!({ "success": false, "message": "缺少 aweme_id" })).into_response();
    }
    let author_id = payload
        .get("author_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let pre_item_id = payload
        .get("pre_item_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let pre_item_seen = payload
        .get("pre_item_seen")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    // 播放计数要用到的 `aweme_type`（视频 0 / 图文 68）。老调用方不发就按 `media_type`
    // 推：前端播放器手里的条目带 `media_type: "image"|"video"`，图文是 68。
    let aweme_type = aweme_type_of(&payload);

    let body = format!(
        "author_id={}&aweme_id={}&pre_item_id={}&pre_item_seen={}",
        urlencoding::encode(&author_id),
        urlencoding::encode(&aweme_id),
        urlencoding::encode(&pre_item_id),
        pre_item_seen
    );

    // ★ 2026-12-09：不再为历史上报主动冷启代理窗。上报是周期性的，为它冷启会让
    // 「用完即关」失效（每次播放都吃一次 20s 冷启）。代理窗在跑就复用，没跑就跳过。
    match page_proxy::history_write(HISTORY_WRITE, &body).await {
        Ok(detail) => {
            // 参考实现 `Watched` 的第二步：官方页面播放时同时给
            // `/aweme/v2/web/aweme/stats/` 记一次播放（`play_delta=1`）。
            // 顺序也一致 —— 先历史、后计数，且后一步是 best-effort：
            // 抖音对多数视频什么都不回（参考注释：4 条里 3 条空），所以结果
            // 只带出去看，不影响 `success`。
            let play = match page_proxy::play_stats(&aweme_id, aweme_type).await {
                Ok(detail) => json!({ "ok": true, "detail": detail }),
                Err(message) => json!({ "ok": false, "message": message }),
            };
            Json(json!({
                "success": true,
                "aweme_id": aweme_id,
                "detail": detail,
                "play_delta": play,
            }))
            .into_response()
        }
        Err(message) => {
            // ★ 2026-12-12：代理窗没跑时不再「静默丢弃」，而是攒进补报队列。
            // 这样用户播过的每一条最终都会进官方历史，同时不违反「窗口按需起」。
            //
            // ★ 2026-12-13 巡检：`page_proxy` 现在把「HTTP 200 + 空 body」判成失败
            // （见 §3.102）。这类失败是**瞬时**的（冷启首帧、中间层吞内容），
            // 代理窗明明在跑也值得再发一次 —— 否则那条播放记录就此丢掉，
            // 而用户以为「已经同步到官方历史了」。所以空体失败也入队。
            let transient = message.contains("响应体为空");
            let already_running = page_proxy::page_target_ws_blocking().is_some();
            let queued = !already_running || transient;
            if queued {
                enqueue(body);
            }
            Json(json!({
                "success": false,
                "queued": queued,
                "message": message,
            }))
            .into_response()
        }
    }
}

/// 从上报 body 里取 `aweme_type`（参考实现 `Video.AwemeType`：视频 0、图文 68）。
///
/// 优先级：显式 `aweme_type`/`awemeType` → `media_type == "image"` 时 68 → 0。
/// 老调用方（只发 aweme_id/author_id/…）走的正是最后那档，行为与接入计数前一致。
fn aweme_type_of(payload: &Value) -> i64 {
    payload
        .get("aweme_type")
        .or_else(|| payload.get("awemeType"))
        .and_then(|v| v.as_i64())
        .or_else(|| {
            payload
                .get("media_type")
                .and_then(|v| v.as_str())
                .map(|t| if t == "image" { 68 } else { 0 })
        })
        .unwrap_or(0)
}

/// `GET /api/history/read?limit=` —— 读官方历史前几条，用于自查上报是否生效。
async fn read_handler(Query(query): Query<HashMap<String, String>>) -> Response {
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let url = format!(
        "https://www.douyin.com/aweme/v1/web/history/read/?device_platform=webapp&aid=6383\
         &channel=channel_pc_web&count={limit}&cursor=0"
    );
    let _ = HISTORY_READ;
    // ★ 2026-12-09：自查读接口**不冷启**代理窗（用户要求「有需求才起」：这条路径
    // 是排查用的，不该为它吃一次 20s 冷启）。
    //
    // ★★ 实测纠偏：原来的注释这么写，但代码走的是 `page_fetch_get` → `ws_or_spawn`
    // → `ensure_action_proxy`，**照样会冷启**。实测（9233 空闲时 GET）：
    // 第一次回 `{"count":0,"success":true}`（冷启中页面还没就绪，空列表），
    // 紧接着 9233 就 LISTENING 了。两个问题：①说好的不冷启没做到；
    // ②冷启期失败被上报成 success:true count:0，会让人误判「上报没生效」。
    // 现在先显式检查代理窗，没跑就明确回「跳过」，不再拉窗。
    if page_proxy::page_target_ws_blocking().is_none() {
        return Json(json!({
            "success": false,
            "skipped": true,
            "message": "代理窗未运行（自查读接口跳过，避免为它冷启）",
        }))
        .into_response();
    }
    match page_proxy::page_fetch_get(&url).await {
        Ok(parsed) => match history_read_ids(&parsed) {
            Ok(ids) => {
                Json(json!({ "success": true, "count": ids.len(), "ids": ids })).into_response()
            }
            Err(message) => {
                let mut payload = json!({ "success": false, "message": message });
                if history_read_mentions_login(&message) {
                    payload["need_login"] = json!(true);
                }
                Json(payload).into_response()
            }
        },
        Err(message) => Json(json!({ "success": false, "message": message })).into_response(),
    }
}

/// 从 `page_fetch_get` 的 `{http_status, body}` 里取出官方历史的 aweme_id 列表。
///
/// ★ 2026-12-14 巡检：原来这里是三层 `unwrap_or`：
///
/// ```text
/// parsed.get("body")…from_str(..).ok().unwrap_or(Value::Null)   // 解析失败 → Null
/// inner.get("aweme_list")…unwrap_or_default()                   // 缺列表 → 空
/// ```
///
/// 于是**每一种失败都收敛成 `{"success": true, "count": 0, "ids": []}`** ——
/// 文件顶上那段注释记的正是这个坑（「冷启期失败被上报成 success:true count:0，
/// 会让人误判「上报没生效」」），但只修了「代理窗没跑」那一层，回包这一层没动。
/// 现在按状态码/回包形态分开判，失败一律 `Err`（调用方回 `success:false`）。
///
/// 判据（与 `api::list_or_error`、`action_api::notices_list_from_body` 同口径）：
///
/// | 回包 | 判定 |
/// | --- | --- |
/// | `http_status` 缺失或非 200 | `Err`（页面上下文没拿到响应） |
/// | `body` 缺失 / 空白 | `Err`（代理页可能尚未就绪） |
/// | `body` 不是 JSON | `Err`（带字节数，便于看出是残包还是 HTML） |
/// | 有 `aweme_list` 数组 | `Ok`（哪怕 `status_code` 非零也照收，别丢数据） |
/// | 无列表 + `status_code == 0` | `Ok([])` —— 真的没有历史记录 |
/// | 无列表 + `status_code != 0` | `Err`，文案带上游 `status_msg` / `message` |
/// | 无列表 + 无 `status_code` | `Err`（几十字节残包的典型形态） |
fn history_read_ids(parsed: &Value) -> Result<Vec<String>, String> {
    let http_status = parsed
        .get("http_status")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if http_status != 200 {
        return Err(format!(
            "读官方历史失败：页面上下文 HTTP {http_status}（未拿到响应体）"
        ));
    }
    let Some(body) = parsed.get("body").and_then(|v| v.as_str()) else {
        return Err("读官方历史失败：页面上下文没有返回响应体".to_string());
    };
    if body.trim().is_empty() {
        return Err(
            "读官方历史失败：上游响应体为空（代理页可能尚未就绪，请稍后重试）".to_string(),
        );
    }
    let Ok(inner) = serde_json::from_str::<Value>(body) else {
        return Err(format!(
            "读官方历史失败：上游回包不是 JSON（{} 字节）",
            body.len()
        ));
    };
    let status_code = inner.get("status_code").and_then(|v| v.as_i64());
    if let Some(arr) = inner.get("aweme_list").and_then(|v| v.as_array()) {
        return Ok(arr
            .iter()
            .filter_map(|item| {
                item.get("aweme_id")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
            })
            .collect());
    }
    match status_code {
        Some(0) => Ok(Vec::new()),
        Some(code) => Err(format!(
            "读官方历史失败（status_code={code}）：{}",
            history_read_upstream_message(&inner)
        )),
        None => Err(
            "读官方历史失败：上游未返回历史列表（响应缺少 status_code，可能是接口临时异常，请稍后重试）"
                .to_string(),
        ),
    }
}

fn history_read_upstream_message(inner: &Value) -> &str {
    inner
        .get("status_msg")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            inner
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("上游未给出原因")
}

/// 这条读接口只喂「官方已看」徽章（前端 `.catch(()=>{})`，不看 `success`），
/// 所以 `need_login` 只是把实情带出去，不会打断用户。文案本身**不写**「请重新登录」，
/// 免得不该重登的时候把人送去重扫码 —— 由这个判据决定要不要标记登录态。
fn history_read_mentions_login(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "未登录",
        "请先登录",
        "登录态",
        "登录已失效",
        "status_code=8",
        "not logged in",
        "session expired",
    ]
    .iter()
    .any(|needle| lower.contains(&needle.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(http_status: u64, body: &str) -> Value {
        json!({ "http_status": http_status, "body": body })
    }

    #[test]
    fn aweme_type_derives_from_media_type() {
        // 显式优先
        assert_eq!(aweme_type_of(&json!({ "aweme_type": 68 })), 68);
        assert_eq!(aweme_type_of(&json!({ "awemeType": 0 })), 0);
        // 前端播放器只发 media_type
        assert_eq!(aweme_type_of(&json!({ "media_type": "image" })), 68);
        assert_eq!(aweme_type_of(&json!({ "media_type": "video" })), 0);
        // 老调用方什么都不发 → 视频口径，与接入计数前一致
        assert_eq!(aweme_type_of(&json!({ "aweme_id": "1" })), 0);
        assert_eq!(aweme_type_of(&json!({ "media_type": null })), 0);
    }

    #[test]
    fn real_list_is_returned_unchanged() {
        let body = r#"{"status_code":0,"aweme_list":[{"aweme_id":"111"},{"aweme_id":"222"}]}"#;
        let ids = history_read_ids(&envelope(200, body)).expect("正常回包必须成功");
        assert_eq!(ids, vec!["111".to_string(), "222".to_string()]);
    }

    #[test]
    fn non_zero_status_with_list_still_keeps_data() {
        // 上游偶尔用非零码带数据回来，别因为「要求纯」把真数据丢掉。
        let body = r#"{"status_code":5,"status_msg":"partial","aweme_list":[{"aweme_id":"9"}]}"#;
        let ids = history_read_ids(&envelope(200, body)).unwrap();
        assert_eq!(ids, vec!["9".to_string()]);
    }

    #[test]
    fn zero_status_without_list_is_genuinely_empty() {
        let ids = history_read_ids(&envelope(200, r#"{"status_code":0}"#)).unwrap();
        assert!(ids.is_empty());
    }

    #[test]
    fn unparseable_body_is_an_error_not_empty_success() {
        // HTML 错误页 / 被截断的 JSON 都算残包。
        let err = history_read_ids(&envelope(200, "<html>502 Bad Gateway</html>")).unwrap_err();
        assert!(err.contains("不是 JSON"), "实际文案: {err}");
        assert!(err.contains("读官方历史失败"));
    }

    #[test]
    fn residual_packet_without_status_code_is_an_error() {
        // 实测其它只读接口在请求形态不对时回的就是这种几十字节残包。
        let err = history_read_ids(&envelope(200, r#"{"aweme_list":null}"#)).unwrap_err();
        assert!(err.contains("缺少 status_code"), "实际文案: {err}");
        assert!(!err.contains("重新登录"), "残包不该把人送去重扫码: {err}");
        assert!(!history_read_mentions_login(&err));
    }

    #[test]
    fn non_zero_status_message_is_carried_out() {
        let body = r#"{"status_code":8,"status_msg":"用户未登录"}"#;
        let err = history_read_ids(&envelope(200, body)).unwrap_err();
        assert!(err.contains("status_code=8"), "实际文案: {err}");
        assert!(err.contains("用户未登录"));
        assert!(history_read_mentions_login(&err));
        let blank = history_read_ids(&envelope(200, r#"{"status_code":7}"#)).unwrap_err();
        assert!(blank.contains("上游未给出原因"), "实际文案: {blank}");
    }

    #[test]
    fn transport_failures_are_errors() {
        for env in [
            json!({ "http_status": 403, "body": "{}" }),
            json!({ "http_status": 0, "body": "" }),
            json!({ "body": "{}" }),
            envelope(200, "   "),
            json!({ "http_status": 200 }),
        ] {
            let err = history_read_ids(&env).unwrap_err();
            assert!(err.starts_with("读官方历史失败"), "{env} → {err}");
        }
    }

    #[test]
    fn login_needle_matching_is_narrow() {
        assert!(history_read_mentions_login("用户未登录"));
        assert!(history_read_mentions_login("status_code=8"));
        assert!(history_read_mentions_login("Session Expired"));
        assert!(!history_read_mentions_login("网络超时"));
        assert!(!history_read_mentions_login("读官方历史失败：上游响应体为空"));
        assert!(!history_read_mentions_login(""));
    }
}
