//! 分享链接解析：直播分享（`live.douyin.com/123` / `v.douyin.com/xxx` / 分享文案）
//! → `web_rid` + 主播昵称。
//!
//! 端口来源是参考项目 `internal/dy/client.go:3347-3504`（`ResolveLiveShare` /
//! `resolveLiveShareWithClient`）。
//!
//! 为什么需要它：用户在手机上点「分享 → 复制链接」，粘过来的是**一整段文案**
//! （`7.53 复制打开抖音，看看【某某的直播】 https://v.douyin.com/xxx/ ...`），
//! 里面既没有 `live.douyin.com` 也没有 `web_rid`。要拿到能开播的 `web_rid`，
//! 必须：抠出 URL → 逐跳跟 3xx（**不能**让 reqwest 自动跟，否则看不到中间那几跳
//! 里的 `reflow/123` 或 `room_id=123`）→ 必要时再打一次 `reflow/info`。
//!
//! 本文件分成两半：**纯函数**（正则的等价实现 + 跳转链扫描，带单测）+ 一个
//! 异步入口（发 HTTP）。正则不引入 `regex` 依赖，是因为每条模式都只匹配数字，
//! 手写扫描更小也更好测。

use std::time::Duration;

use serde_json::Value;

use crate::api::NetOptions;
use crate::http;

/// 移动端 UA：抖音的分享落地页对桌面 UA 会直接给「打开 App」，拿不到房间数据。
const MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) \
AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";

/// 最多跟 8 跳（参考项目 `maxShareHops`）。
const MAX_HOPS: usize = 8;
/// 单次读取上限 512 KiB（参考项目 `maxShareBytes`）。
const MAX_BYTES: usize = 512 << 10;

/// 解析结果：能直接开播的两样东西。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveShare {
    pub web_rid: String,
    pub nickname: String,
    /// 中间解析出的真实 `room_id`（有的话，前端可用于 `/api/live_lottery` 等）。
    pub room_id: String,
}

// ────────────────────────────── 纯解析 ──────────────────────────────

/// 文案里的第一个 http(s) URL（参考 `dyShareURLRe` 的等价物）。
///
/// 终止符按参考项目的字符类：空白、`"`、`'`、`<`、`>`。
pub fn first_url(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut start = None;
    for i in 0..bytes.len() {
        if bytes[i..].starts_with(b"http://") || bytes[i..].starts_with(b"https://") {
            start = Some(i);
            break;
        }
    }
    let Some(start) = start else {
        return String::new();
    };
    let rest = &text[start..];
    let end = rest
        .char_indices()
        .find(|(_, c)| matches!(c, ' ' | '\t' | '\r' | '\n' | '"' | '\'' | '<' | '>'))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    rest[..end].to_string()
}

/// 文案里的 `【…】`（参考 `dyShareTitleRe`）：直播分享里那一栏就是主播昵称。
pub fn bracket_title(text: &str) -> String {
    let Some(start) = text.find('【') else {
        return String::new();
    };
    let rest = &text[start + '【'.len_utf8()..];
    let Some(end) = rest.find('】') else {
        return String::new();
    };
    rest[..end].trim().to_string()
}

/// URL 里最后一段连续数字（`ends_with_digits` 的宽松版）：用于 `live.douyin.com/123`。
fn digits_after(haystack: &str, needle: &str) -> Option<String> {
    let lower = haystack.to_ascii_lowercase();
    let idx = lower.find(needle)? + needle.len();
    let tail = &haystack[idx..];
    let run: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if run.is_empty() {
        None
    } else {
        Some(run)
    }
}

/// query 里的某个数值参数（`?web_rid=123` / `&room_id=123`）。
fn query_digits(url: &str, key: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    for prefix in ["?", "&"] {
        let needle = format!("{prefix}{}", key.to_ascii_lowercase());
        let mut from = 0;
        while let Some(pos) = lower[from..].find(&needle) {
            let after = from + pos + needle.len();
            // 必须紧跟 `=`，否则 `web_rid_xxx` 这种前缀会被误命中。
            if url[after..].starts_with('=') {
                let tail = &url[after + 1..];
                let run: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !run.is_empty() {
                    return Some(run);
                }
            }
            from = after;
        }
    }
    None
}

/// `live.douyin.com/{数字}` 里的那个数字（参考 `dyLiveWebRIDPathRe`）。
///
/// ★ 参考项目的判定还要求「不是 reflow 路径、也没有 `room_id` 参数」：
/// `live.douyin.com/share/live/123` 里的 123 是 room_id，把它当 web_rid 会开错房。
pub fn web_rid_from_url(url: &str) -> Option<String> {
    if query_digits(url, "room_id").is_some() {
        return None;
    }
    if path_segment_digits(url, "/reflow/").is_some() || path_segment_digits(url, "/share/live/").is_some() {
        return None;
    }
    digits_after(url, "live.douyin.com/")
}

/// 路径片段后面跟的数字（参考 `dyLiveReflowPathRe` / `dyLiveRoomIDQueryRe`）。
fn path_segment_digits(url: &str, needle: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let idx = lower.find(needle)? + needle.len();
    let tail = &url[idx..];
    let run: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if run.is_empty() {
        None
    } else {
        Some(run)
    }
}

/// 从一整条跳转链（按时间顺序）里解析出 web_rid / room_id / 主播名。
///
/// 参考项目**倒序**扫描（最后跳转到的那个 URL 最具体，且能避开
/// `live.douyin.com/` 广场首页），这里照做。
pub fn scan_chain(visited: &[String], fallback_nick: &str) -> LiveShare {
    let mut out = LiveShare {
        nickname: fallback_nick.to_string(),
        ..Default::default()
    };
    for url in visited.iter().rev() {
        if out.web_rid.is_empty() {
            if let Some(v) = query_digits(url, "web_rid") {
                out.web_rid = v;
            } else if let Some(v) = web_rid_from_url(url) {
                out.web_rid = v;
            }
        }
        if out.room_id.is_empty() {
            if let Some(v) = path_segment_digits(url, "/reflow/") {
                out.room_id = v;
            } else if let Some(v) = query_digits(url, "room_id") {
                out.room_id = v;
            }
        }
    }
    out
}

/// 落地页 HTML 里的 web_rid（参考 `dyLiveHTMLWebRIDRe`）：
/// `"web_rid" : "123"` 或 `web_rid=123`。第一支优先。
pub fn web_rid_from_html(html: &str) -> Option<String> {
    if let Some(v) = quoted_json_field(html, "web_rid") {
        return Some(v);
    }
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("web_rid=") {
        let after = from + pos + "web_rid=".len();
        let run: String = html[after..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if !run.is_empty() {
            return Some(run);
        }
        from = after;
    }
    None
}

/// `"key"\s*:\s*"数字"` —— 只覆盖我们需要的形态（值必须是纯数字字符串）。
fn quoted_json_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&needle) {
        let mut rest = &text[from + pos + needle.len()..];
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix(':') {
            let rest = after.trim_start();
            if let Some(body) = rest.strip_prefix('"') {
                let run: String = body.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !run.is_empty() && body[run.len()..].starts_with('"') {
                    return Some(run);
                }
            }
        }
        from += pos + needle.len();
    }
    None
}

/// `reflow/info` 回包 → (web_rid, nickname)。
///
/// `web_rid` 实测可能是数字（`123`）、字符串（`"123"`）、`null` 或 `0`，
/// 后两种都算没有。
pub fn reflow_fields(body: &Value) -> (String, String) {
    let owner = body
        .get("data")
        .and_then(|d| d.get("room"))
        .and_then(|r| r.get("owner"));
    let Some(owner) = owner else {
        return (String::new(), String::new());
    };
    let web_rid = match owner.get("web_rid") {
        Some(Value::Number(n)) => n.as_i64().map(|v| v.to_string()).unwrap_or_default(),
        Some(Value::String(s)) => s.trim().trim_matches('"').to_string(),
        _ => String::new(),
    };
    let web_rid = if web_rid.is_empty() || web_rid == "null" || web_rid == "0" {
        String::new()
    } else {
        web_rid
    };
    let nickname = owner
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    (web_rid, nickname)
}

// ────────────────────────────── 网络 ──────────────────────────────

/// 逐跳跟 3xx，返回（跳转链, 最后一页 HTML）。
///
/// 用**不跟随重定向**的客户端：只有自己看 `Location` 才能记录每一跳，
/// 而 `reflow/123` 这种关键信息就藏在中间某一跳里。
async fn walk_redirects(net: &NetOptions, start: &str) -> Result<(Vec<String>, String), String> {
    let client = http::build_http_client_no_redirect(net.ssl_verify, net.proxy.as_deref())
        .map_err(|e| format!("构造解析客户端失败: {e}"))?;
    let mut visited = vec![start.to_string()];
    let mut current = start.to_string();
    let mut html = String::new();
    for _ in 0..MAX_HOPS {
        let resp = match client
            .get(&current)
            .timeout(Duration::from_secs(15))
            .header("user-agent", MOBILE_UA)
            .header(
                "accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .send()
            .await
        {
            Ok(r) => r,
            // 第一跳就失败才算错误；后面某一跳失败就用手上已有的链去解析。
            Err(err) => {
                if visited.len() == 1 {
                    return Err(format!("分享链接打不开: {err}"));
                }
                break;
            }
        };
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string();
        if (300..400).contains(&status) && !location.is_empty() {
            // 相对跳转要相对**当前** URL 解析。
            let next = match url::Url::parse(&current)
                .ok()
                .and_then(|base| base.join(&location).ok())
            {
                Some(u) => u.to_string(),
                None => break,
            };
            visited.push(next.clone());
            current = next;
            continue;
        }
        // 落地页：只读前 512 KiB，够了（web_rid 在头部）。
        let bytes = resp.bytes().await.map_err(|e| format!("读取落地页失败: {e}"))?;
        let slice = &bytes[..bytes.len().min(MAX_BYTES)];
        html = String::from_utf8_lossy(slice).to_string();
        break;
    }
    Ok((visited, html))
}

/// `reflow/info`：有 room_id 时用它换 web_rid + 昵称。
async fn reflow_info(net: &NetOptions, room_id: &str) -> (String, String) {
    let Ok(client) = http::build_http_client(net.ssl_verify, net.proxy.as_deref()) else {
        return (String::new(), String::new());
    };
    let url = format!(
        "https://webcast.amemv.com/webcast/room/reflow/info/?type_id=0&live_id=1&room_id={}&app_id=1128",
        urlencoding::encode(room_id)
    );
    let Ok(resp) = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .header("user-agent", MOBILE_UA)
        .send()
        .await
    else {
        return (String::new(), String::new());
    };
    let Ok(bytes) = resp.bytes().await else {
        return (String::new(), String::new());
    };
    let slice = &bytes[..bytes.len().min(MAX_BYTES)];
    let Ok(body) = serde_json::from_slice::<Value>(slice) else {
        return (String::new(), String::new());
    };
    reflow_fields(&body)
}

/// 主入口：从分享文案/链接解析出直播 `web_rid`。
pub async fn resolve_live_share(net: &NetOptions, raw: &str) -> Result<LiveShare, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("分享内容为空".to_string());
    }
    let fallback_nick = bracket_title(text);

    // ① 抠 URL；文案里一个都没有时，允许直接给 `live.douyin.com/123` 这种裸串。
    let mut start = first_url(text);
    if start.is_empty() {
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("live.douyin.com/") || lower.starts_with("v.douyin.com/") {
            start = format!("https://{text}");
        } else {
            return Err("没在分享内容里找到链接".to_string());
        }
    }
    // 分享文案常在 URL 尾部粘一个中文标点，去掉（参考项目同款裁剪）。
    let start = start
        .trim_end_matches(|c: char| ".,;，。！!）)]】\"'".contains(c))
        .to_string();

    // ② 已经能直接看出 web_rid 的，不用发任何请求。
    if let Some(web_rid) = web_rid_from_url(&start) {
        return Ok(LiveShare {
            web_rid,
            nickname: fallback_nick,
            room_id: String::new(),
        });
    }

    // ③ 逐跳跟。
    let (visited, html) = walk_redirects(net, &start).await?;
    let mut share = scan_chain(&visited, &fallback_nick);

    // ④ 有 room_id 就用 reflow 换权威的 web_rid / 昵称。
    if !share.room_id.is_empty() {
        let (web_rid, nickname) = reflow_info(net, &share.room_id).await;
        if !web_rid.is_empty() {
            share.web_rid = web_rid;
        }
        if !nickname.is_empty() {
            share.nickname = nickname;
        }
    }

    // ⑤ 还不行就在落地页 HTML 里抠。
    if share.web_rid.is_empty() && !html.is_empty() {
        if let Some(web_rid) = web_rid_from_html(&html) {
            share.web_rid = web_rid;
        }
    }
    if share.web_rid.is_empty() {
        return Err("这条分享链接里找不到直播间号（可能已经下播或链接不完整）".to_string());
    }
    Ok(share)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn first_url_picks_http_and_stops_at_punctuation() {
        let text = "7.53 复制打开抖音，看看【某某的直播】 https://v.douyin.com/iR3xyz/ 复制此链接";
        assert_eq!(first_url(text), "https://v.douyin.com/iR3xyz/");
        assert_eq!(first_url("没有链接"), "");
        // 两个链接取第一个
        assert_eq!(
            first_url("https://a.example/1 https://b.example/2"),
            "https://a.example/1"
        );
    }

    #[test]
    fn bracket_title_extracts_nickname() {
        assert_eq!(bracket_title("看看【主播小张】的直播"), "主播小张");
        assert_eq!(bracket_title("没有括号"), "");
        assert_eq!(bracket_title("【未闭合"), "");
    }

    #[test]
    fn web_rid_from_plain_live_url() {
        assert_eq!(web_rid_from_url("https://live.douyin.com/123456").as_deref(), Some("123456"));
        // 大小写不敏感
        assert_eq!(web_rid_from_url("HTTPS://LIVE.DOUYIN.COM/88").as_deref(), Some("88"));
        // reflow / share 路径里的数字是 room_id，不能当 web_rid
        assert_eq!(web_rid_from_url("https://live.douyin.com/share/live/7001"), None);
        assert_eq!(web_rid_from_url("https://live.douyin.com/123?room_id=7001"), None);
        // 广场首页没有数字
        assert_eq!(web_rid_from_url("https://live.douyin.com/"), None);
    }

    #[test]
    fn query_digits_requires_equals() {
        assert_eq!(query_digits("https://x/y?web_rid=42", "web_rid").as_deref(), Some("42"));
        assert_eq!(query_digits("https://x/y?a=1&web_rid=7", "web_rid").as_deref(), Some("7"));
        // 前缀相同的参数名不能被误认
        assert_eq!(query_digits("https://x/y?web_rid_extra=9", "web_rid"), None);
        assert_eq!(query_digits("https://x/y?web_rid=abc", "web_rid"), None);
    }

    #[test]
    fn chain_scan_prefers_last_hop() {
        let visited: Vec<String> = vec![
            "https://v.douyin.com/abc/".into(),
            "https://live.douyin.com/reflow/7001".into(),
            "https://live.douyin.com/888".into(),
        ];
        let share = scan_chain(&visited, "昵称");
        assert_eq!(share.web_rid, "888");
        assert_eq!(share.room_id, "7001");
        assert_eq!(share.nickname, "昵称");
    }

    #[test]
    fn chain_scan_falls_back_to_query_room_id() {
        let visited: Vec<String> = vec![
            "https://live.douyin.com/?room_id=5555".into(),
            "https://live.douyin.com/".into(),
        ];
        let share = scan_chain(&visited, "");
        assert_eq!(share.room_id, "5555");
        assert_eq!(share.web_rid, "");
    }

    #[test]
    fn html_web_rid_both_shapes() {
        assert_eq!(
            web_rid_from_html(r#"<script>{"web_rid" : "654321"}</script>"#).as_deref(),
            Some("654321")
        );
        assert_eq!(
            web_rid_from_html("<a href=\"/1234?web_rid=4321\">").as_deref(),
            Some("4321")
        );
        // 值不是纯数字的 JSON 字段不算
        assert_eq!(web_rid_from_html(r#"{"web_rid":"abc"}"#), None);
        assert_eq!(web_rid_from_html("<html></html>"), None);
    }

    #[test]
    fn reflow_fields_handle_number_string_and_null() {
        let body = json!({ "data": { "room": { "owner": { "web_rid": 123, "nickname": "张三" } } } });
        assert_eq!(reflow_fields(&body), ("123".to_string(), "张三".to_string()));
        let body = json!({ "data": { "room": { "owner": { "web_rid": "456" } } } });
        assert_eq!(reflow_fields(&body), ("456".to_string(), String::new()));
        let body = json!({ "data": { "room": { "owner": { "web_rid": Value::Null } } } });
        assert_eq!(reflow_fields(&body), (String::new(), String::new()));
        let body = json!({ "data": { "room": { "owner": { "web_rid": "0" } } } });
        assert_eq!(reflow_fields(&body), (String::new(), String::new()));
        assert_eq!(reflow_fields(&json!({})), (String::new(), String::new()));
    }
}
