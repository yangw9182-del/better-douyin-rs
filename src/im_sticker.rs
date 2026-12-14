//! 私信表情目录：互动表情（骰子/猜拳等）、收藏表情、热门 GIF。
//!
//! 参考 `internal/dy/im_sticker.go` 与 `im_upload.go::Attachment`。三个 tab 走三个
//! 不同端点，但「目录里的一个表情 → 一条 `kind=5` 私信」的形状是同一套：
//!
//! | tab | 端点 | aweType |
//! |---|---|---|
//! | 互动表情 | `/aweme/v1/web/im/strategy/config` | 507 |
//! | 收藏表情 | `/aweme/v1/web/im/resource/list/aggregation/`（分页） | 501 |
//! | 热门 GIF | `/aweme/v1/web/im/resources/emoticon/trending` | 501 |
//!
//! 前两个端点要用**抖音 App 的 aid=1128**（web 的 6383 回空），热门 GIF 反而用
//! web 的 aid —— 参考实现在 `callWithLogin` 里就是按路径替换 aid 的。
//!
//! 互动表情（骰子/猜拳）特殊：它带一组 `static_url_list` 结果图，发送时要先随机
//! 选中其中一个当 `url`，否则对面看到的是空白骰子。这个随机**必须在服务端摇**，
//! 前端只负责展示。

use std::collections::BTreeMap;

use serde_json::{json, Value};

/// 目录 tab。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickerTab {
    Interactive,
    Favorites,
    Gifs,
}

impl StickerTab {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "interactive" | "互动" | "互动表情" => Some(Self::Interactive),
            "favorites" | "favorite" | "收藏" | "收藏表情" => Some(Self::Favorites),
            "gifs" | "gif" | "热门" | "热门gif" => Some(Self::Gifs),
            _ => None,
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Favorites => "favorites",
            Self::Gifs => "gifs",
        }
    }

    fn path(&self) -> &'static str {
        match self {
            Self::Interactive => "/aweme/v1/web/im/strategy/config",
            Self::Favorites => "/aweme/v1/web/im/resource/list/aggregation/",
            Self::Gifs => "/aweme/v1/web/im/resources/emoticon/trending",
        }
    }

    /// 这两个端点要 App 的 aid；热门 GIF 保持 web 的。
    fn app_aid(&self) -> bool {
        matches!(self, Self::Interactive | Self::Favorites)
    }
}

/// 目录里的一个表情（原始字段都保留，发送时要按原样回填）。
#[derive(Debug, Clone, PartialEq)]
pub struct Sticker {
    pub name: String,
    pub width: i64,
    pub height: i64,
    /// `url.uri`（收藏表情 / GIF 的 `url_list` 是预览地址）。
    uri: String,
    urls: Vec<String>,
    /// 互动表情的动图地址（`animate_url`）。
    animate_uri: String,
    animate_urls: Vec<String>,
    /// 收藏表情的资源 ID（数字或字符串都出现过）。
    id: Value,
    id_str: String,
    /// 热门 GIF 的单集 ID（字段名 `single_hey_can_id`）。
    gif_id: Value,
    package: Value,
    animate_type: String,
    resource_type: i64,
    /// 互动表情的结果图（骰子 1~6、猜拳三种）。
    outcomes: Vec<String>,
    tab: StickerTab,
}

/// `static_url` / `animate_url` 两种形状都要认：字符串（只有 uri）或对象。
fn parse_sticker_url(value: &Value) -> (String, Vec<String>) {
    match value {
        Value::String(text) => {
            let text = text.trim().to_string();
            let urls = if text.is_empty() {
                Vec::new()
            } else {
                vec![text.clone()]
            };
            (text, urls)
        }
        Value::Object(_) => {
            let uri = value
                .get("uri")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let urls = value
                .get("url_list")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (uri, urls)
        }
        _ => (String::new(), Vec::new()),
    }
}

fn value_or_zero(value: &Value) -> Value {
    match value {
        Value::Null => json!(0),
        _ => value.clone(),
    }
}

fn sticker_of(raw: &Value, tab: StickerTab) -> Option<Sticker> {
    // 目录里静图字段两种叫法都出现过：互动表情/消息体用 `static_url`，收藏/热门用
    // `url`。`to_json` 输出的是 `url`，所以回传对象也靠这个回落才能还原。
    let static_raw = raw
        .get("static_url")
        .or_else(|| raw.get("url"))
        .unwrap_or(&Value::Null);
    let (uri, urls) = parse_sticker_url(static_raw);
    let (animate_uri, animate_urls) =
        parse_sticker_url(raw.get("animate_url").unwrap_or(&Value::Null));
    let name = raw
        .get("display_name")
        // `to_json` 输出的键是 `name`，前端回传的对象走这条回落才不丢名字。
        .or_else(|| raw.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let outcomes = raw
        .get("static_url_list")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| item.get("static_url").and_then(|v| v.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| s.starts_with("https://"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let sticker = Sticker {
        name,
        width: raw.get("width").and_then(|v| v.as_i64()).unwrap_or(0),
        height: raw.get("height").and_then(|v| v.as_i64()).unwrap_or(0),
        uri,
        urls,
        animate_uri,
        animate_urls,
        id: raw.get("id").cloned().unwrap_or(Value::Null),
        id_str: raw
            .get("id_str")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        gif_id: raw.get("single_hey_can_id").cloned().unwrap_or(Value::Null),
        package: raw.get("origin_package_id").cloned().unwrap_or(Value::Null),
        animate_type: raw
            .get("animate_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        resource_type: raw.get("resource_type").and_then(|v| v.as_i64()).unwrap_or(0),
        outcomes,
        tab,
    };
    // 没有任何 https 预览地址的表情发出去是对面一片空白 —— 参考实现也是直接过滤。
    if sticker.preview().is_empty() {
        return None;
    }
    Some(sticker)
}

impl Sticker {
    /// 列表里显示的预览图：优先动图，其次静图；只认 https（`file://` 之类是失效表情）。
    pub fn preview(&self) -> String {
        for list in [&self.animate_urls, &self.urls] {
            if let Some(url) = list.iter().find(|u| u.starts_with("https://")) {
                return url.clone();
            }
        }
        String::new()
    }

    /// 对外形状（前端拿这个渲染列表，并在发送时原样回传）。
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "preview": self.preview(),
            "width": self.width,
            "height": self.height,
            "tab": self.tab.key(),
            "id": self.id,
            "id_str": self.id_str,
            "single_hey_can_id": self.gif_id,
            "origin_package_id": self.package,
            "animate_type": self.animate_type,
            "resource_type": self.resource_type,
            "url": { "uri": self.uri, "url_list": self.urls },
            "animate_url": { "uri": self.animate_uri, "url_list": self.animate_urls },
            "static_url_list": self.outcomes.iter().map(|u| json!({ "static_url": u })).collect::<Vec<_>>(),
        })
    }

    /// 从「前端回传的同一个对象」还原。只取白名单字段，形状由本地重建。
    pub fn from_json(raw: &Value, tab: StickerTab) -> Option<Sticker> {
        let mut value = sticker_of(raw, tab)?;
        // `static_url_list` 里的元素在 `to_json` 后是对象（`{"static_url": url}`），
        // 而 `sticker_of` 只认这种形状 —— 这里不用再补。
        value.tab = tab;
        Some(value)
    }

    /// 发送时正文里要带的表情提示文字。
    pub fn sent_text(&self) -> String {
        let text = format!("[表情] {}", self.name);
        text.trim().to_string()
    }

    /// 组成 `kind=5` 私信的正文（参考 `DMSticker.message`）。
    ///
    /// 互动表情每次发送都要**重新随机**一个结果图；`animate_url` 的 id 用表情自己的
    /// id（去掉引号），`potential_static_url_list` 则是全部可能结果。
    pub fn message(&self) -> Value {
        let (id, awe) = match self.tab {
            StickerTab::Favorites => {
                // 参考实现只在 `id` 为空/null **且** `id_str` 非空时才回落到字符串 ID。
                let id = if self.id.is_null() {
                    if self.id_str.is_empty() {
                        Value::Null
                    } else {
                        json!(self.id_str)
                    }
                } else {
                    self.id.clone()
                };
                (id, 501)
            }
            StickerTab::Gifs => (self.gif_id.clone(), 501),
            StickerTab::Interactive => (self.id.clone(), 507),
        };
        let (mut uri, mut urls) = if self.animate_urls.is_empty() {
            (self.uri.clone(), self.urls.clone())
        } else {
            (self.animate_uri.clone(), self.animate_urls.clone())
        };
        // 互动表情的 `url.uri` 必须取**静图**的 uri（参考实现 `u.URI = s.Static.URI`）：
        // 它的 `animate_url` 只是展示用的滚动动图，服务端按 uri 归档结果图。
        if self.tab == StickerTab::Interactive {
            uri = self.uri.clone();
        }
        let mut body = json!({
            "display_name": self.name,
            "height": self.height,
            "width": self.width,
            "image_id": value_or_zero(&id),
            "image_type": self.animate_type,
            "package_id": value_or_zero(&self.package),
            "show_notice": false,
            "resource_type": self.resource_type,
            "updateConversationTime": true,
            "createdAt": 0,
            "is_card": false,
            "msgHint": "",
            "aweType": awe,
        });
        if !self.outcomes.is_empty() && self.tab == StickerTab::Interactive {
            let link = |id: &str, kind: &str, list: &[String]| {
                json!({
                    "id": id,
                    "static_type": kind,
                    // `uri` 留空串而不是省略：参考实现走 `stickerURL` 序列化，
                    // 字段一直在，服务端解析代码按固定形状读。
                    "static_url": { "uri": "", "url_list": list },
                })
            };
            let options = self
                .outcomes
                .iter()
                .map(|url| link("0", "png", std::slice::from_ref(url)))
                .collect::<Vec<_>>();
            let own_id = match &id {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                // 参考实现是 `strings.Trim(string(zero(id)), `"`)` —— 没有 id 时给 "0"，
                // 不是空串。
                _ => "0".to_string(),
            };
            if let Some(object) = body.as_object_mut() {
                object.insert("potential_static_url_list".into(), json!(options));
                object.insert(
                    "animate_url".into(),
                    // 注意用**动图**列表（没有动图时就是静图，和 `url` 同源），
                    // 不是固定的 `animate_urls`。
                    link(&own_id, "webp", &urls),
                );
                object.insert("package_id".into(), json!(339757));
                object.insert("sticker_type".into(), json!(12));
                object.insert("emoji_type".into(), json!("lite_emoji"));
                object.insert("emoji_from".into(), json!("little"));
                object.insert("enter_method".into(), json!("select"));
            }
            // 摇一次结果。`rand` 已在依赖里（`im.rs::random_u64` 用同一处）。
            let pick = (rand::random::<u32>() as usize) % self.outcomes.len();
            uri = String::new();
            urls = vec![self.outcomes[pick].clone()];
        }
        if let Some(object) = body.as_object_mut() {
            object.insert("url".into(), json!({ "uri": uri, "url_list": urls }));
        }
        body
    }
}

/// 解析目录响应（纯函数，便于用固定响应做单测）。
///
/// 三个 tab 的外层结构完全不同，但都归到同一种「数组里的表情对象」。
///
/// 返回 `(保留的表情, 下一页游标, 原始条数)`。原始条数是过滤前的数量：收藏表情
/// 首页原始空列表是正常（新账号没收藏），原始有货却全被过滤则是异常。
///
/// 返回 `None` 只有一种情况：收藏表情的响应里**没有** `custom_sticker_page_list`
/// （参考实现 `r.Page == nil` 直接报错）—— 那通常是登录态或参数不对，不能当成
/// 「这个账号没有收藏」静默返回空列表。
pub fn parse_catalog(
    body: &Value,
    tab: StickerTab,
    cursor: i64,
) -> Option<(Vec<Sticker>, i64, usize)> {
    let mut out = Vec::new();
    let mut next = 0i64;
    let mut raw_count = 0usize;
    match tab {
        StickerTab::Interactive => {
            let trees = body
                .get("decision_trees")
                .and_then(|v| v.get("interactive_resources"));
            let default_name = trees
                .and_then(|v| v.get("default_config_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let chosen = trees
                .and_then(|v| v.get("root"))
                .map(selected_node)
                .unwrap_or_default();
            let configs = body.get("interactive_resource_config");
            let pick = if !chosen.is_empty() {
                chosen
            } else {
                default_name
            };
            let mut items = configs
                .and_then(|v| v.get(&pick))
                .and_then(|v| v.get("interactive_resources"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            // 决策树没选出名字、但只有一份配置时，用它兜底（参考实现同款）。
            if items.is_empty() {
                if let Some(map) = configs.and_then(|v| v.as_object()) {
                    if map.len() == 1 {
                        items = map
                            .values()
                            .next()
                            .and_then(|v| v.get("interactive_resources"))
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                    }
                }
            }
            raw_count = items.len();
            out.extend(items.iter().filter_map(|raw| sticker_of(raw, tab)));
        }
        StickerTab::Gifs => {
            if let Some(list) = body
                .get("emoticon_data")
                .and_then(|v| v.get("stickers"))
                .and_then(|v| v.as_array())
            {
                raw_count = list.len();
                out.extend(list.iter().filter_map(|raw| sticker_of(raw, tab)));
            }
        }
        StickerTab::Favorites => {
            // 参考实现：`custom_sticker_page_list` 整个缺失就报错（多半登录/参数不对），
            // 而不是当成「没有收藏」。
            let page = body.get("custom_sticker_page_list")?;
            if let Some(rows) = page.get("resources").and_then(|v| v.as_array()) {
                for row in rows {
                    if let Some(list) = row.get("stickers").and_then(|v| v.as_array()) {
                        raw_count += list.len();
                        out.extend(list.iter().filter_map(|raw| sticker_of(raw, tab)));
                    }
                }
            }
            let done = page
                .get("is_completed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let next_cursor = page
                .get("next_cursor")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            // 游标必须**严格前进**才继续翻页，否则服务端回同一个游标会死循环。
            if !done && next_cursor > cursor {
                next = next_cursor;
            }
        }
    }
    Some((out, next, raw_count))
}

/// 决策树里挑出「当前生效的配置名」。
///
/// 规则照抄参考实现：`node_attribute == "default"`，或命中节点且 `node_value == "true"`；
/// 满足就往下找子节点，都没有就用自己的 `config_name`。空名字表示这一支没命中。
fn selected_node(node: &Value) -> String {
    let attribute = node
        .get("node_attribute")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let node_type = node.get("node_type").and_then(|v| v.as_str()).unwrap_or("");
    let value = node.get("node_value").and_then(|v| v.as_str()).unwrap_or("");
    if attribute != "default" && !(node_type == "hit_node" && value == "true") {
        return String::new();
    }
    if let Some(children) = node.get("sub_node").and_then(|v| v.as_array()) {
        for child in children {
            let name = selected_node(child);
            if !name.is_empty() {
                return name;
            }
        }
    }
    node.get("config_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 拉一个 tab 的目录。`cursor` 只对收藏表情有意义。
///
/// 返回 `{tab, stickers, next_cursor}`。
///
/// 空结果分两种，和参考实现同口径：
///   · 收藏表情首页**原始列表就是空** → 正常（新账号没收藏），返回空列表；
///   · 原始列表有东西但全被过滤（都是失效地址）、或者别的 tab 空 → 报
///     「暂时加载不到表情」，别让用户对着一个空面板以为功能坏了。
pub async fn catalog(
    client: &crate::http::DouyinClient,
    tab: StickerTab,
    cursor: i64,
) -> anyhow::Result<Value> {
    let mut params = BTreeMap::new();
    match tab {
        StickerTab::Interactive => {
            params.insert("app_id".into(), "1128".into());
            params.insert("scenes".into(), "[\"interactive_resources\"]".into());
        }
        StickerTab::Gifs => {
            params.insert("cursor".into(), "0".into());
            params.insert("count".into(), "50".into());
            params.insert("groupId".into(), "1".into());
        }
        StickerTab::Favorites => {
            params.insert("app_id".into(), "1128".into());
            params.insert("scenes".into(), "CUSTOM_STICKER_PAGE".into());
            params.insert("custom_cursor".into(), cursor.max(0).to_string());
            params.insert("custom_limit".into(), "50".into());
            params.insert("source".into(), "CUSTOM_STICKER_PAGE".into());
        }
    }
    if tab.app_aid() {
        // 覆盖 `common_params` 里的 aid=6383：这两个端点只认 App 的 1128。
        params.insert("aid".into(), "1128".into());
    }
    let body = crate::im::get_json_with_params(client, tab.path(), params).await?;
    let (stickers, next, raw_count) = parse_catalog(&body, tab, cursor)
        .ok_or_else(|| anyhow::anyhow!("暂时加载不到表情"))?;
    let empty_ok = tab == StickerTab::Favorites && raw_count == 0;
    if stickers.is_empty() && !empty_ok {
        anyhow::bail!("暂时加载不到表情");
    }
    Ok(json!({
        "tab": tab.key(),
        "stickers": stickers.iter().map(Sticker::to_json).collect::<Vec<_>>(),
        "count": stickers.len(),
        "next_cursor": next,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 收藏表情：字符串形式的 `static_url` 也要认（参考实现有专门的 UnmarshalJSON）。
    #[test]
    fn parse_sticker_url_accepts_bare_string_and_object() {
        assert_eq!(
            parse_sticker_url(&json!("https://cdn/x.png")),
            ("https://cdn/x.png".to_string(), vec!["https://cdn/x.png".to_string()])
        );
        let (uri, urls) = parse_sticker_url(&json!({
            "uri": "joker/object-id", "url_list": ["https://cdn/a.gif", ""]
        }));
        assert_eq!(uri, "joker/object-id");
        assert_eq!(urls, vec!["https://cdn/a.gif".to_string()]);
        assert_eq!(parse_sticker_url(&Value::Null), (String::new(), Vec::new()));
    }

    /// 收藏表情目录：分页游标只在「还有下一页」时给出，且必须严格前进。
    #[test]
    fn favorites_catalog_pages_with_cursor() {
        let body = json!({
            "custom_sticker_page_list": {
                "is_completed": false,
                "next_cursor": 50,
                "resources": [
                    { "stickers": [
                        { "display_name": "猫", "width": 240, "height": 160,
                          "url": { "uri": "joker/1", "url_list": ["https://cdn/cat.gif"] } }
                    ] }
                ]
            }
        });
        let (list, next, raw) = parse_catalog(&body, StickerTab::Favorites, 0).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(raw, 1);
        assert_eq!(next, 50);
        let out = list[0].to_json();
        assert_eq!(out["name"], "猫");
        assert_eq!(out["preview"], "https://cdn/cat.gif");
        assert_eq!(out["width"], 240);

        let done = json!({ "custom_sticker_page_list": { "is_completed": true, "next_cursor": 50, "resources": [] } });
        let (list, next, raw) = parse_catalog(&done, StickerTab::Favorites, 0).unwrap();
        assert!(list.is_empty());
        assert_eq!(raw, 0, "首页空列表 = 新账号没收藏，正常");
        assert_eq!(next, 0, "is_completed 时不能继续翻页");

        // 游标没前进（服务端回同一个值）时必须停，否则前端会死循环翻页。
        let stuck = json!({ "custom_sticker_page_list": { "is_completed": false, "next_cursor": 50, "resources": [] } });
        let (_, next, _) = parse_catalog(&stuck, StickerTab::Favorites, 50).unwrap();
        assert_eq!(next, 0, "游标未严格前进时不能继续");

        // 整个 `custom_sticker_page_list` 缺失 = 登录态/参数不对，要报错而不是空列表。
        assert!(
            parse_catalog(&json!({ "status_code": 8 }), StickerTab::Favorites, 0).is_none(),
            "缺 custom_sticker_page_list 必须返回 None"
        );
    }

    /// 失效表情（只有 `file://` 地址）必须被过滤掉，否则列表里是一个破图。
    #[test]
    fn invalid_stickers_are_dropped() {
        let body = json!({
            "emoticon_data": { "stickers": [
                { "display_name": "坏", "url": { "url_list": ["file:///var/sticker.png"] } },
                { "display_name": "好", "url": { "url_list": ["https://cdn/ok.webp"] } }
            ] }
        });
        let (list, _, raw) = parse_catalog(&body, StickerTab::Gifs, 0).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(raw, 2, "原始条数是过滤前的");
        assert_eq!(list[0].name, "好");
    }

    /// 互动表情：按决策树选配置，选不出来且只有一份配置时兜底。
    #[test]
    fn interactive_catalog_follows_decision_tree() {
        let body = json!({
            "decision_trees": { "interactive_resources": {
                "default_config_name": "cfg_b",
                "root": { "node_attribute": "default", "sub_node": [
                    { "node_attribute": "other", "config_name": "cfg_a" },
                    { "node_type": "hit_node", "node_value": "true", "config_name": "cfg_b" }
                ] }
            } },
            "interactive_resource_config": {
                "cfg_a": { "interactive_resources": [ { "display_name": "A", "static_url": "https://cdn/a.png" } ] },
                "cfg_b": { "interactive_resources": [ { "display_name": "骰子", "static_url": "https://cdn/dice.png",
                    "static_url_list": [ {"static_url": "https://cdn/1.png"}, {"static_url": "https://cdn/6.png"} ] } ] }
            }
        });
        let (list, _, _) = parse_catalog(&body, StickerTab::Interactive, 0).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "骰子");

        // 决策树完全没命中 → 用 default_config_name。
        let only_default = json!({
            "decision_trees": { "interactive_resources": { "default_config_name": "cfg_a", "root": {} } },
            "interactive_resource_config": {
                "cfg_a": { "interactive_resources": [ { "display_name": "A", "static_url": "https://cdn/a.png" } ] }
            }
        });
        let (list, _, _) = parse_catalog(&only_default, StickerTab::Interactive, 0).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "A");
    }

    /// 收藏表情发送：aweType 501，`image_id` 空时用 `id_str`，`url` 带 uri。
    #[test]
    fn favorite_message_shape() {
        let sticker = Sticker {
            name: "猫".into(),
            width: 240,
            height: 160,
            uri: "joker/1".into(),
            urls: vec!["https://cdn/cat.gif".into()],
            animate_uri: String::new(),
            animate_urls: vec![],
            id: Value::Null,
            id_str: "123".into(),
            gif_id: Value::Null,
            package: Value::Null,
            animate_type: "gif".into(),
            resource_type: 1,
            outcomes: vec![],
            tab: StickerTab::Favorites,
        };
        let body = sticker.message();
        assert_eq!(body["aweType"], 501);
        assert_eq!(body["image_id"], "123");
        assert_eq!(body["package_id"], 0, "没有 package 要补 0 而不是 null");
        assert_eq!(body["url"]["uri"], "joker/1");
        assert_eq!(body["url"]["url_list"][0], "https://cdn/cat.gif");
        assert_eq!(sticker.sent_text(), "[表情] 猫");

        // id 与 id_str 都没有时，参考实现给 `image_id: 0`（`zero()`），不是 null。
        let nameless_id = Sticker {
            id: Value::Null,
            id_str: String::new(),
            ..sticker.clone()
        };
        assert_eq!(nameless_id.message()["image_id"], 0);
    }

    /// 互动表情发送：aweType 507，url 换成**随机结果图**，并带 339757 那套字段。
    #[test]
    fn interactive_message_picks_an_outcome() {
        let sticker = Sticker {
            name: "骰子".into(),
            width: 200,
            height: 200,
            uri: "still/uri".into(),
            urls: vec!["https://cdn/still.png".into()],
            animate_uri: String::new(),
            animate_urls: vec!["https://cdn/roll.webp".into()],
            id: json!(42),
            id_str: String::new(),
            gif_id: Value::Null,
            package: json!(7),
            animate_type: "webp".into(),
            resource_type: 2,
            outcomes: vec!["https://cdn/1.png".into(), "https://cdn/6.png".into()],
            tab: StickerTab::Interactive,
        };
        let body = sticker.message();
        assert_eq!(body["aweType"], 507);
        assert_eq!(body["package_id"], 339757);
        assert_eq!(body["sticker_type"], 12);
        assert_eq!(body["emoji_type"], "lite_emoji");
        let picked = body["url"]["url_list"][0].as_str().unwrap();
        assert!(
            picked == "https://cdn/1.png" || picked == "https://cdn/6.png",
            "url 必须是某个结果图：{picked}"
        );
        assert_eq!(
            body["potential_static_url_list"].as_array().unwrap().len(),
            2
        );
        assert_eq!(body["animate_url"]["id"], "42");
        assert_eq!(body["animate_url"]["static_type"], "webp");
        assert_eq!(
            body["animate_url"]["static_url"]["url_list"][0],
            "https://cdn/roll.webp",
            "animate_url 要带动图地址（不是空）"
        );

        // 目录对象回传给发送接口后，结果图列表不能丢，否则骰子永远摇不出点数。
        let back = Sticker::from_json(&sticker.to_json(), StickerTab::Interactive).unwrap();
        assert_eq!(back.outcomes.len(), 2);
        assert_eq!(back.message()["url"]["uri"], "", "互动表情的结果图没有 uri");
        assert_eq!(back.message()["potential_static_url_list"].as_array().unwrap().len(), 2);
    }

    /// 前端回传的对象要能还原成同一个表情（发送路径靠它重建正文）。
    #[test]
    fn round_trip_through_to_json() {
        let body = json!({
            "custom_sticker_page_list": { "resources": [ { "stickers": [
                { "display_name": "猫", "width": 240, "height": 160,
                  "url": { "uri": "joker/1", "url_list": ["https://cdn/cat.gif"] } }
            ] } ] }
        });
        let (list, _, _) = parse_catalog(&body, StickerTab::Favorites, 0).unwrap();
        let json = list[0].to_json();
        let back = Sticker::from_json(&json, StickerTab::Favorites).unwrap();
        assert_eq!(back.message()["url"]["url_list"][0], "https://cdn/cat.gif");
    }

    /// 发送路径必须能从 `to_json` 往返三次还不变形（前端每次发送都是「目录对象
    /// 原样回传」，所以丢一个字段就是永久丢）。
    #[test]
    fn round_trip_preserves_ids_and_outcomes() {
        let body = json!({
            "custom_sticker_page_list": { "resources": [ { "stickers": [
                { "display_name": "猫", "width": 240, "height": 160, "id": 99,
                  "origin_package_id": 7, "animate_type": "gif", "resource_type": 3,
                  "url": { "uri": "joker/1", "url_list": ["https://cdn/cat.gif"] } }
            ] } ] }
        });
        let (list, _, _) = parse_catalog(&body, StickerTab::Favorites, 0).unwrap();
        let mut value = list[0].to_json();
        for round in 0..3 {
            let back = Sticker::from_json(&value, StickerTab::Favorites)
                .unwrap_or_else(|| panic!("第 {round} 轮还原失败"));
            let again = back.to_json();
            assert_eq!(again, value, "第 {round} 轮往返后对象变了");
            assert_eq!(again["id"], 99);
            assert_eq!(again["origin_package_id"], 7);
            assert_eq!(again["resource_type"], 3);
            value = again;
        }
        assert_eq!(value["url"]["uri"], "joker/1", "uri 不能丢，发送要靠它归档");
    }
}
