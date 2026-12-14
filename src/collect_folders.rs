//! 自建收藏夹：列表 / 新建 / 把作品移进收藏夹。
//!
//! 参考项目 `internal/dy/collect_folders.go`（`CollectFolders` /
//! `CreateCollectFolder` / `PutInCollectFolder`）与 `internal/app/collect_folders.go`
//! 的「悬停收藏按钮 600ms 弹收藏夹面板」交互。
//!
//! 三条路径的布防完全不同，不能混：
//!
//! | 接口 | 路径 | 走哪条 |
//! | --- | --- | --- |
//! | 列收藏夹 | `/aweme/v1/web/collects/list/` | 纯 HTTP GET + a_bogus（sign_mode 1） |
//! | 新建 | `/aweme/v1/web/collects/maintain/` | 页面上下文（写操作，纯 HTTP 会烧会话） |
//! | 移动 | `/aweme/v1/web/collects/video/move/` | 页面上下文 |
//!
//! ★ 移动接口的 `move_collects_list` 是**重复 query 键**（每个选中作品一个），
//! `BTreeMap` 装不下，所以那边手拼 query（见 `page_proxy::collect_folder_move`）。
//! 参考实现也是 `&move_collects_list=` 逐条拼，语义一致。
//!
//! ★ 分页的三处语义（参考实现逐条写死，这里照抄）：
//! 1. 响应**缺少** `status_code` 是错误，不是「空列表」——那是请求形态不对；
//! 2. `status_code=8` 是未登录，要给前端 `need_login`；
//! 3. `has_more` 只认 `"1"`/`"true"`（上游有时给字符串），且**游标必须前进**，
//!    否则直接报「没有返回下一页」——静默重试会变成死循环。
//!
//! 收藏夹 id 有两个坑：`collects_id_str` 是字符串，但「默认收藏夹」（稍后在看）
//! 的 id 是 `9223372036854775900`，超出 i64 范围，所以必须按字符串处理。

use std::collections::{BTreeMap, HashSet};

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::SharedState;
use crate::http::DouyinClient;

/// 一页收藏夹的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldersPage {
    pub folders: Vec<CollectFolder>,
    /// 上游说还有下一页时的游标；`None` 表示到底了。
    pub next_cursor: Option<String>,
    pub need_login: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectFolder {
    pub id: String,
    pub name: String,
    pub cover: String,
}

/// 解析一页 `/collects/list/`。
///
/// `cursor` 是本页发出去的游标，用来判「上游有没有真的前进」。
pub fn folders_page(body: &Value, cursor: &str) -> Result<FoldersPage, String> {
    let code = body.get("status_code").and_then(|v| v.as_i64());
    match code {
        None => return Err("读取收藏夹：抖音响应缺少状态码".into()),
        Some(8) => {
            return Ok(FoldersPage {
                folders: Vec::new(),
                next_cursor: None,
                need_login: true,
            });
        }
        Some(0) => {}
        Some(other) => return Err(format!("读取收藏夹：抖音返回状态 {other}")),
    }
    let folders: Vec<CollectFolder> = body
        .get("collects_list")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let id = item.get("collects_id_str").and_then(|v| v.as_str()).unwrap_or("");
                    let name = item.get("collects_name").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() || name.is_empty() {
                        return None;
                    }
                    let cover = item
                        .get("collects_cover")
                        .and_then(|c| c.get("url_list"))
                        .and_then(|u| u.as_array())
                        .and_then(|u| u.first())
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    Some(CollectFolder {
                        id: id.to_string(),
                        name: name.to_string(),
                        cover,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let more = match body.get("has_more") {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    if !more {
        return Ok(FoldersPage {
            folders,
            next_cursor: None,
            need_login: false,
        });
    }
    let next = match body.get("cursor") {
        // 上游有时把 cursor 给成 JSON number（大整数会丢精度），统一按文本取。
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if next.is_empty() || next == cursor {
        return Err("读取收藏夹：抖音没有返回下一页".into());
    }
    Ok(FoldersPage {
        folders,
        next_cursor: Some(next),
        need_login: false,
    })
}

/// 新建接口的响应 → 收藏夹。`collects_info.collects_id_str` 为空就是失败。
///
/// 名字缺省时用调用方传进来的名字（参考实现同款：上游可能不回 name）。
pub fn created_folder(body: &Value, want_name: &str) -> Result<CollectFolder, String> {
    let code = body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = body.get("status_msg").and_then(|v| v.as_str()).unwrap_or("");
        return Err(format!("新建收藏夹失败（status_code={code}）{msg}").trim().to_string());
    }
    let folder = body.get("collects_info").cloned().unwrap_or_else(|| json!({}));
    let id = folder.get("collects_id_str").and_then(|v| v.as_str()).unwrap_or("");
    if id.is_empty() {
        return Err("抖音未返回新收藏夹的 ID".into());
    }
    let name = folder
        .get("collects_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(want_name);
    let cover = folder
        .get("collects_cover")
        .and_then(|c| c.get("url_list"))
        .and_then(|u| u.as_array())
        .and_then(|u| u.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(CollectFolder {
        id: id.to_string(),
        name: name.to_string(),
        cover,
    })
}

fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

fn need_login(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "need_login": true, "message": message.into() }))
        .into_response()
}

/// 拉全量收藏夹（最多 30 页，防御上游游标不前进的另一种形态）。
async fn list_all(client: &DouyinClient) -> Result<Vec<CollectFolder>, Response> {
    let mut out: Vec<CollectFolder> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cursor = "0".to_string();
    for _ in 0..30 {
        let mut params = BTreeMap::new();
        params.insert("cursor".into(), cursor.clone());
        params.insert("count".into(), "20".into());
        let headers = [(
            "Referer",
            "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
        )];
        let resp = match client
            .get("/aweme/v1/web/collects/list/", params, &headers, None, 1)
            .await
        {
            Ok(r) => r,
            Err(err) => return Err(fail(format!("读取收藏夹失败: {err}"))),
        };
        if resp.needs_auth_action() {
            if resp.need_login {
                return Err(need_login("请先登录后查看收藏夹"));
            }
            let message = if resp.need_verify {
                "需要完成滑块验证后才能读取收藏夹".to_string()
            } else {
                resp.message()
            };
            return Err(fail(message));
        }
        let page = match folders_page(&resp.body, &cursor) {
            Ok(p) => p,
            Err(err) => return Err(fail(err)),
        };
        if page.need_login {
            return Err(need_login("请先登录后查看收藏夹"));
        }
        for folder in page.folders {
            if seen.insert(folder.id.clone()) {
                out.push(folder);
            }
        }
        match page.next_cursor {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok(out)
}

/// 收藏夹列表。
async fn collect_folders(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        return need_login("请先登录后查看收藏夹");
    };
    match list_all(&client).await {
        Ok(folders) => ok(json!({
            "success": true,
            "folders": folders.iter().map(|f| json!({
                "id": f.id,
                "name": f.name,
                "cover": f.cover,
            })).collect::<Vec<_>>(),
            "count": folders.len(),
        })),
        Err(resp) => resp,
    }
}

/// 新建收藏夹：`{ "name": "...", "public": true|false }`。
async fn create_folder(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let name = payload
        .get("name")
        .or_else(|| payload.get("collects_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return fail("缺少收藏夹名称");
    }
    if name.chars().count() > 30 {
        return fail("收藏夹名称最长 30 个字");
    }
    let public = payload.get("public").and_then(|v| v.as_bool()).unwrap_or(true);
    match crate::page_proxy::collect_folder_create(&name, public).await {
        Ok(body) => match created_folder(&body, &name) {
            Ok(folder) => ok(json!({
                "success": true,
                "folder": { "id": folder.id, "name": folder.name, "cover": folder.cover },
            })),
            Err(err) => fail(err),
        },
        Err(err) => fail(err),
    }
}

/// 把作品移进收藏夹。
///
/// 请求体：`{ "aweme_id": "...", "targets": [{"id": "...", "name": "..."}, ...] }`。
///
/// ★ 语义照抄参考实现 `PutInCollectFolder(id, folder, selected)`：每勾一个收藏夹
/// 就发一个请求，而 **`move_collects_list` 是整份勾选**（重复 query 键，一个 id
/// 一个），不是单个目标。抖音网页的收藏夹选择器就是这么发的 —— 只发单个目标
/// 会把作品从其它已勾的收藏夹里挪走。
async fn move_to_folder(State(_state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .or_else(|| payload.get("awemeId"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if aweme_id.is_empty() {
        return fail("缺少 aweme_id");
    }
    let targets: Vec<(String, String)> = payload
        .get("targets")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(|v| v.as_str())?.trim().to_string();
                    if id.is_empty() {
                        return None;
                    }
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    Some((id, name))
                })
                .collect()
        })
        .unwrap_or_default();
    if targets.is_empty() {
        return fail("缺少 targets（要放进的收藏夹）");
    }
    let selection: Vec<String> = targets.iter().map(|(id, _)| id.clone()).collect();
    let mut moved = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for (folder_id, folder_name) in &targets {
        match crate::page_proxy::collect_folder_move(&aweme_id, folder_id, folder_name, &selection).await {
            Ok(body) => {
                let code = body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
                if code == 0 {
                    moved += 1;
                } else {
                    let msg = body.get("status_msg").and_then(|v| v.as_str()).unwrap_or("");
                    failures.push(format!("{folder_name}（status_code={code}）{msg}").trim().to_string());
                }
            }
            Err(err) => failures.push(format!("{folder_name}：{err}")),
        }
    }
    // 部分成功也要如实回报：前端按 `failed` 名单提示「已加入 N 个，X 未能加入」。
    ok(json!({
        "success": moved > 0 && failures.is_empty(),
        "moved": moved,
        "failed": failures,
        "aweme_id": aweme_id,
    }))
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/collect_folders", post(collect_folders))
        .route("/api/collect_folder/create", post(create_folder))
        .route("/api/collect_folder/move", post(move_to_folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(page: &FoldersPage) -> Vec<(&str, &str)> {
        page.folders
            .iter()
            .map(|f| (f.id.as_str(), f.name.as_str()))
            .collect()
    }

    /// 缺 status_code 是错误；8 是未登录；其它非零是错误 —— 三态必须分开。
    #[test]
    fn status_codes_mean_different_things() {
        assert!(folders_page(&json!({ "collects_list": [] }), "0").is_err());
        let page = folders_page(&json!({ "status_code": 8 }), "0").unwrap();
        assert!(page.need_login);
        assert!(page.folders.is_empty());
        assert!(folders_page(&json!({ "status_code": 7 }), "0").is_err());
    }

    /// 空 id / 空名字的条目丢；重复 id 由调用方去重（这里只验本页内容）。
    /// `has_more` 只认 1/true/"1"/"TRUE"，游标必须前进。
    #[test]
    fn paging_and_filtering() {
        let body = json!({
            "status_code": 0,
            "has_more": "true",
            "cursor": "20",
            "collects_list": [
                { "collects_id_str": "9223372036854775900", "collects_name": "稍后 & 再看" },
                { "collects_id_str": "", "collects_name": "没有 id" },
                { "collects_id_str": "42", "collects_name": "" },
                { "collects_id_str": "7", "collects_name": "旅行",
                  "collects_cover": { "url_list": ["https://example.org/c.jpg"] } },
            ],
        });
        let page = folders_page(&body, "0").unwrap();
        assert_eq!(ids(&page), vec![("9223372036854775900", "稍后 & 再看"), ("7", "旅行")]);
        assert_eq!(page.next_cursor.as_deref(), Some("20"));
        assert_eq!(page.folders[1].cover, "https://example.org/c.jpg");

        // 游标没前进 → 报错，别静默重试成死循环。
        let stuck = json!({ "status_code": 0, "has_more": 1, "cursor": "0", "collects_list": [] });
        assert!(folders_page(&stuck, "0").is_err());
        // has_more 是 0 / 缺省 / "false" 都算到底。
        for more in [json!(0), json!(false), json!("false"), Value::Null] {
            let body = json!({ "status_code": 0, "has_more": more, "cursor": "20", "collects_list": [] });
            assert!(folders_page(&body, "0").unwrap().next_cursor.is_none(), "{more}");
        }
    }

    /// 新建的三种失败形态 + 名字缺省回退。
    #[test]
    fn created_folder_reads_info() {
        let body = json!({
            "status_code": 0,
            "collects_info": { "collects_id_str": "123", "collects_name": "" }
        });
        let folder = created_folder(&body, "海边").unwrap();
        assert_eq!(folder.id, "123");
        assert_eq!(folder.name, "海边");
        assert!(created_folder(&json!({ "status_code": 0, "collects_info": {} }), "x").is_err());
        assert!(created_folder(&json!({ "status_code": 7 }), "x").is_err());
    }
}
