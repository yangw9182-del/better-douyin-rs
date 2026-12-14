//! 评论正文里可点的片段（参考项目 `internal/dy/comment_links.go`）。
//!
//! 和文案 `desc_links` 不同，评论的链接**主要来自上游 `text_extra[]`**，只有
//! 裸 URL 才靠扫文本补出来。`text_extra` 里每条 `{start, end, type, sec_uid,
//! search_text, search_query_id, link}` 的 `start`/`end` 是 **UTF-16 码元**偏移
//! （和 `desc` 的 `text_extra` 同口径），所以第一件事是建「码元 → UTF-8 字节」
//! 表；查不到字符边界的区间（落在代理对中间、越界）直接丢。
//!
//! 四种链接，判定顺序就是参考实现的 `switch` 顺序（先命中先算）：
//! 1. `type==0` + 有 `sec_uid` + 文本以 `@` 开头 → **@某人**；
//! 2. `type==16` + `link` 是合法群邀请 → **群聊邀请**（Target 保留原始链接，
//!    进群表单由 [`invite_form`] 现算）；
//! 3. `link` 是 http(s) 网页 → **普通链接**（这里涵盖 `type==8` 的站内文章，
//!    参考实现没有为它单开分支）；
//! 4. `type==5` + 有搜索词 → **搜索**。上游有些搜索链接只给 `search_query_id`
//!    不给 `search_text`，这时把被链接的那几个字本身当搜索词（参考实现同款）。
//!
//! 其余（`javascript:`、越界、`@` 后没有 sec_uid 的纯文本 mention）一律跳过。
//!
//! 第二段：拿正则 `(?i)https?://[^\s\p{Z}<>"“”‘’。，！？、；：（）《》「」]+`
//! 扫出文本里的裸 URL，去掉尾随的 `.,!?;:)]}`，再要求它真是 http(s) 且没有
//! userinfo；**和已有结构化链接重叠的不要**（`text_extra` 已经圈走了那段）。
//! 我们不加 `regex` 依赖，手写等价的扫描（`is_url_stop` 就是那个字符类的补集）。
//!
//! 最后按 `start` 稳定排序，顺序丢重叠项——和 `desc_links` 相同的收尾。

use serde_json::{Value, json};

/// 链接种类（与参考实现 `CommentLinkKind` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Mention,
    Url,
    GroupInvite,
    Search,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::Mention => "mention",
            LinkKind::Url => "url",
            LinkKind::GroupInvite => "group_invite",
            LinkKind::Search => "search",
        }
    }
}

/// `start`/`end` 是 [`str`] 里的 **UTF-8 字节**下标（可以直接切片）。
///
/// 参考实现也是字节；前端要的是 UTF-16 码元，[`links_json`] 会一并给出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLink {
    pub start: usize,
    pub end: usize,
    pub kind: LinkKind,
    pub target: String,
}

/// 码元位置 → 字节位置。落在代理对后半的槽位填 `usize::MAX`（不是字符边界）。
fn utf16_table(text: &str) -> Vec<usize> {
    let mut table = Vec::with_capacity(text.len() + 1);
    for (byte, ch) in text.char_indices() {
        table.push(byte);
        if ch.len_utf16() > 1 {
            table.push(usize::MAX);
        }
    }
    table.push(text.len());
    table
}

fn int_field(value: &Value, key: &str) -> Option<i64> {
    let v = value.get(key)?;
    v.as_i64()
        .or_else(|| v.as_u64().map(|n| n as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

/// Go 的 `strings.TrimSpace`（这里只用在链接文本上，语义一致）。
fn trim_space(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace())
}

/// 参考的 `webURL`：http(s)、有 host、没有 userinfo。
fn web_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
}

/// 群聊邀请链接 → 进群预览/加群用的表单字段。
///
/// 只认 `aweme://im/group_invite_dialog`，且 `cid` / `ticket` / `secret_type`
/// 三个都要有值——缺一个就不是能用的邀请。`ext` 是抖音自己要求的 JSON：
/// `{"group_reserve_v2_ab":"2","join_source":<source_type>}`（serde_json 的 Map
/// 默认按 key 排序，和 Go 的 map 序列化顺序一致）。
pub fn invite_form(raw: &str) -> Option<Vec<(String, String)>> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "aweme"
        || url.host_str() != Some("im")
        || url.path() != "/group_invite_dialog"
    {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let mut cid = String::new();
    let mut ticket = String::new();
    let mut secret_type = String::new();
    let mut source_type = String::new();
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "cid" => cid = v.into_owned(),
            "ticket" => ticket = v.into_owned(),
            "secret_type" => secret_type = v.into_owned(),
            "source_type" => source_type = v.into_owned(),
            _ => {}
        }
    }
    if cid.is_empty() || ticket.is_empty() || secret_type.is_empty() {
        return None;
    }
    let ext = json!({ "group_reserve_v2_ab": "2", "join_source": source_type }).to_string();
    Some(vec![
        ("enter_from".into(), "comment_group_link".into()),
        ("enter_method".into(), "default_enter_method".into()),
        ("ext".into(), ext),
        ("group_id".into(), cid),
        ("secret".into(), ticket),
        ("secret_type".into(), secret_type),
    ])
}

/// 扫文本时的停字符（参考正则里 `[^\s\p{Z}<>"“”‘’。，！？、；：（）《》「」]` 的补集）。
fn is_url_stop(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '。'
                | '，'
                | '！'
                | '？'
                | '、'
                | '；'
                | '：'
                | '（'
                | '）'
                | '《'
                | '》'
                | '「'
                | '」'
        )
}

/// 裸 URL 收尾时去掉的字符（参考 `strings.TrimRight(..., ".,!?;:)]}")`）。
fn is_url_tail(ch: char) -> bool {
    matches!(ch, '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}')
}

/// 从 `text_extra[]` 圈出结构化链接，再补扫裸 URL，排序去重叠。
pub fn links_of(text: &str, extras: &[Value]) -> Vec<CommentLink> {
    if text.is_empty() {
        return Vec::new();
    }
    let table = utf16_table(text);
    let mut links: Vec<CommentLink> = Vec::new();

    for extra in extras {
        let (Some(start_u16), Some(end_u16)) = (int_field(extra, "start"), int_field(extra, "end"))
        else {
            continue;
        };
        if start_u16 < 0 || end_u16 <= start_u16 || end_u16 as u64 >= table.len() as u64 {
            continue;
        }
        let (start, end) = (table[start_u16 as usize], table[end_u16 as usize]);
        if start == usize::MAX || end == usize::MAX || end <= start {
            continue;
        }
        let link_text = &text[start..end];
        let mut search = extra
            .get("search_text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if search.is_empty()
            && extra
                .get("search_query_id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
        {
            search = trim_space(link_text).to_string();
        }
        let extra_type = int_field(extra, "type").unwrap_or(0);
        let sec_uid = extra.get("sec_uid").and_then(|v| v.as_str()).unwrap_or("");
        let raw_link = extra.get("link").and_then(|v| v.as_str()).unwrap_or("");

        let kind = if extra_type == 0 && !sec_uid.is_empty() && link_text.starts_with('@') {
            LinkKind::Mention
        } else if extra_type == 16 && invite_form(raw_link).is_some() {
            LinkKind::GroupInvite
        } else if web_url(raw_link) {
            LinkKind::Url
        } else if extra_type == 5 && !search.is_empty() {
            LinkKind::Search
        } else {
            continue;
        };
        let target = match kind {
            LinkKind::Mention => sec_uid.to_string(),
            LinkKind::GroupInvite | LinkKind::Url => raw_link.to_string(),
            LinkKind::Search => search,
        };
        links.push(CommentLink {
            start,
            end,
            kind,
            target,
        });
    }

    // 结构化链接先拷一份：下面要在 `links` 上追加，边读边写借不过去。
    let structured = links.clone();
    scan_bare_urls(text, &structured, &mut links);

    links.sort_by_key(|l| l.start);
    let mut out: Vec<CommentLink> = Vec::with_capacity(links.len());
    let mut covered = 0usize;
    for link in links {
        if link.start < covered {
            continue;
        }
        covered = link.end;
        out.push(link);
    }
    out
}

/// 补扫裸 URL（参考正则的等价实现）。
fn scan_bare_urls(text: &str, structured: &[CommentLink], out: &mut Vec<CommentLink>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let tail = &bytes[i..];
        let at_http = tail.len() >= 7 && tail[..7].eq_ignore_ascii_case(b"http://");
        let at_https = tail.len() >= 8 && tail[..8].eq_ignore_ascii_case(b"https://");
        if !at_http && !at_https {
            i += text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            continue;
        }
        // 整条吃到一个停字符为止；URL 本身可能以标点结尾（`a。`），留给后面 trim。
        let mut end = i;
        for (off, ch) in text[i..].char_indices() {
            if is_url_stop(ch) {
                break;
            }
            end = i + off + ch.len_utf8();
        }
        let raw = &text[i..end];
        let target = raw.trim_end_matches(is_url_tail);
        if !target.is_empty() {
            let target_end = i + target.len();
            let overlaps = structured.iter().any(|l| i < l.end && l.start < target_end);
            if web_url(target) && !overlaps {
                out.push(CommentLink {
                    start: i,
                    end: target_end,
                    kind: LinkKind::Url,
                    target: target.to_string(),
                });
            }
        }
        i = end.max(i + 1);
    }
}

/// 给前端的形态：字节偏移 + UTF-16 码元偏移 + 文本。
///
/// 前端 `slice()` 要的是码元，所以两边都带上（`desc_links` 同一个套路）。
pub fn links_json(text: &str, extras: &[Value]) -> Value {
    // 这里要**字节 → 码元**，与 [`utf16_table`]（码元 → 字节）方向相反，
    // 所以单独建一份；只填字符边界，其余 `usize::MAX`。
    let mut u16_at = vec![usize::MAX; text.len() + 1];
    let mut u16 = 0usize;
    for (byte, ch) in text.char_indices() {
        u16_at[byte] = u16;
        u16 += ch.len_utf16();
    }
    u16_at[text.len()] = u16;
    let items: Vec<Value> = links_of(text, extras)
        .into_iter()
        .map(|link| {
            json!({
                "kind": link.kind.as_str(),
                "start": u16_at[link.start],
                "end": u16_at[link.end],
                "byte_start": link.start,
                "byte_end": link.end,
                "text": &text[link.start..link.end],
                "target": link.target,
            })
        })
        .collect();
    Value::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(text: &str, links: &[CommentLink]) -> Vec<String> {
        links
            .iter()
            .map(|l| text[l.start..l.end].to_string())
            .collect()
    }

    /// 参考 `TestCommentLinksUseUTF16AndPreservePlainText`：代理对中间、越界、
    /// `javascript:` 全要丢，裸 URL 要补上，群邀请要能算出进群表单。
    #[test]
    fn uses_utf16_offsets_and_keeps_plain_url() {
        let text = "👋@阿🧈 看这里， https://example.org/a。 [群聊] 车友群";
        let extras = vec![
            json!({"start": 2, "end": 6, "type": 0, "sec_uid": "sec-test"}),
            json!({"start": 7, "end": 10, "type": 8, "link": "https://example.org/article"}),
            json!({"start": 1, "end": 2, "type": 0, "sec_uid": "inside-a-surrogate"}),
            json!({"start": 1, "end": 999, "type": 5, "search_text": "bad range"}),
            json!({"start": 33, "end": 35, "type": 8, "link": "javascript:alert(1)"}),
            json!({"start": 35, "end": 43, "type": 16,
                   "link": "aweme://im/group_invite_dialog?cid=123&ticket=fixture%2Bticket&secret_type=38&source_type=47"}),
        ];
        let links = links_of(text, &extras);
        assert_eq!(
            labels(text, &links),
            vec!["@阿🧈", "看这里", "https://example.org/a", "[群聊] 车友群"]
        );
        let kinds: Vec<LinkKind> = links.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LinkKind::Mention,
                LinkKind::Url,
                LinkKind::Url,
                LinkKind::GroupInvite
            ]
        );
        let form = invite_form(&links[3].target).expect("invite form");
        let field = |k: &str| {
            form.iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        };
        assert_eq!(field("group_id"), "123");
        assert_eq!(field("secret"), "fixture+ticket");
        assert_eq!(
            field("ext"),
            r#"{"group_reserve_v2_ab":"2","join_source":"47"}"#
        );
    }

    /// 参考 `TestCommentSearchLinks`：只给 `search_query_id` 的搜索链接用
    /// 被链接文字当搜索词；`type==0` 但没 `sec_uid`、没有 `type` 的都要丢。
    #[test]
    fn search_links_fall_back_to_linked_text() {
        let text = "🧈哈哈突然看到麟西老师 和 荒野求生 还有@某人";
        let extras = vec![
            json!({"start": 8, "end": 12, "type": 5, "search_text": "麟西老师", "search_query_id": "7302383326608905482"}),
            json!({"start": 15, "end": 19, "type": 5, "search_query_id": "6747715638069826823"}),
            json!({"start": 22, "end": 25, "type": 0, "search_query_id": "1"}),
            json!({"start": 2, "end": 4, "type": 5}),
        ];
        let links = links_of(text, &extras);
        let got: Vec<String> = links
            .iter()
            .map(|l| format!("{}:{}→{}", l.kind.as_str(), &text[l.start..l.end], l.target))
            .collect();
        assert_eq!(
            got,
            vec!["search:麟西老师→麟西老师", "search:荒野求生→荒野求生"]
        );
    }

    /// 前端契约：码元与字节两套偏移都要给，且指向同一段文本。
    #[test]
    fn json_exposes_utf16_and_byte_offsets() {
        let text = "👍 #风景 很好";
        let extras = vec![json!({"start": 3, "end": 6, "type": 5, "search_text": "风景"})];
        let links = links_json(text, &extras);
        let arr = links.as_array().expect("array");
        assert_eq!(arr.len(), 1);
        let link = &arr[0];
        assert_eq!(link["kind"], "search");
        assert_eq!(link["text"], "#风景");
        assert_eq!(link["target"], "风景");
        let (bs, be) = (
            link["byte_start"].as_u64().unwrap() as usize,
            link["byte_end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&text[bs..be], "#风景");
        let s = link["start"].as_u64().unwrap() as usize;
        let e = link["end"].as_u64().unwrap() as usize;
        assert_eq!((s, e), (3, 6));
    }

    /// 没有 `text_extra` 时只扫裸 URL；邮箱和 `javascript:` 不算链接。
    #[test]
    fn bare_urls_only_without_structured_links() {
        let text = "看 https://a.example/x?q=1 和 mailto:a@b.com";
        let links = links_of(text, &[]);
        assert_eq!(labels(text, &links), vec!["https://a.example/x?q=1"]);
        assert!(links_of("", &[]).is_empty());
        assert!(links_of("纯文本没有链接", &[]).is_empty());
        assert!(invite_form("aweme://im/group_invite_dialog?cid=1").is_none());
    }
}
