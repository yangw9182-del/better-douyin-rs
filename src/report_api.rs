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

use std::collections::HashMap;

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
}

/// `POST /api/history/write`
/// body: `{"aweme_id": "...", "author_id": "...", "pre_item_id": "...", "pre_item_seen": 0}`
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
        Ok(detail) => Json(json!({
            "success": true,
            "aweme_id": aweme_id,
            "detail": detail,
        }))
        .into_response(),
        Err(message) => Json(json!({ "success": false, "message": message })).into_response(),
    }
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
        Ok(parsed) => {
            // ★ `page_fetch_get` 回的是 `{http_status, body: "<原始 JSON 字符串>"}`（body 是
            // 字符串不是对象），直接 `parsed.get("aweme_list")` 永远是 None —— 必须再解析
            // 一层 body，否则读接口恒回 count:0，会让人误判「上报没生效」。
            let inner: Value = parsed
                .get("body")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let ids: Vec<String> = inner
                .get("aweme_list")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.get("aweme_id")
                                .and_then(|x| x.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default();
            Json(json!({ "success": true, "count": ids.len(), "ids": ids })).into_response()
        }
        Err(message) => Json(json!({ "success": false, "message": message })).into_response(),
    }
}
