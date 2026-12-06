//! 通知消息归一化：把抖音 `notice_list_v2` 的原始结构整形为前端可直接渲染的形状。
//!
//! 后端之前直接把 `notice_list_v2` 原样透传给前端，而前端 `notices-view.tsx`
//! 期望的是 `{id, type, content, users, aweme, comment}` 这种归一化结构 ——
//! 字段对不上导致通知页渲染崩溃/空白。这里按 Python 版
//! `better-douyin-py/src/web/notices.py` 的 `_format_notice` 逐条移植。

use serde_json::{json, Value};

fn first_url(media: &Value) -> String {
    media
        .get("url_list")
        .and_then(|v| v.as_array())
        .and_then(|list| {
            list.iter()
                .filter_map(|u| u.as_str())
                .map(str::trim)
                .find(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

fn as_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn as_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn format_user(user: &Value) -> Value {
    let avatar = {
        let thumb = first_url(user.get("avatar_thumb").unwrap_or(&Value::Null));
        if thumb.is_empty() {
            first_url(user.get("avatar_larger").unwrap_or(&Value::Null))
        } else {
            thumb
        }
    };
    json!({
        "uid": as_text(user.get("uid")),
        "nickname": as_text(user.get("nickname")),
        "sec_uid": as_text(user.get("sec_uid")),
        "avatar": avatar,
        "unique_id": as_text(user.get("unique_id")),
        "follow_status": user.get("follow_status").cloned().unwrap_or(Value::Null),
        "follower_status": user.get("follower_status").cloned().unwrap_or(Value::Null),
        "is_verified": user.get("is_verified").and_then(|v| v.as_bool()).unwrap_or(false),
    })
}

fn user_ok(user: &Value) -> bool {
    !as_text(user.get("uid")).is_empty() || !as_text(user.get("nickname")).is_empty()
}

fn format_aweme_brief(aweme: &Value) -> Option<Value> {
    if !aweme.is_object() {
        return None;
    }
    let mut cover = String::new();
    if let Some(video) = aweme.get("video") {
        cover = first_url(video.get("cover").unwrap_or(&Value::Null));
        if cover.is_empty() {
            cover = first_url(video.get("origin_cover").unwrap_or(&Value::Null));
        }
    }
    if cover.is_empty() {
        if let Some(images) = aweme.get("images").and_then(|v| v.as_array()) {
            if let Some(first) = images.first() {
                cover = first_url(first);
            }
        }
    }
    Some(json!({
        "aweme_id": as_text(aweme.get("aweme_id")),
        "desc": as_text(aweme.get("desc")),
        "cover": cover,
        "aweme_type": aweme.get("aweme_type").cloned().unwrap_or(Value::Null),
    }))
}

fn type_label(notice_type: i64) -> &'static str {
    match notice_type {
        1 | 41 => "赞",
        31 => "评论",
        33 => "新粉丝",
        45 => "@我",
        514 | 9002 => "互动",
        _ => "通知",
    }
}

fn label_from(wrapper: &Value) -> String {
    let direct = as_text(wrapper.get("label_text"));
    if !direct.is_empty() {
        return direct;
    }
    wrapper
        .get("label_list")
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .map(|first| as_text(first.get("text")))
        .unwrap_or_default()
}

/// 整形单条通知；结构不可识别时返回 `None`。
pub fn format_notice(item: &Value) -> Option<Value> {
    if !item.is_object() {
        return None;
    }

    let notice_type = as_int(item.get("type"));
    let mut users: Vec<Value> = Vec::new();
    let mut content = String::new();
    let mut merge_count = 0i64;
    let mut label_text = String::new();
    let mut aweme_brief: Option<Value> = None;
    let mut digg_type: Value = Value::Null;
    let mut comment_text = String::new();
    let mut is_comment_like = false;
    let mut is_reply = false;
    let mut comment_brief: Option<Value> = None;

    let digg = item.get("digg").unwrap_or(&Value::Null);
    let follow = item.get("follow").unwrap_or(&Value::Null);
    let comment_wrap = item.get("comment").unwrap_or(&Value::Null);
    let at = item.get("at").unwrap_or(&Value::Null);

    if digg.is_object() {
        if let Some(from_users) = digg.get("from_user").and_then(|v| v.as_array()) {
            users = from_users
                .iter()
                .filter(|u| u.is_object())
                .map(format_user)
                .filter(user_ok)
                .collect();
        }
        content = as_text(digg.get("content"));
        merge_count = as_int(digg.get("merge_count"));
        digg_type = digg.get("digg_type").cloned().unwrap_or(Value::Null);
        label_text = label_from(digg);
        if let Some(comment) = digg.get("comment") {
            if comment.is_object() {
                is_comment_like = true;
                comment_text = as_text(comment.get("text"));
                let liked_cid = as_text(comment.get("cid"));
                let liked_user = comment
                    .get("user")
                    .filter(|u| u.is_object())
                    .map(format_user)
                    .filter(user_ok);
                if !liked_cid.is_empty() {
                    if let Some(user) = liked_user {
                        comment_brief = Some(json!({
                            "cid": liked_cid,
                            "root_cid": liked_cid,
                            "is_sub": false,
                            "text": comment_text,
                            "digg_count": as_int(comment.get("digg_count")),
                            "create_time": as_int(item.get("create_time")),
                            "user": user,
                        }));
                    }
                }
            }
        }
        aweme_brief = digg.get("aweme").and_then(format_aweme_brief);
    } else if comment_wrap.is_object() {
        let mut reply_to_user: Option<Value> = None;
        let mut reply_to_text = String::new();
        if let Some(reply) = comment_wrap.get("reply_comment") {
            if reply.is_object() {
                reply_to_text = as_text(reply.get("text"));
                if let Some(user) = reply.get("user") {
                    if user.is_object() {
                        let formatted = format_user(user);
                        if user_ok(&formatted) {
                            reply_to_user = Some(formatted);
                        }
                    }
                }
            }
        }
        let inner = comment_wrap.get("comment").unwrap_or(&Value::Null);
        let mut inner_cid = String::new();
        let mut inner_user: Option<Value> = None;
        let mut inner_text = String::new();
        if inner.is_object() {
            inner_cid = as_text(inner.get("cid"));
            if let Some(user) = inner.get("user") {
                if user.is_object() {
                    let formatted = format_user(user);
                    if user_ok(&formatted) {
                        users = vec![formatted.clone()];
                        inner_user = Some(formatted);
                    }
                }
            }
            inner_text = as_text(inner.get("text"));
            comment_text = inner_text.clone();
        }
        let parent_id = as_text(comment_wrap.get("parent_id"));
        if let Some(reply) = comment_wrap.get("reply_comment") {
            if reply.is_object()
                && (!as_text(reply.get("text")).is_empty() || !as_text(reply.get("cid")).is_empty())
            {
                is_reply = true;
            }
        }
        if !inner_cid.is_empty() {
            if let Some(user) = inner_user {
                let root = if parent_id.is_empty() {
                    inner_cid.clone()
                } else {
                    parent_id.clone()
                };
                let mut brief = json!({
                    "cid": inner_cid,
                    "root_cid": root,
                    "is_sub": !parent_id.is_empty(),
                    "text": inner_text,
                    "digg_count": as_int(inner.get("digg_count")),
                    "create_time": as_int(item.get("create_time")),
                    "user": user,
                });
                if reply_to_text.is_empty() {
                    brief["reply_to_text"] = json!("");
                } else {
                    brief["reply_to_text"] = json!(reply_to_text);
                }
                if let Some(reply_user) = reply_to_user.clone() {
                    brief["reply_to_user"] = reply_user;
                }
                comment_brief = Some(brief);
            }
        }
        merge_count = as_int(comment_wrap.get("merge_count"));
        label_text = label_from(comment_wrap);
        aweme_brief = comment_wrap.get("aweme").and_then(format_aweme_brief);
    } else if at.is_object() {
        let mut at_user: Option<Value> = None;
        if let Some(user_info) = at.get("user_info") {
            if user_info.is_object() {
                let formatted = format_user(user_info);
                if user_ok(&formatted) {
                    users = vec![formatted.clone()];
                    at_user = Some(formatted);
                }
            }
        }
        label_text = as_text(at.get("label_text"));
        aweme_brief = at.get("aweme").and_then(format_aweme_brief);
        // @评论的 cid 藏在 schema_url 里：aweme://aweme/detail/{aweme_id}?cid={cid}
        let schema_url = as_text(at.get("schema_url"));
        let at_cid = schema_url
            .split('?')
            .find_map(|seg| seg.strip_prefix("cid="))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !at_cid.is_empty() {
            if let Some(user) = at_user {
                comment_brief = Some(json!({
                    "cid": at_cid,
                    "root_cid": at_cid,
                    "is_sub": false,
                    "text": "",
                    "digg_count": 0,
                    "create_time": as_int(item.get("create_time")),
                    "user": user,
                }));
            }
        }
    } else if follow.is_object() {
        if let Some(from_user) = follow.get("from_user") {
            if from_user.is_object() {
                let formatted = format_user(from_user);
                if user_ok(&formatted) {
                    users = vec![formatted];
                }
            }
        }
        content = as_text(follow.get("content"));
        merge_count = as_int(follow.get("merge_count"));
    }

    // 兜底文案：接口 content 为空时按类型合成一句，避免前端出现空白条目。
    if content.is_empty() {
        let names = users
            .iter()
            .map(|u| as_text(u.get("nickname")))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("、");
        content = match notice_type {
            33 => {
                if names.is_empty() {
                    "关注了你".into()
                } else {
                    format!("{names} 关注了你")
                }
            }
            1 | 41 => {
                let target = if is_comment_like { "你的评论" } else { "你的作品" };
                if merge_count > 1 {
                    if names.is_empty() {
                        format!("{merge_count} 人赞了{target}")
                    } else {
                        format!("{names} 等 {merge_count} 人赞了{target}")
                    }
                } else if names.is_empty() {
                    format!("赞了{target}")
                } else {
                    format!("{names} 赞了{target}")
                }
            }
            31 => {
                let action = if is_reply { "回复了你的评论" } else { "评论了你" };
                if names.is_empty() {
                    action.into()
                } else {
                    format!("{names} {action}")
                }
            }
            45 => {
                if names.is_empty() {
                    "@了你".into()
                } else {
                    format!("{names} @了你")
                }
            }
            _ => type_label(notice_type).to_string(),
        };
    }

    let nid = {
        let s = as_text(item.get("nid_str"));
        if s.is_empty() {
            as_text(item.get("nid"))
        } else {
            s
        }
    };

    Some(json!({
        "id": nid,
        "type": notice_type,
        "type_label": type_label(notice_type),
        "create_time": as_int(item.get("create_time")),
        "has_read": item.get("has_read").and_then(|v| v.as_bool()).unwrap_or(false),
        "content": content,
        "merge_count": merge_count,
        "label_text": label_text,
        "users": users,
        "aweme": aweme_brief,
        "digg_type": digg_type,
        "is_comment_like": is_comment_like,
        "is_reply": is_reply,
        "comment_text": comment_text,
        "comment": comment_brief,
    }))
}

/// 批量整形，并统计未读数（`has_read == false` 的条数）。
pub fn format_notices(list: &[Value]) -> (Vec<Value>, i64) {
    let mut out = Vec::with_capacity(list.len());
    let mut unread = 0i64;
    for item in list {
        if let Some(formatted) = format_notice(item) {
            if formatted.get("has_read").and_then(|v| v.as_bool()) != Some(true) {
                unread += 1;
            }
            out.push(formatted);
        }
    }
    (out, unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digg_notice_gets_fallback_text() {
        let item = json!({
            "nid_str": "123",
            "type": 1,
            "create_time": 1700000000,
            "has_read": false,
            "digg": {
                "from_user": [{"uid": "1", "nickname": "小明", "avatar_thumb": {"url_list": ["http://a/b.jpg"]}}],
                "merge_count": 3
            }
        });
        let out = format_notice(&item).unwrap();
        assert_eq!(out["id"], "123");
        assert_eq!(out["content"], "小明 等 3 人赞了你的作品");
        assert_eq!(out["users"][0]["avatar"], "http://a/b.jpg");
    }

    #[test]
    fn follow_notice_normalized() {
        let item = json!({
            "type": 33,
            "follow": {"from_user": {"uid": "9", "nickname": "小红"}}
        });
        let out = format_notice(&item).unwrap();
        assert_eq!(out["content"], "小红 关注了你");
        assert_eq!(out["type_label"], "新粉丝");
    }

    #[test]
    fn unread_counting_skips_read() {
        let list = vec![
            json!({"type": 33, "has_read": false, "follow": {"from_user": {"nickname": "a"}}}),
            json!({"type": 33, "has_read": true, "follow": {"from_user": {"nickname": "b"}}}),
        ];
        let (out, unread) = format_notices(&list);
        assert_eq!(out.len(), 2);
        assert_eq!(unread, 1);
    }
}
