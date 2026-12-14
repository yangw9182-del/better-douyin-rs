//! 「往上翻作品」的时间窗游标（参考项目 `client.go::postsNewer`）。
//!
//! ## 为什么需要它
//!
//! `/aweme/v1/web/aweme/post/` 的 `max_cursor` 是**发布时间的毫秒**，一次只给
//! 18 条。用户想从某个作品往上补齐到最新（「这个作者我上次看到这里，现在有哪些
//! 新的」），照普通分页一页页往下翻，遇到密集发布（一分钟一条的切片）要翻几十
//! 次，遇到 90 天空窗又要白打几十次请求。
//!
//! 参考项目的办法：**两个游标夹一个时间窗**。`/aweme/post/` 同时给
//! `min_cursor` 和 `max_cursor` 时，返回**严格落在 (min, max) 之间**的至多 18 条
//! （新的在前），并且当窗口内的作品一页装得下时回 `has_more=0` —— 这等于
//! 「`min_cursor` 以上到窗口顶之间没有空洞」。于是窗口可以当二分区间用：
//!
//! - 窗口装下了 → 一段连续区间补齐，把 lo 推到窗口顶，继续往上；
//! - 窗口装不下 → 拿回包最老那条的时间当新上界，在 (lo, 最老那条) 之间收敛；
//! - 窗口里一条都没有 → 这段是空窗，按 4 倍把窗口拉宽（上限一年）；
//! - 到顶（`ceil_ms`，或没给 ceil 就是作者最新）→ 补一次 `max_cursor=0`，
//!   捞回置顶作品和比锚点新的作品。
//!
//! ## 为什么网络抽在外面
//!
//! 算法本身是纯逻辑 + 一串「给我 (min, max)，我给你这页」。所以这里定义
//! [`PostFetcher`]，真正的 `aweme/post` 请求由调用方实现；单测直接拿参考项目
//! `TestPostsNewer` 的时间线（2 条置顶 + 90 天空窗 + 一天 25 条的密集段）跑，
//! 不需要 mock HTTP 服务器，也不需要真的登抖音。

use std::future::Future;
use std::pin::Pin;

/// 一条作品在算法里唯一需要的三件事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostItem {
    pub id: String,
    /// 发布时间（毫秒）。上游缺 `create_time` 时给 0 —— 排序里它会被当成很老。
    pub created_ms: i64,
    /// 置顶作品：只有「拉第一页」（`max_cursor=0`）才回得来，时间可能是几年前。
    pub pinned: bool,
}

impl PostItem {
    fn created_sec(&self) -> i64 {
        self.created_ms / 1000
    }
}

/// 一次上游请求的结果：`(本页作品（新的在前）, 上游 has_more, 回包里的 max_cursor)`。
pub type FetchResult = (Vec<PostItem>, bool, i64);

/// 一次窗口请求。`max_ms == 0` 表示「第一页」（含置顶），与上游语义一致。
pub trait PostFetcher {
    fn fetch<'a>(
        &'a mut self,
        min_ms: i64,
        max_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<FetchResult, String>> + Send + 'a>>;
}

/// 不带节奏提示时的默认窗口：两周。
pub const DEFAULT_SPAN_SEC: i64 = 14 * 24 * 3600;
/// 窗口下限：1 分钟。再小上游分不清，二分也会退化成 1 秒一格。
pub const MIN_SPAN_SEC: i64 = 60;
/// 窗口上限：一年。超过一年的空窗直接一步到底。
pub const MAX_SPAN_SEC: i64 = 365 * 24 * 3600;
/// 一次往上一批的目标条数（约 4 行瀑布流，多半一页就装得下）。
pub const TARGET_BATCH: i64 = 12;
/// 一批至少攒这么多条才算「够用」。
pub const MIN_BATCH: i64 = 6;
/// 探测次数上限：把跨越数年的二分兜到 1 秒窗口也够。
pub const MAX_PROBES: usize = 32;

/// 一次「往上补齐」的入参。
#[derive(Debug, Clone, Copy)]
pub struct UpwardSpec {
    /// 从这条作品的发布时间（毫秒）**往上**补，不含它本身。
    pub after_ms: i64,
    /// 补到哪一秒为止（含该秒）。0 = 补到作者最新（会额外拉第一页取置顶）。
    pub ceil_ms: i64,
    /// 一页大约覆盖多长时间（毫秒），给 0 用默认两周。
    pub hint_span_ms: i64,
    /// 当前时间（秒），只用于 `ceil_ms == 0` 时把窗口顶放到「明天」。
    pub now_sec: i64,
}

/// 与已收的合并（新的在前、去重）。返回真正新增的条数。
fn prepend_unique(
    seen: &mut std::collections::HashSet<String>,
    acc: &mut Vec<PostItem>,
    batch: Vec<PostItem>,
) -> usize {
    let mut fresh: Vec<PostItem> = Vec::new();
    for item in batch {
        if !item.id.is_empty() && seen.contains(&item.id) {
            continue;
        }
        if !item.id.is_empty() {
            seen.insert(item.id.clone());
        }
        fresh.push(item);
    }
    if fresh.is_empty() {
        return 0;
    }
    let n = fresh.len();
    fresh.extend(acc.drain(..));
    *acc = fresh;
    n
}

/// 往上补齐一批。返回 `(本批作品（新的在前）, 上游可能还有更新的)`。
///
/// 中途某次请求失败时，只要已经攒到东西就把已有的交出去（`more = true`）——
/// 别把用户已经等到的这一批也一起丢掉。
pub async fn page_upwards<F: PostFetcher + Send>(
    spec: UpwardSpec,
    fetcher: &mut F,
) -> Result<(Vec<PostItem>, bool), String> {
    let after_sec = spec.after_ms / 1000;
    let mut lo_sec = after_sec;
    let has_ceil = spec.ceil_ms > 0;
    let ceil_sec = if has_ceil {
        spec.ceil_ms / 1000 + 1
    } else {
        spec.now_sec + 86400
    };
    let mut span_sec = if spec.hint_span_ms <= 0 {
        DEFAULT_SPAN_SEC
    } else {
        spec.hint_span_ms / 1000
    }
    .clamp(MIN_SPAN_SEC, MAX_SPAN_SEC);

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut acc: Vec<PostItem> = Vec::new();
    let mut done = false;
    let mut upper: i64 = 0;
    let mut next_hi: i64 = 0;
    let mut probes: usize = 0;

    while !done && probes < MAX_PROBES {
        if lo_sec >= ceil_sec - 1 {
            // 到顶：没有 ceil 时补第一页。
            match finish_top(fetcher, &mut seen, &mut acc, has_ceil, after_sec).await {
                Ok(true) => done = true,
                Ok(false) => {}
                Err(err) => {
                    if !acc.is_empty() {
                        return Ok((acc, true));
                    }
                    return Err(err);
                }
            }
            break;
        }
        let hi_sec = if upper > 0 {
            (lo_sec + 2).max(next_hi.min(upper))
        } else {
            let mut hi = (lo_sec + span_sec.max(2)).min(ceil_sec);
            if hi < lo_sec + 2 {
                hi = lo_sec + 2;
            }
            hi
        };
        let page = fetcher.fetch(lo_sec * 1000, hi_sec * 1000).await;
        probes += 1;
        let (vs, has_more, r_max) = match page {
            Ok(v) => v,
            Err(err) => {
                if !acc.is_empty() {
                    return Ok((acc, true));
                }
                return Err(err);
            }
        };
        if !has_more || vs.is_empty() {
            let n = prepend_unique(&mut seen, &mut acc, vs);
            let window = hi_sec - lo_sec;
            lo_sec = hi_sec - 1;
            if n == 0 {
                let grow = (span_sec.max(window) * 4).min(MAX_SPAN_SEC);
                if upper > 0 && lo_sec < upper - 1 {
                    next_hi = (lo_sec + grow.max(2)).min(upper);
                } else {
                    upper = 0;
                    span_sec = grow.max(MIN_SPAN_SEC);
                }
            } else {
                upper = 0;
                let est = window * TARGET_BATCH / n as i64;
                span_sec = est.clamp(MIN_SPAN_SEC, MAX_SPAN_SEC);
            }
            if lo_sec >= ceil_sec - 1 {
                continue;
            }
            if acc.len() as i64 >= MIN_BATCH || (!acc.is_empty() && probes >= 4) {
                break;
            }
            continue;
        }

        // 窗口里不止一页：把上界收到「本页最老那条」以下，下一步才好收敛。
        let mut oldest_ms = r_max;
        if oldest_ms <= 0 || oldest_ms >= hi_sec * 1000 {
            oldest_ms = vs.last().map(|v| v.created_ms).unwrap_or(0);
        }
        let oldest_sec = oldest_ms / 1000;
        if oldest_sec <= lo_sec + 1 || hi_sec <= lo_sec + 2 {
            // 同一秒里有 >18 条（或上游根本没理 min_cursor）：在窗口里往下排干。
            let mut same_sec = vs;
            let mut cur = r_max;
            let mut more_flag = has_more;
            while more_flag && probes < MAX_PROBES && cur > 0 && cur < hi_sec * 1000 {
                let more = fetcher.fetch(lo_sec * 1000, cur).await;
                probes += 1;
                match more {
                    Ok((more_vs, hm, next_c)) => {
                        if more_vs.is_empty() {
                            break;
                        }
                        same_sec.extend(more_vs);
                        if !hm || next_c <= 0 || next_c >= cur {
                            break;
                        }
                        cur = next_c;
                        more_flag = hm;
                    }
                    Err(_) => break,
                }
            }
            prepend_unique(&mut seen, &mut acc, same_sec);
            lo_sec = hi_sec - 1;
            upper = 0;
            if lo_sec < ceil_sec - 1 && acc.len() as i64 >= MIN_BATCH {
                break;
            }
            continue;
        }

        let page_span = hi_sec - oldest_sec;
        let mut cand = lo_sec + (oldest_sec - lo_sec) / 2;
        if page_span > 0 {
            let est = lo_sec + (page_span * TARGET_BATCH / vs.len() as i64).max(2);
            if est < cand {
                cand = est;
            }
        }
        cand = cand.max(lo_sec + 2).min(oldest_sec);
        if cand >= hi_sec {
            cand = (lo_sec + 2).max(lo_sec + (hi_sec - lo_sec) / 2);
        }
        upper = oldest_sec;
        next_hi = cand;
        span_sec = (cand - lo_sec).max(MIN_SPAN_SEC);
    }

    if !done && lo_sec >= ceil_sec - 1 {
        match finish_top(fetcher, &mut seen, &mut acc, has_ceil, after_sec).await {
            Ok(true) => done = true,
            Ok(false) => {}
            Err(err) => {
                if acc.is_empty() {
                    return Err(err);
                }
            }
        }
    }
    let more = !done;
    Ok((acc, more))
}

/// 拉第一页，只留下置顶和比锚点新的作品。`has_ceil` 时什么都不做（直接完成）。
async fn finish_top<F: PostFetcher + Send>(
    fetcher: &mut F,
    seen: &mut std::collections::HashSet<String>,
    acc: &mut Vec<PostItem>,
    has_ceil: bool,
    after_sec: i64,
) -> Result<bool, String> {
    if has_ceil {
        return Ok(true);
    }
    let (top, _, _) = fetcher.fetch(0, 0).await?;
    let keep: Vec<PostItem> = top
        .into_iter()
        .filter(|v| v.pinned || (v.created_ms > 0 && v.created_sec() > after_sec))
        .collect();
    prepend_unique(seen, acc, keep);
    Ok(true)
}

/// 把上游 `aweme_list` 解析成算法要的形状。
///
/// `create_time` 在网上接口里是**秒**，但个别回包给毫秒（`>1e12` 就当毫秒），
/// 两种都收。置顶看 `is_top`，参考项目里是 `is_top != 0`。
pub fn items_from_aweme_list(body: &Value) -> Vec<PostItem> {
    let Some(list) = body.get("aweme_list").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|aweme| {
            let id = aweme.get("aweme_id").and_then(|v| v.as_str())?.to_string();
            if id.is_empty() {
                return None;
            }
            let raw = aweme
                .get("create_time")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                .max(0);
            let created_ms = if raw > 1_000_000_000_000 { raw } else { raw * 1000 };
            let pinned = aweme.get("is_top").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
            Some(PostItem {
                id,
                created_ms,
                pinned,
            })
        })
        .collect()
}

/// 真的走 `/aweme/v1/web/aweme/post/` 的 fetcher。
///
/// 参数与 `api::user_videos` 保持一致：`show_live_replay_strategy=1`、
/// `whale_cut_token=""`、`cut_version=1`；看自己的作品**不带**
/// `publish_video_strategy_type`（带了上游回 `status_code=8`）。
/// 窗口请求额外带 `min_cursor`。
pub struct UserPostsFetcher<'a> {
    pub client: &'a crate::http::DouyinClient,
    pub sec_uid: String,
    pub strategy: Option<&'static str>,
    /// 已经打过的请求数（诊断用）。
    pub calls: usize,
    /// `aweme_id → 原始 aweme JSON`。算法只关心 `(id, 时间, 置顶)`，但调用方
    /// 最后要把作品整形给前端，得能从 id 找回原始数据。
    pub raw: std::collections::HashMap<String, serde_json::Value>,
}

impl UserPostsFetcher<'_> {
    async fn once(&mut self, min_ms: i64, max_ms: i64) -> Result<FetchResult, String> {
        let mut params = std::collections::BTreeMap::new();
        if let Some(strategy) = self.strategy {
            params.insert(
                "publish_video_strategy_type".into(),
                strategy.to_string(),
            );
        }
        params.insert("sec_user_id".into(), self.sec_uid.clone());
        params.insert("max_cursor".into(), max_ms.to_string());
        params.insert("count".into(), "18".into());
        params.insert("locate_query".into(), "false".into());
        params.insert("show_live_replay_strategy".into(), "1".into());
        params.insert(
            "need_time_list".into(),
            if max_ms == 0 { "1" } else { "0" }.into(),
        );
        params.insert("time_list_query".into(), "0".into());
        params.insert("whale_cut_token".into(), String::new());
        params.insert("cut_version".into(), "1".into());
        if max_ms > 0 {
            params.insert("min_cursor".into(), min_ms.to_string());
        }
        self.calls += 1;
        let resp = self
            .client
            .get(
                "/aweme/v1/web/aweme/post/",
                params,
                &[("Referer", "https://www.douyin.com/")],
                None,
                3,
            )
            .await
            .map_err(|err| format!("请求失败: {err}"))?;
        if resp.needs_auth_action() {
            // 认证类错误必须原样交出去，不能当成「这一页是空的」——
            // 否则算法会把风控 403 当成空窗，一路把窗口拉到一年，白打十几次。
            return Err(format!(
                "上游拒绝（status={}）：{}",
                resp.status,
                resp.message()
            ));
        }
        if let Some(code) = resp.body.get("status_code").and_then(|v| v.as_i64())
            && code != 0
        {
            return Err(format!(
                "上游 status_code={code}：{}",
                resp.message()
            ));
        }
        let items = items_from_aweme_list(&resp.body);
        // 顺手把原始 aweme 存起来：调用方 syndicate 之前只拿到 id，
        // 没有这份映射就得再请求一次（而游标已经走掉了）。
        if let Some(list) = resp.body.get("aweme_list").and_then(|v| v.as_array()) {
            for aweme in list {
                if let Some(id) = aweme.get("aweme_id").and_then(|v| v.as_str()) {
                    self.raw.insert(id.to_string(), aweme.clone());
                }
            }
        }
        let has_more = resp
            .body
            .get("has_more")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            != 0;
        let cursor = resp
            .body
            .get("max_cursor")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        Ok((items, has_more, cursor))
    }
}

impl PostFetcher for UserPostsFetcher<'_> {
    fn fetch<'a>(
        &'a mut self,
        min_ms: i64,
        max_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<FetchResult, String>> + Send + 'a>> {
        Box::pin(async move { self.once(min_ms, max_ms).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 参考项目 `TestPostsNewer` 的时间线（秒）：2 条置顶 + 10 条日内稳定发布
    /// + 一天 25 条的密集段（间隔 30 分钟）+ 90 天空窗 + 15 条隔天发布。
    const BASE: i64 = 1_790_000_000;

    fn timeline() -> (Vec<PostItem>, Vec<PostItem>) {
        let pinned = vec![
            PostItem {
                id: "pin1".into(),
                created_ms: (BASE - 500 * 86400) * 1000,
                pinned: true,
            },
            PostItem {
                id: "pin2".into(),
                created_ms: (BASE - 400 * 86400) * 1000,
                pinned: true,
            },
        ];
        let mut chrono: Vec<PostItem> = Vec::new();
        for i in 0..10 {
            chrono.push(PostItem {
                id: format!("n{i:02}"),
                created_ms: (BASE - i * 86400) * 1000,
                pinned: false,
            });
        }
        let burst_top = BASE - 15 * 86400;
        for i in 0..25 {
            chrono.push(PostItem {
                id: format!("b{i:02}"),
                created_ms: (burst_top - i * 1800) * 1000,
                pinned: false,
            });
        }
        let old_top = burst_top - 90 * 86400;
        for i in 0..15 {
            chrono.push(PostItem {
                id: format!("o{i:02}"),
                created_ms: (old_top - i * 2 * 86400) * 1000,
                pinned: false,
            });
        }
        (pinned, chrono)
    }

    /// 复刻参考项目 mock 服务端的窗口语义：`max_ms == 0` 给第一页（含置顶），
    /// 否则给严格落在 (min, max) 之间、新的在前的至多 18 条。顺带记下请求。
    struct MockDouyin {
        pinned: Vec<PostItem>,
        chrono: Vec<PostItem>,
        calls: Vec<(i64, i64)>,
    }

    impl PostFetcher for MockDouyin {
        fn fetch<'a>(
            &'a mut self,
            min_ms: i64,
            max_ms: i64,
        ) -> Pin<Box<dyn Future<Output = Result<FetchResult, String>> + Send + 'a>> {
            self.calls.push((min_ms, max_ms));
            let (out, has_more, cursor) = if max_ms == 0 {
                let mut out: Vec<PostItem> = self.pinned.clone();
                let lim = self.chrono.len().min(18);
                out.extend(self.chrono[..lim].iter().cloned());
                let more = self.chrono.len() > 18;
                let cur = out.last().map(|v| v.created_ms).unwrap_or(0);
                (out, more, cur)
            } else {
                let (max_s, min_s) = (max_ms / 1000, min_ms / 1000);
                let matched: Vec<PostItem> = self
                    .chrono
                    .iter()
                    .filter(|p| p.created_sec() < max_s && (min_ms == 0 || p.created_sec() > min_s))
                    .cloned()
                    .collect();
                if matched.len() > 18 {
                    (matched[..18].to_vec(), true, matched[17].created_ms)
                } else {
                    let cur = matched.last().map(|v| v.created_ms).unwrap_or(0);
                    (matched, false, cur)
                }
            };
            Box::pin(async move { Ok((out, has_more, cursor)) })
        }
    }

    #[tokio::test]
    async fn reconstructs_timeline_across_gap_burst_and_pinned() {
        let (pinned, chrono) = timeline();
        let anchor = chrono[40].clone();
        let mut mock = MockDouyin {
            pinned: pinned.clone(),
            chrono: chrono.clone(),
            calls: Vec::new(),
        };

        let mut got: Vec<PostItem> = Vec::new();
        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps <= 20, "向上翻页次数过多（{steps}）");
            let spec = UpwardSpec {
                after_ms: anchor.created_ms,
                ceil_ms: 0,
                // 参考测试传的是首页跨度；这里给 10 天，验证「有 hint 时照 hint 走」。
                hint_span_ms: 10 * 86400 * 1000,
                now_sec: BASE + 3600,
            };
            let (batch, more) = page_upwards(spec, &mut mock)
                .await
                .unwrap_or_else(|e| panic!("step {steps}: {e}"));
            let mut merged = batch;
            merged.extend(got.drain(..));
            got = merged;
            if !more {
                break;
            }
        }

        // 「往上」= 严格比锚点新：锚点 chrono[40] 自己及其之后（更老的）一条都不该出现。
        let mut want: Vec<String> = pinned.iter().map(|p| p.id.clone()).collect();
        want.extend(chrono[..40].iter().map(|p| p.id.clone()));
        let got_ids: Vec<String> = got.iter().map(|v| v.id.clone()).collect();
        assert_eq!(got_ids, want, "重建的时间线应与「置顶 + 比锚点新的全部作品」一致");

        // 置顶两条只可能从 max_cursor=0 那一页来，且只该来一次。
        let first_page_calls = mock
            .calls
            .iter()
            .filter(|(min_ms, max_ms)| *min_ms == 0 && *max_ms == 0)
            .count();
        assert_eq!(first_page_calls, 1, "没有 ceil 时应当只补一次第一页");
    }

    #[tokio::test]
    async fn stops_at_ceil_without_touching_first_page() {
        let (pinned, chrono) = timeline();
        let anchor = chrono[40].clone();
        let ceil = chrono[17].clone();
        let mut mock = MockDouyin {
            pinned,
            chrono: chrono.clone(),
            calls: Vec::new(),
        };

        let mut got: Vec<PostItem> = Vec::new();
        loop {
            let spec = UpwardSpec {
                after_ms: anchor.created_ms,
                ceil_ms: ceil.created_ms,
                hint_span_ms: 10 * 86400 * 1000,
                now_sec: BASE + 3600,
            };
            let (batch, more) = page_upwards(spec, &mut mock).await.expect("ceil run");
            let mut merged = batch;
            merged.extend(got.drain(..));
            got = merged;
            if !more {
                break;
            }
        }

        // 覆盖 chrono[17..40)：含 ceil 那一秒，不含锚点本身。
        let want: Vec<String> = chrono[17..40].iter().map(|p| p.id.clone()).collect();
        let got_ids: Vec<String> = got.iter().map(|v| v.id.clone()).collect();
        assert_eq!(got_ids, want);

        // 有 ceil 时一次 `max_cursor=0` 都不该发（那是「拉最新」的路，会带置顶）。
        for (min_ms, max_ms) in &mock.calls {
            assert!(
                *max_ms != 0 || *min_ms != 0,
                "有 ceil 时不该发 max_cursor=0：{min_ms},{max_ms}"
            );
        }
    }

    #[tokio::test]
    async fn empty_window_widens_instead_of_wasting_probes() {
        let (pinned, chrono) = timeline();
        let mut mock = MockDouyin {
            pinned,
            chrono,
            calls: Vec::new(),
        };
        // 从 90 天空窗正中往上补：窗口先落空，应当按 4 倍拉宽直到够着密集段。
        let spec = UpwardSpec {
            after_ms: (BASE - 60 * 86400) * 1000,
            ceil_ms: 0,
            hint_span_ms: 0,
            now_sec: BASE + 3600,
        };
        let (batch, _) = page_upwards(spec, &mut mock).await.expect("gap run");
        assert!(!batch.is_empty(), "空窗再宽也该一次往上拿到东西");
        assert!(
            mock.calls.len() <= MAX_PROBES,
            "探测次数必须被 MAX_PROBES 兜住，实际 {}",
            mock.calls.len()
        );
    }

    #[tokio::test]
    async fn keeps_partial_batch_when_a_later_probe_fails() {
        struct Flaky {
            pinned: Vec<PostItem>,
            chrono: Vec<PostItem>,
            n: usize,
        }
        impl PostFetcher for Flaky {
            fn fetch<'a>(
                &'a mut self,
                min_ms: i64,
                max_ms: i64,
            ) -> Pin<Box<dyn Future<Output = Result<FetchResult, String>> + Send + 'a>> {
                self.n += 1;
                if self.n > 1 {
                    return Box::pin(async { Err("上游抽风".to_string()) });
                }
                let mut out: Vec<PostItem> = self.pinned.clone();
                out.extend(self.chrono[..18].iter().cloned());
                Box::pin(async move { Ok((out, true, 0)) })
            }
        }
        let (pinned, chrono) = timeline();
        let mut flaky = Flaky {
            pinned,
            chrono,
            n: 0,
        };
        let spec = UpwardSpec {
            after_ms: (BASE - 60 * 86400) * 1000,
            ceil_ms: 0,
            hint_span_ms: 2 * 86400 * 1000,
            now_sec: BASE + 3600,
        };
        let (batch, more) = page_upwards(spec, &mut flaky).await.expect("partial");
        assert!(!batch.is_empty(), "已经拿到的一批不该因为后续失败被丢掉");
        assert!(more, "失败之后必须告诉调用方「没走完」");
    }
}
