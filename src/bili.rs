//! 哔哩哔哩（B 站）Web 接口接入 —— 第二个平台的**纯 HTTP** 实现。
//!
//! ## 为什么 B 站能纯 Rust 做，抖音不行
//!
//! 抖音的写接口要靠页面上下文（Argus / bdms 签名、Cookie 新鲜度、非真实页面
//! 上下文直接被判伪），所以 `page_proxy` 必须开 WebView2 走 CDP。B 站这边
//! **没有那层**：登录是 passport 扫码（纯 HTTP + Cookie），有风控的读接口只需要
//! **WBI 签名** —— 一个「参数排序 + 过滤五个字符 + MD5」的确定性算法，不依赖
//! 浏览器、不依赖时间戳以外的任何状态。所以这个模块是普通 `reqwest`，
//! 零 WebView、零 CDP、零冷启。
//!
//! 参考实现：`MyDouyin/internal/bili/{client,wbi,auth,space}.go`（取其精华：
//! WBI 的 32 长度硬截断、`-352/-412` 的语义、纯 Chrome UA；去其糟粕：它把
//! 账号体系、下载器、播放器全塞在一个包里，这里只留「取数据」这一层）。
//!
//! ## 三条实测结论（照抄参考实现，别自作聪明）
//!
//! 1. **mixin key 必须严格截到 32 位**。`img_key + sub_key` 原始长度是 64，
//!    按置换表取 32 个字节；用全量 64 位算 `w_rid` 会被风控回 `-352`。
//! 2. **`/x/web-interface/nav` 未登录也回 `code:-101`，但 `data.wbi_img` 照样有**。
//!    按 `code != 0` 提前返回就永远拿不到 WBI key（参考实现专门注释了这条）。
//! 3. **UA 不能带 `Edg/`**。带 Edge 品牌时 B 站 Web API 的 `-352` 概率显著上升。
//!    所以这里的 UA 是纯 Chrome，和抖音那边的 Edge UA 是两套身份，互不复用。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use md5::Digest;
use serde_json::{json, Value};

use crate::api::SharedState;

/* ────────────────────────────── 常量 ────────────────────────────── */

/// 纯 Chrome UA（**不带** `Edg/`）。
///
/// ★ 参考实现实测：带 Edge 品牌时 B 站 Web API 更容易回 `-352`（风控拦截），
/// 而抖音那边必须用 Edge UA。两个平台两套身份，绝不要统一。
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const BASE_API: &str = "https://api.bilibili.com";
const BASE_PASSPORT: &str = "https://passport.bilibili.com";
const BASE_WEB: &str = "https://www.bilibili.com";

/// 风控码：请求过于频繁 / 触发风控 / 拒绝访问。
const RISK_RATE_LIMIT: i64 = -412;
const RISK_BLOCKED: i64 = -352;
const RISK_FORBIDDEN: i64 = -403;
/// `-799`「请求过于频繁」——实测访客打 `/x/space/arc/search` 就回这个，
/// 和 `-412` 同属限流，降级判据要把它们算一类。
const RISK_TOO_FREQUENT: i64 = -799;

/// `img_key + sub_key` 的官方置换表（32 个下标）。
const WBI_MIXIN_TAB: [usize; 32] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13,
];

/// WBI key 缓存时长（参考实现 `wbiTTL`）。
const WBI_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/* ────────────────────────────── WBI 签名 ────────────────────────────── */

/// 从 `img_url` / `sub_url` 里取文件名主干（`…/7cd08494….png` → `7cd08494…`）。
fn extract_wbi_key(raw_url: &str) -> String {
    let no_query = raw_url.split('?').next().unwrap_or("");
    let name = no_query.rsplit('/').next().unwrap_or("");
    name.split('.').next().unwrap_or("").to_string()
}

/// 按官方置换表从 `img_key + sub_key` 取 32 个字节（**必须**截到 32）。
fn wbi_mixin_key(img_key: &str, sub_key: &str) -> String {
    let orig = format!("{img_key}{sub_key}");
    let bytes = orig.as_bytes();
    let mut out = String::with_capacity(32);
    for idx in WBI_MIXIN_TAB {
        if idx < bytes.len() {
            // key 是十六进制 ASCII，按字节取就等于按字符取。
            out.push(bytes[idx] as char);
        }
    }
    out
}

/// 去掉 WBI 签名不允许的五个字符（`!'()*`）。
fn filter_wbi_value(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
        .collect()
}

/// `encodeURIComponent` 口径（空格是 `%20`，不是 `+`）。
fn wbi_escape(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

/// 按 key 字典序拼 query，值先过 [`filter_wbi_value`]。
fn wbi_encode_query(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", wbi_escape(k), wbi_escape(&filter_wbi_value(v))))
        .collect::<Vec<_>>()
        .join("&")
}

/// 给参数加上 `wts` 与 `w_rid`（`md5(query + mixin_key)`）。
fn sign_wbi(params: &mut BTreeMap<String, String>, mixin_key: &str, wts: i64) {
    params.insert("wts".to_string(), wts.to_string());
    let query = wbi_encode_query(params);
    let mut hasher = md5::Md5::new();
    hasher.update(query.as_bytes());
    hasher.update(mixin_key.as_bytes());
    params.insert("w_rid".to_string(), hex::encode(hasher.finalize()));
}

/// 解析 B 站的回包信封（`{code, message|msg, data}`）。
fn envelope_code(body: &Value) -> i64 {
    body.get("code").and_then(|v| v.as_i64()).unwrap_or(0)
}

fn envelope_message(body: &Value) -> String {
    for key in ["message", "msg"] {
        if let Some(text) = body.get(key).and_then(|v| v.as_str()) {
            let text = text.trim();
            // B 站在成功时 message 常常是字符串 "0"。
            if !text.is_empty() && text != "0" {
                return text.to_string();
            }
        }
    }
    String::new()
}

/// 把 `code` 翻译成人能看懂的一句话（参考实现 `apiError.Error()` 的口径）。
fn code_text(code: i64, message: &str) -> String {
    match code {
        RISK_RATE_LIMIT => "当前请求过于频繁（B 站限流 -412），请稍后再试".to_string(),
        RISK_BLOCKED => "触发 B 站访问风控（-352），请稍后重试".to_string(),
        RISK_FORBIDDEN => "B 站拒绝访问（-403）".to_string(),
        -101 => "B 站账号未登录或登录已失效".to_string(),
        _ if !message.is_empty() => message.to_string(),
        _ => format!("B 站返回 code={code}"),
    }
}

/* ────────────────────────────── 设备与登录态 ────────────────────────────── */

/// 本地持久化的设备指纹（`buvid3` / `buvid4`）。
///
/// 不落盘的话每次启动都换一套访客身份，`-352` 概率明显上升（参考实现同样落盘）。
#[derive(Clone, Default)]
struct Device {
    buvid3: String,
    buvid4: String,
}

/// 扫码登录拿到的会话。
#[derive(Clone, Default)]
struct Session {
    sessdata: String,
    bili_jct: String,
    dede_user_id: String,
    dede_user_id_md5: String,
    sid: String,
    b_nut: String,
}

impl Session {
    fn logged_in(&self) -> bool {
        !self.sessdata.is_empty()
    }

    fn to_json(&self) -> Value {
        json!({
            "sessdata": self.sessdata,
            "bili_jct": self.bili_jct,
            "dede_user_id": self.dede_user_id,
            "dede_user_id_md5": self.dede_user_id_md5,
            "sid": self.sid,
            "b_nut": self.b_nut,
        })
    }

    fn from_json(value: &Value) -> Self {
        let get = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        Session {
            sessdata: get("sessdata"),
            bili_jct: get("bili_jct"),
            dede_user_id: get("dede_user_id"),
            dede_user_id_md5: get("dede_user_id_md5"),
            sid: get("sid"),
            b_nut: get("b_nut"),
        }
    }

    /// `Cookie` 头（顺序与参考实现一致，缺项就跳过）。
    fn cookie_header(&self) -> String {
        let mut parts = Vec::new();
        if !self.sessdata.is_empty() {
            parts.push(format!("SESSDATA={}", self.sessdata));
        }
        if !self.bili_jct.is_empty() {
            parts.push(format!("bili_jct={}", self.bili_jct));
        }
        if !self.dede_user_id.is_empty() {
            parts.push(format!("DedeUserID={}", self.dede_user_id));
        }
        if !self.dede_user_id_md5.is_empty() {
            parts.push(format!("DedeUserID__ckMd5={}", self.dede_user_id_md5));
        }
        if !self.sid.is_empty() {
            parts.push(format!("sid={}", self.sid));
        }
        if !self.b_nut.is_empty() {
            parts.push(format!("b_nut={}", self.b_nut));
        }
        parts.join("; ")
    }
}

/// WBI key 缓存。
struct WbiCache {
    key: String,
    at: Option<Instant>,
}

struct BiliStore {
    device: Device,
    session: Session,
    wbi: WbiCache,
}

fn store() -> &'static Mutex<BiliStore> {
    static S: OnceLock<Mutex<BiliStore>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(BiliStore {
            device: load_device(),
            session: load_session(),
            wbi: WbiCache {
                key: String::new(),
                at: None,
            },
        })
    })
}

/// 配置目录（与 `config.json` 同级）。
fn data_dir() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn device_path() -> PathBuf {
    data_dir().join("bilibili-device.json")
}

fn session_path() -> PathBuf {
    data_dir().join("bilibili-session.json")
}

fn load_device() -> Device {
    let Ok(text) = std::fs::read_to_string(device_path()) else {
        return Device::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Device::default();
    };
    Device {
        buvid3: value
            .get("buvid3")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        buvid4: value
            .get("buvid4")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

fn load_session() -> Session {
    match std::fs::read_to_string(session_path()) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map(|v| Session::from_json(&v))
            .unwrap_or_default(),
        Err(_) => Session::default(),
    }
}

fn save_device(device: &Device) {
    let value = json!({ "buvid3": device.buvid3, "buvid4": device.buvid4 });
    let _ = crate::config::write_json_atomic(&device_path(), &value);
}

fn save_session(session: &Session) {
    let _ = crate::config::write_json_atomic(&session_path(), &session.to_json());
}

/* ────────────────────────────── HTTP ────────────────────────────── */

/// 一次 GET，带 B 站那套头。
///
/// ★ HTTP **412**（Precondition Failed）就是 B 站的风控限流，和 JSON 里的
/// `code=-412` 是同一件事。参考实现专门把它折算成 `riskCodeRateLimit` 并退避重试，
/// 所以这里也返回「有效 code」，让上层能按风控码分派（例如空间投稿的访客降级）。
async fn get_json(http: &reqwest::Client, url: &str, cookie: &str) -> Result<Value, FetchErr> {
    let mut req = http
        .get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, format!("{BASE_WEB}/"))
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/plain, */*",
        )
        .header(
            reqwest::header::ACCEPT_LANGUAGE,
            "zh-CN,zh;q=0.9,en;q=0.8",
        );
    if !cookie.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    let resp = req
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| FetchErr::plain(format!("请求 B 站失败：{e}")))?;
    let status = resp.status();
    if status.as_u16() == 412 {
        return Err(FetchErr::coded(
            RISK_RATE_LIMIT,
            code_text(RISK_RATE_LIMIT, ""),
        ));
    }
    if status.as_u16() == 403 {
        return Err(FetchErr::coded(RISK_FORBIDDEN, code_text(RISK_FORBIDDEN, "")));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| FetchErr::plain(format!("读取 B 站回包失败：{e}")))?;
    if !status.is_success() {
        return Err(FetchErr::plain(format!("B 站返回 HTTP {}", status.as_u16())));
    }
    serde_json::from_str::<Value>(&text).map_err(|e| {
        FetchErr::plain(format!(
            "B 站回包不是 JSON（{} 字节）：{e}",
            text.chars().count()
        ))
    })
}

/// 一次上行失败：`code` 只在能对上 B 站风控码时才有值。
struct FetchErr {
    code: Option<i64>,
    message: String,
}

impl FetchErr {
    fn plain(message: String) -> Self {
        FetchErr {
            code: None,
            message,
        }
    }

    fn coded(code: i64, message: String) -> Self {
        FetchErr {
            code: Some(code),
            message,
        }
    }

    /// 是不是「风控类」失败（-412 / -352 / -403 / -799）。
    fn is_risk(&self) -> bool {
        matches!(
            self.code,
            Some(RISK_RATE_LIMIT)
                | Some(RISK_BLOCKED)
                | Some(RISK_FORBIDDEN)
                | Some(RISK_TOO_FREQUENT)
        )
    }
}

/// 保证有 `buvid3/buvid4`：没有就向 `/x/frontend/finger/spi` 要一次并落盘。
async fn ensure_device(http: &reqwest::Client) -> Device {
    if let Ok(s) = store().lock() {
        if !s.device.buvid3.is_empty() {
            return s.device.clone();
        }
    }
    let fetched = async {
        let body = get_json(http, &format!("{BASE_API}/x/frontend/finger/spi"), "")
            .await
            .map_err(|e| e.message)?;
        let b3 = body
            .pointer("/data/b_3")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let b4 = body
            .pointer("/data/b_4")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if b3.is_empty() {
            return Err("B 站没有下发 buvid3".to_string());
        }
        Ok::<Device, String>(Device {
            buvid3: b3,
            buvid4: b4,
        })
    }
    .await;

    match fetched {
        Ok(device) => {
            save_device(&device);
            if let Ok(mut s) = store().lock() {
                s.device = device.clone();
            }
            device
        }
        Err(_) => Device::default(),
    }
}

/// 设备 Cookie（未登录时的 `Cookie` 头：只有 buvid）。
fn device_cookie(device: &Device) -> String {
    let mut parts = Vec::new();
    if !device.buvid3.is_empty() {
        parts.push(format!("buvid3={}", device.buvid3));
    }
    if !device.buvid4.is_empty() {
        parts.push(format!("buvid4={}", device.buvid4));
    }
    parts.join("; ")
}

/// 完整 Cookie：设备 + 会话。
fn full_cookie(device: &Device, session: &Session) -> String {
    let device_part = device_cookie(device);
    let session_part = session.cookie_header();
    match (device_part.is_empty(), session_part.is_empty()) {
        (true, true) => String::new(),
        (true, false) => session_part,
        (false, true) => device_part,
        (false, false) => format!("{device_part}; {session_part}"),
    }
}

/// 拿（可缓存的）WBI mixin key；`force` 用于 `-352` 之后强刷。
async fn ensure_wbi(http: &reqwest::Client, force: bool) -> Result<String, String> {
    if !force {
        if let Ok(s) = store().lock() {
            let fresh = s
                .wbi
                .at
                .map(|at| at.elapsed() < WBI_TTL)
                .unwrap_or(false);
            if !s.wbi.key.is_empty() && fresh {
                return Ok(s.wbi.key.clone());
            }
        }
    }
    let device = ensure_device(http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let body = get_json(http, &format!("{BASE_API}/x/web-interface/nav"), &cookie)
        .await
        .map_err(|e| e.message)?;
    // ★ 未登录时 `code=-101`，但 `data.wbi_img` 仍然有 —— 不能按 code 提前返回。
    let img = body
        .pointer("/data/wbi_img/img_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let sub = body
        .pointer("/data/wbi_img/sub_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mixin = wbi_mixin_key(&extract_wbi_key(img), &extract_wbi_key(sub));
    if mixin.len() < 32 {
        return Err("账号态接口没有下发 WBI 密钥，请稍后重试".to_string());
    }
    if let Ok(mut s) = store().lock() {
        s.wbi.key = mixin.clone();
        s.wbi.at = Some(Instant::now());
    }
    Ok(mixin)
}

/// 带 WBI 签名的 GET。遇到 `-352` 强刷一次 key 再试。
///
/// 错误带 `code`：`-352/-412` 这类风控码要能被上层识别，空间投稿靠它决定
/// 是否降级到访客接口（见 `guest_space_videos`）。
async fn get_wbi(
    http: &reqwest::Client,
    path: &str,
    params: BTreeMap<String, String>,
) -> Result<Value, FetchErr> {
    let device = ensure_device(http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let mut last: Option<FetchErr> = None;
    for attempt in 0..2u32 {
        let mixin = ensure_wbi(http, attempt > 0)
            .await
            .map_err(FetchErr::plain)?;
        let mut signed = params.clone();
        sign_wbi(&mut signed, &mixin, chrono::Utc::now().timestamp());
        let query = wbi_encode_query(&signed);
        let url = format!("{BASE_API}{path}?{query}");
        let body = get_json(http, &url, &cookie).await?;
        let code = envelope_code(&body);
        if code == 0 {
            return Ok(body);
        }
        let text = code_text(code, &envelope_message(&body));
        if code == RISK_BLOCKED && attempt == 0 {
            // key 可能过期：强刷一次再打。风控码要留给上层判降级。
            last = Some(FetchErr::coded(code, text));
            continue;
        }
        return Err(FetchErr::coded(code, text));
    }
    Err(last.unwrap_or_else(|| FetchErr::plain("WBI 签名请求失败".to_string())))
}

/* ────────────────────────────── 条目归一 ────────────────────────────── */

/// `rawVideo.toVideo()` 的 Rust 版：只留前端真正要用的字段。
///
/// 字段口径（参考实现 `types.go` 的 `rawVideo`）：
/// `bvid` / `title` / `pic` / `owner.{mid,name,face}` / `stat.{view,like,danmaku}` /
/// `duration`（秒）/ `pubdate`。
fn video_of(item: &Value) -> Option<Value> {
    // 推荐流用 `id`，分区/热门/空间用 `bvid`。
    let bvid = item
        .get("bvid")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            item.get("id")
                .and_then(|v| v.as_str())
                .filter(|s| s.starts_with("BV"))
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    let title = item
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if bvid.is_empty() || title.is_empty() {
        return None;
    }
    // 推荐流的封面在 `pic`，偶尔是 `//i0.hdslb.com/...` 协议相对地址。
    let cover = item
        .get("pic")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches("//")
        .to_string();
    let cover_url = if cover.is_empty() {
        String::new()
    } else if cover.starts_with("http") {
        cover
    } else {
        format!("https://{cover}")
    };
    let owner = item.get("owner").cloned().unwrap_or(Value::Null);
    let stat = item.get("stat").cloned().unwrap_or(Value::Null);
    Some(json!({
        "bvid": bvid,
        "title": title,
        "desc": item.get("desc").and_then(|v| v.as_str()).unwrap_or(""),
        "cover_url": cover_url,
        "duration": field_i64(item, "duration"),
        "pubdate": field_i64(item, "pubdate"),
        "author": {
            "mid": owner.get("mid").cloned().unwrap_or(json!(0)),
            "name": owner.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            "avatar": owner.get("face").and_then(|v| v.as_str()).unwrap_or(""),
        },
        "statistics": {
            "play": field_i64(&stat, "view"),
            "like": field_i64(&stat, "like"),
            "danmaku": field_i64(&stat, "danmaku"),
        },
    }))
}

/// 取一个整数字段（缺失/类型不符都算 0）。
fn field_i64(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
}

/// 从数组字段里取条目（自动跳过 `goto != av` 的非视频卡）。
fn videos_of(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|item| {
            item.get("goto")
                .and_then(|v| v.as_str())
                .map(|g| g.is_empty() || g == "av")
                .unwrap_or(true)
        })
        .filter_map(video_of)
        .collect()
}

/* ────────────────────────────── 路由 ────────────────────────────── */

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/bili/status", get(status))
        .route("/api/bili/qr_generate", post(qr_generate))
        .route("/api/bili/qr_poll", post(qr_poll))
        .route("/api/bili/recommend", post(recommend))
        .route("/api/bili/popular", post(popular))
        .route("/api/bili/space_videos", post(space_videos))
}


fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

fn int_of(payload: &Value, key: &str, default: i64) -> i64 {
    payload
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(default)
}

fn str_of(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// `GET /api/bili/status` —— 本地保存的账号态（不发网络请求）。
async fn status() -> Response {
    let s = match store().lock() {
        Ok(s) => s,
        Err(_) => return fail("B 站状态读取失败（锁异常）"),
    };
    ok(json!({
        "success": true,
        "logged_in": s.session.logged_in(),
        "mid": s.session.dede_user_id,
        "has_device": !s.device.buvid3.is_empty(),
        "wbi_cached": !s.wbi.key.is_empty(),
        "cookie_file": session_path().to_string_lossy(),
    }))
}

/// `POST /api/bili/qr_generate` —— 要一个登录二维码。
///
/// 回 `{url, key}`：`url` 交给前端画二维码（我们不生成图片，省一个依赖），
/// `key` 由前端在轮询时带回。
async fn qr_generate(State(state): State<SharedState>) -> Response {
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = device_cookie(&device);
    let body = match get_json(
        &http,
        &format!("{BASE_PASSPORT}/x/passport-login/web/qrcode/generate"),
        &cookie,
    )
    .await
    {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let url = body
        .pointer("/data/url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let key = body
        .pointer("/data/qrcode_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if url.is_empty() || key.is_empty() {
        return fail("B 站没有下发二维码数据");
    }
    // 顺手把二维码渲成 SVG data URI：前端是手写模块，没有 npm 里的 qrcode 包，
    // 让后端渲染能省掉一个前端依赖，也避免前端各画一版不一致。
    ok(json!({
        "success": true,
        "url": url,
        "key": key,
        "qr_svg": qr_data_uri(&url),
    }))
}

/// 把一段文本渲成 `data:image/svg+xml;base64,…`（渲染失败回空串，不阻塞登录）。
fn qr_data_uri(text: &str) -> String {
    use base64::Engine as _;
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        return String::new();
    };
    let svg = code
        .render::<qrcode::render::svg::Color>()
        // 保留静默区（扫码器要靠它定位），并给一个最小边长 —— B 站扫码框
        // 一般是 200px 上下，太小会糊到扫不出。
        .quiet_zone(true)
        .min_dimensions(220, 220)
        .build();
    let encoded = base64::engine::general_purpose::STANDARD.encode(svg.as_bytes());
    format!("data:image/svg+xml;base64,{encoded}")
}

/// `POST /api/bili/qr_poll` body: `{"key": "..."}`
///
/// 状态码口径（passport 的 `data.code`）：
/// `86101` 未扫码 / `86090` 已扫未确认 / `86038` 已过期 / `0` 成功。
/// 成功时回包里的 `data.url` 带着 Cookie，我们把它们拆出来落盘。
async fn qr_poll(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let key = str_of(&payload, "key");
    if key.is_empty() {
        return fail("缺少 key（先用 /api/bili/qr_generate 取二维码）");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = device_cookie(&device);
    let url = format!(
        "{BASE_PASSPORT}/x/passport-login/web/qrcode/poll?qrcode_key={}",
        urlencoding::encode(&key)
    );
    let body = match get_json(&http, &url, &cookie).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let inner_code = body.pointer("/data/code").and_then(|v| v.as_i64()).unwrap_or(0);
    let message = body
        .pointer("/data/message")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match inner_code {
        0 => {
            let jump = body
                .pointer("/data/url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let session = session_from_jump(jump);
            if !session.logged_in() {
                return fail("扫码成功但回包里没有 SESSDATA，请再扫一次");
            }
            {
                if let Ok(mut s) = store().lock() {
                    s.session = session.clone();
                    // 换了账号，WBI key 要重新取（nav 会按登录态给不同的 key）。
                    s.wbi.key.clear();
                    s.wbi.at = None;
                }
            }
            save_session(&session);
            let refresh = body
                .pointer("/data/refresh_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            ok(json!({
                "success": true,
                "logged_in": true,
                "mid": session.dede_user_id,
                "refresh_token_saved": !refresh.is_empty(),
            }))
        }
        86101 => ok(json!({ "success": true, "logged_in": false, "state": "waiting_scan",
                            "message": "二维码待扫描" })),
        86090 => ok(json!({ "success": true, "logged_in": false, "state": "waiting_confirm",
                            "message": "已扫码，请在手机上确认登录" })),
        86038 => ok(json!({ "success": true, "logged_in": false, "state": "expired",
                            "message": "二维码已过期，请重新获取" })),
        other => ok(json!({ "success": true, "logged_in": false, "state": "unknown",
                            "message": if message.is_empty() { format!("未知状态 {other}") } else { message.to_string() } })),
    }
}

/// 从扫码成功回包的跳转 URL 里拆出 Cookie。
///
/// 形如 `https://passport.biligame.com/crossDomain?DedeUserID=…&SESSDATA=…&bili_jct=…`，
/// 注意 `SESSDATA` 里的 `%2C` 等编码要解回来。
fn session_from_jump(jump: &str) -> Session {
    let mut session = Session::default();
    let Some(query) = jump.split('?').nth(1) else {
        return session;
    };
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let key = it.next().unwrap_or("");
        let raw = it.next().unwrap_or("");
        let value = urlencoding::decode(raw)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw.to_string());
        match key {
            "SESSDATA" => session.sessdata = value,
            "bili_jct" => session.bili_jct = value,
            "DedeUserID" => session.dede_user_id = value,
            "DedeUserID__ckMd5" => session.dede_user_id_md5 = value,
            "sid" => session.sid = value,
            "b_nut" => session.b_nut = value,
            _ => {}
        }
    }
    session
}

/// `POST /api/bili/recommend` body: `{"fresh_index": 1}`
async fn recommend(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let fresh = int_of(&payload, "fresh_index", 1).max(1);
    let mut params = BTreeMap::new();
    params.insert("version".into(), "1".into());
    params.insert("feed_version".into(), "V8".into());
    params.insert("homepage_ver".into(), "1".into());
    params.insert("ps".into(), "20".into());
    params.insert("fresh_idx".into(), fresh.to_string());
    params.insert("brush".into(), fresh.to_string());
    params.insert("fresh_type".into(), "4".into());
    let http = state.http_client().await;
    let body = match get_wbi(&http, "/x/web-interface/wbi/index/top/feed/rcmd", params).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let items = body
        .pointer("/data/item")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let videos = videos_of(&items);
    ok(json!({
        "success": true,
        "videos": videos,
        "fresh_index": fresh,
        "has_more": !items.is_empty(),
    }))
}

/// `POST /api/bili/popular` body: `{"page": 1}`
async fn popular(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let page = int_of(&payload, "page", 1).max(1);
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = format!(
        "{BASE_API}/x/web-interface/popular?ps=20&pn={page}"
    );
    let body = match get_json(&http, &url, &cookie).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let items = body
        .pointer("/data/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let videos = videos_of(&items);
    ok(json!({
        "success": true,
        "videos": videos,
        "page": page,
        "has_more": !items.is_empty(),
    }))
}

/// `POST /api/bili/space_videos` body: `{"mid": 123, "page": 1}`
///
/// 空间投稿要 WBI（`/x/space/wbi/arc/search`），未登录也能取公开投稿——
/// 但**实测访客态这条会被风控**（签名正确也回 `code:-352`，不带签名回 `code:-799`），
/// 所以必须带访客降级（见 [`guest_space_videos`]）。
async fn space_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let mid = str_of(&payload, "mid");
    if mid.is_empty() {
        return fail("缺少 mid");
    }
    let page = int_of(&payload, "page", 1).max(1);
    let mut params = BTreeMap::new();
    params.insert("mid".into(), mid.clone());
    params.insert("ps".into(), "20".into());
    params.insert("pn".into(), page.to_string());
    params.insert("order".into(), "pubdate".into());
    // `platform` / `web_location` 是网页端投稿页的固定参数，缺了更容易被风控。
    params.insert("platform".into(), "web".into());
    params.insert("web_location".into(), "1550101".into());
    let http = state.http_client().await;
    match get_wbi(&http, "/x/space/wbi/arc/search", params).await {
        Ok(body) => {
            // 空间接口的列表在 `data.list.vlist`。
            let items = body
                .pointer("/data/list/vlist")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let videos = videos_of(&items);
            ok(json!({
                "success": true,
                "mid": mid,
                "videos": videos,
                "page": page,
                "total": body.pointer("/data/page/count").and_then(|v| v.as_i64()).unwrap_or(0),
                "has_more": !items.is_empty(),
                "degraded": false,
            }))
        }
        Err(e) if e.is_risk() => {
            // 风控降级：访客能拿到的是「置顶」+「合集/系列」里的视频。
            match guest_space_videos(&http, &mid, page).await {
                Ok((videos, total)) => ok(json!({
                    "success": true,
                    "mid": mid,
                    "videos": videos,
                    "page": page,
                    "total": total,
                    "has_more": videos.len() >= 20,
                    "degraded": true,
                    "degrade_reason": e.message,
                    "message": "该账号的完整投稿列表被 B 站风控拦下，这里只显示置顶与合集内的视频（登录后可见全部）",
                })),
                Err(fallback) => fail(format!(
                    "空间投稿被风控（{}），访客降级也失败（{}）",
                    e.message, fallback.message
                )),
            }
        }
        Err(e) => fail(e.message),
    }
}

/// 访客态空间投稿降级：置顶 + 合集/系列里的视频，按 `bvid` 去重。
///
/// ★ 实测（2026-12-14，访客只带 buvid）：
/// - `/x/space/top/arc?vmid=` → `code:0`，回一个完整 video 对象；
/// - `/x/polymer/web-space/home/seasons_series?mid=` → `code:0`，
///   `data.items_lists.{seasons_list,series_list}[].archives[]` 各带前 6 条；
/// - 合集内条目**没有 `owner`**，作者信息缺失，用请求的 `mid` 兜底。
///
/// 参考实现把这一步写成「Guest anti-bot fallback」，两个接口任一成功都算有结果。
async fn guest_space_videos(
    http: &reqwest::Client,
    mid: &str,
    page: i64,
) -> Result<(Vec<Value>, i64), FetchErr> {
    let device = ensure_device(http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);

    let mut raw: Vec<Value> = Vec::new();
    let mut error: Option<FetchErr> = None;

    let top_url = format!("{BASE_API}/x/space/top/arc?vmid={}", urlencoding::encode(mid));
    match get_json(http, &top_url, &cookie).await {
        Ok(body) if envelope_code(&body) == 0 => {
            if let Some(data) = body.get("data").filter(|v| v.is_object()) {
                // 空对象（没有置顶视频）不算错。
                if data.get("bvid").is_some() || data.get("aid").is_some() {
                    raw.push(data.clone());
                }
            }
        }
        Ok(body) => {
            error = Some(FetchErr::coded(
                envelope_code(&body),
                code_text(envelope_code(&body), &envelope_message(&body)),
            ));
        }
        Err(e) => error = Some(e),
    }

    let seasons_url = format!(
        "{BASE_API}/x/polymer/web-space/home/seasons_series?mid={}&page_num={page}&page_size=20",
        urlencoding::encode(mid)
    );
    match get_json(http, &seasons_url, &cookie).await {
        Ok(body) if envelope_code(&body) == 0 => {
            for key in ["seasons_list", "series_list"] {
                let groups = body
                    .pointer(&format!("/data/items_lists/{key}"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for group in &groups {
                    let archives = group
                        .get("archives")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    raw.extend(archives);
                }
            }
        }
        Ok(body) => {
            if error.is_none() {
                error = Some(FetchErr::coded(
                    envelope_code(&body),
                    code_text(envelope_code(&body), &envelope_message(&body)),
                ));
            }
        }
        Err(e) => {
            if error.is_none() {
                error = Some(e);
            }
        }
    }

    let videos = normalize_guest_videos(&raw, mid);

    if videos.is_empty() {
        return Err(error.unwrap_or_else(|| FetchErr::plain("没有取到任何公开视频".to_string())));
    }
    // 降级拿不到真实总数，回 0 让前端隐藏「共 N 个」。
    Ok((videos, 0))
}

/// 把降级拿到的原始条目归一化：按 `bvid` 去重、补作者 mid、截到 20 条。
///
/// 单独抽出来是为了能单测——真实链路要打网，去重/补字段这种纯逻辑必须离线可验。
fn normalize_guest_videos(raw: &[Value], mid: &str) -> Vec<Value> {
    let mut videos: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in raw {
        let Some(mut video) = video_of(item) else {
            continue;
        };
        let bvid = video
            .get("bvid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !seen.insert(bvid) {
            continue;
        }
        if video.pointer("/author/mid").and_then(|v| v.as_i64()) == Some(0) {
            video["author"]["mid"] = json!(mid.parse::<i64>().unwrap_or(0));
        }
        videos.push(video);
    }
    videos.truncate(20);
    videos
}

/* ────────────────────────────── 单测 ────────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;

    /// 官方测试向量（参考实现 `bili_test.go`）：置换后必须正好 32 位。
    #[test]
    fn wbi_mixin_key_matches_official_vector() {
        let img = "7cd084941338484aae1ad9425b84077c";
        let sub = "4932caff0ff746eab6f01bf08b70ac45";
        let mixin = wbi_mixin_key(img, sub);
        assert_eq!(mixin.len(), 32);
        assert_eq!(mixin, "ea1db124af3c7062474693fa704f4ff8");
    }

    /// 取 key 只认文件名主干：带 `?`、多层目录、没扩展名都要对。
    #[test]
    fn extract_wbi_key_takes_filename_stem() {
        assert_eq!(
            extract_wbi_key("https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png"),
            "7cd084941338484aae1ad9425b84077c"
        );
        assert_eq!(
            extract_wbi_key("https://i0.hdslb.com/bfs/wbi/abc.png?v=2"),
            "abc"
        );
        assert_eq!(extract_wbi_key("abcdef"), "abcdef");
        assert_eq!(extract_wbi_key(""), "");
    }

    /// 签名的 `w_rid` 必须与参考实现的向量一致（参数排序 + 过滤 + MD5 顺序）。
    #[test]
    fn sign_wbi_matches_reference_vector() {
        let mixin = wbi_mixin_key(
            "7cd084941338484aae1ad9425b84077c",
            "4932caff0ff746eab6f01bf08b70ac45",
        );
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        params.insert("foo".into(), "114".into());
        params.insert("bar".into(), "514".into());
        params.insert("baz".into(), "1919810!()*'".into());
        sign_wbi(&mut params, &mixin, 1_702_204_169);
        assert_eq!(params["wts"], "1702204169");
        // 值里的 !'()* 必须被过滤掉，否则 w_rid 与官方算出来的不同。
        assert_eq!(
            params["w_rid"],
            "6149fdadf571698ca7e6a567265cd0ee",
            "签名字节序与官方不一致"
        );
        assert_eq!(params["w_rid"].len(), 32);
    }

    /// 过滤只去掉那五个字符，其余原样保留。
    #[test]
    fn filter_wbi_value_strips_exactly_five_chars() {
        assert_eq!(filter_wbi_value("a!b'c(d)e*f"), "abcdef");
        assert_eq!(filter_wbi_value("知乎&b=中"), "知乎&b=中");
        assert_eq!(filter_wbi_value(""), "");
    }

    /// query 编码必须是 `encodeURIComponent` 口径：空格 `%20` 而不是 `+`。
    #[test]
    fn wbi_escape_uses_percent20_for_space() {
        assert_eq!(wbi_escape("a b"), "a%20b");
        assert!(!wbi_escape("a b").contains('+'));
        assert_eq!(wbi_escape("中文"), "%E4%B8%AD%E6%96%87");
    }

    /// 扫码回包的跳转 URL 要能拆出全部 Cookie（含 `%2C` 解码）。
    #[test]
    fn session_from_jump_decodes_cookies() {
        let jump = "https://passport.biligame.com/crossDomain?DedeUserID=42\
&DedeUserID__ckMd5=abc&Expires=1&SESSDATA=xyz%2C1700000000%2Cabc*11&bili_jct=tok&sid=s1";
        let s = session_from_jump(jump);
        assert_eq!(s.dede_user_id, "42");
        assert_eq!(s.dede_user_id_md5, "abc");
        assert_eq!(s.sessdata, "xyz,1700000000,abc*11");
        assert_eq!(s.bili_jct, "tok");
        assert_eq!(s.sid, "s1");
        assert!(s.logged_in());

        // 没有 query 的串不能 panic，也不能假装登录成功。
        assert!(!session_from_jump("https://example.com/").logged_in());
        assert!(!session_from_jump("").logged_in());
    }

    /// `Cookie` 头只拼有值的项，顺序稳定。
    #[test]
    fn cookie_header_skips_empty_parts() {
        let mut s = Session::default();
        s.sessdata = "A".into();
        s.bili_jct = "B".into();
        assert_eq!(s.cookie_header(), "SESSDATA=A; bili_jct=B");

        let device = Device {
            buvid3: "b3".into(),
            buvid4: "b4".into(),
        };
        assert_eq!(full_cookie(&device, &s), "buvid3=b3; buvid4=b4; SESSDATA=A; bili_jct=B");
        assert_eq!(full_cookie(&Device::default(), &Session::default()), "");
    }

    /// 条目归一：协议相对封面要补 `https:`，没 bvid/标题的卡要丢掉。
    #[test]
    fn video_of_normalizes_and_filters() {
        let item = json!({
            "bvid": "BV1xx411c7mD",
            "title": "  测试  ",
            "pic": "//i0.hdslb.com/a.jpg",
            "duration": 61,
            "pubdate": 1700000000,
            "owner": { "mid": 7, "name": "UP", "face": "//f.jpg" },
            "stat": { "view": 10, "like": 2, "danmaku": 3 }
        });
        let v = video_of(&item).expect("合法条目必须留下");
        assert_eq!(v["bvid"], "BV1xx411c7mD");
        assert_eq!(v["title"], "测试");
        assert_eq!(v["cover_url"], "https://i0.hdslb.com/a.jpg");
        assert_eq!(v["author"]["mid"], 7);
        assert_eq!(v["statistics"]["play"], 10);
        assert_eq!(v["statistics"]["danmaku"], 3);

        assert!(video_of(&json!({ "title": "没有 bvid" })).is_none());
        assert!(video_of(&json!({ "bvid": "BV1", "title": "  " })).is_none());
    }

    /// 推荐流里 `goto` 不是 `av` 的（直播/广告/番剧卡）要跳过。
    #[test]
    fn videos_of_skips_non_av_cards() {
        let items = vec![
            json!({ "id": "BV1aa", "title": "视频", "goto": "av" }),
            json!({ "id": "BV1bb", "title": "直播", "goto": "live" }),
            json!({ "bvid": "BV1cc", "title": "无 goto" }),
        ];
        let videos = videos_of(&items);
        assert_eq!(videos.len(), 2);
        assert_eq!(videos[0]["title"], "视频");
        assert_eq!(videos[1]["title"], "无 goto");
    }

    /// 风控码必须译成人话，不能把 `-412` 原样甩给用户。
    #[test]
    fn risk_codes_have_chinese_help() {
        assert!(code_text(RISK_RATE_LIMIT, "").contains("-412"));
        assert!(code_text(RISK_BLOCKED, "").contains("-352"));
        assert!(code_text(-101, "").contains("未登录"));
        // 其它码优先用上游文案。
        assert_eq!(code_text(87008, "请求错误"), "请求错误");
        assert!(code_text(99999, "").contains("99999"));
    }

    /// 信封的 `message` 是 "0" 时等于没有消息（B 站成功回包就这么发）。
    #[test]
    fn envelope_message_ignores_zero_string() {
        assert_eq!(envelope_message(&json!({ "code": 0, "message": "0" })), "");
        assert_eq!(envelope_message(&json!({ "code": 0, "message": "" })), "");
        assert_eq!(envelope_message(&json!({ "code": -1, "msg": "角色未登录" })), "角色未登录");
        assert_eq!(envelope_code(&json!({})), 0);
        assert_eq!(envelope_code(&json!({ "code": -412 })), -412);
    }

    /// 访客降级里的限流码也算风控（实测 `/x/space/arc/search` 访客回 `-799`）。
    #[test]
    fn fetch_err_flags_all_risk_codes() {
        for code in [RISK_RATE_LIMIT, RISK_BLOCKED, RISK_FORBIDDEN, RISK_TOO_FREQUENT] {
            assert!(
                FetchErr::coded(code, String::new()).is_risk(),
                "{code} 必须算风控"
            );
        }
        // 普通业务错误（例如 -101 未登录）不能触发降级。
        assert!(!FetchErr::coded(-101, String::new()).is_risk());
        assert!(!FetchErr::plain(String::new()).is_risk());
    }

    /// 降级结果要去重、补齐合集条目缺失的作者 mid、最多 20 条。
    #[test]
    fn normalize_guest_videos_dedupes_and_fills_author() {
        // 合集条目真实形状（2026-12-14 实测）：没有 owner，只有 stat.view/danmaku。
        let archive = json!({
            "aid": 117320588531711u64,
            "bvid": "BV18fhb65EGs",
            "title": "合集条目",
            "pic": "http://i1.hdslb.com/a.jpg",
            "duration": 2022,
            "pubdate": 1790238000,
            "stat": { "view": 5088180u64, "danmaku": 13489 }
        });
        // 置顶条目是完整对象，带 owner。
        let top = json!({
            "aid": 65844602,
            "bvid": "BV1xx411c7mD",
            "title": "置顶",
            "pic": "http://i2.hdslb.com/b.jpg",
            "owner": { "mid": 546195, "name": "UP", "face": "" },
            "stat": { "view": 1, "danmaku": 2 }
        });
        let raw = vec![
            top.clone(),
            archive.clone(),
            archive.clone(), // 同一个合集里的重复条目必须并掉
            json!({ "bvid": "", "title": "无 bvid" }),
        ];
        let videos = normalize_guest_videos(&raw, "546195");
        assert_eq!(videos.len(), 2, "重复 bvid 与非法条目要滤掉");
        assert_eq!(videos[0]["bvid"], "BV1xx411c7mD");
        // 合集条目缺 owner：作者 mid 用请求的 mid 兜底，其余字段不能瞎补。
        assert_eq!(videos[1]["author"]["mid"], 546195);
        assert_eq!(videos[1]["author"]["name"], "");
        assert_eq!(videos[1]["statistics"]["play"], 5088180u64);
    }
}
