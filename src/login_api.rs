//! 登录 Cookie 同步：接收登录子进程回传的 Cookie，校验后落库配置。
//!
//! 对应 Python 版 `src/web/cookie_login.py:626 cookie_browser_login_status_sync`。
//! 前端通过 Socket.IO `cookie_login_status` 事件看到 pending / success / error。

use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::Duration;

use axum::{
    extract::State,
    response::Response,
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

use crate::api::{ok, SharedState};
use crate::http::DouyinClient;

/// 登录标记 Cookie（出现任意一个就认为已登录）。
const LOGIN_MARKER_KEYS: [&str; 4] = ["sessionid", "sessionid_ss", "sid_guard", "uid_tt"];
const SIGNER_COOKIE: &str = "dy_relation_signer";
const PROFILE_COOKIE: &str = "dy_current_user_profile";

/// 只能由浏览器 HttpOnly 下发、`document.cookie` 读不到的设备身份 Cookie。
///
/// 登录窗口回传的 Cookie 会缺这些项，导致 `query/user` 返回 `DeviceId 异常`，
/// 进而拿不到私信长连接用的 device_id。这里从上一份配置里续传。
const HTTP_ONLY_DEVICE_COOKIES: [&str; 5] = [
    "ttwid",
    "odin_tt",
    "UIFID",
    "webid",
    "msToken",
];

/// 认证票类 Cookie：**绝不能**从上一份配置续传（2026-12-06 实测）。
///
/// 旧实现把 `bd_ticket_guard_server_data` 也列进续传白名单，于是「这次登录窗口没采到
/// ticket-guard」时，补进来的是**上一批会话的票**：实测补进的 `bd_ticket_guard_server_data`
/// create_time = 2026-11-29 00:27:24（票 `hash.HeANUL…`），而新会话是 2026-12-06 22:14
/// 签发的（页面内 `cryptoSDK.getKeysInfoWithOrigin` 给的是 `hash.zoaRt6aj…`）。
/// 新会话配旧票发出去，服务端判成重放，直接把 60 天会话作废：
/// 登录后 2 分钟 `profile/self` 就回 `status_code=8 用户未登录`，之后所有写接口
/// （私信 cmd 609 / 100、点赞、收藏）全部 `INVALID_REQUEST` 或 `KICK`。
///
/// 正确做法：这类票**只能由登录窗口当场采**（`login_probe.js` 的 syncLoop 每 1.5s
/// 重取），采不到就宁可不带 —— 缺失只是没票，带旧票却会让会话立刻失效。
const AUTH_TICKET_COOKIE_PREFIXES: [&str; 4] = [
    "bd_ticket_guard_",
    "bd-ticket-guard-",
    "_bd_ticket_crypt_",
    "bd-web-sign-",
];

/// 这条 Cookie 是不是「本批会话的认证票」（不能跨批续传）。
///
/// ★ 2026-12-07：补 `bd-web-sign-` 前缀。实测登录后 Cookie 里有一条
/// `bd-web-sign-page-guard`，它是 URL 编码的 base64 JSON，内容为
/// `{ts_sign, web_version, ree_public_key, web_sign_type, req_content, req_sign, timestamp, t_trust}`，
/// 也就是**一张完整的 web 签名票**（ts_sign + 对 `ticket,domain,timestamp` 的 ECDSA 签名）。
/// 它和 `bd_ticket_guard_server_data` 一样是「这一批会话的产物」，旧值绝不能被续传给新会话。
/// 之前前缀表没有覆盖它，于是这条旧票在重登时被原样带进新会话 —— 服务端拿到
/// 「新 sessionid + 旧 web 签名票」组合，判重放并作废会话。
/// ★ 2026-12-07 修正：`d_ticket` **不是**批次票，它是登录凭证本身（与 `sessionid`
/// 同批签发、同批失效）。把它列进批次票名单是我在 12-06 引入的回归 —— 结果
/// `serialize_cookie_header` 把它从每一个发出去的请求里剔掉，读接口一律被判
/// 「用户未登录」，用户登录后连点赞都点不了。批次票只认 ticket-guard / web-sign 两族。
pub fn is_auth_ticket_cookie(name: &str) -> bool {
    let name = name.trim();
    AUTH_TICKET_COOKIE_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name == "bd_ticket_guide_tool"
}

/// 当前登录子进程（用于 cancel）。
static LOGIN_CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// 当前验证子进程（用于 cancel）。
static VERIFY_CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// 当前 `LOGIN_CHILD` 是不是「动作代理窗」（`--login --timeout` + `BD_LOGIN_ACTION_PROXY=1`）。
///
/// ★ 2026-11-29：`page_proxy` 的空闲回收要能区分两种登录子进程——
///   - 动作代理窗：常驻、只用来在页面上下文里 fetch 写接口，空闲可以杀掉省内存（冷启 7~8s）；
///   - 用户扫码登录窗：绝对不能碰，用户可能正在手机扫码。
/// 两者是同一个可执行文件、同一套 `--login` 参数，唯一差别就是 spawn 时注入的环境变量，
/// 所以在拉起处记一个标志位，`cancel_child` 清掉它即可，不必去枚举进程命令行。
static ACTION_PROXY_CHILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `LOGIN_CHILD` 存在且确实是动作代理窗时才为 true（空闲回收的安全闸门）。
pub(crate) fn is_action_proxy_child() -> bool {
    ACTION_PROXY_CHILD.load(std::sync::atomic::Ordering::SeqCst)
        && LOGIN_CHILD.lock().unwrap().is_some()
}

/// 用户正在扫码的登录窗是否在跑（**不是**动作代理窗）。
///
/// ★ 2026-12-09：`ensure_action_proxy` 在代理窗缺失时原来无条件
/// `cancel_login_child()` 再拉起代理窗 —— 如果这时用户正开着扫码窗，
/// 窗口会被当场杀掉。用户看到的就是「登录页突然消失 / 反复刷新」。
/// 代理冷启必须避让用户登录窗（代理窗按需再起即可，扫码机会只有一次）。
pub(crate) fn user_login_window_running() -> bool {
    if ACTION_PROXY_CHILD.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    let mut guard = LOGIN_CHILD.lock().unwrap();
    let Some(child) = guard.as_mut() else {
        return false;
    };
    matches!(child.try_wait(), Ok(None))
}

fn emit(state: &SharedState, event: &str, message: &str, cookie_set: bool) {
    crate::socket_io::broadcast(
        &state.hub,
        "cookie_login_status",
        json!({ "event": event, "message": message, "cookie_set": cookie_set }),
    );
}

/// 一条 Cookie：name / value / domain / path。
#[derive(Debug, Clone)]
struct CookieEntry {
    name: String,
    value: String,
    domain: String,
}

fn normalize_entries(raw: &Value) -> Vec<CookieEntry> {
    let arr = raw.as_array().cloned().unwrap_or_default();
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut out = Vec::new();
    for item in arr {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let value = item.get("value").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        let key = (name.clone(), value.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(CookieEntry {
            name,
            value,
            domain: item
                .get("domain")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
        });
    }
    out
}

fn has_login_cookie(entries: &[CookieEntry]) -> bool {
    let passport = entries
        .iter()
        .find(|e| e.name == "passport_auth_status")
        .map(|e| e.value.as_str())
        .unwrap_or("");
    if passport == "1" {
        return true;
    }
    entries
        .iter()
        .any(|e| LOGIN_MARKER_KEYS.contains(&e.name.as_str()) && !e.value.is_empty())
}

/// 拼 Cookie 头，但**保留**认证票类 Cookie。
///
/// 只用于「比对 signer 与 Cookie 是否同批」：过滤后的头里没有票，
/// 拿它去取 `cookie_ticket` 会恒为空。真正发出去的 Cookie 必须用
/// `serialize_cookie_header`（丢旧票）。两个函数都剔除自定义 Cookie。
fn serialize_cookie_header_unfiltered(entries: &[CookieEntry]) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for entry in entries {
        if entry.name == SIGNER_COOKIE || entry.name == PROFILE_COOKIE {
            continue;
        }
        pairs.push((entry.name.clone(), entry.value.clone()));
    }
    pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 拼 Cookie 头：只保留对 www.douyin.com 生效的项，并剔除两个自定义 Cookie。
///
/// ★ 2026-12-07 修正：这里**不再**剔除认证票。原注释说「宁可少一项，不可带旧票」，
/// 但本函数拼的是**登录窗口当场采到的** `entries`（`status_sync` 的入参），
/// 它们与 `sessionid` 同批、同源、同时采，不存在「旧票」问题；反过来剔掉它们，
/// TicketGuard / web-sign 这些票永远发不出去，服务端只看到 sessionid，
/// 于是每个请求都被判「用户未登录」（实测：登录成功后 `profile/self` 仍 sc=8，
/// 点赞回 `status_code=8 用户未登录`）。
///
/// 「旧票不能跨批」这条铁律由 `merge_device_cookies` 负责 —— 那里才是
/// 「上一批 config 的票要往新会话里灌」的唯一入口，过滤必须放在那里。
fn serialize_cookie_header(entries: &[CookieEntry]) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for entry in entries {
        if entry.name == SIGNER_COOKIE || entry.name == PROFILE_COOKIE {
            continue;
        }
        // 认证票要发：它们是由本批登录窗口当场采到的（见函数头注释）。
        let domain = entry.domain.trim_start_matches('.').to_lowercase();
        let applies = domain.is_empty()
            || domain == "www.douyin.com"
            || "www.douyin.com".ends_with(&format!(".{domain}"));
        if !applies {
            continue;
        }
        if let Some(slot) = pairs.iter_mut().find(|(k, _)| *k == entry.name) {
            slot.1 = entry.value.clone();
        } else {
            pairs.push((entry.name.clone(), entry.value.clone()));
        }
    }
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 把 `previous` 里存在的 HttpOnly 设备 Cookie 补进 `cookie`（不覆盖已有个项）。
fn merge_device_cookies(cookie: &str, previous: &str) -> String {
    if previous.trim().is_empty() {
        return cookie.to_string();
    }
    let present: Vec<&str> = cookie
        .split(';')
        .filter_map(|part| part.split_once('=').map(|(k, _)| k.trim()))
        .collect();
    let mut extra: Vec<String> = Vec::new();
    for name in HTTP_ONLY_DEVICE_COOKIES {
        if present.contains(&name) {
            continue;
        }
        // 认证票永不续传：白名单已剔除，这里再挡一次（防止以后误加回白名单）。
        if is_auth_ticket_cookie(name) {
            continue;
        }
        for part in previous.split(';') {
            let part = part.trim();
            if let Some((key, value)) = part.split_once('=') {
                if key.trim() == name && !value.trim().is_empty() {
                    extra.push(format!("{name}={}", value.trim()));
                    break;
                }
            }
        }
    }
    if extra.is_empty() {
        return cookie.to_string();
    }
    format!("{cookie}; {}", extra.join("; "))
}

/// 从 Cookie 头里取 `sessionid`（登录批次标识）。
fn sessionid_of(cookie: &str) -> Option<String> {
    cookie.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        if name.trim() == "sessionid" && !value.trim().is_empty() {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

/// 同一 `sessionid` 的回传缺认证票时，把上一份配置里的票补回来。
///
/// ★ 2026-12-12 线上事故根因：动作代理窗（CDP 9233）每 1.5s 把自己的 Cookie 回传到
/// `status_sync`，而注入时 `is_auth_ticket_cookie` 会把 `bd_ticket_guard_*` 全部过滤掉
/// （注入的是上一批票，跨批会烧会话）。于是回传的是「有 sessionid、没有票」的会话，
/// `status_sync` 校验通过后**原样落盘覆盖 config** —— 一份完整的登录态就这样被降级成
/// 无票会话。实测日志：117 次 `poll #`、16 次代理窗冷启、58 次 `accepted=false`，之后
/// `config.json` 里只剩 `bd_ticket_guard_core_version`，`profile/self` 从 sc=0 变成
/// `sc=8 用户未登录`，点赞 / 弹幕 / 私信全部失败。
///
/// 判据只用 `sessionid`：相同 = 同一批登录，票必须补齐；不同 = 换了批次，旧票**绝不**
/// 续传（那才会被判重放并作废会话）。
fn carry_auth_tickets(cookie: &str, previous: &str) -> String {
    if previous.trim().is_empty() {
        return cookie.to_string();
    }
    let same_batch = match (sessionid_of(cookie), sessionid_of(previous)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    if !same_batch {
        return cookie.to_string();
    }
    let present: Vec<&str> = cookie
        .split(';')
        .filter_map(|part| part.split_once('=').map(|(k, _)| k.trim()))
        .collect();
    let mut extra: Vec<String> = Vec::new();
    for part in previous.split(';') {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        if !is_auth_ticket_cookie(name) || present.contains(&name) {
            continue;
        }
        extra.push(format!("{name}={value}"));
    }
    if extra.is_empty() {
        return cookie.to_string();
    }
    format!("{cookie}; {}", extra.join("; "))
}

/// 把 `relation_signer` 校正到与 Cookie 里的登录票**同一批**。
///
/// 为什么必须做：`bd-ticket-guard-*` 写保护头是「票据 + 本批 ts_sign + ECDH 密钥」
/// 三者一起被服务端验的。`relation_signer`（Cookie `dy_relation_signer`）只在
/// **关系链服务被调用过**时才刷新，而每次登录都会换一批新票 —— 两者的生命周期
/// 本来就不同步。
///
/// 一旦它们不同批，`http.rs::ticket_guard_headers()` 会走进 signer 分支，拼出
/// 「**Cookie 的新票 + signer 的旧 ts_sign/旧 ecdh_key**」这种混批签名。那不是
/// 「少带一个头」，而是**主动出示一份签名错误的凭证**，服务端会判请求伪造并作废
/// 该会话 —— 用户看到的就是「登录后点一次赞 / 发一条私信，登录就直接掉了」。
///
/// 参照实现（`better-douyin-py/src/api/ticket_guard.py:267-305`）从不混用：signer
/// 四要素作为一个整体使用，缺一个就整体降级（先退回 Cookie 里的
/// `bd_ticket_guard_client_data` 回显，再没有就一个头都不发）。本函数取同样的语义：
///
/// - 票一致 → 用本轮采到的 signer（有就用，没有保留旧的，因为旧票此时仍同批）；
/// - 票不一致 → **只在**本轮的 signer 校验通过（同批）时替换，否则**清空**，
///   宁可暂时没有签名，也绝不拿旧签名给新会话背书。
///
/// 调用点必须覆盖**所有**会改动 `cfg.cookie` 的路径。目前有三处：扫码登录
/// （`status_sync`）、滑块验证回传（`verify_status_sync`）、私信链路补设备
/// Cookie（`im_ws::connect_once`）。第二处此前漏了这一步，正是「登录了，点赞
/// 返回 403 / 会话立刻失效」的实际成因；第三处只会补 `ttwid`/`odin_tt` 一类设备
/// Cookie，认证票不变，调用它是为了守住「每个 cookie 写入点都回来对账」这条不变量。
pub(crate) fn reconcile_relation_signer(cfg: &mut crate::config::Config, fresh: Option<&Value>) {
    let cookie_ticket = cookie_ticket_of(&cfg.cookie);
    let current_ticket = cfg
        .relation_signer
        .as_ref()
        .and_then(|v| v.get("ticket"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    // 本轮 signer 只有票与 Cookie 同批才可信。
    let fresh_ticket = fresh
        .and_then(|v| v.get("ticket"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let fresh_same_batch = !fresh_ticket.is_empty()
        && cookie_ticket.as_deref().is_some_and(|t| t == fresh_ticket);

    match &cookie_ticket {
        Some(t) if t == &current_ticket => {
            // 现有 signer 与新 Cookie 同批：本轮若采到更完整的就升级，否则保留。
            if fresh_same_batch {
                cfg.relation_signer = fresh.cloned();
            }
        }
        Some(_) => {
            // 不同批：绝不能留旧签名。
            if fresh_same_batch {
                eprintln!("[login] 关系签名已更新到与 Cookie 同批（ticket={}）", &fresh_ticket);
                cfg.relation_signer = fresh.cloned();
            } else {
                eprintln!(
                    "[login] 关系签名与 Cookie 不同批且本轮未采到同批签名，清空旧签名（宁缺勿混）"
                );
                cfg.relation_signer = None;
            }
        }
        None => {
            // Cookie 里没有票（老结构或未登录）：无从比对，沿用本轮采到的。
            if let Some(fresh) = fresh {
                cfg.relation_signer = Some(fresh.clone());
            }
        }
    }
}

/// 从 Cookie 里取 ticket-guard 的 `ticket`。
///
/// 抖音有两种写法：旧结构 `bd_ticket_guard_server_data`（值 = b64(JSON{ticket,…})），
/// 新结构 `bd_ticket_guard_ticket`（值 = `hash.<base64>`，本身就是要用的票）。
/// 新会话只带新结构时，旧实现取不到票 → `stale` 恒为 false → 新会话配旧 signer 旧票，
/// 写请求被服务端判「票不对」→ 先回滑块再降级会话（实测点一次赞当场踢掉会话）。
/// 所以这里新旧都认；返回的票用于和 signer 里的 ticket 比对「是否同一批」。
pub(crate) fn cookie_ticket_of(cookie: &str) -> Option<String> {
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim();
            if key == "bd_ticket_guard_server_data" {
                let v = decode_cookie_json(value)?;
                let ticket = v
                    .get("ticket")
                    .and_then(|t| t.as_str())
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())?;
                return Some(ticket);
            }
            if key == "bd_ticket_guard_ticket" {
                // 这个值在 cookie 里是 URL 编码形态（`hash.<b64>` 里的 + / = 被编成
                // %2B / %3D），而 dy_relation_signer JSON 里的 ticket 是原始形态
                // （含裸 + / =）。「同批」比较必须先把两侧归一：这里解码后再返回。
                let ticket = urlencoding::decode(value.trim())
                    .map(|v| v.into_owned())
                    .unwrap_or_else(|_| value.trim().to_string())
                    .trim()
                    .to_string();
                if !ticket.is_empty() {
                    return Some(ticket);
                }
            }
        }
    }
    None
}

fn decode_cookie_json(raw: &str) -> Option<Value> {
    use base64::Engine;
    let decoded = urlencoding::decode(raw.trim())
        .map(|v| v.into_owned())
        .unwrap_or_else(|_| raw.trim().to_string());
    let bytes = base64::engine::general_purpose::STANDARD.decode(decoded.as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn signer_from_entries(entries: &[CookieEntry]) -> Option<Value> {
    let raw = entries.iter().rev().find(|e| e.name == SIGNER_COOKIE)?.value.clone();
    let value = decode_cookie_json(&raw)?;
    // 网上网页版要求 ticket/ts_sign/public_key/ecdh_key/uid 齐全才算可用。
    let ready = ["ticket", "ts_sign", "public_key", "ecdh_key", "uid"]
        .iter()
        .all(|key| value.get(*key).and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty()));
    if ready { Some(value) } else { None }
}

fn profile_from_entries(entries: &[CookieEntry]) -> Option<Value> {
    let raw = entries.iter().rev().find(|e| e.name == PROFILE_COOKIE)?.value.clone();
    decode_cookie_json(&raw)
}

/// 从「整条 Cookie 字符串」里解出 `dy_relation_signer`。
///
/// 手动录入 / 添加账号 / 切换账号走的是整串 Cookie，而不是 CDP 的 entries。
/// 如果用户是从浏览器开发者工具复制的，里面通常带 `dy_relation_signer`
/// （它不是 HttpOnly）。能解出来就用它 —— 它自带与这份 Cookie 同批的 ticket；
/// 解不出来就交给 `reconcile_relation_signer` 做「宁缺勿混」处理。
pub(crate) fn signer_from_cookie_string(cookie: &str) -> Option<Value> {
    for part in cookie.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        if key.trim() == SIGNER_COOKIE {
            return decode_cookie_json(value);
        }
    }
    None
}

/// 当前 `relation_signer` 的票是否与 Cookie 同批。
///
/// `cookie_ticket_of` 返回 None 表示这份 Cookie 里没有可比的票（老结构 / 未登录），
/// 无从判定 → 视为「无需修复」，避免把老会话上本来可用的 signer 白白丢掉。
pub(crate) fn signer_matches_cookie(cfg: &crate::config::Config) -> bool {
    let Some(cookie_ticket) = cookie_ticket_of(&cfg.cookie) else {
        return true;
    };
    let signer_ticket = cfg
        .relation_signer
        .as_ref()
        .and_then(|v| v.get("ticket"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    signer_ticket == cookie_ticket
}

/// `POST /api/cookie/browser_login/status_sync`：登录子进程回传 Cookie。
///
/// 返回值里的 `success` 是**给子进程看的信号**：true = 「这份 Cookie 已经被接受，可以关窗口了」。
/// 所以「无事可做」的情况不能回 `success: true` —— 子进程会当成登录成功立刻自关。
/// 这里统一用 `accepted` 字段表达「要不要关窗口」，`success` 只表示「这次回传本身处理成功」。
async fn status_sync(State(state): State<SharedState>, Json(body): Json<Value>) -> Response {
    let event = body.get("event").and_then(|v| v.as_str()).unwrap_or("");
    if event != "cookies_polled" {
        return ok(json!({ "success": true, "accepted": false }));
    }
    let entries = normalize_entries(body.get("cookies").unwrap_or(&Value::Null));
    if !has_login_cookie(&entries) {
        // 还没有登录 Cookie（用户还在登录页上），继续等。
        return ok(json!({ "success": true, "accepted": false }));
    }

    // ★★ 2026-12-12：动作代理窗的回传**绝不能落盘**。
    //
    // 事故现场（本轮线上）：代理窗每 1.5s 回传一次自己的 Cookie，而它在
    // `inject_cookies_via_manager` 里是被过滤后注入的（认证票故意不灌，跨批会烧会话），
    // 于是回传的是「有 sessionid、没有 bd_ticket_guard_*」的降级会话。旧实现把它
    // 校验通过后原样写进 config —— 一份完整登录态就这样被自己的代理窗覆盖没了。
    // 实测：`config.json` 里只剩 `bd_ticket_guard_core_version`，`profile/self` 从
    // sc=0 变成 `sc=8 用户未登录`，点赞 / 弹幕 / 私信全部失效（日志 58 次
    // `accepted=false`、16 次代理窗冷启）。
    //
    // 代理窗只是写操作的页面载体，主会话永远以登录窗（或用户手动录入）落盘的那份为准。
    // 这里直接接受（让代理窗隐藏）但一个字节都不改 config。
    if body.get("action_proxy").and_then(|v| v.as_bool()) == Some(true) {
        return ok(json!({ "success": true, "accepted": true }));
    }

    emit(&state, "pending", "已检测到登录 Cookie，正在校验登录状态", false);

    // ★ 2026-12-06：票必须从**登录窗口原始 entries** 里取，不能从过滤后的 Cookie 头取。
    // `serialize_cookie_header` 现在会丢掉认证票类 Cookie（旧票会作废会话），若这里
    // 还从过滤后的头里取票，`cookie_ticket` 恒为 None → `signer_ready` 永假 →
    // 登录窗口永远收不到 accepted，用户卡在「已登录，正在获取私信签名…」。
    // entries 是本批登录窗口当场采到的票，正是我们想要的「本批」参照物。
    let raw_cookie_for_ticket = serialize_cookie_header_unfiltered(&entries);
    let mut cookie = serialize_cookie_header(&entries);
    if cookie.is_empty() {
        return ok(json!({ "success": true, "accepted": false }));
    }
    // 补齐 HttpOnly 设备 Cookie，否则 query/user 会报「DeviceId 异常」。
    // 同批（sessionid 相同）→ 再把上一份配置里的认证票补回来。
    //
    // ★ 2026-12-12：扫码登录窗自己在两次回传之间也会「掉票」——登录页刷新后
    // CookieManager 读到的票可能先消失再出现；只要 `sessionid` 没变，那些票就是
    // 同一批的，缺了必须补，否则 config 会被降级成「有 sessionid、无票」的会话
    // （`profile/self` 立刻 sc=8）。sessionid 变了则一律不补（跨批票会烧会话）。
    {
        let previous = state.config.read().await.cookie.clone();
        cookie = merge_device_cookies(&cookie, &previous);
        cookie = carry_auth_tickets(&cookie, &previous);
    }
    // ★ 2026-11-19：「须点「一键登录」确认才发正式会话」。
    // 抖音扫码是两步：扫码只授权，弹层里的「<昵称> 一键登录」确认按钮点掉后才
    // 签发 60 天正式会话（sid_guard TTL 5183999、is_dbsc=true）。
    // 只到「扫码授权」那一步时，服务端给的 sid_guard TTL 只有 21600（6 小时）、
    // is_dbsc=false —— 这种临时态 seconds 一到必死（用户「登录一分钟就失效」）。
    // 这里在真正校验之前先拦截临时态：verify 校验成功能过，但 TTL 不对就是没点确认，
    // 不能当成登录成功关窗。ps: dy_relation_signer 的 ticket 也会是旧批（probe 只在
    // 开窗时取一次），所以延时模式直接拒掉，让子进程继续留窗等正式态。
    {
        let is_dbsc_true = entries
            .iter()
            .find(|e| e.name == "is_dbsc")
            .map(|e| e.value == "true")
            .unwrap_or(false);
        let sid_guard = entries
            .iter()
            .find(|e| e.name == "sid_guard")
            .map(|e| e.value.as_str())
            .unwrap_or("");
        let ttl: i64 = sid_guard.split('|').nth(2).unwrap_or("0").trim().parse().unwrap_or(0);
        // 正式态判据：is_dbsc=true，或 TTL 至少 24 小时（60 天会话 ~5183999s）。
        // 临时态（扫码只授权、没点「一键登录」确认）：is_dbsc=false 且 TTL=21600。
        let temporary = !is_dbsc_true && ttl > 0 && ttl < 86_400;
        if temporary {
            eprintln!(
                "[main] 检测到临时态会话（TTL={ttl}s is_dbsc=false），等「一键登录」确认后再接受"
            );
            return ok(json!({
                "success": true,
                "accepted": false,
                "message": "已检测到扫码，等待「一键登录」确认完成…"
            }));
        }
    }

    // ★ 2026-11-19 v2：signer 与 Cookie 票必须同批才接受关窗。
    // 实测（m30032）：正式会话拿到了（is_dbsc=true、TTL 5183999），但整场登录
    // dy_relation_signer 从未写出（旧 probe 只试 40 次≈1 分钟就放弃；用户开窗
    // 10+ 分钟才扫码）→ 写请求（点赞/收藏/关注）无 bd-ticket-guard-* 头 →
    // 服务端回「需要完成滑块验证」并把刚登录的会话踢掉。
    //
    // ★★★ 2026-12-09：这条门槛**不能是「不接受」**，否则会死锁。
    // 实测现象：正式会话已经拿到，但登录窗 entries 里的 Cookie 票
    // （`hash.kNCHh+jj…`）与页面 cryptoSDK 给出的 signer 票（`hash.nSuETzD…`）
    // 不同源 —— 票绑定设备私钥，而 Cookie 可能是从别的 profile 种进来的。
    // 此时 `signer_ready` 永远为假 → status_sync 永远回 accepted:false →
    // 登录窗永远不关（用户看到的「登录页一直刷新」，其中一半就是这个死循环：
    // 注入脚本读不到 HttpOnly 的 sessionid，判定「没登录」，关掉弹层又重开）。
    //
    // 现在改为：**登录态校验通过就接受**。签名不同批就清掉（宁缺勿混），
    // 之后由 `/api/relation_signer/heal` 从动作代理页（同一 profile）自愈补上。
    // 无签名的后果是写请求 403，比「永远登不上、窗口无限刷新」好得多。
    let signer = signer_from_entries(&entries);
    let signer_ticket = signer
        .as_ref()
        .and_then(|v| v.get("ticket"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let cookie_ticket = cookie_ticket_of(&raw_cookie_for_ticket);
    let signer_ready = !signer_ticket.is_empty()
        && cookie_ticket.as_deref().is_some_and(|t| t == signer_ticket);
    if !signer_ready {
        eprintln!(
            "[main] signer 未同批（signer_ticket={} cookie_ticket={}），先接受登录、稍后自愈",
            if signer_ticket.is_empty() { "-" } else { &signer_ticket },
            cookie_ticket.as_deref().unwrap_or("-")
        );
    }
    let profile = profile_from_entries(&entries);

    let client = match DouyinClient::new(cookie.clone()) {
        Ok(c) => c,
        Err(err) => {
            emit(&state, "error", &format!("登录失败：{err}"), false);
            return ok(json!({ "success": false, "accepted": false, "message": err.to_string() }));
        }
    };
    let user = match crate::http::verify_cookie(&client).await {
        Ok(user) => user,
        Err(err) => {
            let message = format!("Cookie 校验失败：{err}");
            emit(&state, "error", &message, false);
            return ok(json!({ "success": false, "accepted": false, "message": message }));
        }
    };

    let sec_uid = crate::format::str_at(&user, "sec_uid").to_string();
    let nickname = crate::format::str_at(&user, "nickname").to_string();
    let avatar = crate::format::first_url(&user.get("avatar_thumb").cloned().unwrap_or(Value::Null));

    let save_err;
    {
        let mut cfg = state.config.write().await;
        cfg.cookie = cookie;
        cfg.current_user_profile = user.clone();
        cfg.current_sec_uid = sec_uid.clone();
        if let Some(profile) = profile {
            // 用网页抓到的资料补全（avatar 等可能比 verify 返回的更全）。
            if let Some(obj) = profile.as_object() {
                if cfg.current_user_profile.get("avatar_thumb").is_none() {
                    if let Some(avatar) = obj.get("avatar_thumb") {
                        cfg.current_user_profile["avatar_thumb"] = avatar.clone();
                    }
                }
            }
        }
        // 关系签名（ticket/ts_sign/ecdh_key）必须和 Cookie 里的登录票同一批。
        // 详见 `reconcile_relation_signer` 的文档注释。
        reconcile_relation_signer(&mut cfg, signer.as_ref());
        let cookie_for_account = cfg.cookie.clone();
        crate::api::upsert_account_pub(&mut cfg, &sec_uid, &nickname, &avatar, &cookie_for_account, true);
        save_err = cfg.save_or_err_text();
    }
    *state.client.write().await = Some(client);

    // ★ 2026-12-13 巡检：以前这里不看落盘结果，磁盘写失败照样回 `accepted:true`
    // 让登录窗自关 —— 用户看到「登录成功」，重启后却是一份没保存的会话。
    // 现在写失败就回 `accepted:false`，让登录窗继续留在页面上（它每 1.5s 回传一次，
    // 下轮回传会重试落盘）。
    if let Some(message) = save_err {
        emit(&state, "error", &message, false);
        return ok(json!({
            "success": false,
            "accepted": false,
            "message": message,
        }));
    }

    // `signer_ready` 指「与 Cookie 同批、可直接用于 ticket-guard 签名」。
    // 不同批时 reconcile 已经把它清掉了，所以这里同时要求 signer 仍然存在。
    let signer_ready = signer_ready && state.config.read().await.relation_signer.is_some();
    let message = if signer_ready {
        format!("登录成功：{nickname}（私信签名已就绪）")
    } else {
        format!("登录成功：{nickname}（私信签名稍后自愈，可先用点赞/浏览）")
    };
    emit(&state, "success", &message, true);

    ok(json!({
        "success": true,
        "accepted": true,
        "message": message,
        "nickname": nickname,
        "sec_uid": sec_uid,
        "relation_signer_ready": signer_ready,
    }))
}

/// `POST /api/cookie/browser_login`：拉起登录子进程。
async fn browser_login(State(state): State<SharedState>, Json(body): Json<Value>) -> Response {
    let timeout = body
        .get("timeout")
        .and_then(|v| v.as_i64())
        .unwrap_or(300)
        .clamp(30, 900);
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => return crate::api::fail(format!("无法定位程序位置：{err}")),
    };
    let port = body
        .get("port")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16)
        .or_else(|| std::env::var("PORT").ok().and_then(|p| p.parse().ok()))
        .unwrap_or(39143);

    // 同一个进程已经在跑就先收掉。
    cancel_child();

    // 用 spawn_tracked：子进程立刻纳入 Job Object，宿主被强杀时内核会连它的
    // WebView2 树一起收掉（否则会留下还在出声的孤儿）。
    let mut cmd = Command::new(&exe);
    cmd.args(["--login", "--port", &port.to_string(), "--timeout", &timeout.to_string()]);
    let child = crate::job_object::spawn_tracked(&mut cmd);
    match child {
        Ok(child) => {
            *LOGIN_CHILD.lock().unwrap() = Some(child);
            // 用户扫码窗：不是动作代理，空闲回收不能碰它。
            ACTION_PROXY_CHILD.store(false, std::sync::atomic::Ordering::SeqCst);
            emit(&state, "pending", "登录窗口已打开，请在窗口中完成抖音登录", false);
            ok(json!({ "success": true, "message": "登录窗口已打开，请在窗口中完成抖音登录" }))
        }
        Err(err) => crate::api::fail(format!("启动登录窗口失败：{err}")),
    }
}

/// `POST /api/cookie/browser_login/cancel`：关闭登录子进程。
async fn browser_login_cancel(State(state): State<SharedState>) -> Response {
    let cancelled = cancel_child();
    emit(&state, "cancelled", "登录已取消", false);
    ok(json!({
        "success": cancelled,
        "message": if cancelled { "已取消登录" } else { "没有正在进行的登录窗口" },
    }))
}

fn cancel_child() -> bool {
    let child = LOGIN_CHILD.lock().unwrap().take();
    // 子进程已经拿走/杀掉，代理标志位同步清掉，避免 `is_action_proxy_child` 读到脏状态。
    ACTION_PROXY_CHILD.store(false, std::sync::atomic::Ordering::SeqCst);
    match child {
        Some(mut child) => {
            let _ = child.kill();
            let _ = child.wait();
            true
        }
        None => false,
    }
}

/// 退出前的收尾：把 `--login` 子进程（含它自己那棵 WebView2 进程树）确定性地杀掉。
///
/// 为什么必须有这一步（实测事故）：主窗口关闭后，`main` 只是刷新落盘就返回，
/// 那个常驻的「动作代理」子进程谁也没杀 —— 它持有自己的 WebView2，
/// 里面若还在播媒体就会**继续出声**。用户听到的是「关了窗口声音还在响」，
/// 若是新旧实例叠加，还会听成「两个重复的声音 + 回声」。
///
/// 注意：进程死后系统会回收它持有的音频会话，所以只要这里 kill 成功，
/// 就不会再有残留声源；不需要再去前端 mute 什么。
pub fn shutdown_children() {
    if cancel_child() {
        eprintln!("[login] 退出前已终止登录/代理子进程");
    }
}

/// `GET /api/cookie/login_ready`：给设置页面的「私信签名是否就绪」提示用。
async fn login_ready(State(state): State<SharedState>) -> Response {
    let cfg = state.config.read().await;
    let signer = crate::im::resolve_signer(&cfg);
    let profile = cfg.current_user_profile.clone();
    let ready = signer.is_some();
    let uid = crate::format::str_at(&profile, "uid").to_string();
    // 这里只判断「有没有 Cookie 字符串」，不等于「Cookie 还有效」。
    // 之前 `logged_in=true` 但 `/api/verify_cookie` 返回 `valid:false`，前端会以为已登录
    // 而隐藏「去登录」按钮；现在多带一个 `cookie_set` 让前端可以区分。
    let cookie_set = !cfg.cookie.trim().is_empty();
    ok(json!({
        "success": true,
        "logged_in": cookie_set,
        "cookie_set": cookie_set,
        "relation_signer_ready": ready,
        "uid": uid,
        "nickname": crate::format::str_at(&profile, "nickname"),
    }))
}

/// `POST /api/open_verify_browser`：拉起滑块验证子进程（独立窗口）。
///
/// 收藏/喜欢/搜索等接口返回 `need_verify` 时，前端 `requestVerifyRecovery` 会调这里。
/// 验证窗口用独立 WebView2 数据目录、灌入当前 Cookie，用户拖完滑块后窗口里的
/// `document.cookie` 会变化，子进程轮询回传 `POST /api/verify_browser/status_sync`。
async fn open_verify_browser(State(state): State<SharedState>, Json(body): Json<Value>) -> Response {
    let target_url = body
        .get("target_url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .unwrap_or_else(|| "https://www.douyin.com/".to_string());
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => return crate::api::fail(format!("无法定位程序位置：{err}")),
    };
    let port = body
        .get("port")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16)
        .or_else(|| std::env::var("PORT").ok().and_then(|p| p.parse().ok()))
        .unwrap_or(39143);

    // 同一个验证窗口已经在跑就先收掉，避免堆窗口。
    cancel_verify_child();

    let mut cmd = Command::new(&exe);
    cmd.args([
        "--verify",
        "--port",
        &port.to_string(),
        "--url",
        &target_url,
        "--timeout",
        "1800",
    ]);
    let child = crate::job_object::spawn_tracked(&mut cmd);
    match child {
        Ok(child) => {
            *VERIFY_CHILD.lock().unwrap() = Some(child);
            emit(&state, "pending", "验证窗口已打开，请完成滑块验证后关闭窗口", false);
            ok(json!({
                "success": true,
                "message": "已打开验证窗口，请完成滑块验证",
                "open_url": target_url,
            }))
        }
        Err(err) => crate::api::fail(format!("启动验证窗口失败：{err}")),
    }
}

/// `POST /api/verify_browser/status_sync`：验证子进程回传 Cookie（滑块验证成功会改写 Cookie）。
async fn verify_status_sync(State(state): State<SharedState>, Json(body): Json<Value>) -> Response {
    let event = body.get("event").and_then(|v| v.as_str()).unwrap_or("");
    if event != "cookies_polled" {
        return ok(json!({ "success": true }));
    }
    let entries = normalize_entries(body.get("cookies").unwrap_or(&Value::Null));
    if entries.is_empty() {
        return ok(json!({ "success": true }));
    }

    let mut cookie = serialize_cookie_header(&entries);
    if cookie.is_empty() {
        return ok(json!({ "success": true }));
    }
    {
        let previous = state.config.read().await.cookie.clone();
        cookie = merge_device_cookies(&cookie, &previous);
        // ★ 2026-12-12：验证窗是独立 profile，它回传的 Cookie 同样可能缺认证票
        // （注入时被过滤）。同批（sessionid 相同）必须补齐，否则会把主会话降级成
        // 「有 sessionid、无票」，滑块过完反而变成「未登录」。
        cookie = carry_auth_tickets(&cookie, &previous);
    }

    let client = match DouyinClient::new(cookie.clone()) {
        Ok(c) => c,
        Err(err) => {
            emit(&state, "error", &format!("验证后 Cookie 无效：{err}"), false);
            return ok(json!({ "success": false, "message": err.to_string() }));
        }
    };

    // 验证成功与否用 check_cookie 判定（能区分「未登录 / 要验证 / 被风控」）；
    // 失败也照样落盘（可能是部分更新）。
    let state_kind = crate::http::check_cookie(&client).await;
    let user = match &state_kind {
        crate::http::CookieState::Valid(u) => Some(u.clone()),
        _ => None,
    };
    let mut cfg = state.config.write().await;
    cfg.cookie = cookie;
    // ★ 2026-12-09：滑块验证回传同样换了一批票，必须校正关系签名。
    //
    // 这里漏了这一步就是「登录了，点赞返回 403」的实际成因：验证窗把新会话写进
    // `cfg.cookie`，`relation_signer` 却原封不动留着上一批（实测：Cookie 票是
    // 04:26 签发的 `hash.kNCHh+jj…`，signer 票还是 11-29 的 `hash.nSuETzDONX…`）。
    // 之后任何走 Rust HTTP 的写请求（私信 send/history）都会用新票配旧 ts_sign /
    // 旧 ecdh_key 混签，被服务端判伪造并作废这个刚拿到的 60 天会话。
    //
    // 验证窗回传的 `entries` 里通常带 `dy_relation_signer`（探针脚本在页面里写的），
    // 能同批就用它；拿不到就清空，绝不混签。
    let fresh_signer = signer_from_entries(&entries);
    reconcile_relation_signer(&mut cfg, fresh_signer.as_ref());
    if let Some(user) = user.as_ref() {
        cfg.current_user_profile = user.clone();
        let sec_uid = crate::format::str_at(user, "sec_uid").to_string();
        let nickname = crate::format::str_at(user, "nickname").to_string();
        let avatar = crate::format::first_url(
            &user.get("avatar_thumb").cloned().unwrap_or(Value::Null),
        );
        if !sec_uid.is_empty() {
            cfg.current_sec_uid = sec_uid.clone();
            let cookie_for_account = cfg.cookie.clone();
            crate::api::upsert_account_pub(
                &mut cfg,
                &sec_uid,
                &nickname,
                &avatar,
                &cookie_for_account,
                true,
            );
        }
    }
    // ★ 2026-12-13 巡检：落盘失败时不能回 `accepted:true`（验证子进程会关窗，
    // 而新会话根本没写进磁盘）。让验证窗继续留着，下次回传重试。
    let save_err = cfg.save_or_err_text();
    drop(cfg);

    if let Some(message) = save_err {
        emit(&state, "error", &message, false);
        return ok(json!({
            "success": false,
            "accepted": false,
            "keep_waiting": true,
            "message": message,
        }));
    }

    if user.is_some() {
        *state.client.write().await = Some(client);
        emit(&state, "success", "验证完成，Cookie 已更新", true);
        // `accepted` 是验证子进程判断「可以关窗」的唯一信号 —— 见 login.rs
        // `handle_verify_result`。以前这里只回 `success`，而 `success` 只表示
        // 「这次回传处理成功」，于是子进程永远不知道该关窗，窗口一直挂在桌面上。
        ok(json!({
            "success": true,
            "accepted": true,
            "message": "验证完成，Cookie 已更新",
        }))
    } else {
        let message = state_kind.message();
        // 只有「确实还需要用户继续操作」才回 accepted=false 继续等；
        // 被风控拦截 / 其它失败要让子进程关窗，否则用户会对着一个永远不会成功的
        // 窗口干等 30 分钟。
        let retry_worth = matches!(
            state_kind,
            crate::http::CookieState::NeedVerify | crate::http::CookieState::NotLoggedIn
        );
        emit(&state, "pending", &message, false);
        ok(json!({
            "success": true,
            "accepted": false,
            "message": message,
            "need_verify": matches!(state_kind, crate::http::CookieState::NeedVerify),
            "need_login": matches!(state_kind, crate::http::CookieState::NotLoggedIn),
            "blocked": matches!(state_kind, crate::http::CookieState::Blocked(_)),
            // 不主动中止时子进程继续轮询；告诉它「还有没有意义」。
            "keep_waiting": retry_worth,
        }))
    }
}

/// `POST /api/verify_browser/close`：用户点「已完成验证」后收掉验证窗口。
///
/// 不关的话窗口会一直停在桌面上（子进程最多挂 30 分钟），用户以为还卡着。
async fn close_verify_browser() -> Response {
    let closed = cancel_verify_child();
    ok(json!({ "success": true, "closed": closed }))
}

fn cancel_verify_child() -> bool {
    let child = VERIFY_CHILD.lock().unwrap().take();
    match child {
        Some(mut child) => {
            let _ = child.kill();
            let _ = child.wait();
            true
        }
        None => false,
    }
}

/// 确保「动作代理登录窗」在跑；不在就拉起一个（种当前 Cookie + CookieManager 注入
/// HttpOnly 会话 + BD_LOGIN_ACTION_PROXY=1 常驻）。返回窗口 PID（做不了就 None）。
///
/// 供 `/api/action_via_page` 等页面代理路由在代理窗缺失时自动恢复用；调用前必须先
/// `cancel_login_child` 清掉老登录窗，避免多窗并存。
pub fn spawn_action_proxy(timeout_secs: u64) -> Option<u32> {
    let exe = std::env::current_exe().ok()?;
    let port = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(39143);
    let mut cmd = Command::new(&exe);
    cmd.args(["--login", "--port", &port.to_string(), "--timeout", &timeout_secs.to_string()])
        .env("BD_LOGIN_ACTION_PROXY", "1")
        .env("BD_LOGIN_DEBUG_PORT", "9233")
        .env_remove("BD_LOGIN_NO_SEED");
    // 同上：常驻代理窗是最容易在宿主崩溃后变成孤儿的一类子进程。
    let child = crate::job_object::spawn_tracked(&mut cmd).ok()?;
    let pid = child.id();
    *LOGIN_CHILD.lock().unwrap() = Some(child);
    ACTION_PROXY_CHILD.store(true, std::sync::atomic::Ordering::SeqCst);
    Some(pid)
}

pub(crate) fn cancel_login_child() -> bool {
    cancel_child()
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/cookie/browser_login", post(browser_login))
        .route("/api/cookie/browser_login/cancel", post(browser_login_cancel))
        .route("/api/cookie/browser_login/status_sync", post(status_sync))
        .route("/api/cookie/login_ready", axum::routing::get(login_ready))
        .route("/api/open_verify_browser", post(open_verify_browser))
        .route("/api/verify_browser/close", post(close_verify_browser))
        .route("/api/verify_browser/status_sync", post(verify_status_sync))
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 回归锁（2026-12-06）：认证票绝不能跨批续传。
    ///
    /// 事故：`bd_ticket_guard_server_data` 曾列在 `HTTP_ONLY_DEVICE_COOKIES` 里，
    /// 于是新会话登录时补进来的是 2026-11-29 的旧票（`hash.HeANUL…`），而新会话
    /// 由 2026-12-06 22:14 签发、页面 cryptoSDK 给的是 `hash.zoaRt6aj…`。旧票配新
    /// 会话被判重放，60 天会话两分钟内作废（`profile/self` → `status_code=8`）。
    #[test]
    fn auth_ticket_cookies_are_never_carried_over() {
        for name in [
            "bd_ticket_guard_server_data",
            "bd_ticket_guard_ticket",
            "bd_ticket_guard_tssign",
            "bd_ticket_guard_pubKey",
            "bd_ticket_guard_core_version",
            "bd-ticket-guard-request-tlb-group",
            "_bd_ticket_crypt_cookie",
            "bd-web-sign-page-guard",
            "bd-web-sign-share",
        ] {
            assert!(is_auth_ticket_cookie(name), "应判为认证票：{name}");
        }
        for name in ["ttwid", "odin_tt", "UIFID", "webid", "msToken", "sid_guard", "sessionid"] {
            assert!(!is_auth_ticket_cookie(name), "不应判为认证票：{name}");
        }
    }

    /// 续传时认证票必须被丢掉，设备类 Cookie 仍要补上。
    #[test]
    fn merge_skips_auth_tickets_but_keeps_device_cookies() {
        let previous = "ttwid=NEW_TTWID; odin_tt=NEW_ODIN; UIFID=NEW_UIFID; \
                        bd_ticket_guard_server_data=STALE_B64; bd_ticket_guard_ticket=STALE_TICKET";
        let fresh = "sessionid=NEW_SESSION; sid_guard=NEW_GUARD";
        let merged = merge_device_cookies(fresh, previous);
        assert!(merged.contains("sessionid=NEW_SESSION"), "{merged}");
        assert!(merged.contains("ttwid=NEW_TTWID"), "{merged}");
        assert!(merged.contains("odin_tt=NEW_ODIN"), "{merged}");
        assert!(merged.contains("UIFID=NEW_UIFID"), "{merged}");
        assert!(!merged.contains("STALE_B64"), "旧认证票不得续传：{merged}");
        assert!(!merged.contains("STALE_TICKET"), "旧认证票不得续传：{merged}");
    }

    /// ★ 2026-12-07：本批采到的认证票**必须原样发出去**。
    ///
    /// 这里曾经断言「认证票必须丢弃」，那个断言本身就是缺陷：`serialize_cookie_header`
    /// 的入参是登录窗口当场采到的条目，票与 `sessionid` 同批，丢了就变成
    /// 「有 sessionid 无票」——服务端对每个请求回 `status_code=8 用户未登录`。
    #[test]
    fn serialize_keeps_auth_tickets_from_this_batch() {
        let entries = vec![
            CookieEntry {
                name: "sessionid".into(),
                value: "S".into(),
                domain: ".douyin.com".into(),
            },
            CookieEntry {
                name: "bd_ticket_guard_server_data".into(),
                value: "FRESH".into(),
                domain: ".douyin.com".into(),
            },
            CookieEntry {
                name: "d_ticket".into(),
                value: "DT".into(),
                domain: ".douyin.com".into(),
            },
            CookieEntry {
                name: "ttwid".into(),
                value: "T".into(),
                domain: ".douyin.com".into(),
            },
            CookieEntry {
                name: "dy_relation_signer".into(),
                value: "{}".into(),
                domain: ".douyin.com".into(),
            },
        ];
        let header = serialize_cookie_header(&entries);
        assert!(header.contains("sessionid=S"), "{header}");
        assert!(header.contains("ttwid=T"), "{header}");
        assert!(header.contains("bd_ticket_guard_server_data=FRESH"), "本批票必须发出：{header}");
        assert!(header.contains("d_ticket=DT"), "d_ticket 是登录凭证，必须发出：{header}");
        assert!(!header.contains("dy_relation_signer"), "自定义 Cookie 必须丢弃：{header}");
    }

    /// `d_ticket` 是登录凭证，不是批次票 —— 把它当旧票丢掉会让登录态失效。
    #[test]
    fn d_ticket_is_not_a_batch_ticket() {
        assert!(!is_auth_ticket_cookie("d_ticket"), "d_ticket 属登录凭证，不得判为旧票");
        assert!(!is_auth_ticket_cookie("passport_auth_status"));
        assert!(!is_auth_ticket_cookie("passport_auth_status_ss"));
    }

    // ── reconcile_relation_signer 回归 ────────────────────────────────
    //
    // 这一组测试锁住「登录了，点赞返回 403 / 会话立刻失效」的根因：
    // 新 Cookie 配旧 relation_signer 时，绝不能让两者同时留下。

    fn cfg_with(cookie: &str, signer_ticket: Option<&str>) -> crate::config::Config {
        let mut cfg = crate::config::Config::default();
        cfg.cookie = cookie.to_string();
        cfg.relation_signer = signer_ticket
            .map(|t| serde_json::json!({ "ticket": t, "ts_sign": "OLD_TS" }));
        cfg
    }

    /// 票换了、本轮也没采到同批签名 → 必须清空，而不是留着旧签名。
    /// 旧签名留着就会被 `http.rs` 拿去签新会话，服务端判伪造并作废会话。
    #[test]
    fn stale_signer_is_dropped_when_no_fresh_batch() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=NEW_TICKET", Some("OLD_TICKET"));
        reconcile_relation_signer(&mut cfg, None);
        assert!(
            cfg.relation_signer.is_none(),
            "Cookie 票与 signer 票不同批时必须清空，实际：{:?}",
            cfg.relation_signer
        );
    }

    /// 票换了、本轮采到同批签名 → 换成新的。
    #[test]
    fn stale_signer_is_replaced_by_fresh_same_batch() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=NEW_TICKET", Some("OLD_TICKET"));
        let fresh = serde_json::json!({ "ticket": "NEW_TICKET", "ts_sign": "NEW_TS" });
        reconcile_relation_signer(&mut cfg, Some(&fresh));
        let got = cfg.relation_signer.expect("应换成新签名");
        assert_eq!(got.get("ts_sign").and_then(|v| v.as_str()), Some("NEW_TS"));
    }

    /// 本轮采到的签名与 Cookie 不同批 → 不可信，仍然要清空。
    #[test]
    fn fresh_but_mismatched_signer_is_rejected() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=NEW_TICKET", Some("OLD_TICKET"));
        let fresh = serde_json::json!({ "ticket": "THIRD_TICKET", "ts_sign": "X" });
        reconcile_relation_signer(&mut cfg, Some(&fresh));
        assert!(cfg.relation_signer.is_none(), "不同批的新签名也不可信");
    }

    /// 票本来就同批 → 保留（本轮没有更新时不能误清）。
    #[test]
    fn matching_signer_is_kept() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=SAME", Some("SAME"));
        reconcile_relation_signer(&mut cfg, None);
        assert!(cfg.relation_signer.is_some(), "同批签名不该被清掉");
    }

    /// Cookie 里没有票（老结构）→ 无从比对，沿用本轮采到的签名。
    #[test]
    fn signer_adopted_when_cookie_has_no_ticket() {
        let mut cfg = cfg_with("sessionid=abc", None);
        let fresh = serde_json::json!({ "ticket": "ANY", "ts_sign": "T" });
        reconcile_relation_signer(&mut cfg, Some(&fresh));
        assert!(cfg.relation_signer.is_some());
    }

    // ── carry_auth_tickets：代理窗回传不得把会话降级 ────────────────────
    //
    // 回归锁（2026-12-12 线上事故）：代理窗注入时过滤掉认证票，回传的 Cookie
    // 只有 sessionid 没有票；旧实现直接落盘覆盖 config，登录态被降级为
    // `profile/self → sc=8 用户未登录`，点赞/弹幕/私信全部失效。

    #[test]
    fn same_session_backfills_missing_auth_tickets() {
        let previous = "sessionid=S1; bd_ticket_guard_ticket=hash.T1; bd_ticket_guard_tssign=ts.2.T1; ttwid=T";
        let incoming = "sessionid=S1; uid_tt=U";
        let merged = carry_auth_tickets(incoming, previous);
        assert!(merged.contains("bd_ticket_guard_ticket=hash.T1"), "同批票必须补回：{merged}");
        assert!(merged.contains("bd_ticket_guard_tssign=ts.2.T1"), "同批票必须补回：{merged}");
        assert!(merged.contains("sessionid=S1"));
        assert!(!merged.contains("ttwid=T"), "只补认证票，设备 Cookie 归 merge_device_cookies：{merged}");
    }

    #[test]
    fn different_session_never_backfills_auth_tickets() {
        let previous = "sessionid=OLD; bd_ticket_guard_ticket=hash.OLD";
        let incoming = "sessionid=NEW; uid_tt=U";
        let merged = carry_auth_tickets(incoming, previous);
        assert_eq!(merged, incoming, "换批后旧票绝不续传（会被判重放并烧会话）");
    }

    #[test]
    fn incoming_ticket_is_not_overwritten() {
        let previous = "sessionid=S1; bd_ticket_guard_ticket=hash.OLD";
        let incoming = "sessionid=S1; bd_ticket_guard_ticket=hash.NEW";
        let merged = carry_auth_tickets(incoming, previous);
        assert_eq!(merged, incoming, "本轮已带票时不覆盖");
    }

    // ── 换 Cookie 的旁路（2026-12-09 线上错配事故的回归锁） ──────────────

    /// 把 signer JSON 按网页版格式塞进 Cookie 串（urlencode(b64(JSON))）。
    fn signer_cookie_value(value: &Value) -> String {
        use base64::Engine;
        let json = value.to_string();
        let b64 = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
        urlencoding::encode(&b64).into_owned()
    }

    /// 手动录入 / 添加账号 / 切换账号都把整串 Cookie 交给 `signer_from_cookie_string`。
    /// 粘贴内容自带 `dy_relation_signer` 时必须能解出来 —— 否则这些路径只能清空
    /// 签名，用户明明贴了一份完整 Cookie 却仍然 403。
    #[test]
    fn signer_can_be_parsed_from_raw_cookie_string() {
        let signer = serde_json::json!({
            "ticket": "T1", "ts_sign": "TS1", "public_key": "PK",
            "ecdh_key": "EK", "uid": "UID",
        });
        let cookie = format!(
            "sessionid=abc; dy_relation_signer={}; ttwid=T",
            signer_cookie_value(&signer)
        );
        let got = signer_from_cookie_string(&cookie).expect("应能从整串 Cookie 解出签名");
        assert_eq!(got.get("ticket").and_then(|v| v.as_str()), Some("T1"));
    }

    /// 没有 `dy_relation_signer` 时返回 None（由 reconcile 决定清不清）。
    #[test]
    fn absent_signer_cookie_yields_none() {
        assert!(signer_from_cookie_string("sessionid=abc; ttwid=T").is_none());
    }

    /// `signer_matches_cookie`：同批 true、不同批 false、Cookie 无票视为无需修复。
    #[test]
    fn signer_matches_cookie_compares_decoded_ticket() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=SAME", Some("SAME"));
        assert!(signer_matches_cookie(&cfg));

        cfg.relation_signer = Some(serde_json::json!({ "ticket": "OTHER" }));
        assert!(!signer_matches_cookie(&cfg));

        cfg.cookie = "sessionid=abc".to_string();
        assert!(signer_matches_cookie(&cfg), "没有可比票时不应报待修");
    }

    /// URL 编码形态的 `bd_ticket_guard_ticket` 要与 signer 的原始票判为同批。
    /// （线上 Cookie 里 `+` `/` `=` 全是编码形态，直接字符串比较会永远不等。）
    #[test]
    fn encoded_cookie_ticket_matches_raw_signer_ticket() {
        let mut cfg = cfg_with("bd_ticket_guard_ticket=hash.a%2Bb%2Fc%3D", Some("hash.a+b/c="));
        assert!(
            signer_matches_cookie(&cfg),
            "解码后同批必须判为同批，否则会误清签名"
        );
    }
}
