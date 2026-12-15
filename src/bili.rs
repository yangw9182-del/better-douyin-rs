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

/// `value.pointer(path).get(key)` 取整数（路径或字段缺失都算 0）。
///
/// ★ `path` 允许不带前导 `/`：`Value::pointer` 对不带 `/` 的字符串会把它整个
/// 当成空路径（`split('/').skip(1)` 之后什么都不剩），于是返回 `Some(self)`，
/// 变成从顶层取值 —— 曾经让 `field_i64_at(item, "upper", "mid")` 恒返回 0。
/// 这里统一补上 `/`，避免调用方踩坑。
fn field_i64_at(value: &Value, path: &str, key: &str) -> i64 {
    let normalized;
    let path = if path.starts_with('/') {
        path
    } else {
        normalized = format!("/{path}");
        normalized.as_str()
    };
    value
        .pointer(path)
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

/// 把 B 站给的图片地址补成绝对 URL：`//i0.hdslb.com/...` → `https://i0.hdslb.com/...`。
///
/// B 站各接口混用协议相对地址与 `http://` 两种写法（实测收藏夹条目用 `http://`），
/// 而 WebView2 在 https 页面里加载 http 图会被按混合内容拦掉，所以统一升到 https。
fn http_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if let Some(rest) = raw.strip_prefix("//") {
        return format!("https://{rest}");
    }
    if let Some(rest) = raw.strip_prefix("http://") {
        return format!("https://{rest}");
    }
    raw.to_string()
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

/// 收藏夹条目归一（`/x/v3/fav/resource/list` 的 `data.medias[]`）。
///
/// ★ 实测（2026-12-14，media_id 72204488）：`type:2` 才是视频，音频是 `type:12`；
/// `id` 是 aid 而不是 bvid，`duration` 是**秒**，`upper.face` 给的是 `http://`。
/// 只留「有 bvid + 有标题」的卡，其余（失效稿 `title` 为「已失效视频」）也留着 ——
/// 用户需要看见自己收藏里有东西失效了。
fn fav_media_of(item: &Value) -> Option<Value> {
    if field_i64(item, "type") != 2 {
        return None;
    }
    let bvid = item
        .get("bvid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let title = item
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if bvid.is_empty() || title.is_empty() {
        return None;
    }
    // `attr` 带 0x2 位是「已失效/私密」，前端据此把卡片画灰。
    let attr = field_i64(item, "attr");
    Some(json!({
        "aid": field_i64(item, "id"),
        "bvid": bvid,
        "title": title,
        "cover_url": http_url(item.get("cover").and_then(|v| v.as_str()).unwrap_or("")),
        "duration": field_i64(item, "duration"),
        "author": {
            "mid": field_i64_at(item, "upper", "mid"),
            "name": item.pointer("/upper/name").and_then(|v| v.as_str()).unwrap_or(""),
            "avatar": http_url(item.pointer("/upper/face").and_then(|v| v.as_str()).unwrap_or("")),
        },
        "fav_time": field_i64(item, "fav_time"),
        "pubtime": field_i64(item, "pubtime"),
        "intro": item.get("intro").and_then(|v| v.as_str()).unwrap_or(""),
        "attr": attr,
        "invalid": attr & 0x2 != 0,
    }))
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
        .route("/api/bili/video_detail", post(video_detail))
        .route("/api/bili/playurl", post(playurl))
        .route("/api/bili/danmaku", post(video_danmaku))
        .route("/api/bili/comments", post(comments))
        .route("/api/bili/related", post(related))
        .route("/api/bili/preview", post(preview))
        .route("/api/bili/tags", post(tag_list))
        .route("/api/bili/chapters", post(chapters))
        // PGC（番剧/影视）：另一套 API，回包字段是 `result` 不是 `data`。
        .route("/api/bili/pgc_timeline", post(pgc_timeline))
        .route("/api/bili/pgc_season", post(pgc_season))
        .route("/api/bili/pgc_playurl", post(pgc_playurl))
        .route("/api/bili/pgc_rank", post(pgc_rank))
        // 互动写接口：都必须登录 + bili_jct。前端只在播放页/卡片上点点，别自动调。
        .route("/api/bili/like", post(like))
        .route("/api/bili/coin", post(coin))
        .route("/api/bili/fav", post(fav))
        .route("/api/bili/follow", post(follow))
        .route("/api/bili/dm_send", post(dm_send))
        // 只读：拿「已赞/已投币/已收藏/已关注」四个状态（未登录一律 null）。
        .route("/api/bili/interact_state", post(interact_state))
        .route("/api/bili/fav_folders", post(fav_folders))
        // 只读的列表/详情扩展（访客都能打）：收藏夹内容、楼中楼、UP 名片。
        .route("/api/bili/fav_resources", post(fav_resources))
        .route("/api/bili/reply_replies", post(reply_replies))
        .route("/api/bili/user_card", post(user_card))
        .route("/api/bili/search", post(search))
        .route("/api/bili/suggest", post(suggest))
        .route("/api/bili/hot_search", post(hot_search))
        .route("/api/bili/ranking", post(ranking))
        // 视频流不走 `/api/media/proxy`：那条路会把每段 Range 夹到 4 MB、还会
        // 对图片做缩放，播放/拖动进度会被拖死。这里只做「补 Referer + 透传 Range」。
        .route("/api/bili/stream", get(stream))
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

/* ─────────────────── 视频详情 / 播放地址 / 弹幕 / 评论 ─────────────────── */

/// 播放/弹幕 CDN 的主机白名单。
///
/// ★ 2026-12-14 实测，同一个视频的播放地址会落在三种主机上：
/// - `upos-sz-mirror*.bilivideo.com`（普通 CDN，443）；
/// - `*.mcdn.bilivideo.cn`（**8082 端口**）；
/// - `*.edge.mountaintoys.cn`（B 站 PCDN 边缘节点，**4483 端口**）。
///
/// 所以这里按「域名后缀 + 拒绝 IP 字面量」校验，**不限制端口**：端口是 CDN
/// 自己的，锁 80/443 会把能播的地址全拒掉。后缀本身只属于 B 站，仍然挡得住
/// 本地服务和任意第三方主机。
const STREAM_ALLOW_SUFFIXES: &[&str] = &[
    "bilivideo.com",
    "bilivideo.cn",
    "bilivideo.net",
    "hdslb.com",
    "mountaintoys.cn",
    "szbdyd.com",
];

/// 校验视频流目标地址（与 `api::media_proxy_host` 同一套思路，但放宽端口）。
fn stream_target(url: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("url 不是合法绝对地址：{e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("只支持 http/https，收到 {scheme}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url 里不允许带用户名/密码".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("url 缺少主机名".to_string());
    };
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return Err("视频流不接受 IP 地址".to_string());
    }
    let host_norm = host.trim_end_matches('.').to_ascii_lowercase();
    let allowed = STREAM_ALLOW_SUFFIXES
        .iter()
        .any(|suffix| host_norm == *suffix || host_norm.ends_with(&format!(".{suffix}")));
    if !allowed {
        return Err(format!("{host_norm} 不是 B 站视频 CDN"));
    }
    Ok(host_norm)
}

/// 带自定义 `Referer` 的 GET（播放/详情接口要 `…/video/BV…/` 而不是站根）。
async fn get_json_ref(
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    referer: &str,
) -> Result<Value, FetchErr> {
    let mut req = http
        .get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, referer)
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

/// 一次二进制 GET（弹幕分片是 protobuf，不是 JSON）。
async fn get_bytes(
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    referer: &str,
) -> Result<Vec<u8>, FetchErr> {
    let mut req = http
        .get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, referer)
        .header(reqwest::header::ACCEPT, "*/*");
    if !cookie.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    let resp = req
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| FetchErr::plain(format!("请求 B 站弹幕失败：{e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(FetchErr::plain(format!(
            "B 站弹幕接口返回 HTTP {}",
            status.as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| FetchErr::plain(format!("读取弹幕分片失败：{e}")))?;
    Ok(bytes.to_vec())
}

/// 把有序参数表摊平成 `query_url` 要的切片（键借用自 map，值复制一份）。
fn params_slice<'a>(map: &'a BTreeMap<String, String>) -> Vec<(&'a str, String)> {
    map.iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect()
}

/// 把 `params` 拼成 `path?a=1&b=2`（值走 `encodeURIComponent` 口径）。
fn query_url(path: &str, params: &[(&str, String)]) -> String {
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencoding::encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{BASE_API}{path}?{query}")
}

/// 详情接口归一：视频本体 + 分 P + 合集（UGC season）。
///
/// ★ 实测 `/x/web-interface/view` **不需要签名**、访客也能打（`code:0`），
/// 所以详情直接走这条未签名路由，比 WBI 那版少一次 key 刷新。
fn detail_of(data: &Value) -> Value {
    let mut video = video_of(data).unwrap_or_else(|| json!({}));
    if let Some(obj) = video.as_object_mut() {
        obj.insert("aid".into(), json!(field_i64(data, "aid")));
        obj.insert("cid".into(), json!(field_i64(data, "cid")));
        obj.insert(
            "videos".into(),
            data.get("videos").cloned().unwrap_or(json!(1)),
        );
    }
    let mut pages = Vec::new();
    for (idx, page) in data
        .get("pages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let number = field_i64(page, "page");
        pages.push(json!({
            "cid": field_i64(page, "cid"),
            "index": if number > 0 { number } else { idx as i64 + 1 },
            "part": page.get("part").and_then(|v| v.as_str()).unwrap_or("").trim(),
            "duration": field_i64(page, "duration"),
            "width": field_i64_at(page, "/dimension", "width"),
            "height": field_i64_at(page, "/dimension", "height"),
        }));
    }
    let mut episodes = Vec::new();
    let mut season = Value::Null;
    if let Some(ugc) = data.get("ugc_season").filter(|v| v.is_object()) {
        for section in ugc
            .get("sections")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
        {
            for ep in section
                .get("episodes")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .iter()
            {
                let bvid = ep.get("bvid").and_then(|v| v.as_str()).unwrap_or("");
                if bvid.is_empty() {
                    continue;
                }
                let pic = ep
                    .pointer("/arc/pic")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim_start_matches("//")
                    .to_string();
                episodes.push(json!({
                    "bvid": bvid,
                    "aid": field_i64(ep, "aid"),
                    "cid": field_i64(ep, "cid"),
                    "title": ep.get("title").and_then(|v| v.as_str()).unwrap_or("").trim(),
                    "cover_url": if pic.is_empty() { String::new() } else if pic.starts_with("http") { pic } else { format!("https://{pic}") },
                    "duration": field_i64_at(ep, "/arc", "duration"),
                }));
            }
        }
        if !episodes.is_empty() {
            season = json!({
                "id": field_i64(ugc, "id"),
                "title": ugc.get("title").and_then(|v| v.as_str()).unwrap_or("").trim(),
                "episodes": episodes,
            });
        }
    }
    json!({ "video": video, "pages": pages, "season": season })
}

/// `POST /api/bili/video_detail` body: `{"bvid": "BV…"}`
async fn video_detail(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    if bvid.is_empty() {
        return fail("缺少 bvid");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let referer = format!("{BASE_WEB}/video/{bvid}/");
    let url = query_url("/x/web-interface/view", &[("bvid", bvid.clone())]);
    let body = match get_json_ref(&http, &url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let data = body.get("data").cloned().unwrap_or_else(|| json!({}));
    let detail = detail_of(&data);
    ok(json!({
        "success": true,
        "bvid": bvid,
        "aid": detail.pointer("/video/aid").cloned().unwrap_or(json!(0)),
        "cid": detail.pointer("/video/cid").cloned().unwrap_or(json!(0)),
        "detail": detail,
    }))
}

/// DASH 单条轨道归一（`SegmentBase` 与 `segment_base` 两种拼写都要认）。
fn dash_track(item: &Value) -> Option<Value> {
    let base = item
        .get("baseUrl")
        .or_else(|| item.get("base_url"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if base.is_empty() {
        return None;
    }
    let mut urls = vec![base];
    for backup in item
        .get("backupUrl")
        .or_else(|| item.get("backup_url"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        if let Some(u) = backup.as_str().filter(|u| !u.trim().is_empty()) {
            urls.push(u.trim().to_string());
        }
    }
    let seg = item
        .get("SegmentBase")
        .or_else(|| item.get("segment_base"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let init_range = seg
        .get("Initialization")
        .or_else(|| seg.get("initialization"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let index_range = ["indexRange", "index_range"]
        .iter()
        .find_map(|key| seg.get(*key).and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    let id = field_i64(item, "id");
    Some(json!({
        "id": id,
        "codecid": field_i64(item, "codecid"),
        "codecs": item.get("codecs").and_then(|v| v.as_str()).unwrap_or("").trim(),
        "width": field_i64(item, "width"),
        "height": field_i64(item, "height"),
        "frame_rate": item.get("frameRate").or_else(|| item.get("frame_rate")).and_then(|v| v.as_str()).unwrap_or(""),
        "bandwidth": field_i64(item, "bandwidth"),
        "urls": urls,
        "init_range": init_range,
        "index_range": index_range,
        "hdr": id == 125 || id == 126,
    }))
}

/// 轨道排序键：清晰度优先，同清晰度里 H.264 优先。
///
/// WebView2 对 HEVC/AV1 的支持取决於系统装没装解码器，H.264 是唯一保底的。
fn track_rank(track: &Value) -> (i64, i64) {
    let id = track.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let codecid = track.get("codecid").and_then(|v| v.as_i64()).unwrap_or(0);
    let codec_rank = match codecid {
        7 => 3,  // avc1
        12 => 2, // hevc
        13 => 1, // av01
        _ => 0,
    };
    (id, codec_rank)
}

/// 解析一次 playurl 回包。
///
/// `logged_in` 只用来给档位打「需登录 / 需大会员」的标记，不影响取流。
fn parse_playurl(data: &Value, want_qn: i64, logged_in: bool) -> Value {
    let quality = field_i64(data, "quality");
    let mut videos: Vec<Value> = Vec::new();
    let mut audios: Vec<Value> = Vec::new();
    if let Some(dash) = data.get("dash") {
        for item in dash
            .get("video")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
        {
            if let Some(track) = dash_track(item) {
                videos.push(track);
            }
        }
        for item in dash
            .get("audio")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
        {
            if let Some(track) = dash_track(item) {
                audios.push(track);
            }
        }
        // 杜比与 Hi-Res 是可选的嵌套结构（`dolby.audio[]` / `flac.audio{}`）。
        for item in dash
            .pointer("/dolby/audio")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
        {
            if let Some(track) = dash_track(item) {
                audios.push(track);
            }
        }
        if let Some(item) = dash.pointer("/flac/audio").filter(|v| v.is_object()) {
            if let Some(track) = dash_track(item) {
                audios.push(track);
            }
        }
    }
    // 主轨道在前：清晰度降序，同清晰度 H.264 优先；HDR 只在没有别的时出现。
    videos.sort_by(|a, b| track_rank(b).cmp(&track_rank(a)));
    let sdr: Vec<Value> = videos
        .iter()
        .filter(|t| t.get("hdr").and_then(|v| v.as_bool()) != Some(true))
        .cloned()
        .collect();
    if !sdr.is_empty() {
        videos = sdr;
    }
    audios.sort_by(|a, b| {
        let key = |t: &Value| t.get("bandwidth").and_then(|v| v.as_i64()).unwrap_or(0);
        key(b).cmp(&key(a))
    });

    let mut accept: Vec<Value> = Vec::new();
    let descriptions = data
        .get("accept_description")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for (idx, qn) in data
        .get("accept_quality")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let Some(qn) = qn.as_i64() else { continue };
        if accept.iter().any(|v| v.get("qn") == Some(&json!(qn))) {
            continue;
        }
        let label = descriptions
            .get(idx)
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| quality_label(qn).to_string());
        let available = videos.iter().any(|t| t.get("id") == Some(&json!(qn)));
        accept.push(json!({
            "qn": qn,
            "label": label,
            "need_login": !logged_in && qn >= 80 && !available,
            "need_vip": qn >= 112 && !available,
        }));
    }

    let durl = data
        .get("durl")
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .filter(|entry| entry.get("url").and_then(|v| v.as_str()).is_some_and(|u| !u.trim().is_empty()));
    let mp4 = match durl {
        Some(entry) => {
            let url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
            let backups: Vec<String> = entry
                .get("backup_url")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            json!({
                "url": url,
                "backup_urls": backups,
                "size": field_i64(entry, "size"),
                "length_ms": field_i64(entry, "length"),
            })
        }
        None => Value::Null,
    };

    json!({
        "quality": quality,
        "quality_label": quality_label(quality),
        "want_qn": want_qn,
        "timelength_ms": field_i64(data, "timelength"),
        "is_drm": data.get("is_drm").cloned().unwrap_or(json!(false)),
        "accept": accept,
        "dash": {
            "duration_ms": data.pointer("/dash/duration").and_then(|v| v.as_i64()).unwrap_or(0) * 1000,
            "videos": videos,
            "audios": audios,
        },
        "mp4": mp4,
    })
}

/// 清晰度码的中文名（接口没给 `accept_description` 时的兜底）。
fn quality_label(qn: i64) -> &'static str {
    match qn {
        127 => "超高清 8K",
        126 => "杜比视界",
        125 => "真彩 HDR",
        120 => "超清 4K",
        116 => "高清 1080P60",
        112 => "高清 1080P+",
        80 => "高清 1080P",
        74 => "高清 720P60",
        64 => "高清 720P",
        32 => "清晰 480P",
        16 => "流畅 360P",
        6 => "极速 240P",
        _ => "未知清晰度",
    }
}

/// `POST /api/bili/playurl` body: `{"bvid": "BV…", "cid": 123, "qn": 80, "mode": "auto"}`
///
/// 取流顺序（照参考实现，实测都成立）：
/// 1. **未签名 + `try_look=1`**：访客也能拿到 DASH，qn=80 时回 1080P 的 12 条轨道；
/// 2. 上一步没给 DASH 且**已登录**：走 `/x/player/wbi/playurl` 签名接口；
/// 3. 还没有：退回**渐进式 MP4**（`fnval=1`），一个文件 + Range 就能播。
///
/// `mode: "mp4"` 直接跳到第 3 步：内置播放器只认 `<video src>`，渐进式 MP4 是
/// 唯一零依赖能播的形态（DASH 要 MSE + 自己拼 init/media 分片，WebView2 里
/// 没有一个能省的前提）。访客的 MP4 档位上限 720P（qn 被夹到 16..=64），
/// 登录后 QN 80 会直接回 1080P 的单个 MP4。
async fn playurl(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    let cid = int_of(&payload, "cid", 0);
    if bvid.is_empty() || cid <= 0 {
        return fail("缺少 bvid / cid（先用 /api/bili/video_detail 取 cid）");
    }
    let qn = match int_of(&payload, "qn", 80) {
        q if q <= 0 => 80,
        q => q,
    };
    let mp4_only = str_of(&payload, "mode") == "mp4";
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let logged_in = session.logged_in();
    let referer = format!("{BASE_WEB}/video/{bvid}/");

    let params = |fnval: &str, qn_value: i64, try_look: bool| -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("bvid".into(), bvid.clone());
        map.insert("cid".into(), cid.to_string());
        map.insert("qn".into(), qn_value.to_string());
        map.insert("fnval".into(), fnval.into());
        map.insert("fnver".into(), "0".into());
        map.insert("fourk".into(), "1".into());
        // 带上它才会回 `volume.measured_i`（响度归一用），不带是 null。
        map.insert("voice_balance".into(), "1".into());
        if try_look {
            map.insert("try_look".into(), "1".into());
        }
        map
    };
    let to_slice = params_slice;
    let has_dash = |data: &Value| {
        data.pointer("/dash/video")
            .and_then(|v| v.as_array())
            .is_some_and(|list| !list.is_empty())
    };
    let has_durl = |data: &Value| {
        data.pointer("/durl/0/url")
            .and_then(|v| v.as_str())
            .is_some_and(|u| !u.trim().is_empty())
    };

    let mut data: Option<Value> = None;
    let mut last_error: Option<String> = None;

    // 1) 未签名 try_look（访客高清 DASH）—— `mode:"mp4"` 时跳过。
    if !mp4_only {
        let unsigned = params("4048", qn.max(80), true);
        match get_json_ref(
            &http,
            &query_url("/x/player/playurl", &to_slice(&unsigned)),
            &cookie,
            &referer,
        )
        .await
        {
            Ok(body) => {
                let code = envelope_code(&body);
                if code == 0 {
                    data = body.get("data").cloned();
                } else {
                    last_error = Some(code_text(code, &envelope_message(&body)));
                }
            }
            Err(e) => last_error = Some(e.message),
        }

        // 2) 登录态签名接口
        if logged_in && !data.as_ref().is_some_and(|d| has_dash(d)) {
            match get_wbi(&http, "/x/player/wbi/playurl", params("4048", qn, false)).await {
                Ok(body) => {
                    if body.get("data").is_some_and(|d| has_dash(d)) {
                        data = body.get("data").cloned();
                    }
                }
                Err(e) => last_error = Some(e.message),
            }
        }
    }

    // 3) 渐进式 MP4 兜底（`mode:"mp4"` 时这是唯一一路）
    if mp4_only
        || !data
            .as_ref()
            .is_some_and(|d| has_dash(d) || has_durl(d))
    {
        let mp4_qn = if logged_in { qn } else { qn.clamp(16, 64) };
        let mp4 = params("1", mp4_qn, !logged_in);
        match get_json_ref(
            &http,
            &query_url("/x/player/playurl", &to_slice(&mp4)),
            &cookie,
            &referer,
        )
        .await
        {
            Ok(body) => {
                let code = envelope_code(&body);
                if code == 0 {
                    data = body.get("data").cloned();
                } else {
                    last_error = Some(code_text(code, &envelope_message(&body)));
                }
            }
            Err(e) => last_error = Some(e.message),
        }
    }

    let Some(data) = data else {
        return fail(last_error.unwrap_or_else(|| "B 站没有下发播放地址".to_string()));
    };
    let parsed = parse_playurl(&data, qn, logged_in);
    if parsed.pointer("/mp4").is_none_or(|v| v.is_null())
        && !parsed
            .pointer("/dash/videos")
            .and_then(|v| v.as_array())
            .is_some_and(|list| !list.is_empty())
    {
        return fail("B 站没有下发可播放的流（可能是版权受限或大会员专享）");
    }
    ok(json!({
        "success": true,
        "bvid": bvid,
        "cid": cid,
        "logged_in": logged_in,
        "stream_base": "/api/bili/stream?url=",
        "play": parsed,
    }))
}

/* ──────────────────────────── 弹幕（protobuf）──────────────────────────── */

/// 弹幕分片是 6 分钟一段（参考实现 `dmSegmentSeconds = 360`）。
const DM_SEGMENT_SECS: i64 = 360;
/// 最多 60 段 = 6 小时，够任何正片。
const DM_MAX_SEGMENTS: i64 = 60;
/// 单段最多取 3000 条，避免开头弹幕爆掉的视频把后面挤没。
const DM_MAX_PER_SEGMENT: usize = 3000;

/// 该取几段弹幕（按视频时长向上取整，夹到 1..=60）。
fn danmaku_segment_count(duration_secs: i64) -> i64 {
    if duration_secs <= 0 {
        return 1;
    }
    let count = (duration_secs + DM_SEGMENT_SECS - 1) / DM_SEGMENT_SECS;
    count.clamp(1, DM_MAX_SEGMENTS)
}

/// 极简 protobuf 读取器（只够读弹幕，不引 `prost`）。
struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        ProtoReader { buf, pos: 0 }
    }

    fn eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut value: u64 = 0;
        let mut shift = 0;
        while self.pos < self.buf.len() {
            let byte = self.buf[self.pos];
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
        None
    }

    /// 返回 `(field, wire)`；流结束回 `None`。
    fn read_tag(&mut self) -> Option<(u64, u64)> {
        let tag = self.read_varint()?;
        Some((tag >> 3, tag & 0x7))
    }

    fn read_bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if len > self.buf.len().saturating_sub(self.pos) {
            return None;
        }
        let start = self.pos;
        self.pos += len;
        Some(&self.buf[start..self.pos])
    }

    fn skip(&mut self, wire: u64) -> Option<()> {
        match wire {
            0 => self.read_varint().map(|_| ()),
            1 => {
                if self.buf.len().saturating_sub(self.pos) < 8 {
                    return None;
                }
                self.pos += 8;
                Some(())
            }
            2 => self.read_bytes().map(|_| ()),
            5 => {
                if self.buf.len().saturating_sub(self.pos) < 4 {
                    return None;
                }
                self.pos += 4;
                Some(())
            }
            _ => None,
        }
    }
}

/// 解析一段 `DmSegMobileReply`：
///
/// ```text
/// message DmSegMobileReply { repeated DanmakuElem elems = 1; }
/// message DanmakuElem {
///   int64  id = 1; int32 progress = 2 (ms); int32 mode = 3;
///   int32  fontsize = 4; uint32 color = 5 (0xRRGGBB);
///   string midHash = 6; string content = 7; ...
/// }
/// ```
///
/// 容错原则：任何一条字段不合法就跳过那一条，不整段失败 —— 弹幕是锦上添花，
/// 不能因为一条坏数据让整集没弹幕。
fn parse_danmaku_segment(bytes: &[u8], limit: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut reader = ProtoReader::new(bytes);
    while !reader.eof() {
        let Some((field, wire)) = reader.read_tag() else {
            break;
        };
        if field != 1 || wire != 2 {
            if reader.skip(wire).is_none() {
                break;
            }
            continue;
        }
        let Some(elem) = reader.read_bytes() else {
            break;
        };
        if let Some(item) = parse_danmaku_elem(elem) {
            out.push(item);
            if limit > 0 && out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn parse_danmaku_elem(bytes: &[u8]) -> Option<Value> {
    let mut id: i64 = 0;
    let mut at_ms: i64 = 0;
    let mut mode: i64 = 1;
    let mut color: i64 = 0xFF_FFFF;
    let mut text = String::new();
    let mut reader = ProtoReader::new(bytes);
    while !reader.eof() {
        let (field, wire) = reader.read_tag()?;
        match field {
            1 | 2 | 3 | 5 if wire == 0 => {
                let value = reader.read_varint()? as i64;
                match field {
                    1 => id = value,
                    2 => at_ms = value.max(0),
                    3 => mode = value,
                    _ => color = value,
                }
            }
            7 if wire == 2 => {
                let raw = reader.read_bytes()?;
                text = String::from_utf8_lossy(raw).into_owned();
            }
            _ => reader.skip(wire)?,
        }
    }
    let text = text.trim().to_string();
    if text.is_empty() {
        return None;
    }
    // 反向滚动（6）在网页播放器里就是普通滚动；越界颜色（例如 255255255）回白。
    if mode == 6 {
        mode = 1;
    }
    if !(0..=0xFF_FFFF).contains(&color) {
        color = 0xFF_FFFF;
    }
    Some(json!({
        "id": id,
        "at": at_ms as f64 / 1000.0,
        "mode": mode,
        "color": color,
        "text": text,
    }))
}

/// 同步取一段弹幕（1 基下标）。
async fn fetch_danmaku_segment(
    http: &reqwest::Client,
    cid: i64,
    index: i64,
    cookie: &str,
    referer: &str,
) -> Result<Vec<Value>, FetchErr> {
    let url = format!("{BASE_API}/x/v2/dm/web/seg.so?type=1&oid={cid}&segment_index={index}");
    let bytes = get_bytes(http, &url, cookie, referer).await?;
    Ok(parse_danmaku_segment(&bytes, DM_MAX_PER_SEGMENT))
}

/// `POST /api/bili/danmaku` body: `{"cid": 123, "duration": 197}`
///
/// 按 6 分钟分片并发取（最多 4 路并发），合并后按时间排序。
async fn video_danmaku(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let cid = int_of(&payload, "cid", 0);
    if cid <= 0 {
        return fail("缺少 cid");
    }
    let duration = int_of(&payload, "duration", 0);
    let segments = danmaku_segment_count(duration);
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    // 弹幕接口只认站根 Referer（参考实现 `defaultReferer`）。
    let referer = format!("{BASE_WEB}/");

    let tasks = futures_util::stream::iter((1..=segments).map(|index| {
        let http = http.clone();
        let cookie = cookie.clone();
        let referer = referer.clone();
        async move { fetch_danmaku_segment(&http, cid, index, &cookie, &referer).await }
    }));
    let results: Vec<Result<Vec<Value>, FetchErr>> = {
        use futures_util::StreamExt as _;
        tasks.buffer_unordered(4).collect().await
    };

    let mut items = Vec::new();
    let mut failed = 0usize;
    let mut first_error: Option<String> = None;
    for result in results {
        match result {
            Ok(mut list) => items.append(&mut list),
            Err(e) => {
                failed += 1;
                first_error.get_or_insert(e.message);
            }
        }
    }
    if items.is_empty() {
        if let Some(message) = first_error {
            return fail(format!("弹幕取不到：{message}"));
        }
        return ok(json!({
            "success": true,
            "cid": cid,
            "segments": segments,
            "failed_segments": failed,
            "count": 0,
            "items": [],
        }));
    }
    items.sort_by(|a, b| {
        let key = |v: &Value| v.get("at").and_then(|x| x.as_f64()).unwrap_or(0.0);
        key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
    });
    ok(json!({
        "success": true,
        "cid": cid,
        "segments": segments,
        "failed_segments": failed,
        "count": items.len(),
        "items": items,
    }))
}

/* ──────────────────────────────── 评论区 ──────────────────────────────── */

/// 一条评论归一：只留前端要用的字段（含楼中楼预览）。
fn comment_of(reply: &Value) -> Option<Value> {
    let rpid = field_i64(reply, "rpid");
    let message = reply
        .pointer("/content/message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if rpid <= 0 || message.is_empty() {
        return None;
    }
    let location = reply
        .pointer("/reply_control/location")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    // `location` 的真实形状是 `IP属地：上海`，去掉前缀只留地名；没有前缀就原样留着。
    let location = location
        .strip_prefix("IP属地：")
        .unwrap_or(location.as_str())
        .trim()
        .to_string();
    let mut pictures = Vec::new();
    for pic in reply
        .pointer("/content/pictures")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        if let Some(src) = pic.get("img_src").and_then(|v| v.as_str()) {
            pictures.push(json!({
                "url": src.trim_start_matches("//"),
                "width": field_i64(pic, "img_width"),
                "height": field_i64(pic, "img_height"),
            }));
        }
    }
    let mut previews = Vec::new();
    for sub in reply
        .get("replies")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        if let Some(item) = comment_of(sub) {
            previews.push(item);
        }
    }
    Some(json!({
        "rpid": rpid,
        "mid": field_i64(reply, "mid"),
        "author": reply.pointer("/member/uname").and_then(|v| v.as_str()).unwrap_or("").trim(),
        "avatar": reply.pointer("/member/avatar").and_then(|v| v.as_str()).unwrap_or(""),
        "level": field_i64(reply.pointer("/member/level_info").unwrap_or(&Value::Null), "current_level"),
        "vip": reply.pointer("/member/vip/vipStatus").and_then(|v| v.as_i64()).unwrap_or(0) == 1,
        "likes": field_i64(reply, "like"),
        "liked": field_i64(reply, "action") == 1,
        "reply_count": field_i64(reply, "rcount"),
        "created": field_i64(reply, "ctime"),
        "location": location,
        "message": message,
        "pictures": pictures,
        "preview_replies": previews,
    }))
}

/// `POST /api/bili/comments` body: `{"aid": 123, "mode": 3, "offset": ""}`
///
/// ★ 实测未签名的 `/x/v2/reply/main` 访客能打（`code:0`，带 `pagination_str`），
/// 而签名的 `/x/v2/reply/wbi/main` 对访客回 `-403`。所以这里走未签名版，
/// `pagination_str` 必须是 **紧凑 JSON**（`{"offset":""}`），带空格会被回 `-404`。
async fn comments(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aid = int_of(&payload, "aid", 0);
    if aid <= 0 {
        return fail("缺少 aid（先用 /api/bili/video_detail 取）");
    }
    let mode = match int_of(&payload, "mode", 3) {
        2 => 2,
        _ => 3,
    };
    let offset = str_of(&payload, "offset");
    let pagination = json!({ "offset": offset }).to_string();
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = format!(
        "{BASE_API}/x/v2/reply/main?type=1&oid={aid}&mode={mode}&plat=1&web_location=1315875&pagination_str={}",
        urlencoding::encode(&pagination)
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let cursor = body.pointer("/data/cursor").cloned().unwrap_or_else(|| json!({}));
    let mut items = Vec::new();
    if offset.is_empty() {
        for reply in body
            .pointer("/data/top_replies")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
        {
            if let Some(mut item) = comment_of(reply) {
                item["pinned"] = json!(true);
                items.push(item);
            }
        }
    }
    for reply in body
        .pointer("/data/replies")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        if let Some(item) = comment_of(reply) {
            items.push(item);
        }
    }
    let next_offset = cursor
        .pointer("/pagination_reply/next_offset")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_end = cursor.get("is_end").and_then(|v| v.as_bool()).unwrap_or(true);
    let total = field_i64(&cursor, "all_count");
    ok(json!({
        "success": true,
        "items": items,
        "next_offset": if is_end { "" } else { next_offset.as_str() },
        "has_more": !is_end && !next_offset.is_empty(),
        "total": total,
        "mode": mode,
    }))
}

/// `POST /api/bili/related` body: `{"bvid": "BV…"}`
async fn related(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    if bvid.is_empty() {
        return fail("缺少 bvid");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url("/x/web-interface/archive/related", &[("bvid", bvid.clone())]);
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/video/{bvid}/"))
        .await
    {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let items = body
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    ok(json!({ "success": true, "videos": videos_of(&items) }))
}

/* ─────────────────────── 进度条预览帧 / 标签 ─────────────────────── */

/// 把 `//i0.hdslb.com/x.jpg` 这种协议相对地址补成 `https://`。
fn sheet_url(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        String::new()
    } else if text.starts_with("http") {
        text.to_string()
    } else {
        format!("https://{}", text.trim_start_matches("//"))
    }
}

/// `/x/player/videoshot` 的 `data` → 前端能直接铺的雪碧图信息。
///
/// ★ 实测语义（2026-12-14，两个样本：3:32 的 `index` 有 33 项、末项 211；
/// 长视频 503 项、末项 2905）：**`index` 的每一项就是该缩略图的秒数**，
/// 张数 = `index.len()`，第 `i` 张落在 `image[i / (cols*rows)]` 的第
/// `i % (cols*rows)` 格（`col = i % cols`，`row = i / cols`）。
///
/// 所以这里不解码成 `{x,y}` 列表 —— 只把「几列几行、格子多大、每张的秒数」
/// 交出去，前端按下标自己算，回包小一半。
fn preview_of(data: &Value) -> Value {
    let sheets: Vec<String> = data
        .get("image")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str())
                .map(sheet_url)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let cols = field_i64(data, "img_x_len").clamp(1, 20);
    let rows = field_i64(data, "img_y_len").clamp(1, 20);
    let cell_w = field_i64(data, "img_x_size").clamp(0, 4000);
    let cell_h = field_i64(data, "img_y_size").clamp(0, 4000);
    let times: Vec<i64> = data
        .get("index")
        .and_then(|v| v.as_array())
        .map(|list| list.iter().filter_map(|v| v.as_i64()).filter(|t| *t >= 0).collect())
        .unwrap_or_default();
    // 雪碧图都没有时 `times` 再多也没用，直接按空处理，让前端不画这条预览条。
    let usable = !sheets.is_empty() && cell_w > 0 && cell_h > 0 && !times.is_empty();
    json!({
        "sheets": sheets,
        "cols": cols,
        "rows": rows,
        "cell_w": cell_w,
        "cell_h": cell_h,
        "times": times,
        "count": times.len(),
        "usable": usable,
    })
}

/// `POST /api/bili/preview` body: `{"bvid": "BV…", "cid": 123}`
///
/// 进度条悬停预览帧。`data.image` 是雪碧图列表（长视频会有好几张），
/// `data.index` 是逐张的秒数（见 `preview_of` 的实测说明）。
async fn preview(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    let cid = int_of(&payload, "cid", 0);
    if cid <= 0 {
        return fail("缺少 cid");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let mut query = vec![("cid", cid.to_string()), ("index", "1".to_string())];
    if !bvid.is_empty() {
        query.push(("bvid", bvid.clone()));
    }
    let url = query_url("/x/player/videoshot", &query);
    let referer = if bvid.is_empty() {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/video/{bvid}/")
    };
    let body = match get_json_ref(&http, &url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let data = body.get("data").unwrap_or(&Value::Null);
    let info = preview_of(data);
    ok(json!({ "success": true, "bvid": bvid, "cid": cid, "preview": info }))
}

/// 标签归一：只留 `{id, name, jump_url}`（`jump_url` 多为空，前端自己拼搜索页）。
fn tags_of(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| {
            let name = item
                .get("tag_name")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            if name.is_empty() {
                return None;
            }
            Some(json!({
                "id": field_i64(item, "tag_id"),
                "name": name,
                "jump_url": item.get("jump_url").and_then(|v| v.as_str()).unwrap_or(""),
            }))
        })
        .collect()
}

/// `POST /api/bili/tags` body: `{"bvid": "BV…"}`
///
/// `/x/web-interface/view/detail/tag` —— 访客未签名 `code:0`（实测 2026-12-14，
/// 一次回 6~10 个标签）。这个接口的 `data` 直接就是数组，不是 `{list: []}`。
async fn tag_list(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    if bvid.is_empty() {
        return fail("缺少 bvid");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url("/x/web-interface/view/detail/tag", &[("bvid", bvid.clone())]);
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/video/{bvid}/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let items = body
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    ok(json!({ "success": true, "bvid": bvid, "tags": tags_of(&items) }))
}

/// `/x/player/v2` 的 `data.view_points` → 章节列表。
///
/// ★ 实测（2026-12-14，排行榜前 30 条里挑出 3 个样本）：`view_points` 是
/// `[{type:2, from, to, content, imgUrl, logoUrl, team_type, team_name}]`，
/// `from`/`to` 是**秒**，`imgUrl` 是章节首帧（`http://i0.hdslb.com/bfs/vchapter/…`）。
/// `type:2` 是普通章节，其它 type 见过但没语义，先只留 2。
///
/// 章节之间有 1 秒左右的空洞是正常的（B 站按看点切），所以这里不尝试「补齐」
/// —— 补出来的是假章节，比空着更糟。
fn chapters_of(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| {
            let content = item
                .get("content")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            let from = field_i64(item, "from").max(0);
            let to = field_i64(item, "to").max(0);
            if content.is_empty() || to <= from {
                return None;
            }
            // type 缺省时按章节处理（实测都有 type:2，但别因此丢章节）。
            let kind = field_i64(item, "type");
            if kind != 0 && kind != 2 {
                return None;
            }
            Some(json!({
                "from": from,
                "to": to,
                "content": content,
                "img": sheet_url(item.get("imgUrl").and_then(|v| v.as_str()).unwrap_or("")),
            }))
        })
        .collect()
}

/// `POST /api/bili/chapters` body: `{"bvid": "BV…", "cid": 123}`
///
/// 章节看点来自 `/x/player/v2`。★ 实测这个接口**免签名**（2026-12-14：
/// 带 `aid`+`cid` 回 `code:0`；只给 `cid` 回 `-400`），所以不必走 WBI，
/// 少一次 key 刷新。`view_points` 空（多数短视频）时回空数组，不是错误。
async fn chapters(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    let aid = int_of(&payload, "aid", 0);
    let cid = int_of(&payload, "cid", 0);
    if cid <= 0 || (aid <= 0 && bvid.is_empty()) {
        return fail("缺少 cid（还需要 aid 或 bvid，只给 cid 会 -400）");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let mut query = vec![("cid", cid.to_string())];
    if aid > 0 {
        query.push(("aid", aid.to_string()));
    }
    if !bvid.is_empty() {
        query.push(("bvid", bvid.clone()));
    }
    let url = query_url("/x/player/v2", &query);
    let referer = if bvid.is_empty() {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/video/{bvid}/")
    };
    let body = match get_json_ref(&http, &url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let items = body
        .pointer("/data/view_points")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    ok(json!({ "success": true, "bvid": bvid, "cid": cid, "chapters": chapters_of(&items) }))
}

/* ─────────────────────── PGC（番剧/影视）─────────────────────── */

/// 番剧时间表的 `result` → 天列表。
///
/// ★ 实测（2026-12-14）`/pgc/web/timeline?types=1&before=6&after=6` 回
/// `result: [{date, day_of_week, episodes: [{season_id, episode_id, title,
/// cover, pub_time, pub_index}]}]`。`pub_time` 是 **"10:00" 字符串**（当天的
/// 钟点），不是时间戳 —— 所以原样交出去，别试着转 epoch。
fn timeline_of(days: &[Value]) -> Vec<Value> {
    days.iter()
        .filter_map(|day| {
            let mut episodes = Vec::new();
            for ep in day
                .get("episodes")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .iter()
            {
                let season_id = field_i64(ep, "season_id");
                let title = ep
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .unwrap_or("");
                if season_id <= 0 || title.is_empty() {
                    continue;
                }
                episodes.push(json!({
                    "season_id": season_id,
                    "episode_id": field_i64(ep, "episode_id"),
                    "title": title,
                    "cover": sheet_url(ep.get("cover").and_then(|v| v.as_str()).unwrap_or("")),
                    "pub_time": ep.get("pub_time").and_then(|v| v.as_str()).unwrap_or(""),
                    "pub_index": ep.get("pub_index").and_then(|v| v.as_str()).unwrap_or(""),
                }));
            }
            if episodes.is_empty() {
                return None;
            }
            Some(json!({
                "date": day.get("date").and_then(|v| v.as_str()).unwrap_or(""),
                "day_of_week": day.get("day_of_week").and_then(|v| v.as_i64()).unwrap_or(0),
                "episodes": episodes,
            }))
        })
        .collect()
}

/// `POST /api/bili/pgc_timeline` body: `{}`（可选 `{"types": 1}`）
///
/// `/pgc/web/timeline`：番剧更新表。
///
/// ★ 实测（2026-12-14，逐 types 数条目）：只有 **1（番剧）28 集 / 4（国创）16 集 /
/// 3（纪录片）2 集** 真有排期；`types=2/5/6/7/8` 都回 `code:0` 但每集为空 ——
/// 电影/电视剧/综艺本来就没有「每周更新」概念，所以前端不该给它们留更新表入口
/// （它们走 [`pgc_rank`]）。这里只放行有排期的三个，其余一律按 1 处理。
async fn pgc_timeline(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let kind = match int_of(&payload, "types", 1) {
        t @ (1 | 3 | 4) => t,
        _ => 1,
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/pgc/web/timeline",
        &[
            ("types", kind.to_string()),
            ("before", "6".to_string()),
            ("after", "6".to_string()),
        ],
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/anime/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let days = body
        .pointer("/result")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    ok(json!({ "success": true, "types": kind, "days": timeline_of(&days) }))
}

/// `/pgc/web/rank/list` 的 `result.list[]` → 番剧榜条目。
///
/// ★ 实测（2026-12-14，`day=3&season_type=1`，98 条）：
/// `{season_id, title, cover, rating:"8.8分", rank, url, copyright, badge:"大会员",
///  badge_info:{text, bg_color}, new_ep:{cover, index_show:"更新至第1283话"},
///  stat:{view, danmaku, follow, series_follow}}`。
/// 电影/纪录片/国创/电视剧走同一个接口换 `season_type`（2/3/4/5），
/// 只有综艺（7）回空列表 —— 已实测。
fn pgc_rank_of(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| {
            let season_id = field_i64(item, "season_id");
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            if season_id <= 0 || title.is_empty() {
                return None;
            }
            Some(json!({
                "season_id": season_id,
                "title": title,
                "cover_url": http_url(item.get("cover").and_then(|v| v.as_str()).unwrap_or("")),
                "rating": item.get("rating").and_then(|v| v.as_str()).unwrap_or(""),
                "rank": field_i64(item, "rank"),
                "badge": item.get("badge").and_then(|v| v.as_str()).unwrap_or(""),
                "new_ep": item.pointer("/new_ep/index_show").and_then(|v| v.as_str()).unwrap_or(""),
                "copyright": item.get("copyright").and_then(|v| v.as_str()).unwrap_or(""),
                "stat": {
                    "play": field_i64_at(item, "stat", "view"),
                    "danmaku": field_i64_at(item, "stat", "danmaku"),
                    "follow": field_i64_at(item, "stat", "follow"),
                },
            }))
        })
        .collect()
}

/// `POST /api/bili/pgc_rank` body: `{"season_type": 1, "day": 3}`
///
/// 番剧/影视排行榜（PGC 那条 `/pgc/web/rank/list`，不是 UGC 的 `ranking/v2`）。
/// 实测访客 `code:0`：`season_type` 1=番剧 98 条、2=电影 48、3=纪录片 50、
/// 4=国创 46、5=电视剧 50；7=综艺回空。`day` 支持 3/7（三日榜/周榜），
/// 不支持就回落到 3 —— 这三日榜就是网页端默认那个。
async fn pgc_rank(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let season_type = match int_of(&payload, "season_type", 1) {
        t @ (1 | 2 | 3 | 4 | 5) => t,
        _ => 1,
    };
    let day = match int_of(&payload, "day", 3) {
        d @ (3 | 7) => d,
        _ => 3,
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/pgc/web/rank/list",
        &[
            ("day", day.to_string()),
            ("season_type", season_type.to_string()),
        ],
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/v/popular/rank/bangumi")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let items = body
        .pointer("/result/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let shows = pgc_rank_of(&items);
    ok(json!({
        "success": true,
        "season_type": season_type,
        "day": day,
        "shows": shows,
        // 综艺类没有榜（实测 season_type=7 恒空），交给前端显示空态而不是报错。
        "empty_hint": if shows.is_empty() { "这个分类暂时没有榜单" } else { "" },
    }))
}

/// `/pgc/view/web/season` 的 `result` → 季度详情。
///
/// ★ 实测（2026-12-14，season_id=374576）：`result` 里
/// `season_title/title/evaluate/cover/areas/stars(actually styles)/publish/stat`
/// 和 `episodes: [{id, ep_id, aid, bvid, cid, title, long_title, cover,
/// duration(毫秒!), pub_time, badge}]`。`duration` 是**毫秒**（1385000 = 23:05），
/// 跟 UGC 的秒数不一样，这里统一换成秒交出去，前端不用再记两套。
fn season_of(result: &Value) -> Value {
    let mut episodes = Vec::new();
    for ep in result
        .get("episodes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        let ep_id = field_i64(ep, "ep_id").max(field_i64(ep, "id"));
        let cid = field_i64(ep, "cid");
        if ep_id <= 0 || cid <= 0 {
            continue;
        }
        let long_title = ep
            .get("long_title")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        let short = ep
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        let duration_ms = field_i64(ep, "duration");
        episodes.push(json!({
            "ep_id": ep_id,
            "aid": field_i64(ep, "aid"),
            "bvid": ep.get("bvid").and_then(|v| v.as_str()).unwrap_or(""),
            "cid": cid,
            "title": if long_title.is_empty() { short } else { long_title },
            "index": short,
            "cover": sheet_url(ep.get("cover").and_then(|v| v.as_str()).unwrap_or("")),
            // 秒（原值是毫秒）；接口偶尔给 0，那就保持 0。
            "duration": if duration_ms > 0 { duration_ms / 1000 } else { 0 },
            "pub_time": field_i64(ep, "pub_time"),
            "badge": ep.get("badge").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }
    let styles: Vec<String> = result
        .get("styles")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .collect();
    let areas: Vec<String> = result
        .get("areas")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect();
    json!({
        "season_id": field_i64(result, "season_id"),
        "title": result
            .get("season_title")
            .and_then(|v| v.as_str())
            .or_else(|| result.get("title").and_then(|v| v.as_str()))
            .map(|s| s.trim())
            .unwrap_or(""),
        "subtitle": result.get("subtitle").and_then(|v| v.as_str()).unwrap_or(""),
        "evaluate": result.get("evaluate").and_then(|v| v.as_str()).unwrap_or(""),
        "cover": sheet_url(result.get("cover").and_then(|v| v.as_str()).unwrap_or("")),
        "square_cover": sheet_url(
            result.get("square_cover").and_then(|v| v.as_str()).unwrap_or(""),
        ),
        "styles": styles,
        "areas": areas,
        "total": field_i64(result, "total_count"),
        "newest_ep": field_i64(result, "newest_ep_index"),
        "stat": {
            "views": field_i64_at(result, "/stat", "views"),
            "favorites": field_i64_at(result, "/stat", "favorites"),
            "likes": field_i64_at(result, "/stat", "likes"),
            "coins": field_i64_at(result, "/stat", "coins"),
        },
        "episodes": episodes,
    })
}

/// `POST /api/bili/pgc_season` body: `{"season_id": 374576}`
///
/// `/pgc/view/web/season`：季度详情 + 全部分集（**未签名、访客可用**）。
/// ★ PGC 接口的回包字段是 `result` 而不是 UGC 的 `data`，这是两套 API 最大的差别。
async fn pgc_season(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let season_id = int_of(&payload, "season_id", 0);
    if season_id <= 0 {
        return fail("缺少 season_id");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url("/pgc/view/web/season", &[("season_id", season_id.to_string())]);
    let referer = format!("{BASE_WEB}/bangumi/play/ss{season_id}");
    let body = match get_json_ref(&http, &url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let result = body.get("result").cloned().unwrap_or(Value::Null);
    if !result.is_object() {
        return fail("B 站没有返回这个季度的信息（可能地区受限）");
    }
    ok(json!({ "success": true, "season_id": season_id, "season": season_of(&result) }))
}

/// `POST /api/bili/pgc_playurl` body: `{"ep_id": 8557749, "cid": 44073684364, "qn": 80, "mode": "mp4"}`
///
/// 番剧单集取流。实测（2026-12-14，ep_id=8557749）：
/// - `fnval=16` → `result.dash.{video,audio}`（4 视频 + 3 音频），`accept_quality=[64,32,16]`；
/// - `fnval=1`  → `result.durl[0]`（1 条渐进式 MP4，带 `backup_url`/`size`/`length`）；
/// - 回包字段同样是 `result`，不是 `data`。
///
/// ★ 弹幕 / 预览帧 / 评语**不需要新接口**：番剧分集自带 `cid` / `bvid` / `aid`，
/// 现有 UGC 的三条路直接可用（实测 ep8557749：`seg.so` 前 3 段 3275/1502/1353 字节、
/// `videoshot` 170 帧 480x270、未签名 `reply/main` 访客 `code:0` 3 条）。只有签名的
/// `reply/wbi/main` 对番剧 aid 回 `-403`，所以评语必须走未签名那条（现有实现就是）。
///
/// ★ 番剧的 `qn` 上限跟账号有关（非大会员常见 720P 封顶），所以拿不到目标
/// 清晰度时不要报错，按 B 站下发的为准。
async fn pgc_playurl(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let ep_id = int_of(&payload, "ep_id", 0);
    let cid = int_of(&payload, "cid", 0);
    if ep_id <= 0 || cid <= 0 {
        return fail("缺少 ep_id / cid（先用 /api/bili/pgc_season 取分集）");
    }
    let qn = match int_of(&payload, "qn", 80) {
        q if q <= 0 => 80,
        q => q,
    };
    let mp4_only = str_of(&payload, "mode") == "mp4";
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let logged_in = session.logged_in();
    let referer = format!("{BASE_WEB}/bangumi/play/ep{ep_id}");
    let url = query_url(
        "/pgc/player/web/playurl",
        &[
            ("ep_id", ep_id.to_string()),
            ("cid", cid.to_string()),
            ("qn", qn.to_string()),
            ("fnval", if mp4_only { "1" } else { "16" }.to_string()),
            ("fnver", "0".to_string()),
            ("fourk", "1".to_string()),
        ],
    );
    let body = match get_json_ref(&http, &url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let result = body.get("result").cloned().unwrap_or(Value::Null);
    if !result.is_object() {
        return fail("这个分集没有可播放的流（可能大会员专享或地区受限）");
    }
    let parsed = parse_playurl(&result, qn, logged_in);
    ok(json!({
        "success": true,
        "ep_id": ep_id,
        "cid": cid,
        "logged_in": logged_in,
        "stream_base": "/api/bili/stream?url=",
        "play": parsed,
    }))
}

/* ─────────────────────── 互动写接口（点赞 / 投币 / 收藏 / 关注）─────────────────────── */

/// 一次表单 POST。
///
/// ★ 这几个写接口**必须登录**，而且 CSRF 就在表单里的 `csrf`（值 = Cookie 里的
/// `bili_jct`）。这里不让调用方传 `csrf`：直接从已落盘的 session 取，避免前端
/// 拿到这个等价于「无密码操作凭据」的东西。
///
/// ★ 单元测试只覆盖 `check_login` / `interact_params` 这类纯函数，**绝不**真的
/// 发请求 —— 这些是写接口，误调一次就改了用户的账号数据。
async fn post_form(
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    referer: &str,
    form: &[(&str, String)],
) -> Result<Value, FetchErr> {
    let mut req = http
        .post(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, referer)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/plain, */*",
        )
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
    if !cookie.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    let resp = req
        .form(form)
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

/// 写接口的前置条件：登录 + 有 `bili_jct`（CSRF）。返回 `csrf` 值或一条给用户的
/// 说明（为什么不能做）。
fn csrf_of(session: &Session) -> Result<String, &'static str> {
    if !session.logged_in() {
        return Err("这个操作需要登录 B 站，先扫码登录");
    }
    if session.bili_jct.is_empty() {
        return Err("登录态里没有 bili_jct（CSRF），请退出后重新扫码登录");
    }
    Ok(session.bili_jct.clone())
}

/// 互动接口的公共参数：`aid`/`bvid` + `csrf`。
///
/// ★ 时间戳 `e`/`ts` 之类的字段是 B 站网页端防重放用的，实测并不校验，
/// 所以这里只带接口真正要的那几个，保持可读。
fn interact_params<'a>(
    csrf: &'a str,
    aid: i64,
    bvid: &str,
    extra: &'a [(&'a str, String)],
) -> Vec<(&'a str, String)> {
    let mut params: Vec<(&'a str, String)> = Vec::new();
    if aid > 0 {
        params.push(("aid", aid.to_string()));
    }
    if !bvid.is_empty() {
        params.push(("bvid", bvid.to_string()));
    }
    for (key, value) in extra {
        params.push((key, value.clone()));
    }
    params.push(("csrf", csrf.to_string()));
    params
}

/// `POST /api/bili/like` body: `{"aid": 1, "bvid": "BV…", "like": true}`
///
/// `/x/v2/view/like`：`like=1` 点赞，`like=0` 取消。返回 `data.0`（总有）与
/// `data.1`？—— 实测成功时 `data` 是 `{"0":0}` 这类以状态码为 key 的对象，
/// 所以这里把它原样交给前端（前端只看 `success`）。
async fn like(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aid = int_of(&payload, "aid", 0);
    let bvid = str_of(&payload, "bvid");
    if aid <= 0 && bvid.is_empty() {
        return fail("缺少 aid 或 bvid");
    }
    let want = payload
        .get("like")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let csrf = match csrf_of(&session) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = format!("{BASE_API}/x/v2/view/like");
    let extra = [("like", if want { "1" } else { "0" }.to_string())];
    let form = interact_params(&csrf, aid, &bvid, &extra);
    let referer = if bvid.is_empty() {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/video/{bvid}/")
    };
    let body = match post_form(&http, &url, &cookie, &referer, &form).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    ok(json!({ "success": true, "liked": want, "aid": aid, "bvid": bvid }))
}

/// `POST /api/bili/coin` body: `{"aid": 1, "bvid": "BV…", "count": 2, "also_like": true}`
///
/// `/x/web-interface/coin/add`：`multiply` 是投币枚数（1~2），`select_like=1`
/// 表示「同时点赞」。B 站**不可取消投币**，所以这里是纯写操作。
async fn coin(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aid = int_of(&payload, "aid", 0);
    let bvid = str_of(&payload, "bvid");
    if aid <= 0 && bvid.is_empty() {
        return fail("缺少 aid 或 bvid");
    }
    let count = int_of(&payload, "count", 1).clamp(1, 2);
    let also_like = payload
        .get("also_like")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let csrf = match csrf_of(&session) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = format!("{BASE_API}/x/web-interface/coin/add");
    let extra = [
        ("multiply", count.to_string()),
        ("select_like", if also_like { "1" } else { "0" }.to_string()),
    ];
    let form = interact_params(&csrf, aid, &bvid, &extra);
    let referer = if bvid.is_empty() {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/video/{bvid}/")
    };
    let body = match post_form(&http, &url, &cookie, &referer, &form).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    ok(json!({ "success": true, "count": count, "also_like": also_like, "aid": aid, "bvid": bvid }))
}

/// 收藏夹 id 列表校验：只允许数字与逗号，不能有前导/尾随/连续逗号。
///
/// ★ 这个值会**直接拼进表单**（`add_media_ids`/`del_media_ids`），所以必须白名单
/// 校验 —— 放行任意文本就等于把表单注入的入口交出去。
fn sane_media_ids(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|ch| ch.is_ascii_digit() || ch == ',')
        && !text.starts_with(',')
        && !text.ends_with(',')
        && !text.contains(",,")
}

/// `POST /api/bili/fav` body:
/// `{"aid": 1, "add_media_ids": "123,456", "del_media_ids": "789"}`
///
/// `/x/v3/fav/resource/deal`：`add_media_ids` / `del_media_ids` 是**收藏夹 id 的
/// 逗号列表**（不是稿件 id）。`rid` 在 type=2（视频）时就是 `aid`。
async fn fav(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aid = int_of(&payload, "aid", 0);
    if aid <= 0 {
        return fail("缺少 aid（收藏接口以 aid 为 rid）");
    }
    let add = str_of(&payload, "add_media_ids").trim().to_string();
    let del = str_of(&payload, "del_media_ids").trim().to_string();
    if add.is_empty() && del.is_empty() {
        return fail("add_media_ids 与 del_media_ids 至少要给一个");
    }
    // 只放行数字与逗号，避免把任意文本拼进表单。
    if (!add.is_empty() && !sane_media_ids(&add)) || (!del.is_empty() && !sane_media_ids(&del)) {
        return fail("收藏夹 id 必须是数字（多个用逗号分隔）");
    }
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let csrf = match csrf_of(&session) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = format!("{BASE_API}/x/v3/fav/resource/deal");
    let bvid = str_of(&payload, "bvid");
    let extra = [
        ("rid", aid.to_string()),
        ("type", "2".to_string()),
        ("add_media_ids", add.clone()),
        ("del_media_ids", del.clone()),
    ];
    let form = interact_params(&csrf, aid, &bvid, &extra);
    let body = match post_form(&http, &url, &cookie, &format!("{BASE_WEB}/"), &form).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    ok(json!({ "success": true, "aid": aid, "add_media_ids": add, "del_media_ids": del }))
}

/// `POST /api/bili/follow` body: `{"mid": 546195, "follow": true}`
///
/// `/x/relation/modify`：`act=1` 关注，`act=2` 取关，`re_src=11`（网页端来源）。
async fn follow(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let mid = int_of(&payload, "mid", 0);
    if mid <= 0 {
        return fail("缺少 mid");
    }
    let want = payload
        .get("follow")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let csrf = match csrf_of(&session) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = format!("{BASE_API}/x/relation/modify");
    let form = vec![
        ("fid", mid.to_string()),
        ("act", if want { "1" } else { "2" }.to_string()),
        ("re_src", "11".to_string()),
        ("csrf", csrf),
    ];
    let body = match post_form(
        &http,
        &url,
        &cookie,
        &format!("{BASE_WEB}/space/{mid}"),
        &form,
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
    ok(json!({ "success": true, "mid": mid, "following": want }))
}

/// 弹幕文案校验：去首尾空白后必须非空、≤100 字（B 站网页端的硬限制），
/// 且不能含控制字符（换行/制表会破坏弹幕渲染）。
fn sane_dm_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 100 {
        return None;
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// 弹幕表单归一。
///
/// ★ 这几个值**直接进表单**，越界会被 B 站按风控拒绝（甚至记一次风控），
/// 所以都在这里夹死：`mode` 只允许 1 滚动 / 4 底部 / 5 顶部，
/// `color` 0..=0xFFFFFF，`fontsize` 只允许 18/25/36，`progress` 非负。
fn dm_form(
    csrf: &str,
    cid: i64,
    bvid: &str,
    text: &str,
    progress_ms: i64,
    mode: i64,
    color: i64,
    fontsize: i64,
) -> Result<Vec<(&'static str, String)>, &'static str> {
    if cid <= 0 {
        return Err("缺少 cid");
    }
    let msg = match sane_dm_text(text) {
        Some(value) => value,
        None => return Err("弹幕内容要去掉首尾空白后 1~100 字，且不能有换行"),
    };
    if !(0..=0x00FF_FFFF).contains(&color) {
        return Err("弹幕颜色必须是 0~16777215（0xFFFFFF）");
    }
    if ![1, 4, 5].contains(&mode) {
        return Err("弹幕模式只支持 1（滚动）/ 4（底部）/ 5（顶部）");
    }
    if ![18, 25, 36].contains(&fontsize) {
        return Err("弹幕字号只支持 18 / 25 / 36");
    }
    Ok(vec![
        ("type", "1".to_string()),
        ("oid", cid.to_string()),
        ("msg", msg),
        ("bvid", bvid.to_string()),
        ("progress", progress_ms.max(0).to_string()),
        ("mode", mode.to_string()),
        ("color", color.to_string()),
        ("fontsize", fontsize.to_string()),
        ("pool", "0".to_string()),
        ("plat", "1".to_string()),
        ("csrf", csrf.to_string()),
    ])
}

/// `POST /api/bili/dm_send` body:
/// `{"bvid": "BV…", "cid": 123, "text": "…", "progress_ms": 12345,
///   "mode": 1, "color": 16777215, "fontsize": 25}`
///
/// `/x/v2/dm/post`：发一条弹幕。★ 这是**写接口**，会真发到 B 站，
/// 所以和点赞/投币一样只在用户显式点击时调用，`csrf` 只从登录态取。
/// `progress` 单位是**毫秒**（网页端就是这么传的），不是秒。
async fn dm_send(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let bvid = str_of(&payload, "bvid");
    let cid = int_of(&payload, "cid", 0);
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let csrf = match csrf_of(&session) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let form = match dm_form(
        &csrf,
        cid,
        &bvid,
        &str_of(&payload, "text"),
        int_of(&payload, "progress_ms", 0),
        int_of(&payload, "mode", 1),
        int_of(&payload, "color", 0x00FF_FFFF),
        int_of(&payload, "fontsize", 25),
    ) {
        Ok(value) => value,
        Err(message) => return fail(message),
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = format!("{BASE_API}/x/v2/dm/post");
    let referer = if bvid.is_empty() {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/video/{bvid}/")
    };
    let body = match post_form(&http, &url, &cookie, &referer, &form).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    ok(json!({
        "success": true,
        "cid": cid,
        // 实测成功时 `data` 里有 `dm_str`/`dmid` 之类，原样交出去给前端做「已发出」提示。
        "data": body.get("data").cloned().unwrap_or(Value::Null),
    }))
}

/// `POST /api/bili/fav_folders` body: `{}` 或 `{"up_mid": 11164088}`
///
/// 收藏夹列表（**只读**）：`/x/v3/fav/folder/created/list-all?up_mid={mid}`。
/// 不带 `up_mid` 就是自己的（要登录）；带了就是**别人的公开收藏夹**——
/// ★ 实测访客也能打（2026-12-14，mid 11164088 回 6 个夹子），`attr` 原样给前端
/// （`2` 公开、`20`「全部视频」、`22` 私密，这里不过滤，免得把用户自己的夹子藏掉）。
async fn fav_folders(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let requested = str_of(&payload, "up_mid");
    let mid = if requested.is_empty() {
        if !session.logged_in() {
            return fail("查看收藏夹需要登录 B 站");
        }
        let mid = session.dede_user_id.trim().to_string();
        if mid.is_empty() {
            return fail("登录态里没有 DedeUserID，请重新扫码登录");
        }
        mid
    } else {
        requested
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/v3/fav/folder/created/list-all",
        &[("up_mid", mid.clone()), ("web_location", "333.1387".to_string())],
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let mut folders = Vec::new();
    for item in body
        .pointer("/data/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        let id = field_i64(item, "id");
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        if id <= 0 || title.is_empty() {
            continue;
        }
        folders.push(json!({
            "id": id,
            "title": title,
            "media_count": field_i64(item, "media_count"),
            "attr": field_i64(item, "attr"),
            "fav_state": field_i64(item, "fav_state"),
        }));
    }
    ok(json!({ "success": true, "mid": mid, "folders": folders }))
}

/// `POST /api/bili/fav_resources` body: `{"media_id": 72204488, "page": 1}`
///
/// 收藏夹**内容**（只读）：`/x/v3/fav/resource/list?media_id=&ps=&pn=&platform=web`。
/// ★ 实测访客 `code:0`（mid 11164088 的「全部视频」945 条可翻页，`has_more` 正常），
/// 条目字段：`id`(=aid) / `bvid` / `title` / `cover` / `duration`（**秒**） /
/// `upper.{mid,name,face}` / `fav_time` / `pubtime` / `intro` / `attr`。
/// 收藏夹里混着音频（`type:12`）与失效稿，这里只留 `type:2`（视频）。
async fn fav_resources(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let media_id = int_of(&payload, "media_id", 0);
    if media_id <= 0 {
        return fail("缺少 media_id（先用 /api/bili/fav_folders 取）");
    }
    let page = int_of(&payload, "page", 1).max(1);
    let ps = int_of(&payload, "ps", 20).clamp(1, 20);
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/v3/fav/resource/list",
        &[
            ("media_id", media_id.to_string()),
            ("ps", ps.to_string()),
            ("pn", page.to_string()),
            ("platform", "web".into()),
            ("order", "mtime".into()),
            ("type", "0".into()),
            ("tid", "0".into()),
            ("web_location", "333.1387".into()),
        ],
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    let videos = data
        .get("medias")
        .and_then(|v| v.as_array())
        .map(|list| list.iter().filter_map(fav_media_of).collect::<Vec<_>>())
        .unwrap_or_default();
    let info = data.get("info").cloned().unwrap_or_else(|| json!({}));
    ok(json!({
        "success": true,
        "media_id": media_id,
        "title": info.get("title").and_then(|v| v.as_str()).unwrap_or(""),
        "total": field_i64(&info, "media_count"),
        "owner": {
            "mid": field_i64_at(&info, "upper", "mid"),
            "name": info.pointer("/upper/name").and_then(|v| v.as_str()).unwrap_or(""),
        },
        "videos": videos,
        "page": page,
        "has_more": data.get("has_more").and_then(|v| v.as_bool()).unwrap_or(false),
    }))
}

/// `POST /api/bili/reply_replies` body: `{"aid": 1, "root": 326999607392, "page": 1}`
///
/// 楼中楼（**只读**）：`/x/v2/reply/reply?oid=&type=1&root=&ps=&pn=`。
/// ★ 实测访客 `code:0`（rpid 326999607392 回 5 条，`page.count=40`），
/// 条目字段与主评论一致，所以直接复用 [`comment_of`] —— 前端能拿同一套渲染。
async fn reply_replies(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aid = int_of(&payload, "aid", 0);
    let root = int_of(&payload, "root", 0);
    if aid <= 0 || root <= 0 {
        return fail("缺少 aid / root（root 是主评论的 rpid）");
    }
    let page = int_of(&payload, "page", 1).max(1);
    let ps = int_of(&payload, "ps", 20).clamp(1, 20);
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/v2/reply/reply",
        &[
            ("oid", aid.to_string()),
            ("type", "1".into()),
            ("root", root.to_string()),
            ("ps", ps.to_string()),
            ("pn", page.to_string()),
            ("web_location", "333.788".into()),
        ],
    );
    let body = match get_json_ref(&http, &url, &cookie, &format!("{BASE_WEB}/")).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let mut items = Vec::new();
    for reply in body
        .pointer("/data/replies")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        if let Some(item) = comment_of(reply) {
            items.push(item);
        }
    }
    let total = body
        .pointer("/data/page/count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let size = body
        .pointer("/data/page/size")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    ok(json!({
        "success": true,
        "aid": aid,
        "root": root,
        "items": items,
        "page": page,
        "total": total,
        "has_more": size > 0 && page * size < total,
    }))
}

/// `POST /api/bili/user_card` body: `{"mid": 473837611}`
///
/// UP 主名片（**只读**，访客可打）：`/x/web-interface/card?mid=` + `/x/relation/stat?vmid=`。
/// ★ 实测（2026-12-14）：`data.card` 有 `face/sign/level_info/official_verify/vip`，
/// 外层 `data.following`（是否已关注）/`archive_count`/`like_num`；
/// `relation/stat` 的 `data.follower`/`following` 是粉丝数/关注数。
async fn user_card(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let mid = int_of(&payload, "mid", 0);
    if mid <= 0 {
        return fail("缺少 mid");
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let referer = format!("{BASE_WEB}/space/{mid}");
    let card_url = query_url("/x/web-interface/card", &[("mid", mid.to_string())]);
    let body = match get_json_ref(&http, &card_url, &cookie, &referer).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let data = body.get("data").cloned().unwrap_or_else(|| json!({}));
    let card = data.get("card").cloned().unwrap_or_else(|| json!({}));
    // 粉丝数走 relation/stat；它挂了不该让整张卡失败，补 0 就行。
    let stat_url = query_url("/x/relation/stat", &[("vmid", mid.to_string())]);
    let stat = match get_json_ref(&http, &stat_url, &cookie, &referer).await {
        Ok(b) if envelope_code(&b) == 0 => b.get("data").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    ok(json!({
        "success": true,
        "mid": mid,
        "name": card.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "avatar": http_url(card.get("face").and_then(|v| v.as_str()).unwrap_or("")),
        "sign": card.get("sign").and_then(|v| v.as_str()).unwrap_or(""),
        "level": field_i64_at(&card, "level_info", "current_level"),
        "official": card
            .pointer("/official_verify/desc")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        "official_type": field_i64_at(&card, "official_verify", "type"),
        "vip": field_i64_at(&card, "vip", "status") == 1,
        "followed": data.get("following").and_then(|v| v.as_bool()).unwrap_or(false),
        "archive_count": field_i64(&data, "archive_count"),
        "article_count": field_i64(&data, "article_count"),
        "likes": field_i64(&data, "like_num"),
        "followers": field_i64(&stat, "follower"),
        "following_count": field_i64(&stat, "following"),
    }))
}

/// `POST /api/bili/interact_state` body: `{"aid": 1, "mid": 546195}`
///
/// **只读**的三个状态查询（实测未登录一律 `code:-101 账号未登录`）：
/// - `/x/web-interface/archive/has/like?aid=` → `data` 是 0/1（已赞为 1）
/// - `/x/web-interface/archive/coins?aid=`  → `data.multiply` 是已投币枚数
/// - `/x/v2/fav/video/favoured?aid=`        → `data.favoured` 是否已收藏
/// - `/x/relation?fid=`                     → `data.attribute`（0 未关注，2/6 已关注）
///
/// ★ 分成四个独立请求是因为它们各自都会失败（受版权/风控影响），
/// 一个失败不应该让其它状态也变成「不知道」，所以每个都用 `Option` 表达。
async fn interact_state(
    State(state): State<SharedState>,
    Json(payload): Json<Value>,
) -> Response {
    let aid = int_of(&payload, "aid", 0);
    let mid = int_of(&payload, "mid", 0);
    if aid <= 0 && mid <= 0 {
        return fail("缺少 aid 或 mid");
    }
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    if !session.logged_in() {
        // 未登录不是错误，只是「全都不知道」—— 前端据此把按钮画成未选中。
        return ok(json!({
            "success": true,
            "logged_in": false,
            "liked": null,
            "coins": null,
            "favoured": null,
            "following": null,
        }));
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let cookie = full_cookie(&device, &session);
    let referer = if aid > 0 {
        format!("{BASE_WEB}/")
    } else {
        format!("{BASE_WEB}/space/{mid}")
    };

    let mut liked = None;
    let mut coins = None;
    let mut favoured = None;
    let mut following = None;

    if aid > 0 {
        if let Ok(body) = get_json_ref(
            &http,
            &query_url("/x/web-interface/archive/has/like", &[("aid", aid.to_string())]),
            &cookie,
            &referer,
        )
        .await
        {
            if envelope_code(&body) == 0 {
                liked = body.get("data").and_then(|v| v.as_i64()).map(|v| v == 1);
            }
        }
        if let Ok(body) = get_json_ref(
            &http,
            &query_url("/x/web-interface/archive/coins", &[("aid", aid.to_string())]),
            &cookie,
            &referer,
        )
        .await
        {
            if envelope_code(&body) == 0 {
                coins = Some(field_i64_at(&body, "/data", "multiply"));
            }
        }
        if let Ok(body) = get_json_ref(
            &http,
            &query_url("/x/v2/fav/video/favoured", &[("aid", aid.to_string())]),
            &cookie,
            &referer,
        )
        .await
        {
            if envelope_code(&body) == 0 {
                favoured = body
                    .pointer("/data/favoured")
                    .and_then(|v| v.as_bool())
                    .or_else(|| {
                        body.pointer("/data/favoured")
                            .and_then(|v| v.as_i64())
                            .map(|v| v == 1)
                    });
            }
        }
    }
    if mid > 0 {
        if let Ok(body) = get_json_ref(
            &http,
            &query_url("/x/relation", &[("fid", mid.to_string())]),
            &cookie,
            &referer,
        )
        .await
        {
            if envelope_code(&body) == 0 {
                // attribute: 0 未关注 / 2 已关注 / 6 互关 / 128 黑名单
                let attr = field_i64_at(&body, "/data", "attribute");
                following = Some(attr == 2 || attr == 6);
            }
        }
    }

    ok(json!({
        "success": true,
        "logged_in": true,
        "liked": liked,
        "coins": coins,
        "favoured": favoured,
        "following": following,
    }))
}

/* ─────────────────────── 搜索 / 热搜 / 建议词 / 排行 ─────────────────────── */

/// 搜索页专用的 Referer（`api.bilibili.com` 的搜索接口它认这个）。
const SEARCH_REFERER: &str = "https://search.bilibili.com/";
/// 建议词在**另一个域**（`s.search.bilibili.com`），不是 `api.bilibili.com`。
const BASE_SUGGEST: &str = "https://s.search.bilibili.com";

/// 去掉搜索结果标题里的高亮标签：`【<em class="keyword">周杰伦</em>】` → `【周杰伦】`。
///
/// ★ 搜索接口的 `title` 是**带 HTML 的**（命中词包在 `<em class="keyword">` 里），
/// 直接塞进 React 会当成文本显示成一串标签。这里只做「剥标签 + 反转义」，
/// 不渲染成富文本 —— 前端没有 dangerouslySetInnerHTML 这种口子。
fn strip_search_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

/// 搜索结果的 `duration` 是 `"419:2"` / `"1:02:03"` 这种**字符串**（不是秒数）。
///
/// 按「从右往左进位」解析：最后一个数是秒，倒数第二个是分，再往前是小时。
/// `"419:2"` = 419 分 2 秒 = 25142 秒 —— 实测 100 首合集的时长就这么长。
fn parse_clock_secs(raw: &str) -> i64 {
    let text = raw.trim();
    if text.is_empty() {
        return 0;
    }
    let mut total = 0i64;
    let mut scale = 1i64;
    for part in text.rsplit(':') {
        let digits: String = part.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        match digits.parse::<i64>() {
            Ok(value) => total += value * scale,
            Err(_) => return 0,
        }
        scale = scale.saturating_mul(60);
    }
    total
}

/// 搜索结果里的视频条目归一。
///
/// 搜索接口的字段是**扁平**的（`author` / `mid` / `uface` / `play` / `danmaku`），
/// 和推荐流/空间投稿的嵌套 `owner`/`stat` 完全不同，所以不能复用 `video_of`。
fn search_video_of(item: &Value) -> Option<Value> {
    let bvid = item.get("bvid").and_then(|v| v.as_str()).unwrap_or("");
    let title = strip_search_markup(item.get("title").and_then(|v| v.as_str()).unwrap_or(""));
    if bvid.is_empty() || title.is_empty() {
        return None;
    }
    // `pic` 是 `//i0.hdslb.com/...`，`cover` 有时带 `http:`。
    let cover = item
        .get("pic")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("cover").and_then(|v| v.as_str()))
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
    let avatar = item
        .get("uface")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("upic").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim_start_matches("//")
        .to_string();
    let avatar_url = if avatar.is_empty() {
        String::new()
    } else if avatar.starts_with("http") {
        avatar
    } else {
        format!("https://{avatar}")
    };
    // `play` / `danmaku` 有时是数字、有时是字符串（"12180"）。`video_review` 是弹幕数。
    let count_of = |key: &str| -> i64 {
        item.get(key)
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0)
    };
    Some(json!({
        "bvid": bvid,
        "aid": count_of("aid"),
        "title": title,
        "desc": item.get("description").or_else(|| item.get("desc")).and_then(|v| v.as_str()).unwrap_or(""),
        "cover_url": cover_url,
        "duration": parse_clock_secs(item.get("duration").and_then(|v| v.as_str()).unwrap_or("")),
        "pubdate": count_of("pubdate"),
        "author": {
            "mid": count_of("mid").max(count_of("uid")),
            "name": item.get("author").and_then(|v| v.as_str()).unwrap_or("").trim(),
            "avatar": avatar_url,
        },
        "statistics": {
            "play": count_of("play"),
            "like": count_of("like"),
            "danmaku": count_of("video_review").max(count_of("danmaku")),
        },
        "type_name": item.get("typename").and_then(|v| v.as_str()).unwrap_or(""),
    }))
}

/// 搜索里的用户条目归一（只在「用户」页签用）。
fn search_user_of(item: &Value) -> Option<Value> {
    let mid = field_i64(item, "mid");
    let name = item.get("uname").and_then(|v| v.as_str()).unwrap_or("").trim();
    if mid <= 0 || name.is_empty() {
        return None;
    }
    let avatar = item
        .get("upic")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches("//")
        .to_string();
    Some(json!({
        "mid": mid,
        "name": name,
        "sign": item.get("usign").and_then(|v| v.as_str()).unwrap_or(""),
        "fans": field_i64(item, "fans"),
        "videos": field_i64(item, "videos"),
        "avatar": if avatar.is_empty() { String::new() } else if avatar.starts_with("http") { avatar } else { format!("https://{avatar}") },
        "level": field_i64(item, "level"),
    }))
}

/// `POST /api/bili/search` body: `{"keyword": "周杰伦", "page": 1, "kind": "video"|"user"}`
///
/// ★ 实测：**签名版** `/x/web-interface/wbi/search/type` 与未签名的
/// `/x/web-interface/search/type` 对访客都回 **HTTP 412**（风控）；而未签名的
/// `/x/web-interface/search/all/v2?keyword=` 访客 `code:0`，一次给 20 条视频 +
/// 用户/番剧等分组。所以这里走 all/v2，再从 `data.result[]` 按
/// `result_type` 挑出 `video` / `bili_user` 两组。
async fn search(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let keyword = str_of(&payload, "keyword");
    if keyword.is_empty() {
        return fail("缺少 keyword");
    }
    let page = int_of(&payload, "page", 1).max(1);
    let kind = match str_of(&payload, "kind").as_str() {
        "user" => "user",
        _ => "video",
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/web-interface/search/all/v2",
        &[("keyword", keyword.clone()), ("page", page.to_string())],
    );
    let body = match get_json_ref(&http, &url, &cookie, SEARCH_REFERER).await {
        Ok(body) => body,
        Err(e) => {
            return if e.is_risk() {
                fail(format!(
                    "B 站搜索被风控（{}）。搜索接口对访客限流很紧，过一会儿再试或登录后重试",
                    e.message
                ))
            } else {
                fail(e.message)
            };
        }
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let mut videos = Vec::new();
    let mut users = Vec::new();
    for group in body
        .pointer("/data/result")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        let result_type = group.get("result_type").and_then(|v| v.as_str()).unwrap_or("");
        let list = group
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        match result_type {
            "video" => {
                for item in &list {
                    if let Some(video) = search_video_of(item) {
                        videos.push(video);
                    }
                }
            }
            "bili_user" => {
                for item in &list {
                    if let Some(user) = search_user_of(item) {
                        users.push(user);
                    }
                }
            }
            _ => {}
        }
    }
    let total = body
        .pointer("/data/numResults")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let pages = body
        .pointer("/data/numPages")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    ok(json!({
        "success": true,
        "keyword": keyword,
        "kind": kind,
        "page": page,
        "total": total,
        "pages": pages,
        "has_more": page < pages,
        "suggest_keyword": body.pointer("/data/suggest_keyword").and_then(|v| v.as_str()).unwrap_or(""),
        // 两个列表都给出去：前端「视频」页签用 videos，「用户」页签用 users。
        "videos": if kind == "user" { Vec::new() } else { videos },
        "users": users,
    }))
}

/// `POST /api/bili/suggest` body: `{"term": "周杰伦"}`
///
/// 建议词在 `s.search.bilibili.com/main/suggest`（**不是** api 域，走 api 域回 HTML）。
/// 回 `result.tag[]`，每条带 `value`（纯词）和 `name`（带高亮的 HTML）。
async fn suggest(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let term = str_of(&payload, "term");
    if term.is_empty() {
        return ok(json!({ "success": true, "terms": [] }));
    }
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = format!(
        "{BASE_SUGGEST}/main/suggest?term={}",
        urlencoding::encode(&term)
    );
    let body = match get_json_ref(&http, &url, &cookie, SEARCH_REFERER).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let mut terms: Vec<String> = Vec::new();
    for tag in body
        .pointer("/result/tag")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        let value = tag
            .get("value")
            .and_then(|v| v.as_str())
            .or_else(|| tag.get("term").and_then(|v| v.as_str()))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if value.is_empty() || terms.iter().any(|t| t == &value) {
            continue;
        }
        terms.push(value);
    }
    ok(json!({ "success": true, "terms": terms }))
}

/// `POST /api/bili/hot_search` —— 搜索框下面的「大家正在搜」。
///
/// ★ 实测**未签名**的 `/x/web-interface/search/square?limit=10` 也回 `code:0`
/// （签名版一样），所以这里用未签名那条，省掉一次 WBI key 刷新。
async fn hot_search(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let limit = int_of(&payload, "limit", 10).clamp(1, 30);
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/web-interface/search/square",
        &[("limit", limit.to_string())],
    );
    let body = match get_json_ref(&http, &url, &cookie, SEARCH_REFERER).await {
        Ok(body) => body,
        Err(e) => return fail(e.message),
    };
    let code = envelope_code(&body);
    if code != 0 {
        return fail(code_text(code, &envelope_message(&body)));
    }
    let mut words = Vec::new();
    for item in body
        .pointer("/data/trending/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
    {
        let keyword = item
            .get("keyword")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if keyword.is_empty() {
            continue;
        }
        let show = item
            .get("show_name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(keyword);
        words.push(json!({ "keyword": keyword, "show_name": show }));
    }
    ok(json!({ "success": true, "words": words }))
}

/// `POST /api/bili/ranking` body: `{"rid": 0, "type": "all"}`
///
/// 排行榜 `/x/web-interface/ranking/v2`：访客未签名 `code:0`，`rid=0`（全站）
/// 一次回 100 条。`rid` 是分区 id（1=动画、4=游戏…），`type` 是 `all`/`origin`。
async fn ranking(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let rid = int_of(&payload, "rid", 0).max(0);
    let kind = match str_of(&payload, "type").as_str() {
        "origin" => "origin",
        _ => "all",
    };
    let http = state.http_client().await;
    let device = ensure_device(&http).await;
    let session = store()
        .lock()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let cookie = full_cookie(&device, &session);
    let url = query_url(
        "/x/web-interface/ranking/v2",
        &[("rid", rid.to_string()), ("type", kind.to_string())],
    );
    let body = match get_json_ref(
        &http,
        &url,
        &cookie,
        "https://www.bilibili.com/v/popular/rank/all/",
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
    let items = body
        .pointer("/data/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let videos = videos_of(&items);
    ok(json!({
        "success": true,
        "rid": rid,
        "type": kind,
        "videos": videos,
        "note": body.pointer("/data/note").and_then(|v| v.as_str()).unwrap_or(""),
    }))
}

/* ───────────────────────────── 视频流代理 ───────────────────────────── */

/// `GET /api/bili/stream?url=<播放地址>` —— 透传字节流，只补 `Referer`。
///
/// ★ 为什么不用 `/api/media/proxy`：那条路会把每段 Range **夹到 4 MB**、
/// 对图片做缩放、还会在失败时按抖音 ratio 降档重签 —— 对 B 站 fMP4/MP4 来说，
/// 夹 Range 会让播放器每 4 MB 断开重连，拖动进度直接卡死。这里只做三件事：
/// 补 `Referer`（不带会被回 403）、透传 `Range`、把字节流原样吐出去。
async fn stream(
    State(state): State<SharedState>,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(url) = query
        .get("url")
        .map(|s| s.trim().to_string())
        .filter(|u| !u.is_empty())
    else {
        return fail("缺少 url 参数");
    };
    if let Err(message) = stream_target(&url) {
        return Json(json!({ "success": false, "message": message })).into_response();
    }
    let http = state.http_client().await;
    let mut req = http
        .get(&url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, format!("{BASE_WEB}/"))
        .header(reqwest::header::ACCEPT, "*/*");
    if let Some(range) = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        req = req.header(reqwest::header::RANGE, range);
    }
    let upstream = match req.timeout(Duration::from_secs(30)).send().await {
        Ok(resp) => resp,
        Err(e) => {
            return fail(format!("视频流上游请求失败：{e}"));
        }
    };
    let status = axum::http::StatusCode::from_u16(upstream.status().as_u16())
        .unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
    // 只透传与字节范围/类型相关的头，其余（Cookie、CORS 私有头）一律不要。
    let passthrough = [
        axum::http::header::CONTENT_TYPE,
        axum::http::header::CONTENT_LENGTH,
        axum::http::header::CONTENT_RANGE,
        axum::http::header::ACCEPT_RANGES,
        axum::http::header::LAST_MODIFIED,
        axum::http::header::ETAG,
    ];
    let mut builder = Response::builder().status(status);
    for name in passthrough {
        if let Some(value) = upstream.headers().get(name.clone()) {
            builder = builder.header(name, value.clone());
        }
    }
    let body = axum::body::Body::from_stream(upstream.bytes_stream());
    match builder.body(body) {
        Ok(resp) => resp,
        Err(_) => fail("构造视频流回包失败"),
    }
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
    fn normalize_guest_videos_dedupes_and_fills_author() {        // 合集条目真实形状（2026-12-14 实测）：没有 owner，只有 stat.view/danmaku。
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

    /* ── 播放 / 弹幕 / 评论 ── */

    /// 播放地址会落在 `bilivideo.cn:8082` / `mountaintoys.cn:4483` 上：
    /// 所以端口必须放开，但域名后缀与 IP 字面量仍然要挡。
    #[test]
    fn stream_target_allows_cdn_ports_but_not_foreign_hosts() {
        for ok in [
            "https://upos-sz-mirrorcoso1.bilivideo.com/upgcxcode/1.mp4?e=1",
            "https://xy221x236x17x202xy.mcdn.bilivideo.cn:8082/v1/resource/a.m4s",
            "https://b-baaad67mq03az5cwy5fxglsy0c.edge.mountaintoys.cn:4483/upgcxcode/1.m4s",
            "https://i0.hdslb.com/bfs/archive/a.jpg",
        ] {
            assert!(stream_target(ok).is_ok(), "应当放行：{ok}");
        }
        for bad in [
            "http://127.0.0.1:39143/api/config",
            "http://localhost:8080/a.mp4",
            "https://evil-bilivideo.com/a.mp4",
            "https://bilivideo.com.evil.tld/a.mp4",
            "https://example.com/a.mp4",
            "file:///etc/passwd",
            "https://user:pw@bilivideo.com/a.mp4",
        ] {
            assert!(stream_target(bad).is_err(), "必须拒绝：{bad}");
        }
    }

    /// 弹幕段数按 6 分钟向上取整，夹在 1..=60。
    #[test]
    fn danmaku_segment_count_rounds_up_and_clamps() {
        assert_eq!(danmaku_segment_count(0), 1, "时长未知也要取 1 段");
        assert_eq!(danmaku_segment_count(1), 1);
        assert_eq!(danmaku_segment_count(360), 1, "正好 6 分钟只要 1 段");
        assert_eq!(danmaku_segment_count(361), 2);
        assert_eq!(danmaku_segment_count(197), 1);
        assert_eq!(danmaku_segment_count(10 * 3600), DM_MAX_SEGMENTS, "6 小时封顶");
    }

    /// 手搓一条 `DanmakuElem`（字段号见 `parse_danmaku_segment` 的注释）。
    fn dm_elem(id: u64, at_ms: u64, mode: u64, color: u64, text: &str) -> Vec<u8> {
        fn varint(mut v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let byte = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(byte);
                    return out;
                }
                out.push(byte | 0x80);
            }
        }
        let mut body = Vec::new();
        for (field, value) in [(1u64, id), (2, at_ms), (3, mode), (5, color)] {
            body.extend(varint(field << 3)); // wire type 0
            body.extend(varint(value));
        }
        body.extend(varint((7 << 3) | 2)); // content, wire type 2
        body.extend(varint(text.len() as u64));
        body.extend(text.as_bytes());
        let mut out = varint((1 << 3) | 2); // elems, wire type 2
        out.extend(varint(body.len() as u64));
        out.extend(body);
        out
    }

    /// 弹幕分片解析：毫秒转秒、反向滚动并成滚动、越界颜色回白、空文本丢掉。
    #[test]
    fn parse_danmaku_segment_decodes_elems_and_fixes_modes() {
        let mut bytes = dm_elem(11, 1500, 1, 0xFFFFFF, "普通弹幕");
        bytes.extend(dm_elem(12, 72_000, 6, 255_255_255, "反向滚动"));
        bytes.extend(dm_elem(13, 3000, 5, 0x00_00_00, "  ")); // 空文本：整条丢弃
        let items = parse_danmaku_segment(&bytes, DM_MAX_PER_SEGMENT);
        assert_eq!(items.len(), 2, "空文本那条要被丢掉");
        assert_eq!(items[0]["id"], 11);
        assert_eq!(items[0]["at"], 1.5);
        assert_eq!(items[0]["text"], "普通弹幕");
        assert_eq!(items[0]["color"], 16_777_215);
        assert_eq!(items[1]["mode"], 1, "反向滚动(6)归一成滚动(1)");
        assert_eq!(items[1]["color"], 16_777_215, "越界颜色回白");

        // limit 生效；截断的字节串不能 panic，只返回能读出来的那部分。
        assert_eq!(parse_danmaku_segment(&bytes, 1).len(), 1);
        assert!(parse_danmaku_segment(&[], 10).is_empty());
        assert!(parse_danmaku_segment(&[0x0a, 0xff], 10).is_empty());
        // 砍掉最后一条（空文本那条）的全部 3 个字节：前两条照样读得出来。
        assert_eq!(parse_danmaku_segment(&bytes[..bytes.len() - 3], 10).len(), 2);

        // 未知字段（wire type 0/5 都要能跳过）不能把整段搞崩。
        let mut with_extra = Vec::new();
        with_extra.extend([(9u8 << 3) | 0, 42]); // 字段 9，varint
        with_extra.extend(dm_elem(21, 0, 1, 0x123456, "带未知字段"));
        with_extra.extend([(10u8 << 3) | 5, 1, 2, 3, 4]); // 字段 10，定长 4 字节
        let items = parse_danmaku_segment(&with_extra, 10);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["text"], "带未知字段");
        assert_eq!(items[0]["color"], 0x123456);
    }

    /// DASH 轨道：`SegmentBase` 与 `segment_base` 两种拼写都要认，备份地址保留。
    #[test]
    fn dash_track_reads_both_segment_spellings() {
        let camel = json!({
            "id": 80, "codecid": 7, "codecs": "avc1.640033",
            "width": 1920, "height": 1080, "frameRate": "30.000", "bandwidth": 900000,
            "baseUrl": "https://a.bilivideo.com/v.m4s",
            "backupUrl": ["https://b.bilivideo.com/v.m4s"],
            "SegmentBase": { "Initialization": "0-934", "indexRange": "935-1454" }
        });
        let t = dash_track(&camel).expect("完整轨道必须能解析");
        assert_eq!(t["id"], 80);
        assert_eq!(t["init_range"], "0-934");
        assert_eq!(t["index_range"], "935-1454");
        assert_eq!(t["urls"].as_array().unwrap().len(), 2);
        assert_eq!(t["urls"][1], "https://b.bilivideo.com/v.m4s");
        assert_eq!(t["hdr"], false);

        let snake = json!({
            "id": 125, "base_url": "https://a.bilivideo.com/h.m4s",
            "segment_base": { "initialization": "0-10", "index_range": "11-20" }
        });
        let t = dash_track(&snake).expect("下划线拼写也要认");
        assert_eq!(t["init_range"], "0-10");
        assert_eq!(t["index_range"], "11-20");
        assert_eq!(t["hdr"], true, "125 是真彩 HDR");

        assert!(dash_track(&json!({ "id": 80 })).is_none(), "没有 baseUrl 的轨道要丢");
    }

    /// playurl 解析：清晰度降序、同清晰度 H.264 优先、有 SDR 就不留 HDR、
    /// MP4 兜底地址保留 backups。
    #[test]
    fn parse_playurl_ranks_tracks_and_reports_accept() {
        let data = json!({
            "quality": 64,
            "timelength": 196010,
            "accept_quality": [112, 80, 64, 16],
            "accept_description": ["高清 1080P+", "高清 1080P", "高清 720P", "流畅 360P"],
            "dash": {
                "duration": 197,
                "video": [
                    { "id": 80, "codecid": 12, "baseUrl": "https://a/v80h.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } },
                    { "id": 80, "codecid": 7, "baseUrl": "https://a/v80a.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } },
                    { "id": 125, "codecid": 12, "baseUrl": "https://a/vhdr.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } },
                    { "id": 16, "codecid": 13, "baseUrl": "https://a/v16av1.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } }
                ],
                "audio": [
                    { "id": 30216, "bandwidth": 65746, "baseUrl": "https://a/a64.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } },
                    { "id": 30280, "bandwidth": 203281, "baseUrl": "https://a/a128.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } }
                ],
                "dolby": { "audio": [
                    { "id": 30250, "bandwidth": 448000, "baseUrl": "https://a/dolby.m4s",
                      "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" } }
                ] },
                "flac": { "audio": {
                    "id": 30251, "bandwidth": 900000, "baseUrl": "https://a/flac.m4s",
                    "SegmentBase": { "Initialization": "0-1", "indexRange": "2-3" }
                } }
            }
        });
        let play = parse_playurl(&data, 80, false);
        let videos = play.pointer("/dash/videos").unwrap().as_array().unwrap();
        assert_eq!(videos.len(), 3, "HDR 那条在有 SDR 时要去掉");
        assert_eq!(videos[0]["codecid"], 7, "1080P 里 H.264 排第一");
        assert_eq!(videos[0]["urls"][0], "https://a/v80a.m4s");
        assert_eq!(videos[1]["codecid"], 12, "同清晰度的 HEVC 排第二");
        assert_eq!(videos[2]["id"], 16);
        let audios = play.pointer("/dash/audios").unwrap().as_array().unwrap();
        assert_eq!(audios[0]["bandwidth"], 900000, "音频按码率降序");
        assert_eq!(play.pointer("/dash/duration_ms").unwrap(), 197000);

        // 访客：没下发 112 的轨道 → need_login（112 同时 need_vip）。
        let accept = play.get("accept").unwrap().as_array().unwrap();
        assert_eq!(accept.len(), 4);
        assert_eq!(accept[0]["qn"], 112);
        assert_eq!(accept[0]["label"], "高清 1080P+");
        assert_eq!(accept[1]["need_login"], false, "80 有流就不标需登录");
        assert_eq!(accept[0]["need_login"], true);
        assert_eq!(accept[0]["need_vip"], true);
        assert_eq!(play["quality_label"], "高清 720P");
        assert!(play.get("mp4").unwrap().is_null(), "DASH 时没有 MP4");

        // 渐进式 MP4 回包：没有 dash，只有 durl。
        let mp4 = json!({
            "quality": 64,
            "durl": [{
                "url": "https://a/v.mp4",
                "backup_url": ["https://b/v.mp4"],
                "size": 30309178,
                "length": 196010
            }]
        });
        let play = parse_playurl(&mp4, 64, true);
        assert_eq!(play.pointer("/mp4/url").unwrap(), "https://a/v.mp4");
        assert_eq!(play.pointer("/mp4/backup_urls/0").unwrap(), "https://b/v.mp4");
        assert_eq!(play.pointer("/mp4/size").unwrap(), 30309178);
        assert!(
            play.pointer("/dash/videos").unwrap().as_array().unwrap().is_empty(),
            "MP4 回包没有 DASH 轨道"
        );
    }

    /// 详情归一：分 P 序号兜底、合集条目过滤掉没 bvid 的、封面补协议。
    #[test]
    fn detail_of_collects_pages_and_season_episodes() {
        let data = json!({
            "bvid": "BV1xx411c7mD",
            "aid": 117778673638862i64,
            "cid": 44418270847i64,
            "title": "主标题",
            "pic": "//i0.hdslb.com/a.jpg",
            "duration": 197,
            "videos": 2,
            "owner": { "mid": 546195, "name": "UP", "face": "" },
            "stat": { "view": 100, "like": 5, "danmaku": 7 },
            "pages": [
                { "cid": 111, "page": 1, "part": " P1 ", "duration": 100,
                  "dimension": { "width": 1920, "height": 1080 } },
                { "cid": 222, "page": 0, "part": "P2", "duration": 97 }
            ],
            "ugc_season": {
                "id": 999,
                "title": " 合集 ",
                "sections": [ { "episodes": [
                    { "aid": 1, "bvid": "BV1aa", "cid": 333, "title": " E1 ",
                      "arc": { "pic": "//i1.hdslb.com/e1.jpg", "duration": 60 } },
                    { "aid": 2, "bvid": "", "cid": 444, "title": "没 bvid" }
                ] } ]
            }
        });
        let detail = detail_of(&data);
        assert_eq!(detail["video"]["aid"], 117778673638862i64);
        assert_eq!(detail["video"]["cid"], 44418270847i64);
        assert_eq!(detail["video"]["cover_url"], "https://i0.hdslb.com/a.jpg");
        let pages = detail["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["part"], "P1");
        assert_eq!(pages[0]["width"], 1920);
        assert_eq!(pages[1]["index"], 2, "page 缺省时用下标 + 1");
        assert_eq!(pages[1]["width"], 0, "没有 dimension 就是 0，不是 null");
        let season = &detail["season"];
        assert_eq!(season["id"], 999);
        assert_eq!(season["title"], "合集");
        let eps = season["episodes"].as_array().unwrap();
        assert_eq!(eps.len(), 1, "没 bvid 的剧集要滤掉");
        assert_eq!(eps[0]["cover_url"], "https://i1.hdslb.com/e1.jpg");
        assert_eq!(eps[0]["title"], "E1");

        // 没有合集时 season 是 null（前端据此不画合集区）。
        let plain = json!({ "bvid": "BV1bb", "title": "无合集" });
        assert!(detail_of(&plain)["season"].is_null());
    }

    /// 评论归一：`IP属地：` 前缀去掉、楼中楼只留合法条目、图片补协议。
    #[test]
    fn comment_of_strips_location_prefix_and_keeps_previews() {
        let reply = json!({
            "rpid": 323137534129i64,
            "mid": 229811290,
            "ctime": 1797222886,
            "like": 732,
            "action": 1,
            "rcount": 2,
            "member": {
                "uname": " 鹈鹕不吃鱼u ",
                "avatar": "https://i1.hdslb.com/bfs/face/a.jpg",
                "level_info": { "current_level": 6 },
                "vip": { "vipStatus": 1 }
            },
            "content": {
                "message": "  说得好  ",
                "pictures": [ { "img_src": "//i0.hdslb.com/p.jpg", "img_width": 100, "img_height": 200 } ]
            },
            "reply_control": { "location": "IP属地：上海" },
            "replies": [
                { "rpid": 1, "mid": 2, "content": { "message": "楼中楼" },
                  "member": { "uname": "B" } },
                { "rpid": 0, "content": { "message": "没有 rpid 的脏数据" } },
                { "rpid": 3, "content": { "message": "   " } }
            ]
        });
        let c = comment_of(&reply).expect("合法评论必须留下");
        assert_eq!(c["author"], "鹈鹕不吃鱼u");
        assert_eq!(c["level"], 6);
        assert_eq!(c["vip"], true);
        assert_eq!(c["liked"], true);
        assert_eq!(c["location"], "上海");
        assert_eq!(c["message"], "说得好");
        assert_eq!(c["pictures"][0]["url"], "i0.hdslb.com/p.jpg");
        let previews = c["preview_replies"].as_array().unwrap();
        assert_eq!(previews.len(), 1, "只有一条楼中楼合法");
        assert_eq!(previews[0]["message"], "楼中楼");

        // 没有 `IP属地：` 前缀的地点原样保留。
        let plain = json!({
            "rpid": 9, "content": { "message": "x" },
            "reply_control": { "location": "北京" }
        });
        assert_eq!(comment_of(&plain).unwrap()["location"], "北京");
        assert!(comment_of(&json!({ "rpid": 1, "content": { "message": "  " } })).is_none());
        assert!(comment_of(&json!({ "rpid": 0, "content": { "message": "有正文" } })).is_none());
    }

    /// 未知清晰度要有兜底文案，常见档位逐一对上官方叫法。
    #[test]
    fn quality_label_covers_known_tiers() {
        assert_eq!(quality_label(80), "高清 1080P");
        assert_eq!(quality_label(64), "高清 720P");
        assert_eq!(quality_label(32), "清晰 480P");
        assert_eq!(quality_label(16), "流畅 360P");
        assert_eq!(quality_label(125), "真彩 HDR");
        assert_eq!(quality_label(0), "未知清晰度");
    }

    /* ── 搜索 / 建议词 / 热搜 / 排行 ── */

    /// 搜索标题里的高亮标签必须剥掉，实体要反转义。
    #[test]
    fn strip_search_markup_removes_em_and_entities() {
        assert_eq!(
            strip_search_markup(r#"【无损音质】<em class="keyword">周杰伦</em>歌曲精选100首"#),
            "【无损音质】周杰伦歌曲精选100首"
        );
        assert_eq!(strip_search_markup("A &amp; B &lt;C&gt;"), "A & B <C>");
        assert_eq!(strip_search_markup("  <em>x</em>  "), "x");
        assert_eq!(strip_search_markup(""), "");
    }

    /// 搜索结果的时长是 `"419:2"` 这种字符串：从右往左按 60 进位。
    #[test]
    fn parse_clock_secs_reads_minutes_and_hours() {
        assert_eq!(parse_clock_secs("419:2"), 419 * 60 + 2);
        assert_eq!(parse_clock_secs("1:02:03"), 3723);
        assert_eq!(parse_clock_secs("5:0"), 300);
        assert_eq!(parse_clock_secs("59"), 59);
        assert_eq!(parse_clock_secs(""), 0);
        assert_eq!(parse_clock_secs("  "), 0);
        // 脏数据不能 panic。
        assert_eq!(parse_clock_secs("abc"), 0);
        assert_eq!(parse_clock_secs("::"), 0);
    }

    /// 搜索视频条目是**扁平**结构（author/mid/uface/play），不能用 `video_of`。
    #[test]
    fn search_video_of_flattens_bilibili_search_fields() {
        let item = json!({
            "bvid": "BV1q4FTeBEMj",
            "aid": 113911642789603i64,
            "title": "<em class=\"keyword\">周杰伦</em>歌曲精选100首",
            "pic": "//i0.hdslb.com/bfs/archive/a.jpg",
            "duration": "419:2",
            "pubdate": 1738326240,
            "author": " 无损音乐合集 ",
            "mid": 1346923466,
            "uface": "//i1.hdslb.com/bfs/face/f.jpg",
            "play": "66026608",
            "video_review": 29186,
            "danmaku": 29186,
            "typename": "电台",
            "description": "描述"
        });
        let v = search_video_of(&item).expect("合法搜索结果必须留下");
        assert_eq!(v["title"], "周杰伦歌曲精选100首");
        assert_eq!(v["duration"], 419 * 60 + 2);
        assert_eq!(v["author"]["name"], "无损音乐合集");
        assert_eq!(v["author"]["mid"], 1346923466);
        assert_eq!(v["author"]["avatar"], "https://i1.hdslb.com/bfs/face/f.jpg");
        assert_eq!(v["cover_url"], "https://i0.hdslb.com/bfs/archive/a.jpg");
        assert_eq!(v["statistics"]["play"], 66026608, "字符串数字也要解析");
        assert_eq!(v["statistics"]["danmaku"], 29186);
        assert_eq!(v["type_name"], "电台");

        assert!(search_video_of(&json!({ "title": "没 bvid" })).is_none());
        assert!(search_video_of(&json!({ "bvid": "BV1", "title": "<em></em>" })).is_none());
    }

    /// 搜索用户条目：头像补协议、没 mid/名字的丢掉。
    #[test]
    fn search_user_of_normalizes_and_filters() {
        let item = json!({
            "mid": 1745584728,
            "uname": " 杰威尔音乐 ",
            "usign": "签名",
            "fans": 1124056,
            "videos": 127,
            "upic": "//i1.hdslb.com/bfs/face/u.jpg",
            "level": 6
        });
        let u = search_user_of(&item).expect("合法用户必须留下");
        assert_eq!(u["name"], "杰威尔音乐");
        assert_eq!(u["avatar"], "https://i1.hdslb.com/bfs/face/u.jpg");
        assert_eq!(u["fans"], 1124056);
        assert_eq!(u["level"], 6);

        assert!(search_user_of(&json!({ "mid": 0, "uname": "x" })).is_none());
        assert!(search_user_of(&json!({ "mid": 7, "uname": "  " })).is_none());
    }

    #[test]
    fn preview_of_reads_spritesheet_and_second_marks() {
        // 实测样本（BV1GJ411x7h7）：单张雪碧图、10x10、160x90、33 个秒数。
        let data = json!({
            "image": ["//i0.hdslb.com/bfs/videoshot/137649199.jpg"],
            "img_x_len": 10,
            "img_y_len": 10,
            "img_x_size": 160,
            "img_y_size": 90,
            "index": [0, 0, 5, 11, 17, 23]
        });
        let p = preview_of(&data);
        assert_eq!(p["sheets"][0], "https://i0.hdslb.com/bfs/videoshot/137649199.jpg");
        assert_eq!(p["cols"], 10);
        assert_eq!(p["rows"], 10);
        assert_eq!(p["cell_w"], 160);
        assert_eq!(p["cell_h"], 90);
        assert_eq!(p["count"], 6);
        assert_eq!(p["times"][2], 5);
        assert_eq!(p["usable"], true);

        // 多张雪碧图（长视频）也要照收。
        let long = json!({
            "image": ["//bimp.hdslb.com/a-0001.jpg", "http://bimp.hdslb.com/a-0002.jpg"],
            "img_x_len": 10, "img_y_len": 10,
            "img_x_size": 160, "img_y_size": 90,
            "index": [0, 5, 11]
        });
        let lp = preview_of(&long);
        assert_eq!(lp["sheets"].as_array().unwrap().len(), 2);
        assert_eq!(lp["sheets"][1], "http://bimp.hdslb.com/a-0002.jpg");

        // 缺任一必要条件都不算可用 —— 前端靠这个决定画不画预览条。
        assert_eq!(
            preview_of(&json!({ "image": [], "index": [0, 5], "img_x_size": 160, "img_y_size": 90 }))["usable"],
            false
        );
        assert_eq!(
            preview_of(&json!({ "image": ["//i0.hdslb.com/a.jpg"], "index": [], "img_x_size": 160 }))["usable"],
            false
        );
        assert_eq!(
            preview_of(&json!({ "image": ["//i0.hdslb.com/a.jpg"], "index": [0], "img_x_size": 0 }))["usable"],
            false
        );
    }

    #[test]
    fn tags_of_keeps_named_tags_and_orders_as_given() {
        let items = vec![
            json!({ "tag_id": 15223081, "tag_name": " Never Gonna Give You Up ", "jump_url": "" }),
            json!({ "tag_id": 2, "tag_name": "" }),
            json!({ "tag_id": 0, "tag_name": "音乐" }),
        ];
        let tags = tags_of(&items);
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0]["name"], "Never Gonna Give You Up");
        assert_eq!(tags[0]["id"], 15223081);
        assert_eq!(tags[1]["name"], "音乐");
        assert!(tags_of(&[]).is_empty());
    }

    /// 章节看点：只留 `type=2`（缺省也认）、秒数合法、文案非空的项；
    /// `imgUrl` 的 `http://` 原样保留（B 站给的就是 http，代理会补 Referer）。
    #[test]
    fn chapters_of_keeps_typed_sane_ranges() {
        let items = vec![
            json!({ "type": 2, "from": 0, "to": 50, "content": " 开场 ",
                    "imgUrl": "http://i0.hdslb.com/bfs/vchapter/44354702065_0.jpg" }),
            json!({ "type": 2, "from": 50, "to": 184, "content": "新地图", "imgUrl": "" }),
            // 没有 type 也算章节（实测都有 2，但不能因为这个丢数据）
            json!({ "from": 184, "to": 300, "content": "没有 type 的一节" }),
            // 文案空、区间反向/为零、非章节 type 一律丢掉
            json!({ "type": 2, "from": 300, "to": 400, "content": "   " }),
            json!({ "type": 2, "from": 500, "to": 500, "content": "零长" }),
            json!({ "type": 2, "from": 600, "to": 500, "content": "反向" }),
            json!({ "type": 1, "from": 700, "to": 800, "content": "别的类型" }),
        ];
        let chapters = chapters_of(&items);
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0]["content"], "开场");
        assert_eq!(chapters[0]["from"], 0);
        assert_eq!(chapters[0]["to"], 50);
        assert_eq!(
            chapters[0]["img"],
            "http://i0.hdslb.com/bfs/vchapter/44354702065_0.jpg"
        );
        assert_eq!(chapters[1]["content"], "新地图");
        // 空 imgUrl 归一成空串，前端据此不画缩略图
        assert_eq!(chapters[1]["img"], "");
        assert_eq!(chapters[2]["content"], "没有 type 的一节");
        // 多数短视频没有 view_points —— 空数组而不是报错
        assert!(chapters_of(&[]).is_empty());
    }

    /// PGC 季度归一：毫秒 → 秒、`ep_id` 兜 `id`、缺 cid 的分集丢掉、
    /// 风格/地区摊平成字符串数组（前端直接拼）。
    #[test]
    fn season_of_normalizes_duration_and_episodes() {
        let result = json!({
            "season_id": 374576,
            "season_title": " 新米奇妙妙屋 第一季 ",
            "title": "备用标题",
            "evaluate": "简介",
            "cover": "https://i0.hdslb.com/a.png",
            "square_cover": "",
            "styles": ["原创", "少儿", 7],
            "areas": [{ "id": 3, "name": "美国" }, { "id": 4 }],
            "total_count": 8,
            "newest_ep_index": 8,
            "stat": { "views": 273830, "favorites": 335627, "likes": 1704, "coins": 107 },
            "episodes": [
                // id / ep_id 都在：取 ep_id；duration 是毫秒 → 1385 秒
                // 注意：json! 里的无后缀整数字面量默认走 i32，超过 2^31 的
                // aid/cid 必须显式写 i64 后缀，否则编译期就报 literal out of range。
                { "id": 8557749, "ep_id": 8557749, "aid": 117710256081488i64, "bvid": "BV1ka1vzTEou",
                  "cid": 44073684364i64, "title": "1", "long_title": "米奇的新帮手",
                  "cover": "http://i0.hdslb.com/b.png", "duration": 1385000, "pub_time": 1796868000,
                  "badge": "" },
                // 只有 id（老回包）：照样能用
                { "id": 700, "cid": 800, "title": "2", "long_title": "", "duration": 0 },
                // 没 cid 的分集必须丢掉（播不了）
                { "ep_id": 999, "title": "3", "long_title": "x" }
            ]
        });
        let season = season_of(&result);
        assert_eq!(season["season_id"], 374576);
        assert_eq!(season["title"], "新米奇妙妙屋 第一季");
        assert_eq!(season["total"], 8);
        assert_eq!(season["styles"], json!(["原创", "少儿"]));
        assert_eq!(season["areas"], json!(["美国"]));
        assert_eq!(season["stat"]["views"], 273830);
        let eps = season["episodes"].as_array().unwrap();
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0]["ep_id"], 8557749);
        assert_eq!(eps[0]["duration"], 1385); // 毫秒 → 秒
        assert_eq!(eps[0]["title"], "米奇的新帮手"); // long_title 优先
        assert_eq!(eps[0]["index"], "1");
        assert_eq!(eps[0]["cover"], "http://i0.hdslb.com/b.png");
        // ★ 这三个字段前端要拿去**复用 UGC 接口**：aid → reply/main 取评语、
        // bvid+cid → videoshot 取预览帧、bvid+cid → seg.so 取弹幕。少一个功能就断。
        assert_eq!(eps[0]["aid"], 117710256081488i64);
        assert_eq!(eps[0]["bvid"], "BV1ka1vzTEou");
        assert_eq!(eps[0]["cid"], 44073684364i64);
        assert_eq!(eps[1]["ep_id"], 700);
        assert_eq!(eps[1]["title"], "2"); // 没有 long_title 就用 title
        assert_eq!(eps[1]["duration"], 0);
    }

    /// 番剧时间表：`pub_time` 是 "10:00" 字符串，缺 season_id/标题的条目丢掉。
    #[test]
    fn timeline_of_keeps_named_episodes_and_string_times() {
        let days = vec![
            json!({
                "date": "2026-12-10", "day_of_week": 3,
                "episodes": [
                    { "season_id": 374576, "episode_id": 8557750, "title": "新米奇妙妙屋 第一季",
                      "cover": "https://i0.hdslb.com/a.png", "pub_time": "10:00", "pub_index": "第1话" },
                    // 没 season_id：点不进去，丢掉
                    { "episode_id": 1, "title": "无季度" },
                    // 没标题：列表里显示不出来，丢掉
                    { "season_id": 5, "title": "  " },
                ],
            }),
            // 空天整条丢掉
            json!({ "date": "2026-12-11", "day_of_week": 4, "episodes": [] }),
        ];
        let out = timeline_of(&days);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["date"], "2026-12-10");
        let eps = out[0]["episodes"].as_array().unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0]["season_id"], 374576);
        assert_eq!(eps[0]["pub_time"], "10:00"); // 字符串原样保留
        assert_eq!(eps[0]["pub_index"], "第1话");
        assert!(timeline_of(&[]).is_empty());
    }

    /// 发弹幕表单：越界一律拒绝（`progress` 单位是毫秒，负数夹成 0）。
    #[test]
    fn dm_form_guards_text_mode_and_colors() {
        assert_eq!(sane_dm_text("  "), None);
        assert_eq!(sane_dm_text("a\nb"), None);
        assert_eq!(sane_dm_text(&"字".repeat(101)), None);
        assert_eq!(sane_dm_text("  好耶  ").as_deref(), Some("好耶"));

        let form = dm_form("csrf123", 42, "BV1xx411c7mD", "  好耶 ", -5, 1, 0, 25).unwrap();
        let pick = |key: &str| {
            form.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(pick("oid"), "42");
        assert_eq!(pick("msg"), "好耶");
        assert_eq!(pick("bvid"), "BV1xx411c7mD");
        assert_eq!(pick("progress"), "0"); // 负数夹成 0
        assert_eq!(pick("mode"), "1");
        assert_eq!(pick("fontsize"), "25");
        // csrf 永远最后（跟互动写接口一致的约定）
        assert_eq!(form.last().map(|(k, _)| *k), Some("csrf"));
        assert_eq!(pick("csrf"), "csrf123");

        // 各字段门禁
        assert!(dm_form("c", 0, "", "x", 0, 1, 0, 25).is_err());
        assert!(dm_form("c", 1, "", "", 0, 1, 0, 25).is_err());
        assert!(dm_form("c", 1, "", "x", 0, 2, 0, 25).is_err());
        assert!(dm_form("c", 1, "", "x", 0, 1, 0x0100_0000, 25).is_err());
        assert!(dm_form("c", 1, "", "x", 0, 1, -1, 25).is_err());
        assert!(dm_form("c", 1, "", "x", 0, 1, 0, 24).is_err());
        // 边界值是合法
        assert!(dm_form("c", 1, "", "x", 0, 4, 0, 18).is_ok());
        assert!(dm_form("c", 1, "", "x", 0, 5, 0xFF_FFFF, 36).is_ok());
    }

    /// CSRF 门禁：未登录 / 没有 bili_jct 都必须拒绝，而且拒绝原因要说人话。
    #[test]
    fn csrf_of_requires_login_and_bili_jct() {
        let anonymous = Session::default();
        assert_eq!(csrf_of(&anonymous).unwrap_err(), "这个操作需要登录 B 站，先扫码登录");

        // 有 SESSDATA 但没 bili_jct：老登录态 / 手工塞的 Cookie。
        let no_token = Session {
            sessdata: "abc".into(),
            ..Session::default()
        };
        assert_eq!(
            csrf_of(&no_token).unwrap_err(),
            "登录态里没有 bili_jct（CSRF），请退出后重新扫码登录"
        );

        let good = Session {
            sessdata: "abc".into(),
            bili_jct: "tok123".into(),
            ..Session::default()
        };
        assert_eq!(csrf_of(&good).unwrap(), "tok123");
    }

    /// 互动表单：aid/bvid 只带有的那个，CSRF 永远在最后；`extra` 顺序保持。
    #[test]
    fn interact_params_puts_csrf_last() {
        let extra = [("like", "1".to_string())];
        let params = interact_params("tok", 0, "BV1xx", &extra);
        let pairs: Vec<(&str, String)> = params;
        assert_eq!(
            pairs,
            vec![
                ("bvid", "BV1xx".to_string()),
                ("like", "1".to_string()),
                ("csrf", "tok".to_string()),
            ]
        );

        let with_aid = interact_params("t", 42, "", &[]);
        assert_eq!(
            with_aid,
            vec![("aid", "42".to_string()), ("csrf", "t".to_string())]
        );
    }

    /// 收藏夹 id 的白名单校验（不允许把任意文本拼进表单）。
    #[test]
    fn fav_media_ids_validation_accepts_only_numeric_lists() {
        assert!(sane_media_ids("123"));
        assert!(sane_media_ids("123,456"));
        assert!(!sane_media_ids(""));
        assert!(!sane_media_ids(",123"));
        assert!(!sane_media_ids("123,"));
        assert!(!sane_media_ids("12,,34"));
        assert!(!sane_media_ids("12 34"));
        assert!(!sane_media_ids("12&csrf=evil"));
        assert!(!sane_media_ids("１２３"));
    }

    /// 图片地址统一升到 https（WebView2 里 http 图会被混合内容拦掉）。
    #[test]
    fn http_url_upgrades_relative_and_plain_http() {
        assert_eq!(http_url("//i0.hdslb.com/a.jpg"), "https://i0.hdslb.com/a.jpg");
        assert_eq!(
            http_url("http://i0.hdslb.com/bfs/archive/1.jpg"),
            "https://i0.hdslb.com/bfs/archive/1.jpg"
        );
        assert_eq!(http_url("https://i1.hdslb.com/b.png"), "https://i1.hdslb.com/b.png");
        assert_eq!(http_url("  //x.com/c.png  "), "https://x.com/c.png");
        assert_eq!(http_url(""), "");
    }

    /// 收藏夹条目：只留 `type:2`，`id` 当 aid，`attr&2` 标失效。
    #[test]
    fn fav_media_of_keeps_only_videos_and_flags_invalid() {
        let ok_item = json!({
            "id": 117766611015909i64,
            "type": 2,
            "title": "《猫咪代码解析》",
            "bvid": "BV1AECxzTEbv",
            "cover": "http://i0.hdslb.com/bfs/archive/78a.jpg",
            "duration": 111,
            "upper": { "mid": 11164088, "name": "龙馍馍", "face": "http://i2.hdslb.com/bfs/face/1a.jpg" },
            "fav_time": 1797034026i64,
            "pubtime": 1797033600i64,
            "intro": "喜欢请来个三连啊 谢谢啦！",
            "attr": 0,
            "page": 1
        });
        let v = fav_media_of(&ok_item).expect("视频卡要留下");
        assert_eq!(v["aid"], 117766611015909i64);
        assert_eq!(v["bvid"], "BV1AECxzTEbv");
        assert_eq!(v["duration"], 111);
        assert_eq!(v["author"]["mid"], 11164088);
        assert_eq!(v["author"]["avatar"], "https://i2.hdslb.com/bfs/face/1a.jpg");
        assert_eq!(v["cover_url"], "https://i0.hdslb.com/bfs/archive/78a.jpg");
        assert_eq!(v["invalid"], false);

        // 失效稿：attr 带 0x2 位。
        let invalid = json!({ "id": 1, "type": 2, "title": "已失效视频", "bvid": "BV1xx", "attr": 2 });
        assert_eq!(fav_media_of(&invalid).expect("失效稿也保留")["invalid"], true);

        // 音频（type:12）与非视频卡一律丢掉。
        assert!(fav_media_of(&json!({ "id": 2, "type": 12, "title": "歌", "bvid": "BV1" })).is_none());
        assert!(fav_media_of(&json!({ "id": 3, "type": 2, "title": "", "bvid": "BV1" })).is_none());
        assert!(fav_media_of(&json!({ "id": 4, "type": 2, "title": "无 bvid" })).is_none());
    }

    /// 番剧榜条目：`stat.view` → `play`，`new_ep.index_show` 拍平，封面升 https。
    #[test]
    fn pgc_rank_of_flattens_new_ep_and_stat() {
        let items = vec![
            json!({
                "season_id": 33415,
                "title": " 名侦探柯南（中配） ",
                "cover": "http://i0.hdslb.com/bfs/bangumi/image/38e2.png",
                "rating": "8.8分",
                "rank": 1,
                "badge": "大会员",
                "copyright": "bilibili",
                "new_ep": { "cover": "http://i0.hdslb.com/x.png", "index_show": "更新至第1283话" },
                "stat": { "view": 2248677822i64, "danmaku": 23390236i64, "follow": 3014516i64, "series_follow": 9433899i64 }
            }),
            // 没有 season_id / 标题的条目要丢掉。
            json!({ "title": "无名", "season_id": 0 }),
            json!({ "season_id": 5, "title": "  " }),
        ];
        let shows = pgc_rank_of(&items);
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0]["season_id"], 33415);
        assert_eq!(shows[0]["title"], "名侦探柯南（中配）");
        assert_eq!(shows[0]["cover_url"], "https://i0.hdslb.com/bfs/bangumi/image/38e2.png");
        assert_eq!(shows[0]["rating"], "8.8分");
        assert_eq!(shows[0]["rank"], 1);
        assert_eq!(shows[0]["new_ep"], "更新至第1283话");
        assert_eq!(shows[0]["stat"]["play"], 2248677822i64);
        assert_eq!(shows[0]["stat"]["follow"], 3014516i64);
        assert_eq!(shows[0]["stat"]["danmaku"], 23390236i64);
        // `series_follow` 不进输出（前端没有对应位置，留着只会让人以为漏了）。
        assert!(shows[0]["stat"].get("series_follow").is_none());
    }
}
