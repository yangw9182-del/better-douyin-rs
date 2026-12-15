//! 评论里的 @某人：把草稿文本里的 `@昵称` 解析成抖音的 `text_extra`。
//!
//! 参考项目 `internal/dy/comment_publish.go`（`resolvePublishMentions` /
//! `encodePublishTextExtra` / `CommentMentionLinks`）。
//!
//! ★ 为什么必须由后端算：`text_extra` 的 `start`/`end` 是 **UTF-16 码元偏移**，
//! 而昵称里常见 emoji（代理对）。前端 JS 的 `String.length` 恰好也是 UTF-16，
//! 看着能直接算 —— 但评论草稿是可编辑的，用户删改后前端手里的 span 全部失效。
//! 参考实现因此**每次发送都按最终文本重新解析**，而不是信任编辑期记下的位置。
//! 这里照抄：调用方只传「勾了谁」（user_id/sec_uid/nickname），偏移由本模块现算。
//!
//! 匹配规则（跟参考实现逐条对齐）：
//! 1. 昵称长的先匹配 —— 否则 `@小` 会把 `@小明` 的前缀抢走；
//! 2. 同一个昵称在文本里出现多次时，**每次单独认领一段**（`@小明 … @小明`
//!    两个提及各占一段），不是只认第一个；
//! 3. 已认领的区间不再被抢（不重叠）；
//! 4. 文本里找不到的提及（用户删掉了 `@已删`）直接丢弃 —— 发出去的
//!    `text_extra` 只描述文本里真实存在的片段。

use serde_json::{Value, json};

/// 草稿里被 @ 的账号。`user_id` 与 `sec_uid` 至少有一个非空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishMention {
    pub user_id: String,
    pub sec_uid: String,
    pub nickname: String,
}

/// 一段已定位的提及（字节偏移 + UTF-16 偏移）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMention {
    pub byte_start: usize,
    pub byte_end: usize,
    pub utf16_start: usize,
    pub utf16_end: usize,
    pub user_id: String,
    pub sec_uid: String,
}

/// 字节偏移 → UTF-16 码元偏移的换算表（长度 = text.len() + 1）。
///
/// 只在 `char` 边界上有意义；表里存的是「该字节之前有多少个码元」。
fn utf16_table(text: &str) -> Vec<usize> {
    let mut table = vec![usize::MAX; text.len() + 1];
    let mut u = 0usize;
    for (byte, ch) in text.char_indices() {
        table[byte] = u;
        u += ch.len_utf16();
    }
    table[text.len()] = u;
    table
}

/// 解析文本里的 `@昵称`，返回按字节位置升序的区间。
///
/// `text` 由调用方先 `trim` 过 —— 偏移是相对**发出去的那段文本**算的。
pub fn resolve_mentions(text: &str, mentions: &[PublishMention]) -> Vec<ResolvedMention> {
    if text.is_empty() || mentions.is_empty() {
        return Vec::new();
    }
    let utf16 = utf16_table(text);

    // 昵称长的优先匹配；稳定排序让同名昵称保持调用方给的顺序。
    let mut order: Vec<usize> = mentions
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            !m.nickname.trim().is_empty() && !(m.user_id.is_empty() && m.sec_uid.is_empty())
        })
        .map(|(i, _)| i)
        .collect();
    if order.is_empty() {
        return Vec::new();
    }
    order.sort_by(|a, b| mentions[*b].nickname.len().cmp(&mentions[*a].nickname.len()));

    let mut out: Vec<ResolvedMention> = Vec::new();
    for idx in order {
        let m = &mentions[idx];
        let token = format!("@{}", m.nickname);
        let mut from = 0usize;
        while from + token.len() <= text.len() {
            // `find` 返回的偏移一定在 char 边界上；但 token 的**结尾**可能落在
            // 一个更长昵称的中间（`@小明` 里找 `@小`），所以末尾还要单独校验。
            let Some(rel) = text[from..].find(&token) else {
                break;
            };
            let start = from + rel;
            let end = start + token.len();
            let boundary_ok = text.is_char_boundary(end);
            // ★ 结尾后面如果紧跟的还是「昵称字符」（汉字/字母/数字），说明文本里
            // 其实是更长的昵称（`@小明` 里的 `@小`）。点名列表里没有那个长昵称时
            // 不能把它的前缀认成一次提及 —— 否则发出去的 text_extra 会把「小明」
            // 高亮成「小」。
            let tail_ok = !text[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric());
            let overlap = out
                .iter()
                .any(|r| start < r.byte_end && r.byte_start < end);
            if boundary_ok
                && tail_ok
                && !overlap
                && utf16[start] != usize::MAX
                && utf16[end] != usize::MAX
            {
                out.push(ResolvedMention {
                    byte_start: start,
                    byte_end: end,
                    utf16_start: utf16[start],
                    utf16_end: utf16[end],
                    user_id: m.user_id.clone(),
                    sec_uid: m.sec_uid.clone(),
                });
                // ★ 一个提及只认领一段：同名昵称在文本里出现两次时，由下一个
                // 同昵称的提及去认领第二段（`@小明 … @小明` 各归各的 user_id），
                // 而不是让第一个把两段都占掉、后面的全部落空。
                break;
            }
            // 从下一个字符继续找。
            from = start + text[start..].chars().next().map_or(1, |c| c.len_utf8());
        }
    }
    out.sort_by_key(|r| r.byte_start);
    out
}

/// 解析结果 → 上游要的 `text_extra` JSON 字符串。
///
/// 一条都没有时回 `"[]"`（参考实现同款：删光了也不能发空数组以外的形状）。
pub fn encode_text_extra(resolved: &[ResolvedMention]) -> String {
    if resolved.is_empty() {
        return "[]".to_string();
    }
    let extras: Vec<Value> = resolved
        .iter()
        .map(|r| {
            let mut item = json!({
                "start": r.utf16_start,
                "end": r.utf16_end,
                "type": 0,
            });
            let obj = item.as_object_mut().expect("json! 一定是对象");
            if !r.user_id.is_empty() {
                obj.insert("user_id".into(), json!(r.user_id));
            }
            if !r.sec_uid.is_empty() {
                obj.insert("sec_uid".into(), json!(r.sec_uid));
            }
            item
        })
        .collect();
    Value::Array(extras).to_string()
}

/// 解析结果 → [`crate::comment_links::links_json`] 认的 `text_extra` 数组。
///
/// 参考实现 `commentLinksFromResolved`：上游发布响应有时不带 `text_extra`，
/// 前端拿到评论后就没法把 @某人 渲染成可点链接，所以本地按同样规则再算一份。
/// 只保留有 `sec_uid` 的（没有 sec_uid 的提及点不开任何东西）。
pub fn extras_for_links(resolved: &[ResolvedMention]) -> Vec<Value> {
    resolved
        .iter()
        .filter(|r| !r.sec_uid.is_empty())
        .map(|r| {
            json!({
                "start": r.utf16_start,
                "end": r.utf16_end,
                "type": 0,
                "sec_uid": r.sec_uid,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(uid: &str, sec: &str, nick: &str) -> PublishMention {
        PublishMention {
            user_id: uid.into(),
            sec_uid: sec.into(),
            nickname: nick.into(),
        }
    }

    /// 参考实现 `TestPublishCommentMentionsDuplicatesPrefixAndOrphanPruning` 的同款向量：
    /// 短昵称先列也不能抢长昵称的前缀；重复的 @小明 各认领一段；找不到的丢弃。
    #[test]
    fn longer_nickname_wins_and_duplicates_each_claim_one_span() {
        let text = "@小明 @小 和 @小明";
        let mentions = vec![
            m("1", "sec-short", "小"),
            m("2", "sec-m1", "小明"),
            m("3", "sec-m2", "小明"),
            m("4", "sec-extra", "小明"),
            m("5", "sec-del", "已删"),
        ];
        let got = resolve_mentions(text, &mentions);
        let spans: Vec<(usize, usize, &str)> = got
            .iter()
            .map(|r| (r.utf16_start, r.utf16_end, r.user_id.as_str()))
            .collect();
        assert_eq!(spans, vec![(0, 3, "2"), (4, 6, "1"), (9, 12, "3")]);
    }

    /// 用户把 `@小明` 删成 `@小` 后，孤儿提及必须整个丢弃，`text_extra` 回 `[]`。
    #[test]
    fn orphaned_mention_is_dropped() {
        let got = resolve_mentions("删掉了 @小", &[m("2", "sec-m1", "小明")]);
        assert!(got.is_empty());
        assert_eq!(encode_text_extra(&got), "[]");
    }

    /// 昵称里的 emoji 是代理对 —— 偏移必须按码元算，不是按字符算。
    #[test]
    fn emoji_nickname_uses_utf16_offsets() {
        // "🧈" 是 1 个字符 / 2 个码元 / 4 字节。
        let text = "🧈 @阿🧈 你好";
        let got = resolve_mentions(text, &[m("9", "sec-emoji", "阿🧈")]);
        assert_eq!(got.len(), 1, "{got:?}");
        let r = &got[0];
        assert_eq!(r.byte_start, "🧈 ".len());
        assert_eq!(r.utf16_start, 3, "🧈=2 码元 + 空格=1");
        assert_eq!(r.utf16_end, 3 + 4, "@阿🧈 = 1 + 1 + 2 码元");
    }

    /// 边界：`@小` 不能从 `@小明` 中间截一段出来。
    #[test]
    fn prefix_nickname_does_not_cut_into_longer_one() {
        let got = resolve_mentions("@小明", &[m("1", "s1", "小")]);
        assert!(got.is_empty(), "「@小」后面紧跟的是「明」，不是字符边界");
    }

    /// 编码形状：有 user_id 才带 user_id，有 sec_uid 才带 sec_uid，type 恒为 0。
    #[test]
    fn encode_shape_matches_upstream() {
        let resolved = vec![ResolvedMention {
            byte_start: 0,
            byte_end: 4,
            utf16_start: 0,
            utf16_end: 3,
            user_id: String::new(),
            sec_uid: "MS4wLjA".into(),
        }];
        let json: Value = serde_json::from_str(&encode_text_extra(&resolved)).unwrap();
        assert_eq!(json[0]["start"], 0);
        assert_eq!(json[0]["end"], 3);
        assert_eq!(json[0]["type"], 0);
        assert_eq!(json[0]["sec_uid"], "MS4wLjA");
        assert!(json[0].get("user_id").is_none());
    }

    /// 空昵称 / 既无 uid 又无 sec_uid 的条目直接跳过，别拼出 `@` 这种垃圾。
    #[test]
    fn invalid_mentions_are_ignored() {
        assert!(resolve_mentions("@ 空", &[m("", "", "")]).is_empty());
        assert!(resolve_mentions("@x", &[m("", "", "x")]).is_empty());
        assert!(resolve_mentions("", &[m("1", "s", "x")]).is_empty());
    }
}
