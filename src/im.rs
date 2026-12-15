//! 抖音 IM 私信客户端：关系签名（ECDSA）、protobuf 帧发送、好友列表、消息历史。
//!
//! 协议与 Python 版 `src/api/im_client.py` 对齐：
//! - 私信收发走 `imapi.douyin.com` 的自定义 protobuf 帧，必须带 `dy_relation_signer`
//!   里的 ticket / ts_sign / client_cert / private_key 才能签名；
//! - 好友列表/在线状态走 `www-hj.douyin.com` 的普通 JSON 接口，不需要签名参数。

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde_json::{json, Value};

use crate::config::Config;
use crate::http::{common_headers, common_params, DouyinClient, UA};
use crate::im_proto;
use crate::sign;

pub const IMAPI: &str = "https://imapi.douyin.com";
pub const IM_HOST: &str = "https://www-hj.douyin.com";
const SDK_VERSION: &str = "1.1.3";
const BUILD_NUMBER: &str = "5fa6ff1:Detached: 5fa6ff1111fd53aafc4c753505d3c93daad74d27";
const PC_SDK_VERSION: &str = "0.1.6";
const PC_BUILD_NUMBER: &str = "fef1a80:p/lzg/store";
const SIGNER_COOKIE: &str = "dy_relation_signer";
const MISSING_SIGNER_MESSAGE: &str =
    "私信安全参数未采集完整，请在设置中重新登录 Cookie 后重试";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 生成 `len` 位 base62 随机串（字母 + 数字）。
///
/// ★ 这是 Python 参考实现 `ticket_guard.py:385` `_get_ms_token()` 的等价物：
/// `''.join(random.choices(ascii_letters + digits, k=107))`。
/// 不能用 `random_hex`：它只产出 `0-9a-f`，而真实 msToken 的字母表是 base64url
/// 全集，**十六进制字符串本身就是异常特征**。
fn random_alnum(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        let idx = (rand::random::<u32>() as usize) % ALPHABET.len();
        out.push(ALPHABET[idx] as char);
    }
    out
}

fn random_hex(len: usize) -> String {
    const CHARS: &[u8] = b"0123456789abcdef";
    let mut seed = now_ms() ^ ((std::process::id() as u64) << 24);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push(CHARS[((seed >> 33) & 0x0f) as usize] as char);
    }
    out
}

fn random_uuid() -> String {
    let a = random_hex(8);
    let b = random_hex(4);
    let c = random_hex(4);
    let d = random_hex(4);
    let e = random_hex(12);
    format!("{a}-{b}-{c}-{d}-{e}")
}

/// 关系签名参数（来自 `dy_relation_signer` Cookie）。
#[derive(Debug, Clone, Default)]
pub struct RelationSigner {
    pub ticket: String,
    pub ts_sign: String,
    pub client_cert: String,
    pub private_key: String,
    pub uid: String,
    pub dtrait: String,
    pub raw: Value,
}

impl RelationSigner {
    fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let get = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let signer = Self {
            ticket: get("ticket"),
            ts_sign: get("ts_sign"),
            client_cert: get("client_cert"),
            private_key: get("private_key"),
            uid: get("uid"),
            dtrait: get("dtrait"),
            raw: value.clone(),
        };
        if signer.complete() {
            Some(signer)
        } else {
            None
        }
    }

    /// 从已解析的 signer JSON 里取自己的数字 uid。
    ///
    /// 私信长连接要用它区分「好友来信」和「我自己在别的设备发的、被多端同步推回来
    /// 的消息」。只读 uid，不要求 signer 四件套齐全——接收消息不需要签名能力，
    /// 缺 ticket 也不该导致过滤失效（那样会退化成旧行为：自己的消息也弹通知）。
    pub fn uid_of(signer: Option<&Value>) -> String {
        signer
            .and_then(|v| v.get("uid"))
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default()
    }

    /// 发送消息所需四项是否齐全。
    pub fn complete(&self) -> bool {
        !self.ticket.is_empty()
            && !self.ts_sign.is_empty()
            && !self.client_cert.is_empty()
            && !self.private_key.is_empty()
    }

    /// 从 `dy_relation_signer` Cookie 值里解（URL 编码 → base64 → JSON）。
    pub fn from_cookie_value(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() {
            return None;
        }
        let unquoted = urlencoding::decode(trimmed)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| trimmed.to_string());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(unquoted.as_bytes())
            .ok()?;
        let text = String::from_utf8(decoded).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        Self::from_json(&value)
    }
}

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

/// 当前登录账号的数字 uid（来自 `/user/profile/self/`，权威来源）。
///
/// `relation_signer.uid` 是登录那一刻写进 Cookie 的值，之后**不会再刷新**：
/// 换了账号、或者同样的 Cookie 里 signer 由上一轮遗留，它就会停留在旧账号上。
/// 建会话时这个值会拼进 `participants=<对方>,<自己>` 并参与 ECDSA 签名，
/// 一旦是旧 uid，服务端直接回 `INVALID_REQUEST` —— 表现为「私信发不出去」。
pub fn current_uid_of(config: &Config) -> String {
    config
        .current_user_profile
        .get("uid")
        .map(|v| match v {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
}

/// 解析当前账号可用的关系签名参数：优先配置字段，其次 Cookie。
///
/// 返回前一定用 [`current_uid_of`] 校正 `uid`：签名材料（票/私钥）可以来自 Cookie 或
/// 缓存，但「我是谁」只能以已登录账号资料为准，否则会用旧 uid 去建会话和签名。
pub fn resolve_signer(config: &Config) -> Option<RelationSigner> {
    let authority = current_uid_of(config);
    let mut signer = match config.relation_signer.as_ref() {
        Some(value) => RelationSigner::from_json(value).or_else(|| {
            let raw = cookie_value(&config.cookie, SIGNER_COOKIE)?;
            RelationSigner::from_cookie_value(&raw)
        })?,
        None => {
            let raw = cookie_value(&config.cookie, SIGNER_COOKIE)?;
            RelationSigner::from_cookie_value(&raw)?
        }
    };
    if !authority.is_empty() && authority != signer.uid {
        if std::env::var("BD_IM_TRACE").as_deref() == Ok("1") {
            eprintln!(
                "[im-trace] signer.uid 过期：缓存 {} → 权威 {}",
                if signer.uid.is_empty() { "-" } else { &signer.uid },
                authority
            );
        }
        signer.uid = authority;
    }
    Some(signer)
}

/// 解析抖音下发的 ECDSA 私钥。
///
/// 注意：登录窗口采集到的 PEM 正文是**单行**的（抖音的 securitySDK 就这么拼），而
/// `pem-rfc7468` 解码器要求除最后一行外每行必须恰好 64 字符 → 直接 `from_pkcs8_pem`
/// 会报 `PEM Base64 error: invalid Base64 encoding`。这里自己剥掉 PEM 头尾、按 DER 解析，
/// 顺带兼容字面量 `\n` 转义、以及 `BEGIN EC PRIVATE KEY`（SEC1）两种写法。
fn parse_signing_key(private_key_pem: &str) -> anyhow::Result<p256::ecdsa::SigningKey> {
    use base64::Engine;
    use p256::pkcs8::DecodePrivateKey;

    let text = private_key_pem.trim().replace("\\n", "\n");
    if text.is_empty() {
        return Err(anyhow::anyhow!("私信签名私钥为空"));
    }

    // 没有 PEM 头就当成裸 base64 的 DER。
    if !text.contains("-----BEGIN") {
        let der = base64::engine::general_purpose::STANDARD
            .decode(text.split_whitespace().collect::<String>())
            .map_err(|err| anyhow::anyhow!("私信签名私钥 base64 解码失败: {err}"))?;
        return p256::ecdsa::SigningKey::from_pkcs8_der(&der)
            .map_err(|err| anyhow::anyhow!("私信签名私钥解析失败: {err}"));
    }

    let body: String = text
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .map_err(|err| anyhow::anyhow!("私信签名私钥 base64 解码失败: {err}"))?;
    p256::ecdsa::SigningKey::from_pkcs8_der(&der)
        .map_err(|err| anyhow::anyhow!("私信签名私钥解析失败: {err}"))
}

/// 对请求串做 ECDSA-SHA256 签名，输出 DER 的 base64（与 Python cryptography 一致）。
pub fn ecdsa_sign(value: &str, private_key_pem: &str) -> anyhow::Result<String> {
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::pkcs8::DecodePrivateKey;

    let key = parse_signing_key(private_key_pem)?;
    let signature: Signature = key.sign(value.as_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(signature.to_der().as_bytes()))
}

// ---------------------------------------------------------------------------
// protobuf 帧
// ---------------------------------------------------------------------------

pub(crate) fn im_common_headers(cookie: &str, fp: Option<&crate::page_proxy::PageFingerprint>) -> Vec<(String, String)> {
    let webid = cookie_value(cookie, "webid")
        .or_else(|| cookie_value(cookie, "ttwid"))
        .unwrap_or_default();
    let fp_cookie = cookie_value(cookie, "s_v_web_id")
        .unwrap_or_else(|| format!("verify_0{}", random_hex(16)));
    // ★ 2026-12-05：帧内身份字段必须与**页面真实指纹**一致。
    // 旧代码这里硬编码 Mac + Chrome/148，而请求头实际发出的是 Windows + Edge/158，
    // 同一帧里两套身份 = 服务端判伪。现在优先用页面读到的真值，读不到才退回常量。
    let (ua_str, platform, browser_name, browser_version, screen_w, screen_h, lang) = match fp {
        Some(f) => (
            f.user_agent.as_str(),
            f.platform.as_str(),
            // Python 参考实现（`im_client.py::_build_im_request_common_headers`）用
            // `browser_name="Mozilla"` + `browser_version=<完整 UA>`，实测能正常发帧。
            // 帧内这两个字段是元数据，但结构与已知可用实现保持一致最稳妥。
            "Mozilla",
            f.user_agent.clone(),
            f.screen_w.to_string(),
            f.screen_h.to_string(),
            f.lang.as_str(),
        ),
        None => (
            UA,
            "Win32",
            "Mozilla",
            UA.to_string(),
            "1536".to_string(),
            "864".to_string(),
            "zh-CN",
        ),
    };
    let mut headers: Vec<(String, String)> = [
        ("session_aid", "6383"),
        ("session_did", "0"),
        ("app_name", "douyin_pc"),
        ("priority_region", "cn"),
        ("user_agent", ua_str),
        ("cookie_enabled", "true"),
        ("browser_language", lang),
        ("browser_platform", platform),
        ("browser_name", browser_name),
        ("browser_version", browser_version.as_str()),
        ("browser_online", "true"),
        ("screen_width", screen_w.as_str()),
        ("screen_height", screen_h.as_str()),
        ("referer", "https://www.douyin.com/jingxuan"),
        ("timezone_name", "Asia/Shanghai"),
        ("deviceId", "0"),
        ("is-retry", "0"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    headers.push(("webid".into(), webid));
    headers.push(("fp".into(), fp_cookie));
    headers
}

/// 取 `cmd=100`（发消息）专用的 `identity_security_*` 三个帧内头。
///
/// ★★★ 2026-12-07。真实页面发私信前必先拿「私信身份安全令牌」，把它塞进
/// protobuf 帧的 headers（字段 15）。缺这三个头服务端回 `{"decision":"KICK"}`。
///
/// 端点：`GET https://www.douyin.com/passport/safe/get_identity_security_token/`
///　参数：`passport_jssdk_version=4.2.3&passport_jssdk_type=lite
///　　　　　&is_from_ttaccountsdk=1&aid=6383&language=zh&scene=web_im
///　　　　　&auto_retry_req=0&skip_verify=false&identity_token_force_get_tag=0
///　　　　　&biz_trace_id=<hex>&id_token_version=1.2.10`
/// 成功响应：`{"identity_security_token":"...","device_id":"..."}` →
///　　`identity_security_param = JSON.stringify({"token": token})`
///
/// 失败语义（`3191.7c5ff2c3.js` `getIdentitySecurityTokenRequest` 的 catch）：
///　- 响应头有 `x-tt-verify-passport-decision` ⇒ `need_verify=1`，页面会弹滑块；
///　- 响应头有 `x-tt-identity-zt-err` ⇒ 系统繁忙；
///　- 都没有 ⇒ 普通失败。
/// 这些分支我们不自动破解，只把**可读的原因**回传出去，让用户知道该做什么。
async fn identity_security_headers() -> Vec<(String, String)> {
    const PATH: &str = "/passport/safe/get_identity_security_token/";
    // ★★★ 2026-12-10 实测纠偏：`error_code:4031`「您正在尝试访问的网站存在安全风险」
    // **不是**出口 IP 风控，而是缺了 `is_from_ttaccountsdk=1`。
    //
    // 在同一台机器、同一个真实 douyin.com 页面上下文、同一份 Cookie 下做二分：
    //   aid+scene+auto_retry_req+skip_verify+identity_token_force_get_tag → 4031（3/3）
    //   + passport_jssdk_version=4.2.3                                    → 4031（3/3）
    //   + id_token_version=1.2.10 / biz_trace_id / language / jssdk_type  → 4031（3/3）
    //   + is_from_ttaccountsdk=1                                          → 200 + token
    // 只加这一个参数就从 4031 变成 200，说明 passport 把「不带该标记」的请求当成
    // 非 ttaccountsdk 调用方直接拒；此前「换网络/关代理」的结论是误诊（裸 HTTP
    // 不带 Cookie 时同一 URL 返回的是 `3 缺少参数`，也不是 4031）。
    // 参数集对齐 better-douyin-py `get_im_identity_security_token()`。
    let trace_id = format!("{:08x}", now_ms() as u32);
    let url = format!(
        "https://www.douyin.com{PATH}?passport_jssdk_version=4.2.3&passport_jssdk_type=lite\
         &is_from_ttaccountsdk=1&aid=6383&language=zh&scene=web_im&auto_retry_req=0\
         &skip_verify=false&identity_token_force_get_tag=0&biz_trace_id={trace_id}\
         &id_token_version=1.2.10"
    );
    // 必须先走页面上下文：该端点是 secureSdk 的 provider 路径，只有页面里
    // 被劫持的 fetch 才会带上 `bd-ticket-guard-*` 那套签名头。
    let resp = match crate::page_proxy::page_fetch_get_with_headers(&url).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[im] identity token 页面请求失败：{e}");
            // ★ 2026-12-10：这里失败意味着「页面里的 GET 没送出去/被中断」，
            // 不是服务端给的风控结论。原来返回空 Vec 后 send_text 只能读成
            // `http_0` 并提示「换网络」，属于误诊 —— 实测冷启首次会抛
            // `TypeError: Failed to fetch`，同一个窗口紧接着重跑就 200。
            // 现在单独成类，文案要能让用户「重试一次」而不是去关代理。
            IDENTITY_FAIL.with(|cell| *cell.borrow_mut() = "page_unavailable".to_string());
            return Vec::new();
        }
    };
    let http_status = resp.get("http_status").and_then(|v| v.as_u64()).unwrap_or(0);
    let body_text = resp.get("body").and_then(|v| v.as_str()).unwrap_or("");
    let parsed: Value = serde_json::from_str(body_text).unwrap_or(Value::Null);
    // ★ 2026-12-10 实测：token 在 **`data` 里**，不在顶层。
    // 成功响应实体（页面上下文实测原样）：
    //   {"data":{"decision":"","device_id":"7710860573697869348",
    //            "identity_security_token":"Cj2uDyJHuCvvoTAcEZWtow...195 字符"},
    //    "message":"success"}
    // 原来只读顶层 ⇒ 200 也拿不到 token，会落进下面「失败」分支按 http_200 报错。
    // 为兼容其它形态，先读 `data.*`，读不到再退回顶层。
    let field = |name: &str| -> String {
        parsed
            .get("data")
            .and_then(|d| d.get(name))
            .and_then(|v| v.as_str())
            .or_else(|| parsed.get(name).and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string()
    };
    let token = field("identity_security_token");
    let device_id = field("device_id");
    if !token.is_empty() {
        let param = serde_json::to_string(&json!({ "token": token })).unwrap_or_default();
        return vec![
            (
                "identity_security_token".to_string(),
                param,
            ),
            (
                "identity_security_device_id".to_string(),
                device_id,
            ),
            (
                "identity_security_aid".to_string(),
                "6383".to_string(),
            ),
        ];
    }
    // 没拿到 token：把服务端给的原因打出来，不再盲目继续发（发了必 KICK 且
    // 会作废整个会话 —— 这是 m08963「发了登录立马就掉」的直接原因）。
    let err_code = parsed
        .get("data")
        .and_then(|d| d.get("error_code"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let err_desc = parsed
        .get("data")
        .and_then(|d| d.get("description"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let header_of = |name: &str| {
        resp.get("headers")
            .and_then(|h| h.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let need_verify = !header_of("x-tt-verify-passport-decision").is_empty();
    let zt_err = !header_of("x-tt-identity-zt-err").is_empty();
    let hdr_code = header_of("bd-tt-error-code");
    eprintln!(
        "[im] 取私信身份令牌失败：http={http_status} code={err_code} hdr_code={hdr_code} \
         need_verify={need_verify} zt_err={zt_err} desc={err_desc}"
    );
    // 记下原因，供 send_text 生成准确文案（不能让用户对着「验证」提示瞎等，
    // 实际可能是网络出口被地区风控拒绝）。
    IDENTITY_FAIL.with(|cell| {
        *cell.borrow_mut() = if need_verify {
            "need_verify".to_string()
        } else if zt_err {
            "zt_err".to_string()
        } else if err_code == 4031 || hdr_code == "4031" {
            "blocked_region".to_string()
        } else if err_code != 0 {
            format!("code_{err_code}")
        } else {
            format!("http_{http_status}")
        };
    });
    Vec::new()
}

thread_local! {
    /// 最近一次取身份令牌失败的原因（`need_verify` / `zt_err` / `blocked_region` / …）。
    static IDENTITY_FAIL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn build_frame(
    signer: &RelationSigner,
    cmd: u32,
    body: &[u8],
    request_sign: &str,
    sdk_version: &str,
    build_number: &str,
    extra_headers: &[(String, String)],
    cookie: &str,
    fp: Option<&crate::page_proxy::PageFingerprint>,
) -> anyhow::Result<Vec<u8>> {
    let mut headers = im_common_headers(cookie, fp);
    headers.extend(extra_headers.iter().cloned());
    let sdk_cert = im_proto::encode_sdk_cert(&signer.client_cert);
    let sequence_id = 10_000 + (rand::random::<u64>() % 1_001);
    Ok(im_proto::build_request(&im_proto::RequestParts {
        cmd,
        sequence_id,
        token: &signer.ticket,
        ts_sign: &signer.ts_sign,
        sdk_cert_b64: &sdk_cert,
        request_sign,
        body,
        headers: &headers,
        sdk_version,
        build_number,
    }))
}

/// 写帧响应的「非 protobuf」早筛。
///
/// ★★★ 2026-12-06 决定性修复：**服务端判罚返回的 JSON 必须先于 protobuf 解析被识别**，
/// 否则会把「判罚并作废会话」当成「发送成功」上报给用户。
///
/// 实测响应体（`_imtrace2/3/6/7.log`，4 次一致）：
///   HTTP 200，20 字节 JSON：`{"decision": "KICK"}`
/// 这段字节不是 protobuf。旧实现直接丢给 `im_proto::parse_response`，所有字段都落到
/// 默认值 ⇒ `cmd=0`、`message=""`、`error_desc=""` ⇒ 后续两个 bail 都不触发
/// ⇒ `post_frame` 返回 `Ok` ⇒ 前端显示「发送请求已提交，等待私信通道确认」。
/// 用户看到的就是「点发送 → 提示成功 → 登录掉了」，正是 m00207 / m08963 报的症状。
fn reject_non_proto_response(bytes: &[u8], url: &str) -> anyhow::Result<()> {
    reject_non_proto_response_with_direction(bytes, url, true)
}

/// 同上，但区分读/写。
///
/// ★ 2026-12-11：旧实现无论读写都写「服务端拒绝写入」。读帧（`cmd=301/128`）被判
/// JSON 拒绝时也给用户看「拒绝写入」，而他根本没在写 —— 文案与操作对不上，
/// 排查时会误以为是发送链路坏了。方向只影响措辞，判定逻辑完全一致。
fn reject_non_proto_response_with_direction(
    bytes: &[u8],
    url: &str,
    is_write: bool,
) -> anyhow::Result<()> {
    let verb = if is_write { "写入" } else { "读取" };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(());
    };
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return Ok(());
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        // 以 `{` 开头但不是合法 JSON：同样不是合法 protobuf 帧，按拒绝处理更安全。
        Err(_) => anyhow::bail!("服务端返回了非 protobuf 响应：{}（接口 {url}）", text),
    };
    let decision = value
        .get("decision")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    if decision.eq_ignore_ascii_case("kick") {
        anyhow::bail!(
            "服务端返回 KICK：本次写操作被判为风险请求，登录态已被作废，请重新登录后再试（接口 {url}）"
        );
    }
    anyhow::bail!("服务端拒绝{verb}：{}（接口 {url}）", trimmed);
}

/// 发一帧 IM protobuf。
///
/// ★ 2026-12-04：`is_write=true` 的帧（建会话 / 发消息）**必须**走页面上下文。
/// 原因是实测出来的，不是猜的：10:14:07 用裸 reqwest 发一条私信，接口回
/// `success:true`，但 10:17:07 整份会话被服务端判成「用户未登录」
/// （`profile/self` 直连也 `status_code:8`），用户被迫重新扫码。
/// `imapi.douyin.com` 是跨域写接口，裸 HTTP 在 Argus 眼里是「非真实页面上下文」，
/// 这与本项目动作代理那段注释里早就记下的结论完全一致，只是私信链路当时漏了。
/// 所以写帧不再保留裸 HTTP 回退：代理窗不可用时直接报错，让用户重开登录窗，
/// 也好过静默把 60 天会话烧掉。读帧（拉历史）仍允许回退，读不会烧会话。
async fn post_frame(
    client: &DouyinClient,
    url: &str,
    payload: Vec<u8>,
    with_signed_query: bool,
    is_write: bool,
) -> anyhow::Result<Value> {
    // ★ 2026-12-05 决定性修复：签名用的 UA 必须与请求实际携带的 UA 一致。
    //
    // `a_bogus` 把 UA 做了 RC4 加盐 + SM3（`src/sign.rs:215-218`），UA 变签名就变
    // （实测 157→b[42..43]=fc21、158→94e8、Mac145→49e5）。
    // 而写帧走页面 fetch，浏览器禁止脚本覆盖 `User-Agent`，所以请求头永远是页面的
    // 158/Edge。旧代码用常量 `UA`（157）签名 ⇒ 签名与请求头不一致 ⇒ 服务端判伪
    // ⇒ 写操作返回空响应、几十秒后整个会话被作废（用户报的「发私信就掉登录」）。
    // 现在一律从页面读真实 UA 再签名。
    let page_fp = crate::page_proxy::page_fingerprint().await;
    let ua = match page_fp.as_ref() {
        Some(f) if !f.user_agent.is_empty() => f.user_agent.as_str(),
        _ => {
            if UA.is_empty() {
                "Mozilla/5.0"
            } else {
                UA
            }
        }
    };
    let mut headers = HeaderMap::new();
    // ★★★ 2026-12-06 回退（第五处已作废）：**不再追求「与 Python 逐条一致」，恢复全头**。
    //
    // 原文写的是「写帧头必须与 Python 参考实现逐条一致，多送一个浏览器不会送的头就是
    // 伪造特征」，依据是「Python 长期稳定可用」。但 2026-12-06 当晚实测推翻了它：
    // Python 参考实现配同一份 Cookie 同样发不出去（`better-douyin-py/_ab_send.py`
    // 的 UNSIGNED / SIGNED 两档都是 `INVALID_REQUEST cmd=609`），它根本没有资格当
    // 「正确形状」的参照物。删头反而把 CSRF 降级令牌与 TicketGuard 写保护一并撤掉，
    // 而这两组正是写接口的合法性凭证。
    //
    // 结论：头按「真实浏览器会送的全集」发（见下面的 base 与 tg_enabled），
    // `BD_IM_EXTRA_HEADERS=1` 保留为「只送 5 头」的对照实验开关。
    let extra_headers_on = std::env::var("BD_IM_EXTRA_HEADERS")
        .ok()
        .as_deref()
        == Some("1");
    let mut base = vec![
        ("user-agent", ua),
        ("accept", "application/x-protobuf"),
        ("content-type", "application/x-protobuf"),
        ("referer", "https://www.douyin.com/"),
        ("origin", "https://www.douyin.com"),
        // ★ 2026-12-06 回退（第十处）：CSRF 降级令牌与同源标记**恢复为无条件发送**。
        //
        // 「第七处」把它们改成只在 `BD_IM_EXTRA_HEADERS=1` 时追加，理由是
        // 「Python 只送 5 个头」。但 Python 那条链路本身已被证明发不出去
        // （同 Cookie 下 `INVALID_REQUEST cmd=609`），不能当作「正确」的参照物。
        // 而 `x-secsdk-csrf-token` 是抖音写接口的 CSRF 令牌，缺它时服务端可以直接
        // 把请求判成非页面发起 —— 这与烧会话的症状一致。
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
    ];
    // ★★★ 2026-12-06 决定性修复（第十二处）：**CSRF 令牌必须是 Cookie 里的真值**，
    // 不能是写死的 `"DOWNGRADE"`。
    //
    // 实测（本节写定时）：`config.json` 的 Cookie 里躺着
    //   passport_csrf_token = db931071f3c1fec5336ba8175c8c83e1
    //   passport_csrf_token_default = 同值
    // 而写帧这里此前硬编码 `x-secsdk-csrf-token: DOWNGRADE`。同一文件的
    // `im_headers()`（读接口路径，第 1054-1055 行）恰恰是**读真值**的：
    //   `&cookie_value(cookie, "passport_csrf_token").unwrap_or_else(|| "DOWNGRADE".to_string())`
    // 也就是说「读接口用真令牌、写接口用降级令牌」——写接口才是校验 CSRF 的那个。
    // 这解释了为什么 `/v2/conversation/create`（不校验 CSRF）能回 `cmd=609 OK`，
    // 而 `/v1/message/send`（校验写操作 CSRF）必定被 KICK。
    let csrf_token = cookie_value(&client.cookie, "passport_csrf_token")
        .or_else(|| cookie_value(&client.cookie, "passport_csrf_token_default"))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "DOWNGRADE".to_string());
    if let Ok(value) = HeaderValue::from_str(&csrf_token) {
        headers.insert(HeaderName::from_static("x-secsdk-csrf-token"), value);
    }
    for (k, v) in base {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(name, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&client.cookie) {
        headers.insert(HeaderName::from_static("cookie"), value);
    }

    // 页面 fetch 实际要用的 query 串（`None` = 不带 query）。
    //
    // ★ 2026-12-14：这里原来是 `Vec<(String,String)>`，到最后用 `{k}={v}` **裸拼**。
    // 但 `a_bogus` 是按**百分号编码后**的 query 串算出来的，裸拼会把 base64 里的
    // `+ / =` 原样送出去 —— 服务端按表单解码会把 `+` 当成空格，于是「签的串」和
    // 「发的串」不是同一个串，签名必被判无效。现在直接持有最终串：签名覆盖什么、
    // 就发什么，中间不再有一次解码/重编码。
    let mut page_query: Option<String> = None;
    // ★ 2026-12-05 决定性实验开关：`BD_IM_UNSIGNED_WRITE=1` 让写帧**不带**签名 query。
    //
    // 实测铁证（服务端原始响应字节，`_imtrace3.log`）：
    //   POST /v2/conversation/create  （**不带**签名 query）→ 915B 正常 protobuf，`cmd=609 OK`
    //   POST /v1/message/send         （**带** fp+verifyFp+a_bogus）→ 20B `{"decision": "KICK"}`
    // 两者走同一个页面上下文、同一个 Cookie、同一个 imapi 网关，唯一差别就是签名 query
    // 与端点。create 不带签名能过，说明「写操作必须签名」这个假设至少不是硬要求；
    // 而带了签名反而被判 KICK，说明我们的签名/参数组合被当成伪造特征。
    //
    // ★★★ 2026-12-06 回退（第八处）：**默认档回到「不签名」**。
    //
    // 「第六处」曾把默认改成 `pymode`（对齐 Python：verifyFp,fp,msToken + 107 位 base62
    // 随机 msToken + a_bogus）。当晚自己的日志推翻了它：`_imtrace2/3/6/7.log`
    // 四份独立抓包全是同一条铁证 ——
    //   POST /v2/conversation/create（**不带** signed query）→ 915B protobuf，`cmd=609`、`message="OK"`
    //   POST /v1/message/send     （**带** fp+verifyFp+msToken+a_bogus）→ 20B `{"decision": "KICK"}`
    // 带签名那条路 4 次全被 KICK、一次都没成功；签名有无是这两条请求唯一的结构性差别。
    // KICK 之后约 20 秒整个 60 天会话就 `profile/self → status_code 8`（会话被作废）。
    //
    // Python 参考实现也不是「正确参照物」：同 Cookie 下它一样 `INVALID_REQUEST cmd=609`。
    // 本仓库 `sign.rs` 与它 `sign.py` 是同一套算法（`custom_base64_encode(...) + "="`），
    // 在 158 UA 下都算出 213 字节（真实页面样本 188 字节）⇒ a_bogus 算法本身已过期。
    // 既然算出来的一定是错的，带它比不带它更糟：错的签名是「主动伪造特征」，
    // 不带只是「没签」。所以默认必须回到「不签名」，与已验证可用的 `create` 同形。
    // 想复现实验可设 `BD_IM_SIGN=pymode|full|nobogus|off`。
    let sign_mode = match std::env::var("BD_IM_SIGN") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_lowercase(),
        _ => String::new(),
    };
    let sign_off = with_signed_query && sign_mode == "off";
    let sign_nobogus = with_signed_query && sign_mode == "nobogus";
    // ★★ 2026-12-05 `BD_IM_SIGN=pymode`：与 Python 参考实现逐字节对齐的签名档。
    //
    // Python 的 `_post_im_proto`（`im_client.py:532-586`）是唯一被长期验证可用的
    // 参照物。它和我们此前每一次被 KICK 的调用有三处差别，这里全部还原：
    //   1) 签名 query **永远带 msToken**，值是 107 位 base62 随机串（不是十六进制）；
    //   2) 参数顺序是 `verifyFp`, `fp`, `msToken`（不是 BTreeMap 的字典序）；
    //   3) `a_bogus` 就按这个顺序拼出的 query 串签名。
    // 之前我们因为 Cookie 里没有 msToken 就干脆不带，这恰好造成「浏览器永远有、
    // 这个客户端永远没有」的稳定异常特征。
    let sign_pymode = with_signed_query && sign_mode == "pymode";
    if sign_pymode {
        let fp = cookie_value(&client.cookie, "s_v_web_id")
            .unwrap_or_else(|| format!("verify_0{}", random_hex(16)));
        let ms_token = random_alnum(107);
        let query = format!(
            "verifyFp={}&fp={}&msToken={}",
            urlencoding::encode(&fp),
            urlencoding::encode(&fp),
            urlencoding::encode(&ms_token),
        );
        let a_bogus = sign::sign_detail(&query, ua);
        // a_bogus 是 base64，含 `+ / =`，必须百分号编码；签名覆盖的是**编码后**的串，
        // 所以这里拼好的串就是要发出去的串，后面不再改写。
        page_query = Some(format!("{query}&a_bogus={}", sign::query_encode(&a_bogus)));
    } else if with_signed_query && !sign_off {
        let fp = cookie_value(&client.cookie, "s_v_web_id")
            .unwrap_or_else(|| format!("verify_0{}", random_hex(16)));
        let mut map = BTreeMap::new();
        map.insert("verifyFp".to_string(), fp.clone());
        map.insert("fp".to_string(), fp);
        // ★★ 2026-12-05 决定性根因：**绝不伪造 msToken**。
        //
        // 实测证据（服务端原始响应字节）：
        //   POST /v2/conversation/create（**不带** signed query）
        //     → 915 字节正常 protobuf，`cmd=609`、`message="OK"`
        //   POST /v1/message/send（**带** 随机 msToken + a_bogus）
        //     → 20 字节 JSON：`{"decision": "KICK"}`
        //   请求发出后约 60 秒，`profile/self` 就回 `status_code:8`，60 天会话被作废。
        //
        // 也就是说：带一个**形状对但内容随机**的 msToken，正是「设备指纹不可信」的
        // 强特征，风控不返回错误码而是直接 KICK 掉整个会话。这与
        // `src/http.rs:297` 那条注释（「msToken：不要伪造…形状对但内容随机的值，
        // 恰好是设备指纹不可信的强特征」）是同一个结论，IM 这条链路当时漏了。
        //
        // 真 msToken 由页面 JS 现场生成、只出现在 query 里，从不写进 Cookie。
        // 所以：Cookie 里有真值就用，没有就**干脆不带 msToken**（a_bogus 按实际
        // 参与签名的参数算）。少一个参数最多影响统计，伪造一个参数会被踢下线。
        if let Some(ms_token) = cookie_value(&client.cookie, "msToken") {
            let ms_token = ms_token.trim().to_string();
            if !ms_token.is_empty() {
                map.insert("msToken".to_string(), ms_token);
            }
        }
        let query = sign::build_query(&map);
        // ★ 2026-12-14：不再把串拆回 `Vec<(k,v)>` 再裸拼回去。原来那样做等价于把
        // 百分号编码的那一层丢掉（`build_query` 编码、之后 `{k}={v}` 不编码），
        // 又恰好是最容易让人以为「已经编码过了」的地方。直接沿用同一个串。
        page_query = Some(if sign_nobogus {
            query
        } else {
            let a_bogus = sign::sign_detail(&query, ua);
            format!("{query}&a_bogus={}", sign::query_encode(&a_bogus))
        });
    }

    // 优先走页面上下文：带上真实页面指纹与登录态，Argus 不会判伪。
    // 写帧失败直接报错（绝不回退裸 HTTP，否则会把会话烧掉）；读帧允许回退。
    let page_url = match page_query.as_deref() {
        Some(query) if !query.is_empty() => format!("{url}?{query}"),
        _ => url.to_string(),
    };
    // 把上面精心构造的头（含 CSRF 令牌、TicketGuard 六头、dtrait、referer、origin、
    // 以及页面指纹 UA）真正交给页面 fetch；`page_post_protobuf_bytes` 会过滤掉浏览器
    // 的 forbidden header（cookie/host/user-agent 等）后逐条发送。
    let mut hdr_vec: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_string(), s.to_string())))
        .collect();
    // TicketGuard 写保护：`imapi.douyin.com/v1/message/send` 与关系动作同等敏感。
    //
    // ★★★ 2026-12-06 回退（第十三处）：**默认恢复开启，只由 `BD_IM_NO_TG=1` 关闭**。
    // 「第七处」把条件收紧成还要 `extra_headers_on`，而 `extra_headers_on` 来自
    // `BD_IM_EXTRA_HEADERS=1`（默认关），于是 TicketGuard 六头在默认档被静默关掉了 ——
    // 等于把「写保护头」整组撤掉，这与「裸 HTTP + 缺写保护头 = 被 KICK」的实测一致。
    // 原设计是默认带、只在 `BD_IM_SIGN=pymode` 对照实验里不带，恢复它。
    let tg_enabled = is_write
        && std::env::var("BD_IM_NO_TG").ok().as_deref() != Some("1")
        && !sign_pymode;
    if tg_enabled {
        let uri = url
            .trim_start_matches("https://")
            .split('/')
            .skip(1)
            .collect::<Vec<_>>()
            .join("/");
        for (name, value) in client.ticket_guard_headers(&uri) {
            // 两条路径都要带：裸 HTTP 用 `headers`，页面 fetch 用 `hdr_vec`。
            if let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(n, v);
            }
            hdr_vec.push((name, value));
        }
        if let Some(dtrait) = client.signer_str("dtrait") {
            if let Ok(v) = HeaderValue::from_str(&dtrait) {
                headers.insert(HeaderName::from_static("x-tt-session-dtrait"), v);
            }
            hdr_vec.push(("x-tt-session-dtrait".to_string(), dtrait));
        }
    }
    // ★★★ 2026-12-06 回退（第十二处）：**写帧恢复为「必须走页面上下文」，去掉裸 HTTP 回退**。
    //
    // 2026-12-05 那次「改回裸 HTTP」的推理建立在一个错误前提上：它说 Python 参考实现
    // 是纯 HTTP 且「长期工作正常」。但 2026-12-06 实测 Python 参考实现配同一份 Cookie
    // 同样发不出去（`INVALID_REQUEST cmd=609`，`better-douyin-py/_ab_send.py`
    // 的 UNSIGNED / SIGNED 两档都失败），它并不是可用的对照物。
    //
    // 而本文件顶部（`post_frame` 上的文档注释）记录的是一次**隔离过变量**的实测：
    // 10:14:07 用裸 reqwest 发一条私信 → 接口回 success:true → 10:17:07 整份会话被
    // 判成「用户未登录」（`profile/self` 直连也 `status_code:8`）。那次签名 UA 与
    // 页面一致、也没带任何伪造 msToken，是干净的对照。
    //
    // 更关键的是它和用户当前症状完全吻合：**发了消息，登录立马就掉**（m08963）。
    // 所以恢复原设计：写帧只走页面上下文；代理窗不可用就明确报错让用户重开登录窗，
    // 绝不能静默降级成裸 HTTP 把 60 天会话烧掉。
    //
    // `BD_IM_PAGE=0` 可切回裸 HTTP，仅供对照实验。
    let use_page = std::env::var("BD_IM_PAGE").ok().as_deref() != Some("0");
    let page_result = if use_page {
        crate::page_proxy::page_post_protobuf_bytes(&page_url, &payload, &hdr_vec).await
    } else {
        Err("__direct_http__".to_string())
    };
    let bytes = match page_result {
        Ok(bytes) => bytes,
        Err(page_err) => {
            if page_err != "__direct_http__" && is_write {
                // ★ 写帧绝不降级成裸 HTTP：宁可报错让用户重开登录窗，也不能静默烧会话。
                anyhow::bail!(
                    "私信写操作需要页面上下文，但动作代理不可用（{page_err}）。\
                     请在设置里重新打开登录窗口后再试；直接发裸 HTTP 会被服务端判为非页面请求并作废登录态。"
                );
            }
            if page_err != "__direct_http__" {
                eprintln!("[im] 页面上下文失败，改走裸 HTTP（仅读帧）: {page_err}");
            }
            // 裸 HTTP 回退（仅读帧）也要用同一个已编码的 query 串。
            let target = match page_query.as_deref() {
                Some(query) if !query.is_empty() => format!("{url}?{query}"),
                _ => url.to_string(),
            };
            let builder = client.http.post(&target).headers(headers).body(payload);
            let resp = builder.send().await?;
            let status = resp.status().as_u16();
            let fallback = resp.bytes().await.unwrap_or_default();
            if status != 200 || fallback.is_empty() {
                anyhow::bail!("IM protobuf 接口失败（HTTP {status}）");
            }
            fallback.to_vec()
        }
    };
    if bytes.is_empty() {
        anyhow::bail!("IM protobuf 接口返回空 body");
    }
    // ★ 诊断开关：把服务端**原始响应字节**打出来。
    // 之前只看到 `cmd:0` 这种「解析后为空」的结果，无法区分「服务端回了一个错误
    // 帧」和「响应根本不是 protobuf」。这里同时打印十六进制和可打印 ASCII，
    // 错误帧里的文案（如 "invalid signature"）通常就以明文形式躺在里面。
    if std::env::var("BD_IM_TRACE").ok().as_deref() == Some("1") {
        let head = &bytes[..bytes.len().min(240)];
        let hex: String = head.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = head
            .iter()
            .map(|b| if (0x20..0x7f).contains(b) { *b as char } else { '.' })
            .collect();
        eprintln!(
            "[im-trace] resp len={} url={}\n  hex={}\n  ascii={}",
            bytes.len(),
            url,
            hex,
            ascii
        );
    }
    // ★★★ 2026-12-06 决定性修复（第十一处）：**必须在解析前识别 KICK，否则会把
    // 「服务端判罚并作废会话」当成「发送成功」上报给用户**。
    reject_non_proto_response_with_direction(&bytes, url, is_write)?;
    let parsed = im_proto::parse_response(&bytes);
    if !parsed.error_desc.is_empty() {
        anyhow::bail!("{}", parsed.error_desc);
    }
    if !parsed.message.is_empty()
        && !matches!(parsed.message.to_lowercase().as_str(), "ok" | "success")
    {
        anyhow::bail!("{}", parsed.message);
    }
    Ok(json!({
        "cmd": parsed.cmd,
        "sequence_id": parsed.sequence_id,
        "message": parsed.message,
        "messages": parsed.messages.iter().map(message_json).collect::<Vec<_>>(),
        "next_cursor": parsed.next_cursor,
        "has_more": parsed.has_more,
        "conversation": parsed.conversation.as_ref().map(|c| json!({
            "conversation_id": c.conversation_id,
            "conversation_short_id": c.conversation_short_id,
            "conversation_type": c.conversation_type,
            "ticket": c.ticket,
        })),
        "ack_message": parsed.ack_message.as_ref().map(message_json),
    }))
}

fn message_json(message: &im_proto::ImMessage) -> Value {
    json!({
        "conversation_id": message.conversation_id,
        // 字符串：7.41e18 > 2^53，数字形态过一趟前端 JS 会丢精度（见 `u64_field`）。
        "conversation_short_id": message.conversation_short_id.to_string(),
        "conversation_type": message.conversation_type,
        "server_message_id": message.server_message_id,
        "index_in_conversation": message.index_in_conversation,
        "sender": message.sender,
        "sender_uid": message.sender.to_string(),
        "content": normalize_content(&message.content),
        "raw_content": message.raw_content,
        "message_type": message.message_type,
        "create_time": message.create_time,
        "created_at": message.create_time,
    })
}

/// 把私信正文归一化成可读文本（系统命令消息返回空串表示丢弃）。
pub fn normalize_content(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return raw.to_string();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return raw.to_string();
    };
    if value.get("command_type").is_some() {
        // 连续聊天火花是唯一值得展示的系统命令。
        if let Some(ext) = value.get("ext_data").and_then(|v| v.as_str()) {
            if ext.contains("a:consecutive_chat_data") {
                let parsed: Value = serde_json::from_str(ext).unwrap_or(Value::Null);
                let days = parsed
                    .get("consecutive_count_info")
                    .and_then(|v| v.get("consecutive_count"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                return if days > 0 {
                    format!("🔥 连续聊天火花已亮起（第 {days} 天）")
                } else {
                    "🔥 连续聊天火花已亮起".to_string()
                };
            }
        }
        return String::new();
    }
    for key in ["text", "tips", "hint_text"] {
        if let Some(text) = value.get(key).and_then(|v| v.as_str()) {
            if !text.trim().is_empty() {
                return text.to_string();
            }
        }
    }
    // 卡片类消息（分享作品 / 图片 / 表情 / 文件）正文里没有 `text`，直接回原始
    // JSON 会让会话列表和系统通知里出现一坨 `{"aweType":800,...}`。这里按
    // 参考实现 `im.go` 的分支给一句人话；真正渲染卡片的是前端 `Vn()`，它读
    // `raw_content`，不受这里影响。
    if let Some(item_id) = value
        .get("itemId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let title = value
            .get("content_title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let comment = value
            .get("comment")
            .or_else(|| value.get("comment_content"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let is_album = value.get("album").and_then(|v| v.as_bool()).unwrap_or(false);
        return match (comment.is_empty(), is_album, title.is_empty()) {
            (false, _, _) => format!("[评论] {comment}"),
            (_, true, false) => format!("[图文] {title}"),
            (_, _, false) => format!("[视频] {title}"),
            _ => format!("[视频] {item_id}"),
        };
    }
    let awe_type = value.get("aweType").and_then(|v| v.as_i64()).unwrap_or(0);
    if value.get("resource_url").is_some() || matches!(awe_type, 2702 | 2703) {
        return "[图片]".to_string();
    }
    // 表情：`aweType` 501~508 与 510（参考实现对 500~508 连区间一起认）。
    if matches!(awe_type, 5 | 51 | 510) || (500..=508).contains(&awe_type) {
        let name = value
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        return format!("[表情] {name}").trim_end().to_string();
    }
    if let Some(name) = value.get("name").and_then(|v| v.as_str()) {
        if !name.trim().is_empty() {
            return format!("[文件] {}", name.trim());
        }
    }
    raw.to_string()
}

// ---------------------------------------------------------------------------
// 私信：建会话 / 发文本 / 拉历史
// ---------------------------------------------------------------------------

/// 「发一条消息」时复用会话的缓存（`to_uid` → 会话三元组）。
///
/// ★ 2026-12-11 实测：`send_text` 原来**每条消息都先调一次 `create_conversation`**
/// （cmd 609），而那一次调用在页面代理里要独自过一次 `wait_page_ready` 门禁
/// （实测 1.5~6s），真正发消息（cmd 100）还要再过一次。拆开计时（`_dm_split.js`）：
///
/// | 环节                       | 冷启     | 温热   |
/// |----------------------------|----------|--------|
/// | create_conversation        | ~2.0s    | 1.4~2s |
/// | message/send               | ~1.4s    | 0.9~1s |
/// | 两者各自的页面门禁          | 各 1.5~6s | 同左   |
///
/// 而 `create` 是幂等的——同一个 peer 永远回同一个 `conversation_id` /
/// `conversation_short_id` / type。缓存起来后，连续对话里的第二条及以后只需一次
/// 页面调用，延迟直接砍半；也不会再出现「刚发完一条，再发一条又慢好几秒」。
///
/// 失效策略（三条，宁可多建一次也不能发到错会话）：
///   1. TTL 30 分钟（会话不会被服务端换掉，但长驻进程不该永久信任）；
///   2. 服务端明确回 `conversation not found` / `invalid conversation` 时立刻作废；
///   3. 手动/调试：`BD_IM_CONV_CACHE=0` 关闭。
static CONV_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Value)>>,
> = std::sync::OnceLock::new();
const CONV_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn conv_cache_enabled() -> bool {
    !matches!(
        std::env::var("BD_IM_CONV_CACHE").ok().as_deref(),
        Some("0") | Some("off") | Some("false")
    )
}

fn conv_cache_key(signer: &RelationSigner, to_uid: &str) -> String {
    format!("{}:{to_uid}", signer.uid)
}

fn conv_cache_get(signer: &RelationSigner, to_uid: &str) -> Option<Value> {
    if !conv_cache_enabled() {
        return None;
    }
    let cell = CONV_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let guard = cell.lock().ok()?;
    let (at, value) = guard.get(&conv_cache_key(signer, to_uid))?;
    if at.elapsed() >= CONV_CACHE_TTL {
        return None;
    }
    Some(value.clone())
}

fn conv_cache_put(signer: &RelationSigner, to_uid: &str, conversation: &Value) {
    if !conv_cache_enabled() {
        return;
    }
    let cell = CONV_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut guard) = cell.lock() {
        guard.insert(
            conv_cache_key(signer, to_uid),
            (std::time::Instant::now(), conversation.clone()),
        );
    }
}

/// 作废某条缓存。服务端说会话不存在时调用，下一次发送会自动重新建会话。
pub fn forget_conversation(signer: &RelationSigner, to_uid: &str) {
    let cell = CONV_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut guard) = cell.lock() {
        guard.remove(&conv_cache_key(signer, to_uid));
    }
}

/// 取会话三元组：命中缓存就用，没命中才真的建会话（建完立刻缓存）。
///
/// `pin_friend` / `send_text` / `get_history` 都走这里，保证「同一次对话里只建一次会话」。
pub async fn ensure_conversation(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
) -> anyhow::Result<Value> {
    if let Some(cached) = conv_cache_get(signer, to_uid) {
        return Ok(cached);
    }
    let conversation = create_conversation(client, signer, to_uid).await?;
    conv_cache_put(signer, to_uid, &conversation);
    Ok(conversation)
}

/// 从会话/消息 JSON 里取 64 位整数字段，**同时接受数字与字符串**。
///
/// ★ 2026-12-11：`conversation_short_id` 实测是 7410460764789655000（≈7.41e18），
/// 远超 JS `Number.MAX_SAFE_INTEGER`（2^53≈9.0e15）。序列化成 JSON 数字给前端后，
/// 前端再原样传回来就已经被四舍五入（…655000 → …654976 之类），
/// `get_by_conversation` 于是回 `conversation not found`（实测 1771ms 后失败）。
/// 所以对外一律**字符串化**，对内解析时两种都认。
fn u64_field(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(0)
}

/// 会话 JSON 的对外形状：`conversation_short_id` 以**字符串**输出（原因见 `u64_field`）。
fn conversation_json(conversation: &Value) -> Value {
    let mut out = conversation.clone();
    if let Some(object) = out.as_object_mut() {
        if object.contains_key("conversation_short_id") {
            object.insert(
                "conversation_short_id".to_string(),
                json!(u64_field(conversation, "conversation_short_id").to_string()),
            );
        }
    }
    out
}

pub async fn create_conversation(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
) -> anyhow::Result<Value> {
    let my_uid: u64 = signer.uid.parse().unwrap_or(0);
    let to_uid_num: u64 = to_uid
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("好友 uid 不是数字：{to_uid}"))?;
    let sign_data = format!("avatar_url=&idempotent_id=&name=&participants={to_uid_num},{my_uid}");
    let request_sign = ecdsa_sign(&sign_data, &signer.private_key)?;
    let body = im_proto::create_conversation_body(to_uid_num, my_uid);
    let page_fp = crate::page_proxy::page_fingerprint().await;
    let frame = build_frame(
        signer,
        609,
        &body,
        &request_sign,
        SDK_VERSION,
        BUILD_NUMBER,
        &[],
        &client.cookie,
        page_fp.as_ref(),
    )?;
    let url = format!("{IMAPI}/v2/conversation/create");
    let parsed = post_frame(client, &url, frame, false, true).await?;
    let conversation = parsed
        .get("conversation")
        .cloned()
        .filter(|v| {
            v.get("conversation_id")
                .and_then(|x| x.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow::anyhow!("创建私信会话失败：返回里没有会话信息"))?;
    Ok(conversation)
}

/// 发送一条文本私信，返回发送结果。
pub async fn send_text(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
    content: &str,
) -> anyhow::Result<Value> {
    let conversation = ensure_conversation(client, signer, to_uid).await?;
    let msg_content = serde_json::to_string(&json!({
        "mention_users": [],
        "aweType": 700,
        "richTextInfos": [],
        "text": content,
    }))?;
    send_content(client, signer, &conversation, &msg_content, 7, content).await
}

/// 发送一条图片私信。
///
/// 图片字节必须先直传 VOD 再发引用（见 [`crate::im_upload`]），所以这里只负责
/// 「拿到已经上传好的消息内容之后怎么发」：[`send_content`] 与文本私信共用一个
/// 发送闸门 —— 身份令牌、TicketGuard、ECDSA 签名、KICK 识别一条都不能少。
///
/// 消息 `kind = 27`（图片），与参考实现 `uploadDM` 的 image 分支一致。
pub async fn send_image(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
    upload: &Value,
) -> anyhow::Result<Value> {
    let conversation = ensure_conversation(client, signer, to_uid).await?;
    let msg_content = serde_json::to_string(upload)?;
    send_content(client, signer, &conversation, &msg_content, 27, "[图片]").await
}

/// 从 CDN URL 反推 IM 卡片要的 media uri。
///
/// 抖音图片 CDN 的路径本身就是对象 key（`aweme/<key>~tplv-xxx.jpeg`），卡片里的
/// `cover_url.uri` / `content_thumb.uri` 要的正是去掉 `aweme/`、`img/` 前缀和
/// `~` 之后模板参数的那一段。对齐 Python 参考 `im_messages.py::media_uri_from_url`。
fn media_uri_from_url(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    // 没有 scheme 时 `url::Url::parse` 会失败，直接按 path 处理即可。
    let path = match url::Url::parse(text) {
        Ok(parsed) => urlencoding::decode(parsed.path())
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| parsed.path().to_string()),
        Err(_) => text.split('?').next().unwrap_or("").to_string(),
    };
    let mut path = path.trim_start_matches('/').to_string();
    for prefix in ["aweme/", "img/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            path = rest.to_string();
        }
    }
    let path = path.split('~').next().unwrap_or("").to_string();
    for suffix in [".webp", ".jpeg", ".jpg", ".png"] {
        if let Some(rest) = path.strip_suffix(suffix) {
            return rest.to_string();
        }
    }
    path
}

/// 发送一条「分享作品」卡片私信（`kind = 8`, `aweType = 800`）。
///
/// ★ 2026-12-14：这里长期是「Rust 版暂未支持」的桩，但前端（全屏播放器里点
/// 「分享给好友」）早就把这个入口画好了，`/api/send_friend_video_share` 一调
/// 就是一句失败。参考实现
/// `better-douyin-py/src/api/im_messages.py::send_video_share_message` 走的是
/// **同一条 `cmd=100` 发送闸门**，只是 `message_type=8`、正文换成卡片 JSON：
///
/// ```text
/// {aweType:800, itemId, content_title, cover_width, cover_height,
///  cover_url:{url_list, uri}, content_thumb:{url_list, uri}, uid}
/// ```
///
/// 所以与文本/图片一样交给 [`send_content`]：身份令牌、TicketGuard、ECDSA 签名、
/// KICK 识别一条都不能少 —— 少一个就是「发出去→掉登录」。
///
/// 卡片在接收端是**点得开**的（前端 `Vn()` 解析 `itemId` 后调
/// `/api/video_detail`），所以 `itemId` 与封面必须给全；缺 `itemId` 时直接报错，
/// 不要发一张打不开的卡片。
pub async fn send_video_share(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
    video: &Value,
) -> anyhow::Result<Value> {
    let aweme_id = str_at(video, &["aweme_id", "awemeId", "itemId", "item_id"]);
    if aweme_id.is_empty() {
        anyhow::bail!("缺少作品 ID，无法分享");
    }
    let author = video.get("author").cloned().unwrap_or_else(|| json!({}));
    let media = video.get("video").cloned().unwrap_or_else(|| json!({}));
    // 封面来源按可能性排列：详情归一化后的 `cover_url` → 原始 aweme 的 `cover`
    // → `video.origin_cover` → `video.cover` → `video.dynamic_cover`。
    // `first_url` 会自己拆 `url_list`，所以每一层都直接丢给它。
    let cover = [
        video.get("cover_url"),
        video.get("cover"),
        media.get("origin_cover"),
        media.get("cover"),
        media.get("dynamic_cover"),
    ]
    .into_iter()
    .flatten()
    .map(|v| crate::format::first_url(v))
    .find(|url| !url.is_empty())
    .unwrap_or_default();
    let avatar = [
        author.get("avatar_thumb"),
        author.get("avatar_medium"),
        author.get("avatar_larger"),
    ]
    .into_iter()
    .flatten()
    .map(|v| crate::format::first_url(v))
    .find(|url| !url.is_empty())
    .unwrap_or_default();
    let title = {
        let desc = str_at(video, &["desc", "content_title", "title"]);
        if desc.is_empty() {
            aweme_id.clone()
        } else {
            desc
        }
    };
    let width = int_at(&media, &["width"]);
    let height = int_at(&media, &["height"]);
    let width = if width > 0 { width } else { int_at(video, &["width"]) };
    let height = if height > 0 {
        height
    } else {
        int_at(video, &["height"])
    };
    // `json!` 里写裸块 `"uid": { let ..; .. }` 会被宏当成嵌套对象解析，
    // 报 `unexpected end of macro invocation`（CI main 分支就是这么挂的），
    // 所以先算好再传进去。
    let uid = {
        let from_author = str_at(&author, &["uid"]);
        if from_author.is_empty() {
            str_at(video, &["uid"])
        } else {
            from_author
        }
    };
    let content = json!({
        "aweType": 800,
        "content_title": title,
        "cover_height": height,
        "cover_width": width,
        "itemId": aweme_id,
        "cover_url": {
            "url_list": if cover.is_empty() { json!([]) } else { json!([cover]) },
            "uri": media_uri_from_url(&cover),
        },
        "content_thumb": {
            "url_list": if avatar.is_empty() { json!([]) } else { json!([avatar]) },
            "uri": media_uri_from_url(&avatar),
        },
        "uid": uid,
    });
    let conversation = ensure_conversation(client, signer, to_uid).await?;
    let msg_content = serde_json::to_string(&content)?;
    let sent_text = format!("[视频] {title}");
    send_content(client, signer, &conversation, &msg_content, 8, &sent_text).await
}

/// 发送一条表情私信。
///
/// 正文由 [`crate::im_sticker::Sticker::message`] 组好（互动表情的骰子点数/猜拳结果
/// 就是在那里摇的），这里只负责把它推过 `cmd=100` 的同一道闸门。
///
/// `kind = 5` 是表情，与参考实现 `DMAttachment{kind: 5}` 一致。
/// ★ 注意：表情**不需要**走 VOD 上传 —— `SendAttachment` 里 `kind != 5` 才上传，
/// 收集表情的字节本来就在抖音的 CDN 上。
pub async fn send_sticker(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
    sticker: &Value,
    sent_text: &str,
) -> anyhow::Result<Value> {
    let conversation = ensure_conversation(client, signer, to_uid).await?;
    let msg_content = serde_json::to_string(sticker)?;
    let text = if sent_text.trim().is_empty() {
        "[表情]"
    } else {
        sent_text
    };
    send_content(client, signer, &conversation, &msg_content, 5, text).await
}

/// 发送一条任意 `kind` 的私信内容（文本 7 / 分享卡片 8 / 图片 27 / 视频 30 / 文件 150 / 表情 5）。
///
/// 这是 `cmd=100` 的**唯一**发送路径：把消息内容交给它，它负责签名、组帧、
/// 走页面上下文发送、并把服务端判罚翻译成人话。
async fn send_content(
    client: &DouyinClient,
    signer: &RelationSigner,
    conversation: &Value,
    msg_content: &str,
    kind: u32,
    sent_text: &str,
) -> anyhow::Result<Value> {
    let conversation_id = conversation
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let conversation_short_id: u64 = u64_field(conversation, "conversation_short_id");
    let ticket = conversation
        .get("ticket")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let client_message_id = random_uuid();
    let sign_data = format!(
        "content={msg_content}&conversation_id={conversation_id}&conversation_short_id={conversation_short_id}"
    );
    let request_sign = ecdsa_sign(&sign_data, &signer.private_key)?;
    let body = im_proto::send_message_body(
        &conversation_id,
        conversation_short_id,
        &ticket,
        &msg_content,
        &client_message_id,
        now_ms(),
        kind,
    );
    let page_fp = crate::page_proxy::page_fingerprint().await;
    // ★★★ 2026-12-07 决定性修复（第十三处）：`cmd=100` 必须带
    // `identity_security_*` 三个头，否则服务端直接回 20 字节 `{"decision":"KICK"}`
    // 并把会话作废。
    //
    // 取证（逆向真实抖音前端 chunk，`_dy_js/` 98 个文件 18.8MB）：
    //   `_dy_js/42531.e950266a.js` 模块 150531 `h.prototype.prepareRequest`：
    //     `let t = 100===this.cmd
    //              ? Object.assign({}, this.ctx.option.headers, this.ctx.option.sendMessageHeader)
    //              : this.ctx.option.headers;`
    //   ⇒ **只有 cmd===100 才合并 `sendMessageHeader`**，create(609)/get(301) 都没有。
    //   `_dy_js/client-entry~399aacbc.33d618f0.js` @501346 发消息主流程：
    //     `idToken.getIdentitySecurityToken({scene:"web_im"})`
    //       → `{identity_security_param, real_device_id}`
    //       → `updateSendMessageHeaders({identity_security_token: param,
    //                                   identity_security_device_id: device_id,
    //                                   identity_security_aid: "6383"})`
    // 本仓库此前 `grep -rn "identity_security" src/` **零命中**，即该机制完全缺失。
    let identity_headers = identity_security_headers().await;
    // ★★★ 拿不到令牌时必须**直接失败**，绝不能「照发」。
    //
    // 实测（`_imtrace2/3/6/7.log` 与 2026-12-07 复测）：不带这三个头的
    // `/v1/message/send` 一律收到 20 字节 `{"decision":"KICK"}`，且约 60 秒后
    // **整个 60 天会话被服务端作废** —— 用户看到的「提示成功 + 登录掉了」
    // （m00207 / m08963）就是这么来的。所以这里宁可报错也不能发。
    if identity_headers.is_empty() {
        let reason = IDENTITY_FAIL.with(|cell| cell.borrow().clone());
        let hint = match reason.as_str() {
            // ★ 2026-12-10 纠偏：4031 此前被当成「出口 IP 被风控」，实测证伪 ——
            // 同一台机器、同一个页面、同一份 Cookie，只把 `is_from_ttaccountsdk=1`
            // 补上就从 4031 变成 200。现在参数已对齐，正常不该再看到这条；
            // 真出现说明服务端对该会话另有限制，不能再误导用户去关代理。
            "blocked_region" => {
                "抖音拒绝签发私信身份令牌（error_code=4031）。这通常说明该会话的安全\
                 上下文不被信任，请先在设置里重新打开登录窗口完成一次登录，再发送。"
            }
            "need_verify" => {
                "抖音要求先完成一次安全验证。请点「重新登录」在登录窗口里完成滑块验证后再发送。"
            }
            "zt_err" => "抖音风控系统繁忙，请稍等一分钟再试。",
            // 页面里的 GET 根本没送出去（冷启竞态 / 软导航中断）。这是本地瞬态，
            // 与网络出口无关，重试一次即可 —— 不能沿用「换网络」的文案。
            "page_unavailable" => {
                "动作代理页当时还没稳住，取私信身份令牌的请求没发出去（本地瞬态，\
                 与网络出口无关）。请直接再发一次。"
            }
            other => {
                return Err(anyhow::anyhow!(
                    "无法获取私信身份令牌（{other}）。直接发送会被服务端判为风险请求\
                     并作废登录态，已中止本次发送。"
                ))
            }
        };
        anyhow::bail!("{hint}");
    }
    let frame = build_frame(
        signer,
        100,
        &body,
        &request_sign,
        PC_SDK_VERSION,
        PC_BUILD_NUMBER,
        &identity_headers,
        &client.cookie,
        page_fp.as_ref(),
    )?;
    let url = format!("{IMAPI}/v1/message/send");
    // ★★ 2026-12-05 决定性修复（第四处）：**写帧默认不带 signed query**。
    //
    // 独立取证（抓真实 douyin.com 页面自己签出来的 a_bogus，`_cap_abogus.py`）：
    //   真实浏览器 a_bogus 解码后 **188 字节**（base64 尾 `=`）；
    //   我们 `sign::sign_detail` 算出来 **213 字节**（尾 `==`，长度不是 4 的倍数）。
    // 也就是说本仓库的 a_bogus 实现与线上**不是同一个算法**，产出的签名必然被
    // 服务端判伪。带一个错的签名比不带更糟：`/v2/conversation/create` 不带任何
    // signed query 时正常回 `cmd=609 OK`（915 字节 protobuf），而带错的 a_bogus 的
    // `/v1/message/send` 直接收到 20 字节 `{"decision":"KICK"}`，约 60 秒后整个
    // 60 天会话被作废 —— 这正是用户报的「发私信就掉登录」。
    //
    // ★★★ 2026-12-06 决定性修复（第七处）：**写帧默认带签名 query**。
    //
    // 旧默认是「不签名」，理由是当时抓到「真实浏览器 a_bogus 解码后 188 字节、
    // 本仓库算出来 213 字节」。但那个对照本身不成立：**Python 参考实现的
    // `sign_detail` 在同一 UA 下算出来同样 213 字节**（实测：
    // `python len= 213 / head=DfmhQDgDDDDkDD6D5WCLfY3qV31TYQTr0SVkMfCzqnyYROntLL2m9
    //  exYN7zv`），而那个实现长期在生产里发私信成功。也就是说 213 不是「错算法」，
    // 只是与某一次抓到的页面样本用了不同参数（页面样本少了 msToken）。
    //
    // 而「不签名」这条路被实测证明更糟：12:46 与 20:00 两次都在「不带签名 query」
    // 下发出，随后 60 秒内会话被作废。Python 参考实现恰恰是 `with_signed_query=True`
    // （`im_messages.py:196-200`），从未出现过掉登录。所以默认必须与它一致。
    // ★★★ 2026-12-06 回退（第九处）：**写帧默认不带签名 query**（`unwrap_or(false)`）。
    //
    // 与 `sign_mode` 的默认值配套。上面「第七处」把这里改成 `unwrap_or(true)` 是错的：
    // 它让每一次 `message/send` 都带上一个必然错误的 a_bogus，服务端一律回
    // `{"decision":"KICK"}` 并把 60 天会话作废 —— 用户在 23:26 报的
    // 「我自己发消息根本发不出去，发了，登录立马就掉」正是这条路径。
    // 原始默认（不签名）从未触发过 KICK，恢复它。
    let sign_on = std::env::var("BD_IM_SIGN")
        .map(|v| !v.trim().is_empty() && v.trim().to_lowercase() != "off")
        .unwrap_or(false);
    let parsed = post_frame(client, &url, frame, sign_on, true).await?;
    let ack = parsed.get("ack_message").cloned().filter(|v| !v.is_null());
    let message_id = ack
        .as_ref()
        .and_then(|v| v.get("server_message_id"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    Ok(json!({
        "success": true,
        "message": if ack.is_some() { "发送成功" } else { "发送请求已提交，等待私信通道确认" },
        "text": sent_text,
        "kind": kind,
        "client_message_id": client_message_id,
        "message_id": message_id,
        "pending_ack": ack.is_none(),
        "conversation": conversation_json(conversation),
        "raw": parsed,
    }))
}

/// 拉取与某个好友的历史消息。
///
/// ★ 2026-12-11：优先**按 `to_uid` 反查会话**（走 `ensure_conversation`，命中缓存
/// 就是 0 次页面调用），只有拿不到 uid 时才用调用方传进来的会话三元组。
///
/// 原因（实测 `_dm_split.js`）：前端传回来的 `conversation_short_id` 已经丢了精度
/// （7.41e18 经 JS number 四舍五入），拿它去 `get_by_conversation` 一律回
/// `conversation not found`（1771ms 白等）。而按 uid 反查既能拿到**准确**的
/// short_id，又能复用刚发完消息时缓存里的会话，历史加载从 ~1.8s 降到 ~0.6s。
pub async fn get_history(
    client: &DouyinClient,
    signer: &RelationSigner,
    to_uid: &str,
    conversation_id: &str,
    conversation_short_id: u64,
    conversation_type: u32,
    cursor: i64,
) -> anyhow::Result<Value> {
    let (conv_id, short_id, conv_type) = if !to_uid.trim().is_empty() {
        let conversation = ensure_conversation(client, signer, to_uid).await?;
        (
            conversation
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            u64_field(&conversation, "conversation_short_id"),
            conversation
                .get("conversation_type")
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as u32,
        )
    } else if !conversation_id.is_empty() && conversation_short_id > 0 {
        (
            conversation_id.to_string(),
            conversation_short_id,
            if conversation_type > 0 { conversation_type } else { 1 },
        )
    } else {
        return get_recent_user_messages(client, signer, cursor).await;
    };

    let body = im_proto::get_by_conversation_body(&conv_id, short_id, conv_type, cursor, 20);
    let page_fp = crate::page_proxy::page_fingerprint().await;
    let frame = build_frame(
        signer,
        301,
        &body,
        "",
        SDK_VERSION,
        BUILD_NUMBER,
        &[],
        &client.cookie,
        page_fp.as_ref(),
    )?;
    let url = format!("{IMAPI}/v1/message/get_by_conversation");
    let parsed = match post_frame(client, &url, frame, false, false).await {
        Ok(parsed) => parsed,
        Err(err) => {
            // 会话不存在 → 缓存里的那条肯定是坏的（换设备/账号被合并等），清掉，
            // 下一次发送会重新建一次会话。其它错误（网络/风控）不动缓存。
            let text = err.to_string();
            if text.contains("conversation not found") || text.contains("invalid conversation") {
                if !to_uid.trim().is_empty() {
                    forget_conversation(signer, to_uid);
                }
            }
            return Err(err);
        }
    };
    let messages = parsed
        .get("messages")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "success": true,
        "messages": messages,
        "next_cursor": parsed.get("next_cursor").cloned().unwrap_or(json!(0)),
        "has_more": parsed.get("has_more").cloned().unwrap_or(json!(false)),
        "conversation": {
            "conversation_id": conv_id,
            // 字符串输出：7.41e18 超过 2^53，数字形态过一趟 JS 前端就丢精度（见 `u64_field`）。
            "conversation_short_id": short_id.to_string(),
            "conversation_type": conv_type,
        },
    }))
}

/// 「最近消息」聚合接口（`cmd=128`）。
///
/// ★★ 2026-12-11 复测结论：**这条接口在服务端已经不可用了**，而且不是我们签名/
/// 指纹的问题。四条独立证据：
///
///   1. 同一个 `relation_signer`（同一 ticket / ts_sign / client_cert）打
///      `/v1/message/get_by_conversation`（cmd=301）回**正常 protobuf**；
///      打 `/v1/message/get_user_message`（cmd=128）回
///      `{"BaseResp":{},"Header":{},"Method":0,"Service":0}`（50 字节 JSON）。
///      → 签名链路是好的，是这个 cmd 本身被网关挡了。
///   2. 把 Rust 的 body 形状换成 Python 参考实现那份（多一层 `field 1` 包裹）
///      再打，响应逐字相同 → 不是 body 编错。
///   3. 用裸 HTTP 打同一路径、只带空 body，回 `empty token`；带 ticket 就回上面
///      那 50 字节 → 网关认得这个路径，只是拒绝这个 cmd。
///   4. 把 cmd 从 100 暴力试到 340（241 个值）：没有一个返回消息列表，
///      全部是 `2`（空 body）或那 50 字节 JSON。
///
/// 前端也从来没有走过这条路：`Wg()`（`web/assets/index-*.js`）和
/// `Fs()`（`friends-status-view-*.js`）**必定**带 `to_user_id`，所以真正在用的
/// 永远是 cmd=301 的分会话历史。
///
/// 于是这里改成**快速失败 + 可操作提示**，不再为它去冷启动作代理（实测冷启
/// 13.9s，热路径 0.5~1.4s，全是白等）。想要复现旧行为取证可设 `BD_IM_RECENT=1`。
pub async fn get_recent_user_messages(
    client: &DouyinClient,
    signer: &RelationSigner,
    cursor: i64,
) -> anyhow::Result<Value> {
    let legacy = std::env::var("BD_IM_RECENT").ok().as_deref() == Some("1");
    if !legacy {
        anyhow::bail!(
            "「最近消息」聚合接口（cmd=128）已被抖音服务端下线，无法拉取全局最近消息；请指定好友（to_user_id）或会话 id 按会话读取（该路径正常，实测 0.5~1.0s）"
        );
    }
    let body = im_proto::get_user_message_body(cursor);
    let page_fp = crate::page_proxy::page_fingerprint().await;
    let frame = build_frame(
        signer,
        128,
        &body,
        "",
        SDK_VERSION,
        BUILD_NUMBER,
        &[],
        &client.cookie,
        page_fp.as_ref(),
    )?;
    let url = format!("{IMAPI}/v1/message/get_user_message");
    let parsed = post_frame(client, &url, frame, false, false).await?;
    Ok(json!({
        "success": true,
        "messages": parsed.get("messages").cloned().unwrap_or_else(|| json!([])),
        "next_cursor": parsed.get("next_cursor").cloned().unwrap_or(json!(0)),
        "has_more": parsed.get("has_more").cloned().unwrap_or(json!(false)),
        "conversation": Value::Null,
    }))
}

pub fn missing_signer_message() -> &'static str {
    MISSING_SIGNER_MESSAGE
}

// ---------------------------------------------------------------------------
// 好友 JSON 接口（不需要关系签名）
// ---------------------------------------------------------------------------

fn im_headers(cookie: &str, uri: &str) -> HeaderMap {
    let mut headers = common_headers();
    let insert = |headers: &mut HeaderMap, k: &'static str, v: &str| {
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v))
        {
            headers.insert(name, value);
        }
    };
    insert(&mut headers, "cookie", cookie);
    insert(&mut headers, "referer", "https://www.douyin.com/");
    insert(&mut headers, "origin", "https://www.douyin.com");
    insert(&mut headers, "sec-fetch-site", "same-site");
    insert(
        &mut headers,
        "x-secsdk-csrf-token",
        &cookie_value(cookie, "passport_csrf_token").unwrap_or_else(|| "DOWNGRADE".to_string()),
    );
    if let Some(uifid) = cookie_value(cookie, "UIFID") {
        insert(&mut headers, "uifid", &uifid);
    }
    if uri.starts_with("/aweme/v1/web/im/") {
        insert(&mut headers, "sec-ch-ua", &crate::http::action_sec_ch_ua());
        insert(&mut headers, "sec-ch-ua-platform", "\"Windows\"");
    }
    headers
}

async fn im_request(
    client: &DouyinClient,
    uri: &str,
    params_extra: BTreeMap<String, String>,
    body: Option<BTreeMap<String, String>>,
    method: Method,
) -> anyhow::Result<Value> {
    let mut params = common_params();
    for (k, v) in [
        ("update_version_code", "170400"),
        ("version_code", "170400"),
        ("version_name", "17.4.0"),
        ("browser_version", crate::http::action_version().as_str()),
        ("engine_version", crate::http::action_version().as_str()),
        ("round_trip_time", "0"),
    ] {
        params.insert(k.to_string(), v.to_string());
    }
    for (k, v) in params_extra {
        params.insert(k, v);
    }

    let headers = im_headers(&client.cookie, uri);

    // ★★★ 2026-12-07（第十四处，默认关）：这里原来**无条件**给每条读请求都塞一个
    // `a_bogus`。当时 `sign::sign_detail` 还是那套算错的算法（同 UA 下 213 字节，真实
    // 页面 192 字节），带一个「形状对但内容错」的签名比完全不带更容易被风控判成伪造。
    //
    // ★ 2026-12-14：`src/sign.rs` 已按参考项目重写，并用浏览器 oracle 的三条样本做到
    // **逐字节一致**（见 `tests matches_browser_oracle`），所以这个开关可以打开了：
    // 设 `BD_IM_READ_BOGUS=1`。默认仍关，等实测确认后再翻。
    //
    // 顺带修掉一个同源缺陷：原来签名用 `build_query(&params)`（百分号编码），发请求却
    // 走 `.query(&params)`（form 编码，空格变 `+`）—— 两套编码器对空格/`~` 的处理不同，
    // 「签的串」和「发的串」可能不是同一个串。现在统一成：先拼最终串，再按串发。
    let signed_query = if std::env::var("BD_IM_READ_BOGUS").ok().as_deref() == Some("1") {
        let ua = headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(UA);
        let query = sign::build_query(&params);
        let a_bogus = sign::sign_detail(&query, ua);
        Some(format!("{query}&a_bogus={}", sign::query_encode(&a_bogus)))
    } else {
        None
    };

    let url = match signed_query.as_deref() {
        Some(query) => format!("{IM_HOST}{uri}?{query}"),
        None => format!("{IM_HOST}{uri}"),
    };
    let builder = if method == Method::POST {
        client
            .http
            .post(&url)
            .form(&body.unwrap_or_default().into_iter().collect::<Vec<_>>())
    } else {
        client.http.get(&url)
    };
    let builder = if signed_query.is_some() {
        builder
    } else {
        builder.query(&params.into_iter().collect::<Vec<_>>())
    };
    let resp = builder.headers(headers).send().await?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if status != 200 || text.is_empty() {
        anyhow::bail!("IM 接口请求失败（HTTP {status}）");
    }
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    let status_code = value.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
    if status_code != 0 {
        let message = value
            .get("status_msg")
            .or_else(|| value.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("IM 接口返回错误");
        anyhow::bail!("{message}");
    }
    Ok(value)
}

/// 普通 GET JSON 读取（走 `www-hj.douyin.com`，与其它 IM 读接口同一套头）。
///
/// 上传授权（`/aweme/v1/web/im/upload/config/v2`）是**普通 JSON**，不是 protobuf，
/// 但必须与 IM 读接口带同一套 `sec-ch-ua`/csrf/UIFID 头 —— 它是「这个页面发起的」的
/// 凭据，换一套头就换了一个设备身份。参考项目 `callWithLogin` 走的也是通用路径。
pub async fn get_json(client: &DouyinClient, uri: &str) -> anyhow::Result<Value> {
    im_request(client, uri, BTreeMap::new(), None, Method::GET).await
}

/// 带额外 query 的 IM 读接口（表情目录那三个端点要靠它覆盖 `aid`）。
///
/// `params_extra` 在 `common_params` **之后**插入，所以能盖掉默认的 `aid=6383` ——
/// 收藏表情/互动表情只认 App 的 `aid=1128`，用 web 的会回空。
pub(crate) async fn get_json_with_params(
    client: &DouyinClient,
    uri: &str,
    params: BTreeMap<String, String>,
) -> anyhow::Result<Value> {
    im_request(client, uri, params, None, Method::GET).await
}

/// 分享面板好友（spotlight relation 原始响应）。
pub async fn spotlight_relations(client: &DouyinClient, count: u32) -> anyhow::Result<Value> {
    let mut params = BTreeMap::new();
    params.insert("count".into(), count.clamp(1, 100).to_string());
    params.insert("source".into(), "coldup".into());
    params.insert("max_time".into(), now_ms().to_string());
    params.insert("min_time".into(), "0".into());
    params.insert("need_remove_share_panel".into(), "true".into());
    params.insert("need_sorted_info".into(), "true".into());
    params.insert("with_fstatus".into(), "1".into());
    im_request(
        client,
        "/aweme/v1/web/im/spotlight/relation/",
        params,
        None,
        Method::GET,
    )
    .await
}

/// 用户资料（昵称/头像）。
pub async fn user_info(client: &DouyinClient, sec_user_ids: &[String]) -> anyhow::Result<Value> {
    let mut body = BTreeMap::new();
    body.insert(
        "sec_user_ids".into(),
        serde_json::to_string(sec_user_ids).unwrap_or_else(|_| "[]".into()),
    );
    im_request(
        client,
        "/aweme/v1/web/im/user/info/",
        BTreeMap::new(),
        Some(body),
        Method::POST,
    )
    .await
}

/// 在线状态。
pub async fn active_status(
    client: &DouyinClient,
    sec_user_ids: &[String],
    conv_ids: &[String],
) -> anyhow::Result<Value> {
    let mut body = BTreeMap::new();
    body.insert(
        "conv_ids".into(),
        serde_json::to_string(conv_ids).unwrap_or_else(|_| "[]".into()),
    );
    body.insert(
        "sec_user_ids".into(),
        serde_json::to_string(sec_user_ids).unwrap_or_else(|_| "[]".into()),
    );
    body.insert("source".into(), "heartbeat".into());
    im_request(
        client,
        "/aweme/v1/web/im/user/active/status/",
        BTreeMap::new(),
        Some(body),
        Method::POST,
    )
    .await
}

/// IM 设备标识（WebSocket 接入用）。
/// 补齐设备身份 Cookie（`ttwid` / `odin_tt`）。
///
/// 登录窗口只能读到非 HttpOnly 的 Cookie，`ttwid` 这类浏览器级设备标识读不到；
/// 而 `/aweme/v1/web/query/user`（取 IM device_id）必须带 `ttwid`，否则返回
/// `status_code: 12, DeviceId 异常`。这里直接访问首页，从响应的 `Set-Cookie` 捡回来。
pub async fn prime_device_cookies(cookie: &str) -> String {
    const NEEDED: [&str; 2] = ["ttwid", "odin_tt"];
    let missing: Vec<&str> = NEEDED
        .into_iter()
        .filter(|name| cookie_value(cookie, name).is_none())
        .collect();
    if missing.is_empty() {
        return cookie.to_string();
    }

    let Ok(client) = DouyinClient::new(cookie.to_string()) else {
        return cookie.to_string();
    };
    let response = client
        .http
        .get("https://www.douyin.com/")
        .headers(common_headers())
        .header("cookie", cookie)
        .send()
        .await;
    let Ok(response) = response else {
        return cookie.to_string();
    };

    let mut merged = cookie.to_string();
    for value in response.headers().get_all("set-cookie") {
        let Ok(text) = value.to_str() else { continue };
        // 只取 `.douyin.com` 作用域的 Cookie 头一段，属性部分丢弃。
        let head = text.split(';').next().unwrap_or("").trim();
        let Some((name, val)) = head.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if val.is_empty() || !NEEDED.contains(&name) {
            continue;
        }
        if cookie_value(&merged, name).is_some() {
            continue;
        }
        merged.push_str(&format!("; {name}={val}"));
    }
    merged
}

pub async fn device_id(client: &DouyinClient) -> Option<String> {
    let mut params = BTreeMap::new();
    params.insert("publish_video_strategy_type".into(), "2".into());
    let value = im_request(
        client,
        "/aweme/v1/web/query/user",
        params,
        None,
        // ★ 2026-11-21 [e79fa660 修复]：Python 参考实现（`common_request` 默认 GET）
        // 用 GET 取 device_id，Rust 原来用 POST（空表单体）→ 服务端返回
        // `status_code:12 参数不合法`式错误、WS 实时接收永远起不来。
        // 实测 GET 返 `status_code:0, id=<16 位>`，WS 链路由此打通。
        Method::GET,
    )
    .await
    .ok()?;
    value
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

fn str_at(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(|v| v.as_str()) {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
    }
    String::new()
}

fn int_at(value: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        let Some(field) = value.get(*key) else { continue };
        // 抖音的 64 位 id 有时是数字、有时被序列化成字符串，两种都要认。
        if let Some(num) = field.as_i64() {
            return num;
        }
        if let Some(num) = field.as_u64() {
            return num as i64;
        }
        if let Some(text) = field.as_str() {
            if let Ok(num) = text.trim().parse::<i64>() {
                return num;
            }
        }
    }
    0
}

/// 递归收集响应里所有带 `sec_uid` 的对象（与 Python `collect_sec_uid_records` 等价）。
fn collect_sec_uid_records(value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            let sec_uid = str_at(value, &["sec_uid", "sec_user_id", "secUid"]);
            if sec_uid.starts_with("MS4w") {
                out.push((sec_uid, value.clone()));
            }
            for child in map.values() {
                collect_sec_uid_records(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_sec_uid_records(item, out);
            }
        }
        _ => {}
    }
}

/// 把 spotlight 原始响应归一化成分享面板好友列表（与 Python `normalize_share_friends` 对齐）。
pub fn normalize_share_friends(response: &Value, limit: usize) -> Vec<Value> {
    use crate::format::first_url;

    let mut users: Vec<(String, Value)> = Vec::new();
    if let Some(list) = response.get("followings").and_then(|v| v.as_array()) {
        for item in list {
            let sec_uid = str_at(item, &["sec_uid", "sec_user_id"]);
            if sec_uid.is_empty() || users.iter().any(|(uid, _)| uid == &sec_uid) {
                continue;
            }
            users.push((sec_uid, item.clone()));
        }
    }

    // 最近分享元数据：conv_id / conv_type / 分享天数 / 最后分享时间。
    let mut recent: Vec<(String, Value)> = Vec::new();
    for key in [
        "mix_recent_share_day_sort",
        "mix_recent_share_users",
        "single_recent_share_users",
    ] {
        let Some(list) = response.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for item in list {
            let sec_uid = str_at(item, &["sec_uid", "sec_user_id"]);
            if sec_uid.is_empty() {
                continue;
            }
            let mut meta = json!({ "is_recent_share": true });
            let conv_id = str_at(item, &["conv_id"]);
            if !conv_id.is_empty() {
                meta["conv_id"] = json!(conv_id);
            }
            if item.get("conv_type").is_some() {
                meta["conv_type"] = json!(int_at(item, &["conv_type"]));
            }
            if item.get("share_day_cnt").is_some() {
                meta["share_day_count"] = json!(int_at(item, &["share_day_cnt"]));
            }
            let stamp = int_at(item, &["last_share_timestamp", "timestamp"]);
            if stamp > 0 {
                meta["last_share_timestamp"] = json!(stamp);
            }
            match recent.iter_mut().find(|(uid, _)| uid == &sec_uid) {
                Some(slot) => {
                    for (k, v) in meta.as_object().cloned().unwrap_or_default() {
                        slot.1[k] = v;
                    }
                }
                None => recent.push((sec_uid, meta)),
            }
        }
    }

    // 会话列表里 conv_type == 0 的好友排最前。
    let mut ordered: Vec<String> = Vec::new();
    if let Some(sorted) = response.get("sorted_info").and_then(|v| v.as_array()) {
        for item in sorted {
            if int_at(item, &["conv_type"]) != 0 {
                continue;
            }
            let sec_uid = str_at(item, &["sec_uid", "sec_user_id"]);
            if !sec_uid.is_empty() && !ordered.contains(&sec_uid) {
                ordered.push(sec_uid);
            }
        }
    }
    for (sec_uid, _) in &users {
        if !ordered.contains(sec_uid) {
            ordered.push(sec_uid.clone());
        }
    }

    let mut friends: Vec<Value> = Vec::new();
    for sec_uid in ordered {
        let Some((_, user)) = users.iter().find(|(uid, _)| uid == &sec_uid) else {
            continue;
        };
        let uid = int_at(user, &["uid", "user_id"]);
        let nickname = str_at(user, &["nickname", "remark_name", "unique_id", "short_id"]);
        if nickname.is_empty() {
            continue;
        }
        let mut friend = json!({
            "uid": if uid > 0 { uid.to_string() } else { String::new() },
            "sec_uid": sec_uid,
            "nickname": nickname,
            "avatar_thumb": first_url(user.get("avatar_thumb").unwrap_or(&Value::Null)),
            "avatar_medium": first_url(
                user.get("avatar_medium")
                    .or_else(|| user.get("avatar_168x168"))
                    .unwrap_or(&Value::Null)
            ),
            "unique_id": str_at(user, &["unique_id"]),
            "short_id": str_at(user, &["short_id"]),
            "follow_status": int_at(user, &["follow_status"]),
            "follower_status": int_at(user, &["follower_status"]),
            "is_recent_share": false,
        });
        if let Some((_, meta)) = recent.iter().find(|(uid, _)| uid == &sec_uid) {
            for (k, v) in meta.as_object().cloned().unwrap_or_default() {
                friend[k] = v;
            }
        }
        friends.push(friend);
        if friends.len() >= limit {
            break;
        }
    }
    friends
}

/// 从 spotlight 响应里挑出分享面板的 sec_uid 顺序表。
pub fn share_sorted_sec_uids(response: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(sorted) = response.get("sorted_info").and_then(|v| v.as_array()) else {
        return out;
    };
    for item in sorted {
        let sec_uid = str_at(item, &["sec_uid", "sec_user_id"]);
        if sec_uid.is_empty() || out.contains(&sec_uid) {
            continue;
        }
        if int_at(item, &["conv_type"]) == 0 {
            out.insert(0, sec_uid);
        } else {
            out.push(sec_uid);
        }
    }
    out
}

/// 递归收集响应里所有带 sec_uid 的对象（供 handler 直接使用）。
pub fn sec_uid_records(value: &Value) -> Vec<Value> {
    let mut records: Vec<(String, Value)> = Vec::new();
    collect_sec_uid_records(value, &mut records);
    records.into_iter().map(|(_, record)| record).collect()
}

/// 把 spotlight 里的「最近互动」记录归一成前端用的形状。
///
/// 前端好友列表要展示「火花」天数（`share_day_count`，即连续聊天天数）和会话号，
/// 所以这里不能只留时间戳。
fn interaction_record(sec_uid: &str, stamp: i64, record: &Value) -> Value {
    let mut out = json!({
        "sec_uid": sec_uid,
        "last_share_timestamp": stamp,
        "is_recent_share": true,
    });
    let share_day_count = int_at(
        record,
        &["share_day_cnt", "share_day_count", "consecutive_chat_days"],
    );
    if share_day_count > 0 {
        out["share_day_count"] = json!(share_day_count);
    }
    let conv_id = str_at(record, &["conv_id", "conversation_id"]);
    if !conv_id.is_empty() {
        out["conv_id"] = json!(conv_id);
    }
    if record.get("conv_type").is_some() {
        out["conv_type"] = json!(int_at(record, &["conv_type"]));
    }
    out
}

/// 合并两条互动记录：时间取最大，火花/会话号/类型取「有值的那一条」。
fn merge_interaction(target: &mut Value, incoming: &Value, stamp: i64) {
    target["sec_uid"] = incoming.get("sec_uid").cloned().unwrap_or(Value::Null);
    target["is_recent_share"] = json!(true);
    target["last_share_timestamp"] = json!(stamp);
    for key in ["share_day_count", "conv_id"] {
        let incoming_has = incoming
            .get(key)
            .map(|value| match value {
                Value::String(text) => !text.is_empty(),
                Value::Number(number) => number.as_i64().unwrap_or(0) > 0,
                _ => false,
            })
            .unwrap_or(false);
        if !incoming_has {
            continue;
        }
        let target_missing = match target.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.is_empty(),
            Some(Value::Number(number)) => number.as_i64().unwrap_or(0) <= 0,
            _ => true,
        };
        if target_missing {
            target[key] = incoming[key].clone();
        }
    }
    if target.get("conv_type").is_none() {
        if let Some(conv_type) = incoming.get("conv_type") {
            target["conv_type"] = conv_type.clone();
        }
    }
}

/// 从 spotlight 响应里提取「最近互动」列表（sec_uid + 最后互动时间 + 火花天数）。
pub fn recent_interactions(response: &Value) -> Vec<Value> {
    let mut records: Vec<(String, Value)> = Vec::new();
    collect_sec_uid_records(response, &mut records);
    let mut best: Vec<(String, i64, Value)> = Vec::new();
    for (sec_uid, record) in records {
        let stamp = int_at(
            &record,
            &["last_share_timestamp", "timestamp", "latest_message_at"],
        );
        if stamp <= 0 {
            continue;
        }
        let stamp = if stamp < 1_000_000_000_000 {
            stamp * 1000
        } else {
            stamp
        };
        // 同一个好友会在 spotlight 里出现多次（最近分享 / 会话列表 / 排序信息），
        // 火花天数和 conv_id 往往只挂在其中某一条上，所以按字段合并而不是整条替换。
        let candidate = interaction_record(&sec_uid, stamp, &record);
        match best.iter_mut().find(|(uid, _, _)| uid == &sec_uid) {
            Some(slot) => {
                if stamp > slot.1 {
                    slot.1 = stamp;
                }
                merge_interaction(&mut slot.2, &candidate, slot.1);
            }
            None => best.push((sec_uid.clone(), stamp, candidate)),
        }
    }
    best.into_iter().map(|(_, _, value)| value).collect()
}

/// 从 spotlight 响应里收集好友 sec_uid（最多 `limit` 个）。
pub fn spotlight_sec_user_ids(response: &Value, limit: usize) -> Vec<String> {
    let mut records: Vec<(String, Value)> = Vec::new();
    collect_sec_uid_records(response, &mut records);
    let mut ids: Vec<String> = Vec::new();
    for (sec_uid, _) in records {
        if ids.contains(&sec_uid) {
            continue;
        }
        ids.push(sec_uid);
        if ids.len() >= limit {
            break;
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kick_json_is_rejected_not_parsed_as_proto() {
        // 服务端判罚返回的真实字节（`_imtrace2.log`）。必须先被识别成失败，
        // 否则 parse_response 会把所有字段解析成默认值、进而被当成「发送成功」。
        let raw = br#"{"decision": "KICK"}"#;
        let err = reject_non_proto_response(raw, "https://imapi.douyin.com/v1/message/send")
            .expect_err("KICK 必须被判定为失败");
        let text = err.to_string();
        assert!(text.contains("KICK"), "错误信息要带上 KICK 便于排查：{text}");
        assert!(
            text.contains("登录态已被作废"),
            "必须提示用户登录态已作废，否则他会继续点发送：{text}"
        );
    }

    /// 读帧被判 JSON 拒绝时文案要写「读取」，不能写「写入」——
    /// 用户在看历史消息，提示他「服务端拒绝写入」会把人带到发送链路去查。
    #[test]
    fn read_frame_rejection_says_read_not_write() {
        let raw = br#"{"BaseResp":{},"Header":{},"Method":0,"Service":0}"#;
        let err = reject_non_proto_response_with_direction(raw, "u", false)
            .expect_err("空 BaseResp 必须判失败");
        let text = err.to_string();
        assert!(text.contains("读取"), "读帧要提示「读取」：{text}");
        assert!(!text.contains("写入"), "读帧不该提示「写入」：{text}");
    }

    /// 写帧保持原文案（历史日志/文档都按这句查），并保留 KICK 专属提示。
    #[test]
    fn write_frame_rejection_keeps_write_wording() {
        let raw = br#"{"decision":"PASS"}"#;
        let text = reject_non_proto_response_with_direction(raw, "u", true)
            .expect_err("必须判失败")
            .to_string();
        assert!(text.contains("拒绝写入"), "写帧文案不能变：{text}");
    }

    #[test]
    fn unknown_json_is_rejected() {
        let raw = br#"{"decision":"PASS"}"#;
        assert!(reject_non_proto_response(raw, "u").is_err());
    }

    #[test]
    fn empty_or_binary_response_is_not_rejected() {
        // 正常 protobuf 帧可能含任意字节，不能因为「不是 JSON」就报错。
        assert!(reject_non_proto_response(b"", "u").is_ok());
        assert!(reject_non_proto_response(&[0x08, 0x00, 0x10, 0x00], "u").is_ok());
    }

    #[test]
    fn normalize_content_reads_text() {
        let raw = r#"{"mention_users":[],"aweType":700,"richTextInfos":[],"text":"你好"}"#;
        assert_eq!(normalize_content(raw), "你好");
    }

    #[test]
    fn normalize_content_filters_control_message() {
        let raw = r#"{"command_type":1}"#;
        assert_eq!(normalize_content(raw), "");
    }

    #[test]
    fn normalize_content_keeps_plain_text() {
        assert_eq!(normalize_content("hello"), "hello");
    }

    #[test]
    fn normalize_content_labels_share_card() {
        let raw = r#"{"aweType":800,"itemId":"7412","content_title":"一只猫"}"#;
        assert_eq!(normalize_content(raw), "[视频] 一只猫");
    }

    #[test]
    fn normalize_content_labels_comment_card() {
        let raw = r#"{"itemId":"7412","content_title":"一只猫","comment":"好可爱"}"#;
        assert_eq!(normalize_content(raw), "[评论] 好可爱");
    }

    #[test]
    fn normalize_content_labels_image_and_sticker() {
        let image = r#"{"aweType":2702,"resource_url":{"oid":"a","skey":"b"}}"#;
        assert_eq!(normalize_content(image), "[图片]");
        let sticker = r#"{"aweType":507,"display_name":"小猫点头"}"#;
        assert_eq!(normalize_content(sticker), "[表情] 小猫点头");
    }

    #[test]
    fn media_uri_strips_cdn_prefix_and_template() {
        assert_eq!(
            media_uri_from_url("https://p3-sign.douyinpic.com/aweme/obj/abc~tplv-dy-aweme-images.jpeg?x=1"),
            "obj/abc"
        );
        assert_eq!(media_uri_from_url(""), "");
        assert_eq!(media_uri_from_url("https://p3/img/def.webp"), "def");
    }

    /// 签名材料可以缓存，但「我是谁」必须以已登录账号为准：
    /// 否则用旧 uid 建会话，服务端回 INVALID_REQUEST（私信发不出去）。
    #[test]
    fn resolve_signer_overrides_stale_uid_with_current_profile() {
        let mut config = Config::default();
        config.current_user_profile = json!({ "uid": 1091189360050631u64, "nickname": "小水怪" });
        config.relation_signer = Some(json!({
            "ticket": "hash.abc",
            "ts_sign": "ts.2.def",
            "client_cert": "pub.xyz",
            "private_key": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
            "uid": "4254423470322595",
        }));

        let signer = resolve_signer(&config).expect("签名材料齐全应当解析成功");
        assert_eq!(signer.uid, "1091189360050631");
        // 其余字段不能被顺手改掉。
        assert_eq!(signer.ticket, "hash.abc");
        assert_eq!(signer.ts_sign, "ts.2.def");
    }

    #[test]
    fn resolve_signer_keeps_uid_when_profile_missing() {
        let mut config = Config::default();
        config.relation_signer = Some(json!({
            "ticket": "hash.abc",
            "ts_sign": "ts.2.def",
            "client_cert": "pub.xyz",
            "private_key": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
            "uid": "4254423470322595",
        }));

        let signer = resolve_signer(&config).expect("签名材料齐全应当解析成功");
        assert_eq!(signer.uid, "4254423470322595");
    }

    #[test]
    fn current_uid_of_reads_number_and_string() {
        let mut config = Config::default();
        config.current_user_profile = json!({ "uid": "1091189360050631" });
        assert_eq!(current_uid_of(&config), "1091189360050631");
        config.current_user_profile = json!({ "uid": 1091189360050631u64 });
        assert_eq!(current_uid_of(&config), "1091189360050631");
        config.current_user_profile = json!({});
        assert_eq!(current_uid_of(&config), "");
    }

    #[test]
    fn share_sorted_puts_conv_type_zero_first() {
        let response = json!({
            "sorted_info": [
                {"sec_uid": "MS4wA", "conv_type": 1},
                {"sec_uid": "MS4wB", "conv_type": 0},
            ]
        });
        assert_eq!(share_sorted_sec_uids(&response), vec!["MS4wB", "MS4wA"]);
    }

    /// ★ 2026-12-05 回归锁：帧内身份字段必须来自页面真实指纹，不能是 Mac 硬编码。
    /// 旧代码把 `user_agent` 写成 Mac + Chrome/148，而请求头实际发出 Windows + Edge/158，
    /// 同一帧里两套身份 ⇒ 服务端判伪 ⇒ 写私信后会话被作废。
    fn fp_of(ua: &str, platform: &str, w: u32, h: u32, lang: &str) -> crate::page_proxy::PageFingerprint {
        crate::page_proxy::PageFingerprint {
            user_agent: ua.to_string(),
            platform: platform.to_string(),
            cores: 8,
            mem: 16,
            screen_w: w,
            screen_h: h,
            lang: lang.to_string(),
        }
    }

    #[test]
    fn frame_headers_follow_page_fingerprint() {
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
        let fp = fp_of(ua, "Win32", 1536, 864, "zh-CN");
        let headers = im_common_headers("sessionid=x; s_v_web_id=verify_abc", Some(&fp));
        let get = |k: &str| {
            headers
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        };
        assert_eq!(get("user_agent"), ua, "帧内 UA 必须等于页面真实 UA");
        assert_eq!(get("browser_platform"), "Win32");
        assert_eq!(get("screen_width"), "1536");
        assert_eq!(get("screen_height"), "864");
        assert!(
            get("browser_version").contains("Edg/158.0.0.0"),
            "browser_version 必须带真实版本：{}",
            get("browser_version")
        );
        assert!(
            !get("user_agent").contains("Macintosh"),
            "帧内 UA 不允许残留 Mac 指纹"
        );
    }

    #[test]
    fn frame_headers_never_hardcode_mac() {
        // 无指纹时退回常量，但常量本身也必须是 Windows（不能是 Mac）。
        let headers = im_common_headers("s_v_web_id=verify_abc", None);
        let ua = headers
            .iter()
            .find(|(k, _)| k == "user_agent")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(ua.contains("Windows NT"), "兜底 UA 必须是 Windows：{ua}");
        assert!(!ua.contains("Macintosh"), "兜底 UA 不允许是 Mac：{ua}");
    }

    /// 一致性回归锁（2026-12-05「发私信烧登录态」根因）。
    ///
    /// 一次写帧里出现身份的地方有四处，必须全是同一套：
    ///   1. `a_bogus` 签名用的 UA（`post_frame` 里 `sign_detail` 的入参）
    ///   2. HTTP 请求头 `user-agent`
    ///   3. 帧内 `headers` 的 `user_agent` / `browser_platform` / `browser_version`
    ///   4. 页面 fetch 时浏览器真正发出的 UA（不可被脚本覆盖，只能是页面自己的）
    ///
    /// 前三处都由 `im_common_headers` / `post_frame` 从**同一个** `PageFingerprint`
    /// 派生，第四处就是那个指纹的来源。任何一处写死别套身份都会被服务端判伪，
    /// 表现为写操作返回空帧、几十秒后整个会话被作废。
    #[test]
    fn frame_identity_is_single_sourced() {
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
        let fp = fp_of(ua, "Win32", 1536, 864, "zh-CN");
        let headers = im_common_headers("sessionid=x; s_v_web_id=verify_abc", Some(&fp));
        let get = |k: &str| {
            headers
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        };
        // 帧内 UA 必须逐字节等于指纹 UA（不是「包含」，是「等于」）。
        assert_eq!(get("user_agent"), ua);
        // browser_version 与 Python 参考实现同构：完整 UA 串。
        assert_eq!(get("browser_version"), ua);
        // browser_name 与 Python 参考实现一致。
        assert_eq!(get("browser_name"), "Mozilla");
        // 平台必须与 UA 里的 Windows 一致。
        assert_eq!(get("browser_platform"), "Win32");
        // 屏幕参数来自指纹而不是写死。
        assert_eq!(get("screen_width"), "1536");
        assert_eq!(get("screen_height"), "864");
        // 帧内绝不能出现与 Windows UA 矛盾的 Mac 身份。
        assert!(!get("user_agent").contains("Macintosh"));
        assert!(!get("browser_platform").contains("MacIntel"));
    }

    /// 指纹变化时，帧内每一个身份字段都要跟着变（防「只有 UA 跟着变」的半修复）。
    #[test]
    fn frame_identity_tracks_fingerprint_changes() {
        let ua_a = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
        let ua_b = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0";
        let pick = |fp: &crate::page_proxy::PageFingerprint, k: &str| -> String {
            im_common_headers("s_v_web_id=verify_abc", Some(fp))
                .into_iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v)
                .unwrap_or_default()
        };
        let fp_a = fp_of(ua_a, "Win32", 1536, 864, "zh-CN");
        let fp_b = fp_of(ua_b, "Win32", 1920, 1080, "en-US");
        assert_eq!(pick(&fp_a, "user_agent"), ua_a);
        assert_eq!(pick(&fp_b, "user_agent"), ua_b);
        assert_eq!(pick(&fp_a, "screen_width"), "1536");
        assert_eq!(pick(&fp_b, "screen_width"), "1920");
        assert_eq!(pick(&fp_a, "screen_height"), "864");
        assert_eq!(pick(&fp_b, "screen_height"), "1080");
        assert_eq!(pick(&fp_a, "browser_language"), "zh-CN");
        assert_eq!(pick(&fp_b, "browser_language"), "en-US");
    }

    /// 回归锁：**绝不伪造 msToken**（2026-12-05 会话被 KICK 的根因）。
    ///
    /// 实测服务端原始响应：带随机 msToken 的 `/v1/message/send` 回
    /// `{"decision": "KICK"}`，60 秒后整个 60 天会话作废；同一会话里不带
    /// signed query 的 `/v2/conversation/create` 正常回 `cmd=609 OK`。
    ///
    /// 所以签名 query 里 msToken 只能来自 Cookie 真值，没有就不带。
    #[test]
    fn signed_query_never_forges_ms_token() {
        let src = include_str!("im.rs");
        // 只看测试模块之前的生产代码（测试源码自己会提到禁用写法）。
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        // 不允许再出现「用随机串填 msToken」的写法。
        for banned in [
            "unwrap_or_else(|| random_hex(107))",
            "random_hex(107)",
            "rand_token(107)",
        ] {
            assert!(
                !prod.contains(banned),
                "签名 query 不允许伪造 msToken，发现禁用写法：{banned}"
            );
        }
        // 必须存在「从 cookie 取 msToken，非空才插入」的分支。
        assert!(
            prod.contains("cookie_value(&client.cookie, \"msToken\")"),
            "msToken 必须从 Cookie 读取真值"
        );
        // 插入前必须判空（空串也不能带）。
        let block = prod
            .split("if let Some(ms_token) = cookie_value(&client.cookie, \"msToken\")")
            .nth(1)
            .unwrap_or("");
        assert!(
            block.contains("!ms_token.is_empty()"),
            "msToken 为空时不允许插入 query"
        );
    }
}
