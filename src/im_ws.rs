//! 抖音私信长连接（frontier-im WebSocket）。
//!
//! 与 Python 版 `src/web/im_listener.py` 对齐：连接
//! `wss://frontier-im.douyin.com/ws/v2`，接收二进制 protobuf 推送帧，
//! 解析出私信后通过 Socket.IO 广播给前端。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::api::SharedState;
use crate::im;
use crate::im_proto::{self, Fields};

const IM_WSS: &str = "wss://frontier-im.douyin.com/ws/v2";
const APP_KEY: &str = "e1bd35ec9db7b8d846de66ed140b1ad9";
const FP_ID: &str = "9";
const ACCESS_SALT: &str = "f8a69f1719916z";
const RECONNECT_BASE_SECONDS: u64 = 5;
const RECONNECT_MAX_SECONDS: u64 = 60;

/// 私信通道当前状态，供 Socket.IO 握手时同步给前端。
#[derive(Default, Clone)]
pub struct ImStatus {
    pub connected: bool,
    pub message: String,
    /// 当前账号自己的数字 uid。前端用它兜底过滤「我发的消息」，
    /// 空串表示尚未解析出来。
    pub self_uid: String,
}

/// 私信处理任务是否已经启动（避免重复 spawn）。
pub static STARTED: AtomicBool = AtomicBool::new(false);

fn cookie_value(cookie: &str, key: &str) -> Option<String> {
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn session_token(cookie: &str) -> Option<String> {
    cookie_value(cookie, "sessionid")
        .filter(|v| !v.is_empty())
        .or_else(|| cookie_value(cookie, "sessionid_ss").filter(|v| !v.is_empty()))
}

fn access_key(device_id: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("{FP_ID}{APP_KEY}{device_id}{ACCESS_SALT}").as_bytes());
    format!("{:x}", hasher.finalize())
}

async fn set_status(state: &SharedState, connected: bool, message: impl Into<String>) {
    let message = message.into();
    if let Ok(mut status) = state.im_status.lock() {
        status.connected = connected;
        status.message = message.clone();
    }
    state.hub.emit(
        "im_status",
        json!({ "connected": connected, "message": message }),
    );
}

/// 解析推送帧（字段：1=seq_id、2=log_id、3=service、4=method、6=payload_encoding、
/// 7=payload_type、8=payload）。
fn parse_push_frame(data: &[u8]) -> Option<im_proto::ImResponse> {
    let fields = Fields::parse(data);
    let payload_type = fields.first_string(7);
    let payload = fields.first_bytes(8);
    if payload.is_empty() || payload_type != "pb" {
        return None;
    }
    Some(im_proto::parse_response(payload))
}

/// 这条消息是不是「我自己」发的。
///
/// 抖音多端同步会把自己在手机/网页端发出的私信也推进这条长连接——它是同步事件，
/// 不是「好友来信」。以前不过滤，于是用户在自己手机上回一句话，桌面端就弹一张
/// 「好友私信」通知（用户原话：「我自己在其他设备的信息他既然给我谈好友信息通知」）。
fn is_from_self(message: &im_proto::ImMessage, self_uid: &str) -> bool {
    let self_uid = self_uid.trim();
    if self_uid.is_empty() {
        // 拿不到自己的 uid 时不敢乱丢消息，宁可退化成旧行为（前端还有一道防御）。
        return false;
    }
    message.sender.trim() == self_uid
}

fn emit_message(state: &SharedState, message: &im_proto::ImMessage, self_uid: &str) {
    if is_from_self(message, self_uid) {
        // 诊断：BD_IM_TRACE=1 时记录「被当成自己消息丢掉」的条目，用于确认过滤真的生效。
        if std::env::var("BD_IM_TRACE").as_deref() == Ok("1") {
            eprintln!(
                "[im-trace] filtered self message sender={} content_len={}",
                message.sender,
                message.content.chars().count()
            );
        }
        return;
    }
    let content = im::normalize_content(&message.content);
    if content.is_empty() {
        return;
    }
    state.hub.emit(
        "im_message",
        json!({
            "conversation_id": message.conversation_id,
            // 字符串输出，与 `im::get_history` 一致：7.41e18 超过 2^53，
            // 数字形态过一趟前端 JS 就丢精度（见 `im.rs::u64_field`）。
            "conversation_short_id": message.conversation_short_id.to_string(),
            "conversation_type": message.conversation_type,
            "server_message_id": message.server_message_id,
            "index_in_conversation": message.index_in_conversation,
            "sender_uid": message.sender,
            "content": content,
            "raw_content": message.content,
            "created_at": message.create_time,
        }),
    );
}

/// 解析「当前登录账号」的数字 uid，用于过滤自己发出的消息。
///
/// 顺序：① 问一次 `/user/profile/self/`（唯一可信的当前账号来源）；
/// ② 失败时回退 `relation_signer.uid`；③ 都拿不到就返回空串，调用方退化为不过滤。
/// 从 `/user/profile/self/` 的 user 对象里取数字 uid。
///
/// 字段名两种都要认：原始接口用 `uid`，`/api/verify_cookie` 对外重命名成 `user_id`。
/// 只认一个的话，名字一变就静默拿到空串、进而回退到过期的 `relation_signer.uid`，
/// 表现为「自己发的消息仍然弹通知」——这正是本次 bug 的成因之一。
fn uid_of_profile(user: &serde_json::Value) -> String {
    for key in ["uid", "user_id", "userId"] {
        let Some(value) = user.get(key) else { continue };
        let text = match value {
            serde_json::Value::String(s) => s.trim().to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if !text.is_empty() && text != "0" {
            return text;
        }
    }
    String::new()
}

async fn resolve_self_uid(state: &SharedState) -> String {
    let Some(client) = state.client().await else {
        return String::new();
    };
    match crate::http::verify_cookie(&client).await {
        Ok(user) => {
            let uid = uid_of_profile(&user);
            if !uid.is_empty() {
                return uid;
            }
            eprintln!("[im] 账号信息里没有 uid 字段，回退 relation_signer.uid");
        }
        Err(err) => {
            eprintln!("[im] 查询当前账号 uid 失败（{err}），改用本地缓存的登录资料");
        }
    }
    // 回退顺序很关键：`relation_signer.uid` 是登录那一刻写进 Cookie 的值，之后
    // 不再刷新，换过账号就会停在旧值上。而 `current_user_profile` 是每次
    // verify 成功都会覆盖的，即使这次网络查询失败它也还是最近一次真实登录的账号。
    // 所以先信 profile，再退到 signer —— 反过来会把好不容易纠正的 uid 又写回旧值。
    let cfg = state.config.read().await;
    let cached = crate::im::current_uid_of(&cfg);
    if !cached.is_empty() {
        return cached;
    }
    crate::im::RelationSigner::uid_of(cfg.relation_signer.as_ref())
}

async fn connect_once(state: SharedState) -> anyhow::Result<()> {
    let Some(client) = state.client().await else {
        anyhow::bail!("Cookie 未配置");
    };
    let Some(token) = session_token(&client.cookie) else {
        set_status(&state, false, "Cookie 缺少 sessionid，私信接收未启动").await;
        anyhow::bail!("Cookie 缺少 sessionid");
    };
    // 先补齐 device 相关 Cookie：登录窗口读不到 HttpOnly 的 ttwid。
    let primed = im::prime_device_cookies(&client.cookie).await;
    let client = if primed != client.cookie {
        {
            let mut cfg = state.config.write().await;
            cfg.cookie = primed.clone();
            // ★ 2026-12-09：这是全仓库第三个会改写 `cfg.cookie` 的地方。补的是
            // `ttwid`/`odin_tt` 一类**设备** Cookie，认证票批次不变，所以这里正常
            // 什么也不会改。但「每个 cookie 写入点都回来对账」这条不变量必须守住 ——
            // 一旦 `prime_device_cookies` 哪天连票据一起换了，这里就是下一处
            // 「旧签名给新会话背书」的来源。宁可多调一次。
            crate::login_api::reconcile_relation_signer(&mut cfg, None);
            // 补的是设备 Cookie，落盘失败不影响本次私信链路，但要有日志。
            cfg.save_best_effort();
        }
        // 补齐 Cookie 后重建客户端：signer 必须一起带过去。
        // 这里原来直接丢掉 relation_signer，导致补 cookie 之后 privmsgs 签名材料全空，
        // 连「自己的 uid」都取不到（多端同步消息过滤会静默失效）。
        let signer = state.config.read().await.relation_signer.clone();
        match crate::http::DouyinClient::new(primed) {
            Ok(fresh) => {
                *state.client.write().await = Some(fresh.with_relation_signer(signer));
                match state.client().await {
                    Some(c) => c,
                    None => anyhow::bail!("Cookie 未配置"),
                }
            }
            Err(err) => {
                set_status(&state, false, &format!("补齐设备 Cookie 失败：{err}")).await;
                anyhow::bail!("补齐设备 Cookie 失败");
            }
        }
    } else {
        client
    };

    let Some(device_id) = im::device_id(&client).await else {
        set_status(&state, false, "无法获取 device_id").await;
        anyhow::bail!("无法获取 device_id");
    };

    let params = format!(
        "aid=6383&device_platform=douyin_pc&fpid={FP_ID}&device_id={device_id}\
         &token={token}&access_key={}",
        access_key(&device_id)
    );
    let url = format!("{IM_WSS}?{params}");

    let mut request = url.clone().into_client_request()?;
    {
        let headers = request.headers_mut();
        headers.insert("Pragma", "no-cache".parse()?);
        headers.insert("Cache-Control", "no-cache".parse()?);
        headers.insert("Accept-Language", "zh-CN,zh;q=0.9".parse()?);
        // 抖音服务端只会回选 pbbp2；tungstenite 按整条 header 值比对候选协议，
        // 传多值时会把整串当成一个协议名导致 "Server sent an invalid subprotocol"。
        headers.insert("Sec-WebSocket-Protocol", "pbbp2".parse()?);
        headers.insert(
            "Sec-WebSocket-Extensions",
            "permessage-deflate; client_max_window_bits".parse()?,
        );
        headers.insert("User-Agent", crate::http::UA.parse()?);
        headers.insert("Cookie", client.cookie.parse()?);
        headers.insert("Origin", "https://www.douyin.com".parse()?);
    }

    let (mut socket, _response) = tokio_tungstenite::connect_async(request).await?;
    set_status(&state, true, "私信接收已连接").await;

    // 自己的 uid：用来丢弃多端同步推回来的「我发的消息」。
    //
    // ★ 必须优先取「当前 Cookie 真正对应的账号」，不能只信 config 里的
    // `relation_signer.uid`：那个值是登录时写下的，换号/重新扫码后不会跟着变，
    // 于是 self_uid 会停留在旧账号上，与自己当前账号的 uid 永不相等 —— 自己发的
    // 消息就全被当成好友来信推成「好友私信」通知（实测：signer.uid=4254423470322595
    // 而当前账号 user_id=1091189360050631）。
    // 只有查不到账号信息时才回退到 signer.uid，再不行就留空（退化为不过滤）。
    let self_uid = resolve_self_uid(&state).await;
    if self_uid.is_empty() {
        eprintln!("[im] 未能解析自己的 uid，多端同步消息将无法过滤");
    } else if let Ok(mut status) = state.im_status.lock() {
        status.self_uid = self_uid.clone();
    }

    loop {
        let frame = match tokio::time::timeout(Duration::from_secs(35), socket.next()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => {
                // 超时发 ping 保活。
                socket.send(Message::Ping(Vec::new().into())).await?;
                continue;
            }
        };

        match frame? {
            Message::Binary(data) => {
                if let Some(response) = parse_push_frame(&data) {
                    for message in &response.messages {
                        emit_message(&state, message, &self_uid);
                    }
                    if let Some(message) = response.ack_message.as_ref() {
                        emit_message(&state, message, &self_uid);
                    }
                }
            }
            Message::Text(text) => {
                if let Ok(raw) = base64_decode(&text) {
                    if let Some(response) = parse_push_frame(&raw) {
                        for message in &response.messages {
                            emit_message(&state, message, &self_uid);
                        }
                        if let Some(message) = response.ack_message.as_ref() {
                            emit_message(&state, message, &self_uid);
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    anyhow::bail!("连接已关闭")
}

fn base64_decode(text: &str) -> anyhow::Result<Vec<u8>> {
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.decode(text.trim())?)
}

/// 启动后台私信监听任务（含指数退避重连）。
pub fn start(state: SharedState) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        // 与 Python 版一致，延迟几秒等客户端就绪。
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut delay = RECONNECT_BASE_SECONDS;
        loop {
            match connect_once(state.clone()).await {
                Ok(()) => {
                    delay = RECONNECT_BASE_SECONDS;
                }
                Err(err) => {
                    let message = err.to_string();
                    if message.contains("sessionid") {
                        // Cookie 不完整时不必高频重试。
                        delay = RECONNECT_MAX_SECONDS;
                    }
                    set_status(&state, false, format!("私信接收未连接：{message}")).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(RECONNECT_MAX_SECONDS);
        }
    });
}

/// 供测试与调试：把状态转成 JSON。
pub fn status_json(state: &SharedState) -> Value {
    let status = state.im_status.lock().map(|s| s.clone()).unwrap_or_default();
    json!({
        "connected": status.connected,
        "message": status.message,
        "self_uid": status.self_uid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_from(sender: &str, content: &str) -> im_proto::ImMessage {
        im_proto::ImMessage {
            sender: sender.to_string(),
            content: content.to_string(),
            ..Default::default()
        }
    }

    /// 自己发的消息（多端同步推回来的）必须被判定为「自己的」。
    #[test]
    fn self_sender_is_detected() {
        let msg = message_from("4254423470322595", "我自己在手机上回的话");
        assert!(is_from_self(&msg, "4254423470322595"));
    }

    /// 好友发的消息不能被误杀。
    #[test]
    fn friend_sender_is_not_self() {
        let msg = message_from("1234567890", "好友发来的");
        assert!(!is_from_self(&msg, "4254423470322595"));
    }

    /// 拿不到自己的 uid 时不能乱丢消息，退化成旧行为（照样通知）。
    #[test]
    fn empty_self_uid_never_filters() {
        let msg = message_from("4254423470322595", "无法确认身份时不应丢弃");
        assert!(!is_from_self(&msg, ""));
        assert!(!is_from_self(&msg, "   "));
    }

    /// 比较前要 trim，避免两端空白导致漏判。
    #[test]
    fn comparison_ignores_surrounding_space() {
        let msg = message_from(" 4254423470322595 ", "带空格的 sender");
        assert!(is_from_self(&msg, "4254423470322595\n"));
    }

    /// ImStatus 默认 self_uid 为空串，不能是 backdoor 值。
    /// 原始接口字段是 `uid`，对外 API 重命名成 `user_id` —— 两种都要认。
    #[test]
    fn profile_uid_reads_both_field_names() {
        let raw: serde_json::Value = serde_json::from_str(r#"{"uid":"1091189360050631"}"#).unwrap();
        assert_eq!(uid_of_profile(&raw), "1091189360050631");

        let renamed: serde_json::Value =
            serde_json::from_str(r#"{"user_id":"1091189360050631"}"#).unwrap();
        assert_eq!(uid_of_profile(&renamed), "1091189360050631");

        let numeric: serde_json::Value = serde_json::from_str(r#"{"uid":1091189360050631}"#).unwrap();
        assert_eq!(uid_of_profile(&numeric), "1091189360050631");

        // 缺字段 / 0 / 空串都必须返回空，让调用方明确走回退，而不是把 "0" 当 uid。
        let missing: serde_json::Value = serde_json::from_str(r#"{"nickname":"x"}"#).unwrap();
        assert_eq!(uid_of_profile(&missing), "");
        let zero: serde_json::Value = serde_json::from_str(r#"{"uid":"0"}"#).unwrap();
        assert_eq!(uid_of_profile(&zero), "");
        let blank: serde_json::Value = serde_json::from_str(r#"{"uid":"   "}"#).unwrap();
        assert_eq!(uid_of_profile(&blank), "");
    }

    /// profile 是每次 verify 都会覆盖的权威缓存；signer.uid 会停留在旧账号。
    /// 网络查询失败时必须先信 profile，否则会把纠正过的 uid 又写回旧值。
    #[test]
    fn profile_uid_wins_over_stale_signer_uid() {
        let mut config = crate::config::Config::default();
        config.current_user_profile = serde_json::json!({ "uid": 1091189360050631u64 });
        config.relation_signer = Some(serde_json::json!({ "uid": "4254423470322595" }));

        let cached = crate::im::current_uid_of(&config);
        assert_eq!(cached, "1091189360050631");
        // 反证：旧的回退路径给出的是过期值。
        assert_eq!(
            crate::im::RelationSigner::uid_of(config.relation_signer.as_ref()),
            "4254423470322595"
        );
    }

    #[test]
    fn status_self_uid_defaults_empty() {
        let status = ImStatus::default();
        assert_eq!(status.self_uid, "");
        assert!(!status.connected);
    }
}
