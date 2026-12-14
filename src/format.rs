//! 抖音原始 JSON → 前端契约形状（对齐 Python 版 formatters / recommended_feed）。

use serde_json::{json, Map, Value};

/// 取第一个可用 URL（兼容 url_list / url / play_addr 等嵌套结构）。
pub fn first_url(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => {
            for item in items {
                let url = first_url(item);
                if !url.is_empty() {
                    return url;
                }
            }
            String::new()
        }
        Value::Object(map) => {
            if let Some(Value::Array(list)) = map.get("url_list") {
                for item in list {
                    if let Some(s) = item.as_str() {
                        if !s.trim().is_empty() {
                            return s.trim().to_string();
                        }
                    }
                }
            }
            const KEYS: [&str; 12] = [
                "url",
                "main_url",
                "backup_url",
                "fallback_url",
                "play_addr",
                "play_url",
                "download_addr",
                "download_url",
                "display_url",
                "origin_url",
                "large_url",
                "uri",
            ];
            for key in KEYS {
                if let Some(nested) = map.get(key) {
                    let url = first_url(nested);
                    if key == "uri" && !(url.starts_with("http://") || url.starts_with("https://")) {
                        continue;
                    }
                    if !url.is_empty() {
                        return url;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// 去掉 jpg/webp 等图片后缀参数上的空白；数字统一转成 i64。
pub fn count_value(value: Option<&Value>) -> i64 {
    let Some(value) = value else { return 0 };
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Value::String(text) => {
            let text = text.trim().replace(',', "");
            if text.is_empty() {
                return 0;
            }
            let (num_part, factor) = if let Some(rest) = text.strip_suffix('w').or_else(|| text.strip_suffix('万')) {
                (rest, 10_000f64)
            } else if let Some(rest) = text.strip_suffix('k').or_else(|| text.strip_suffix('千')) {
                (rest, 1_000f64)
            } else {
                (text.as_str(), 1f64)
            };
            num_part
                .trim()
                .parse::<f64>()
                .map(|f| (f * factor) as i64)
                .unwrap_or(0)
        }
        Value::Bool(b) => *b as i64,
        _ => 0,
    }
}

fn avatar_url(user: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(node) = user.get(*key) {
            let url = first_url(node);
            if !url.is_empty() {
                return url;
            }
        }
    }
    String::new()
}

/// `/api/search_user` 里的用户对象。
pub fn search_user_payload(user_info: &Value, item: Option<&Value>) -> Value {
    let user = user_info.get("user_info").unwrap_or(user_info);
    let statistics = user.get("statistics").cloned().unwrap_or_else(|| json!({}));
    let item = item.cloned().unwrap_or_else(|| json!({}));
    // ★ 2026-12-12 根因修复（用户报「登录了却 0 作品/0 粉丝/0 关注/0 获赞」）：
    // `/aweme/v1/web/user/profile/other/` 回来的 user 对象**没有 statistics 子对象**，
    // 计数全是顶层的 `aweme_count` / `follower_count` / `following_count` /
    // `total_favorited` / `favoriting_count`（实测 悬疑漫: aweme 462, 粉丝 145645）。
    // 旧实现只从 `statistics` 取，于是详情页恒为 0。搜索接口的 user_info 才带
    // `statistics`，两条路径都要兼容，所以先查 statistics、再回落顶层。
    let stat = |key: &str| -> i64 {
        let from_statistics = count_value(statistics.get(key));
        if from_statistics != 0 {
            return from_statistics;
        }
        count_value(user.get(key))
    };

    json!({
        "uid": user.get("uid").and_then(|v| v.as_str()).unwrap_or_default(),
        "nickname": user.get("nickname").and_then(|v| v.as_str()).unwrap_or_default(),
        "unique_id": user.get("unique_id").and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| user.get("short_id").and_then(|v| v.as_str()))
            .unwrap_or_default(),
        "follower_count": stat("follower_count"),
        "following_count": stat("following_count"),
        "total_favorited": stat("total_favorited"),
        "aweme_count": stat("aweme_count"),
        "favoriting_count": stat("favoriting_count"),
        "signature": user.get("signature").and_then(|v| v.as_str()).unwrap_or_default(),
        "sec_uid": user.get("sec_uid").and_then(|v| v.as_str()).unwrap_or_default(),
        "avatar_thumb": avatar_url(user, &["avatar_thumb"]),
        "avatar_medium": avatar_url(user, &["avatar_medium"]),
        "avatar_larger": avatar_url(user, &["avatar_larger"]),
        "is_follow": item.get("is_follow").and_then(|v| v.as_i64()).unwrap_or(0) == 1,
        "follow_status": item.get("follow_status").and_then(|v| v.as_i64()).unwrap_or(0),
        "verify_status": user.get("custom_verify").and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| user.get("enterprise_verify_reason").and_then(|v| v.as_str()))
            .unwrap_or_default(),
    })
}

pub fn user_detail_payload(user_info: &Value, fallback_sec_uid: &str, fallback_nickname: &str) -> Value {
    let mut payload = search_user_payload(user_info, None);
    if payload["sec_uid"].as_str().unwrap_or("").is_empty() {
        payload["sec_uid"] = json!(fallback_sec_uid);
    }
    if payload["nickname"].as_str().unwrap_or("").is_empty() {
        payload["nickname"] = json!(fallback_nickname);
    }
    payload
}

/// 视频 URL 候选：按 Python 版的优先级挑一个无水印可播地址。
pub fn select_video_url(video: &Value) -> String {
    // 1) bit_rate 里挑「最高可用档」（高度优先、码率次之，跳过 H.265）。
    //
    // ★ 2026-12-04 画质：原来这一步排在 `play_addr` 之后，而 `play_addr` 是上游
    // 开播时定好的默认档（实测多为 1080p，但也出现过 720p），且 `bit_rate` 顺序
    // 不保证从高到低 —— 先到先得会稳定拿到中间档。现在统一按分辨率取最高，
    // 并优先 `format=mp4`（渐进式，`<video src>` 直接可拖进度）。
    // 优先 `format=mp4`（渐进式，自带音轨，`<video src>` 可直接拖动进度）。
    // 没有 mp4 档时退回任意非 H.265 的最高档。
    let progressive = best_bit_rate(video, Some("mp4")).or_else(|| best_bit_rate(video, None));
    if let Some(rate) = progressive {
        let url = first_url(&rate.get("play_addr").cloned().unwrap_or(Value::Null));
        if !url.is_empty() {
            return clean_video_download_url(&url);
        }
    }
    // 2) play_addr（上游默认档）
    //
    // ★ 2026-12-04：这里以前是「带水印就丢掉」，但 `clean_video_download_url`
    // 本来就能把 `playwm` → `play`、`watermark=1` → `0`。结果是：只有水印直链的
    // 视频被整条判成「没有可播地址」，卡片直接黑掉。现在一律清洗后使用。
    if let Some(addr) = video.get("play_addr") {
        let url = first_url(addr);
        if !url.is_empty() {
            return clean_video_download_url(&url);
        }
    }
    // 3) 兜底
    for key in ["play_addr_h264", "play_addr_lowbr", "download_addr"] {
        let url = first_url(&video.get(key).cloned().unwrap_or(Value::Null));
        if !url.is_empty() {
            return clean_video_download_url(&url);
        }
    }
    String::new()
}

/// 按设置页的「下载质量」挑一个直链。
///
/// ★ 2026-12-04 全量 bug 排查：设置页「下载质量」下拉（`settings-view-*.js`
/// 的 auto/highest/h264/4k/2k/1080p/720p/480p/smallest）只是把值存进
/// `config.download_quality`，**下载链路从来不读它** —— `pick_media_url`
/// 永远用 `recommended_video` 里已经定好的那一条（最高非 H.265 档），
/// 于是「选了 720p 却下载 1080p」「选了 4K 却和自动一样」这类预期落空。
///
/// 这里按档位上限在 `video.bit_rate[]` 里重挑：`4k/2k/1080p/720p/480p`
/// 取「不超过该高度的最高档」，`smallest` 取最低档，`h264` 只认渐进式 mp4。
/// 请求的档位在上游不存在时退回 `select_video_url`（最高可用），而不是报错。
pub fn select_video_url_for_quality(video: &Value, quality: &str) -> String {
    let q = quality.trim().to_ascii_lowercase();
    match q.as_str() {
        "" | "auto" | "highest" => return select_video_url(video),
        _ => {}
    }
    let Some(rates) = video.get("bit_rate").and_then(|v| v.as_array()) else {
        return select_video_url(video);
    };
    let h264_only = q == "h264";
    let cap: Option<u64> = match q.as_str() {
        "4k" => Some(2160),
        "2k" => Some(1440),
        "1080p" => Some(1080),
        "720p" => Some(720),
        "480p" => Some(480),
        _ => None,
    };
    let smallest = q == "smallest";
    // 达标档（`level <= cap`）里取最高；一条都没有时用全量里最低的那档，
    // 而不是退回 `select_video_url` 的最高档 —— 用户要 480p 却给 1080p
    // 比给一个接近的 540p 更糟（流量和清晰度都反了）。
    //
    // ★ 这里**不整体跳过 H.265**：`select_video_url` 跳过 HEVC 是因为
    // WebView2 播不了，但下载只是把文件写盘，HEVC 反而更省体积。实测推荐流
    // 8 条视频的 `bit_rate[]` 全是 `is_h265:1` —— 若照搬播放器的过滤条件，
    // 「下载质量」在任何一条视频上都不会有任何效果（四档下载出同一份文件）。
    // 同档位同时有 H.264 与 H.265 时优先 H.264（兼容性更好），见 `rank_better`。
    let mut under_cap: Option<(u64, bool, u64, String)> = None;
    let mut lowest: Option<(u64, bool, u64, String)> = None;
    for rate in rates {
        let is_h265 = truthy(rate.get("is_h265"));
        if h264_only && is_h265 {
            continue;
        }
        if let Some(fmt) = rate.get("format").and_then(|v| v.as_str()) {
            if fmt != "mp4" && fmt != "dash" {
                continue;
            }
        }
        let play_addr = rate.get("play_addr").cloned().unwrap_or(Value::Null);
        let url = first_url(&play_addr);
        if url.is_empty() {
            continue;
        }
        let level = play_addr_level(&play_addr);
        let bit_rate = rate.get("bit_rate").and_then(|v| v.as_u64()).unwrap_or(0);
        let url = clean_video_download_url(&url);
        let cand = (level, !is_h265, bit_rate, url);
        let lower = match lowest {
            None => true,
            Some(ref cur) => rank_better(&cand, cur, true),
        };
        if lower {
            lowest = Some(cand.clone());
        }
        if let Some(c) = cap {
            if level > c {
                continue;
            }
        }
        let better = match under_cap {
            None => true,
            Some(ref cur) => rank_better(&cand, cur, smallest),
        };
        if better {
            under_cap = Some(cand);
        }
    }
    if let Some((_, _, _, url)) = under_cap {
        return url;
    }
    if let Some((_, _, _, url)) = lowest {
        return url;
    }
    select_video_url(video)
}

/// 档位高度。**不能用 `play_addr.height` 直接当档位** —— 竖屏视频里它是长边
/// （实测 720p 竖屏 `height=1280, width=720, res_enum=720`），拿它跟 720 比会把
/// 合法档位误判成超标。优先 `res_enum`，退两侧短边，最后才用长边。
fn play_addr_level(addr: &Value) -> u64 {
    if let Some(v) = addr.get("res_enum").and_then(|v| v.as_u64()) {
        if v > 0 {
            return v;
        }
    }
    let h = addr.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
    let w = addr.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
    match (h, w) {
        (0, 0) => 0,
        (0, w) => w,
        (h, 0) => h,
        // 竖屏 720p 是 1280x720，短边才是档位；横屏 1080p 是 1920x1080 同理。
        (h, w) => h.min(w),
    }
}

/// 两个候选谁更好。`want_low` 为真时反过来取更低档（`smallest` 用）。
/// 同档位优先 H.264（`h264` 标记为 true 的那个），再按码率。
fn rank_better(cand: &(u64, bool, u64, String), cur: &(u64, bool, u64, String), want_low: bool) -> bool {
    let (cl, ch264, cb, _) = *cand;
    let (pl, ph264, pb, _) = *cur;
    if cl != pl {
        return if want_low { cl < pl } else { cl > pl };
    }
    if ch264 != ph264 {
        return ch264;
    }
    if cb != pb {
        return if want_low { cb < pb } else { cb > pb };
    }
    false
}

pub fn is_watermark_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("playwm") || lower.contains("watermark=1") || lower.contains("/aweme/v1/playwm")
}

pub fn clean_video_download_url(url: &str) -> String {
    url.trim().replace("watermark=1", "watermark=0").replace("playwm", "play")
}

/// 从 `bit_rate[]` 里挑「最高可用档」的条目。
///
/// `want_format`：`Some("mp4")` 只挑渐进式（自带音轨，能直接给 `<video src>`）；
/// `Some("dash")` 只挑 DASH 分片；`None` 不限。
///
/// 为什么需要它：原来 `dash_video_url` 是「遇到第一条 dash 就用」，而抖音下发的
/// `bit_rate` 长度在 21–27 之间，顺序并不保证从高到低（实测同一 aweme 里
/// `normal_1080_0/1080_1_1/normal_720_0/normal_540_0` 交错排列），
/// 于是经常拿到 720p 甚至 576p 的分片。这里统一按「高度优先、码率次之」排序。
///
/// 只挑非 H.265：WebView2 不带 HEVC 解码器（`hvc1/hev1` 的 `canPlayType` 为空），
/// 给了也播不了，反而会黑屏或退回软解。
fn best_bit_rate<'a>(video: &'a Value, want_format: Option<&str>) -> Option<&'a Value> {
    let Value::Array(rates) = video.get("bit_rate")? else {
        return None;
    };
    let mut best: Option<(u64, u64, &Value)> = None;
    for rate in rates {
        if truthy(rate.get("is_h265")) {
            continue;
        }
        if let Some(want) = want_format {
            if rate.get("format").and_then(|v| v.as_str()) != Some(want) {
                continue;
            }
        }
        let play_addr = rate.get("play_addr").cloned().unwrap_or(Value::Null);
        if first_url(&play_addr).is_empty() {
            continue;
        }
        let height = play_addr.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
        // 抖音的 `bit_rate` 数值就是码率（bps），同分辨率档位里取最高的那个。
        let bit_rate = rate.get("bit_rate").and_then(|v| v.as_u64()).unwrap_or(0);
        let better = match best {
            None => true,
            Some((h, b, _)) => height > h || (height == h && bit_rate > b),
        };
        if better {
            best = Some((height, bit_rate, rate));
        }
    }
    best.map(|(_, _, rate)| rate)
}

/// 抖音的布尔字段（`is_h265` 等）实际下发的是整数 `0`/`1`，少数接口是 `true`/`false`。
///
/// ★ 2026-12-04 实测抓包：`"is_h265": 0` / `"is_h265": 1`（JSON number）。
/// 原来用 `as_bool()` 读，对整数恒返回 `None` ⇒ `unwrap_or(false)` ⇒
/// **所有 H.265 档都被当成 H.264 放行**，选流直接命中 4K HEVC
/// （`adapt_lowest_4_1`, h=3840）。WebView2 不带 HEVC 解码器 ⇒ 黑屏或退软解。
/// 这个缺陷在旧代码里也存在（`select_video_url` 的同一个 `as_bool()`）。
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(false),
        Some(Value::String(s)) => {
            let s = s.trim();
            s == "1" || s.eq_ignore_ascii_case("true")
        }
        _ => false,
    }
}

/// 取某个 `play_addr` 里的视频 id（`uri`）。
///
/// ★ 2026-12-04 画质问题的关键：前端 `rl(e)` 会读 `play_addr_uri`（或
/// `play_addr.uri`）拼官方地址
/// `https://www.douyin.com/aweme/v1/play/?video_id=<uri>&ratio=<height>p&line=0`，
/// 由服务端按 `ratio` 现挑码率；拿不到 uri 时只能退回上游给的直链，
/// 而直链是开播时固定好的默认档 —— 这就是「画质不如网页播放器」的机制。
/// 后端以前完全没透传这个字段（`rl` 恒为空），这里补上。
fn play_addr_uri(addr: &Value) -> String {
    if let Some(uri) = addr.get("uri").and_then(|v| v.as_str()) {
        let uri = uri.trim();
        if !uri.is_empty() {
            return uri.to_string();
        }
    }
    String::new()
}

/// 取本条视频的「官方播放 id」，供前端拼 `aweme/v1/play/?video_id=…&ratio=…p`。
///
/// 优先从最高可用码率档里取（同一条视频各档 uri 通常相同，但低档缺失时不至于拿空），
/// 再退回 `video.play_addr.uri`，最后退回 `video.uri`。
fn play_addr_uri_value(video: &Value, selected_url: &str) -> String {
    if let Some(rate) = best_bit_rate(video, None) {
        let uri = play_addr_uri(&rate.get("play_addr").cloned().unwrap_or(Value::Null));
        if !uri.is_empty() {
            return uri;
        }
    }
    let uri = play_addr_uri(&video.get("play_addr").cloned().unwrap_or(Value::Null));
    if !uri.is_empty() {
        return uri;
    }
    // 直链里其实也带着 video_id 段（`/video/tos/cn/tos-cn-ve-15/<id>/`），
    // 但格式不稳定，宁可留空让前端走直链，也不猜一个错的。
    let _ = selected_url;
    String::new()
}

fn dash_video_url(video: &Value) -> String {
    if let Some(rate) = best_bit_rate(video, Some("dash")) {
        let play_addr = rate.get("play_addr").cloned().unwrap_or(Value::Null);
        if let Some(Value::Array(list)) = play_addr.get("url_list") {
            for item in list {
                if let Some(url) = item.as_str() {
                    if url.contains("media-video") {
                        return url.to_string();
                    }
                }
            }
        }
        let url = first_url(&play_addr);
        if !url.is_empty() {
            return url;
        }
    }
    String::new()
}

fn dash_audio_url(video: &Value) -> String {
    if let Some(Value::Array(rates)) = video.get("bit_rate_audio") {
        for rate in rates {
            let urls = rate.get("audio_meta").and_then(|m| m.get("url_list")).cloned().unwrap_or(Value::Null);
            for key in ["main_url", "backup_url", "fallback_url"] {
                if let Some(text) = urls.get(key).and_then(|v| v.as_str()) {
                    if !text.trim().is_empty() {
                        return text.trim().to_string();
                    }
                }
            }
        }
    }
    String::new()
}

/// 「带货/购物车」锚点判定。
///
/// ★ 2026-12-11 实测：web tab/feed 的 `status` 里**根本没有** `with_goods` /
/// `with_fusion_goods`（36 条样本全为 None），所以前端原来那套
/// `_b(e)=status.with_goods||with_fusion_goods` 永远不会命中 —— 开关形同虚设。
/// 真正带商品的位置是顶层 `anchor_info`（`{type, title, title_tag, extra, icon}`），
/// `extra` 是 JSON **字符串**（少数接口是对象），里面出现
/// `product_id` / `promotion_id` / `elastic_title` / `shop_draft_id` 就是商品锚点；
/// 同一条 `anchor_info` 也承载 POI（`poi_id/poi_name`，type=2，`is_life_item=true`）
/// 和游戏推广（`game_id`，type=13017/14），那两类**不是**带货，不能一起杀。
///
/// `is_ad` 取 `is_ads`（实测恒为 false，仍透传以免以后下发）+ `raw_ad_data` 非空
/// + `ad_aweme_source=1`（实测真实会出现的广告来源标记）。
fn anchor_goods_info(aweme: &Value) -> (bool, String, String, String) {
    let Some(anchor) = aweme.get("anchor_info").filter(|v| v.is_object()) else {
        return (false, String::new(), String::new(), String::new());
    };
    let extra = match anchor.get("extra") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
        Some(value) => value.clone(),
        None => Value::Null,
    };
    const GOODS_KEYS: [&str; 6] = [
        "product_id",
        "promotion_id",
        "product_title",
        "elastic_title",
        "shop_draft_id",
        "product_price",
    ];
    let is_goods = extra
        .as_object()
        .map(|map| GOODS_KEYS.iter().any(|key| map.get(*key).is_some()))
        .unwrap_or(false);
    let title = anchor.get("title").and_then(|v| v.as_str()).unwrap_or_default().trim().to_string();
    // `elastic_title` 是商品短名（实测「防滑保暖手套」），比 `title` 更适合直接展示。
    let goods_title = extra
        .get("elastic_title")
        .or_else(|| extra.get("product_title"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let title_tag = anchor
        .get("title_tag")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    (is_goods, title, goods_title, title_tag)
}

/// 文案里的 `@某人`（参考项目 `aweme.mentions()`）：`text_extra` 里
/// `type == 0`、带 `sec_uid`、且 `desc` 对应位置真的是 `@昵称` 的那几条。
///
/// `start`/`end` 是上游给的 **UTF-16 码元**偏移（和评论的 `text_extra` 同口径），
/// 原样回给前端 —— JS 的字符串下标就是 UTF-16，拿到就能 `slice`，不用再换算。
/// 另附 `byte_start`/`byte_end`（UTF-8 字节，Rust 侧切片用，也方便日志定位）。
///
/// 三道过滤都是必须的，缺一条就会链错人：
/// 1. `type != 0` 的是话题/搜索词（`#风景` 也带 `text_extra`，只是没有 `sec_uid`）；
/// 2. 偏移落在代理对中间（emoji 只占半个）时映射不出字节位置，直接放弃 ——
///    宁可不给链接，也不要链到另一个人；
/// 3. 切片首字符必须是 `@`、且后面不是空白：上游偶尔给整段文案的偏移。
pub fn mentions_of(aweme: &Value) -> Vec<Value> {
    let desc = aweme.get("desc").and_then(|v| v.as_str()).unwrap_or("");
    if desc.is_empty() {
        return Vec::new();
    }
    let Some(extra) = aweme.get("text_extra").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    if extra.is_empty() {
        return Vec::new();
    }
    // 码元下标 → 字节位置。代理对的第二个码元填 -1（那里没有字符边界）。
    let mut offsets: Vec<i64> = Vec::with_capacity(desc.len() + 1);
    for (byte, ch) in desc.char_indices() {
        offsets.push(byte as i64);
        if ch as u32 > 0xFFFF {
            offsets.push(-1);
        }
    }
    offsets.push(desc.len() as i64);

    let mut out = Vec::new();
    for item in extra {
        if item.get("type").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
            continue;
        }
        let sec_uid = item
            .get("sec_uid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if sec_uid.is_empty() {
            continue;
        }
        let (Some(u_start), Some(u_end)) = (
            item.get("start").and_then(|v| v.as_i64()),
            item.get("end").and_then(|v| v.as_i64()),
        ) else {
            continue;
        };
        if u_start < 0 || u_end <= u_start || u_end as usize >= offsets.len() {
            continue;
        }
        let (start, end) = (
            offsets[u_start as usize],
            offsets[u_end as usize],
        );
        if start < 0 || end <= start {
            continue;
        }
        let (start, end) = (start as usize, end as usize);
        if !desc.is_char_boundary(start) || !desc.is_char_boundary(end) {
            continue;
        }
        let text = &desc[start..end];
        if !text.starts_with('@') || text[1..].trim().is_empty() {
            continue;
        }
        out.push(json!({
            "start": u_start,
            "end": u_end,
            "byte_start": start,
            "byte_end": end,
            "text": text,
            "sec_uid": sec_uid,
        }));
    }
    out
}

/// 文案里可点的片段：`#话题` 与 `@某人`（参考项目 `desc_links.go::splitDescLinks`）。
///
/// 参考实现是一条正则 `https?://[^\s\p{Z}]+|[#@][^\s\p{Z}#@，。！？、：；,.!?:;…]+`
/// 加两条特判。我们不加 `regex` 依赖（它会拖进来一棵编译期很重的树），
/// 手写一个等价扫描：URL 整段吃掉（否则 `https://x.com/@user` 里的 `@` 会
/// 变成一个人），其余只认 `#` / `@` 开头的片段，遇到空白和标点就收尾。
///
/// 两道必须的过滤：
/// 1. `@` 前面紧挨着字母/数字/`. _ % + -` 的是**邮箱**（`a@b.com`），跳过；
/// 2. 落在 `mentions` 覆盖范围内的位置不再当纯文本扫，直接用上游的 `sec_uid`。
///
/// 返回值同时给 UTF-16 码元偏移（`start`/`end`，前端 `slice` 直接可用）和
/// UTF-8 字节偏移（`byte_start`/`byte_end`）。
pub fn desc_links_of(desc: &str, mentions: &[Value]) -> Vec<Value> {
    if desc.is_empty() {
        return Vec::new();
    }
    // 字节位置 → UTF-16 码元位置（只填字符边界，其余 usize::MAX）。
    let mut u16_at = vec![usize::MAX; desc.len() + 1];
    let mut u16 = 0usize;
    for (byte, ch) in desc.char_indices() {
        u16_at[byte] = u16;
        u16 += ch.len_utf16();
    }
    u16_at[desc.len()] = u16;

    // 上游给的 mention 区间。`text_extra` 的顺序**不保证**按位置，参考项目也是先
    // `SortStableFunc(by Start)` 再扫（`desc_links.go`），这里照做；排完再丢重叠的。
    let mut raw_spans: Vec<(usize, usize, String)> = Vec::new();
    for m in mentions {
        let (Some(s), Some(e)) = (
            m.get("byte_start").and_then(|v| v.as_u64()),
            m.get("byte_end").and_then(|v| v.as_u64()),
        ) else {
            continue;
        };
        let (s, e) = (s as usize, e as usize);
        let sec_uid = m.get("sec_uid").and_then(|v| v.as_str()).unwrap_or("");
        if sec_uid.is_empty() || e <= s || e > desc.len() {
            continue;
        }
        if !desc.is_char_boundary(s) || !desc.is_char_boundary(e) {
            continue;
        }
        if !desc[s..].starts_with('@') {
            continue;
        }
        raw_spans.push((s, e, sec_uid.to_string()));
    }
    raw_spans.sort_by_key(|x| x.0);
    let mut spans: Vec<(usize, usize, String)> = Vec::with_capacity(raw_spans.len());
    for span in raw_spans {
        // 与上一段重叠就丢：两段 @ 交叠时切出来的人是谁都说不准。
        if span.0 < spans.last().map(|x| x.1).unwrap_or(0) {
            continue;
        }
        spans.push(span);
    }

    let mut out: Vec<Value> = Vec::new();

    let push_link = |start: usize, end: usize, sec_uid: &str, out: &mut Vec<Value>| {
        let text = &desc[start..end];
        let kind = if text.starts_with('@') { "mention" } else { "topic" };
        out.push(json!({
            "kind": kind,
            "start": u16_at[start],
            "end": u16_at[end],
            "byte_start": start,
            "byte_end": end,
            "text": text,
            "sec_uid": sec_uid,
            // 话题没有 sec_uid，点它应当走搜索；这里给前端一个明确的动作名。
            "action": if kind == "topic" { "search" } else { "user" },
        }));
    };

    // 扫一段纯文本：[from, to)。遇到 URL 整段跳过。
    let scan_plain = |from: usize, to: usize, out: &mut Vec<Value>| {
        let mut i = from;
        while i < to {
            let rest = &desc[i..to];
            if rest.starts_with("http://") || rest.starts_with("https://") {
                // 整条 URL 吃掉：它是可点的，但不是我们要的 #/@ 链接，
                // 关键是别让里面的 `@` 被当成一个人。
                let mut j = i;
                for (off, ch) in rest.char_indices() {
                    if ch.is_whitespace() {
                        break;
                    }
                    j = i + off + ch.len_utf8();
                }
                i = j.max(desc[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(to));
                continue;
            }
            let Some(first) = rest.chars().next() else {
                break;
            };
            if first != '#' && first != '@' {
                i += first.len_utf8();
                continue;
            }
            // 收尾：空白或标点（`#`/`@` 本身也收尾，`#a@b` 是两个 token）。
            let mut j = i + first.len_utf8();
            for ch in desc[j..to].chars() {
                if ch.is_whitespace() || is_desc_sep(ch) {
                    break;
                }
                j += ch.len_utf8();
            }
            if j == i + first.len_utf8() {
                // 光秃秃的 `#` / `@`，没有内容。
                i = j;
                continue;
            }
            if first == '@' && is_email_prefix(desc, i) {
                i = j;
                continue;
            }
            push_link(i, j, "", out);
            i = j;
        }
    };

    let mut last = 0usize;
    for (s, e, sec_uid) in &spans {
        scan_plain(last, *s, &mut out);
        push_link(*s, *e, sec_uid, &mut out);
        last = *e;
    }
    scan_plain(last, desc.len(), &mut out);
    out
}

/// 文案分词里算「分隔符」的标点（照抄参考项目的字符集）。
fn is_desc_sep(ch: char) -> bool {
    matches!(
        ch,
        '#' | '@'
            | '，'
            | '。'
            | '！'
            | '？'
            | '、'
            | '：'
            | '；'
            | ','
            | '.'
            | '!'
            | '?'
            | ':'
            | ';'
            | '（'
            | '）'
            | '('
            | ')'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '《'
            | '》'
            | '<'
            | '>'
            | '"'
            | '“'
            | '”'
            | '‘'
            | '’'
    )
}

/// `@` 前面紧挨邮箱字符 → 这是邮箱，不是 @某人。
fn is_email_prefix(desc: &str, at: usize) -> bool {
    let Some(prev) = desc[..at].chars().next_back() else {
        return false;
    };
    prev.is_ascii_alphanumeric() || matches!(prev, '.' | '_' | '%' | '+' | '-')
}

/// 推荐流单条视频（对齐 `/api/recommended_feed` 的 videos[]）。
pub fn recommended_video(aweme: &Value) -> Option<Value> {
    let aweme_id = aweme.get("aweme_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    if aweme_id.is_empty() {
        return None;
    }
    // ★ 2026-12-04 图文作品：`video` 在图文作品里可能整个缺失（或只有 cover）。
    // 以前这里用 `aweme.get("video")?` 直接 `?`，图文作品会被整条丢弃 ——
    // 推荐流里一旦夹进图文/实况图，用户只会看到"少了一条"，且永远下载不到图集。
    // 改成容错取值，并在没有视频直链时走图片分支（`media_type="image"`）。
    let video = aweme.get("video").cloned().unwrap_or_else(|| json!({}));
    let selected = select_video_url(&video);
    // `images[]` 里每条可能是纯 URL 字符串，也可能是 `{url_list, video?}` 对象。
    // 「实况图（Live Photo）」的形态正是后者：同一张图配一段 `video`，
    // 设置页「实况图内容」两个开关决定下载时要不要把那段视频也落盘。
    // 以前这两个开关只在 `config.rs` 里有字段、没有任何下载逻辑读它 —— 是真实缺口。
    let mut images: Vec<String> = Vec::new();
    let mut live_photo_urls: Vec<String> = Vec::new();
    if let Some(list) = aweme.get("images").and_then(|v| v.as_array()) {
        for item in list {
            let url = if item.is_string() {
                item.as_str().unwrap_or_default().to_string()
            } else {
                first_url(item)
            };
            let url = url.trim().to_string();
            if url.is_empty() {
                continue;
            }
            images.push(url);
            if let Some(video) = item.get("video") {
                let live = select_video_url(video);
                if !live.is_empty() {
                    live_photo_urls.push(live);
                }
            }
        }
    }
    if selected.is_empty() && images.is_empty() {
        return None;
    }
    let cover = first_url(&video.get("cover").cloned().unwrap_or(Value::Null));
    let author = aweme.get("author").cloned().unwrap_or_else(|| json!({}));
    let statistics = aweme.get("statistics").cloned().unwrap_or_else(|| json!({}));
    let music = aweme.get("music").cloned().unwrap_or_else(|| json!({}));
    let bgm = first_url(&music.get("play_url").cloned().unwrap_or(Value::Null));

    // ★ 2026-11-22：透传合集信息（合集徽章需求的输入）。
    // 抖音 aweme 里的 `mix_info` 有两种形态：`{mix_id, mix_name, cover_url, ...}` 对象，
    // 或 `mix_id`/`mix_name` 分离字段（部分接口）。都归一化成 `mix_info` 对象；
    // 全空则 null（前端徽章逻辑在 mixId 为空时自动不渲染）。
    let mut mix_info = json!({});
    if let Some(obj) = aweme.get("mix_info").and_then(|v| v.as_object()) {
        // ★ 2026-12-12：**集数就在这里**，以前整块被丢掉。
        //
        // 实测（feed 12 条 / mix/aweme 14 集，真实 Cookie + webSign）：
        //   `mix_info.statis = {"current_episode":7,"updated_to_episode":39}`
        //      · `current_episode`    = **这条视频是第几集**（1 基）
        //      · `updated_to_episode` = 合集当前总集数
        //   `mix/aweme` 顶层另有 `item_id_to_episode` 把每个 aweme_id 映射到集数
        //   （authoritative，比 statis 更可靠，见 action_api::mix_items）。
        // 旧实现只搬 mix_id/mix_name/cover_url/type/statistics，`statis` 被丢掉，
        // 前端只能拿标题正则「第N集」去猜 —— 实测该合集 14 集标题里 0 集带「第N集」，
        // 于是「自动识别集数 / 正序倒序」全线失效。
        let statis = obj
            .get("statis")
            .or_else(|| obj.get("statistics"))
            .filter(|v| !v.is_null());
        let episode = statis
            .and_then(|s| s.get("current_episode"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let total_episodes = statis
            .and_then(|s| s.get("updated_to_episode"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        mix_info = json!({
            "mix_id": mix_info_str(obj.get("mix_id")),
            "mix_name": mix_info_str(obj.get("mix_name")),
            "cover_url": first_url(&obj.get("cover_url").cloned().unwrap_or(Value::Null)),
            "type": obj.get("type").cloned().unwrap_or(Value::Null),
            // 1 基集数（0 = 上游没给）。前端优先用它，标题正则只作兜底。
            "episode": episode,
            // 合集总集数（0 = 未知）。
            "total_episodes": total_episodes,
            // 双份别名：老前端读 `statistics`，新代码读 `statis`。
            "statis": statis.cloned().unwrap_or(Value::Null),
            "statistics": statis.cloned().unwrap_or(Value::Null),
        });
    } else {
        mix_info = json!({
            "mix_id": mix_info_str(aweme.get("mix_id")),
            "mix_name": mix_info_str(aweme.get("mix_name")),
            "cover_url": "",
            "type": Value::Null,
            "episode": 0,
            "total_episodes": 0,
            "statis": Value::Null,
            "statistics": Value::Null,
        });
    }
    let mix_has_content = {
        mix_info.get("mix_id").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
            || mix_info.get("mix_name").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
    };

    // ★ 2026-11-23：透传章节列表（进度条章节标记需求的输入）。
    // 实测 aweme 顶层 `chapter_list` 是数组或 null，元素固定 5 个键
    // `{desc, detail, points, timestamp, url}`：`timestamp` 是章节起点（毫秒），
    // 上游不给单章时长 → `end_time_ms` 用下一章起点补，末章收到 video.duration。
    // `chapter_bar_color` 实测恒为 null，仍原样透传以免上游以后下发。
    let video_duration_ms = count_value(video.get("duration"));
    let chapter_list = chapter_list_value(aweme, video_duration_ms);

    // ★ 2026-11-23：透传「作者自主声明」（播放器左下角小字需求的输入）。
    // 实测承载字段是 `risk_infos`（`{content, icon_url, risk_sink, type, vote, warn, warn_level}`）：
    // `warn=true` 且 `content` 非空时 `content` 直接就是展示文案，
    // 例：「作者声明：内容由 AI 生成」(type 44)、「作者声明：个人观点，仅供参考」(type 336)。
    // 需求里提到的 `seal_application` 在 65 条 tab/feed + 3 条 detail 样本里全部是 undefined
    // （web 接口不下发），仍保留一次兼容解析，字段真有值时优先用它。
    let author_declaration = declaration_value(aweme);

    // ★ 2026-12-11：带货/购物车 + 广告标记（前端「过滤带货/购物车作品」开关真正的输入）。
    // 见 `anchor_goods_info` 的注释：`status.with_goods` 在 web feed 里从来不下发。
    let (anchor_is_goods, anchor_title, anchor_goods_title, anchor_title_tag) =
        anchor_goods_info(aweme);
    // 广告：`is_ads` / `raw_ad_data` 实测恒为 false/null，但 `ad_aweme_source=1`
    // 在 96 条样本里出现过 2 次（且 `is_ads` 仍为 false）—— 它才是真实信号。
    let is_ad = truthy(aweme.get("is_ads"))
        || truthy(aweme.get("ad_aweme_source"))
        || aweme.get("raw_ad_data").map(|v| !v.is_null()).unwrap_or(false);
    // 高斯模糊封面：抖音原生就带一张已经降过采样的模糊图（uri 形如
    // `…~tplv-tsj2vxp0zn-gaosi:40.jpeg`），拿它当「空白区填充」比把 512px 封面
    // 放大 110% 干净得多，而且体积小、解码便宜。
    let gaussian_cover = first_url(&video.get("gaussian_cover").cloned().unwrap_or(Value::Null));

    // ★ 2026-12-14：文案里的 `@某人`（参考项目 `aweme.mentions()`）。
    //
    // 抖音的 `desc` 只是纯文本，`@甲` 点谁完全取决于 `text_extra` 里那条
    // `{type:0, start, end, sec_uid}`。没有它，前端只能拿昵称去搜 —— 同名账号
    // 一大把，点进去经常是另一个人。`start/end` 是 **UTF-16 码元**偏移（和评论
    // 的 `text_extra` 同一个口径），所以要先建「码元 → 字节」表；偏移落在
    // 代理对中间（emoji 只占半个）就当作没命中，宁可不链也不链错。
    let mentions = mentions_of(aweme);
    // 文案切分：`#话题` / `@某人` / 邮箱排除 / URL 整段跳过（参考 `splitDescLinks`）。
    // 前端拿到 links 就能直接渲染成可点片段，不用自己再写一遍分词。
    let desc_text = aweme.get("desc").and_then(|v| v.as_str()).unwrap_or("");
    let desc_links = desc_links_of(desc_text, &mentions);

    // 图文作品（`images` 非空且没有视频直链）→ `media_type="image"`，
    // `media_urls` 每条都带着自己的 `type`，前端 `as()`/`Ls()` 直接按 type 分派，
    // 下载侧 `pick_media_url(payload, "image")` 也能一次挑到图集里的每一张。
    let is_image = selected.is_empty() && !images.is_empty();
    let media_type = if is_image { "image" } else { "video" };
    let media_urls: Vec<Value> = if is_image {
        images
            .iter()
            .map(|u| json!({ "type": "image", "url": u }))
            .collect()
    } else {
        vec![json!({ "type": "video", "url": selected })]
    };

    Some(json!({
        "aweme_id": aweme_id,
        "desc": aweme.get("desc").and_then(|v| v.as_str()).unwrap_or_default(),
        "create_time": count_value(aweme.get("create_time")),
        "media_type": media_type,
        "raw_media_type": media_type,
        "media_urls": media_urls,
        "bgm_url": bgm,
        "cover_url": cover,
        "mix_info": if mix_has_content { mix_info } else { Value::Null },
        "chapter_list": chapter_list,
        "chapter_bar_color": aweme.get("chapter_bar_color").and_then(|v| v.as_str()).unwrap_or_default(),
        "author_declaration": author_declaration,
        "mentions": mentions,
        "desc_links": desc_links,
        "author": {
            "uid": author.get("uid").and_then(|v| v.as_str()).unwrap_or_default(),
            "nickname": author.get("nickname").and_then(|v| v.as_str()).unwrap_or_default(),
            "avatar_thumb": avatar_url(&author, &["avatar_thumb"]),
            "sec_uid": author.get("sec_uid").and_then(|v| v.as_str()).unwrap_or_default(),
        },
        "statistics": {
            "digg_count": count_value(statistics.get("digg_count")),
            "comment_count": count_value(statistics.get("comment_count")),
            "share_count": count_value(statistics.get("share_count")),
            "play_count": count_value(statistics.get("play_count")),
            "collect_count": count_value(statistics.get("collect_count")),
        },
        "status": aweme.get("status").cloned().unwrap_or_else(|| json!({})),
        // 前端 `_b(e)` 读这两个（`status.with_goods` 在 web 接口不下发，见
        // `anchor_goods_info`），保留 status 口径兼容旧数据，同时补上实测信号。
        "is_ad": is_ad,
        "anchor": json!({
            "is_goods": anchor_is_goods,
            "title": anchor_title,
            "goods_title": anchor_goods_title,
            "title_tag": anchor_title_tag,
        }),
        "video": {
            "cover": cover,
            "gaussian_cover": gaussian_cover,
            "dynamic_cover": first_url(&video.get("dynamic_cover").cloned().unwrap_or(Value::Null)),
            "origin_cover": first_url(&video.get("origin_cover").cloned().unwrap_or(Value::Null)),
            "play_addr": selected,
            // ★ 2026-12-04 画质：前端 `rl(e)` 读 `play_addr_uri`（兼容 `play_addr.uri`）
            // 拼官方 `aweme/v1/play/?video_id=…&ratio=<N>p&line=0` 由服务端按比例选流。
            // 后端以前没透传 → 前端只能退回固定档直链 → 画质低于网页播放器。
            "play_addr_uri": play_addr_uri_value(&video, &selected),
            "is_h265": truthy(video.get("is_h265")),
            "dash_addr": dash_video_url(&video),
            "audio_addr": dash_audio_url(&video),
            "preview_addr": first_url(&video.get("preview_addr").cloned().unwrap_or(Value::Null)),
            "play_addr_h264": first_url(&video.get("play_addr_h264").cloned().unwrap_or(Value::Null)),
            "play_addr_lowbr": first_url(&video.get("play_addr_lowbr").cloned().unwrap_or(Value::Null)),
            "download_addr": first_url(&video.get("download_addr").cloned().unwrap_or(Value::Null)),
            "width": count_value(video.get("width")),
            "height": count_value(video.get("height")),
            "duration": count_value(video.get("duration")),
            "duration_unit": "milliseconds",
            "ratio": video.get("ratio").and_then(|v| v.as_str()).unwrap_or_default(),
            "bit_rate": video.get("bit_rate").cloned().unwrap_or_else(|| json!([])),
            // 实况图（Live Photo）配的那段短视频；普通视频作品恒为空数组。
            // `live_photo_urls` 与 `images` 一一对齐（同一 index 是同一张图的实况段）。
            "live_photo_urls": live_photo_urls,
        },
        "music": {
            "id": music.get("id").and_then(|v| v.as_str()).unwrap_or_default(),
            "title": music.get("title").and_then(|v| v.as_str()).unwrap_or_default(),
            "author": music.get("author").and_then(|v| v.as_str()).unwrap_or_default(),
            "cover": first_url(&music.get("cover_large").cloned().unwrap_or(Value::Null)),
            "play_url": bgm,
        },
    }))
}

/// 视频详情（`/api/video_detail`、`/api/parse_link` 用）。
pub fn video_detail(aweme: &Value) -> Option<Value> {
    let base = recommended_video(aweme)?;
    let statistics = aweme.get("statistics").cloned().unwrap_or_else(|| json!({}));
    let video = aweme.get("video").cloned().unwrap_or_else(|| json!({}));
    let author = aweme.get("author").cloned().unwrap_or_else(|| json!({}));

    let mut detail = base.clone();
    if let Some(obj) = detail.as_object_mut() {
        obj.insert(
            "duration".into(),
            json!(count_value(video.get("duration"))),
        );
        obj.insert("duration_unit".into(), json!("milliseconds"));
        obj.insert("digg_count".into(), json!(count_value(statistics.get("digg_count"))));
        obj.insert("comment_count".into(), json!(count_value(statistics.get("comment_count"))));
        obj.insert("share_count".into(), json!(count_value(statistics.get("share_count"))));
        obj.insert(
            "is_liked".into(),
            json!(count_value(aweme.get("user_digged").or_else(|| aweme.get("is_liked"))) == 1),
        );
        obj.insert(
            "is_collected".into(),
            json!(count_value(aweme.get("is_collected").or_else(|| aweme.get("collect_stat"))) == 1),
        );
        obj.insert(
            "author".into(),
            json!({
                "nickname": author.get("nickname").and_then(|v| v.as_str()).unwrap_or_default(),
                "unique_id": author.get("uid").and_then(|v| v.as_str()).unwrap_or_default(),
                "sec_uid": author.get("sec_uid").and_then(|v| v.as_str()).unwrap_or_default(),
                "avatar_thumb": avatar_url(&author, &["avatar_thumb"]),
            }),
        );
        obj.insert("videos".into(), base["media_urls"].clone());
        obj.insert("images".into(), aweme.get("images").cloned().unwrap_or(Value::Null));
    }
    Some(detail)
}

/// 从 aweme 的 mix 字段取字符串（数字存取字符串都认）。
fn mix_info_str(value: Option<&Value>) -> String {
    match value {
        Some(v) if v.is_string() => v.as_str().unwrap_or_default().to_string(),
        Some(v) => v.to_string(),
        None => String::new(),
    }
}

/// 取纯字符串（非字符串一律当空，避免把对象 `to_string()` 后当文案显示）。
fn raw_str(value: Option<&Value>) -> String {
    value
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 章节列表：上游 `chapter_list` → `[{title, start_time_ms, end_time_ms, ...}]`。
///
/// 实测结构（web tab/feed、aweme/detail 一致）：数组或 null，元素固定 5 键
/// `{desc, detail, points, timestamp, url}`；`timestamp` 是毫秒起点，上游不给单章时长，
/// 因此 `end_time_ms` = 下一章 `timestamp`，末章 = `video.duration`。
/// 起点非 0 时（实测有 4500/122000 这种），前面那段不造伪章节，留给前端当「无章节区」。
fn chapter_list_value(aweme: &Value, video_duration_ms: i64) -> Value {
    let Some(items) = aweme.get("chapter_list").and_then(|v| v.as_array()) else {
        return Value::Null;
    };
    let mut chapters: Vec<Value> = Vec::new();
    for item in items {
        if !item.is_object() {
            continue;
        }
        let start = count_value(item.get("timestamp"));
        let title = raw_str(item.get("desc"));
        if title.is_empty() && start <= 0 {
            continue;
        }
        chapters.push(json!({
            "title": title,
            "desc": title,
            "detail": raw_str(item.get("detail")),
            "start_time_ms": start,
            // 下面统一补 end_time_ms
            "end_time_ms": Value::Null,
            "timestamp": start,
            "points": item.get("points").cloned().unwrap_or(Value::Null),
            "cover_url": raw_str(item.get("url")),
            "url": raw_str(item.get("url")),
        }));
    }
    if chapters.is_empty() {
        return Value::Null;
    }
    // 按起点排序（上游本就升序，防御式再排一次）后补每章终点。
    chapters.sort_by_key(|c| c.get("start_time_ms").and_then(|v| v.as_i64()).unwrap_or(0));
    let total = chapters.len();
    for index in 0..total {
        let end = if index + 1 < total {
            chapters[index + 1]
                .get("start_time_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        } else if video_duration_ms > 0 {
            video_duration_ms
        } else {
            0
        };
        if let Some(obj) = chapters[index].as_object_mut() {
            obj.insert("end_time_ms".into(), json!(end));
        }
    }
    Value::Array(chapters)
}

/// 从任意声明对象里挖一句可展示文案（上游不同链路字段名不统一，都试一遍）。
fn declaration_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    if let Some(items) = value.as_array() {
        for item in items {
            let text = declaration_text(item);
            if !text.is_empty() {
                return text;
            }
        }
        return String::new();
    }
    let Some(obj) = value.as_object() else {
        return String::new();
    };
    for key in [
        "content",
        "text",
        "desc",
        "title",
        "label",
        "declaration",
        "declaration_text",
        "statement",
        "wording",
    ] {
        let text = raw_str(obj.get(key));
        if !text.is_empty() {
            return text;
        }
    }
    // 再探一层（`seal_application.info.text` 这类套娃）
    for (_key, nested) in obj {
        if nested.is_object() || nested.is_array() {
            let text = declaration_text(nested);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

/// 作者自主声明：优先 `seal_application`（web 接口实测不下发，留着兜底），
/// 实际承载字段是 `risk_infos`（`warn=true` 且 `content` 非空）。
fn declaration_value(aweme: &Value) -> Value {
    if let Some(seal) = aweme.get("seal_application") {
        if !seal.is_null() {
            let text = declaration_text(seal);
            if !text.is_empty() {
                return json!({ "text": text, "source": "seal_application" });
            }
        }
    }
    if let Some(risk) = aweme.get("risk_infos").and_then(|v| v.as_object()) {
        let text = raw_str(risk.get("content"));
        if !text.is_empty() {
            return json!({
                "text": text,
                "source": "risk_infos",
                "type": count_value(risk.get("type")),
                "icon_url": raw_str(risk.get("icon_url")),
            });
        }
    }
    Value::Null
}

/// 评论对象（`/api/get_comments` 的 comments[]）。
pub fn comment_item(item: &Value) -> Value {
    let user = item.get("user").cloned().unwrap_or_else(|| json!({}));
    let sub_comments: Vec<Value> = item
        .get("reply_comment")
        .and_then(|v| v.as_array())
        .map(|list| list.iter().map(comment_item).collect())
        .unwrap_or_default();
    let sticker = item.get("sticker").cloned().unwrap_or(Value::Null);

    // 评论正文里的可点片段（@某人 / 网页 / 群邀请 / 搜索），参考
    // `comment_links.go`。上游 `text_extra` 缺省时退化为只扫裸 URL，
    // 所以这里总能给出数组（前端不必判空）。
    let text = item.get("text").and_then(|v| v.as_str()).unwrap_or_default();
    let extras: Vec<Value> = item
        .get("text_extra")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let links = crate::comment_links::links_json(text, &extras);

    json!({
        "cid": item.get("cid").and_then(|v| v.as_str()).unwrap_or_default(),
        "text": item.get("text").and_then(|v| v.as_str()).unwrap_or_default(),
        "create_time": count_value(item.get("create_time")),
        "user": {
            "uid": user.get("uid").and_then(|v| v.as_str()).unwrap_or_default(),
            "nickname": user.get("nickname").and_then(|v| v.as_str()).unwrap_or_default(),
            "avatar_thumb": avatar_url(&user, &["avatar_thumb"]),
            "sec_uid": user.get("sec_uid").and_then(|v| v.as_str()).unwrap_or_default(),
        },
        "digg_count": count_value(item.get("digg_count")),
        "user_digged": count_value(item.get("user_digged")) == 1,
        "reply_comment_total": count_value(item.get("reply_comment_total")),
        "sub_comments": if sub_comments.is_empty() { Value::Null } else { json!(sub_comments) },
        "reply_id": item.get("reply_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "reply_to_reply_id": item.get("reply_to_reply_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "reply_to_user_id": item.get("reply_to_user_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "reply_to_user_name": item.get("reply_to_username").and_then(|v| v.as_str()).unwrap_or_default(),
        "status": count_value(item.get("status")),
        "ip_label": item.get("ip_label").and_then(|v| v.as_str()).unwrap_or_default(),
        "sticker_url": if sticker.is_null() { String::new() } else { first_url(&sticker) },
        "links": links,
    })
}

/// 弹幕对象（`/api/get_danmaku` 的 danmaku[]）。
pub fn danmaku_item(item: &Value) -> Value {
    json!({
        "danmaku_id": item.get("danmaku_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "text": item.get("text").and_then(|v| v.as_str()).unwrap_or_default(),
        "offset_time": count_value(item.get("offset_time")),
        "user_id": item.get("user_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "digg_count": count_value(item.get("digg_count")),
    })
}

/// 从对象里安全取字符串。
pub fn str_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

/// 若 value 是 object 就返回它，否则空对象。
pub fn as_object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_value_handles_suffixes() {
        assert_eq!(count_value(Some(&json!(1234))), 1234);
        assert_eq!(count_value(Some(&json!("1.2w"))), 12_000);
        assert_eq!(count_value(Some(&json!("3.5k"))), 3_500);
        assert_eq!(count_value(Some(&json!("1,234"))), 1234);
        assert_eq!(count_value(None), 0);
    }

    #[test]
    fn first_url_prefers_url_list() {
        let value = json!({"url_list": ["https://a", "https://b"]});
        assert_eq!(first_url(&value), "https://a");
        let value = json!({"play_addr": {"url_list": ["https://c"]}});
        assert_eq!(first_url(&value), "https://c");
    }

    #[test]
    fn select_video_url_picks_highest_bit_rate_over_default_play_addr() {
        // 实测上游形态：`play_addr` 是默认档直链，`bit_rate[]` 顺序不保证从高到低。
        let video = json!({
            "play_addr": {"url_list": ["https://v/default.mp4"]},
            "bit_rate": [
                {"format": "mp4", "bit_rate": 1_000_000, "play_addr": {"height": 576, "url_list": ["https://v/576.mp4"]}},
                {"format": "mp4", "bit_rate": 3_000_000, "play_addr": {"height": 1080, "url_list": ["https://v/1080.mp4"]}},
                {"format": "mp4", "bit_rate": 2_000_000, "play_addr": {"height": 720, "url_list": ["https://v/720.mp4"]}}
            ]
        });
        assert_eq!(select_video_url(&video), "https://v/1080.mp4");
    }

    #[test]
    fn select_video_url_skips_h265() {
        let video = json!({
            "play_addr": {"url_list": ["https://v/default.mp4"]},
            "bit_rate": [
                {"format": "mp4", "is_h265": true, "play_addr": {"height": 2160, "url_list": ["https://v/4k-h265.mp4"]}},
                {"format": "mp4", "play_addr": {"height": 1080, "url_list": ["https://v/1080.mp4"]}}
            ]
        });
        // WebView2 不带 HEVC 解码器，绝不能选 h265 档。
        assert_eq!(select_video_url(&video), "https://v/1080.mp4");
    }

    #[test]
    fn select_video_url_skips_h265_when_flag_is_integer() {
        // ★ 线上真实形态：`is_h265` 是 JSON 整数 0/1，不是布尔值。
        // 旧代码用 `as_bool()` 读，对整数恒 None ⇒ 4K HEVC 档被当成 H.264 放行。
        let video = json!({
            "bit_rate": [
                {"format": "mp4", "is_h265": 1, "gear_name": "adapt_lowest_4_1",
                 "play_addr": {"height": 3840, "url_list": ["https://v/4k-hevc.mp4"]}},
                {"format": "mp4", "is_h265": 0, "gear_name": "normal_1080_0",
                 "play_addr": {"height": 1920, "url_list": ["https://v/1080-h264.mp4"]}}
            ]
        });
        assert_eq!(select_video_url(&video), "https://v/1080-h264.mp4");
    }

    #[test]
    fn truthy_reads_int_bool_and_string() {
        assert!(truthy(Some(&json!(1))));
        assert!(!truthy(Some(&json!(0))));
        assert!(truthy(Some(&json!(true))));
        assert!(!truthy(Some(&json!(false))));
        assert!(truthy(Some(&json!("1"))));
        assert!(truthy(Some(&json!("TRUE"))));
        assert!(!truthy(Some(&json!("0"))));
        assert!(!truthy(None));
    }

    #[test]
    fn play_addr_uri_is_exposed_for_ratio_selection() {
        let aweme = json!({
            "aweme_id": "123",
            "video": {
                "play_addr": {"uri": "v0200fallback", "url_list": ["https://v/p.mp4"]},
                "bit_rate": [
                    {"format": "mp4", "play_addr": {"height": 1080, "uri": "v0200best", "url_list": ["https://v/1080.mp4"]}}
                ]
            }
        });
        let video = recommended_video(&aweme).expect("video");
        // 前端 rl(e) 读它拼 aweme/v1/play/?video_id=…&ratio=1080p&line=0
        assert_eq!(video["video"]["play_addr_uri"], "v0200best");
    }

    #[test]
    fn recommended_video_exposes_anchor_goods_and_gaussian_cover() {
        // 2026-12-11 实测样本：带货作品的信号只在 `anchor_info.extra` 里，
        // `extra` 还是 JSON 字符串；`status.with_goods` 恒为 None。
        let aweme = json!({
            "aweme_id": "555",
            "video": {
                "play_addr": {"url_list": ["https://v/p.mp4"]},
                "gaussian_cover": {"url_list": ["https://p/gaosi.jpeg"]}
            },
            "anchor_info": {
                "type": 6,
                "title": "商品",
                "title_tag": "购物",
                "extra": "{\"promotion_id\":\"3650580941333783781\",\"product_id\":\"3650299893639152330\",\"elastic_title\":\"防滑保暖手套\"}"
            }
        });
        let video = recommended_video(&aweme).expect("video");
        assert_eq!(video["anchor"]["is_goods"], true);
        assert_eq!(video["anchor"]["goods_title"], "防滑保暖手套");
        assert_eq!(video["video"]["gaussian_cover"], "https://p/gaosi.jpeg");
        // POI（type=2，只有 poi_id）不能被当成带货误杀。
        let poi = json!({
            "aweme_id": "556",
            "video": {"play_addr": {"url_list": ["https://v/p.mp4"]}},
            "anchor_info": {"type": 2, "extra": {"poi_id": "6601", "poi_name": "中华广场"}}
        });
        // 游戏推广（type=13017）也不是带货。
        let game = json!({
            "aweme_id": "557",
            "video": {"play_addr": {"url_list": ["https://v/p.mp4"]}},
            "anchor_info": {"type": 13017, "extra": {"simple_game_info_msg": "[]"}}
        });
        for aweme in [poi, game] {
            let video = recommended_video(&aweme).expect("video");
            assert_eq!(video["anchor"]["is_goods"], false, "{} 不该判成带货", aweme["aweme_id"]);
        }
        // 广告：`is_ads` 恒 false，真实信号是 `ad_aweme_source=1`。
        let ad = json!({
            "aweme_id": "558",
            "is_ads": false,
            "ad_aweme_source": 1,
            "video": {"play_addr": {"url_list": ["https://v/p.mp4"]}}
        });
        assert_eq!(recommended_video(&ad).expect("video")["is_ad"], true);
    }

    #[test]
    fn recommended_video_keeps_image_posts_instead_of_dropping_them() {
        // ★ 图文作品：`video` 缺失或没有可播地址，但 `images[]` 有内容。
        // 旧代码 `let video = aweme.get("video")?;` + `select_video_url` 为空就
        // `return None` —— 图文作品在推荐流里被整条丢弃，永远下载不到图集。
        let aweme = json!({
            "aweme_id": "777",
            "desc": "九宫格",
            "images": [
                {"url_list": ["https://p/1.jpg"]},
                {"url_list": ["https://p/2.jpg"]}
            ]
        });
        let video = recommended_video(&aweme).expect("图文作品不该被丢弃");
        assert_eq!(video["media_type"], "image");
        assert_eq!(video["raw_media_type"], "image");
        let urls: Vec<&str> = video["media_urls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["url"].as_str().unwrap())
            .collect();
        assert_eq!(urls, vec!["https://p/1.jpg", "https://p/2.jpg"]);
    }

    #[test]
    fn recommended_video_exposes_live_photo_segments() {
        // 实况图：`images[i]` 里带 `video`，其直链要在 `video.live_photo_urls` 里
        // 与 `media_urls[i]` 一一对齐，下载侧才能按「实况图内容」开关成对落盘。
        let aweme = json!({
            "aweme_id": "888",
            "images": [
                {
                    "url_list": ["https://p/live1.jpg"],
                    "video": {"play_addr": {"url_list": ["https://p/live1.mp4"]}}
                },
                {"url_list": ["https://p/plain2.jpg"]}
            ]
        });
        let video = recommended_video(&aweme).expect("实况图作品");
        assert_eq!(video["media_type"], "image");
        let live: Vec<&str> = video["video"]["live_photo_urls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(live, vec!["https://p/live1.mp4"]);
    }

    #[test]
    fn recommended_video_still_drops_posts_with_no_media_at_all() {
        // 既没有视频直链也没有图片 ⇒ 仍然丢弃（回归保护，别把空作品塞进流里）。
        let aweme = json!({ "aweme_id": "999", "video": { "cover": {"url_list": ["https://p/c.jpg"]} } });
        assert!(recommended_video(&aweme).is_none());
    }

    #[test]
    fn dash_video_url_prefers_highest_dash_tier() {
        let video = json!({
            "bit_rate": [
                {"format": "dash", "play_addr": {"height": 576, "url_list": ["https://v/576/media-video"]}},
                {"format": "dash", "play_addr": {"height": 1080, "url_list": ["https://v/1080/media-video"]}},
                {"format": "mp4", "play_addr": {"height": 2160, "url_list": ["https://v/4k.mp4"]}}
            ]
        });
        assert_eq!(dash_video_url(&video), "https://v/1080/media-video");
    }

    #[test]
    fn recommended_video_builds_contract() {
        let aweme = json!({
            "aweme_id": "123",
            "desc": "hello",
            "video": {
                "play_addr": {"url_list": ["https://v/playwm/x.mp4"]},
                "cover": {"url_list": ["https://img/cover.jpg"]},
                "duration": 15000,
                "width": 720,
                "height": 1280
            },
            "author": {"uid": "9", "nickname": "n", "sec_uid": "s", "avatar_thumb": {"url_list": ["https://img/a.jpg"]}},
            "statistics": {"digg_count": 10, "comment_count": 2, "share_count": 1}
        });
        let video = recommended_video(&aweme).expect("video");
        assert_eq!(video["aweme_id"], "123");
        assert_eq!(video["media_urls"][0]["type"], "video");
        // playwm 会被替换成 play，且 watermark=1 → 0
        assert!(video["media_urls"][0]["url"].as_str().unwrap().contains("/play/"));
        assert_eq!(video["statistics"]["digg_count"], 10);
    }

    #[test]
    fn chapter_list_derives_end_time_from_next_start() {
        let aweme = json!({
            "aweme_id": "123",
            "video": {
                "play_addr": {"url_list": ["https://v/play/x.mp4"]},
                "duration": 100000
            },
            "chapter_list": [
                {"desc": "引言", "detail": "", "points": null, "timestamp": 0, "url": "https://img/a.jpg"},
                {"desc": "结语", "detail": "总结", "points": null, "timestamp": 60000, "url": ""}
            ]
        });
        let video = recommended_video(&aweme).expect("video");
        let chapters = video["chapter_list"].as_array().expect("chapters");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["title"], "引言");
        assert_eq!(chapters[0]["start_time_ms"], 0);
        assert_eq!(chapters[0]["end_time_ms"], 60000);
        assert_eq!(chapters[1]["title"], "结语");
        assert_eq!(chapters[1]["detail"], "总结");
        // 末章收到视频总时长
        assert_eq!(chapters[1]["end_time_ms"], 100000);
    }

    #[test]
    fn chapter_list_null_stays_null() {
        let aweme = json!({
            "aweme_id": "123",
            "video": {"play_addr": {"url_list": ["https://v/play/x.mp4"]}, "duration": 1000},
            "chapter_list": null
        });
        let video = recommended_video(&aweme).expect("video");
        assert!(video["chapter_list"].is_null());
    }

    #[test]
    fn declaration_prefers_risk_infos_content() {
        let aweme = json!({
            "aweme_id": "123",
            "video": {"play_addr": {"url_list": ["https://v/play/x.mp4"]}, "duration": 1000},
            "risk_infos": {
                "content": "作者声明：内容由 AI 生成",
                "icon_url": "https://img/decl.png",
                "type": 44,
                "warn": true
            }
        });
        let video = recommended_video(&aweme).expect("video");
        assert_eq!(video["author_declaration"]["text"], "作者声明：内容由 AI 生成");
        assert_eq!(video["author_declaration"]["source"], "risk_infos");
        assert_eq!(video["author_declaration"]["type"], 44);
    }

    #[test]
    fn declaration_absent_stays_null() {
        let aweme = json!({
            "aweme_id": "123",
            "video": {"play_addr": {"url_list": ["https://v/play/x.mp4"]}, "duration": 1000},
            "risk_infos": {"content": "", "risk_sink": false, "type": 0, "vote": false, "warn": false}
        });
        let video = recommended_video(&aweme).expect("video");
        assert!(video["author_declaration"].is_null());
    }

    /// 参考 `splitDescLinks`：`#`/`@` 分词、邮箱排除、URL 整段跳过。
    #[test]
    fn desc_links_splits_topics_and_mentions() {
        let desc = "看这个 #风景 吧@甲，邮箱 me@x.com 链接 https://a.com/@ghost";
        let mentions = vec![json!({
            "byte_start": "看这个 #风景 吧".len(),
            "byte_end": "看这个 #风景 吧@甲".len(),
            "text": "@甲",
            "sec_uid": "s1",
        })];
        let links = desc_links_of(desc, &mentions);
        let kinds: Vec<&str> = links.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        let texts: Vec<&str> = links.iter().map(|l| l["text"].as_str().unwrap()).collect();
        // 邮箱里的 @ 不算；URL 里的 @ghost 也不算。
        assert_eq!(texts, vec!["#风景", "@甲"]);
        assert_eq!(kinds, vec!["topic", "mention"]);
        assert_eq!(links[1]["sec_uid"], "s1");
        assert_eq!(links[0]["action"], "search");
        assert_eq!(links[1]["action"], "user");
    }

    /// 偏移同时给 UTF-16 与字节两套；emoji 打头时两者不相等。
    #[test]
    fn desc_links_offsets_cover_utf16_and_bytes() {
        let desc = "👋#风景";
        let links = desc_links_of(desc, &[]);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["byte_start"], 4);
        assert_eq!(links[0]["start"], 2, "emoji 占两个 UTF-16 码元");
        assert_eq!(links[0]["end"], 5);
    }

    /// 上游 `text_extra` 顺序不保证：乱序的 mention 也要按位置切对，重叠的丢掉。
    #[test]
    fn desc_links_sorts_unsorted_mentions() {
        let desc = "@乙 和 @甲";
        // 故意把后出现的 @甲 放前面。
        let mentions = vec![
            json!({"byte_start": "@乙 和 ".len(), "byte_end": "@乙 和 @甲".len(), "text": "@甲", "sec_uid": "s2"}),
            json!({"byte_start": 0, "byte_end": "@乙".len(), "text": "@乙", "sec_uid": "s1"}),
        ];
        let links = desc_links_of(desc, &mentions);
        let texts: Vec<&str> = links.iter().map(|l| l["text"].as_str().unwrap()).collect();
        let uids: Vec<&str> = links.iter().map(|l| l["sec_uid"].as_str().unwrap()).collect();
        assert_eq!(texts, vec!["@乙", "@甲"]);
        assert_eq!(uids, vec!["s1", "s2"]);
    }

    /// 只有裸 `#`/`@`、正文里没有可点片段时给空数组（前端据此走纯文本）。
    #[test]
    fn desc_links_empty_when_nothing_clickable() {
        assert!(desc_links_of("", &[]).is_empty());
        assert!(desc_links_of("纯文案 # @ 而已", &[]).is_empty());
    }

    /// 测试向量逐字照抄参考项目 `mention_test.go:TestVideoMentions`。
    ///
    /// 那个用例专门构造了四种坑：emoji 在前（码元偏移 ≠ 字节偏移）、偏移落在
    /// 代理对中间、`#话题` 带 `type:1`、以及话题卡的 `type:5`。只有 @甲 / @乙
    /// 两条该留下，且切片必须是 `@甲` / `@乙` 本身。
    #[test]
    fn mentions_match_reference_vector() {
        let aweme = json!({
            "desc": "👋 @甲 和 @乙，去 #风景",
            "text_extra": [
                {"start": 3, "end": 5, "type": 0, "sec_uid": "s1"},
                {"start": 1, "end": 5, "type": 0, "sec_uid": "inside"},
                {"start": 5, "end": 7, "type": 0, "sec_uid": "no_at"},
                {"start": 8, "end": 10, "type": 0, "sec_uid": "s2"},
                {"start": 13, "end": 16, "type": 1, "sec_uid": "s3"},
                {"start": 2, "end": 10, "type": 5, "search_text": "风景"}
            ]
        });
        let list = mentions_of(&aweme);
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0]["text"], "@甲");
        assert_eq!(list[0]["sec_uid"], "s1");
        assert_eq!(list[0]["start"], 3);
        assert_eq!(list[0]["end"], 5);
        assert_eq!(list[1]["text"], "@乙");
        assert_eq!(list[1]["sec_uid"], "s2");
    }

    /// 没有 `text_extra` / `desc` 为空 / 全被过滤 → 空数组而不是 null。
    #[test]
    fn mentions_absent_is_empty_array() {
        let base = json!({"aweme_id": "1", "video": {"play_addr": {"url_list": ["https://v/x.mp4"]}}});
        let video = recommended_video(&base).expect("video");
        assert_eq!(video["mentions"], json!([]));

        let aweme = json!({
            "aweme_id": "2",
            "desc": "没有艾特",
            "text_extra": [{"start": 0, "end": 2, "type": 1, "sec_uid": "topic"}],
            "video": {"play_addr": {"url_list": ["https://v/x.mp4"]}}
        });
        let video = recommended_video(&aweme).expect("video");
        assert_eq!(video["mentions"], json!([]));
    }
}
