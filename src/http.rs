//! 抖音 HTTP 客户端：公共参数/请求头注入、a_bogus 签名、响应判定。

use crate::sign;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Response};
use serde_json::Value;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 浏览器 User-Agent。
///
/// 必须与应用里真实的 WebView2 完全一致（Windows + Edge 157）。之前这里是
/// Mac + Edge 145，而登录窗/主窗都是 Win + `Chrome/157.0.0.0 Edg/157.0.0.0`，
/// 同一个 `sessionid` 在「Mac 指纹」和「Windows 指纹」之间来回使用，抖音侧会
/// 判成会话被盗用：先要求滑块，再把会话降级成未登录（m29030）。
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
pub const HOST: &str = "https://www.douyin.com";

/// 关系动作（点赞/收藏/关注/评论）专用的 User-Agent。
///
/// 抖音的动作接口是按 UA 分桶布防的：`commit/item/digg`、`aweme/collect`、
/// `comment/digg`、`commit/follow/user` 这一族只认 Chrome/148 这条 UA 的
/// a_bogus（用读接口那条 Edge/145 算出来的签名会被判 Signature Invalid）。
pub const ACTION_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
pub const ACTION_HOST: &str = "https://www-hj.douyin.com";

/// 从 `ACTION_UA` 里取浏览器主版本（如 `157`）。
///
/// ★ 2026-12-05 根因修复：`a_bogus` 的字节 42/43 是 **UA 的 SM3 哈希**（`sign.rs`），
/// 所以「签名用的 UA」与「请求头 UA」与「query 里的 browser_version / sec-ch-ua」
/// 必须是同一套身份。旧代码用 `ACTION_UA`(157/Edge) 签名、请求头也是它，却把
/// query 写成 `browser_platform=MacIntel` / `browser_version=148.0.0.0` /
/// `sec-ch-ua v="148" "Google Chrome"` / `sec-ch-ua-platform "macOS"` ——
/// 同一个请求里两套身份，服务端必然判伪。
pub fn action_major() -> &'static str {
    ACTION_UA
        .split("Chrome/")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or("158")
}

/// `ACTION_UA` 对应的完整版本号（`157.0.0.0`）。
pub fn action_version() -> String {
    format!("{}.0.0.0", action_major())
}

/// `sec-ch-ua`：必须与 `ACTION_UA` 一致（Edge 品牌 + Chromium 同版本）。
pub fn action_sec_ch_ua() -> String {
    let major = action_major();
    format!("\"Not:A-Brand\";v=\"99\", \"Microsoft Edge\";v=\"{major}\", \"Chromium\";v=\"{major}\"")
}

/// webSign 签名用的固定盐（逆向自页面 `webSignUrl` 的字节码常量表）。
const WEB_SIGN_SALT: &str = "A96D855A08C0A9707F8BEF0D9A527E4E";

/// 抖音 web 端通用参数（与 Python 版保持一致）。
pub fn common_params() -> BTreeMap<String, String> {
    let mut p = BTreeMap::new();
    for (k, v) in [
        ("device_platform", "webapp"),
        ("aid", "6383"),
        ("channel", "channel_pc_web"),
        ("update_version_code", "0"),
        ("pc_client_type", "1"),
        ("version_code", "190600"),
        ("version_name", "19.6.0"),
        ("cookie_enabled", "true"),
        ("screen_width", "1536"),
        ("screen_height", "864"),
        ("browser_language", "zh-CN"),
        ("browser_platform", "Win32"),
        ("browser_name", "Edge"),
        ("browser_version", "158.0.0.0"),
        ("browser_online", "true"),
        ("engine_name", "Blink"),
        ("engine_version", "158.0.0.0"),
        ("os_name", "Windows"),
        ("os_version", "10"),
        ("cpu_core_num", "8"),
        ("device_memory", "16"),
        ("platform", "PC"),
        ("downlink", "10"),
        ("effective_type", "4g"),
        ("round_trip_time", "50"),
        ("pc_libra_divert", "Windows"),
        ("support_h265", "1"),
        ("support_dash", "1"),
        ("disable_rs", "0"),
        ("need_filter_settings", "1"),
        ("list_type", "single"),
    ] {
        p.insert(k.to_string(), v.to_string());
    }
    p
}

/// 通用请求头。
pub fn common_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    let pairs = [
        ("user-agent", UA),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
        ("sec-ch-ua-platform", "\"Windows\""),
        ("sec-ch-ua-mobile", "?0"),
        ("referer", "https://www.douyin.com/"),
        ("priority", "u=1, i"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("accept", "application/json, text/plain, */*"),
    ];
    for (k, v) in pairs {
        h.insert(
            HeaderName::from_static(k),
            HeaderValue::from_str(v).unwrap_or(HeaderValue::from_static("")),
        );
    }
    // `sec-ch-ua` 必须与 `UA` / `ACTION_UA` 同版本，否则同一个请求里会同时出现
    // 两个浏览器版本（旧实现硬编码 157/148，与签名 UA 不一致就会被判伪）。
    if let Ok(value) = HeaderValue::from_str(&action_sec_ch_ua()) {
        h.insert(HeaderName::from_static("sec-ch-ua"), value);
    }
    h
}

/// 解一个「B64（值本身可能还 url-encode 过）→ JSON」的 Cookie 值。
///
/// 抖音把 `bd_ticket_guard_server_data` / `bd_ticket_guard_client_data` 这类结构存成
/// base64，并且值还做过 url-encode，所以两种形态都要试；补 `=` 是因为有的位置
/// 会把尾部 padding 吃掉。
fn decode_b64_json(raw: &str) -> Option<serde_json::Value> {
    let unquoted = urlencoding::decode(raw)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| raw.to_string());
    let mut text = unquoted.trim().to_string();
    while text.len() % 4 != 0 {
        text.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.as_bytes())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn rand_token(len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut seed = now_ms() as u64 ^ (std::process::id() as u64) << 32;
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let idx = ((seed >> 33) as usize) % CHARS.len();
        out.push(CHARS[idx] as char);
    }
    out
}

/// 请求结果：成功与否由 body 语义决定，网络层错误单独用 Err 返回。
pub struct ApiResponse {
    pub status: u16,
    pub body: Value,
    /// 需要完成验证（滑块/登录页）。
    pub need_verify: bool,
    pub need_login: bool,
    /// 被抖音风控拦截（如 Argus 签名校验失败）。既不是没登录，也不是要验证 ——
    /// 让用户去登录/验证是白费力气，必须单独区分，前端才能给对提示。
    pub blocked: bool,
    pub verify_url: Option<String>,
}

impl ApiResponse {
    pub fn is_success(&self) -> bool {
        !self.need_verify
            && !self.need_login
            && !self.blocked
            && self.body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0) == 0
    }

    /// 这个响应需不需要走「认证类」错误分支（未登录 / 要验证 / 被风控拦截）。
    ///
    /// 以前各处直接写 `resp.need_login || resp.need_verify`。后来加了 `blocked`
    /// 这个第三类，漏改就会掉进「当成成功」的坑里 —— 作品列表接口实测就是这样：
    /// 上游 403 Argus，`success:true` + 空列表，前端看起来像「这个作者没有作品」。
    /// 统一用这个方法，新增类别时只改一处。
    pub fn needs_auth_action(&self) -> bool {
        self.need_login || self.need_verify || self.blocked
    }

    pub fn message(&self) -> String {
        self.body
            .get("status_msg")
            .or_else(|| self.body.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }
}

/// 统一的 HTTP 客户端构建：证书校验开关与代理都来自 `config.json`。
///
/// `proxy` 支持 `http://`、`https://`、`socks5://` 三种写法（reqwest 原生支持）；
/// 解析失败时忽略代理而不是让整个客户端构造失败 —— 否则用户填错一个字符
/// 就会变成「全站请求都不可用」，比不生效更难排查。
/// 把设置页填的代理地址规范化成 reqwest 真正能用的形式；非法就明确报错。
///
/// ★ 2026-12-13 巡检：`build_http_client` 里 `reqwest::Proxy::all(raw)` 失败时只
/// `eprintln!` 一行，然后**照旧返回一个不带代理的 client**。设置页最常见的输入
/// `127.0.0.1:7890`（缺 scheme）恰好会走到这条分支：界面提示「更新代理已保存」、
/// config.json 里也确实是那串字，但所有请求仍直连 —— 用户以为自己在走代理，
/// 实际完全没有（抓包/换出口/绕过网络限制全部落空，而且毫无提示）。
///
/// 这里做三件事：
/// 1. 空值 = 清空代理（`Ok(None)`）；
/// 2. 缺 scheme 的 `host:port` 按 `http://host:port` 处理（这就是用户的直觉）；
/// 3. 其余用 `reqwest::Proxy::all` 真实构造一次，构造不出来就把原因说清楚。
pub fn normalize_proxy(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate)
        .map_err(|e| format!("代理地址不合法（{trimmed}）：{e}"))?;
    match parsed.scheme() {
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h" => {}
        other => {
            return Err(format!(
                "代理地址的协议只支持 http/https/socks5，收到 {other}（{trimmed}）"
            ));
        }
    }
    if parsed.host_str().map(|h| h.trim().is_empty()).unwrap_or(true) {
        return Err(format!("代理地址缺少主机名（{trimmed}）"));
    }
    reqwest::Proxy::all(&candidate)
        .map_err(|e| format!("代理地址不可用（{trimmed}）：{e}"))?;
    Ok(Some(candidate))
}

/// 构造底层 `ClientBuilder`（代理/证书/超时/连接池）。
///
/// 单独抽出来是为了让「跟随重定向」与「不跟随重定向」两个入口共用同一套参数
/// —— 分享短链解析必须自己看 3xx 的 `Location`，让 reqwest 自动跟就没法记录
/// 中间跳转过的每一跳。
fn base_builder(ssl_verify: bool, proxy: Option<&str>) -> anyhow::Result<reqwest::ClientBuilder> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(8)
        .danger_accept_invalid_certs(!ssl_verify);
    if let Some(raw) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        // ★ 2026-12-13：代理地址先规范化（缺 scheme 补 `http://`），再真实构造一次。
        //
        // 这里**故意不因为坏代理让调用方失败**：本条路径同时是启动路径
        // （`AppState::new` 的 `?`），用户手改 config.json 写坏一个代理不该让应用
        // 起不来。坏代理只降级成「直连 + 大声警告」，而「保存设置」那条入口会先用
        // `normalize_proxy` 校验并拒绝（见 `api::save_config`）—— 用户从界面填的
        // 值不可能悄悄变成直连。
        match normalize_proxy(raw) {
            Ok(Some(normalized)) => builder = builder.proxy(reqwest::Proxy::all(&normalized)?),
            Ok(None) => {}
            Err(err) => {
                eprintln!("[http] 代理 {raw} 不可用，本次退化为直连：{err}");
            }
        }
    }
    Ok(builder)
}

pub fn build_http_client(ssl_verify: bool, proxy: Option<&str>) -> anyhow::Result<Client> {
    Ok(base_builder(ssl_verify, proxy)?.build()?)
}

/// 不自动跟随重定向的客户端：用于分享短链解析（要逐跳读 `Location`）。
pub fn build_http_client_no_redirect(
    ssl_verify: bool,
    proxy: Option<&str>,
) -> anyhow::Result<Client> {
    Ok(base_builder(ssl_verify, proxy)?
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// 上传专用客户端（私信图片直传对象存储）。
///
/// 与普通接口的两处差别都为了「签名必须与真正发出去的请求逐字节相同」：
/// - 超时放到 120 秒（手机原图十几 MB，30 秒不够；参考实现给了 90 秒）；
/// - **不跟随重定向**：AWS4 签名的路径固定是 `/`，被 3xx 跳到别的路径后签名
///   必然对不上，服务端只会回 `SignatureDoesNotMatch`，看不出真实原因。
pub fn build_upload_client(ssl_verify: bool, proxy: Option<&str>) -> anyhow::Result<Client> {
    Ok(base_builder(ssl_verify, proxy)?
        .timeout(Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

#[derive(Clone)]
pub struct DouyinClient {
    pub http: Client,
    pub cookie: String,
    /// 关系动作（点赞/收藏/关注/评论）用的签名材料，来自登录时页面里生成的
    /// `dy_relation_signer`（ECDH 密钥 + ticket + ts_sign + dtrait + uid）。
    /// 缺了它动作接口必然回 `status_code:8`/`RELATION_DTRAIT_MISSING`。
    pub relation_signer: Option<Value>,
}

impl DouyinClient {
    pub fn new(cookie: impl Into<String>) -> anyhow::Result<Self> {
        Self::new_with(cookie, true, None)
    }

    /// 带网络选项的构造：`ssl_verify=false` 关闭证书校验（自签/抓包代理场景），
    /// `proxy` 非空时所有请求走该代理。
    ///
    /// ★ 2026-12-04 全量 bug 排查：设置页的「SSL 证书校验」与「代理设置」两个开关
    /// 以前只写进 `config.json`，HTTP 客户端构建是硬编码
    /// `.danger_accept_invalid_certs(false)`、且全文没有 `.proxy(...)` ——
    /// 两个开关对实际请求**完全无效**。现在统一从这里读。
    pub fn new_with(
        cookie: impl Into<String>,
        ssl_verify: bool,
        proxy: Option<&str>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client(ssl_verify, proxy)?,
            cookie: cookie.into(),
            relation_signer: None,
        })
    }

    /// 挂上关系动作签名材料（来自 config 的 `relation_signer`）。
    pub fn with_relation_signer(mut self, signer: Option<Value>) -> Self {
        self.relation_signer = signer;
        self
    }

    /// 与 Python 版 `_deal_params` 等价：补齐 msToken / verifyFp / webid 等反爬参数。
    fn enrich_params(&self, params: &mut BTreeMap<String, String>, cookie_map: &BTreeMap<String, String>) {
        // 屏幕尺寸与设备信息优先用真实 Cookie 里的值。
        if let Some(v) = cookie_map.get("dy_swidth") {
            params.insert("screen_width".into(), v.clone());
        }
        if let Some(v) = cookie_map.get("dy_sheight") {
            params.insert("screen_height".into(), v.clone());
        }
        if let Some(v) = cookie_map.get("device_web_cpu_core") {
            params.insert("cpu_core_num".into(), v.clone());
        }
        if let Some(v) = cookie_map.get("device_web_memory_size") {
            params.insert("device_memory".into(), v.clone());
        }
        let sv_web_id = cookie_map
            .get("s_v_web_id")
            .cloned()
            .unwrap_or_else(|| format!("verify_0{}", rand_token(16).to_lowercase()));
        params.insert("verifyFp".into(), sv_web_id.clone());
        params.insert("fp".into(), sv_web_id);
        if let Some(uifid) = cookie_map.get("UIFID") {
            params.insert("uifid".into(), uifid.clone());
        }
        // msToken：**不要伪造**。
        //
        // 之前这里是 `entry(...).or_insert_with(|| rand_token(107))`，每个请求都
        // 塞一个随机的 107 字符假 msToken。抖音 web 端根本不把 msToken 放 Cookie，
        // 它由页面 JS 现场生成后只出现在 query 里；一个形状对但内容随机的值，
        // 恰好是「设备指纹不可信」的强特征。没有真值就不带（已实测：带不带假值
        // 对 self 接口的 code=8 无影响，但对风控画像有影响）。
        if let Some(v) = cookie_map.get("msToken") {
            if !v.is_empty() {
                params.insert("msToken".into(), v.clone());
            }
        }
        if let Some(webid) = cookie_map.get("webid") {
            params.insert("webid".into(), webid.clone());
        }
    }

    fn cookie_map(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for part in self.cookie.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((k, v)) = part.split_once('=') {
                m.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        m
    }

    /// 主请求入口。`sign_mode`: 0=不签名，1=detail 签名，2=reply 签名，3=webSign 签名。
    ///
    /// `sign_mode == 3`（webSign）是 2026-11 新出现的接口级签名：
    /// `aweme/post`、`aweme/favorite`、`aweme/listcollection`、`aweme/detail`
    /// 等 15 个接口被列进了 `strategy.webSign.protectedHost`，只认
    /// `uifid + timestamp + x-secsdk-web-signature` 三件套，a_bogus 完全无效
    /// （带 a_bogus 仍是 `403 Blocked by ArgusSecurityPlugin Signature Not Found`）。
    ///
    /// 算法（逆向自页面里的 `window.use('webSignUrl')`，用 Debugger 断点拦
    /// `window.CryptoJS.MD5` 抓到明文验证）：
    /// ```text
    /// query = 参数串（按 key 升序，& 连接，含 uifid 与 timestamp）
    /// sig   = md5(uifid + "_" + timestamp + "_" + "A96D855A08C0A9707F8BEF0D9A527E4E" + "_" + query)
    /// url   = path + "?" + query + "&x-secsdk-web-signature=" + sig
    /// headers: uifid / x-secsdk-web-signature / x-secsdk-web-expire(=timestamp)
    /// ```
    /// 参数顺序无关（实测按 key 排序也能过），签名确定性（无随机数）。
    /// POST 时参数必须放在 URL query 里（放 body 会 `403 Signature Invalid`）。
    pub async fn request(
        &self,
        method: Method,
        uri: &str,
        host: Option<&str>,
        mut params: BTreeMap<String, String>,
        extra_headers: &[(&str, &str)],
        sign_mode: u8,
    ) -> anyhow::Result<ApiResponse> {
        let cookie_map = self.cookie_map();
        if sign_mode == 3 {
            return self.request_websign(method, uri, host, params, extra_headers).await;
        }
        if sign_mode == 4 || sign_mode == 5 {
            // 4 = 动作参数放 form body（点赞/收藏/关注/发评论）；
            // 5 = 动作参数并入 query 一起签名（评论点赞，抖音只认这种）。
            return self
                .request_action(uri, host, params, extra_headers, sign_mode == 5)
                .await;
        }
        let mut full = common_params();
        full.append(&mut params);
        self.enrich_params(&mut full, &cookie_map);

        // a_bogus 不在这里算：它必须覆盖**最终发出去的整条 query 串**，
        // 而 a_bogus 本身要挂在末尾，见下方 `signed_query` 分支。

        let base = host.unwrap_or(HOST);
        let mut headers = common_headers();
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        headers.insert(
            HeaderName::from_static("cookie"),
            HeaderValue::from_str(&self.cookie).map_err(|e| anyhow::anyhow!("cookie invalid: {e}"))?,
        );
        // aweme/post 等接口会校验 UIFID：只放 params 不够，必须同时出现在 header 里。
        if let Some(uifid) = cookie_map.get("UIFID") {
            if let Ok(value) = HeaderValue::from_str(uifid) {
                headers.insert(HeaderName::from_static("uifid"), value);
            }
        }
        if let Some(token) = cookie_map.get("passport_csrf_token") {
            if let Ok(value) = HeaderValue::from_str(token) {
                headers.insert(HeaderName::from_static("x-secsdk-csrf-token"), value);
            }
        }

        // ★ 2026-12-14（a_bogus 重写后的配套改动）：签名模式下 URL 由我们手工拼，
        // 保证「签的那条串」与「发出去的那条串」逐字节相同。
        // 原来 `full` 交给 reqwest 的 `.query()`/`.form()` 再编码一次：build_query
        // 已经把值百分号编码过，reqwest 又编一遍（`%` → `%25`），服务端解出来的
        // 参数与签名覆盖的串对不上；POST 更糟——参数全在 body 里，query 是空的。
        // 参考项目就是 `base+path+"?"+q` 直接拼，这里照做。
        let signed_query = if sign_mode != 0 {
            Some(sign::build_query(&full))
        } else {
            None
        };

        // 先拼 URL 再建 builder：原来把 `(url, request(&url))` 塞进一个 tuple，
        // `url` 在 tuple 里被移走的同时又被借用，等于「move 之后再借用」，编不过。
        let url = match signed_query.as_deref() {
            Some(query) => {
                let a_bogus = if sign_mode == 2 {
                    sign::sign_reply(query, UA)
                } else {
                    sign::sign_detail(query, UA)
                };
                format!(
                    "{base}{uri}?{query}&a_bogus={}",
                    sign::query_encode(&a_bogus)
                )
            }
            None => format!("{base}{uri}"),
        };
        let builder = self.http.request(method.clone(), &url);
        let builder = if method == Method::POST {
            if signed_query.is_some() {
                // 签名模式下 body 留空：参数已经全在 URL query 上（与参考项目一致）。
                builder
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(String::new())
            } else {
                let form: Vec<(String, String)> = full.into_iter().collect();
                builder
                    .form(&form)
                    .header("content-type", "application/x-www-form-urlencoded")
            }
        } else if signed_query.is_some() {
            builder
        } else {
            builder.query(&full.into_iter().collect::<Vec<_>>())
        };
        self.finish(builder.headers(headers).send().await?).await
    }

    /// 统一的响应判定：403 风控 / 401-html 验证 / status_code 语义。
    async fn finish(&self, resp: Response) -> anyhow::Result<ApiResponse> {
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let final_url = resp.url().as_str().to_lowercase();
        let text = resp.text().await.unwrap_or_default();

        // 403 不等于「需要验证」。抖音的 Argus 风控对**签名算不出来**的请求
        // 恒回 `403 Blocked by ArgusSecurityPlugin Signature Not Found`，
        // 这跟用户的登录态、滑块验证毫无关系（换任何 Cookie 都是 403）。
        // 以前把 403 一律当成 need_verify，前端就会弹「需要完成滑块验证」并拉起
        // 验证窗口 —— 而验证窗口里什么都不显示，用户点「已完成验证」也永远不通过，
        // 因为他被要求做一件根本不存在的事。
        let risk_blocked = status == 403
            && (text.contains("ArgusSecurityPlugin") || text.contains("Blocked by Argus"));
        let looks_like_verify = status == 401
            || (status == 403 && !risk_blocked)
            || final_url.contains("passport")
            || content_type.contains("text/html");

        if risk_blocked {
            return Ok(ApiResponse {
                status,
                body: serde_json::json!({
                    "status_code": 403,
                    "status_msg": "接口被抖音风控拦截（Argus 签名校验未通过）",
                    "message": "接口被抖音风控拦截：这不是登录或验证问题，重试也不会通过",
                }),
                need_verify: false,
                need_login: false,
                blocked: true,
                verify_url: None,
            });
        }

        if looks_like_verify || text.is_empty() {
            return Ok(ApiResponse {
                status,
                body: serde_json::json!({
                    "status_code": status,
                    "status_msg": if looks_like_verify { "需要登录或验证" } else { "请求失败" },
                    "message": if looks_like_verify {
                        "Cookie 可能已失效，请重新登录"
                    } else {
                        "请求失败，请检查 Cookie 或稍后重试"
                    },
                }),
                need_verify: looks_like_verify && status != 401,
                need_login: status == 401,
                blocked: false,
                verify_url: None,
            });
        }

        let body: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
            serde_json::json!({ "raw": text.chars().take(500).collect::<String>() })
        });

        // 滑块验证判定：搜索无结果且带 verify_check。
        let nil_verify = body
            .get("search_nil_info")
            .and_then(|v| v.get("search_nil_type"))
            .and_then(|v| v.as_str())
            == Some("verify_check");
        let user_empty = body
            .get("user_list")
            .and_then(|v| v.as_array())
            .map(|a| a.is_empty())
            .unwrap_or(true);

        let status_code = body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
        let msg = body
            .get("status_msg")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let need_login = status_code == 2483
            || msg.contains("请先登录")
            || msg.contains("未登录")
            || status_code == 8;
        let need_verify = !need_login && ((nil_verify && user_empty) || msg.contains("验证"));

        Ok(ApiResponse {
            status,
            body,
            need_verify,
            need_login,
            blocked: false,
            verify_url: None,
        })
    }

    /// 关系动作请求（点赞 / 收藏 / 关注 / 评论点赞 / 发评论）。
    ///
    /// 这一族接口和读接口是两套完全不同布防：
    /// 1. 走 `www-hj.douyin.com`（同站跨源），`sec-fetch-site: same-site`；
    /// 2. **公共参数放 query 并签名，动作参数放 form body** —— 如果把动作参数
    ///    也塞进 query 一起签，会得到 `status_code:4`「服务器打瞌睡了」；
    /// 3. 签名用 Chrome/148 那条 UA 算 a_bogus（Edge/145 的签名会被判 Invalid）；
    /// 4. 点赞类额外要 `uid=md5(signer.uid)`（页面 `diggParams` 策略注入的同名字段）；
    /// 5. 必须带 `bd-ticket-guard-*` 六头（HMAC-SHA256(ecdh_key, "ticket=..&path=..&timestamp=..")）
    ///    和 `x-tt-session-dtrait`，缺 dtrait 抖音直接回 `RELATION_DTRAIT_MISSING`；
    /// 6. `x-secsdk-csrf-token: DOWNGRADE`。
    ///
    /// 这些材料全部来自登录时页面里生成的 `dy_relation_signer`（config 的
    /// `relation_signer`）。没有它时这里照常发请求，让抖音给出真实错误码
    /// （通常是 8 未登录），前端才能提示「需要重新登录」而不是瞎猜。
    async fn request_action(
        &self,
        uri: &str,
        host: Option<&str>,
        params: BTreeMap<String, String>,
        extra_headers: &[(&str, &str)],
        params_in_query: bool,
    ) -> anyhow::Result<ApiResponse> {
        let cookie_map = self.cookie_map();
        let mut query = common_params();
        let version = action_version();
        for (k, v) in [
            ("update_version_code", "170400"),
            ("version_code", "170400"),
            ("version_name", "17.4.0"),
            ("browser_name", "Edge"),
            ("browser_version", version.as_str()),
            ("engine_version", version.as_str()),
            ("device_memory", "16"),
            ("browser_platform", "Win32"),
            ("os_name", "Windows"),
            ("os_version", "10"),
        ] {
            query.insert(k.to_string(), v.to_string());
        }
        for (k, v) in [
            ("pc_libra_divert", ""),
            ("support_h265", ""),
            ("support_dash", ""),
            ("disable_rs", ""),
            ("need_filter_settings", ""),
            ("list_type", ""),
        ] {
            if v.is_empty() {
                query.remove(k);
            }
        }
        if let Some(uifid) = cookie_map.get("UIFID") {
            query.insert("uifid".into(), uifid.clone());
        }
        if let Some(fp) = cookie_map.get("s_v_web_id") {
            query.insert("verifyFp".into(), fp.clone());
            query.insert("fp".into(), fp.clone());
        }
        // 点赞类接口要 uid（页面 `diggParams` 策略注入的字段）。与 Python 参考实现
        // `ticket_guard._relation_uid_hash` 一致：signer.uid / cookie uid_tt 已是
        // 32 位 hex 就直接用（.lower()），否则 md5 成 32hex（老逻辑无条件 md5，
        // 对本就如 2715137805125160 这种 15 位数字 uid 恰好一致，但会双重哈希 32hex uid）。
        if uri.contains("commit/item/digg") {
            let uid = self
                .signer_str("uid")
                .or_else(|| cookie_map.get("uid_tt").cloned())
                .unwrap_or_default();
            let is_hex32 = uid.len() == 32 && uid.chars().all(|c| c.is_ascii_hexdigit());
            if !uid.is_empty() {
                let uid_param = if is_hex32 {
                    uid.to_lowercase()
                } else {
                    format!("{:x}", Md5::digest(uid.as_bytes()))
                };
                query.insert("uid".into(), uid_param);
            }
        }
        // 需要进签名串的动作参数必须在算 a_bogus 之前就并进 query。
        if params_in_query {
            for (k, v) in params.iter() {
                query.insert(k.clone(), v.clone());
            }
        }
        let query_str = sign::build_query(&query);
        let a_bogus = sign::sign_detail(&query_str, ACTION_UA);

        let base = host.unwrap_or(ACTION_HOST);
        // ★ 2026-12-14：与 `request` 同一处修正 —— 签的串必须原样发出去。
        // 以前 `query`（含 a_bogus）交给 `.query()` 再编码一遍，`build_query` 里
        // 已经编码过的 `%7B` 会被再编成 `%257B`，签名覆盖的串与线上收到的串不一致。
        let url = format!(
            "{base}{uri}?{query_str}&a_bogus={}",
            sign::query_encode(&a_bogus)
        );
        let mut headers = common_headers();
        headers.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static(ACTION_UA),
        );
        if let Ok(value) = HeaderValue::from_str(&action_sec_ch_ua()) {
            headers.insert(HeaderName::from_static("sec-ch-ua"), value);
        }
        headers.insert(
            HeaderName::from_static("sec-ch-ua-platform"),
            HeaderValue::from_static("\"Windows\""),
        );
        headers.insert(
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static("same-site"),
        );
        headers.insert(
            HeaderName::from_static("origin"),
            HeaderValue::from_static("https://www.douyin.com"),
        );
        // ★ 2026-12-07（第十四处）：这里原来写死 `HeaderValue::from_static("DOWNGRADE")`。
        // `x-secsdk-csrf-token` 是抖音写接口的 CSRF 令牌，`DOWNGRADE` 只是「拿不到真令牌
        // 时的降级标记」；Cookie 里明明有 `passport_csrf_token` 却一直发降级值，写接口会
        // 判成令牌无效。与 `src/im.rs::post_frame`、`src/page_proxy.rs::page_fetch` 同一修法：
        // 优先读真值，读不到才回退 `DOWNGRADE`。
        let csrf_token = {
            let map = self.cookie_map();
            map.get("passport_csrf_token")
                .or_else(|| map.get("passport_csrf_token_default"))
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "DOWNGRADE".to_string())
        };
        if let Ok(value) = HeaderValue::from_str(&csrf_token) {
            headers.insert(HeaderName::from_static("x-secsdk-csrf-token"), value);
        }
        headers.insert(
            HeaderName::from_static("cookie"),
            HeaderValue::from_str(&self.cookie).map_err(|e| anyhow::anyhow!("cookie invalid: {e}"))?,
        );
        if let Some(dtrait) = self.signer_str("dtrait") {
            if let Ok(value) = HeaderValue::from_str(&dtrait) {
                headers.insert(HeaderName::from_static("x-tt-session-dtrait"), value);
            }
        }
        for (name, value) in self.ticket_guard_headers(uri) {
            if let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(n, v);
            }
        }
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }

        // 动作参数走 form body；query 里只有已经签过名的公共参数。
        let form: Vec<(String, String)> = if params_in_query {
            Vec::new()
        } else {
            params.into_iter().collect()
        };
        let resp: Response = self
            .http
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded; charset=UTF-8")
            .form(&form)
            .headers(headers)
            .send()
            .await?;
        self.finish(resp).await
    }

    /// 取 `relation_signer` 里的字符串字段。
    pub(crate) fn signer_str(&self, key: &str) -> Option<String> {
        self.relation_signer
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    }

    /// 生成 `bd-ticket-guard-*` 六头。
    ///
    /// 算法（与 Python 版 `_relation_ticket_guard_headers` 一致）：
    /// ```text
    /// sign_data   = "ticket={ticket}&path={uri}&timestamp={ts}"
    /// req_sign    = b64(HMAC-SHA256(ecdh_key, sign_data))
    /// client_data = b64(json{ts_sign, req_content:"ticket,path,timestamp", req_sign, timestamp})
    /// ```
    /// `ecdh_key` 既可能是 64 位 hex 也可能是 base64，两种都试。
    pub(crate) fn ticket_guard_headers(&self, uri: &str) -> Vec<(String, String)> {
        // ticket-guard 用哪一份 ticket，必须和 Cookie 里那一份是同一个。
        //
        // 血泪教训：`relation_signer`（Cookie `dy_relation_signer`）里的 ticket 只在
        // 「关系链服务被调用过」时才刷新，而 `bd_ticket_guard_server_data` 是**每次
        // 登录**都会换一份新的。两者不是同一个值时（实测：signer 是上一轮的
        // `hash.6HFnY0fq...`，Cookie 里已经是本次登录的 `hash.ifipWUfdlo...`），
        // 我们签出来的 `bd-ticket-guard-client-data` 就是在拿旧票签新会话 ——
        // 服务端一看票对不上，直接判定请求不可信：先回「需要完成滑块验证」，
        // 紧接着把这个会话本身也降级成「未登录」。
        //
        // 这就是「登录后点一次赞，就把自己点掉线了」的真正原因。
        //
        // 2026-11 抖音把结构换成了三个独立 Cookie：
        // `bd_ticket_guard_ticket`（票，hash.<b64>）、`bd_ticket_guard_tssign`
        // （ts_sign，ts.2.<hex>）、`bd_ticket_guard_pubKey`（public_key，b64 JSON）。
        // 旧结构 `bd_ticket_guard_server_data` 只存在于老会话里。这里新旧都认，
        // 优先新结构（它与会话同批），否则退回旧结构。
        let cookie_map = self.cookie_map();
        // ★ 2026-11-20：新结构 cookie 里的票是 URL 编码形态（`hash.L%2Fyaob...`），
        // tssign 是 url-encode 过的 JSON 壳（`%7B%22value%22%3A%22ts.2.xxx%22%7D`），
        // 而 dy_relation_signer（signer）里是解码干净值。这里必须先解码再比较/再签名：
        // 直接拿编码形态的票去 HMAC，服务端解码后比对不一致 →「需要滑块验证」并把
        // 会话踢掉（实测 m30174：登录全链路成功且 signer 同批，点赞仍 need_verify）。
        let decode_uri = |s: &str| -> String {
            urlencoding::decode(s.trim())
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| s.trim().to_string())
        };
        let cookie_guard = cookie_map
            .get("bd_ticket_guard_ticket")
            .map(|t| decode_uri(t))
            .filter(|t| !t.is_empty())
            .map(|t| {
                let ts = cookie_map
                    .get("bd_ticket_guard_tssign")
                    .map(|raw| decode_uri(raw))
                    .map(|s| {
                        // tssign 壳 = JSON {"value":"ts.2.xxx"}，取 value；非 JSON 原样。
                        match s.find("\"value\":\"") {
                            Some(i) => s[i + 9..].split('"').next().unwrap_or("").to_string(),
                            None => s,
                        }
                    })
                    .unwrap_or_default();
                (t, ts)
            })
            .or_else(|| {
                cookie_map
                    .get("bd_ticket_guard_server_data")
                    .and_then(|raw| decode_b64_json(raw))
                    .and_then(|v| {
                        let t = v.get("ticket").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let ts = v.get("ts_sign").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if t.is_empty() { None } else { Some((t, ts)) }
                    })
            });
        let signer_ticket = self
            .relation_signer
            .as_ref()
            .and_then(|s| s.get("ticket"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let same_ticket = match (&cookie_guard, signer_ticket.is_empty()) {
            (Some((t, _)), false) => *t == signer_ticket,
            _ => false,
        };
        // ★★ 硬护栏：Cookie 里有票、且与 signer 票不同批 → **一个头都不发**。
        //
        // 理由见下面 signer 分支的注释：混签会被服务端判伪造并作废会话，比不带签名
        // 危险得多（不带只会被判「需要验证」，不会掉登录）。这里必须先于 client_data
        // 回显分支判定，因为回显分支只在本批 client_data 存在时才安全 —— 而
        // `same_ticket == false` 恰恰说明 Cookie 里那份 client_data（若有）也是别的批。
        if let (Some((cookie_ticket, _)), false) = (&cookie_guard, signer_ticket.is_empty()) {
            if cookie_ticket != &signer_ticket {
                eprintln!(
                    "[http] ticket_guard({uri}): 跳过 —— Cookie 票 {} 与 signer 票 {} 不同批，拒绝混签",
                    cookie_ticket.chars().take(14).collect::<String>(),
                    signer_ticket.chars().take(14).collect::<String>(),
                );
                return Vec::new();
            }
        }
        if !same_ticket {
            // 票不一致（signer 过期 / 没有 signer）：走网页版在「signer 未就绪」时
            // 的同一条路径 —— 把 Cookie 里 `bd_ticket_guard_client_data` 解出来的
            // 键值原样当请求头发出去，不掺任何本地签名，永远不会「票不对」。
            if cookie_guard.is_some() {
                if let Some(payload) = cookie_map
                    .get("bd_ticket_guard_client_data")
                    .and_then(|raw| decode_b64_json(raw))
                {
                    if let Some(obj) = payload.as_object() {
                        let mut out: Vec<(String, String)> = Vec::new();
                        for (k, v) in obj {
                            if let Some(t) = v.as_str() {
                                out.push((k.clone(), t.to_string()));
                            } else if let Some(n) = v.as_i64() {
                                out.push((k.clone(), n.to_string()));
                            }
                        }
                        if !out.iter().any(|(k, _)| k == "bd-ticket-guard-web-sign-type") {
                            out.push((
                                "bd-ticket-guard-web-sign-type".to_string(),
                                "1".to_string(),
                            ));
                        }
                        if !out.is_empty() {
                            return out;
                        }
                    }
                }
            }
        }

        let Some(signer) = self.relation_signer.as_ref() else {
            return Vec::new();
        };
        let field = |k: &str| {
            signer
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        // ★★★ 2026-12-09：这里**禁止**把 Cookie 的票和 signer 的密钥混用。
        //
        // 旧实现是「票优先用 Cookie 里那份新的，密钥/ts_sign 用 signer 的」，理由是
        // 「票要与会话同源」。但票据和密钥是一对：服务端拿 `ree-public-key` +
        // `ecdh_key` 验 `req_sign`，再拿 `ts_sign` 对票。混用等于用**上一批的密钥**
        // 给**这一批的票**背书 —— 验签必失败，服务端判请求伪造，并把这个会话作废。
        // 用户看到的就是「登录后点一次赞/发一条私信，登录直接掉了」。
        //
        // 参照实现（`better-douyin-py/src/api/ticket_guard.py:277-284`）从不混用：
        // signer 四要素整体使用，缺一个就整体放弃（返回空 = 一个头都不发）。
        // 全部取自 signer，保证 ticket/ts_sign/ecdh_key/public_key 必然同批。
        let ticket = field("ticket");
        let public_key = field("public_key");
        if ticket.is_empty() || public_key.is_empty() {
            return Vec::new();
        }
        let key_raw = field("ecdh_key");
        let key = if key_raw.len() == 64 && key_raw.chars().all(|c| c.is_ascii_hexdigit()) {
            (0..32)
                .map(|i| u8::from_str_radix(&key_raw[i * 2..i * 2 + 2], 16).unwrap_or(0))
                .collect::<Vec<u8>>()
        } else {
            match base64::engine::general_purpose::STANDARD.decode(key_raw.as_bytes()) {
                Ok(v) => v,
                Err(_) => return Vec::new(),
            }
        };
        let ts = now_ms() / 1000;
        let sign_data = format!("ticket={ticket}&path={uri}&timestamp={ts}");
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&key) else {
            return Vec::new();
        };
        mac.update(sign_data.as_bytes());
        let req_sign = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        // ts_sign 也必须与 ticket/ecdh_key 同一批 —— 同样只认 signer，不回落到 Cookie。
        // 三者来自同一份 signer 时，服务端才能验出「这张票 + 这个签名 + 这把密钥」自洽。
        let ts_sign_value = field("ts_sign");
        if ts_sign_value.is_empty() {
            return Vec::new();
        }
        let client_data = serde_json::json!({
            "ts_sign": ts_sign_value,
            "req_content": "ticket,path,timestamp",
            "req_sign": req_sign,
            "timestamp": ts,
        });
        let client_data = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(&client_data).unwrap_or_default());
        // 打印实际使用的票与 signer 票（截取前缀即可，避免整票刷屏），方便排查
        // 「服务端判票不对」时一眼看出是不是又拿旧票在签。
        eprintln!(
            "[http] ticket_guard({uri}): cookie_ticket={} signer_ticket={} ts_sign={} public_key_len={}",
            ticket.chars().take(14).collect::<String>(),
            signer_ticket.chars().take(14).collect::<String>(),
            ts_sign_value.chars().take(10).collect::<String>(),
            public_key.len(),
        );
        vec![
            ("bd-ticket-guard-ree-public-key".to_string(), public_key),
            ("bd-ticket-guard-web-version".to_string(), "2".to_string()),
            ("bd-ticket-guard-web-sign-type".to_string(), "1".to_string()),
            ("bd-ticket-guard-version".to_string(), "2".to_string()),
            (
                "bd-ticket-guard-iteration-version".to_string(),
                "1".to_string(),
            ),
            ("bd-ticket-guard-client-data".to_string(), client_data),
        ]
    }

    /// webSign（`x-secsdk-web-signature`）签名请求。见 `request` 的文档注释。
    async fn request_websign(
        &self,
        method: Method,
        uri: &str,
        host: Option<&str>,
        params: BTreeMap<String, String>,
        extra_headers: &[(&str, &str)],
    ) -> anyhow::Result<ApiResponse> {
        let cookie_map = self.cookie_map();
        let uifid = cookie_map
            .get("UIFID")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Cookie 里没有 UIFID，无法做 webSign 签名"))?;
        if uifid.trim().is_empty() {
            anyhow::bail!("Cookie 里的 UIFID 是空的，无法做 webSign 签名");
        }

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let ts_str = ts.to_string();

        // 页面里是先拼好 query 再整体签名：参数按 key 升序、`&` 连接。
        // 顺序无关（实测打乱也能过），但必须与 URL 上实际发送的完全一致。
        let mut full = common_params();
        full.extend(params);
        full.insert("uifid".into(), uifid.clone());
        full.insert("timestamp".into(), ts_str.clone());
        let query = sign::build_query(&full);

        let msg = format!("{uifid}_{ts_str}_{WEB_SIGN_SALT}_{query}");
        let mut hasher = Md5::new();
        hasher.update(msg.as_bytes());
        let sig = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        let base = host.unwrap_or(HOST);
        let url = format!(
            "{base}{uri}?{query}&x-secsdk-web-signature={sig}"
        );

        let mut headers = common_headers();
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        headers.insert(
            HeaderName::from_static("cookie"),
            HeaderValue::from_str(&self.cookie).map_err(|e| anyhow::anyhow!("cookie invalid: {e}"))?,
        );
        headers.insert(HeaderName::from_static("referer"), HeaderValue::from_static("https://www.douyin.com/"));
        headers.insert(HeaderName::from_static("accept"), HeaderValue::from_static("application/json, text/plain, */*"));
        if let Ok(v) = HeaderValue::from_str(&uifid) {
            headers.insert(HeaderName::from_static("uifid"), v);
        }
        if let Ok(v) = HeaderValue::from_str(&sig) {
            headers.insert(HeaderName::from_static("x-secsdk-web-signature"), v);
        }
        if let Ok(v) = HeaderValue::from_str(&ts_str) {
            headers.insert(HeaderName::from_static("x-secsdk-web-expire"), v);
        }

        let mut builder = self.http.request(method.clone(), &url).headers(headers);
        if method == Method::POST {
            // 参数已经在 URL query 上；body 留空即可（实测 body 同参也 200，
            // 但把参数只放 body、URL 不带参数会 403 Signature Invalid）。
            builder = builder
                .header("content-type", "application/x-www-form-urlencoded")
                .body(String::new());
        }

        let resp: Response = builder.send().await?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let text = resp.text().await.unwrap_or_default();

        let risk_blocked = status == 403
            && (text.contains("ArgusSecurityPlugin") || text.contains("Blocked by Argus"));
        if risk_blocked {
            return Ok(ApiResponse {
                status,
                body: serde_json::json!({
                    "status_code": 403,
                    "status_msg": "接口被抖音风控拦截（webSign 签名校验未通过）",
                    "message": format!("接口被抖音风控拦截：{}", text.chars().take(120).collect::<String>()),
                }),
                need_verify: false,
                need_login: false,
                blocked: true,
                verify_url: None,
            });
        }
        if status == 401 || content_type.contains("text/html") || text.is_empty() {
            return Ok(ApiResponse {
                status,
                body: serde_json::json!({
                    "status_code": status,
                    "status_msg": "需要登录或验证",
                    "message": "Cookie 可能已失效，请重新登录",
                }),
                need_verify: status != 401,
                need_login: status == 401,
                blocked: false,
                verify_url: None,
            });
        }

        let body: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
            serde_json::json!({ "raw": text.chars().take(500).collect::<String>() })
        });
        let status_code = body.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
        let msg = body
            .get("status_msg")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let need_login = status_code == 2483
            || msg.contains("请先登录")
            || msg.contains("未登录")
            || status_code == 8;
        let need_verify = !need_login && msg.contains("验证");
        Ok(ApiResponse {
            status,
            body,
            need_verify,
            need_login,
            blocked: false,
            verify_url: None,
        })
    }

    /// 便捷方法：GET + 指定签名模式。
    pub async fn get(
        &self,
        uri: &str,
        params: BTreeMap<String, String>,
        headers: &[(&str, &str)],
        host: Option<&str>,
        sign_mode: u8,
    ) -> anyhow::Result<ApiResponse> {
        self.request(Method::GET, uri, host, params, headers, sign_mode).await
    }

    pub async fn post(
        &self,
        uri: &str,
        params: BTreeMap<String, String>,
        headers: &[(&str, &str)],
        host: Option<&str>,
        sign_mode: u8,
    ) -> anyhow::Result<ApiResponse> {
        self.request(Method::POST, uri, host, params, headers, sign_mode).await
    }

    /// 表单 POST，且 a_bogus **同时覆盖 query 与 body**。
    ///
    /// 参考项目 `client.go::callJSON` 的通用路径就是 `signer.Sign(q, body)`：
    /// query 里只有公共参数，动作参数走 body。`sign_mode=1/2/3` 都是「body 不
    /// 参与签名」（POST 时 body 直接留空），所以群邀请预览这类「表单体本身要被
    /// 签进去」的接口在这里单独开一条，而不是把 `request` 再塞一种 mode。
    ///
    /// body 串只编码一次：签名用的就是发出去的同一个串（`build_query` 编 query、
    /// `form_urlencoded` 编 body，两者互不影响，但都只编一遍）。
    pub async fn post_form_signed(
        &self,
        uri: &str,
        params: BTreeMap<String, String>,
        form: &[(String, String)],
        extra_headers: &[(&str, &str)],
    ) -> anyhow::Result<ApiResponse> {
        let cookie_map = self.cookie_map();
        let mut full = common_params();
        full.extend(params);
        self.enrich_params(&mut full, &cookie_map);
        let query = sign::build_query(&full);
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .finish();
        let a_bogus = sign::sign_request(&query, &body, UA);
        let url = format!("{HOST}{uri}?{query}&a_bogus={}", sign::query_encode(&a_bogus));

        let mut headers = common_headers();
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        headers.insert(
            HeaderName::from_static("cookie"),
            HeaderValue::from_str(&self.cookie).map_err(|e| anyhow::anyhow!("cookie invalid: {e}"))?,
        );
        if let Some(uifid) = cookie_map.get("UIFID") {
            if let Ok(value) = HeaderValue::from_str(uifid) {
                headers.insert(HeaderName::from_static("uifid"), value);
            }
        }
        let resp = self
            .http
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded; charset=UTF-8")
            .body(body)
            .headers(headers)
            .send()
            .await?;
        self.finish(resp).await
    }
}

/// Cookie 的真实状态。
///
/// 以前只有「成功 / 一行错误字符串」两种结果，所有失败都被压成
/// `Cookie 已失效，请重新登录` —— 于是「没登录」「要过滑块」「被风控拦」「网络失败」
/// 四种完全不同的处境在前端看起来一模一样：界面只会说「登录失效」，用户点「去登录」
/// 或者点「已完成验证」都解决不了。分开之后每一类都能给对动作。
#[derive(Debug)]
pub enum CookieState {
    /// 有效，附带自己的资料。
    Valid(Value),
    /// 服务端明确说未登录（`status_code == 8` / `2483` / 「请先登录」）。此时滑块无意义，
    /// 真正要做的是重新登录。
    NotLoggedIn,
    /// 服务端要求过验证（滑块）。
    NeedVerify,
    /// 被风控拦截（Argus 签名）。重试/登录/验证都无效。
    Blocked(String),
    /// 其它失败（网络、解析、未知 status_code）。
    Failed(String),
}

impl CookieState {
    pub fn is_valid(&self) -> bool {
        matches!(self, CookieState::Valid(_))
    }

    /// 给用户看的一句话。
    pub fn message(&self) -> String {
        match self {
            CookieState::Valid(user) => {
                let nick = user.get("nickname").and_then(|v| v.as_str()).unwrap_or("");
                if nick.is_empty() {
                    "Cookie 可用".into()
                } else {
                    format!("Cookie 可用（{nick}）")
                }
            }
            CookieState::NotLoggedIn => "登录已失效，请重新登录".into(),
            CookieState::NeedVerify => "需要完成滑块验证".into(),
            CookieState::Blocked(msg) => {
                if msg.is_empty() {
                    "抖音风控拦截了校验接口".into()
                } else {
                    format!("抖音风控拦截了校验接口：{msg}")
                }
            }
            CookieState::Failed(msg) => format!("Cookie 校验失败：{msg}"),
        }
    }
}

/// 校验 Cookie 并给出**可区分**的状态。
///
/// 主判定仍然用 `/aweme/v1/web/user/profile/self/`；当它回「未登录」时再用
/// `/aweme/v1/web/tab/feed/` 复核一次：如果 feed 能拿到数据而 self 说未登录，
/// 说明这份 Cookie 只是没有登录态（游客态），不是网络/签名问题 —— 对用户就是
/// 老老实实「请重新登录」。
pub async fn check_cookie(client: &DouyinClient) -> CookieState {
    let mut params = BTreeMap::new();
    params.insert("publish_video_strategy_type".into(), "2".into());
    let resp = match client
        .get("/aweme/v1/web/user/profile/self/", params, &[], None, 0)
        .await
    {
        Ok(r) => r,
        Err(err) => return CookieState::Failed(err.to_string()),
    };

    if resp.blocked {
        return CookieState::Blocked(resp.message());
    }
    if resp.need_verify {
        return CookieState::NeedVerify;
    }
    if resp.need_login {
        return CookieState::NotLoggedIn;
    }
    let user = resp.body.get("user").cloned().unwrap_or(Value::Null);
    if user.is_null() {
        let msg = resp.message();
        if msg.is_empty() {
            CookieState::Failed("接口未返回用户信息".into())
        } else {
            CookieState::Failed(msg)
        }
    } else {
        CookieState::Valid(user)
    }
}

/// 校验 Cookie 是否可用：拉自己的公开资料。
///
/// 保留这个返回 `Result<Value>` 的薄封装给调用方（登录窗、账号切换）使用；
/// 需要区分「未登录 / 要验证 / 被风控」的场合请用 [`check_cookie`]。
pub async fn verify_cookie(client: &DouyinClient) -> anyhow::Result<Value> {
    match check_cookie(client).await {
        CookieState::Valid(user) => Ok(user),
        state => anyhow::bail!("{}", state.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 身份一致性回归锁（2026-12-05 会话被烧掉的根因）。
    ///
    /// `a_bogus` 的字节 42/43 是 **签名 UA 的 SM3 哈希**（见 `sign.rs`），而签名 UA
    /// 由 `ACTION_UA` 决定；请求头 `user-agent` / `sec-ch-ua` / `sec-ch-ua-platform`
    /// 与 query 里的 `browser_version` / `browser_platform` / `os_name` 必须与它
    /// 同一套。任何一处写成另一套身份，服务端都会把请求判伪并随后作废会话。
    #[test]
    fn action_fingerprint_is_self_consistent() {
        let major = action_major();
        // 版本必须能从 UA 里解析出来，且是纯数字。
        assert!(!major.is_empty(), "action_major 不能为空");
        assert!(
            major.chars().all(|c| c.is_ascii_digit()),
            "action_major 必须是数字版本：{major}"
        );
        // UA 是 Windows + Edge。
        assert!(
            ACTION_UA.contains("Windows NT"),
            "签名 UA 必须是 Windows：{ACTION_UA}"
        );
        assert!(
            ACTION_UA.contains("Edg/"),
            "签名 UA 必须是 Edge：{ACTION_UA}"
        );
        assert!(
            !ACTION_UA.contains("Macintosh"),
            "签名 UA 不允许是 Mac：{ACTION_UA}"
        );
        // query 里的版本与 UA 同源。
        assert_eq!(action_version(), format!("{major}.0.0.0"));
        // sec-ch-ua 与 UA 同源（含同一主版本、Edge 品牌）。
        let ch = action_sec_ch_ua();
        assert!(
            ch.contains(&format!("v=\"{major}\"")),
            "sec-ch-ua 主版本必须与 UA 一致：{ch}"
        );
        assert!(ch.contains("Microsoft Edge"), "sec-ch-ua 必须是 Edge：{ch}");
        assert!(
            !ch.contains("Google Chrome"),
            "sec-ch-ua 不允许出现 Chrome 品牌（会与 Edge UA 矛盾）：{ch}"
        );
        // common_params 的平台身份也必须是 Windows 一族。
        let params = common_params();
        assert_eq!(params.get("browser_platform").map(String::as_str), Some("Win32"));
        assert_eq!(params.get("os_name").map(String::as_str), Some("Windows"));
        assert_eq!(
            params.get("browser_version").map(String::as_str),
            Some(action_version().as_str()),
            "common_params 的 browser_version 必须与签名 UA 同源"
        );
    }

    // ── ticket_guard_headers 不得混签（2026-12-09）────────────────────
    //
    // 根因锁：signer 的票与 Cookie 的票不同批时，旧实现会把「Cookie 的新票」和
    // 「signer 的旧 ecdh_key / 旧 ts_sign」拼成一份签名错误的凭证发出去。服务端
    // 验签失败 → 判伪造 → 作废会话（用户看到「登录了点个赞就掉线」）。
    // 正确语义（对齐 better-douyin-py/src/api/ticket_guard.py）：四要素必须同批，
    // 不同批时**一个头都不发**（不发只会被判「需要验证」，不会掉登录）。

    fn client_with(cookie: &str, signer: serde_json::Value) -> DouyinClient {
        let mut c = DouyinClient::new(cookie).expect("client");
        c.relation_signer = Some(signer);
        c
    }

    /// 票不同批 → 必须返回空，绝不能混签。
    #[test]
    fn ticket_guard_refuses_to_mix_batches() {
        let cookie = "bd_ticket_guard_ticket=hash.NEW_TICKET;                       bd_ticket_guard_tssign=%7B%22value%22%3A%22ts.2.NEW%22%7D";
        let signer = serde_json::json!({
            "ticket": "hash.OLD_TICKET",
            "ts_sign": "ts.2.OLD",
            "public_key": "PK",
            "ecdh_key": "0000000000000000000000000000000000000000000000000000000000000000",
        });
        let c = client_with(cookie, signer);
        let headers = c.ticket_guard_headers("/aweme/v1/web/commit/item/digg/");
        assert!(
            headers.is_empty(),
            "票不同批时必须一个头都不发，实际发了 {} 个：{:?}",
            headers.len(),
            headers.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
        );
    }

    /// 票同批 → 正常签发，且 ts_sign 取自 signer（不是 Cookie）。
    #[test]
    fn ticket_guard_signs_when_batch_matches() {
        let cookie = "bd_ticket_guard_ticket=hash.SAME;                       bd_ticket_guard_tssign=%7B%22value%22%3A%22ts.2.SAME%22%7D";
        let signer = serde_json::json!({
            "ticket": "hash.SAME",
            "ts_sign": "ts.2.SAME",
            "public_key": "PK",
            "ecdh_key": "0000000000000000000000000000000000000000000000000000000000000000",
        });
        let c = client_with(cookie, signer);
        let headers = c.ticket_guard_headers("/aweme/v1/web/commit/item/digg/");
        assert!(!headers.is_empty(), "同批时必须签发");
        let map: std::collections::BTreeMap<_, _> = headers.into_iter().collect();
        assert_eq!(
            map.get("bd-ticket-guard-ree-public-key").map(String::as_str),
            Some("PK")
        );
        assert!(map.contains_key("bd-ticket-guard-client-data"));
    }

    /// 没有 signer → 空（不复用 Cookie 票冒充签名）。
    #[test]
    fn ticket_guard_without_signer_is_empty() {
        let c = DouyinClient::new("bd_ticket_guard_ticket=hash.X").expect("client");
        assert!(c.ticket_guard_headers("/x").is_empty());
    }

    // ── 代理地址规范化（2026-12-13 巡检） ────────────────────────────────

    /// 设置页最常见的输入就是 `127.0.0.1:7890`（没有 scheme）。以前它会让
    /// `Proxy::all` 失败，然后**静默直连**；现在必须被补成 `http://127.0.0.1:7890`。
    #[test]
    fn proxy_without_scheme_gets_http_prefix() {
        assert_eq!(
            normalize_proxy("127.0.0.1:7890").expect("合法代理"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            normalize_proxy("  proxy.example.com:8080  ").expect("前后空格要忽略"),
            Some("http://proxy.example.com:8080".to_string())
        );
    }

    /// 已经带 scheme 的原样保留（含 socks5）。
    #[test]
    fn proxy_with_scheme_is_kept() {
        assert_eq!(
            normalize_proxy("socks5://127.0.0.1:1080").expect("socks5 合法"),
            Some("socks5://127.0.0.1:1080".to_string())
        );
        assert_eq!(
            normalize_proxy("http://user:pass@127.0.0.1:7890").expect("带认证合法"),
            Some("http://user:pass@127.0.0.1:7890".to_string())
        );
    }

    /// 空值 = 清空代理，而不是一个「空字符串代理」。
    #[test]
    fn blank_proxy_means_none() {
        assert_eq!(normalize_proxy("").expect("空值合法"), None);
        assert_eq!(normalize_proxy("   ").expect("纯空白合法"), None);
    }

    /// 真不合法的地址必须变成 `Err`，让 `save_config` 能拒绝它 ——
    /// 不能像以前那样「存进去 + 静默直连」。
    #[test]
    fn invalid_proxy_is_rejected() {
        assert!(normalize_proxy("ftp://127.0.0.1:21").is_err(), "ftp 不是代理协议");
        assert!(normalize_proxy("http://").is_err(), "缺主机名");
        assert!(normalize_proxy("::::").is_err(), "纯垃圾");
    }
}
