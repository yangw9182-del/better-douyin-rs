//! 评论里的群聊邀请预览：`POST /api/comment_group`。
//!
//! 参考项目 `internal/dy/comment_links.go::CommentGroup` + `internal/app/comment_links.go::
//! openCommentGroup`。抖音把「加入群聊」拆成两步：
//! 1. 预览——拿邀请链接里的 `cid`/`ticket`/`secret_type` 拼表单调
//!    `/aweme/v1/web/im_group_api/share/verification/`，回群名/群主/成员数；
//! 2. 真正加群——抖音用的是**另一个**动作（参考项目也没搬，只给「在抖音网页查看」）。
//!
//! 所以这里只做预览，而且明确不替用户加群：点「加入」必须由前端把用户带到
//! 抖音网页，那里才有点确认的知情同意。
//!
//! ★ 这条接口实测会回 `status_code=7602`（加群受限）**但 `data.verification.data`
//! 里有完整预览**。参考实现因此只在「群名为空」时判失败，不按 status_code 丢弃：
//! 用户点个邀请链接，看到群名和人数已经足够判断要不要去加群了。

use axum::{
    Json, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::api::SharedState;
use crate::comment_links::invite_form;

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

/// 上游预览 → 前端契约（`group_name`/`group_desc`/`group_avatar`/`group_member_count`/
/// `group_owner_info{owner_name,sec_owner_id}`）。字段缺省一律给空/0，前端不必判空。
pub fn group_payload(body: &Value) -> Option<Value> {
    let data = body.get("data")?.get("verification")?.get("data")?;
    let name = data
        .get("group_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if name.is_empty() {
        // 7602 且没有群名 —— 这才是「真读不到」，参考实现同款。
        return None;
    }
    let owner = data
        .get("group_owner_info")
        .cloned()
        .unwrap_or_else(|| json!({}));
    Some(json!({
        "group_name": name,
        "group_desc": data.get("group_desc").and_then(|v| v.as_str()).unwrap_or(""),
        "group_avatar": data.get("group_avatar").and_then(|v| v.as_str()).unwrap_or(""),
        "group_member_count": data.get("group_member_count").and_then(|v| v.as_i64()).unwrap_or(0),
        "group_owner_info": {
            "owner_name": owner.get("owner_name").and_then(|v| v.as_str()).unwrap_or(""),
            "sec_owner_id": owner.get("sec_owner_id").and_then(|v| v.as_str()).unwrap_or(""),
        },
    }))
}

async fn comment_group(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let invite = payload
        .get("invite")
        .or_else(|| payload.get("link"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if invite.is_empty() {
        return fail("缺少 invite（群聊邀请链接）");
    }
    let Some(form) = invite_form(&invite) else {
        return fail("无效的群聊邀请");
    };
    let Some(client) = state.client().await else {
        return fail("请先设置Cookie");
    };
    let extra = [("Referer", "https://www.douyin.com/")];
    let resp = match client
        .post_form_signed(
            "/aweme/v1/web/im_group_api/share/verification/",
            Default::default(),
            &form,
            &extra,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("请求失败: {err}")),
    };
    if resp.blocked {
        return ok(json!({ "success": false, "blocked": true, "message": resp.message() }));
    }
    if resp.need_login {
        return ok(json!({
            "success": false,
            "need_login": true,
            "message": "请先登录，再查看群聊邀请",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    if resp.need_verify {
        return ok(json!({
            "success": false,
            "need_verify": true,
            "message": "需要完成滑块验证后重试",
            "verify_url": resp.verify_url.clone().unwrap_or_else(|| "https://www.douyin.com/".into()),
        }));
    }
    match group_payload(&resp.body) {
        Some(group) => ok(json!({ "success": true, "group": group })),
        None => fail("抖音未返回群聊详情"),
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new().route("/api/comment_group", post(comment_group))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 7602（加群受限）也能带完整预览 —— 只在群名为空时判失败。
    #[test]
    fn keeps_preview_even_when_join_is_restricted() {
        let body = json!({
            "status_code": 7602,
            "data": {
                "verification": {
                    "data": {
                        "group_name": "车友群",
                        "group_desc": "周末自驾",
                        "group_avatar": "https://example.org/a.jpg",
                        "group_member_count": 128,
                        "group_owner_info": { "owner_name": "老王", "sec_owner_id": "MS4wLjA" }
                    }
                }
            }
        });
        let group = group_payload(&body).expect("preview");
        assert_eq!(group["group_name"], "车友群");
        assert_eq!(group["group_member_count"], 128);
        assert_eq!(group["group_owner_info"]["owner_name"], "老王");
        assert_eq!(group["group_owner_info"]["sec_owner_id"], "MS4wLjA");
    }

    #[test]
    fn missing_name_or_nesting_is_none() {
        assert!(group_payload(&json!({ "data": { "verification": { "data": {} } } })).is_none());
        assert!(group_payload(&json!({ "data": {} })).is_none());
        assert!(group_payload(&json!({})).is_none());
    }
}
