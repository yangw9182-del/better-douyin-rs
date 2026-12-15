//! 九个「纯 HTTP 读接口」：热搜、联想、表情、相关推荐、关注、粉丝、综合搜索、
//! 直播搜索、精选。
//!
//! 端口来源是参考项目 `internal/dy/client.go` 里对应的函数（`HotSearch` /
//! `Suggest` / `EmojiList` / `Related` / `Following` / `Followers` /
//! `SearchGeneral` / `SearchLive` / `Picks`，另加 `searchPager` / `searchVideos` /
//! `profile.user()`）。
//!
//! 分层与 `live.rs` 一致：**解析全是纯函数**（带单测，测试向量照抄参考项目的
//! 字段形状），异步部分只负责拼 query、签名、发请求、判断认证类错误。
//!
//! ★ 三处刻意与参考项目对齐、但容易被写错的语义：
//!
//! 1. `Related` 会把**已返回过的 aweme_id** 拼进下一轮的 `filterGids`（逗号分隔），
//!    用 `refresh_index` 递增；游标本身是客户端状态，所以这里把它作为入参/出参
//!    交给调用方，服务端不藏状态。
//! 2. `Followers` 的翻页**不是 offset**：下一页从上一次响应里的 `min_time` 开始，
//!    且第一次从 `source_type=2` 发、之后固定 `1`。`offset` 恒为 0。
//! 3. `SearchGeneral` / `SearchLive` 的第二页起要带上第一页 `extra.logid` 当作
//!    `search_id`；`search_nil_info` 里出现 `verify_check` 是「要滑块」而不是
//!    「没搜到」，绝不能压成空列表。

use std::collections::{BTreeMap, HashSet};

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::format;
use crate::http::DouyinClient;
use crate::live;

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

fn str_of(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn int_of(payload: &Value, key: &str, default: i64) -> i64 {
    match payload.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// 认证类错误（未登录 / 要验证 / 被风控拦）的统一响应。
///
/// 与 `api::auth_error` 同义，但那个是模块私有的；`blocked` 必须优先，
/// 否则用户会被拉去一个根本没有滑块的验证窗口。
fn auth_fail(resp: &crate::http::ApiResponse) -> Response {
    if resp.blocked {
        return ok(json!({ "success": false, "blocked": true, "message": resp.message() }));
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

/// 上游回包「可用」的判据。
///
/// ★ 没给 `status_code` 不当错误：参考项目 `decodeReply` 就是把缺失的 code 当 0
/// （emoji 接口实测就没有）。但 `finish()` 把非 JSON 响应包成了 `{"raw": ...}`，
/// 那是真失败，必须显式报出来，不能当成空列表。
fn ensure_ok(body: &Value) -> Result<(), String> {
    if let Some(raw) = body.get("raw").and_then(|v| v.as_str()) {
        return Err(format!(
            "上游返回了非 JSON 响应：{}",
            raw.chars().take(120).collect::<String>()
        ));
    }
    if let Some(code) = body.get("status_code").and_then(|v| v.as_i64()) {
        if code != 0 {
            let msg = body
                .get("status_msg")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // `status_code` 落在 HTTP 码区间（= 上游回了个 200 + 0 字节，`http::finish`
            // 把状态码塞进这个字段）时，参考项目的说法是「empty reply (signature or
            // login refused)」—— 空回包几乎总是签名/登录被判，不是接口真的挂了。
            if (200..600).contains(&code) {
                return Err(format!(
                    "上游回空包（HTTP {code}，签名或登录可能被拒，可先试 /api/verify_cookie）"
                ));
            }
            return Err(format!("上游返回 status_code={code} {msg}").trim().to_string());
        }
    }
    Ok(())
}

/// 依次取第一个非空字符串字段（接口入参的大小写两套写法都要认）。
fn str_any(payload: &Value, keys: &[&str]) -> String {
    for key in keys {
        let value = str_of(payload, key);
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

/// 一次读请求：签名 + 统一错误分类。`Err(Response)` 直接可以 `return`。
async fn get_json(
    client: &DouyinClient,
    method: reqwest::Method,
    uri: &str,
    params: BTreeMap<String, String>,
    referer: &str,
) -> Result<Value, Response> {
    let headers = [("Referer", referer)];
    let resp = match client
        .request(method, uri, None, params, &headers, 1)
        .await
    {
        Ok(r) => r,
        Err(err) => return Err(fail(format!("请求失败: {err}"))),
    };
    if resp.needs_auth_action() {
        return Err(auth_fail(&resp));
    }
    Ok(resp.body)
}

// ────────────────────────────── 纯解析 ──────────────────────────────

/// `HotSearch`：`data.word_list[].{word, hot_value}`。`hot_value` 是浮点。
pub fn hot_search_words(body: &Value) -> Vec<Value> {
    let Some(list) = body
        .get("data")
        .and_then(|d| d.get("word_list"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            let word = item.get("word").and_then(|v| v.as_str()).unwrap_or("").trim();
            if word.is_empty() {
                return None;
            }
            // 参考项目 `int(w.Value)`：浮点截断，字符串数字也要能认。
            let hot = match item.get("hot_value") {
                Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) as i64,
                Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0) as i64,
                _ => 0,
            };
            Some(json!({ "word": word, "hot_value": hot }))
        })
        .collect()
}

/// `Suggest`：`sug_list[].content`，空串丢掉（参考项目就这么筛）。
pub fn suggest_words(body: &Value) -> Vec<String> {
    body.get("sug_list")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    if content.is_empty() {
                        None
                    } else {
                        Some(content.to_string())
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `EmojiList`：`emoji_list[].{display_name, emoji_url}`。
///
/// 要求名字与地址都非空，按名字去重（保留首次出现的顺序 = 官方顺序）。
pub fn emoji_list(body: &Value) -> Vec<Value> {
    let Some(list) = body.get("emoji_list").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in list {
        let name = item
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let url = format::first_url(item.get("emoji_url").unwrap_or(&Value::Null));
        if name.is_empty() || url.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        out.push(json!({ "name": name, "url": url }));
    }
    out
}

/// 把一批 aweme 对象转成前端契约形状，按 `aweme_id` 去重。
fn videos_of(items: impl Iterator<Item = Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let id = item
            .get("aweme_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !id.is_empty() && !seen.insert(id) {
            continue;
        }
        if let Some(video) = format::recommended_video(&item) {
            out.push(video);
        }
    }
    out
}

/// `Related` 的这一步：`aweme_list` → 视频列表（保持上游顺序）。
pub fn related_videos(body: &Value) -> Vec<Value> {
    let items = body
        .get("aweme_list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    videos_of(items.into_iter())
}

/// 搜索页一条 `data[]` 里可能承载视频的四个位置（参考 `searchEntry`）。
///
/// 顺序照抄：`aweme_info` → `aweme_list` → `aweme_mix_info.mix_items` →
/// `sub_card_list[].card_info.aweme_info`。合集卡片里的集数正是靠第三项进来的。
fn search_entry_videos(body: &Value) -> Vec<Value> {
    let Some(entries) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries {
        if let Some(aweme) = entry.get("aweme_info") {
            items.push(aweme.clone());
        }
        if let Some(list) = entry.get("aweme_list").and_then(|v| v.as_array()) {
            items.extend(list.iter().cloned());
        }
        if let Some(list) = entry
            .get("aweme_mix_info")
            .and_then(|v| v.get("mix_items"))
            .and_then(|v| v.as_array())
        {
            items.extend(list.iter().cloned());
        }
        if let Some(cards) = entry.get("sub_card_list").and_then(|v| v.as_array()) {
            for card in cards {
                if let Some(aweme) = card.get("card_info").and_then(|c| c.get("aweme_info")) {
                    items.push(aweme.clone());
                }
            }
        }
    }
    videos_of(items.into_iter())
}

/// `SearchGeneral` 的一页。
pub fn general_search_videos(body: &Value) -> Vec<Value> {
    search_entry_videos(body)
}

/// `SearchLive` 的一页：只认 `type == 1` 的条目，且要求解出来的房间有 HLS。
pub fn live_search_rooms(body: &Value) -> Vec<Value> {
    let Some(entries) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        if entry.get("type").and_then(|v| v.as_i64()).unwrap_or(0) != 1 {
            continue;
        }
        let Some(raw) = entry
            .get("lives")
            .and_then(|v| v.get("rawdata"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        // 参考项目 `room(raw, false)`：必须是在播（status 2）且有 HLS。
        if let Some(info) = live::decode_room(&parsed, false) {
            if !info.hls.is_empty() {
                out.push(info.to_json());
            }
        }
    }
    out
}

/// `Picks` 的一页：`aweme_list`。
pub fn picks_videos(body: &Value) -> Vec<Value> {
    let items = body
        .get("aweme_list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    videos_of(items.into_iter())
}

/// 社交流（关注 / 朋友）的一页：`data[].aweme` 与 `data[].cell_room.rawdata`。
///
/// ★ 两种条目都可能是**直播间卡片**：`cell_room.rawdata` 是房间 JSON 的字符串，
/// 参考项目 `socialFeed` 把它当 `aweme{Room: ...}` 塞进列表。这里同样解成
/// `LiveRoomInfo`（`on_air`），解不出来就跳过 —— 不能因为一张卡片坏了整页都空。
pub fn social_feed_videos(body: &Value) -> Vec<Value> {
    let Some(entries) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut rooms = Vec::new();
    for entry in entries {
        if let Some(aweme) = entry.get("aweme") {
            items.push(aweme.clone());
            continue;
        }
        let Some(raw) = entry
            .get("cell_room")
            .and_then(|v| v.get("rawdata"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if let Some(info) = live::decode_room(&parsed, true) {
            rooms.push(info.to_json());
        }
    }
    let mut out = videos_of(items.into_iter());
    out.extend(rooms);
    out
}

/// 「稍后再看」的一页：顶层 `items[]`（注意与 `aweme_list` 不同名）。
pub fn watch_later_videos(body: &Value) -> Vec<Value> {
    let items = body
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    videos_of(items.into_iter())
}

/// 官方「观看历史」的一页（`/aweme/v1/web/history/read/`，参考 `History`）。
pub fn history_videos(body: &Value) -> Vec<Value> {
    let items = body
        .get("aweme_list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    videos_of(items.into_iter())
}

/// 评论框的「大家都在搜」：`data[].words[].word` 里第一个非空词。
pub fn comment_search_prompt(body: &Value) -> Option<String> {
    let entries = body.get("data").and_then(|v| v.as_array())?;
    for entry in entries {
        let Some(words) = entry.get("words").and_then(|v| v.as_array()) else {
            continue;
        };
        for word in words {
            let text = word.get("word").and_then(|v| v.as_str()).unwrap_or("").trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

/// 未读消息数：`notice_count[].count` 求和。
pub fn unread_count(body: &Value) -> i64 {
    body.get("notice_count")
        .and_then(|v| v.as_array())
        .map(|groups| {
            groups
                .iter()
                .map(|g| g.get("count").and_then(|v| v.as_i64()).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0)
}

/// 「关注的主播」：`data[].{web_rid, data}`，`data` 是房间 JSON（可能被再转义一次）。
pub fn follow_live_rooms(body: &Value) -> Vec<Value> {
    let Some(entries) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        let raw = match entry.get("data") {
            Some(Value::String(s)) if !s.is_empty() => {
                serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
            }
            Some(v @ Value::Object(_)) => v.clone(),
            _ => continue,
        };
        // 参考项目这里用 `decodeRoom(raw, true)`（列表里的房间 status 是 0）。
        let Some(info) = live::decode_room(&raw, true) else {
            continue;
        };
        // `entry.web_rid` 优先（房间里那份可能为空）。
        let web_rid = entry
            .get("web_rid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| info.web_rid.clone());
        // 参考项目：没有 web_rid、没有主播名、或已见过的都跳过。
        if web_rid.is_empty() || info.author.is_empty() || !seen.insert(web_rid.clone()) {
            continue;
        }
        let mut card = info.to_json();
        if let Some(obj) = card.as_object_mut() {
            obj.insert("web_rid".into(), json!(web_rid));
            // `AuthorFollow = max(AuthorFollow, 1)`：这份列表里的人必然是关注了的。
            obj.insert("author_follow".into(), json!(1));
        }
        out.push(card);
    }
    out
}

/// 列表接口里的一个账号（`profile.user()` 的等价物）。
pub fn user_json(profile: &Value) -> Value {
    // 基础字段直接复用 `/api/search_user` 的契约（它已经兼容 statistics / 顶层计数
    // 两种形态），这里只补列表特有的两个字段和「正在直播」卡片。
    let mut out = format::search_user_payload(profile, None);
    let place = profile
        .get("ip_location")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let place = place.strip_prefix("IP属地：").unwrap_or(place).to_string();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("ip_location".into(), json!(place));
        obj.insert(
            "follow_status".into(),
            json!(profile.get("follow_status").and_then(|v| v.as_i64()).unwrap_or(0)),
        );
        let card = live_card(profile);
        if !card.is_null() {
            obj.insert("live".into(), card);
        }
    }
    out
}

/// 账号列表里的「正在直播」卡片：`live_status == 1` 且 `room_data` 能解出 web_rid。
fn live_card(profile: &Value) -> Value {
    if profile.get("live_status").and_then(|v| v.as_i64()).unwrap_or(0) != 1 {
        return Value::Null;
    }
    let raw = match profile.get("room_data") {
        // 实测 `room_data` 有两种形态：JSON 对象，或**被再转义一次的字符串**。
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => return Value::Null,
    };
    let Some(info) = live::decode_room(&raw, false) else {
        return Value::Null;
    };
    if info.web_rid.is_empty() {
        return Value::Null;
    }
    let mut card = info.to_json();
    if let Some(obj) = card.as_object_mut() {
        // 上游 `room_data` 里可能不带主播资料，用列表里的作者信息覆盖（参考项目同样
        // 用列表里的 nickname/sec_uid/avatar 盖掉）。
        obj.insert(
            "author".into(),
            json!(profile.get("nickname").and_then(|v| v.as_str()).unwrap_or("")),
        );
        obj.insert(
            "author_id".into(),
            json!(profile.get("sec_uid").and_then(|v| v.as_str()).unwrap_or("")),
        );
        obj.insert(
            "avatar".into(),
            json!(format::first_url(profile.get("avatar_thumb").unwrap_or(&Value::Null))),
        );
        obj.insert(
            "author_follow".into(),
            json!(profile.get("follow_status").and_then(|v| v.as_i64()).unwrap_or(0)),
        );
    }
    card
}

/// 关注/粉丝列表的一页：键名 `followings` / `followers`。
pub fn list_users(body: &Value, key: &str) -> Vec<Value> {
    body.get(key)
        .and_then(|v| v.as_array())
        .map(|list| list.iter().map(user_json).collect())
        .unwrap_or_default()
}

/// 账号搜索回包里的「账号列表 + 这次是不是全部」。
///
/// 参考项目 `searchUsers`：只有 `has_more` 明确是 0/false 才算**搜完了**；
/// 缺字段 = 「不知道还有没有下一页」，不能当成搜完 —— 见
/// `mention_test.go` 的 `unknown completeness` 用例，它期望的就是不解析。
///
/// 两种回包形状都认：参考项目读到的是顶层 `user_list[].user_info`，
/// 本项目 `api.rs` 在实抓里读到的是 `data[].data[]` 里的卡片。宁可多认一种形状，
/// 也不要因为上游换了包装就静默变成「没搜到人」。
pub fn search_accounts(body: &Value) -> (Vec<Value>, bool) {
    let mut out: Vec<Value> = Vec::new();
    if let Some(list) = body.get("user_list").and_then(|v| v.as_array()) {
        for item in list {
            let user = item.get("user_info").unwrap_or(item);
            if user.is_object() {
                out.push(user.clone());
            }
        }
    }
    if out.is_empty() {
        if let Some(data) = body.get("data").and_then(|v| v.as_array()) {
            for entry in data {
                let Some(list) = entry.get("data").and_then(|v| v.as_array()) else {
                    continue;
                };
                for item in list {
                    if item.get("user_info").is_none() && item.get("type").is_none() {
                        continue;
                    }
                    out.push(item.get("user_info").unwrap_or(item).clone());
                }
            }
        }
    }
    let complete = match body.get("has_more") {
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        Some(Value::String(s)) => {
            let s = s.trim();
            s == "0" || s.eq_ignore_ascii_case("false")
        }
        _ => false,
    };
    (out, complete)
}

/// 把「纯文本昵称」解析成一个确定的 sec_uid。
///
/// 参考项目 `SearchMention` 的三条规矩，一条都不能省：
///
/// 1. 必须**搜完了**（`complete`），否则同名的另一个账号可能在后一页；
/// 2. 昵称大小写不敏感地全等（`@甲` 不会命中「甲甲」或「小甲」）；
/// 3. **恰好一个**不同的 sec_uid —— 两个账号同名就放弃，宁可不给链接，
///    也不把用户点进另一个人的主页。
///
/// 返回 `None` 就是「解析不了」，调用方保持纯文本，别猜。
pub fn resolve_mention(accounts: &[Value], name: &str) -> Option<Value> {
    let want = name.trim();
    if want.is_empty() {
        return None;
    }
    let want = want.to_lowercase();
    let mut matched: Option<Value> = None;
    for account in accounts {
        let user = account.get("user_info").unwrap_or(account);
        let nick = user
            .get("nickname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if nick.to_lowercase() != want {
            continue;
        }
        let sec_uid = user
            .get("sec_uid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        // 没有 sec_uid 的卡片链不过去；参考项目同样直接放弃整次解析。
        if sec_uid.is_empty() {
            return None;
        }
        if let Some(prev) = &matched {
            let prev_uid = prev.get("sec_uid").and_then(|v| v.as_str()).unwrap_or("");
            if prev_uid != sec_uid {
                return None;
            }
        }
        matched = Some(user.clone());
    }
    matched
}

/// 精选的分类（页内常量，没有接口可问）。
///
/// shortcut：2026-11-15 抄自 `www.douyin.com/jingxuan`；标签页变化不频繁。
pub fn picks_tabs() -> Vec<Value> {
    const TABS: [(i64, &str); 17] = [
        (0, "全部"),
        (100000, "公开课"),
        (300205, "游戏"),
        (300206, "二次元"),
        (300209, "音乐"),
        (300215, "影视"),
        (300204, "美食"),
        (300213, "知识"),
        (300214, "小剧场"),
        (300216, "生活vlog"),
        (300207, "体育"),
        (300221, "旅行"),
        (300217, "亲子"),
        (300220, "动物"),
        (300219, "三农"),
        (300218, "汽车"),
        (300222, "美妆穿搭"),
    ];
    TABS.iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect()
}

// ────────────────────────────── 接口 ──────────────────────────────

const WEB_REFERER: &str = "https://www.douyin.com/";

/// 热搜榜。
async fn hot_search(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("detail_list".into(), "1".into());
    params.insert("source".into(), "6".into());
    params.insert("main_billboard_count".into(), "5".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/hot/search/list/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let list = hot_search_words(&body);
    ok(json!({ "success": true, "data": list, "count": list.len() }))
}

/// 搜索联想词。GET 与 POST 都收：输入框是 GET，旧前端习惯 POST。
async fn suggest_get(
    State(state): State<SharedState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    do_suggest(state, query.get("keyword").cloned().unwrap_or_default()).await
}

async fn suggest_post(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    do_suggest(state, str_any(&payload, &["keyword", "Keyword"])).await
}

async fn do_suggest(state: SharedState, keyword: String) -> Response {
    let keyword = keyword.trim().to_string();
    if keyword.is_empty() {
        return fail("请输入搜索关键词");
    }
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("source".into(), "aweme_video_web".into());
    params.insert("history_list".into(), String::new());
    params.insert("keyword".into(), keyword);
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/search/sug/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let words = suggest_words(&body);
    ok(json!({ "success": true, "data": words, "count": words.len() }))
}

/// 表情目录（名字 → 图片），评论/弹幕渲染 `[微笑]` 要用。
///
/// 处理函数叫 `emoji_catalog`，因为纯解析函数已经叫 `emoji_list`（同名的两个
/// 模块级 item 在 Rust 里是重复定义）。
async fn emoji_catalog(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/emoji/list",
        BTreeMap::new(),
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let list = emoji_list(&body);
    ok(json!({ "success": true, "data": list, "count": list.len() }))
}

/// 相关推荐。`filter_gids` 传上一轮返回的那些 id，`refresh_index` 从 1 起递增。
async fn related(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = str_any(&payload, &["aweme_id", "awemeId"]);
    if aweme_id.is_empty() {
        return fail("缺少 aweme_id");
    }
    let refresh_index = int_of(&payload, "refresh_index", 1).clamp(1, 10);
    let filter_gids = str_any(&payload, &["filter_gids", "filterGids"]);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("aweme_id".into(), aweme_id);
    params.insert("count".into(), "20".into());
    params.insert("filterGids".into(), filter_gids.clone());
    // 参考项目写死 `%7B%7D`（即 `{}`）：交给 build_query 编码，含义一致。
    params.insert("awemePcRecRawData".into(), "{}".into());
    params.insert("sub_channel_id".into(), "0".into());
    params.insert("refresh_index".into(), refresh_index.to_string());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/aweme/related/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let videos = related_videos(&body);
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    // 参考项目：`has_more != 0 && len(list) > 0 && n < 10`。空列表绝不能再声称「还有」。
    let has_more = has_more_upstream && !videos.is_empty() && refresh_index < 10;
    // 下一轮要过滤掉的 id：本轮的 + 调用方带进来的，去重后逗号拼接。
    let mut seen: Vec<String> = filter_gids
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut dedupe = HashSet::new();
    seen.retain(|id| dedupe.insert(id.clone()));
    for video in &videos {
        if let Some(id) = video.get("aweme_id").and_then(|v| v.as_str()) {
            if dedupe.insert(id.to_string()) {
                seen.push(id.to_string());
            }
        }
    }
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more,
        "refresh_index": refresh_index + 1,
        "filter_gids": seen.join(","),
    }))
}

async fn users_page(
    state: SharedState,
    payload: &Value,
    list_key: &str,
    uri: &str,
) -> Response {
    let mut sec_uid = str_any(payload, &["sec_uid", "secUid"]);
    if sec_uid.is_empty() {
        // 不传就是「我自己」：列表接口要 sec_user_id，从当前登录账号配置取。
        sec_uid = state.config.read().await.current_sec_uid.clone();
    }
    if sec_uid.is_empty() {
        return fail("缺少 sec_uid");
    }
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let followers = list_key == "followers";
    let offset = int_of(payload, "offset", 0).max(0);
    let max_time = int_of(payload, "max_time", 0).max(0);
    let source_type = int_of(payload, "source_type", if followers { 2 } else { 4 });

    let mut params = BTreeMap::new();
    params.insert("user_id".into(), String::new());
    params.insert("sec_user_id".into(), sec_uid);
    params.insert("min_time".into(), "0".into());
    // ★ 两个列表的翻页维度不同，写在同一张表里容易串味，所以先算好再用：
    //   · 关注：`offset` 递增，`max_time` 恒 0；
    //   · 粉丝：`offset` 恒 0，`max_time` 用上一轮的 `min_time`。
    let (offset_param, max_time_param) = if followers {
        ("0".to_string(), max_time.to_string())
    } else {
        (offset.to_string(), "0".to_string())
    };
    params.insert("max_time".into(), max_time_param);
    params.insert("offset".into(), offset_param);
    params.insert("count".into(), "20".into());
    params.insert("source_type".into(), source_type.to_string());
    params.insert("gps_access".into(), "0".into());
    params.insert("address_book_access".into(), "0".into());

    let body = match get_json(&client, reqwest::Method::GET, uri, params, WEB_REFERER).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let users = list_users(&body, list_key);
    let has_more_upstream = match body.get("has_more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s != "0" && !s.eq_ignore_ascii_case("false"),
        _ => false,
    };

    if followers {
        // ★ 粉丝列表的翻页靠 `min_time`：上游给 0 或与当前值相同就是到头了。
        let min_time = body.get("min_time").and_then(|v| v.as_i64()).unwrap_or(0);
        let has_more = has_more_upstream && min_time != 0 && min_time != max_time && !users.is_empty();
        return ok(json!({
            "success": true,
            "users": users,
            "count": users.len(),
            "has_more": has_more,
            "min_time": min_time,
            "max_time": if has_more { min_time.max(0) } else { max_time },
            // 第一页之后固定 1（参考项目 `sourceType = r.MinTime, 1`）。
            "source_type": if has_more { 1 } else { source_type },
        }));
    }

    let next_offset = offset + users.len() as i64;
    ok(json!({
        "success": true,
        "users": users,
        "count": users.len(),
        "has_more": has_more_upstream && !users.is_empty(),
        "offset": next_offset,
    }))
}

async fn following(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    users_page(state, &payload, "followings", "/aweme/v1/web/user/following/list/").await
}

async fn followers(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    users_page(state, &payload, "followers", "/aweme/v1/web/user/follower/list/").await
}

/// 综合搜索（搜索页默认 tab）。`offset` 递增，第二页起带 `search_id`。
async fn search_general(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let keyword = str_any(&payload, &["keyword", "Keyword"]);
    if keyword.is_empty() {
        return fail("请输入搜索关键词");
    }
    let offset = int_of(&payload, "offset", 0).max(0);
    let first = if offset == 0 { 1 } else { 0 };
    let search_id = str_any(&payload, &["search_id", "searchId"]);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };

    // 参考 `generalSearchQuery`：顺序与取值都照抄，`enable_history` /
    // `need_filter_settings` 在第一页是 1、之后是 0。
    let mut params = BTreeMap::new();
    params.insert("search_channel".into(), "aweme_general".into());
    params.insert("enable_history".into(), first.to_string());
    params.insert("keyword".into(), keyword);
    params.insert("search_source".into(), "normal_search".into());
    params.insert("query_correct_type".into(), "1".into());
    params.insert("is_filter_search".into(), "0".into());
    params.insert("from_group_id".into(), String::new());
    params.insert("offset".into(), offset.to_string());
    params.insert("count".into(), "10".into());
    params.insert("need_filter_settings".into(), first.to_string());
    params.insert("list_type".into(), "single".into());
    if !search_id.is_empty() {
        params.insert("search_id".into(), search_id.clone());
    }

    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/general/search/single/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    // ★ `search_nil_info.verify_check` = 要滑块。`finish()` 一般已经判成 need_verify，
    // 但这里再兜一层：否则会被当成「没搜到」。
    if search_needs_verify(&body) {
        return ok(json!({
            "success": false,
            "need_verify": true,
            "message": "需要完成滑块验证后重试",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    let videos = general_search_videos(&body);
    let cursor = body.get("cursor").and_then(|v| v.as_i64()).unwrap_or(offset);
    let logid = body
        .get("extra")
        .and_then(|v| v.get("logid"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    // 参考 `searchPager`：游标必须前进，且连续空页最多 2 次。
    let has_more = has_more_upstream && cursor > offset && !videos.is_empty();
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more,
        "offset": cursor,
        "search_id": if search_id.is_empty() { logid } else { search_id.as_str() },
    }))
}

/// 直播搜索（搜索页「直播」tab）。
async fn search_live(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let keyword = str_any(&payload, &["keyword", "Keyword"]);
    if keyword.is_empty() {
        return fail("请输入搜索关键词");
    }
    let offset = int_of(&payload, "offset", 0).max(0);
    let search_id = str_any(&payload, &["search_id", "searchId"]);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };

    let mut params = BTreeMap::new();
    params.insert("search_channel".into(), "aweme_live".into());
    params.insert("keyword".into(), keyword);
    params.insert("search_source".into(), "normal_search".into());
    params.insert("query_correct_type".into(), "1".into());
    params.insert("is_filter_search".into(), "0".into());
    params.insert("from_group_id".into(), String::new());
    params.insert("offset".into(), offset.to_string());
    params.insert("count".into(), "15".into());
    params.insert("list_type".into(), "single".into());
    if !search_id.is_empty() {
        params.insert("search_id".into(), search_id.clone());
    }

    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/live/search/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    if search_needs_verify(&body) {
        return ok(json!({
            "success": false,
            "need_verify": true,
            "message": "需要完成滑块验证后重试",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    let rooms = live_search_rooms(&body);
    let cursor = body.get("cursor").and_then(|v| v.as_i64()).unwrap_or(offset);
    let logid = body
        .get("extra")
        .and_then(|v| v.get("logid"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    let has_more = has_more_upstream && cursor > offset && !rooms.is_empty();
    ok(json!({
        "success": true,
        "rooms": rooms,
        "count": rooms.len(),
        "has_more": has_more,
        "offset": cursor,
        "search_id": if search_id.is_empty() { logid } else { search_id.as_str() },
    }))
}

/// 视频搜索（搜索页「视频」tab，`/aweme/v1/web/search/item/`）。
///
/// 参考实现 `Search`（`client.go:1639`）：`search_channel=aweme_video_web`。
/// 与「综合」是同族的两条路 —— 综合先被要求验证时（`search_nil_info.verify_check`）
/// 视频这条通常还能用，所以两条都要有，前端才能自动降级。
///
/// ★ 未登录时这条接口回 `status_code:2483`（参考实现
/// `statusSearchNeedsLogin`，2026-11-30 实测）。2483 不是「搜不到」，
/// 按 `ensure_ok` 的通用报错会变成一句看不懂的「上游返回 status_code=2483」，
/// 所以这里单独译成 need_login。
async fn search_video(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let keyword = str_any(&payload, &["keyword", "Keyword"]);
    if keyword.is_empty() {
        return fail("请输入搜索关键词");
    }
    let offset = int_of(&payload, "offset", 0).max(0);
    let search_id = str_any(&payload, &["search_id", "searchId"]);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };

    // 参考 `searchQuery`：参数与顺序照抄。
    let mut params = BTreeMap::new();
    params.insert("search_channel".into(), "aweme_video_web".into());
    params.insert("keyword".into(), keyword);
    params.insert("search_source".into(), "normal_search".into());
    params.insert("query_correct_type".into(), "1".into());
    params.insert("is_filter_search".into(), "0".into());
    params.insert("offset".into(), offset.to_string());
    params.insert("count".into(), "10".into());
    if !search_id.is_empty() {
        params.insert("search_id".into(), search_id.clone());
    }

    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/search/item/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if body.get("status_code").and_then(|v| v.as_i64()) == Some(SEARCH_NEEDS_LOGIN) {
        return ok(json!({
            "success": false,
            "need_login": true,
            "message": "视频搜索需要登录后使用",
        }));
    }
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    if search_needs_verify(&body) {
        return ok(json!({
            "success": false,
            "need_verify": true,
            "message": "需要完成滑块验证后重试",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    let videos = general_search_videos(&body);
    let cursor = body.get("cursor").and_then(|v| v.as_i64()).unwrap_or(offset);
    let logid = body
        .get("extra")
        .and_then(|v| v.get("logid"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    let has_more = has_more_upstream && cursor > offset && !videos.is_empty();
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more,
        "offset": cursor,
        "search_id": if search_id.is_empty() { logid } else { search_id.as_str() },
    }))
}

/// 搜索类接口回「要登录」的 `status_code`（参考 `statusSearchNeedsLogin`）。
const SEARCH_NEEDS_LOGIN: i64 = 2483;

/// 搜索回包是否在要求过滑块。
///
/// `search_nil_info.verify_check` 是抖音拒绝搜结果的常规形态；`finish()` 一般
/// 已经把它判成 need_verify，但两条搜索路由都再兜一层，免得被当成「没搜到」。
fn search_needs_verify(body: &Value) -> bool {
    body.get("search_nil_info")
        .map(|nil| {
            let t = nil
                .get("search_nil_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let i = nil
                .get("search_nil_item")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            t == "verify_check" || i == "verify_check"
        })
        .unwrap_or(false)
}

/// 精选（`/aweme/v2/web/module/feed/`，POST，参数在 query）。
async fn picks(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let tab = int_of(&payload, "tab", 0);
    let refresh_index = int_of(&payload, "refresh_index", 1).clamp(1, 1000);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("module_id".into(), "3003101".into());
    params.insert("count".into(), "20".into());
    params.insert("refresh_index".into(), refresh_index.to_string());
    params.insert("refer_type".into(), "10".into());
    // 参考项目 `min(n-1, 1) * 2`：第一页 0，之后 2。
    params.insert("pull_type".into(), ((refresh_index - 1).min(1) * 2).to_string());
    params.insert("awemePcRecRawData".into(), "{\"is_client\":false}".into());
    if tab != 0 {
        params.insert("tag_id".into(), tab.to_string());
    }
    let body = match get_json(
        &client,
        reqwest::Method::POST,
        "/aweme/v2/web/module/feed/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let videos = picks_videos(&body);
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more_upstream && !videos.is_empty(),
        "refresh_index": refresh_index + 1,
        "tab": tab,
    }))
}

/// 精选分类（页内常量，无接口）。
async fn picks_tabs_route() -> Response {
    ok(json!({ "success": true, "data": picks_tabs() }))
}

/// 关注流 / 朋友流共用的翻页逻辑。
///
/// 参考 `socialFeed`：游标由上游给，**连续空页最多容忍 3 次** —— 关注流会间歇性
/// 回一页空包却仍然 `has_more: 1`，翻一次就停会让「关注」看着像刷完了。
async fn social_feed(
    state: SharedState,
    payload: &Value,
    method: reqwest::Method,
    uri: &str,
    extra: &str,
) -> Response {
    let cursor = int_of(payload, "cursor", 0).max(0);
    let empty_pages = int_of(payload, "empty_pages", 0).max(0);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("cursor".into(), cursor.to_string());
    // `extra` 是参考项目里逐字写死的 query 片段，逐项拆成表项（值编码由
    // `sign::build_query` 统一处理，空值也要保留 —— 上游按参数存在与否分派）。
    for pair in extra.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(key.to_string(), value.to_string());
    }
    let body = match get_json(&client, method, uri, params, WEB_REFERER).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let videos = social_feed_videos(&body);
    let next_cursor = body.get("cursor").and_then(|v| v.as_i64()).unwrap_or(cursor);
    let empty_pages = if videos.is_empty() { empty_pages + 1 } else { 0 };
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    let has_more = has_more_upstream && next_cursor != cursor && empty_pages < 3;
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more,
        "cursor": next_cursor,
        "empty_pages": empty_pages,
    }))
}

/// 关注流。
async fn follow_feed(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    social_feed(
        state,
        &payload,
        reqwest::Method::GET,
        "/aweme/v1/web/follow/feed/",
        "level=1&count=20&pull_type=0&aweme_ids=&room_ids=&webcast_sdk_version=170400&webcast_version_code=170400",
    )
    .await
}

/// 朋友流（`熟悉的人`：互关/通讯录）。
async fn friend_feed(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    social_feed(
        state,
        &payload,
        reqwest::Method::POST,
        "/aweme/v1/web/familiar/feed/",
        "level=1&pull_type=0&address_book_access=2&gps_access=2",
    )
    .await
}

/// 稍后再看（`offset` 由条目数累加，不是上游游标）。
async fn watch_later(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let offset = int_of(&payload, "offset", 0).max(0);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("offset".into(), offset.to_string());
    params.insert("list_type".into(), "0".into());
    params.insert("operate_type".into(), "0".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/watchlater/list/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let videos = watch_later_videos(&body);
    let has_more_upstream = match body.get("has_more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s != "0" && !s.eq_ignore_ascii_case("false"),
        _ => false,
    };
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "has_more": has_more_upstream && !videos.is_empty(),
        "offset": offset + videos.len() as i64,
    }))
}

/// 官方「观看历史」（搜索页/我的页的「观看历史」）。
///
/// 参考 `History`：`max_cursor` 从 0 起，`count=20`；`has_more` 要**上游说还有
/// **且**游标真的动了**才算 —— 末页之后上游偶发回 `has_more:1` 加不动的游标，
/// 只看 has_more 会让前端无限翻。
///
/// 与 `/api/history/read` 的区别：那条是「上报自查」（走代理页、只回 id、不冷启），
/// 这条是给人看的列表（走纯 HTTP + 签名，带完整视频信息）。
async fn history(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let cursor = int_of(&payload, "max_cursor", int_of(&payload, "cursor", 0)).max(0);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("max_cursor".into(), cursor.to_string());
    params.insert("count".into(), "20".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/history/read/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let videos = history_videos(&body);
    let next = body.get("max_cursor").and_then(|v| v.as_i64()).unwrap_or(0);
    let has_more_upstream = body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        // 游标必须前进，且这一页不是空的 —— 两个条件缺一个都会变成死循环翻页。
        "has_more": has_more_upstream && next != cursor && !videos.is_empty(),
        "max_cursor": next,
    }))
}

/// 登录态判定：只看「有结论」的三种情形，其余一律 `inconclusive`。
///
/// 参考项目 `CheckLogin` 的判据（`client.go:1032`）：
///
/// | 回包 | 结论 |
/// | --- | --- |
/// | `status_code == 0` 且 `user.sec_uid` 非空 | 已登录 |
/// | `status_code == 8` | 未登录 |
/// | `status_code == 0` 但没有 `user` / `sec_uid` | 未登录 |
/// | 没有 `status_code`、非 JSON、其它状态码 | **没有结论**（不是「未登录」） |
///
/// 最后一行是重点：把网络抖动、残包、5xx 说成「未登录」，会把一个还活着的会话
/// 直接踢去扫码。参考项目的注释也是这么写的（"A non-nil error means the check
/// was inconclusive"）。
pub fn check_login_state(body: &Value) -> Result<bool, String> {
    if body.get("raw").is_some() {
        return Err("上游回包不是 JSON".into());
    }
    let Some(code) = body.get("status_code").and_then(|v| v.as_i64()) else {
        return Err("上游未返回 status_code".into());
    };
    let sec_uid = body
        .get("user")
        .and_then(|u| u.get("sec_uid"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    match (code, sec_uid.is_empty()) {
        (0, false) => Ok(true),
        (0, true) => Ok(false),
        (8, _) => Ok(false),
        _ => Err(format!("登录态检查没有结论（status_code={code}）")),
    }
}

/// `POST /api/login/check` —— 只回答「活着 / 没登录 / 说不准」。
///
/// 与 `/api/verify_cookie` 的区别：那个会把 user 资料写回 config、修 signer 的 uid，
/// 还会返回完整资料；这个刻意什么都不改，只用来在启动阶段决定「要不要打扰用户」。
async fn login_check(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        // 连 Cookie 都没有：这是确定的「未登录」，不是「说不准」。
        return ok(json!({ "success": true, "signed_in": false, "inconclusive": false }));
    };
    let mut params = BTreeMap::new();
    params.insert("publish_video_strategy_type".into(), "2".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/user/profile/self/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match check_login_state(&body) {
        Ok(signed_in) => ok(json!({
            "success": true,
            "signed_in": signed_in,
            "inconclusive": false,
            "sec_uid": body
                .get("user")
                .and_then(|u| u.get("sec_uid"))
                .cloned()
                .unwrap_or(Value::Null),
        })),
        Err(message) => ok(json!({
            "success": false,
            "inconclusive": true,
            "message": message,
        })),
    }
}

/// 评论框的「大家都在搜」提示词（`business_id=30068` 是评论区的业务号）。
async fn comment_prompt(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = str_any(&payload, &["aweme_id", "awemeId"]);
    if aweme_id.is_empty() {
        return fail("缺少 aweme_id");
    }
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("business_id".into(), "30068".into());
    params.insert("from_group_id".into(), aweme_id);
    params.insert("count".into(), "5".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/api/suggest_words/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    // 没有词不是错误：评论区本来就可能没有这个提示（参考项目回零值）。
    match comment_search_prompt(&body) {
        Some(word) => ok(json!({ "success": true, "hint": "大家都在搜", "word": word })),
        None => ok(json!({ "success": true, "hint": "", "word": "" })),
    }
}

/// 未读消息总数（顶部红点）。
async fn unread(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("is_new_notice".into(), "1".into());
    params.insert("need_social_count".into(), "1".into());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/notice/count/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    // ★ 本地水位：`/notice/count/` 会把「从没被拉过的分组」也算进来，也不吃已读回执，
    // 所以直接回它会让红点在用户看完通知之后又亮起来。折算成「基线之后新增的量」
    // （`notice_seen::apply`，逻辑照抄参考项目 `applyLoadedUnread`）。
    let raw = unread_count(&body);
    let account = state.config.read().await.current_sec_uid.clone();
    let count = if account.trim().is_empty() {
        raw
    } else {
        crate::notice_seen::apply(&account, raw, &[])
    };
    ok(json!({ "success": true, "count": count, "raw_count": raw }))
}

/// 用户真看过通知面板了（`/api/notices/seen`）。
///
/// 只是抬本地水位，**不**去上游传 `is_mark_read=1`：那个参数在列表接口上会
/// 让服务端就地标记整组已读，而 `notice/count/` 又不认回执，结果一边清不干净、
/// 一边把没看的内容标成已读。本地水位两个问题都绕开了。
async fn notices_seen(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let account = state.config.read().await.current_sec_uid.clone();
    if account.trim().is_empty() {
        return fail("请先登录");
    }
    let raw = int_of(&payload, "raw_unread", -1);
    // 前端把自己手上最新的几条通知带上（新的在前），用于「同基线内又来了新的」判断。
    let notices = payload
        .get("notices")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    crate::notice_seen::mark_seen(&account, raw, &notices);
    ok(json!({
        "success": true,
        "seen": crate::notice_seen::entry(&account),
    }))
}

/// 关注的主播（正在直播）。
///
/// 刻意**不取 body**：这个接口没有任何入参，用 `Json<Value>` 提取器的话，
/// 前端不带 `content-type: application/json` 的空 POST 会被 axum 直接拒成 415，
/// 而我们只需要忽略 body。
async fn follow_live(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    // 参考项目：query 是 webcast_sdk 版本，动作参数在 form body —— 但 `request` 的
    // 签名模式会把参数全并进 query，所以这里合成一张表。
    let mut params = BTreeMap::new();
    params.insert("webcast_sdk_version".into(), "170400".into());
    params.insert("webcast_version_code".into(), "170400".into());
    params.insert("follow_session_id".into(), "0".into());
    params.insert("need_pinned_info".into(), "0".into());
    params.insert("enter_source".into(), "homepage_pc_followtop".into());
    params.insert("source_key".into(), "web_homepage_follow_top".into());
    params.insert("need_map".into(), "1".into());
    let body = match get_json(
        &client,
        reqwest::Method::POST,
        "/webcast/feed/follow_top/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    let rooms = follow_live_rooms(&body);
    ok(json!({ "success": true, "data": rooms, "count": rooms.len() }))
}

/// 把 `@昵称` 解析成确定的人（`SearchMention`）。
///
/// 只做「唯一同名」这一种解析：同名多个、没搜完、被风控，全部回 `resolved: false`，
/// 前端保持纯文本。**不要**退化成「取第一个搜索结果」—— 那是最典型的点错人。
async fn search_mention(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let name = str_any(&payload, &["name", "nickname", "keyword"]);
    if name.is_empty() {
        return fail("请提供要解析的昵称");
    }
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let mut params = BTreeMap::new();
    params.insert("search_channel".into(), "aweme_user_web".into());
    params.insert("search_source".into(), "normal_search".into());
    params.insert("query_correct_type".into(), "1".into());
    params.insert("is_filter_search".into(), "0".into());
    params.insert("from_group_id".into(), String::new());
    params.insert("offset".into(), "0".into());
    params.insert("count".into(), "10".into());
    params.insert("keyword".into(), name.clone());
    let body = match get_json(
        &client,
        reqwest::Method::GET,
        "/aweme/v1/web/discover/search/",
        params,
        WEB_REFERER,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(err) = ensure_ok(&body) {
        return fail(err);
    }
    if let Some(nil) = body.get("search_nil_info") {
        let t = nil.get("search_nil_type").and_then(|v| v.as_str()).unwrap_or("");
        let i = nil.get("search_nil_item").and_then(|v| v.as_str()).unwrap_or("");
        if t == "verify_check" || i == "verify_check" {
            return ok(json!({
                "success": false,
                "need_verify": true,
                "message": "需要完成滑块验证后重试",
                "verify_url": "https://www.douyin.com/",
            }));
        }
        if t == "need_login" {
            return ok(json!({
                "success": false,
                "need_login": true,
                "message": "请先登录，再继续操作",
                "verify_url": "https://www.douyin.com/",
            }));
        }
    }
    let (accounts, complete) = search_accounts(&body);
    let hit = resolve_mention(&accounts, &name);
    ok(json!({
        "success": true,
        "resolved": hit.is_some(),
        "complete": complete,
        "account": hit.as_ref().map(user_json).unwrap_or(Value::Null),
        "candidates": accounts.len(),
    }))
}

/// 往上补齐作品（`/api/posts_newer`）。
///
/// 普通分页只能一页 18 条地往下走：用户从「我上次看到这条」往上补到最新，遇到
/// 密集发布要翻几十页，遇到几个月空窗又白打几十次。这里换成参考项目
/// `client.go::postsNewer` 的时间窗二分（见 `crate::posts_newer` 的模块注释）：
/// 两个游标夹一个窗口，一页装得下就说明这段没空洞，装不下就收窄上界。
///
/// 入参：
/// - `sec_uid`（必需）
/// - `after_ms` / `after_cursor`：锚点作品的发布时间（毫秒），**不含**它本身
/// - `ceil_ms`：补到哪一秒，0 或不给 = 补到最新（会额外拉第一页取置顶）
/// - `hint_span_ms`：一页大约覆盖多久，0 = 默认两周
///
/// 出参：`videos`（新的在前，整形同 `/api/user_videos`）、`more`（上游可能还有
/// 更新的）、`probes`（实际打了几个请求，方便前端/日志判断成本）。
async fn posts_newer_handler(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let sec_uid = str_any(&payload, &["sec_uid", "secUid"]);
    if sec_uid.is_empty() {
        return fail("缺少 sec_uid");
    }
    let after_ms = int_of(&payload, "after_ms", 0).max(int_of(&payload, "after_cursor", 0));
    if after_ms <= 0 {
        return fail("缺少 after_ms（锚点作品的发布时间，毫秒）");
    }
    let ceil_ms = int_of(&payload, "ceil_ms", 0).max(0);
    let hint_span_ms = int_of(&payload, "hint_span_ms", 0).max(0);
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };

    // 看自己的作品不能带 publish_video_strategy_type（带了上游回 status_code=8）。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let strategy = crate::api::publish_strategy_for(&sec_uid, &current_sec_uid);
    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let spec = crate::posts_newer::UpwardSpec {
        after_ms,
        ceil_ms,
        hint_span_ms,
        now_sec,
    };
    let mut fetcher = crate::posts_newer::UserPostsFetcher {
        client: &client,
        sec_uid: sec_uid.clone(),
        strategy,
        calls: 0,
        raw: std::collections::HashMap::new(),
    };
    let (items, more) = match crate::posts_newer::page_upwards(spec, &mut fetcher).await {
        Ok(v) => v,
        Err(err) => return fail(err),
    };
    let probes = fetcher.calls;
    // 算法只给 id / 时间；整形回前端要原始 aweme（封面、播放地址、作者……）。
    let videos: Vec<Value> = items
        .iter()
        .filter_map(|item| fetcher.raw.get(&item.id))
        .filter_map(|aweme| format::recommended_video(aweme))
        .collect();
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "more": more,
        "probes": probes,
    }))
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/hot_search", get(hot_search))
        .route("/api/posts_newer", post(posts_newer_handler))
        .route("/api/suggest", get(suggest_get).post(suggest_post))
        .route("/api/emoji_list", get(emoji_catalog))
        .route("/api/related", post(related))
        .route("/api/following", post(following))
        .route("/api/followers", post(followers))
        .route("/api/search_general", post(search_general))
        .route("/api/search_video", post(search_video))
        .route("/api/search_mention", post(search_mention))
        .route("/api/search_live", post(search_live))
        .route("/api/picks", post(picks))
        .route("/api/picks_tabs", get(picks_tabs_route))
        .route("/api/follow_feed", post(follow_feed))
        .route("/api/friend_feed", post(friend_feed))
        .route("/api/watch_later", post(watch_later))
        .route("/api/history", post(history))
        .route("/api/comment_prompt", post(comment_prompt))
        .route("/api/unread", get(unread))
        .route("/api/notices/seen", post(notices_seen))
        .route("/api/login/check", post(login_check))
        .route("/api/follow_live", post(follow_live))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_search_keeps_order_and_truncates_float() {
        let body = json!({
            "status_code": 0,
            "data": {
                "word_list": [
                    { "word": "第一个", "hot_value": 12345678.9 },
                    { "word": "", "hot_value": 5 },
                    { "word": "第二个", "hot_value": "88" },
                    { "hot_value": 1 }
                ]
            }
        });
        let list = hot_search_words(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["word"], "第一个");
        assert_eq!(list[0]["hot_value"], 12345678);
        assert_eq!(list[1]["word"], "第二个");
        assert_eq!(list[1]["hot_value"], 88);
        // 没有 word_list（status_code 0 的合法空回包）不能炸。
        assert!(hot_search_words(&json!({ "status_code": 0 })).is_empty());
    }

    #[test]
    fn suggest_drops_empty_content() {
        let body = json!({ "sug_list": [{ "content": "王者荣耀" }, { "content": "" }, {}] });
        assert_eq!(suggest_words(&body), vec!["王者荣耀".to_string()]);
    }

    #[test]
    fn emoji_list_dedupes_by_name_keeping_first_url() {
        let body = json!({
            "emoji_list": [
                { "display_name": "[微笑]", "emoji_url": { "url_list": ["https://p/a.png"] } },
                { "display_name": "[微笑]", "emoji_url": { "url_list": ["https://p/b.png"] } },
                { "display_name": "[哭]", "emoji_url": { "url_list": [] } },
                { "display_name": "", "emoji_url": { "url_list": ["https://p/c.png"] } },
                { "display_name": "[赞]", "emoji_url": "https://p/d.png" }
            ]
        });
        let list = emoji_list(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["name"], "[微笑]");
        assert_eq!(list[0]["url"], "https://p/a.png");
        assert_eq!(list[1]["url"], "https://p/d.png");
    }

    fn aweme(id: &str) -> Value {
        json!({
            "aweme_id": id,
            "desc": "d",
            "author": { "nickname": "n", "sec_uid": "s" },
            "video": { "play_addr": { "url_list": ["https://v/x.mp4"] }, "duration": 1000 },
            "statistics": {}
        })
    }

    #[test]
    fn related_dedupes_by_aweme_id() {
        let body = json!({ "aweme_list": [aweme("1"), aweme("2"), aweme("1")] });
        let list = related_videos(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["aweme_id"], "1");
    }

    #[test]
    fn general_search_flattens_four_carriers() {
        let body = json!({
            "data": [
                { "aweme_info": aweme("a") },
                { "aweme_list": [aweme("b")] },
                { "aweme_mix_info": { "mix_items": [aweme("c")] } },
                { "sub_card_list": [{ "card_info": { "aweme_info": aweme("d") } }] },
                { "card_info": { "aweme_info": aweme("ignored") } }
            ]
        });
        let list = general_search_videos(&body);
        let ids: Vec<&str> = list
            .iter()
            .map(|v| v["aweme_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn live_search_only_accepts_type_one_with_stream() {
        let room = json!({
            "id_str": "7001",
            "status": 2,
            "title": "直播中",
            "owner": { "nickname": "主播", "web_rid": "8888", "sec_uid": "sec" },
            "stream_url": {
                "hls_pull_url": "https://pull/hls.m3u8",
                "flv_pull_url": {},
                "default_resolution": "origin"
            }
        });
        let body = json!({
            "data": [
                { "type": 1, "lives": { "rawdata": room.to_string() } },
                // type != 1（如广告位）必须跳过
                { "type": 2, "lives": { "rawdata": room.to_string() } },
                // rawdata 不是 JSON：跳过，不能 panic
                { "type": 1, "lives": { "rawdata": "not json" } },
                // 下播（status != 2）：跳过
                { "type": 1, "lives": { "rawdata": json!({
                    "id_str": "7002", "status": 4, "owner": { "web_rid": "9999" },
                    "stream_url": { "hls_pull_url": "https://pull/x.m3u8" }
                }).to_string() } }
            ]
        });
        let rooms = live_search_rooms(&body);
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0]["web_rid"], "8888");
        assert_eq!(rooms[0]["hls"], "https://pull/hls.m3u8");
    }

    #[test]
    fn user_json_adds_place_and_follow_status() {
        let profile = json!({
            "sec_uid": "MS4w",
            "nickname": "某人",
            "uid": "1024",
            "unique_id": "handle",
            "signature": "hi",
            "follower_count": 7,
            "following_count": 3,
            "total_favorited": 9,
            "aweme_count": 11,
            "favoriting_count": 2,
            "avatar_thumb": { "url_list": ["https://a/1.jpg"] },
            "ip_location": "IP属地：广东",
            "follow_status": 2
        });
        let u = user_json(&profile);
        assert_eq!(u["sec_uid"], "MS4w");
        assert_eq!(u["ip_location"], "广东");
        assert_eq!(u["follow_status"], 2);
        assert_eq!(u["follower_count"], 7);
        assert!(u.get("live").is_none());
    }

    #[test]
    fn user_json_embeds_live_card_when_broadcasting() {
        let profile = json!({
            "sec_uid": "MS4w",
            "nickname": "主播",
            "uid": "1",
            "unique_id": "h",
            "avatar_thumb": { "url_list": ["https://a/1.jpg"] },
            "live_status": 1,
            "room_data": json!({
                "id_str": "7001",
                "status": 2,
                "title": "在播",
                "owner": { "nickname": "主播", "web_rid": "42", "sec_uid": "MS4w" },
                "stream_url": { "hls_pull_url": "https://pull/h.m3u8" }
            }).to_string()
        });
        let u = user_json(&profile);
        assert_eq!(u["live"]["web_rid"], "42");
        assert_eq!(u["live"]["author"], "主播");
        assert_eq!(u["live"]["avatar"], "https://a/1.jpg");
    }

    #[test]
    fn list_users_reads_configured_key() {
        let body = json!({ "followings": [ { "sec_uid": "a" }, { "sec_uid": "b" } ] });
        assert_eq!(list_users(&body, "followings").len(), 2);
        // 键名不对就是空（关注与粉丝的键名不同，混用会静默变空列表 —— 用测试钉住）。
        assert!(list_users(&body, "followers").is_empty());
    }

    #[test]
    fn picks_tabs_start_with_all() {
        let tabs = picks_tabs();
        assert_eq!(tabs.len(), 17);
        assert_eq!(tabs[0]["id"], 0);
        assert_eq!(tabs[0]["name"], "全部");
        assert_eq!(tabs[1]["id"], 100000);
    }

    #[test]
    fn ensure_ok_rejects_non_json_and_nonzero_code() {
        assert!(ensure_ok(&json!({ "status_code": 0 })).is_ok());
        // 缺 status_code 不算错（emoji 接口就没有）。
        assert!(ensure_ok(&json!({ "emoji_list": [] })).is_ok());
        assert!(ensure_ok(&json!({ "status_code": 2483 })).is_err());
        assert!(ensure_ok(&json!({ "raw": "<html>" })).is_err());
    }

    #[test]
    fn social_feed_takes_aweme_and_cell_room() {
        let body = json!({
            "data": [
                { "aweme": aweme("v1") },
                // 直播间卡片：rawdata 是在播（status 0，on_air 才认这个值）
                { "cell_room": { "rawdata": json!({
                    "id_str": "5001", "status": 0, "title": "直播",
                    "owner": { "nickname": "主播", "web_rid": "777", "sec_uid": "s" },
                    "stream_url": { "hls_pull_url": "https://pull/h.m3u8" }
                }).to_string() } },
                // 坏 rawdata 跳过，不能让整页变空
                { "cell_room": { "rawdata": "{broken" } },
                // 下播的房间丢掉
                { "cell_room": { "rawdata": json!({
                    "id_str": "5002", "status": 4, "owner": { "web_rid": "888" }
                }).to_string() } }
            ]
        });
        let list = social_feed_videos(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["aweme_id"], "v1");
        assert_eq!(list[1]["web_rid"], "777");
    }

    #[test]
    fn watch_later_reads_items_not_aweme_list() {
        let body = json!({ "items": [aweme("w1"), aweme("w2")] });
        assert_eq!(watch_later_videos(&body).len(), 2);
        // 把 aweme_list 当 items 会让「稍后再看」恒为空 —— 用测试钉住键名。
        assert!(watch_later_videos(&json!({ "aweme_list": [aweme("x")] })).is_empty());
    }

    #[test]
    fn comment_prompt_returns_first_word() {
        let body = json!({ "data": [{ "words": [{ "word": "  " }, { "word": "  这个怎么剪 " }] }] });
        assert_eq!(comment_search_prompt(&body).as_deref(), Some("这个怎么剪"));
        assert!(comment_search_prompt(&json!({ "data": [] })).is_none());
        assert!(comment_search_prompt(&json!({})).is_none());
    }

    #[test]
    fn unread_count_sums_groups() {
        let body = json!({ "notice_count": [{ "count": 2 }, { "count": 5 }, {}] });
        assert_eq!(unread_count(&body), 7);
        assert_eq!(unread_count(&json!({})), 0);
    }

    #[test]
    fn follow_live_prefers_entry_web_rid_and_drops_unnamed() {
        let body = json!({
            "data": [
                { "web_rid": "111", "data": json!({
                    "id_str": "9001", "status": 0, "owner": { "nickname": "主播甲", "web_rid": "" },
                    "stream_url": { "hls_pull_url": "https://pull/a.m3u8" }
                }).to_string() },
                // 房间里的 web_rid 兜底
                { "web_rid": "", "data": { "id_str": "9002", "status": 0,
                    "owner": { "nickname": "主播乙", "web_rid": "222" },
                    "stream_url": { "hls_pull_url": "https://pull/b.m3u8" } } },
                // 没主播名：参考项目跳过
                { "web_rid": "333", "data": json!({
                    "id_str": "9003", "status": 0, "owner": { "nickname": "" },
                    "stream_url": { "hls_pull_url": "https://pull/c.m3u8" }
                }).to_string() },
                // 重复 web_rid 去重
                { "web_rid": "111", "data": json!({
                    "id_str": "9001", "status": 0, "owner": { "nickname": "主播甲" },
                    "stream_url": { "hls_pull_url": "https://pull/a.m3u8" }
                }).to_string() }
            ]
        });
        let rooms = follow_live_rooms(&body);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0]["web_rid"], "111");
        assert_eq!(rooms[0]["author_follow"], 1);
        assert_eq!(rooms[1]["web_rid"], "222");
    }

    /// 参考项目 `mention_test.go::TestSearchMention` 的五条用例，逐条搬过来。
    fn mention(body: Value, name: &str) -> Option<String> {
        let (accounts, complete) = search_accounts(&body);
        if !complete {
            return None;
        }
        resolve_mention(&accounts, name)
            .and_then(|u| u.get("sec_uid").and_then(|v| v.as_str()).map(str::to_string))
    }

    #[test]
    fn resolve_mention_matches_reference_table() {
        let one = json!({ "user_info": { "nickname": "甲", "sec_uid": "s1" } });
        let same = json!({ "user_info": { "nickname": "甲", "sec_uid": "s2" } });
        // unique
        assert_eq!(
            mention(json!({ "has_more": 0, "user_list": [one] }), "甲").as_deref(),
            Some("s1")
        );
        // shared nickname：两个不同的 sec_uid → 放弃
        assert_eq!(
            mention(json!({ "has_more": 0, "user_list": [one, same] }), "甲"),
            None
        );
        // another page：没搜完不能下结论
        assert_eq!(
            mention(json!({ "has_more": 1, "user_list": [one] }), "甲"),
            None
        );
        // unknown completeness：连 has_more 都没有
        assert_eq!(mention(json!({ "user_list": [one] }), "甲"), None);
        // 同一个人重复出现两次仍然是唯一命中（参考项目按 ID 去重）
        assert_eq!(
            mention(json!({ "has_more": 0, "user_list": [one, one] }), "甲").as_deref(),
            Some("s1")
        );
    }

    /// 昵称全等、大小写不敏感；前缀/包含都不算命中。
    #[test]
    fn resolve_mention_requires_exact_nickname() {
        let body = json!({ "has_more": false, "user_list": [
            { "user_info": { "nickname": "小甲", "sec_uid": "s9" } },
            { "user_info": { "nickname": "Alice", "sec_uid": "sA" } }
        ]});
        assert_eq!(mention(body.clone(), "甲"), None);
        assert_eq!(mention(body, "alice").as_deref(), Some("sA"));
    }

    /// 上游换包装成 `data[].data[]` 时也要认得出人，且 `has_more` 缺失即不完备。
    #[test]
    fn search_accounts_reads_data_wrapper() {
        let body = json!({
            "status_code": 0,
            "has_more": "0",
            "data": [{ "type": 4, "data": [
                { "type": 4, "user_info": { "nickname": "乙", "sec_uid": "s2" } }
            ]}]
        });
        let (accounts, complete) = search_accounts(&body);
        assert!(complete);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["sec_uid"], "s2");
        assert_eq!(search_accounts(&json!({ "data": [] })).1, false);
    }

    #[test]
    fn check_login_state_matches_reference_table() {
        // 已登录
        assert_eq!(
            check_login_state(&json!({"status_code":0,"user":{"sec_uid":"MS4w"}})),
            Ok(true)
        );
        // status_code 8 = 未登录
        assert_eq!(check_login_state(&json!({"status_code":8})), Ok(false));
        // 0 但没有 user.sec_uid 也算未登录
        assert_eq!(check_login_state(&json!({"status_code":0})), Ok(false));
        assert_eq!(
            check_login_state(&json!({"status_code":0,"user":{"sec_uid":""}})),
            Ok(false)
        );
        // 没有 status_code / 非 JSON / 其它码 → 说不准，绝不能当成未登录
        assert!(check_login_state(&json!({"user":{"sec_uid":"x"}})).is_err());
        assert!(check_login_state(&json!({"raw":"<html>"})).is_err());
        assert!(check_login_state(&json!({"status_code":5})).is_err());
    }
}
