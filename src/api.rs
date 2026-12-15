//! HTTP API：前端（React 产物）与抖音之间的桥。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::config::Config;
use crate::format;
use crate::http::{self, DouyinClient};

pub const APP_VERSION: &str = "1.2.0-rs";

pub struct AppState {
    pub config: RwLock<Config>,
    pub client: RwLock<Option<DouyinClient>>,
    /// 裸 HTTP 客户端（下游 CDN 直链、媒体代理、下载用）。
    /// 放进 `RwLock` 是为了「证书校验 / 代理」设置保存后能立即替换。
    pub http: RwLock<reqwest::Client>,
    /// 当前已生效的网络选项，用于判断是否需要重建客户端。
    pub net: RwLock<NetOptions>,
    /// 下载任务表（内存态，重启即清空）。
    pub downloads: crate::downloads::DownloadManager,
    /// Socket.IO 事件广播中心（前端订阅 im_status / im_message）。
    pub hub: crate::socket_io::Hub,
    /// 私信长连接当前状态。
    pub im_status: std::sync::Mutex<crate::im_ws::ImStatus>,
    /// 下载并发闸门。设置页的「并发数」(`config.max_concurrent`) 以前只是个
    /// 存进 config.json 的数字 —— 全仓库没有任何 `Semaphore`，批量下载是一条
    /// 循环里串行拉、多个单条任务则完全不限流。这里做成全局信号量：
    /// 每开始下载一个文件前拿一个许可，拿不到就等着（任务状态保持 pending）。
    pub download_gate: RwLock<std::sync::Arc<tokio::sync::Semaphore>>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    pub async fn new() -> anyhow::Result<Self> {
        let config = Config::load();
        let gate_permits = config.max_concurrent.clamp(1, 16) as usize;
        let net = NetOptions::from_config(&config);
        let client = if config.cookie_set() {
            DouyinClient::new_with(config.cookie.clone(), net.ssl_verify, net.proxy.as_deref()).ok()
        } else {
            None
        };
        Ok(Self {
            config: RwLock::new(config),
            client: RwLock::new(client),
            net: RwLock::new(net.clone()),
            http: RwLock::new(http::build_http_client(net.ssl_verify, net.proxy.as_deref())?),
            downloads: crate::downloads::DownloadManager::default(),
            hub: crate::socket_io::Hub::default(),
            im_status: std::sync::Mutex::new(crate::im_ws::ImStatus::default()),
            download_gate: RwLock::new(std::sync::Arc::new(tokio::sync::Semaphore::new(
                gate_permits,
            ))),
        })
    }

    /// 配置里的网络选项变了就重建两个 HTTP 客户端（`DouyinClient` 与裸 `http`）。
    ///
    /// ★ 2026-12-04：设置页「SSL 证书校验」「代理设置」以前保存后对任何请求都不生效，
    /// 现在保存即生效，不需要重启。
    pub async fn refresh_net(&self) -> bool {
        let cfg = self.config.read().await;
        let want = NetOptions::from_config(&cfg);
        let cookie = cfg.cookie.clone();
        drop(cfg);
        let mut current = self.net.write().await;
        if *current == want {
            return false;
        }
        *current = want.clone();
        drop(current);
        match http::build_http_client(want.ssl_verify, want.proxy.as_deref()) {
            Ok(client) => {
                let mut slot = self.http.write().await;
                *slot = client;
            }
            Err(err) => eprintln!("[http] 重建下载客户端失败：{err}"),
        }
        if !cookie.trim().is_empty() {
            if let Ok(client) =
                DouyinClient::new_with(cookie, want.ssl_verify, want.proxy.as_deref())
            {
                let signer = self.config.read().await.relation_signer.clone();
                *self.client.write().await = Some(client.with_relation_signer(signer));
            }
        }
        true
    }

    /// 取一个可用客户端；Cookie 变了、或证书/代理设置变了会重建。
    pub async fn client(&self) -> Option<DouyinClient> {
        // 先取出 cookie 再释放读锁，避免持有 config 读锁的同时等 client 写锁。
        let (cookie, signer, net) = {
            let cfg = self.config.read().await;
            if !cfg.cookie_set() {
                return None;
            }
            let net = NetOptions::from_config(&cfg);
            (cfg.cookie.clone(), cfg.relation_signer.clone(), net)
        };
        let mut guard = self.client.write().await;
        let net_now = self.net.read().await.clone();
        let need_rebuild = guard
            .as_ref()
            .map(|c| c.cookie != cookie || net_now != net)
            .unwrap_or(true);
        if need_rebuild {
            *guard = DouyinClient::new_with(cookie, net.ssl_verify, net.proxy.as_deref())
                .ok()
                .map(|c| c.with_relation_signer(signer));
            drop(guard);
            *self.net.write().await = net;
            return self.client.read().await.clone();
        }
        guard.clone()
    }

    /// 下载/媒体代理用的裸 HTTP 客户端（同样遵守证书与代理设置）。
    pub async fn http_client(&self) -> reqwest::Client {
        self.http.read().await.clone()
    }

    /// 拿一个下载并发许可。`max_concurrent` 改了会立即换成新闸门
    /// （已发出的许可仍算在旧闸门上，等它们结束自然回收）。
    pub async fn download_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        let gate = self.download_gate.read().await.clone();
        match gate.acquire_owned().await {
            Ok(permit) => permit,
            // 闸门被关闭（只在进程退出时发生）：退化成不限流，别把下载卡死。
            // `acquire_owned` 要 `Arc<Semaphore>`，所以这里现造一个 Arc。
            Err(_) => {
                let fallback = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
                fallback
                    .acquire_owned()
                    .await
                    .expect("新建信号量不会失败")
            }
        }
    }

    /// `config.max_concurrent` 变了就换新闸门，让设置立即生效。
    pub async fn refresh_download_gate(&self) {
        let want = self.config.read().await.max_concurrent.clamp(1, 16) as usize;
        let mut gate = self.download_gate.write().await;
        if gate.available_permits() != want {
            *gate = std::sync::Arc::new(tokio::sync::Semaphore::new(want));
        }
    }
}

/// 网络选项：证书校验 + 代理，来自 `config.json`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetOptions {
    pub ssl_verify: bool,
    pub proxy: Option<String>,
}

impl NetOptions {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            ssl_verify: cfg.ssl_verify,
            proxy: cfg.proxy.clone().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()),
        }
    }
}

pub(crate) fn ok(value: impl Into<Value>) -> Response {
    Json(value.into()).into_response()
}

pub(crate) fn fail(message: impl Into<String>) -> Response {
    Json(json!({ "success": false, "message": message.into() })).into_response()
}

fn fail_with_code(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(json!({ "success": false, "message": message.into() }))).into_response()
}

/// 只认「本应用自己的页面」这个 Origin。
///
/// ★ 2026-12-13：服务端原来挂的是 `CorsLayer::permissive()`，也就是
/// `Access-Control-Allow-Origin: *`（实测 `-H 'Origin: https://evil.example'`
/// 打 `/api/health` 回 `200` + `access-control-allow-origin: *`，预检 OPTIONS
/// 也回 `allow-methods/headers: *`）。可这个应用的 WebView 里同时加载着
/// **抖音自己的页面**（登录窗、验证窗、动作代理窗都是 `https://www.douyin.com`），
/// 于是抖音页面里的任何脚本都能跨源读本机 API 的响应 —— §3.96/§3.97/§3.98
/// 三条「任意读文件 / SSRF 外泄 Cookie / 任意路径操作」之所以能成立，
/// 前提就是这一条。另外 CORS 只挡「读」，挡不住「写」：一个
/// `Content-Type: text/plain` 的跨站表单 POST 是简单请求、不触发预检，
/// 请求本身照样打进 `/api/local/watch/clear` 这类无 body 的接口
/// —— 那正是 2026-12-13 实际清掉用户 1259 条播放记录的事故形态。
///
/// 所以不光要收窄 CORS 响应头，还要在入口直接拒掉跨站请求（见
/// `local_origin_guard`）。判据：
///   - scheme 必须是 `http`（本服务只回环监听明文）；
///   - 不能带 userinfo；
///   - 端口必须等于本进程实际监听端口（`PORT` 可覆盖，由 `router` 传入）；
///   - host 只允许 `127.0.0.1` / `localhost`；
///   - 路径必须是 `/`、不带 query/fragment（浏览器发的 Origin 只有
///     `scheme://host:port`，多出来的部分说明不是浏览器）。
///
/// `Origin: null`（`file://`、sandbox iframe）解析失败，一律拒。
pub(crate) fn origin_allowed(origin: &str, port: u16) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    // 用 `port_or_known_default`：若有人把 `PORT` 设成 80，浏览器发的 Origin
    // 是 `http://127.0.0.1`（默认端口会被省略），`url.port()` 这时是 `None`。
    if url.port_or_known_default() != Some(port) {
        return false;
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
}

/// 本进程实际监听的端口（`serve()` 启动时写入；`PORT` 可覆盖默认 39143）。
///
/// 用全局量而不是 `from_fn_with_state`：中间件状态类型必须与 router 的
/// `SharedState` 对得上，而这里只需要一个 `u16`，用 `OnceLock` 最省事也最不容易出错。
static ORIGIN_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// 由 `main::serve` 在构造路由前调用一次。
pub fn set_origin_port(port: u16) {
    let _ = ORIGIN_PORT.set(port);
}

fn origin_port() -> u16 {
    *ORIGIN_PORT.get().unwrap_or(&39143)
}

/// 跨站请求入口拦截：带 `Origin` 且不是本应用自己的页面 → 403，不进入 handler。
///
/// 没有 `Origin` 的请求照常放行：浏览器发出的跨源请求一定带 `Origin`，
/// 而本机脚本（curl / Python / 调试工具）本来就不发它。
/// 这一层比 CORS 更进一步 —— CORS 由浏览器在**读响应**时把关，
/// 而简单请求（表单 POST、`<img>`）的**副作用**已经发生了。
pub(crate) async fn local_origin_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let port = origin_port();
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !origin_allowed(origin, port) {
            return fail_with_code(
                StatusCode::FORBIDDEN,
                format!("拒绝来自 {origin} 的跨站请求：本接口只接受本应用自己的页面"),
            );
        }
    }
    next.run(req).await
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/get_app_version", get(get_app_version))
        .route("/api/check_update", get(check_update))
        // 前端 `Pu()` 用的是 GET（与 `Iu()` 拉检查更新同一套写法），
        // 早先只注册了 POST，导致「后台下载更新」按钮恒定报「更新下载失败」。
        .route(
            "/api/download_update",
            get(download_update).post(download_update),
        )
        .route("/api/config", get(get_config).post(save_config))
        .route(
            "/api/relation_signer/heal",
            get(heal_signer).post(heal_signer),
        )
        .route("/api/verify_cookie", get(verify_cookie))
        .route("/api/accounts", get(list_accounts))
        .route("/api/accounts/add", post(add_account))
        .route("/api/accounts/switch", post(switch_account))
        .route("/api/accounts", delete(delete_account))
        .route("/api/search_user", post(search_user))
        .route("/api/user_detail", post(user_detail))
        .route("/api/user_videos", post(user_videos))
        .route("/api/video_detail", post(video_detail))
        .route("/api/parse_link", post(parse_link))
        .route("/api/recommended_feed", post(recommended_feed))
        .route("/api/get_liked_videos", post(liked_videos))
        .route("/api/get_liked_authors", post(liked_authors))
        .route("/api/get_collected_videos", post(collected_videos))
        .route("/api/get_comments", post(get_comments))
        .route("/api/get_danmaku", post(get_danmaku))
        .route("/api/media/proxy", get(media_proxy))
        .route("/api/local-media", get(local_media))
        .route("/api/clipboard/write", post(clipboard_write))
        .route(
            "/api/recent_search_users",
            get(|| async { ok(json!({ "success": true, "users": [] })) })
                // 前端 `ku()` 用 POST 回写最近搜索用户（GET 只读）。
                // 早先只注册了 GET，POST 回 405，回写请求整条失败。
                // 真正的历史记录存在前端 localStorage（`dy_recent_search_users`），
                // 这里只需原样回显，保证 `ku()` 的 `t.users` 契约成立。
                .post(|Json(payload): Json<Value>| async move {
                    let users = payload
                        .get("users")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    ok(json!({ "success": true, "users": users }))
                }),
        )
        .merge(crate::download_api::routes())
        .merge(crate::action_api::routes())
        .merge(crate::socket_io::routes())
        .merge(crate::login_api::routes())
        .merge(crate::im_api::routes())
        .merge(crate::perf::routes())
        .merge(crate::watch_store::routes())
        .merge(crate::report_api::routes())
        .merge(crate::live_api::routes())
        .merge(crate::read_api::routes())
        .merge(crate::group_api::routes())
        .merge(crate::collect_folders::routes())
        .merge(crate::bili::routes())
        // ★ 2026-12-11：未知 `/api/*` 必须回 404 JSON，不能落到静态目录。
        //
        // 主路由在 `main.rs` 上挂了 `ServeDir::fallback(index.html)` —— 那是给
        // 前端 SPA 路由用的，可它连着 `/api/` 一起兜了。实测 `/api/nonexistent_xyz`、
        // `/api/get_friend_list`（前端里确实存在的历史调用）都返回
        // `200 text/html 6242B`（整份 index.html），前端 `await r.json()` 直接抛
        // `SyntaxError: Unexpected token '<'`，报错文案离「接口不存在」十万八千里。
        //
        // 这里显式接住 `/api/` 前缀未命中的请求，让它们回结构化 404。通配路由
        // 优先级低于全部精确路由，所以不会影响任何已注册接口。
        .route("/api/{*rest}", axum::routing::any(api_not_found))
        .layer(axum::middleware::from_fn(local_origin_guard))
        .with_state(state)
}

/// `/api/*` 未命中任何接口时的统一回包。
async fn api_not_found(uri: axum::http::Uri) -> Response {
    fail_with_code(
        StatusCode::NOT_FOUND,
        format!("接口不存在: {}（请检查前端调用与后端路由是否一致）", uri.path()),
    )
}

async fn health() -> Response {
    ok(json!({
        "success": true,
        "service": "better-douyin-rs",
        "mode": "native",
        "version": APP_VERSION,
    }))
}

async fn get_app_version() -> Response {
    ok(json!(APP_VERSION))
}

async fn check_update() -> Response {
    ok(json!({
        "success": true,
        "has_update": false,
        "current_version": APP_VERSION,
        "version": APP_VERSION,
        "notes": "当前为本地构建版本，未配置更新源。",
        "html_url": "https://github.com/anYuJia/better-douyin",
        "download_url": Value::Null,
        "asset_name": Value::Null,
        "asset_size": Value::Null,
        "portable": Value::Null,
    }))
}

/// `POST /api/download_update`
///
/// 前端更新对话框的「后台下载更新」按钮会打这个接口（`index-B4PgFG0T.js` 的 `Pu()`），
/// 但后端一直没有注册这条路由 —— 命中 `ServeDir` 静态兜底，POST 直接回 405 空响应，
/// 前端 `const m=await Pu(); if(!m.success) throw new Error(m.message||"更新下载失败")`
/// 拿到的是空响应，只能报一句没头没尾的「更新下载失败」。
///
/// 当前构建没有配置更新源（`check_update` 恒 `has_update:false`、`download_url:null`），
/// 所以这里如实回「没有可下载的更新」，让前端走到明确的提示分支。
async fn download_update() -> Response {
    ok(json!({
        "success": false,
        "has_update": false,
        "message": "当前为本地构建版本，未配置更新源，无需下载更新",
    }))
}

async fn get_config(State(state): State<SharedState>) -> Response {
    let cfg = state.config.read().await;
    ok(cfg.to_public_json(APP_VERSION))
}

/// 尽力用「动作代理页面」里页面自己写下的 `dy_relation_signer` 修正 config。
///
/// 背景（2026-12-09 实测）：ticket 是**绑定在设备私钥**上的。登录窗与动作代理窗
/// 共用 `login_data_dir()`，所以代理页 `cryptoSDK` 给出的票就是这份 Cookie 的票；
/// 而验证窗是独立 profile，它给的签名**永远**不可能与主会话同批。
///
/// 一旦 config 里躺着一份外批签名（账号切换 / 手动录入 / 旧版本遗留），
/// `http.rs::ticket_guard_headers()` 会命中「拒绝混签」护栏，之后每个写请求都
/// 不带 ticket-guard 六个头 → 服务端回 403。这里让代理页自己产出的签名去修它。
///
/// 只在代理页已经在跑时执行：为了修签名去拉起一个 ~300MB 的窗口不值得。
/// 返回 true 表示「修完后没有待修项」（Cookie 为空，或 signer 已与 Cookie 同批）。
pub(crate) async fn heal_relation_signer(state: &SharedState) -> bool {
    {
        let cfg = state.config.read().await;
        if cfg.cookie.is_empty() || crate::login_api::signer_matches_cookie(&cfg) {
            return true;
        }
    }
    // 代理页不在跑就别硬拉窗；等用户真正用动作代理时它会自己起来，届时再修。
    let Some(fresh) = crate::page_proxy::read_relation_signer().await else {
        return false;
    };
    let mut cfg = state.config.write().await;
    crate::login_api::reconcile_relation_signer(&mut cfg, Some(&fresh));
    let in_sync = crate::login_api::signer_matches_cookie(&cfg);
    if in_sync {
        eprintln!("[login] 已从动作代理页自愈关系签名（与 Cookie 同批）");
        // 自愈结果要留在磁盘上，否则每次启动都得重新自愈一次。
        cfg.save_best_effort();
    }
    in_sync
}

async fn heal_signer(State(state): State<SharedState>) -> Response {
    let in_sync = heal_relation_signer(&state).await;
    ok(json!({ "success": true, "in_sync": in_sync }))
}

async fn save_config(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    // ★ 2026-12-13 巡检：代理地址先验一遍再落到 config。
    //
    // `build_http_client` 以前把 `Proxy::all` 的失败吞成一行日志再返回**不带代理**的
    // client —— 设置页填最常见的 `127.0.0.1:7890`（缺 scheme）就会走到那里：界面
    // 「更新代理已保存」、config.json 里也有这串字，但所有请求仍直连。先在入口把
    // 地址规范化（缺 scheme 补 `http://`），真构造不出来就**当场拒绝**，
    // 用户的设置、磁盘、实际行为三者才一致。
    let proxy_override = match payload.get("proxy") {
        Some(Value::Null) => Some(None),
        Some(Value::String(raw)) => match crate::http::normalize_proxy(raw) {
            Ok(normalized) => Some(normalized),
            Err(message) => return fail(message),
        },
        Some(_) => return fail("proxy 必须是字符串或 null"),
        None => None,
    };

    let mut cfg = state.config.write().await;
    cfg.apply_patch(&payload);
    if let Some(normalized) = proxy_override {
        cfg.proxy = normalized;
    }

    // ★ 2026-12-09：`relation_signer` 不是前端该写的字段（`to_public_json` 也不暴露它）。
    // 万一有调用方把一份**别的设备/别的批次**的 signer 塞进 patch，这里必须当场对账：
    // 票不同批就丢掉。留着它会让 `ticket_guard_headers()` 命中「拒绝混签」护栏，
    // 之后每个写请求都不带 ticket-guard 六个头 → 服务端 403。
    if payload.get("relation_signer").is_some() {
        crate::login_api::reconcile_relation_signer(&mut cfg, None);
    }

    // 前端可能顺带提交 cookie（手动录入）。
    if let Some(cookie) = payload.get("cookie").and_then(|v| v.as_str()) {
        let cookie = cookie.trim();
        if !cookie.is_empty() {
            match DouyinClient::new(cookie.to_string())
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .map(|c| c)
            {
                Ok(client) => match http::verify_cookie(&client).await {
                    Ok(user) => {
                        cfg.cookie = cookie.to_string();
                        // ★ 2026-12-09：换了 Cookie 就必须对账关系签名。
                        // 手动录入这份 Cookie 的 ticket 与本机 signer 的 ticket 通常不同批，
                        // 不对账就会留下「新 Cookie + 旧签名」，写请求必然 403 / 烧会话。
                        // 粘贴内容里若自带 `dy_relation_signer`（浏览器复制常见），优先用它。
                        let fresh = crate::login_api::signer_from_cookie_string(&cfg.cookie);
                        crate::login_api::reconcile_relation_signer(&mut cfg, fresh.as_ref());
                        cfg.current_user_profile = user.clone();
                        let sec_uid = format::str_at(&user, "sec_uid").to_string();
                        cfg.current_sec_uid = sec_uid.clone();
                        let nickname = format::str_at(&user, "nickname").to_string();
                        let avatar = format::first_url(&user.get("avatar_thumb").cloned().unwrap_or(Value::Null));
                        upsert_account(&mut cfg, &sec_uid, &nickname, &avatar, cookie, true);
                        // 同上：新 Cookie 必须真的落盘，否则重启后又回到旧会话，
                        // 而界面上显示「配置已保存」。
                        let save_err = cfg.save_or_err_text();
                        drop(cfg);
                        *state.client.write().await = Some(client);
                        if let Some(message) = save_err {
                            return fail(message);
                        }
                        return ok(json!({ "success": true, "message": "配置已保存" }));
                    }
                    Err(err) => {
                        return ok(json!({
                            "success": false,
                            "message": format!("Cookie 校验失败：{err}"),
                        }));
                    }
                },
                Err(err) => return ok(json!({ "success": false, "message": err.to_string() })),
            }
        }
    }

    // ★ 2026-12-13 巡检：这里原来是不看结果的 `let _ = cfg.save();`，
    // 磁盘写失败也照样回「配置已保存」。`save_or_err_text` 会把失败变成
    // 可上报的错误文本，下面按失败返回（内存态的改动保留，用户重试即可）。
    let save_err = cfg.save_or_err_text();
    drop(cfg);
    if let Some(message) = save_err {
        return fail(message);
    }
    // 「SSL 证书校验」「代理」改了就立刻重建客户端；否则用户要重启才生效。
    state.refresh_net().await;
    // 「并发数」同理：换了闸门之后新开始的文件立刻按新上限排队。
    state.refresh_download_gate().await;
    ok(json!({ "success": true, "message": "配置已保存" }))
}

/// 供 `login_api.rs` 复用的账号写入入口。
pub(crate) fn upsert_account_pub(
    cfg: &mut Config,
    sec_uid: &str,
    nickname: &str,
    avatar: &str,
    cookie: &str,
    valid: bool,
) {
    upsert_account(cfg, sec_uid, nickname, avatar, cookie, valid);
}

fn upsert_account(cfg: &mut Config, sec_uid: &str, nickname: &str, avatar: &str, cookie: &str, valid: bool) {
    if sec_uid.is_empty() {
        return;
    }
    if let Some(acc) = cfg.accounts.iter_mut().find(|a| a.sec_uid == sec_uid) {
        acc.nickname = nickname.to_string();
        acc.avatar_thumb = avatar.to_string();
        acc.cookie = cookie.to_string();
        acc.is_valid = valid;
        return;
    }
    cfg.accounts.push(crate::config::Account {
        sec_uid: sec_uid.to_string(),
        nickname: nickname.to_string(),
        avatar_thumb: avatar.to_string(),
        cookie: cookie.to_string(),
        is_valid: valid,
    });
}

async fn verify_cookie(State(state): State<SharedState>) -> Response {
    let Some(client) = state.client().await else {
        // 连 Cookie 都还没配：这同样是「未登录」，要让前端直接引导去登录，
        // 而不是抛一个需要用户自己猜的错误。
        return ok(json!({
            "valid": false,
            "user_name": Value::Null,
            "user_id": Value::Null,
            "sec_uid": Value::Null,
            "expires_at": Value::Null,
            "need_login": true,
            "message": "未配置 Cookie",
        }));
    };
    match http::check_cookie(&client).await {
        http::CookieState::Valid(user) => {
            let sec_uid = format::str_at(&user, "sec_uid").to_string();
            let nickname = format::str_at(&user, "nickname").to_string();
            {
                let mut cfg = state.config.write().await;
                cfg.current_user_profile = user.clone();
                cfg.current_sec_uid = sec_uid.clone();
                // ★ 顺手把 relation_signer 里的 uid 校正成这台设备真正登录的账号。
                //
                // signer 的 uid 是登录那一刻由探针脚本写进 Cookie 的，之后再也不刷新；
                // 换账号 / 导入别人的配置之后它就停在旧值上。建私信会话时这个 uid 会拼进
                // `participants=<对方>,<自己>` 并参与 ECDSA 签名，旧 uid 会让服务端直接回
                // `INVALID_REQUEST`（表现为「私信一条都发不出去」）。
                // 读路径上 `im::resolve_signer` 已经会纠正，这里再把 config.json 里那份
                // 也改对，免得每次启动都靠运行时兜底。
                let authoritative_uid = format::str_at(&user, "uid").to_string();
                if !authoritative_uid.is_empty() && authoritative_uid != "0" {
                    if let Some(signer) = cfg.relation_signer.as_mut() {
                        let stale = signer
                            .get("uid")
                            .and_then(|v| v.as_str())
                            .map(|v| v.trim() != authoritative_uid)
                            .unwrap_or(true);
                        if stale {
                            if let Some(obj) = signer.as_object_mut() {
                                obj.insert("uid".to_string(), Value::String(authoritative_uid.clone()));
                            }
                        }
                    }
                }
                let avatar = format::first_url(&user.get("avatar_thumb").cloned().unwrap_or(Value::Null));
                let cookie = cfg.cookie.clone();
                upsert_account(&mut cfg, &sec_uid, &nickname, &avatar, &cookie, true);
                // 只是刷新昵称/头像缓存，失败不影响本次校验结论，但要有日志。
                cfg.save_best_effort();
            }
            ok(json!({
                "valid": true,
                "user_name": nickname,
                "user_id": format::str_at(&user, "uid"),
                "sec_uid": sec_uid,
                "avatar_thumb": format::first_url(&user.get("avatar_thumb").cloned().unwrap_or(Value::Null)),
                "avatar_medium": format::first_url(&user.get("avatar_medium").cloned().unwrap_or(Value::Null)),
                "avatar_larger": format::first_url(&user.get("avatar_larger").cloned().unwrap_or(Value::Null)),
                "expires_at": Value::Null,
                "message": "Cookie 可用",
            }))
        }
        state_kind => {
            // 校验失败说明 Cookie 确实不能用：必须把账号标记为失效并落盘，
            // 否则 /api/config 仍返回 is_valid:true，侧边栏会继续显示昵称、用户以为已登录，
            // 而各业务接口又统一返回 need_login —— 界面与实际状态长期不一致。
            {
                let mut cfg = state.config.write().await;
                let current = cfg.current_sec_uid.clone();
                let current_cookie = cfg.cookie.clone();
                let mut changed = false;
                for acc in cfg.accounts.iter_mut() {
                    let matches_current = !current.is_empty() && acc.sec_uid == current;
                    let matches_cookie = !current_cookie.is_empty() && acc.cookie == current_cookie;
                    if (matches_current || matches_cookie) && acc.is_valid {
                        acc.is_valid = false;
                        changed = true;
                    }
                }
                if changed {
                    // 失效标记是界面一致性的依据，落盘失败只记日志（本次结论照常回）。
                    cfg.save_best_effort();
                }
            }
            // 关键：把「是哪一类失败」告诉前端。以前这里只有 `valid:false` + 一句
            // 错误文案，前端 `verify-recovery.ts` 拿不到 `need_verify`/`need_login`，
            // 于是「已完成验证」按钮点完只会派 `dy-cookie-invalid`，界面上什么都不发生
            // —— 用户看到的就是「验证了也没反应」。
            let need_login = matches!(state_kind, http::CookieState::NotLoggedIn);
            let need_verify = matches!(state_kind, http::CookieState::NeedVerify);
            let blocked = matches!(state_kind, http::CookieState::Blocked(_));
            ok(json!({
                "valid": false,
                "user_name": Value::Null,
                "user_id": Value::Null,
                "sec_uid": Value::Null,
                "expires_at": Value::Null,
                "need_login": need_login,
                "need_verify": need_verify,
                "blocked": blocked,
                "message": state_kind.message(),
            }))
        }
    }
}

async fn list_accounts(State(state): State<SharedState>) -> Response {
    let cfg = state.config.read().await;
    ok(json!({
        "success": true,
        "accounts": cfg.accounts.iter().map(|a| json!({
            "sec_uid": a.sec_uid,
            "nickname": a.nickname,
            "avatar_thumb": a.avatar_thumb,
            "is_valid": a.is_valid,
        })).collect::<Vec<_>>(),
        "current_sec_uid": cfg.current_sec_uid,
    }))
}

async fn add_account(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let Some(cookie) = payload.get("cookie").and_then(|v| v.as_str()).map(|s| s.trim().to_string()) else {
        return fail("Cookie 不能为空");
    };
    if cookie.is_empty() {
        return fail("Cookie 不能为空");
    }
    let client = match DouyinClient::new(cookie.clone()) {
        Ok(c) => c,
        Err(err) => return fail(err.to_string()),
    };
    match http::verify_cookie(&client).await {
        Ok(user) => {
            let sec_uid = format::str_at(&user, "sec_uid").to_string();
            let nickname = format::str_at(&user, "nickname").to_string();
            let avatar = format::first_url(&user.get("avatar_thumb").cloned().unwrap_or(Value::Null));
            let mut cfg = state.config.write().await;
            upsert_account(&mut cfg, &sec_uid, &nickname, &avatar, &cookie, true);
            cfg.cookie = cookie;
            // ★ 2026-12-09：与 save_config 同理，换 Cookie 必须对账关系签名。
            let fresh = crate::login_api::signer_from_cookie_string(&cfg.cookie);
            crate::login_api::reconcile_relation_signer(&mut cfg, fresh.as_ref());
            cfg.current_sec_uid = sec_uid.clone();
            cfg.current_user_profile = user;
            // 新账号/新 Cookie 必须落盘成功才算「已添加」。
            let save_err = cfg.save_or_err_text();
            drop(cfg);
            *state.client.write().await = Some(client);
            if let Some(message) = save_err {
                return fail(message);
            }
            ok(json!({ "success": true, "message": "账号已添加", "sec_uid": sec_uid, "nickname": nickname }))
        }
        Err(err) => ok(json!({ "success": false, "message": format!("Cookie 不可用：{err}") })),
    }
}

async fn switch_account(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let sec_uid = payload
        .get("sec_uid")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let mut cfg = state.config.write().await;
    let Some(account) = cfg.accounts.iter().find(|a| a.sec_uid == sec_uid).cloned() else {
        return fail("账号不存在");
    };
    cfg.cookie = account.cookie.clone();
    // ★ 2026-12-09：切换账号 = 换了一整套票，旧 signer 必然不同批，必须对账。
    // 账号里存的 Cookie 若自带 `dy_relation_signer` 就采用（同批），否则丢弃旧签名。
    let fresh = crate::login_api::signer_from_cookie_string(&cfg.cookie);
    crate::login_api::reconcile_relation_signer(&mut cfg, fresh.as_ref());
    cfg.current_sec_uid = sec_uid;
    // 切换必须落盘：重启后要停在新账号上，不能回落到上一个账号。
    let save_err = cfg.save_or_err_text();
    let nickname = account.nickname.clone();
    drop(cfg);
    *state.client.write().await = None;
    if let Some(message) = save_err {
        return fail(message);
    }
    // 动作代理窗里还是上一个账号的 Cookie / 页面签名，这里顺手尝试用当前页面
    // 自愈一次（同批才会被采纳，不同批会被 reconcile 拒绝）。
    let heal_state = state.clone();
    tokio::spawn(async move {
        crate::api::heal_relation_signer(&heal_state).await;
    });
    ok(json!({ "success": true, "message": "已切换账号", "nickname": nickname }))
}

async fn delete_account(State(state): State<SharedState>, Query(query): Query<BTreeMap<String, String>>) -> Response {
    let sec_uid = query.get("sec_uid").cloned().unwrap_or_default();
    let mut cfg = state.config.write().await;
    let before = cfg.accounts.len();
    cfg.accounts.retain(|a| a.sec_uid != sec_uid);
    if cfg.accounts.len() == before {
        return fail("账号不存在");
    }
    if cfg.current_sec_uid == sec_uid {
        cfg.current_sec_uid = String::new();
        cfg.cookie = String::new();
        cfg.current_user_profile = json!({});
        // Cookie 清空了，`cookie_ticket_of` 会返回 None（无从比对），reconcile 不会
        // 主动清 —— 这里必须显式清掉，否则留下的是上一个账号的签名。
        cfg.relation_signer = None;
    }
    // 删除账号必须落盘成功：否则重启后账号「复活」，用户以为已经删掉了。
    let save_err = cfg.save_or_err_text();
    drop(cfg);
    *state.client.write().await = None;
    if let Some(message) = save_err {
        return fail(message);
    }
    ok(json!({ "success": true, "message": "账号已删除" }))
}

/// 未登录/需验证/被风控拦截时的统一响应。
///
/// 顺序很关键：`blocked` 优先。抖音对 `aweme/post`（作品列表）等接口直接回 403
/// `Blocked by ArgusSecurityPlugin Signature Not Found`，以前被归成 `need_verify`，
/// 前端于是弹「需要完成滑块验证」并拉起验证窗口 —— 而窗口里根本没有滑块（服务端
/// 没下发验证挑战），用户等了半天什么也没发生。这类只能如实报「风控拦截」。
fn auth_error(resp: &http::ApiResponse) -> Response {
    if resp.blocked {
        return ok(json!({
            "success": false,
            "blocked": true,
            "message": resp.message(),
        }));
    }
    if resp.need_login {
        return ok(json!({
            "success": false,
            "need_login": true,
            "message": "请先登录，再继续操作",
            "verify_url": "https://www.douyin.com/",
        }));
    }
    ok(json!({
        "success": false,
        "need_verify": true,
        "message": "需要完成滑块验证后重试",
        "verify_url": resp.verify_url.clone().unwrap_or_else(|| "https://www.douyin.com/".into()),
    }))
}

async fn search_user(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let keyword = payload
        .get("keyword")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if keyword.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "请输入搜索关键词");
    }
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // URL 输入：直接取最后一段作为 sec_uid。
    let mut params = BTreeMap::new();
    if keyword.contains("https://") {
        let sec_uid = keyword
            .split('/')
            .filter(|s| !s.is_empty())
            .last()
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default()
            .to_string();
        params.insert("sec_user_id".into(), sec_uid);
    } else {
        params.insert("keyword".into(), keyword.clone());
        params.insert("search_channel".into(), "aweme_user_web".into());
        params.insert("search_source".into(), "normal_search".into());
        params.insert("query_correct_type".into(), "1".into());
        params.insert("is_filter_search".into(), "0".into());
        params.insert("from_group_id".into(), String::new());
        params.insert("offset".into(), "0".into());
        params.insert("count".into(), "10".into());
        params.insert(
            "pc_search_top_1_params".into(),
            "{\"enable_ai_search_top_1\":1}".into(),
        );
    }

    let referer = format!(
        "https://www.douyin.com/jingxuan/search/{}?type=user",
        sign::encode_component(&keyword)
    );

    let resp = match client
        .get(
            "/aweme/v1/web/discover/search/",
            params.clone(),
            &[("Referer", referer.as_str())],
            None,
            1,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("搜索失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    let users = match search_users_or_error(&resp.body, &resp.message()) {
        Ok(list) => list,
        Err(err) => {
            // ★ 2026-12-14 巡检：URL 直接用户这条路径上，搜索接口异常**不能**
            // 直接报错 —— profile 接口才是这个 sec_uid 的权威来源，搜索失败
            // （风控 / 残包）不代表这个用户不存在。这里降级成空列表，
            // 交给下面的 profile 兜底；profile 也失败时才把它的分类错误回给前端。
            if params.contains_key("sec_user_id") {
                Vec::new()
            } else {
                return search_failure(err);
            }
        }
    };
    if users.is_empty() {
        // URL 直接用户：走 profile 接口兜底。
        if let Some(sec_uid) = params.get("sec_user_id") {
            let detail = fetch_user_profile(&client, sec_uid).await;
            return match detail {
                Ok(user) => ok(json!({
                    "success": true,
                    "type": "single",
                    "user": format::user_detail_payload(&user, sec_uid, ""),
                })),
                // ★ 2026-12-14：同 §3.107 —— 认证类失败要带分类，前端
                // `need_verify` 分支才会弹验证窗。
                Err(err) => ok(err.payload()),
            };
        }
        return ok(json!({ "success": false, "message": "未找到匹配的用户" }));
    }
    if users.len() == 1 {
        let user_info = users[0].get("user_info").cloned().unwrap_or_else(|| users[0].clone());
        return ok(json!({
            "success": true,
            "type": "single",
            "user": format::user_detail_payload(&user_info, format::str_at(&user_info, "sec_uid"), ""),
        }));
    }
    ok(json!({
        "success": true,
        "type": "multiple",
        "users": users.iter().map(|item| {
            let user_info = item.get("user_info").cloned().unwrap_or_else(|| item.clone());
            format::search_user_payload(&user_info, Some(item))
        }).collect::<Vec<_>>(),
    }))
}

fn extract_search_users(body: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(data) = body.get("data").and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in data {
        let Some(list) = entry.get("data").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in list {
            if item.get("type").and_then(|v| v.as_i64()).is_some() || item.get("user_info").is_some() {
                out.push(item.clone());
            }
        }
    }
    out
}

/// 搜索用户的回包判定。
///
/// ★ 2026-12-14 巡检：`extract_search_users` 是个只认 `data[].data[]` 的
/// 宽松提取器 —— 上游回 0 字节、回 `{"status_code":5,...}`、回 HTML 错误页、
/// 回残包，一律得到**空列表**。而 `search_user` 拿到空列表后回的是
/// `{"success": false, "message": "未找到匹配的用户"}`：
///
/// - 关键字搜索：风控/会话失效被说成「这个关键词搜不到人」；
/// - URL 直贴用户：ok，那条有 profile 兜底，但兜底失败时同样只剩一句
///   「未找到匹配的用户」，`need_login` / `need_verify` 全丢。
///
/// 判据与 `list_or_error` 同口径 —— 有列表就用（哪怕 `status_code` 非 0，
/// 有数据不丢）；没列表且上游明确 `status_code == 0` 才是真的搜不到；
/// 其余（非 0、无 status_code、body 不是对象）都是错误。
fn search_users_or_error(body: &Value, message: &str) -> Result<Vec<Value>, String> {
    let users = extract_search_users(body);
    if !users.is_empty() {
        return Ok(users);
    }
    if !body.is_object() {
        return Err(format!(
            "搜索失败：上游回包不是 JSON 对象（{}）{}",
            body_type_name(body),
            status_suffix(message)
        ));
    }
    match body.get("status_code").and_then(|v| v.as_i64()) {
        // 上游认可这次请求，只是真的没有匹配用户。
        Some(0) => Ok(Vec::new()),
        Some(code) => Err(format!(
            "搜索失败（status_code={code}）{}",
            status_suffix(message)
        )),
        // 连 status_code 都没有：0 字节 / 残包 / 非搜索接口的回包形状。
        None => Err(format!(
            "搜索失败：上游未返回有效回包{}",
            status_suffix(message)
        )),
    }
}

/// 只用于错误文案：把 JSON 值说成人能看懂的类型，避免把整段 body 打出去。
fn body_type_name(body: &Value) -> &'static str {
    match body {
        Value::Null => "null",
        Value::Bool(_) => "布尔",
        Value::Number(_) => "数字",
        Value::String(_) => "字符串",
        Value::Array(_) => "数组",
        Value::Object(_) => "对象",
    }
}

/// 关键字搜索失败的回包。
///
/// 前端（`web/assets/index-B4PgFG0T.js`）分支顺序是：先看 `need_login`、
/// 再看 `need_verify`、最后 `!success` 才弹普通错误。所以这里在文案含
/// 登录类字眼时补 `need_login: true`，否则「会话失效」会被渲染成一条
/// 「搜索失败」的黄色 toast —— 用户被引向重新输入关键词，而不是重新登录。
fn search_failure(message: String) -> Response {
    let mut payload = json!({ "success": false, "message": message.clone() });
    if search_message_mentions_login(&message) {
        payload["need_login"] = json!(true);
    }
    ok(payload)
}

/// 搜索失败文案里是否提到了登录态。抽成纯函数，单测与 `search_failure` 共用
/// 同一套 needle，避免「测试里写了一份、实现里写了一份」两边漂移。
fn search_message_mentions_login(message: &str) -> bool {
    let lower = message.to_lowercase();
    message.contains("status_code=8")
        || message.contains("未登录")
        || message.contains("请先登录")
        || message.contains("登录已失效")
        || lower.contains("session expired")
        || lower.contains("not logged in")
}

/// 取作者资料卡。
///
/// ★ 2026-12-14：失败类型从 `anyhow` 换成 [`DetailError`] —— 原来
/// `needs_auth_action()` 一律 `bail!("Cookie 已失效，请重新登录")`，把
/// **滑块**和 **Argus 拦截**也说成「Cookie 失效」。`/api/user_detail` 再只回
/// `{"success": false, "message"}`，前端 `selectUser` 里 `c.need_verify` 那条
/// 分支（弹验证窗 + 回调重新加载用户详情）永远进不去，用户被要求去重新登录，
/// 而重新登录对滑块之外的两种情况毫无作用。
async fn fetch_user_profile(
    client: &DouyinClient,
    sec_uid: &str,
) -> Result<Value, DetailError> {
    let mut params = BTreeMap::new();
    params.insert("sec_user_id".into(), sec_uid.to_string());
    params.insert("personal_center_strategy".into(), "1".into());
    params.insert("source".into(), "channel_pc_web".into());
    let resp = match client
        .get(
            "/aweme/v1/web/user/profile/other/",
            params,
            &[("Referer", "https://www.douyin.com/")],
            None,
            0,
        )
        .await
    {
        Ok(resp) => resp,
        Err(err) => return Err(DetailError::plain(err.to_string())),
    };
    if let Some(auth) = DetailAuth::from_resp(&resp) {
        // 「用户不存在 / sec_uid 不合法」走不到这里（那是 status_code 2 + 非认证响应），
        // 所以命中分类即可原样交给前端分支。
        return Err(DetailError::auth(
            auth,
            format!("user/profile/other 返回认证类失败：{}", resp.message()),
        ));
    }
    parse_profile_body(&resp.body, &resp.message()).map_err(|err| DetailError::plain(err.to_string()))
}

/// 判定 `user/profile/other` 的回包到底是不是一份可用的资料卡。
///
/// ★ 2026-12-13：上游对**不合法/不存在的 sec_uid** 不是报错，而是回
/// `{"status_code":2,"status_msg":"UserId不合法","user":{}}`（HTTP 仍是 200）。
/// 旧实现只看 `user.is_null()`，而这个空对象**不是 null**，于是把一份「全是默认值」
/// 的空壳资料卡当成功返回给前端：`success:true`、昵称/头像/粉丝数全空，
/// 看起来像「这个作者什么都没有」。实测对照：
///
/// | sec_uid | status_code | user | nickname / follower_count |
/// | --- | --- | --- | --- |
/// | 真实作者 | 0 | 134 个键 | `虾毕安` / `213173` |
/// | `"0"` / 长度不对 / 改末位 | 2 | `{}` | `""` / `0` |
fn parse_profile_body(body: &Value, message: &str) -> anyhow::Result<Value> {
    let status_code = body
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let user = body.get("user").cloned().unwrap_or(Value::Null);
    if !user.is_object() || user.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        anyhow::bail!("未找到该用户{}", status_suffix(message));
    }
    if status_code != 0 {
        anyhow::bail!(
            "获取用户资料失败（status_code={status_code}）{}",
            status_suffix(message)
        );
    }
    Ok(user)
}

/// 把服务端 `status_msg` 拼成「：xxx」后缀；为空时不加任何东西。
pub(crate) fn status_suffix(msg: &str) -> String {
    if msg.is_empty() {
        String::new()
    } else {
        format!("：{msg}")
    }
}

/// 解析 `comment/list` 的响应体。
///
/// ★ 2026-12-13 修复：上游对非法 `aweme_id` 回的是 `status_code:5`（`status_msg`
/// 为空字符串、`comments:null`），HTTP 200、body 约 200 字节。旧实现直接
/// `.get("comments").and_then(as_array).unwrap_or_default()`，把「参数不合法」
/// 降级成「这条作品没有评论」，前端拿到 `success:true, total:0`，误导用户以为
/// 作品真的没人评论。与 `parse_profile_body` / `filter_detail_conclusive` 的
/// 约定一致：非零 `status_code` 且没有可用数据时必须报错，不能伪成功。
///
/// 实测三种响应（2026-12-13，真机 CDP）：
/// | 场景 | status_code | comments | total |
/// | --- | --- | --- | --- |
/// | `aweme_id=<真实>` | 0 | 数组 | 4806 |
/// | `aweme_id=<真实>`，cursor 4800 / 999999（越过末尾） | 0 | 字段缺失 | 0 |
/// | `aweme_id=abc` | 5 | `null` | — |
fn parse_comments_body(body: &Value, message: &str) -> anyhow::Result<Vec<Value>> {
    let status_code = body
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    match body.get("comments").and_then(|v| v.as_array()) {
        Some(list) => Ok(list.iter().map(format::comment_item).collect()),
        None if status_code != 0 => anyhow::bail!(
            "获取评论失败（status_code={status_code}）{}",
            status_suffix(message)
        ),
        None => Ok(Vec::new()),
    }
}

async fn user_detail(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if sec_uid.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "sec_uid 不能为空");
    }
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };
    match fetch_user_profile(&client, &sec_uid).await {
        Ok(user) => ok(json!({
            "success": true,
            "user": format::user_detail_payload(&user, &sec_uid, ""),
        })),
        // ★ 2026-12-14：前端 `selectUser` 的 `need_verify` 分支（弹验证窗 +
        // 回调重新加载用户详情）以前永远进不去，因为这里只回 message。
        Err(err) => ok(err.payload()),
    }
}

async fn user_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if sec_uid.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "sec_uid 不能为空");
    }
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 100);
    let cursor = payload.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // ★ 2026-12-14：看自己的作品**不能**带 `publish_video_strategy_type=2`
    // （带了上游回 status_code=8，详见 `publish_strategy_for`）。
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let strategy = publish_strategy_for(&sec_uid, &current_sec_uid);

    let mut params = BTreeMap::new();
    if let Some(strategy) = strategy {
        params.insert("publish_video_strategy_type".into(), strategy.to_string());
    }
    params.insert("max_cursor".into(), cursor.to_string());
    params.insert("sec_user_id".into(), sec_uid.clone());
    params.insert("locate_query".into(), "false".into());
    params.insert("show_live_replay_strategy".into(), "1".into());
    params.insert("need_time_list".into(), "0".into());
    params.insert("time_list_query".into(), "0".into());
    params.insert("whale_cut_token".into(), String::new());
    params.insert("count".into(), count.to_string());

    // sign_mode=3 = webSign：这个接口被列在 `strategy.webSign.protectedHost` 里，
    // 只认 `uifid + timestamp + x-secsdk-web-signature`，a_bogus 无效。
    let resp = match client
        .get(
            "/aweme/v1/web/aweme/post/",
            params,
            &[("Referer", "https://www.douyin.com/")],
            None,
            3,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取用户作品失败: {err}")),
    };
    if resp.needs_auth_action() {
        // ★ 2026-12-12：webSign 这条路在 `aweme/post` 上会偶发 need_verify
        // （实测同一 Cookie：HTTP+webSign 回「需要完成滑块验证后重试」，而动作
        // 代理窗页面里 fetch 同一个 URL 正常回 20 条 `aweme_list`）。作品 Tab 是
        // 纯读操作，先走页面上下文兜底，只有它也拿不到才把验证提示交给前端。
        if let Some(page_resp) = user_videos_via_page(&sec_uid, strategy, cursor, count).await {
            return page_resp;
        }
        return auth_error(&resp);
    }
    let videos: Vec<Value> = match list_or_error(
        &resp.body,
        "aweme_list",
        "用户作品",
        &resp.message(),
    ) {
        Ok(list) => list
            .iter()
            .filter_map(|a| format::recommended_video(a))
            .collect(),
        Err(err) => return fail(err.to_string()),
    };
    let next_cursor = cursor_field(&resp.body, &["max_cursor", "cursor"]);
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "cursor": next_cursor,
        // ★ 2026-12-14：`has_more` 必须「上游说还有 **且** 游标真的前进」。
        // 只看 `has_more == 1` 时，上游在末页之后偶发回 `has_more:1` + 不动的
        // 游标，前端 `loadMore` 就会把同一页反复追加，列表里同一条无限重复。
        "has_more": paged_has_more(
            resp.body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0),
            cursor,
            next_cursor,
        ),
    }))
}

/// 作者作品列表的页面上下文兜底：`aweme/post` 属 webSign 保护族，纯 HTTP 会被
/// Argus 判 need_verify；在动作代理窗（真实 douyin.com 页面 + 登录态）里 fetch
/// 同一个 URL 则照常返回 `status_code:0` + `aweme_list`。
///
/// 返回 `None` 表示兜底也没拿到（代理窗起不来 / 页面未就绪 / 上游仍拒），
/// 调用方应保留原来的鉴权错误提示。
async fn user_videos_via_page(
    sec_uid: &str,
    strategy: Option<&str>,
    cursor: u64,
    count: u64,
) -> Option<Response> {
    if !crate::action_api::ensure_action_proxy().await {
        eprintln!("[user_videos] 动作代理窗拉起失败，无法用页面上下文兜底");
        return None;
    }
    // 兜底必须用与主路径**完全相同**的参数：看自己的作品同样不能带策略
    // （`publish_strategy_for`），否则兜底也会回 status_code=8，白起一个代理窗。
    let mut url = format!(
        "https://www.douyin.com/aweme/v1/web/aweme/post/?device_platform=webapp&aid=6383\
         &channel=channel_pc_web&sec_user_id={}&max_cursor={}&count={}",
        urlencoding::encode(sec_uid),
        cursor,
        count
    );
    if let Some(strategy) = strategy {
        url.push_str("&publish_video_strategy_type=");
        url.push_str(strategy);
    }
    url.push_str("&locate_query=false&need_time_list=0&time_list_query=0");
    for attempt in 0..3u64 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        }
        // ★ 2026-12-13：兜底失败必须留痕。原来这里三次都是 `let Ok(..) = ... else
        // { continue }`，页面侧超时/出错一个字节都不打，日志里只有 `[login] poll`，
        // 用户看到的就是「点了没反应、也没日志」（实测挂起 700s 复现）。
        let v = match crate::page_proxy::page_fetch_get(&url).await {
            Ok(v) => v,
            Err(err) => {
                eprintln!(
                    "[user_videos] 页面上下文兜底第 {} 次失败：{err}",
                    attempt + 1
                );
                // 超时说明页面里那个 Promise 永远不 settle（CDP 已等到上限）。
                // 再连打两次只会把用户干等变成 3×20s，直接收手交给调用方报错。
                if err.contains("超时") {
                    break;
                }
                continue;
            }
        };
        let http_status = v.get("http_status").and_then(|x| x.as_u64()).unwrap_or(0);
        let body = v.get("body").and_then(|x| x.as_str()).unwrap_or("");
        if http_status != 200 {
            eprintln!(
                "[user_videos] 页面上下文兜底第 {} 次 HTTP {http_status}（body {} 字节）",
                attempt + 1,
                body.len()
            );
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(body) else {
            eprintln!(
                "[user_videos] 页面上下文兜底第 {} 次回包不是 JSON（body {} 字节）",
                attempt + 1,
                body.len()
            );
            continue;
        };
        let sc = parsed.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if sc != 0 {
            eprintln!(
                "[user_videos] 页面上下文兜底第 {} 次上游 status_code={sc}",
                attempt + 1
            );
            continue;
        }
        let Some(list) = parsed.get("aweme_list").and_then(|x| x.as_array()) else {
            eprintln!(
                "[user_videos] 页面上下文兜底第 {} 次回包里没有 aweme_list",
                attempt + 1
            );
            continue;
        };
        let videos: Vec<Value> = list
            .iter()
            .filter_map(|a| format::recommended_video(a))
            .collect();
        eprintln!(
            "[user_videos] webSign 被判验证，页面上下文兜底成功：{} 条",
            videos.len()
        );
        let next_cursor = cursor_field(&parsed, &["max_cursor", "cursor"]);
        return Some(ok(json!({
            "success": true,
            "videos": videos,
            "count": videos.len(),
            "cursor": next_cursor,
            "has_more": paged_has_more(
                parsed.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0),
                cursor,
                next_cursor,
            ),
            "via": "page",
        })));
    }
    eprintln!("[user_videos] 页面上下文兜底 3 次均未拿到列表");
    None
}

/// aweme_id 有时是字符串、有时是数字，两种都要能比上。
fn aweme_id_matches(item: &Value, aweme_id: &str) -> bool {
    match item.get("aweme_id") {
        Some(Value::String(s)) => s == aweme_id,
        Some(Value::Number(n)) => n.to_string() == aweme_id,
        _ => false,
    }
}

/// 回退方案：用 `/aweme/v1/web/aweme/post/`（sign_mode=3 webSign）拉作者作品列表，
/// 再按 `aweme_id` 找出同一条作品。
///
/// `current_sec_uid` 用来判断「这条作品是不是自己的」：看自己的作品不能带
/// `publish_video_strategy_type=2`（带了上游回 `status_code=8`，
/// 见 [`publish_strategy_for`]）。空串表示未知，按「别人」处理。
async fn fetch_aweme_from_post(
    client: &DouyinClient,
    aweme_id: &str,
    sec_uid: &str,
    current_sec_uid: &str,
) -> Result<Value, DetailError> {
    let sec_uid = sec_uid.trim();
    if sec_uid.is_empty() {
        return Err(DetailError::plain("缺少 sec_user_id，无法回退到作品列表"));
    }
    let strategy = publish_strategy_for(sec_uid, current_sec_uid);

    // 作品可能不在最近 20 条里，按 max_cursor 翻最多 3 页（60 条）再放弃。
    let mut max_cursor = "0".to_string();
    let mut last_error = String::new();
    for page in 0..3 {
        let mut params = BTreeMap::new();
        if let Some(strategy) = strategy {
            params.insert("publish_video_strategy_type".into(), strategy.to_string());
        }
        params.insert("max_cursor".into(), max_cursor.clone());
        params.insert("sec_user_id".into(), sec_uid.to_string());
        params.insert("locate_query".into(), "false".into());
        params.insert("show_live_replay_strategy".into(), "1".into());
        params.insert("need_time_list".into(), "0".into());
        params.insert("time_list_query".into(), "0".into());
        params.insert("whale_cut_token".into(), String::new());
        params.insert("count".into(), "20".into());

        let resp = match client
            .get(
                "/aweme/v1/web/aweme/post/",
                params,
                &[("Referer", "https://www.douyin.com/")],
                None,
                3,
            )
            .await
        {
            Ok(resp) => resp,
            // 传输层错误：不是认证问题，原样把原因带上去。
            Err(err) => return Err(DetailError::plain(err.to_string())),
        };
        if let Some(found) = DetailAuth::from_resp(&resp) {
            // ★ 2026-12-14：这里以前 `bail!("作品列表接口要求验证")` ——
            // 未登录 / 滑块 / Argus 拦截三种被压成同一句，上层再也分不出来。
            // 现在把分类带出去（上层 `fetch_aweme_detail` 会合并进总信号）。
            return Err(DetailError {
                message: "作品列表接口要求验证".to_string(),
                detail: None,
                auth: Some(found),
            });
        }
        let list = resp
            .body
            .get("aweme_list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if list.is_empty() {
            last_error = "作品列表为空".to_string();
            break;
        }
        if let Some(item) = list.iter().find(|item| aweme_id_matches(item, aweme_id)) {
            let has_video = item.get("video").map(|v| !v.is_null()).unwrap_or(false);
            if !has_video {
                return Err(DetailError::plain("作品列表里该视频没有 video 字段"));
            }
            return Ok(item.clone());
        }
        last_error = format!("作品列表第 {} 页未找到该作品", page + 1);
        let has_more = resp
            .body
            .get("has_more")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            == 1;
        let next = resp
            .body
            .get("max_cursor")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if !has_more || next <= 0 {
            break;
        }
        max_cursor = next.to_string();
    }
    Err(DetailError::plain(last_error))
}

/// 已删除 / 无权限作品的判定：上游用 `filter_detail` 说明「为什么这条没了」，
/// 而不是用认证类错误。
///
/// 只从 body 读，不冷启代理窗 —— 这条判定必须零成本。实测（2026-12-13）：
/// id `7298145681699622182` 在纯 HTTP detail 上落进 `need_verify`（响应里带
/// 「验证」字样），而同一 URL 在页面上下文里回 `status_code:0` +
/// `filter_detail.detail_msg = "因作品权限或已被删除，无法观看，去看看其他作品吧"`。
/// 以前这里一律报「详情接口要求验证」，用户去点滑块验证永远不可能成功。
fn filter_detail_msg(body: &Value) -> Option<String> {
    let fd = body.get("filter_detail")?;
    // 上游可能把整段 filter_detail 序列化成 JSON 字符串。
    let fd = if fd.is_string() {
        serde_json::from_str::<Value>(fd.as_str()?).ok()?
    } else if fd.is_object() {
        fd.clone()
    } else {
        return None;
    };
    for key in ["detail_msg", "detailMsg", "notice", "tips"] {
        if let Some(msg) = fd.get(key).and_then(|v| v.as_str()) {
            let msg = msg.trim();
            if !msg.is_empty() {
                return Some(msg.to_string());
            }
        }
    }
    None
}

/// `filter_detail` 是否已经是**定论**：服务端完整接受了这次请求（`status_code == 0`）、
/// 却仍没给出可播的 `aweme_detail`，那 `filter_detail` 就是最终答案，不必再换签名模式重试。
fn filter_detail_conclusive(body: &Value) -> Option<String> {
    if body.get("status_code").and_then(|v| v.as_i64()) != Some(0) {
        return None;
    }
    let has_video = body
        .get("aweme_detail")
        .map(|d| !d.is_null() && d.get("video").is_some())
        .unwrap_or(false);
    if has_video {
        return None;
    }
    filter_detail_msg(body)
}

/// `aweme/detail` 回 `status_code != 0` + `aweme_detail:null` 时的**定论**文案。
///
/// ★ 2026-12-13 实测（webSign 纯 HTTP，HTTP 200）：
///
/// | aweme_id | 回包 |
/// | --- | --- |
/// | 活作品 | `status_code:0` + `aweme_detail`（120 KB） |
/// | `"abc"` / `"0"` / `"9999999999999999999"` | `{"aweme_detail":null,"status_code":5}`（95 B，无 `status_msg`） |
/// | 已下架（`7298145681699622182`） | `status_code:0` + `filter_detail.detail_msg`（342 B） |
///
/// 第三行由 `filter_detail_conclusive` 处理；前两行的「5」原来只被写成
/// 「详情接口未返回 aweme_detail（sign_mode=3）」，随后被 sign_mode=1 的 403
/// 覆盖成「详情接口要求验证」—— 用户被引去点滑块，而滑块对不存在的 ID 永远无效。
fn invalid_detail_reason(body: &Value, message: &str) -> Option<String> {
    if !body.get("aweme_detail").map(|d| d.is_null()).unwrap_or(true) {
        return None;
    }
    let code = body.get("status_code").and_then(|v| v.as_i64())?;
    if code == 0 {
        return None;
    }
    Some(format!(
        "作品不存在或 ID 不合法（status_code={code}）{}",
        status_suffix(message)
    ))
}

/// 详情链上出现过的「认证类」信号（未登录 / 要验证 / 被风控拦截）。
///
/// ★ 2026-12-14：`fetch_aweme_detail` 原来是 `anyhow::Result<Value>`，把详情接口
/// 两种 sign_mode 与 `aweme/post` 回退的所有失败压成一句字符串。`/api/parse_link`
/// 与 `/api/video_detail` 再原样回 `{"success": false, "message": "…"}` ——
/// `need_login` / `need_verify` / `blocked` / `verify_url` 一个都没有。前端
/// （`index-B4PgFG0T.js`）的解析流程是这样分支的：
///
/// ```text
/// if (i.need_login)  { dispatch("dy-cookie-invalid"); return }
/// if (i.need_verify) { Ye({ verifyUrl: i.verify_url, onResume: () => parse(r) }) }
/// ```
///
/// 两个分支都不会命中，于是用户只看到一句「链接解析失败」：Cookie 过期不会被
/// 引导去重新登录，撞上滑块/风控也不会弹验证窗，卡在没有出口的提示上。
/// 这里把认证类信号从详情链里**原样带出来**，交给两个 handler 拼进回包。
#[derive(Default, Clone)]
struct DetailAuth {
    need_login: bool,
    need_verify: bool,
    blocked: bool,
    verify_url: Option<String>,
}

impl DetailAuth {
    /// 只认 `needs_auth_action()` 的三种（未登录 / 要验证 / Argus 拦截）——
    /// 「作品已删除」「ID 不合法」不是认证问题，绝不能把用户引去点滑块。
    fn from_resp(resp: &http::ApiResponse) -> Option<Self> {
        if !resp.needs_auth_action() {
            return None;
        }
        Some(Self {
            need_login: resp.need_login,
            need_verify: resp.need_verify,
            blocked: resp.blocked,
            verify_url: resp.verify_url.clone(),
        })
    }

    /// 合并两段链上的信号（sign_mode=3 → sign_mode=1 → `aweme/post`）。
    ///
    /// 三个标志取「或」：任何一段链路说过「未登录 / 要验证 / 被拦截」，用户都可能
    /// 得先过这一关。回哪种由 [`DetailError::payload`] 的固定优先级决定
    /// （登录 > 验证 > 拦截）—— 登录态一恢复，滑块与风控通常一起消失。
    fn merge(self, other: Self) -> Self {
        Self {
            need_login: self.need_login || other.need_login,
            need_verify: self.need_verify || other.need_verify,
            blocked: self.blocked || other.blocked,
            verify_url: self.verify_url.or(other.verify_url),
        }
    }
}

fn absorb_auth(slot: &mut Option<DetailAuth>, found: DetailAuth) {
    *slot = Some(match slot.take() {
        Some(prev) => prev.merge(found),
        None => found,
    });
}

fn note_auth(slot: &mut Option<DetailAuth>, resp: &http::ApiResponse) {
    if let Some(found) = DetailAuth::from_resp(resp) {
        absorb_auth(slot, found);
    }
}

/// 详情接口失败：说清「为什么」（`message` + 可选 `detail`），并带着认证类分类。
struct DetailError {
    message: String,
    /// 完整链路文案（哪个 sign_mode 失败、列表回退为什么也失败）。只进回包的
    /// `detail` 字段与日志，不当作面向用户的主提示 —— 主提示必须是一句可操作的
    /// 话，否则前端弹出来的还是一整串技术流水账。
    detail: Option<String>,
    auth: Option<DetailAuth>,
}

impl DetailError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
            auth: None,
        }
    }

    fn auth(auth: DetailAuth, detail: String) -> Self {
        let message = if auth.need_login {
            "登录已失效，请重新登录后再试"
        } else if auth.need_verify {
            "需要完成滑块验证后重试"
        } else {
            "接口被抖音风控拦截（Argus 签名校验未通过），重试也不会通过"
        };
        Self {
            message: message.to_string(),
            detail: Some(detail),
            auth: Some(auth),
        }
    }

    /// `{"success": false, …}`，认证类失败额外带前端认的字段。
    ///
    /// 优先级固定为 登录 > 验证 > 拦截：`need_login` 成立时前端走
    /// `dy-cookie-invalid`（重新登录能把后两者一起解决）；否则 `need_verify`
    /// 带 `verify_url` 打开验证窗，回调里重试解析；最后才是 `blocked`
    /// —— 那条路重试无意义，不能让人白点一次滑块。
    fn payload(self) -> Value {
        let mut out = json!({ "success": false, "message": self.message });
        if let Some(detail) = self.detail {
            out["detail"] = json!(detail);
        }
        if let Some(auth) = self.auth {
            let need_login = auth.need_login;
            let need_verify = auth.need_verify;
            let blocked = auth.blocked;
            let verify_url = auth
                .verify_url
                .unwrap_or_else(|| "https://www.douyin.com/".to_string());
            if need_login {
                out["need_login"] = json!(true);
                out["verify_url"] = json!(verify_url);
            } else if need_verify {
                out["need_verify"] = json!(true);
                out["verify_url"] = json!(verify_url);
            } else if blocked {
                out["blocked"] = json!(true);
            }
        }
        out
    }
}

/// 取视频详情：详情接口按 Python 端策略先 skip_sign(0) 再签名(1) 双试，
/// 都失败时回退到 `aweme/post`（见 [`fetch_aweme_from_post`]）。
///
/// `current_sec_uid` 仅用于回退路径判断「是不是自己的作品」（见
/// [`publish_strategy_for`]）；空串 = 未知。
async fn fetch_aweme_detail(
    client: &DouyinClient,
    aweme_id: &str,
    fallback_sec_uid: &str,
    current_sec_uid: &str,
) -> Result<Value, DetailError> {
    let mut params = BTreeMap::new();
    params.insert("aweme_id".into(), aweme_id.to_string());
    params.insert("aid".into(), "1128".into());
    params.insert("version_name".into(), "23.5.0".into());
    params.insert("device_platform".into(), "webapp".into());
    params.insert("os".into(), "windows".into());

    let mut detail_error = String::new();
    // `filter_detail` = 服务端明确说的「作品已删除 / 无权查看」。只记录不立刻返回：
    // 万一某个 sign_mode 被风控塞了过滤说明、另一个模式仍可取到，就不能误判成已删除。
    // 整条链（两种 sign_mode + `aweme/post` 回退）都失败后才拿它当结论。
    let mut filter_msg: Option<String> = None;
    // ★ 2026-12-13：`status_code != 0` + `aweme_detail:null` 是**参数级定论**
    // （实测 `aweme_id="abc"` / `"0"` / `"9999999999999999999"` 都是
    // `{"aweme_detail":null,"status_code":5}`，95 字节，HTTP 200）。
    // 旧实现只把它写成「详情接口未返回 aweme_detail（sign_mode=3）」，
    // 随后被 sign_mode=1 的 403 覆盖成「详情接口要求验证」，最终整句变成
    // 「获取视频详情失败：详情接口要求验证（sign_mode=1）；作品列表回退失败：
    //  作品列表接口要求验证」—— 用户被引去点滑块，而滑块永远不可能成功。
    // 保留这条具体原因，最终报告时优先于「要求验证」。
    let mut param_error: Option<String> = None;
    // ★ 2026-12-14：两条 sign_mode 与 `aweme/post` 回退里出现过的认证类信号，
    // 全部链路走完还没拿到详情时用来决定失败的「类别」（见 [`DetailAuth`]）。
    let mut auth: Option<DetailAuth> = None;
    // sign_mode=3 是 webSign（`aweme/detail` 同样在受保护清单里）。
    for sign_mode in [3u8, 1u8] {
        match client
            .get(
                "/aweme/v1/web/aweme/detail/",
                params.clone(),
                &[],
                None,
                sign_mode,
            )
            .await
        {
            Ok(resp) => {
                // 能拿到可播详情就先返回 —— 哪怕 body 里也带了 `filter_detail`
                // （实测活视频回 `filter_detail: null`，但没有理由假设上游永远如此）。
                let detail = resp.body.get("aweme_detail").cloned().unwrap_or(Value::Null);
                if !detail.is_null() && detail.get("video").is_some() {
                    return Ok(detail);
                }
                // 服务端接受请求但说 ID 不合法：这是定论，别让后面的 403 盖掉它。
                if let Some(msg) = invalid_detail_reason(&resp.body, &resp.message()) {
                    param_error.get_or_insert(msg);
                }
                // 再看「作品为什么没了」：它比认证类判断更具体，也绝不该引导用户去验证。
                //
                // `status_code == 0` 表示服务端**完整接受了这次请求**，此时 `filter_detail`
                // 就是定论，可以立刻收尾，省掉后面一次注定 403 的 sign_mode=1 与一次
                // `aweme/post` 回退。反之（风控响应里夹了过滤说明）只记下来，等整条链走完再用。
                //
                // 实测（2026-12-13）：已删除 id 在 sign_mode=3 就走到了这里 —— 旧代码只判
                // `needs_auth_action()`，于是白白再打一次 sign_mode=1 并报「详情接口要求验证」。
                if let Some(msg) = filter_detail_conclusive(&resp.body) {
                    return Err(DetailError::plain(format!("作品已删除或无权查看：{msg}")));
                }
                if let Some(msg) = filter_detail_msg(&resp.body) {
                    filter_msg.get_or_insert(msg);
                }
                // 详情端点被风控时不当作「Cookie 失效」，继续换模式 / 走回退。
                // 但这一段链路确实见过「未登录 / 要验证 / 被拦截」——
                // 记下来，整条链都拿不到详情时它才是用户该被引导的方向。
                if resp.needs_auth_action() {
                    note_auth(&mut auth, &resp);
                    detail_error = format!("详情接口要求验证（sign_mode={sign_mode}）");
                    continue;
                }
                detail_error = format!("详情接口未返回 aweme_detail（sign_mode={sign_mode}）");
            }
            Err(err) => detail_error = format!("详情接口请求失败: {err}"),
        }
    }

    let post_auth = match fetch_aweme_from_post(client, aweme_id, fallback_sec_uid, current_sec_uid)
        .await
    {
        Ok(item) => return Ok(item),
        Err(err) => {
            // `fetch_aweme_from_post` 的「要求验证」也是认证类信号（以前它同样被压成字符串）。
            if let Some(found) = err.auth {
                absorb_auth(&mut auth, found);
            }
            err.message
        }
    };
    // 作品确实没了：直接说清楚，不要拼「要求验证」把用户引去点滑块。
    if let Some(msg) = filter_msg {
        return Err(DetailError::plain(format!("作品已删除或无权查看：{msg}")));
    }
    // 「ID 不合法」同样比「要求验证」具体，优先报出来。
    if let Some(msg) = param_error {
        return Err(DetailError::plain(format!("获取视频详情失败：{msg}")));
    }
    let summary = format!(
        "获取视频详情失败：{}；作品列表回退失败：{}",
        if detail_error.is_empty() {
            "详情接口无返回"
        } else {
            detail_error.as_str()
        },
        post_auth
    );
    // 有认证类信号时不要再回「一句话流水账」：`message` 换成可操作的提示，
    // 原流水账进 `detail`，`need_login`/`need_verify`/`blocked` 交给前端分支。
    match auth {
        Some(auth) => {
            eprintln!("[aweme_detail] {summary}");
            Err(DetailError::auth(auth, summary))
        }
        None => Err(DetailError::plain(summary)),
    }
}

async fn video_detail(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .or_else(|| payload.get("awemeId"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if aweme_id.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "aweme_id 不能为空");
    }
    let author_sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };
    let fallback_sec_uid = if author_sec_uid.is_empty() {
        state.config.read().await.current_sec_uid.clone()
    } else {
        author_sec_uid
    };
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    match fetch_aweme_detail(&client, &aweme_id, &fallback_sec_uid, &current_sec_uid).await {
        Ok(detail) => match format::video_detail(&detail) {
            Some(video) => ok(json!({ "success": true, "video": video })),
            None => fail("无法解析该作品"),
        },
        Err(err) => ok(err.payload()),
    }
}

async fn parse_link(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let url = payload
        .get("url")
        .or_else(|| payload.get("link"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if url.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "请输入链接");
    }
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    let aweme_id = match extract_aweme_id(&client, &url).await {
        Ok(id) => id,
        Err(err) => return fail(err.to_string()),
    };
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    match fetch_aweme_detail(&client, &aweme_id, "", &current_sec_uid).await {
        Ok(detail) => {
            let video = format::video_detail(&detail);
            let author = detail.get("author").cloned().unwrap_or_else(|| json!({}));
            let sec_uid = format::str_at(&author, "sec_uid").to_string();
            let user = fetch_user_profile(&client, &sec_uid).await.ok();
            ok(json!({
                "success": true,
                "video": video,
                "user": user.map(|u| format::user_detail_payload(&u, &sec_uid, format::str_at(&author, "nickname"))),
            }))
        }
        // ★ 2026-12-14：以前这里只回 `{"success": false, "message"}`，前端
        // `need_login`（跳重新登录）/ `need_verify`（弹验证窗 + 回调重试解析）
        // 两个分支都进不去。`err.payload()` 会带上分类字段。
        Err(err) => ok(err.payload()),
    }
}

async fn extract_aweme_id(client: &DouyinClient, url: &str) -> anyhow::Result<String> {
    // ★ 2026-12-13 修复：用户粘进来的绝大多数不是「纯链接」，而是抖音分享文案
    // （`7.53 复制打开抖音，看看【某某的作品】 https://v.douyin.com/xxx/ 复制此链接…`）。
    // 旧实现把整段文案当 URL 处理：`v.douyin.com` 命中了但 `client.http.get(<整段文案>)`
    // 必然失败 → break → 拿整段文案去匹配 `/video/` → 回「无法从链接中解析出作品 ID」。
    // 实测（本机 39143）：
    //   纯短链        → 1085ms，解析出 id 并去请求详情（失败点往后移到了详情接口）
    //   文案 + 短链   →    1ms，「无法从链接中解析出作品 ID」
    //   文案 + 完整链 →  583ms，成功（因为纯数字 id 就在文案里，恰好被 `/video/` 匹配到）
    // 所以先在文本里把 URL 抠出来，后面所有逻辑都只针对这个 URL。
    let mut target = extract_url_from_text(url);
    if target.is_empty() {
        anyhow::bail!("无法从链接中解析出作品 ID");
    }
    if target.contains("v.douyin.com") {
        // 短链跟着跳转取真实地址（最多 5 跳）。
        let mut current = target.clone();
        for _ in 0..5 {
            let Ok(resp) = client
                .http
                .get(&current)
                .header(header::USER_AGENT, http::UA)
                .send()
                .await
            else {
                break;
            };
            let next = resp.url().to_string();
            if next == current {
                break;
            }
            current = next;
        }
        target = current;
    }
    aweme_id_from_url(&target)
}

/// 从用户粘贴的文本里抠出第一个抖音链接。
///
/// 对齐 Python 版 `video_details.py::parse_share_link` 的做法：先匹配
/// `https?://…` / `www.…`，再用中英文标点截断（分享文案里 URL 后面通常紧跟
/// `复制此链接，打开Dou音搜索…`）。
///
/// 纯 URL、文案夹 URL、URL 带 query、`www.` 开头（补 `https://`）都要认；
/// 文本里根本没有链接就返回空串，交给调用方报「无法解析」。
fn extract_url_from_text(text: &str) -> String {
    let text = text.trim();
    let start = match text
        .find("https://")
        .or_else(|| text.find("http://"))
        .or_else(|| text.find("www."))
        .or_else(|| text.find("v.douyin.com"))
        .or_else(|| text.find("douyin.com"))
    {
        Some(idx) => idx,
        // 没有 scheme：只有当整串本身像 URL 时才当作链接（兜底，避免把纯 id 当链接）。
        None => {
            return if text.contains('/') || text.contains(".com") {
                text.to_string()
            } else {
                String::new()
            };
        }
    };
    let tail = &text[start..];
    let end = tail
        .find(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '，' | '。' | '！' | '？' | '；' | '、' | ',' | '!' | ';' | '"' | '<' | '>' | '】'
                )
        })
        .unwrap_or(tail.len());
    let mut url = tail[..end].trim().to_string();
    // 句末的 `.` / `)` 不可能是链接的一部分，清掉。
    while url.ends_with('.') || url.ends_with(')') {
        url.pop();
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{url}");
    }
    url
}

/// 从（已展开短链的）真实地址里取作品 ID。
///
/// ★ 2026-12-13 修复：漏了 `/note/`。图文作品的分享面板走的是
/// `https://www.douyin.com/note/<aweme_id>`（站点路由 `"^/note/.*":"note_detail"`，
/// 分享按钮 `v(m(`/note/${e}`,t))`），路径里的那串数字就是 aweme_id —— 与
/// `/video/<id>` 同构，只是前缀不同。旧实现只认 `/video/`、`aweme_id=`、
/// `modal_id=`，所以粘贴图文链接会在入口就被判成「无法解析出作品 ID」，
/// 用户看到的文案还暗示链接本身是坏的。
fn aweme_id_from_url(target: &str) -> anyhow::Result<String> {
    let patterns = ["/video/", "/note/", "aweme_id=", "modal_id="];
    for pattern in patterns {
        if let Some(idx) = target.find(pattern) {
            let rest = &target[idx + pattern.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return Ok(digits);
            }
        }
    }
    anyhow::bail!("无法从链接中解析出作品 ID")
}

async fn recommended_feed(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 50);
    let cursor = payload.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let feed_type = payload
        .get("feed_type")
        .or_else(|| payload.get("feedType"))
        .and_then(|v| v.as_str())
        .unwrap_or("featured")
        .to_string();
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    let home = matches!(feed_type.as_str(), "recommend" | "tab" | "home" | "feed" | "recommended");
    let (uri, params, headers, method) = if home {
        let mut params = BTreeMap::new();
        let refresh_index = (cursor + 1).max(1);
        params.insert("count".into(), count.to_string());
        params.insert("refresh_index".into(), refresh_index.to_string());
        params.insert("video_type_select".into(), "1".into());
        params.insert("pull_type".into(), if cursor == 0 { "0".into() } else { "2".to_string() });
        params.insert("min_window".into(), "0".into());
        params.insert("free_right".into(), "0".into());
        params.insert("view_count".into(), cursor.to_string());
        params.insert("plug_block".into(), "0".into());
        params.insert("ug_source".into(), String::new());
        params.insert("creative_id".into(), String::new());
        params.insert("webcast_sdk_version".into(), "170400".into());
        params.insert("webcast_version_code".into(), "170400".into());
        params.insert(
            "aweme_pc_rec_raw_data".into(),
            "{\"is_client\":false,\"ff_danmaku_status\":1,\"danmaku_switch_status\":0,\"is_dash_user\":1,\"related_recommend\":1,\"is_xigua_user\":0}".into(),
        );
        (
            "/aweme/v1/web/tab/feed/",
            params,
            vec![("Referer", "https://www.douyin.com/?recommend=1")],
            reqwest::Method::GET,
        )
    } else {
        let mut params = BTreeMap::new();
        params.insert("module_id".into(), "3003101".into());
        params.insert("count".into(), count.to_string());
        params.insert("pull_type".into(), "0".into());
        params.insert("refresh_index".into(), "1".into());
        params.insert("refer_type".into(), "10".into());
        params.insert("filterGids".into(), String::new());
        params.insert("presented_ids".into(), String::new());
        params.insert("refer_id".into(), String::new());
        params.insert("tag_id".into(), String::new());
        params.insert("use_lite_type".into(), "2".into());
        params.insert("Seo-Flag".into(), "0".into());
        params.insert("pre_log_id".into(), String::new());
        params.insert("pre_item_ids".into(), String::new());
        params.insert("pre_room_ids".into(), String::new());
        params.insert("pre_item_from".into(), "sati".into());
        params.insert("xigua_user".into(), "0".into());
        params.insert(
            "awemePcRecRawData".into(),
            "{\"is_xigua_user\":0,\"danmaku_switch_status\":0,\"is_client\":false}".into(),
        );
        (
            "/aweme/v2/web/module/feed/",
            params,
            vec![("Referer", "https://www.douyin.com/?recommend=1")],
            reqwest::Method::POST,
        )
    };

    let resp = match client
        .request(method, uri, None, params, &headers, 1)
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取推荐失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    // ★ 2026-12-13：以前 `.get("aweme_list").and_then(as_array).unwrap_or_default()`，
    // 上游没给列表（0 字节 / status_code 非 0）时压成空列表，紧接着又**写死**
    // `has_more: true` —— 前端拿到 `success:true, videos:[], has_more:true` 就会
    // 一直往下翻，翻多少次都还是空，转圈永远不停。与 §3.77 起定下的约定一致：
    // 没有可用数据、上游又没明确说 0，必须如实报错。
    let list = match list_or_error(&resp.body, "aweme_list", "推荐视频", &resp.message()) {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    let videos: Vec<Value> = list.iter().filter_map(|a| format::recommended_video(a)).collect();
    let next_cursor = resp
        .body
        .get("cursor")
        .or_else(|| resp.body.get("max_cursor"))
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| if videos.is_empty() { cursor as i64 } else { (cursor + 1) as i64 });
    // 上游明确给了 has_more 就听它的；没给时，有数据才继续翻页 ——
    // 空列表绝不能声称「还有更多」，否则前端会空转翻页。
    let has_more = feed_has_more(&resp.body, videos.len());
    ok(json!({
        "success": true,
        "videos": videos,
        "count": videos.len(),
        "cursor": next_cursor,
        "has_more": has_more,
        "feed_type": if home { "recommended" } else { "featured" },
    }))
}

/// 「还能不能继续翻页」。旧实现恒回 `has_more: true`，而前端是
/// `hasMore: u.has_more ?? m.length > 0`（`web/assets/index-B4PgFG0T.js`）——
/// 拿到 `true` 就一直翻。上游空回包时这就成了无限空翻。
fn feed_has_more(body: &Value, video_count: usize) -> bool {
    body.get("has_more")
        .and_then(|v| v.as_i64())
        .map(|v| v == 1)
        .unwrap_or(video_count > 0)
}

/// 「我的列表」接口（点赞视频 / 点赞作者 / 收藏视频）的统一检查。
///
/// ★ 2026-12-13 实测（真机 CDP，同一代理页同一 Cookie）：
///
/// | 请求形态 | 上游响应 | 旧代码渲染成 |
/// | --- | --- | --- |
/// | `aweme/favorite` **不带** `sec_user_id` | `{"aweme_list":null}`（19 字节，连 `status_code` 都没有） | `success:true, count:0` |
/// | `aweme/favorite` 带真实 `sec_user_id` | `status_code:0` + `aweme_list:null`（该用户没有点赞） | 同上（正常） |
/// | `aweme/listcollection` | `status_code:5` + `aweme_list:null` + `uid:"0"` | `success:true, count:0` |
///
/// 也就是说：只要上游没给可用列表，旧代码就 `.unwrap_or_default()` 成空数组 ——
/// 用户看到的是「我的点赞/收藏是空的」，于是以为账号里本来就没数据。
/// 跟 get_comments / parse_profile_body 是同一条约定：
/// **没有可用数据、上游又没明确说 0，就不能当成功**。
///
/// 诚实边界：`favorite` 那条（不带 `sec_user_id` → 19 字节 `{"aweme_list":null}`）
/// 与登录态无关，是**确定的参数缺陷**；`listcollection` 的 `status_code:5` 是在
/// 会话已失效时测到的，无法区分「参数不对」还是「未登录」，所以这里只统一成
/// 「上游没给 0 且没列表 ⇒ 报错」，不臆断成因。
/// 拉「某人的作品列表」时该不该带 `publish_video_strategy_type=2`。
///
/// ★ 2026-12-14（对照参考客户端 `MyDouyin` 的 `Posts` / `MyPosts` 两个入口，
/// 其注释记录实测：「看自己的作品带这个策略会回 8 against 0 on 2026-11-16」）：
/// 同一个 `/aweme/v1/web/aweme/post/`，看**别人**的作品要带 `=2`，
/// 看**自己**的作品必须**不带** —— 带了上游回 `status_code=8`，一条列表都不给。
/// 我们原来每个调用点都无条件写死 `"2"`，等于「点开自己的主页」这条路径
/// 在纯 HTTP 上必然失败，只能靠动作代理窗兜底碰运气。
///
/// 判定：`sec_uid` 与当前登录账号一致（两边都非空）即为「自己」。
/// 拿不到当前账号时（未登录 / 配置尚未回填）按「别人」处理 ——
/// 保持原有行为，不拿未知状态去赌，避免给别人主页制造回归。
pub(crate) fn publish_strategy_for(mut sec_uid: &str, mut current_sec_uid: &str) -> Option<&'static str> {
    sec_uid = sec_uid.trim();
    current_sec_uid = current_sec_uid.trim();
    if !current_sec_uid.is_empty() && sec_uid == current_sec_uid {
        None
    } else {
        Some("2")
    }
}

/// 翻页 `has_more` 的最终判定：上游说「还有」**且**游标真的变了。
///
/// 参考客户端每个 pager 都这么写（评论 / 回复 / 合集 / 点赞 / 收藏 / 观看历史
/// 完全一致）：`more := r.HasMore != 0 && r.Cursor != cursor`。上游在最后一页
/// 之后偶尔仍回 `has_more:1` 配一个不动的游标；前端拿到 `hasMore:true` 就继续
/// 请求，拿回同一批数据 —— 列表里无限重复同一条，每滚一次白打一次接口。
///
/// 判的是「变了」而不是「变大了」：`/aweme/v1/web/aweme/post/` 的 `max_cursor`
/// 是**发布时间的毫秒值**，翻页是往更早的方向走，游标单调**变小**
/// （参考客户端 `PostsFrom` 注释：「Douyin's cursor is a publish time in ms,
/// the videos published before it coming next」）。写成 `>` 会让作品列表第二页
/// 直接判定成「没有更多」。
///
/// 另外排除 `next == 0`：游标塌回 0 说明已经走到底，再拿 0 请求只会重来第一页。
pub(crate) fn paged_has_more(reported: i64, prev_cursor: u64, next_cursor: u64) -> bool {
    reported != 0 && next_cursor != prev_cursor && next_cursor != 0
}

/// 从回包里按候选键读游标（数字或数字字符串两种形态都认）。
///
/// 各端点的游标字段名不一致（`max_cursor` / `cursor`），类型也不一致
/// （web 端多数给数字，个别给字符串），统一在这里收口。
pub(crate) fn cursor_field(body: &Value, keys: &[&str]) -> u64 {
    for key in keys {
        match body.get(*key) {
            Some(Value::Number(n)) => {
                if let Some(v) = n.as_u64() {
                    return v;
                }
                if let Some(f) = n.as_f64() {
                    if f >= 0.0 {
                        return f as u64;
                    }
                }
            }
            Some(Value::String(s)) => {
                if let Ok(v) = s.trim().parse::<u64>() {
                    return v;
                }
            }
            _ => {}
        }
    }
    0
}

pub(crate) fn list_or_error(
    body: &Value,
    key: &str,
    what: &str,
    message: &str,
) -> anyhow::Result<Vec<Value>> {
    if let Some(list) = body.get(key).and_then(|v| v.as_array()) {
        return Ok(list.clone());
    }
    match body.get("status_code").and_then(|v| v.as_i64()) {
        // 明确 0：上游认可这次请求，只是列表为空（例如用户还没点过赞）。
        Some(0) => Ok(Vec::new()),
        Some(code) => anyhow::bail!("获取{what}失败（status_code={code}）{}", status_suffix(message)),
        // 连 status_code 都没有：请求形态不对（实测就是漏了 sec_user_id）。
        None => anyhow::bail!(
            "获取{what}失败：上游未返回列表（可能缺少 sec_user_id 或登录态失效）{}",
            status_suffix(message)
        ),
    }
}

/// 「我的列表」（点赞视频/点赞作者/收藏视频/收藏合集）返回空时，先确认会话还在不在。
///
/// ★ 2026-12-13 实测（webSign 纯 HTTP，同一 Cookie、同一分钟内）：
///
/// | 请求 | 上游回包 |
/// | --- | --- |
/// | `/user/profile/self/` | `status_code:8, "用户未登录"`（323 B） |
/// | `/aweme/favorite/?sec_user_id=<自己>` | `status_code:0` + `aweme_list:null`，`uid`/`sec_uid` 都是真实值（207 B） |
/// | `/aweme/favorite/?sec_user_id=<另一个有 46 个点赞的用户>` | 同上，**逐字节一致** |
///
/// 会话失效后 `favorite` 用 `status_code:0` + 空列表表达「没给你数据」，与「这个
/// 用户确实没点过赞」的响应无法区分，`list_or_error` 单看 body 只能判成正常空
/// （`favorite_with_real_sec_uid_and_empty_list_is_ok` 那条测试锁的就是这个语义）。
/// 但同一个 Cookie 下 `profile/self` 明说未登录、`verify_cookie` 正在提示
/// 「登录已失效」，两边自相矛盾 —— 用户看到的是「我的点赞是空的」。
///
/// 所以：**只有列表为空**时才补一次 `check_cookie`，会话确实失效就回 `need_login`。
/// 有数据零额外开销。要验证 / 被风控 / 网络失败不在这里下结论，仍按空列表返回，
/// 由既有链路提示。
fn empty_my_list_needs_login(state: &http::CookieState) -> bool {
    matches!(state, http::CookieState::NotLoggedIn)
}

pub(crate) async fn empty_my_list_login_gap(client: &DouyinClient, what: &str) -> Option<Response> {
    if !empty_my_list_needs_login(&http::check_cookie(client).await) {
        return None;
    }
    Some(ok(json!({
        "success": false,
        "need_login": true,
        "message": format!("请先登录后查看{what}（当前登录已失效，上游不会返回列表）"),
    })))
}

/// 点赞列表必须指明「谁」的点赞。上游对缺省 `sec_user_id` 的响应是
/// `{"aweme_list":null}`（19 字节、无 status_code），任何登录态都一样。
///
/// 优先用调用方给的 sec_uid；没给就用当前登录账号（`config.current_sec_uid`，
/// 与 `video_detail` 的回退口径一致）。
fn my_sec_uid(payload_sec_uid: &str, current_sec_uid: &str) -> anyhow::Result<String> {
    let own = payload_sec_uid.trim();
    if !own.is_empty() {
        return Ok(own.to_string());
    }
    let current = current_sec_uid.trim();
    if current.is_empty() {
        anyhow::bail!("请先登录，再查看点赞列表");
    }
    Ok(current.to_string())
}

async fn liked_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 100);
    let cursor = payload.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let payload_sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先登录后使用点赞视频" }));
    };
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let sec_uid = match my_sec_uid(&payload_sec_uid, &current_sec_uid) {
        Ok(v) => v,
        Err(err) => return fail(err.to_string()),
    };
    let mut params = BTreeMap::new();
    params.insert("sec_user_id".into(), sec_uid);
    params.insert("count".into(), count.to_string());
    params.insert("max_cursor".into(), cursor.to_string());
    params.insert("min_cursor".into(), "0".into());
    params.insert("whale_cut_token".into(), String::new());
    params.insert("cut_version".into(), "1".into());
    let headers = vec![(
        "Referer",
        "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
    )];
    // sign_mode=3 = webSign（`aweme/favorite` 在受保护清单里，a_bogus 无效）。
    let resp = match client.get("/aweme/v1/web/aweme/favorite/", params, &headers, None, 3).await {
        Ok(r) => r,
        Err(err) => return fail(format!("获取点赞视频失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    let list = match list_or_error(&resp.body, "aweme_list", "点赞视频", &resp.message()) {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    if list.is_empty() {
        if let Some(resp) = empty_my_list_login_gap(&client, "点赞视频").await {
            return resp;
        }
    }
    let videos: Vec<Value> = list.iter().filter_map(|a| format::recommended_video(a)).collect();
    let next_cursor = cursor_field(&resp.body, &["max_cursor", "cursor"]);
    ok(json!({
        "success": true,
        "data": videos,
        "count": videos.len(),
        "cursor": next_cursor,
        "has_more": paged_has_more(
            resp.body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0),
            cursor,
            next_cursor,
        ),
    }))
}

async fn liked_authors(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 100);
    let payload_sec_uid = payload
        .get("sec_uid")
        .or_else(|| payload.get("secUid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先登录后使用点赞作者" }));
    };
    let current_sec_uid = state.config.read().await.current_sec_uid.clone();
    let sec_uid = match my_sec_uid(&payload_sec_uid, &current_sec_uid) {
        Ok(v) => v,
        Err(err) => return fail(err.to_string()),
    };
    let mut params = BTreeMap::new();
    params.insert("sec_user_id".into(), sec_uid);
    params.insert("count".into(), count.to_string());
    params.insert("max_cursor".into(), "0".into());
    let resp = match client
        .get("/aweme/v1/web/aweme/favorite/", params, &[], None, 3)
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取点赞作者失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    let list = match list_or_error(&resp.body, "aweme_list", "点赞作者", &resp.message()) {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    if list.is_empty() {
        if let Some(resp) = empty_my_list_login_gap(&client, "点赞作者").await {
            return resp;
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut authors = Vec::new();
    for aweme in &list {
        let author = aweme.get("author").cloned().unwrap_or_else(|| json!({}));
        let sec_uid = format::str_at(&author, "sec_uid").to_string();
        if sec_uid.is_empty() || !seen.insert(sec_uid.clone()) {
            continue;
        }
        authors.push(format::search_user_payload(&author, None));
    }
    ok(json!({ "success": true, "authors": authors, "count": authors.len() }))
}

async fn collected_videos(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 100);
    let cursor = payload.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let Some(client) = state.client().await else {
        return ok(json!({ "success": false, "need_login": true, "message": "请先登录后使用收藏视频" }));
    };
    let mut params = BTreeMap::new();
    params.insert("count".into(), count.to_string());
    params.insert("cursor".into(), cursor.to_string());
    let headers = vec![
        (
            "Referer",
            "https://www.douyin.com/user/self?from_tab_name=main&showTab=favorite_collection",
        ),
        ("Origin", "https://www.douyin.com"),
        ("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8"),
    ];
    // sign_mode=3 = webSign。POST 时参数放 URL query、body 留空（放 body 会 403）。
    let resp = match client
        .request(reqwest::Method::POST, "/aweme/v1/web/aweme/listcollection/", None, params, &headers, 3)
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取收藏视频失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    // 收藏接口的列表在 aweme_list 或 data[].aweme_info
    let mut raw: Vec<Value> = match list_or_error(&resp.body, "aweme_list", "收藏视频", &resp.message()) {
        Ok(list) => list,
        Err(err) => {
            // 上游也可能把列表藏在 data[].aweme_info 里，先看一眼再决定报不报错。
            let nested: Vec<Value> = resp
                .body
                .get("data")
                .and_then(|v| v.as_array())
                .map(|data| {
                    data.iter()
                        .filter_map(|item| item.get("aweme_info").cloned())
                        .collect()
                })
                .unwrap_or_default();
            if nested.is_empty() {
                return fail(err.to_string());
            }
            nested
        }
    };
    if raw.is_empty() {
        if let Some(data) = resp.body.get("data").and_then(|v| v.as_array()) {
            raw = data
                .iter()
                .filter_map(|item| item.get("aweme_info").cloned())
                .collect();
        }
    }
    let videos: Vec<Value> = raw.iter().filter_map(|a| format::recommended_video(a)).collect();
    if videos.is_empty() {
        if let Some(resp) = empty_my_list_login_gap(&client, "收藏视频").await {
            return resp;
        }
    }
    ok(json!({
        "success": true,
        "data": videos,
        "count": videos.len(),
        "cursor": cursor_field(&resp.body, &["cursor", "max_cursor"]),
        "has_more": paged_has_more(
            resp.body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0),
            cursor,
            cursor_field(&resp.body, &["cursor", "max_cursor"]),
        ),
    }))
}

async fn get_comments(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .or_else(|| payload.get("awemeId"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if aweme_id.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "aweme_id 不能为空");
    }
    let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 50);
    let cursor = payload.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let insert_ids = payload.get("insert_ids").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    let mut params = BTreeMap::new();
    params.insert("aweme_id".into(), aweme_id.clone());
    params.insert("cursor".into(), cursor.to_string());
    params.insert("count".into(), count.to_string());
    params.insert("pc_img_format".into(), "webp".into());
    params.insert("item_type".into(), "0".into());
    params.insert("insert_ids".into(), insert_ids);
    params.insert("whale_cut_token".into(), String::new());
    params.insert("cut_version".into(), "1".into());
    params.insert("rcFT".into(), String::new());
    let referer = format!("https://www.douyin.com/video/{aweme_id}");
    let headers = vec![
        ("Origin", "https://www.douyin.com"),
        ("Referer", referer.as_str()),
        ("sec-fetch-site", "same-site"),
    ];

    let resp = match client
        .get(
            "/aweme/v1/web/comment/list/",
            params,
            &headers,
            Some("https://www-hj.douyin.com"),
            1,
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return fail(format!("获取评论失败: {err}")),
    };
    if resp.needs_auth_action() {
        return auth_error(&resp);
    }
    let comments = match parse_comments_body(&resp.body, &resp.message()) {
        Ok(list) => list,
        Err(err) => return fail(err.to_string()),
    };
    let next_cursor = cursor_field(&resp.body, &["cursor", "max_cursor"]);
    ok(json!({
        "success": true,
        "comments": comments,
        "total": resp.body.get("total").and_then(|v| v.as_i64()).unwrap_or(comments.len() as i64),
        "cursor": next_cursor,
        // ★ 2026-12-14：评论的 `cursor` 也是「变了才继续」——上游末页之后
        // 偶发回 `has_more:1` + 同一个 cursor，前端 `loadMore` 会把同一批评论
        // 无限追加（参考客户端 `Comments` 的 `more := HasMore != 0 && Cursor > cursor`）。
        "has_more": paged_has_more(
            resp.body.get("has_more").and_then(|v| v.as_i64()).unwrap_or(0),
            cursor,
            next_cursor,
        ),
    }))
}

/// 上游 `danmaku/get_v2` 单次窗口能返回的最大时长（毫秒）。
///
/// ★ 2026-12-06 根因修复（用户报「弹幕没有了」）：服务端会把 `end_time`
/// 静默夹到 `start_time + 32000` —— 请求 `[0, 1200000]` 返回的仍然是
/// `start_time:0, end_time:32000`。所以想拿整片弹幕必须按 32 秒切片扫。
///
/// 旧实现调的是 `/aweme/v1/web/danmaku/list/`，那个接口的 `cursor` 完全无效
/// （传 0 / 100 / 100000 返回同一批）、`has_more` 恒为 1、并且只给最早那一批：
/// 实测 668 秒的视频只拿到 `offset_time` ≤ 22.2 秒的 187 条，播放到 3 分钟之后
/// 弹幕层就永远是空的（前端只在 `offset_time ∈ (上次时间, 当前时间]` 时弹出）。
const DANMAKU_WINDOW_MS: u64 = 32_000;

/// 最多实际发出多少个窗口请求（32s × 120 ≈ 64 分钟）。
/// 超过这个量就不逐片铺满，而是按等距步长抽片覆盖整条时间轴（见下方 `stride`），
/// 否则一小时以上的视频后半段会完全没有弹幕。
const DANMAKU_MAX_WINDOWS: u64 = 120;

/// 单次 `/api/get_danmaku` 最多返回多少条（去重后），避免超大 payload。
const DANMAKU_MAX_ITEMS: usize = 3000;

/// 作品 id 是否可能是一个真实的 aweme_id。
///
/// ★ 2026-12-13 实测：`danmaku/get_v2` 对**不存在的 id 不报错**。`abc` / `0` / `123`
/// 与一个格式合法但不存在的 19 位 id，回包**完全同形**（232 字节、
/// `status_code:0`、`total:0`、`danmaku_list:null`）——和「这条作品真的没有弹幕」
/// 一模一样。于是 `/api/get_danmaku` 对垃圾 id 回 `success:true, total:0`，
/// 前端只会安静地不渲染弹幕，用户无从知道是 id 错了还是没人发弹幕。
///
/// 真实作品 id 是 19 位 snowflake，纯数字；和 `valid_mix_id` 用同一套判据
/// （15..=24 位），接口边界上就能定案，不必再打一次上游。
fn valid_aweme_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && (15..=24).contains(&id.len())
}

async fn get_danmaku(State(state): State<SharedState>, Json(payload): Json<Value>) -> Response {
    let aweme_id = payload
        .get("aweme_id")
        .or_else(|| payload.get("awemeId"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if aweme_id.is_empty() {
        return fail_with_code(StatusCode::BAD_REQUEST, "aweme_id 不能为空");
    }
    // 垃圾 id 上游会回「成功 + 0 条」，见 `valid_aweme_id` 的实测说明。
    if !valid_aweme_id(&aweme_id) {
        return fail_with_code(StatusCode::BAD_REQUEST, "作品 id 不合法");
    }
    let duration_raw = payload.get("duration").and_then(|v| v.as_u64()).unwrap_or(0);
    // ★ 单位归一化：前端 `fullscreen-player` 传的是 **秒**
    // （`Uc(e, Math.round(Ue||0), 0, 100)`，实测 11.4 秒的视频传 `duration:11`），
    // 而窗口按毫秒切。不做归一会把 936 秒的长视频算成 936ms ⇒ 只扫一片 0–32s，
    // 播过长视频前 32 秒就再也弹不出弹幕（这正是用户报的「弹幕没有了」）。
    // 正常视频时长（秒）不会超过一小时 3600，据此区分两种量纲。
    let duration = if duration_raw > 0 && duration_raw <= 3_600 {
        duration_raw * 1000
    } else {
        duration_raw
    };
    // 显式窗口（给了 start_time/end_time 就只打这一个），用于零星补拉/调试。
    let explicit_window = match (
        payload.get("start_time").and_then(|v| v.as_u64()),
        payload.get("end_time").and_then(|v| v.as_u64()),
    ) {
        (Some(s), Some(e)) if e > s => Some((s, e)),
        _ => None,
    };
    // 只取「我自己发的」那批（参考实现 `MyDanmaku`）：发错的弹幕要能找回来
    // 才能撤回，否则用户只能看着它一直挂着。
    //
    // ★ 不另开一次扫描：`get_v2` 回包本来就带 `user_id`，在同一次全片扫描里
    // 过滤即可（参考实现因为按「一片 32 秒」由调用方逐片驱动，才需要独立函数）。
    // 过滤必须发生在**抽样之前** —— 抽样按时间等距取，先抽会把大多数自己的
    // 弹幕抽掉，用户看到「我发的弹幕只剩两条」。
    let want_mine = payload
        .get("mine")
        .or_else(|| payload.get("only_mine"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let my_uid = if want_mine {
        crate::im::current_uid_of(&crate::config::Config::load())
    } else {
        String::new()
    };
    if want_mine && my_uid.is_empty() {
        return fail_with_code(
            StatusCode::BAD_REQUEST,
            "还没有当前账号的数字 uid，无法筛选自己的弹幕",
        );
    }
    let Some(client) = state.client().await else {
        return fail_with_code(StatusCode::BAD_REQUEST, "请先设置Cookie");
    };

    // 按 32 秒切片铺满整片。`duration` 还没拿到（0）时至少打第一片，
    // 保证进视频就能看到开头那批弹幕。
    //
    // ★ 片数超过上限时等距抽片，而不是从 0 开始截断：
    // 之前是 `for i in 0..n` + `n = n.min(40)`，一小时以上的视频只覆盖前 21 分钟，
    // 播到后面弹幕层永远空（实测 2450s 的视频 `max offset_time` 只有 1278s）。
    let mut windows: Vec<(u64, u64)> = Vec::new();
    match explicit_window {
        Some((s, e)) => windows.push((s, e.min(s + DANMAKU_WINDOW_MS))),
        None => {
            let span = duration.max(DANMAKU_WINDOW_MS);
            let total = span.div_ceil(DANMAKU_WINDOW_MS);
            let n = total.min(DANMAKU_MAX_WINDOWS).max(1);
            // 需要抽片时按等距步长前进，最后一个窗口钉在片尾，保证结尾也有弹幕。
            let stride = if total > n { total as f64 / n as f64 } else { 1.0 };
            for i in 0..n {
                let start = if total > n {
                    ((i as f64 * stride) as u64) * DANMAKU_WINDOW_MS
                } else {
                    i * DANMAKU_WINDOW_MS
                };
                let start = start.min(span.saturating_sub(DANMAKU_WINDOW_MS));
                windows.push((start, start + DANMAKU_WINDOW_MS));
            }
            windows.dedup();
        }
    }

    let referer = format!("https://www.douyin.com/video/{aweme_id}");
    // 并发 3 路：单片 ~40KB，全片（11 分钟 21 片）约 1 秒；串行会到 3 秒以上。
    let mut stream = futures_util::stream::iter(windows.into_iter().map(|(start, end)| {
        let client = client.clone();
        let aweme_id = aweme_id.clone();
        let referer = referer.clone();
        async move {
            let mut params = BTreeMap::new();
            params.insert("group_id".into(), aweme_id.clone());
            params.insert("item_id".into(), aweme_id);
            params.insert("start_time".into(), start.to_string());
            params.insert("end_time".into(), end.to_string());
            let headers = vec![
                ("Origin", "https://www.douyin.com"),
                ("Referer", referer.as_str()),
                ("sec-fetch-site", "same-site"),
            ];
            let res = client
                .get("/aweme/v1/web/danmaku/get_v2/", params, &headers, None, 0)
                .await;
            (start, res)
        }
    }))
    .buffer_unordered(3);

    let mut danmaku: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut server_total: i64 = 0;
    let mut last_error = String::new();
    let mut windows_ok = 0usize;
    // 有窗口被认证类错误拦过。`buffer_unordered(3)` 的完成顺序不保证，
    // 所以上面「start == 0 才当认证失败」的判据可能被其它窗口抢先
    // （0 号窗被拦、32 号窗先回），最后仍会落到「成功 + 0 条」。
    // 这里记一笔，收尾时兜底：一条都没拿到却又被拦过，就不是「没弹幕」。
    let mut auth_blocked = false;

    while let Some((start, res)) = stream.next().await {
        let resp = match res {
            Ok(r) => r,
            Err(err) => {
                last_error = format!("获取弹幕失败: {err}");
                continue;
            }
        };
        if resp.needs_auth_action() {
            // 第一片就被拦才当认证失败上报；后续片被拦按空片跳过，
            // 免得因为一次瞬时限流把整片弹幕全丢掉。
            if windows_ok == 0 && start == 0 {
                return auth_error(&resp);
            }
            auth_blocked = true;
            continue;
        }
        windows_ok += 1;
        if let Some(total) = resp.body.get("total").and_then(|v| v.as_i64()) {
            server_total = server_total.max(total);
        }
        if let Some(list) = resp.body.get("danmaku_list").and_then(|v| v.as_array()) {
            for item in list {
                // 只要我自己的：在去重/排序/抽样之前就筛掉别人发的。
                if want_mine {
                    let uid = item
                        .get("user_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if uid != my_uid {
                        continue;
                    }
                }
                let key = item
                    .get("danmaku_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("{}:{}", start, item));
                if seen.insert(key) {
                    danmaku.push(format::danmaku_item(item));
                }
            }
        }
    }

    if windows_ok == 0 && !last_error.is_empty() {
        return fail(last_error);
    }
    // 有窗口被拦、且一条弹幕都没拿到：说「没弹幕」是不诚实的。
    if danmaku.is_empty() && auth_blocked {
        return fail("获取弹幕被抖音风控拦截（部分时间片未返回），稍后重试或换个账号/网络再试");
    }
    // 上游按片返回无序，统一按出现时间排好，前端就不必再排序。
    danmaku.sort_by_key(|item| {
        item.get("offset_time")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    });
    // ★ 超量时不能直接 `truncate`：排序后一刀切会把时间轴后半段全部丢掉，
    // 表现成「长视频只有前 100 秒有弹幕」。改成按时间均匀抽样，保证整片都有。
    let truncated = danmaku.len() > DANMAKU_MAX_ITEMS;
    if truncated {
        let step = danmaku.len() as f64 / DANMAKU_MAX_ITEMS as f64;
        let mut sampled = Vec::with_capacity(DANMAKU_MAX_ITEMS);
        for i in 0..DANMAKU_MAX_ITEMS {
            let idx = (i as f64 * step) as usize;
            if let Some(item) = danmaku.get(idx) {
                sampled.push(item.clone());
            }
        }
        danmaku = sampled;
    }

    ok(json!({
        "success": true,
        "danmaku": danmaku,
        "total": danmaku.len(),
        "server_total": server_total,
        "window_ms": DANMAKU_WINDOW_MS,
        "truncated": truncated,
        // 只要自己的那批时，回传实际用于筛选的 uid，前端可以据此给「撤回」
        // 按钮加判据（`item.user_id == my_uid` 才允许删）。
        "mine": want_mine,
        "my_uid": my_uid,
        // 已经一次扫完整片，没有下一页。
        "cursor": 0,
        "has_more": false,
    }))
}

// ── 媒体代理 ────────────────────────────────────────────────────────────────

/// 单次可透传的最大分片，避免把整段视频读进内存。
const MAX_PROXY_RANGE_BYTES: u64 = 4 * 1024 * 1024;

/// 「这个 video_id 的 1080p H.264 打不通，实际可用档位是 720p」——按作品缓存下来，
/// 免得一个 177MB 的视频（前端按 4MB 分段请求）每个分片都先吃一次 403 再降档重打。
/// key 用 video_id 而不是整条 URL：URL 里的签名/时间戳每次都变。
static RATIO_FALLBACK: OnceLock<std::sync::Mutex<HashMap<String, (u32, std::time::Instant)>>> =
    OnceLock::new();
const RATIO_FALLBACK_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

fn ratio_fallback_cache() -> &'static std::sync::Mutex<HashMap<String, (u32, std::time::Instant)>> {
    RATIO_FALLBACK.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn cached_fallback_ratio(video_id: &str) -> Option<u32> {
    let guard = ratio_fallback_cache().lock().ok()?;
    guard.get(video_id).and_then(|(height, at)| {
        if at.elapsed() < RATIO_FALLBACK_TTL {
            Some(*height)
        } else {
            None
        }
    })
}

fn remember_fallback_ratio(video_id: &str, height: u32) {
    if let Ok(mut guard) = ratio_fallback_cache().lock() {
        // 粗粒度控制容量：条目天然按作品数量增长，几百条量级，到 512 条清一次。
        if guard.len() > 512 {
            guard.clear();
        }
        guard.insert(video_id.to_string(), (height, std::time::Instant::now()));
    }
}

/// 抖音重签播放地址里的 `video_id=...`（用于「这个作品没有 1080p」的缓存键）。
fn douyin_play_video_id(url: &str) -> Option<String> {
    if !url.contains("/aweme/v1/play/") {
        return None;
    }
    let pos = url.find("video_id=")? + "video_id=".len();
    let end = url[pos..].find('&').map(|i| pos + i).unwrap_or(url.len());
    let id = &url[pos..end];
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// 抖音重签播放地址里的 `ratio=NNNp` 的 NNN。
fn douyin_play_ratio(url: &str) -> Option<u32> {
    let pos = url.find("ratio=")? + "ratio=".len();
    let end = url[pos..].find('&').map(|i| pos + i).unwrap_or(url.len());
    url[pos..end].trim_end_matches('p').parse::<u32>().ok()
}

/// 把 URL 的 `ratio=` 换成指定高度；不是抖音 play 接口或没有 ratio 时返回 None。
fn douyin_play_ratio_variants_with(url: &str, height: u32) -> Option<String> {
    if !url.contains("/aweme/v1/play/") {
        return None;
    }
    let pos = url.find("ratio=")?;
    // `pos` 是 `ratio=` 里 `r` 的位置；值从 `value_start` 开始。
    // 拼回去时要取 `..pos`（不含 `ratio=`），否则会拼成 `ratio=ratio=720p`
    // —— 服务端把整串当档位，直接按「无效档位」回落到默认档（实测仍给 1080p），
    // 于是「降档兜底」看着成功、实际一点没降（2026-12-11 实测日志：
    // `ratio 降档成功: …&ratio=ratio=720p&line=0`）。
    let value_start = pos + "ratio=".len();
    let value_end = url[value_start..]
        .find('&')
        .map(|i| value_start + i)
        .unwrap_or(url.len());
    Some(format!(
        "{}ratio={height}p{}",
        &url[..pos],
        &url[value_end..]
    ))
}

/// 从抖音重签播放地址里取出 `ratio=NNNp`，生成逐档更低的候选（1080→720→540→480）。
/// 不是抖音 play 接口、没有 ratio、或 ratio 解析不出来时返回空表（表示不做降档）。
fn douyin_play_ratio_variants(url: &str) -> Vec<String> {
    let Some(current) = douyin_play_ratio(url) else {
        return Vec::new();
    };
    if current == 0 {
        return Vec::new();
    }
    [1080u32, 720, 540, 480]
        .into_iter()
        .filter(|height| *height < current)
        .filter_map(|height| douyin_play_ratio_variants_with(url, height))
        .collect()
}

fn cap_range(range: &str) -> String {
    // 仅处理 "bytes=start-" / "bytes=start-end" 两种单区间形式。
    let Some(rest) = range.strip_prefix("bytes=") else {
        return range.to_string();
    };
    if rest.contains(',') {
        return range.to_string();
    }
    let mut parts = rest.split('-');
    let start: u64 = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
    let end = parts.next().unwrap_or("").trim();
    if end.is_empty() {
        return format!("bytes={}-{}", start, start + MAX_PROXY_RANGE_BYTES - 1);
    }
    let end_num: u64 = end.parse().unwrap_or(0);
    if end_num.saturating_sub(start) + 1 > MAX_PROXY_RANGE_BYTES {
        format!("bytes={}-{}", start, start + MAX_PROXY_RANGE_BYTES - 1)
    } else {
        range.to_string()
    }
}

/// 封面图降采样的默认上限（设备像素，最长边）。
///
/// 推荐流一个屏里 40~120 张封面，抖音给的原图动辄 `1078×1920`，而卡片实际
/// 只有 `246×138` 左右；Chrome 按原图解码后仅这一屏就吃掉 60MB 以上位图。
/// 实测把解码后尺寸压到 512 以内，位图占用降到 1/6 左右，肉眼无差别。
const DEFAULT_COVER_MAX_PX: u32 = 512;

/// 降采样的硬上限：超过这个字节数就不解码（大图无谓地占内存和时间）。
const MAX_DOWNSAMPLE_INPUT_BYTES: usize = 12 * 1024 * 1024;

/// 把一张封面图缩到最长边不超过 `max_px`，重新编码成 JPEG。
///
/// 为什么要走服务端：抖音图片签名与「主机 + 路径 + 模板后缀」整体绑定，
/// 前端把 `~tplv-dy-vqe2-sr-opt1:640:480:q80.webp` 改成 `:320:240:`、
/// 或给无模板的 `obj/` 直链追加模板，一律 403（实测复现两次）。所以只能
/// 在代理层自己缩。
///
/// 失败（解码不了、图太小、非图片字节）一律返回 `None`，调用方回退成
/// 原样透传，绝不因为降采样把图弄丢。
fn downsample_cover(bytes: &[u8], max_px: u32) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    // 带透明通道的图（PNG/部分 WEBP）不缩：JPEG 没有 alpha，转过去透明区域会
    // 变成黑块。这类图在我们这里极少（封面/头像都是不透明 webp/jpeg），
    // 直接原样透传最安全。
    if img.color().has_alpha() {
        return None;
    }
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= max_px {
        // 本来就够小，原图比重新编码的更清晰、也不会更大。
        return None;
    }
    let scale = max_px as f32 / w.max(h) as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    // Triangle 在「缩一半以上」时仍然干净，Lanczos3 更贵且收益有限。
    //
    // 注意：`DynamicImage` 的 `GenericImageView::Pixel` 是 `Rgba<u8>`，所以
    // 对 `DynamicImage` 直接调用 `imageops::resize` 得到的是 RGBA 缓冲，
    // 而 JPEG 编码器不接受 RGBA（只会报
    // `The encoder or decoder for Jpeg does not support the color type Rgba8`
    // 然后被 `.ok()?` 吞掉 → 整条降采样静默失效，这一版就是这么没生效的）。
    let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
    let rgb = resized.to_rgb8();
    let mut out = Vec::with_capacity((nw * nh / 2) as usize);
    let mut cursor = std::io::Cursor::new(&mut out);
    // 75 是实测的甜点：同一样本 512×384 下 q82=45KB / q75=38KB / q65=32KB，
    // 而卡片只有 246 CSS px 宽（DPR2 ≈ 492 设备 px），q75 肉眼无差别。
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 75);
    rgb.write_with_encoder(encoder).ok()?;
    Some(out)
}

/// `/api/media/proxy` 允许代理的主机后缀。
///
/// ★ 2026-12-13 实测：以前这个 handler 对 `url` 参数**一分校验都没有**，
/// 直接拿 `state.http` 去 GET 任意地址并原样回传 —— 一个跑在 127.0.0.1:39143
/// 的 SSRF 代理。实测三条：
///   1. `?url=http://127.0.0.1:39143/api/config` → 200 + 本站配置 JSON；
///   2. `?url=http://127.0.0.1:9223/json/version` → 200 + CDP 版本信息；
///   3. `?url=http://127.0.0.1:8787/` → 200 + 隔壁 `smart_gateway.py` 的探活 JSON。
/// 更糟的是它会把**当前账号的完整 Cookie**（8650 字节）当 `Cookie` 头发给目标：
/// 用本机临时 HTTP server 收款，实测收到 `Cookie`(8650B) + `Referer`。
/// 也就是说 WebView 里任意脚本都能借这条路由把登录 Cookie 打到自己的服务器上。
///
/// 现在只放行抖音自家的 CDN / API 域（见 `MEDIA_PROXY_ALLOW_SUFFIXES`），
/// 并且 Cowboy 到 CDN 时**不再附带 Cookie**（实测 `douyinvod` / `douyinpic`
/// 带不带 Cookie 都回 206，CDN 靠 URL 里的签名而不是 Cookie）。
const MEDIA_PROXY_ALLOW_SUFFIXES: &[&str] = &[
    "douyin.com",
    "douyinpic.com",
    "douyinvod.com",
    "douyinstatic.com",
    "douyinlive.com",
    "douyincdn.com",
    "amemv.com",
    "byteimg.com",
    "bytecdn.com",
    "byteoversea.com",
    "ibytedtos.com",
    "pstatp.com",
    "snssdk.com",
    "bytedance.com",
    "zijieapi.com",
    // ── B 站（第二个平台）────────────────────────────────────────────
    // ★ 2026-12-14 实测：B 站图床对 `Referer: https://www.douyin.com/` 回 **403**，
    // 对 `bilibili.com` 或空 Referer 回 200。所以除了放行域名，`build_req` 里
    // 还要按目标主机换 Referer（见 `media_proxy_referer`），否则前端封面全空。
    "hdslb.com",
    "biliimg.com",
    "bilivideo.com",
    "bilibili.com",
];

/// 从绝对 URL 里取小写主机名（解析失败回空串）。
fn target_host_bare(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        })
        .unwrap_or_default()
}

/// 代理目标该带哪个 `Referer`。
///
/// 抖音 CDN 只认 `douyin.com`；B 站图床/视频分片只认 `bilibili.com`（带抖音的
/// Referer 实测直接 403），所以必须按主机分流，不能一个常量走天下。
fn media_proxy_referer(host: &str) -> &'static str {
    if host.ends_with("hdslb.com")
        || host.ends_with("biliimg.com")
        || host.ends_with("bilivideo.com")
        || host.ends_with("bilibili.com")
    {
        "https://www.bilibili.com/"
    } else {
        "https://www.douyin.com/"
    }
}

/// `host` 是否等于 `suffix` 或它的子域（`evil-douyin.com` 不算）。
fn host_matches_suffix(host: &str, suffix: &str) -> bool {
    host == suffix || host.ends_with(&format!(".{suffix}"))
}

/// 这条目标主机是否需要登录 Cookie。
///
/// 只有抖音的 API / 网页域需要；CDN（`douyinvod` / `douyinpic` /
/// `douyinstatic` / `byteimg`…）用 URL 签名鉴权，塞 Cookie 只是白白暴露凭据。
fn media_proxy_wants_cookie(host: &str) -> bool {
    host_matches_suffix(host, "douyin.com") || host_matches_suffix(host, "amemv.com")
}

/// 校验 `/api/media/proxy` 的 `url`，返回规范化后的主机名。
///
/// 拒绝：非 http(s)、IP 字面量、带 userinfo（`http://a@host/`）、
/// 非 80/443 端口、以及不在白名单里的域。
pub(crate) fn media_proxy_host(url: &str) -> Result<String, (StatusCode, String)> {
    let parsed = url::Url::parse(url)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("url 不是合法绝对地址: {e}")))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("只支持 http/https，收到 {scheme}"),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "url 里不允许带用户名/密码".to_string(),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err((StatusCode::BAD_REQUEST, "url 缺少主机名".to_string()));
    };
    // `http://127.0.0.1:9223/`、`http://[::1]:8787/` 这类本机目标直接拒。
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return Err((
            StatusCode::FORBIDDEN,
            "只允许抖音的 CDN / API 域名，不接受 IP 地址".to_string(),
        ));
    }
    if let Some(port) = parsed.port() {
        if port != 80 && port != 443 {
            return Err((
                StatusCode::FORBIDDEN,
                format!("只允许 80/443 端口，收到 {port}"),
            ));
        }
    }
    // 末尾的点（`douyin.com.`）在 DNS 上等价，前缀比较前先削掉。
    let host_norm = host.trim_end_matches('.').to_ascii_lowercase();
    if !MEDIA_PROXY_ALLOW_SUFFIXES
        .iter()
        .any(|suffix| host_matches_suffix(&host_norm, suffix))
    {
        return Err((
            StatusCode::FORBIDDEN,
            format!("只允许代理抖音的媒体域名，{host_norm} 不在白名单"),
        ));
    }
    Ok(host_norm)
}

async fn media_proxy(
    State(state): State<SharedState>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(url) = query.get("url").cloned().filter(|u| !u.is_empty()) else {
        return fail_with_code(StatusCode::BAD_REQUEST, "缺少 url 参数");
    };
    let target_host = match media_proxy_host(&url) {
        Ok(host) => host,
        Err((code, message)) => return fail_with_code(code, message),
    };
    let media_type = query.get("media_type").cloned().unwrap_or_else(|| "video".into());
    let is_image = media_type == "image" || media_type == "cover";
    // 前端可以按卡片实际尺寸传 `mx`（设备像素，最长边）；不传就按默认 512。
    // 传 0 表示不要降采样（详情页大图预览用）。
    let cover_max_px = query
        .get("mx")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_COVER_MAX_PX)
        .clamp(0, 2048);

    // Range 与 Cookie 在「降档重打」时都要原样复用，所以先算好，再交给闭包。
    // 客户端同样先取出来：`state.http` 是 `RwLock`，闭包里不能 await。
    let download_http = state.http_client().await;
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|range| {
        if is_image {
            range.to_string()
        } else {
            cap_range(range)
        }
    });
    // 部分 CDN 会校验 Cookie，带上当前账号的。
    //
    // ★ 2026-12-13：只在目标确实是抖音的网页/API 域时才带。CDN 一律不带 ——
    // 实测 `douyinvod` / `douyinpic` 带不带 Cookie 都是 206（靠 URL 签名），
    // 而之前“无条件附加”让这条路由成了凭据外泄通道。
    let cookie_header = {
        let cfg = state.config.read().await;
        if cfg.cookie.is_empty() {
            None
        } else {
            Some(cfg.cookie.clone())
        }
    };

    let build_req = |target: &str| {
        let mut req = download_http
            .get(target)
            .header(header::USER_AGENT, http::UA)
            .header(
                header::REFERER,
                media_proxy_referer(&target_host_bare(target)),
            )
            .header(header::ACCEPT, "*/*")
            .header(header::ACCEPT_ENCODING, "identity;q=1, *;q=0");
        if let Some(range) = range_header.as_ref() {
            if let Ok(value) = HeaderValue::from_str(range) {
                req = req.header(header::RANGE, value);
            }
        }
        let wants_cookie = url::Url::parse(target)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
            .is_some_and(|h| media_proxy_wants_cookie(&h));
        if wants_cookie {
            if let Some(cookie) = cookie_header.as_ref() {
                if let Ok(value) = HeaderValue::from_str(cookie) {
                    req = req.header(header::COOKIE, value);
                }
            }
        }
        req
    };

    // 命中过降档缓存的作品，直接按记得的档位打，省掉一次注定 403 的往返。
    let video_id = douyin_play_video_id(&url);
    let effective_url = match video_id.as_deref().and_then(cached_fallback_ratio) {
        Some(height) => douyin_play_ratio_variants_with(&url, height).unwrap_or_else(|| url.clone()),
        None => url.clone(),
    };

    let mut upstream = match build_req(&effective_url).send().await {
        Ok(r) => r,
        Err(err) => return fail_with_code(StatusCode::BAD_GATEWAY, format!("上游请求失败: {err}")),
    };

    // ── 重签清晰度降档兜底 ─────────────────────────────────────────────
    // 抖音的 `aweme/v1/play/?video_id=…&ratio=1080p` 只是「请求按这个高度转码」，
    // 作品本身可能根本没有 1080p 的 H.264 版本（高分辨率那条是 H.265，WebView2
    // 解不了）。这时上游不回 302 而是直接 403，和「签名过期」长得一模一样。
    // 前端重试打的是同一个 URL，三次用完还是 403，用户只能看到「媒体加载失败」。
    // 所以这里在服务端把 ratio 逐档降下去再打一次：能拿到可播的就用，拿不到才 502。
    // 注意排除 416：那是「请求的字节区间越界」，换清晰度也没用（反而会把
    // 一次普通的越界 seek 变成一次画质切换），交给下面的 416 透传分支处理。
    let upstream_code = upstream.status();
    if !(upstream_code.is_success()
        || upstream_code == StatusCode::PARTIAL_CONTENT
        || upstream_code == StatusCode::RANGE_NOT_SATISFIABLE)
    {
        for alt in douyin_play_ratio_variants(&url) {
            match build_req(&alt).send().await {
                Ok(r) if r.status().is_success() || r.status() == StatusCode::PARTIAL_CONTENT => {
                    eprintln!("[media_proxy] ratio 降档成功: {alt}");
                    if let (Some(id), Some(height)) = (video_id.as_deref(), douyin_play_ratio(&alt)) {
                        remember_fallback_ratio(id, height);
                    }
                    upstream = r;
                    break;
                }
                _ => {}
            }
        }
    }

    let upstream_status = upstream.status();

    // ── 416 必须原样透传，不能折成 502 ────────────────────────────────
    //
    // 2026-12-05 实测的卡死机制：播放器 seek 到一个已越过文件尾的位置时，
    // 上游 CDN 回 `416 Range Not Satisfiable`，本函数以前把它统一折成 502。
    // Chrome 的媒体栈对 416 有明确语义（「请求区间不存在，调整区间」），
    // 对 502 则当成网络故障 —— 于是 `<video>` 永久停在
    // `seeking=true / currentTime 冻死 / paused=false`，界面一直转圈，
    // 而 renderer+gpu 还在照跑 CPU。这正是用户报的「卡住不动还吃 CPU」。
    //
    // 复现：`Range: bytes=37748736-` 打一个 20329611 字节的视频 ⇒ 上游 416。
    // 改成透传 416 + `Content-Range: bytes */<total>` 后，播放器会自己回到
    // 有效区间，不再进死锁。
    if upstream_status == StatusCode::RANGE_NOT_SATISFIABLE {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        // 上游若给了 `Content-Range: bytes */<total>` 就带上，播放器靠它
        // 知道真实长度并重新规划区间；没给也不影响 416 语义。
        if let Some(value) = upstream.headers().get(header::CONTENT_RANGE) {
            resp.headers_mut().insert(header::CONTENT_RANGE, value.clone());
        }
        resp.headers_mut().insert(
            header::ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        );
        resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        return resp;
    }

    // 其余非 2xx（典型是直链签名过期后 CDN 返回 403 HTML）绝不能透传 body：
    // 把 HTML 喂给 <video> 只会得到 MEDIA_ELEMENT_ERROR: Format error，
    // 前端反而无法判断是「链接过期」。这里返回结构化 502，让播放器走换链逻辑。
    if !(upstream_status.is_success() || upstream_status == StatusCode::PARTIAL_CONTENT) {
        let code = upstream_status.as_u16();
        let mut resp = Response::new(Body::from(
            json!({
                "success": false,
                "message": "上游媒体不可用",
                "upstream_status": code,
            })
            .to_string(),
        ));
        *resp.status_mut() = StatusCode::BAD_GATEWAY;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        if let Ok(value) = HeaderValue::from_str(&code.to_string()) {
            resp.headers_mut().insert(HeaderName::from_static("x-bd-upstream-status"), value);
        }
        resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        return resp;
    }

    let status = StatusCode::from_u16(upstream_status.as_u16()).unwrap_or(StatusCode::OK);

    // ── 图片降采样分支（Ren 的封面内存优化）──────────────────────────────
    // 只处理「纯图片 + 未请求 Range + max_px>0」这一种最常见的情况；其它
    // （视频分片、带 Range 的请求、mx=0）继续走下面的流式透传，不碰。
    //
    // 为什么要挡在流式透传前面：`<img>` 是按响应体的原始像素解码的，抖音
    // 给的封面常常是屏幕尺寸的 5~8 倍，一个屏就吃 60MB 位图。缩到卡片
    // 实际需要的大小能把这块内存砍到 1/6，而且下载体积也小得多。
    if is_image && cover_max_px > 0 && !headers.contains_key(header::RANGE) {
        let content_type = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let declared_len = upstream
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);

        // 只处理位图。SVG 之类交给浏览器（转码只会更糟）。
        let is_bitmap = content_type.starts_with("image/")
            && !content_type.contains("svg")
            && !content_type.contains("gif");
        // 体积上限：超大图别在这里解码，直接透传。
        let small_enough = declared_len == 0 || declared_len <= MAX_DOWNSAMPLE_INPUT_BYTES;

        if is_bitmap && small_enough {
            match upstream.bytes().await {
                Ok(raw) => {
                    if raw.len() <= MAX_DOWNSAMPLE_INPUT_BYTES {
                        if let Some(shrunk) = downsample_cover(&raw, cover_max_px) {
                            let mut resp = Response::new(Body::from(shrunk));
                            *resp.status_mut() = StatusCode::OK;
                            resp.headers_mut().insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("image/jpeg"),
                            );
                            resp.headers_mut().insert(
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("public, max-age=86400"),
                            );
                            resp.headers_mut().insert(
                                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                                HeaderValue::from_static("*"),
                            );
                            // 让前端/调试能看出这张图是被缩过的。
                            resp.headers_mut().insert(
                                HeaderName::from_static("x-bd-cover-downsampled"),
                                HeaderValue::from_str(&cover_max_px.to_string()).unwrap(),
                            );
                            return resp;
                        }
                        // 成功读到了但不需要缩（本来就小）：原样回，省一次上游请求。
                        let mut resp = Response::new(Body::from(raw.to_vec()));
                        *resp.status_mut() = status;
                        if !content_type.is_empty() {
                            if let Ok(value) = HeaderValue::from_str(&content_type) {
                                resp.headers_mut().insert(header::CONTENT_TYPE, value);
                            }
                        }
                        resp.headers_mut().insert(
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("public, max-age=86400"),
                        );
                        resp.headers_mut().insert(
                            header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            HeaderValue::from_static("*"),
                        );
                        return resp;
                    }
                    // 超限：这里已经没法再流式转发了（body 已被消费），原样回。
                    let mut resp = Response::new(Body::from(raw.to_vec()));
                    *resp.status_mut() = status;
                    if let Ok(value) = HeaderValue::from_str(&content_type) {
                        resp.headers_mut().insert(header::CONTENT_TYPE, value);
                    }
                    resp.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=86400"),
                    );
                    resp.headers_mut().insert(
                        header::ACCESS_CONTROL_ALLOW_ORIGIN,
                        HeaderValue::from_static("*"),
                    );
                    return resp;
                }
                // 读取上游 body 失败：把响应消耗掉了，只能回 502 让前端重试。
                Err(err) => {
                    return fail_with_code(
                        StatusCode::BAD_GATEWAY,
                        format!("读取封面数据失败: {err}"),
                    );
                }
            }
        }
    }

    let mut out = Response::new(Body::empty());
    *out.status_mut() = status;
    let pass_keys = [
        header::CONTENT_TYPE,
        header::CONTENT_RANGE,
        header::CONTENT_LENGTH,
        header::ACCEPT_RANGES,
        header::ETAG,
        header::LAST_MODIFIED,
    ];
    for key in pass_keys {
        if let Some(value) = upstream.headers().get(&key) {
            out.headers_mut().insert(key, value.clone());
        }
    }
    if !out.headers().contains_key(header::ACCEPT_RANGES) && !is_image {
        out.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    let cache_control = if is_image {
        "public, max-age=86400"
    } else {
        "public, max-age=3600"
    };
    out.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_str(cache_control).unwrap());
    out.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );

    let stream = upstream.bytes_stream();
    *out.body_mut() = Body::from_stream(stream);
    out
}

/// `/api/local-media` 的放行判据。
///
/// ★ 2026-12-13 实测：以前这里只判 `exists() && is_file()`，于是
/// `GET /api/local-media?path=C:/Windows/win.ini` 直接回 **200 + win.ini 全文**。
/// 服务只监听 127.0.0.1，但 WebView 里任何页面（包括抖音自己的页面、
/// 以及被注入的任意脚本）都能对本机端口发跨域请求，当时挂的
/// `CorsLayer::permissive()` 还替它把 CORS 头补齐了 —— 等于给整台机器开了
/// 一个任意文件读取口子。（CORS 已在 §3.99 收窄到本应用 Origin，
/// 入口也会拒跨站请求；但这一层路径校验仍然必要，见 §3.99 的残余风险说明。）
///
/// 现在只放行「下载目录子树内 + 扩展名是媒体」的文件：
/// 前端拿 `local-media` 的地方只有下载历史的 `path`（`downloads-view` 的
/// `Pe(t.path)`、播放器的本地文件），它们全部来自对 `base_dir` 的扫描。
fn local_media_path_allowed(
    root: &std::path::Path,
    requested: &std::path::Path,
) -> Result<std::path::PathBuf, (StatusCode, &'static str)> {
    if !requested.is_file() {
        return Err((StatusCode::NOT_FOUND, "文件不存在"));
    }
    // 必须规范化后再比：`..`、8.3 短名、目录联接/符号链接都在这步收敛掉，
    // 否则 `D:/下载/../Windows/win.ini` 这种路径能骗过前缀判断。
    let Ok(target) = std::fs::canonicalize(requested) else {
        return Err((StatusCode::NOT_FOUND, "文件不存在"));
    };
    let Ok(root) = std::fs::canonicalize(root) else {
        return Err((StatusCode::NOT_FOUND, "下载目录不存在，请先在设置页选择目录"));
    };
    if !target.starts_with(&root) {
        return Err((StatusCode::FORBIDDEN, "只允许读取下载目录内的文件"));
    }
    let ext = target
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !crate::download_api::LOCAL_MEDIA_EXTENSIONS.contains(&ext.as_str()) {
        return Err((StatusCode::FORBIDDEN, "只允许读取媒体文件（视频/图片/音频）"));
    }
    Ok(target)
}

async fn local_media(
    State(state): State<SharedState>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw) = query.get("path").cloned().filter(|p| !p.is_empty()) else {
        return fail_with_code(StatusCode::BAD_REQUEST, "缺少 path 参数");
    };
    let root = {
        let config = state.config.read().await;
        if config.base_dir.trim().is_empty() {
            crate::config::default_download_dir()
        } else {
            std::path::PathBuf::from(&config.base_dir)
        }
    };
    let path = match local_media_path_allowed(&root, std::path::Path::new(&raw)) {
        Ok(p) => p,
        Err((code, message)) => return fail_with_code(code, message),
    };
    // ★ 2026-12-04：以前这里用 `tokio::fs::read` 把**整个文件**读进内存再切片。
    // 播放器每 seek 一次就发一个 Range 请求，一个 1 GB 的 4K 视频播一遍
    // 会反复分配/释放整份文件 → 内存峰值暴涨、GC 压力大、seek 卡顿。
    // 现在改成按需读取：只有 Range 请求就只读请求的那一段，磁盘流式送给播放器。
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => return fail_with_code(StatusCode::INTERNAL_SERVER_ERROR, "读取文件失败"),
    };
    let total = meta.len();

    // 支持 Range，配合播放器 seek。
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some((start, end)) = parse_byte_range(range, total) {
            let len = end - start + 1;
            // 只读这一段（上限 4 MB），不再把整份文件读进内存。
            let slice = match read_file_range(&path, start, len).await {
                Ok(v) => v,
                Err(_) => return fail_with_code(StatusCode::INTERNAL_SERVER_ERROR, "读取文件失败"),
            };
            let mut resp = Response::new(Body::from(slice));
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(mime.as_ref()).unwrap());
            resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total)).unwrap(),
            );
            resp.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&len.to_string()).unwrap(),
            );
            return resp;
        }
    }

    // 无 Range 时（下载/整段播放）只能整份返回，但这种情况浏览器基本不用。
    let Ok(data) = tokio::fs::read(&path).await else {
        return fail_with_code(StatusCode::INTERNAL_SERVER_ERROR, "读取文件失败");
    };
    let mut resp = Response::new(Body::from(data));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(mime.as_ref()).unwrap());
    resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&total.to_string()).unwrap(),
    );
    resp
}

/// 从文件的 `start` 偏移读 `len` 字节（不读取前面或后面的内容）。
async fn read_file_range(path: &std::path::Path, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await?;
    }
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).await?;
    Ok(buf)
}

/// 解析单段 `Range: bytes=start-end`（`end` 可省），并夹到 `MAX_PROXY_RANGE_BYTES`。
///
/// 返回 `None` 表示这个 Range 没法满足（多段、起点越界、格式非法），调用方应当
/// 退回整文件响应（HTTP 允许服务端忽略 Range）。
fn parse_byte_range(range: &str, total: u64) -> Option<(u64, u64)> {
    let rest = range.trim().strip_prefix("bytes=")?;
    // 多段 Range（`bytes=0-1,5-6`）不处理，交给播放器退回单段。
    if rest.contains(',') {
        return None;
    }
    let mut it = rest.split('-');
    let head = it.next().unwrap_or("").trim();
    let tail = it.next().unwrap_or("").trim();
    if total == 0 {
        return None;
    }
    let (start, end) = if head.is_empty() {
        // `bytes=-N`：最后 N 字节。
        let n: u64 = tail.parse().ok()?;
        if n == 0 {
            return None;
        }
        (total.saturating_sub(n), total - 1)
    } else {
        let start: u64 = head.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if tail.is_empty() {
            total - 1
        } else {
            tail.parse::<u64>().ok()?.min(total - 1)
        };
        if end < start {
            return None;
        }
        (start, end)
    };
    // 不一次吐超过上限，避免一次 Range 拉完整部大文件。
    let end = end.min(start.saturating_add(MAX_PROXY_RANGE_BYTES) - 1);
    Some((start, end.min(total - 1)))
}

async fn clipboard_write(Json(payload): Json<Value>) -> Response {
    let text = payload
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    // 无额外依赖：调用系统 clip.exe（Windows 自带）。
    let mut cmd = tokio::process::Command::new("cmd");
    cmd.args(["/c", "clip"])
        .stdin(std::process::Stdio::piped());
    // 后台进程不要弹黑框（否则每次复制链接都会在桌面闪一下控制台）。
    #[cfg(windows)]
    {
        // tokio 的 Command 自带 creation_flags（Windows）。
        cmd.creation_flags(0x0800_0000);
    }
    // ★ 2026-12-13 巡检：原来 `spawn` 成功就回 `success:true`，`write_all` 和
    // `wait` 的结果全是 `let _ =`。clip.exe 在无桌面会话 / 被策略禁用 / 管道写入
    // 失败时都会「起得来但什么也没复制」，前端照样提示「已复制」，用户粘贴出来
    // 是上一份旧内容 —— 典型的伪成功。现在三件事都要看到成功才算成功：
    // 进程起来、文本写完并关闭 stdin、退出码为 0。
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return fail(format!("写入剪贴板失败: {err}")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        if let Err(err) = stdin.write_all(text.as_bytes()).await {
            // 写不进去就关掉管道（clip 会自己退出），别把子进程留在那儿等 EOF。
            drop(stdin);
            let _ = child.wait().await;
            return fail(format!("写入剪贴板失败（传输中断）: {err}"));
        }
        // 必须显式关闭：`clip` 要读到 stdin 的 EOF 才会把内容交给系统。
        drop(stdin);
    }
    match child.wait().await {
        Ok(status) if status.success() => ok(json!({ "success": true })),
        Ok(status) => fail(format!("写入剪贴板失败（clip 退出码 {status}）")),
        Err(err) => fail(format!("写入剪贴板失败（等待 clip 失败）: {err}")),
    }
}

mod sign {
    /// 与 JS encodeURIComponent 对齐的百分号编码。
    pub fn encode_component(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for byte in value.as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~'
                | b'*' | b'\'' | b'(' | b')' => out.push(*byte as char),
                _ => out.push_str(&format!("%{:02X}", byte)),
            }
        }
        out
    }
}

#[cfg(test)]
mod ratio_variant_tests {
    use super::*;

    const PLAY: &str = "https://www.douyin.com/aweme/v1/play/?video_id=v0200fg10000dcdbrbnog65tldltf5lg&ratio=1080p&line=0&aid=6383";

    #[test]
    fn rewrite_keeps_single_ratio_prefix() {
        // 回归：旧实现拼成 `ratio=ratio=720p`，服务端当成无效档位回落到默认档，
        // 「降档兜底」表面成功实际一点没降。
        let out = douyin_play_ratio_variants_with(PLAY, 720).expect("should rewrite");
        assert!(out.contains("ratio=720p"), "got {out}");
        assert!(!out.contains("ratio=ratio="), "got {out}");
        assert_eq!(out, PLAY.replace("ratio=1080p", "ratio=720p"));
    }

    #[test]
    fn rewrite_when_ratio_is_last_param() {
        let url = "https://x/aweme/v1/play/?video_id=abc&ratio=1080p";
        assert_eq!(
            douyin_play_ratio_variants_with(url, 480).unwrap(),
            "https://x/aweme/v1/play/?video_id=abc&ratio=480p"
        );
    }

    #[test]
    fn rewrite_rejects_non_play_url() {
        assert!(douyin_play_ratio_variants_with("https://x/other?a=1&ratio=1080p", 720).is_none());
        assert!(douyin_play_ratio_variants_with("https://x/aweme/v1/play/?a=1", 720).is_none());
    }

    #[test]
    fn variants_are_strictly_lower_and_parseable() {
        let variants = douyin_play_ratio_variants(PLAY);
        let heights: Vec<u32> = variants.iter().filter_map(|u| douyin_play_ratio(u)).collect();
        assert_eq!(heights, vec![720, 540, 480]);
        assert!(variants.iter().all(|v| !v.contains("ratio=ratio=")));
    }

    #[test]
    fn unknown_api_path_returns_404_json() {
        // 回归：主路由挂了 `ServeDir(index.html)` 兜底，未知 `/api/*` 曾回
        // `200 text/html`，前端 `r.json()` 抛 `Unexpected token '<'`。
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let uri: axum::http::Uri = "/api/nonexistent_xyz?x=1".parse().expect("uri");
        let resp = rt.block_on(api_not_found(uri));
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(ct.starts_with("application/json"), "content-type={ct}");
        let body = rt
            .block_on(axum::body::to_bytes(resp.into_body(), 64 * 1024))
            .expect("body");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("接口不存在"), "body={text}");
        assert!(text.contains("/api/nonexistent_xyz"), "body={text}");
        assert!(
            !text.contains("<html") && !text.contains("<!DOCTYPE"),
            "不应回前端页面: {text}"
        );
    }

    #[test]
    fn variants_empty_when_ratio_missing_or_zero() {
        assert!(douyin_play_ratio_variants("https://x/aweme/v1/play/?video_id=abc").is_empty());
        assert!(douyin_play_ratio_variants("https://x/aweme/v1/play/?video_id=abc&ratio=0p").is_empty());
        // 已经是 480p 时没有更低的档，不该生成任何候选。
        assert!(douyin_play_ratio_variants("https://x/aweme/v1/play/?ratio=480p").is_empty());
    }
}

#[cfg(test)]
mod filter_detail_tests {
    use super::*;

    /// 实测样本（2026-12-13，id `7298145681699622182`，页面上下文回包）：
    /// 上游用 `filter_detail` 说明「这条为什么没了」，纯 HTTP 下同一个 id 却落进
    /// `need_verify`，于是前端提示「详情接口要求验证」并弹出验证引导 —— 用户无论
    /// 怎么验证都看不到这条作品。必须先把 `filter_detail` 读出来。
    #[test]
    fn object_form_yields_deleted_message() {
        let body = serde_json::json!({
            "status_code": 0,
            "filter_detail": {
                "detail_msg": "因作品权限或已被删除，无法观看，去看看其他作品吧",
                "notice": "",
                "filter_reason": "status_deleted"
            }
        });
        assert_eq!(
            filter_detail_msg(&body).as_deref(),
            Some("因作品权限或已被删除，无法观看，去看看其他作品吧")
        );
    }

    /// 上游有时把整段 filter_detail 序列化成 JSON 字符串塞回来，同样要认。
    #[test]
    fn json_string_form_is_parsed() {
        let body = serde_json::json!({
            "status_code": 0,
            "filter_detail": "{\"detail_msg\":\"作品已删除\"}"
        });
        assert_eq!(filter_detail_msg(&body).as_deref(), Some("作品已删除"));
    }

    /// 备用字段名与空白值：`detail_msg` 为空时继续往后找 `notice`，全空则不算命中。
    #[test]
    fn falls_back_across_keys_and_ignores_blank() {
        let body = serde_json::json!({
            "filter_detail": {"detail_msg": "   ", "notice": "无权查看"}
        });
        assert_eq!(filter_detail_msg(&body).as_deref(), Some("无权查看"));
        let blank = serde_json::json!({"filter_detail": {"detail_msg": "  ", "notice": "\t"}});
        assert_eq!(filter_detail_msg(&blank), None);
    }

    /// 正常视频（没有 filter_detail）不能被误判成已删除 —— 这条锁住「零误报」。
    #[test]
    fn missing_or_odd_filter_detail_yields_none() {
        let cases = [
            serde_json::json!({"status_code": 0, "aweme_detail": {}}),
            serde_json::json!({"filter_detail": null}),
            serde_json::json!({"filter_detail": 0}),
            serde_json::json!({"filter_detail": {}}),
            // 非法 JSON 字符串：不能 panic，也不能返回垃圾消息。
            serde_json::json!({"filter_detail": "{not json"}),
        ];
        for body in cases {
            assert_eq!(filter_detail_msg(&body), None, "body={body}");
        }
    }

    /// `status_code == 0` + 无可播详情 + 有 `filter_detail` = 定论，立刻收尾。
    ///
    /// 这是实测到的真实路径：已删除 id 在 **sign_mode=3 就** 回了 200 +
    /// `filter_detail`，旧代码却继续打 sign_mode=1（注定 403）和 `aweme/post`
    /// 回退，最后把「要求验证」报给用户，多花两次请求还指错方向。
    #[test]
    fn conclusive_only_when_accepted_and_no_video() {
        let deleted = serde_json::json!({
            "status_code": 0,
            "filter_detail": {"detail_msg": "因作品权限或已被删除，无法观看，去看看其他作品吧"}
        });
        assert_eq!(
            filter_detail_conclusive(&deleted).as_deref(),
            Some("因作品权限或已被删除，无法观看，去看看其他作品吧")
        );

        // 真拿到可播详情时，filter_detail 再怎么说也不能判成已删除。
        let live = serde_json::json!({
            "status_code": 0,
            "aweme_detail": {"video": {"play_addr": {"url_list": []}}},
            "filter_detail": {"detail_msg": "不该被采纳"}
        });
        assert_eq!(filter_detail_conclusive(&live), None);

        // 非 0 的 status_code 是风控/异常，不是定论 —— 必须继续走后续模式。
        let risky = serde_json::json!({
            "status_code": 8,
            "filter_detail": {"detail_msg": "已删除"}
        });
        assert_eq!(filter_detail_conclusive(&risky), None);
        assert_eq!(
            filter_detail_conclusive(&serde_json::json!({"status_code": 0})),
            None
        );
    }

    /// 逐字照抄的真实回包（2026-12-13，`7298145681699622182`，webSign 纯 HTTP 200）。
    /// 这就是修复前后的分界线：旧代码在这里落进 `needs_auth_action()` 分支，
    /// 一路打到 sign_mode=1 并回「详情接口要求验证」。
    #[test]
    fn real_deleted_response_body() {
        let body = serde_json::json!({
            "aweme_detail": null,
            "filter_detail": {
                "aweme_id": "7298145681699622182",
                "detail_msg": "因作品权限或已被删除，无法观看，去看看其他作品吧",
                "filter_reason": "status_self_see",
                "icon": "https://p3.douyinpic.com/aweme-server-static-resource/reflow_notice_icon1.png~tplv-obj.image",
                "notice": "抱歉，作品不见了"
            },
            "log_pb": {"impr_id": "202612130913469D6F23B759FEA8AA4C52"},
            "status_code": 0
        });
        assert_eq!(
            filter_detail_conclusive(&body).as_deref(),
            Some("因作品权限或已被删除，无法观看，去看看其他作品吧")
        );
        let resp = crate::http::ApiResponse {
            status: 200,
            body,
            need_verify: false,
            need_login: false,
            blocked: false,
            verify_url: None,
        };
        // 这条 200 响应本身不触发认证分支；旧代码因此只记下「未返回 aweme_detail」，
        // 接着去打 sign_mode=1（那次才 403 → need_verify），把结论带偏成「要求验证」。
        assert!(!resp.needs_auth_action());
    }

    /// 逐字照抄（2026-12-13，`aweme_id:"abc"` / `"0"` / `"9999999999999999999"` 三者
    /// 完全一致，95 字节，HTTP 200）。旧实现的最终文案是「详情接口要求验证」。
    #[test]
    fn detail_with_status_5_and_null_detail_reports_bad_id() {
        let body = serde_json::json!({
            "aweme_detail": null,
            "log_pb": {"impr_id": "2026121314132772119BE2988C2E2B1128"},
            "status_code": 5
        });
        let msg = invalid_detail_reason(&body, "").expect("非 0 且无详情必须给出定论");
        assert!(msg.contains("status_code=5"), "{msg}");
        assert!(msg.contains("不存在"), "要说明是作品/ID 的问题：{msg}");
        // 带 status_msg 时原样带上。
        let msg = invalid_detail_reason(&body, "参数错误").unwrap();
        assert!(msg.contains("参数错误"), "{msg}");
    }

    /// 不能被误伤：活作品（有 detail）与「已删除但 status 0」（由 filter_detail 负责）
    /// 都不能被这条判成「ID 不合法」。
    #[test]
    fn invalid_detail_reason_ignores_live_and_deleted() {
        let live = serde_json::json!({
            "status_code": 0,
            "aweme_detail": {"video": {"play_addr": {"url_list": []}}}
        });
        assert_eq!(invalid_detail_reason(&live, ""), None);
        let deleted = serde_json::json!({
            "status_code": 0,
            "aweme_detail": null,
            "filter_detail": {"detail_msg": "因作品权限或已被删除，无法观看，去看看其他作品吧"}
        });
        assert_eq!(invalid_detail_reason(&deleted, ""), None);
        // status_code 缺失 / 为 0 都不下结论。
        assert_eq!(invalid_detail_reason(&serde_json::json!({"aweme_detail": null}), ""), None);
    }
}

/// ★ 2026-12-14：`/api/parse_link` 与 `/api/video_detail` 以前把详情链的一切失败
/// 压成 `{"success": false, "message": "…"}`，前端 `need_login` / `need_verify`
/// 分支永远进不去。这里锁住「分类不丢」这条口径。
#[cfg(test)]
mod detail_auth_tests {
    use super::*;

    fn resp(need_login: bool, need_verify: bool, blocked: bool) -> http::ApiResponse {
        http::ApiResponse {
            status: if blocked { 403 } else { 200 },
            body: serde_json::json!({"status_code": 0}),
            need_verify,
            need_login,
            blocked,
            verify_url: None,
        }
    }

    /// 未登录：回包必须带 `need_login` + `verify_url`，前端才会跳重新登录。
    /// 且 `message` 要是可操作的一句话，不能是「详情接口要求验证（sign_mode=1）…」
    /// 这种流水账 —— 流水账放 `detail`。
    #[test]
    fn login_failure_surfaces_need_login() {
        let err = DetailError::auth(
            DetailAuth::from_resp(&resp(true, false, false)).unwrap(),
            // 真实链路给的 detail 是这种流水账（带 sign_mode），主提示由其改写。
            "获取视频详情失败：详情接口要求验证（sign_mode=3）".into(),
        );
        let payload = err.payload();
        assert_eq!(payload["success"], serde_json::json!(false));
        assert_eq!(payload["need_login"], serde_json::json!(true));
        assert!(payload.get("need_verify").is_none(), "{payload}");
        assert_eq!(payload["verify_url"], serde_json::json!("https://www.douyin.com/"));
        let msg = payload["message"].as_str().unwrap();
        assert!(msg.contains("重新登录"), "{msg}");
        assert!(!msg.contains("sign_mode"), "主提示不该是流水账：{msg}");
        assert!(payload["detail"].as_str().unwrap().contains("sign_mode"));
    }

    /// 滑块：必须带 `need_verify` + `verify_url`，前端据此弹验证窗并回调重试。
    #[test]
    fn verify_failure_surfaces_need_verify_and_url() {
        let mut r = resp(false, true, false);
        r.verify_url = Some("https://www.douyin.com/search/x?verify=1".into());
        let err = DetailError::auth(DetailAuth::from_resp(&r).unwrap(), "detail".into());
        let payload = err.payload();
        assert_eq!(payload["need_verify"], serde_json::json!(true));
        assert_eq!(
            payload["verify_url"],
            serde_json::json!("https://www.douyin.com/search/x?verify=1"),
            "上游给了具体验证地址就必须透传"
        );
        assert!(payload.get("need_login").is_none(), "{payload}");
    }

    /// Argus 拦截：只回 `blocked`，绝不能顺手打开验证窗 —— 那条路点了也过不了。
    #[test]
    fn blocked_failure_does_not_open_verify_window() {
        let err = DetailError::auth(DetailAuth::from_resp(&resp(false, false, true)).unwrap(), "d".into());
        let payload = err.payload();
        assert_eq!(payload["blocked"], serde_json::json!(true));
        assert!(payload.get("need_verify").is_none(), "{payload}");
        assert!(payload.get("need_login").is_none(), "{payload}");
        let msg = payload["message"].as_str().unwrap();
        assert!(msg.contains("风控"), "{msg}");
    }

    /// 「作品已删除 / ID 不合法」不是认证问题：回包不能带任何认证字段，
    /// 否则用户会被引去点一个永远不可能成功的滑块。
    #[test]
    fn non_auth_failures_carry_no_auth_fields() {
        let payload = DetailError::plain("作品已删除或无权查看：因作品权限或已被删除…").payload();
        assert_eq!(payload["success"], serde_json::json!(false));
        for key in ["need_login", "need_verify", "blocked", "verify_url"] {
            assert!(payload.get(key).is_none(), "{key} 不该出现：{payload}");
        }
        assert!(payload.get("detail").is_none(), "单句失败不需要 detail：{payload}");
    }

    /// 一定成功的响应（status_code 0 / 无认证信号）不进分类槽。
    #[test]
    fn healthy_response_is_not_auth_class() {
        assert!(DetailAuth::from_resp(&resp(false, false, false)).is_none());
    }

    /// 真实链路常见的组合：sign_mode=3 回 403（need_verify）、sign_mode=1 回
    /// Argus（blocked）。必须按「验证优先」回 `need_verify` —— 用户点一次滑块
    /// 有机会过，而 `blocked` 是死路。
    #[test]
    fn verify_wins_over_blocked_when_both_seen() {
        let mut slot: Option<DetailAuth> = None;
        note_auth(&mut slot, &resp(false, true, false));
        note_auth(&mut slot, &resp(false, false, true));
        let payload = DetailError::auth(slot.unwrap(), "d".into()).payload();
        assert_eq!(payload["need_verify"], serde_json::json!(true));
        assert!(payload.get("blocked").is_none(), "验证可选 → 不报死路：{payload}");
        assert!(payload.get("verify_url").is_some());
    }

    /// 链路合并：sign_mode=3 说「要验证」、`aweme/post` 说「未登录」时，
    /// 两个信号都要留下（未登录优先展示，因为它能一次解决两者）。
    #[test]
    fn merge_keeps_signals_from_whole_chain() {
        let mut slot: Option<DetailAuth> = None;
        note_auth(&mut slot, &resp(false, true, false));
        absorb_auth(&mut slot, DetailAuth::from_resp(&resp(true, false, false)).unwrap());
        let merged = slot.unwrap();
        assert!(merged.need_verify, "验证信号不能因为后面来了登录信号就丢");
        assert!(merged.need_login);
        let payload = DetailError::auth(merged, "d".into()).payload();
        assert_eq!(payload["need_login"], serde_json::json!(true));
        assert!(payload.get("need_verify").is_none(), "登录优先：{payload}");
    }

    /// 一路失败：两个 sign_mode 都被风控，`aweme/post` 也要求验证 ——
    /// 旧代码最终只说「获取视频详情失败：…要求验证」，现在必须带上分类。
    #[test]
    fn empty_chain_with_auth_signal_is_not_bare_message() {
        let payload = DetailError::auth(
            DetailAuth {
                need_verify: true,
                ..Default::default()
            },
            "获取视频详情失败：详情接口要求验证（sign_mode=3）；作品列表回退失败：作品列表接口要求验证".into(),
        )
        .payload();
        assert_eq!(payload["need_verify"], serde_json::json!(true));
        assert!(payload.get("detail").is_some());
        assert!(payload.get("verify_url").is_some(), "验证类失败必须给前端一个 URL");
    }
}

#[cfg(test)]
mod profile_body_tests {
    use super::*;

    /// 逐字照抄的真实回包（2026-12-13，`sec_uid:"0"`，HTTP 200）。旧代码把它当成功。
    #[test]
    fn illegal_sec_uid_body_is_rejected() {
        let body = serde_json::json!({
            "extra": null,
            "log_pb": {"impr_id": "20261213095123A562C7A361007EA6688F"},
            "status_code": 2,
            "status_msg": "UserId不合法",
            "user": {}
        });
        let err = parse_profile_body(&body, "UserId不合法")
            .unwrap_err()
            .to_string();
        assert!(err.contains("UserId不合法"), "错误文案要带上游原因：{err}");
        assert!(
            err.contains("未找到该用户"),
            "错误文案要说明是人找不到：{err}"
        );
    }

    /// 真实作者的资料卡必须照常放行。
    #[test]
    fn real_profile_body_is_accepted() {
        let body = serde_json::json!({
            "status_code": 0,
            "user": {"nickname": "虾毕安", "follower_count": 213173, "aweme_count": 597}
        });
        let user = parse_profile_body(&body, "").unwrap();
        assert_eq!(user["nickname"], "虾毕安");
        assert_eq!(user["follower_count"], 213173);
    }

    /// status_code 非 0 但 `user` 非空：仍然不能当成功（上游明确表态失败）。
    #[test]
    fn non_zero_status_is_rejected_even_with_user_payload() {
        let body = serde_json::json!({
            "status_code": 8,
            "status_msg": "请先登录",
            "user": {"nickname": "占位"}
        });
        let err = parse_profile_body(&body, "请先登录")
            .unwrap_err()
            .to_string();
        assert!(err.contains("status_code=8"), "{err}");
        assert!(err.contains("请先登录"), "{err}");
    }

    /// `user` 缺失 / 为 null / 为非对象：一并按「找不到用户」处理，不要 panic。
    #[test]
    fn missing_or_odd_user_payload_is_rejected() {
        for body in [
            serde_json::json!({"status_code": 0}),
            serde_json::json!({"status_code": 0, "user": null}),
            serde_json::json!({"status_code": 0, "user": []}),
            serde_json::json!({"status_code": 0, "user": "x"}),
        ] {
            assert!(parse_profile_body(&body, "").is_err(), "应当拒绝：{body}");
        }
    }

    /// `status_msg` 为空时不要拼出孤零零的冒号。
    #[test]
    fn empty_status_msg_yields_no_dangling_colon() {
        let err = parse_profile_body(&serde_json::json!({"status_code": 0, "user": {}}), "")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "未找到该用户");
    }
}

#[cfg(test)]
mod link_and_comment_body_tests {
    use super::*;

    /// 回归（2026-12-13 实测）：粘贴图文分享链接 `https://www.douyin.com/note/<id>`
    /// 曾被判成「无法从链接中解析出作品 ID」—— 而 `/note/<id>` 里的数字就是 aweme_id，
    /// 和 `/video/<id>` 同构。这里连带查询串一起验。
    #[test]
    fn note_share_link_yields_aweme_id() {
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/note/7712737964660477224").unwrap(),
            "7712737964660477224"
        );
        let shared = "https://www.douyin.com/note/7712737964660477224?previous_page=app_code_link";
        assert_eq!(aweme_id_from_url(shared).unwrap(), "7712737964660477224");
    }

    /// 原有三种形态不能被改动影响。
    #[test]
    fn legacy_link_shapes_still_parse() {
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/video/7523235485018033417").unwrap(),
            "7523235485018033417"
        );
        let q = "https://www.douyin.com/discover?aweme_id=7523235485018033417";
        assert_eq!(aweme_id_from_url(q).unwrap(), "7523235485018033417");
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/user/x?modal_id=7523235485018033417").unwrap(),
            "7523235485018033417"
        );
    }

    /// `/note/` 后面没有数字（例如站点首页的 `/note/` 前缀）仍然要报错，不要回空串。
    #[test]
    fn note_prefix_without_digits_is_rejected() {
        assert!(aweme_id_from_url("https://www.douyin.com/note/").is_err());
        assert!(aweme_id_from_url("https://www.douyin.com/note/abc").is_err());
        assert!(aweme_id_from_url("https://www.douyin.com/").is_err());
    }

    /// 逐字照抄的真实回包（2026-12-13，`aweme_id=abc`，HTTP 200，200 字节）。
    /// 上游明确表态 `status_code:5`；旧代码把它渲染成 `success:true, comments:[], total:0`。
    #[test]
    fn illegal_aweme_id_comment_body_is_rejected() {
        let body = serde_json::json!({
            "comment_insert_bars": null,
            "comments": null,
            "extra": {"fatal_item_ids": null, "now": 1797131153000i64, "scenes": null},
            "log_pb": {"impr_id": "20261213110553BE4756CB8CE640957041"},
            "status_code": 5,
            "status_msg": ""
        });
        let err = parse_comments_body(&body, "").unwrap_err().to_string();
        assert!(err.contains("status_code=5"), "要带上游状态码：{err}");
        assert!(!err.ends_with("："), "status_msg 为空时不能留孤零零的冒号：{err}");
    }

    /// 真实作品的评论页必须照常放行。
    #[test]
    fn real_comment_body_is_accepted() {
        let body = serde_json::json!({
            "status_code": 0,
            "cursor": 3,
            "has_more": 1,
            "total": 4806,
            "comments": [{"cid": "c1", "text": "第一条", "user": {"nickname": "某人"}}]
        });
        let list = parse_comments_body(&body, "").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["text"], "第一条");
    }

    /// 越过末尾的 cursor：上游回 `status_code:0` 且干脆没有 `comments` 字段（实测
    /// cursor=4800 / 999999）。这是正常的「翻到底了」，必须回空列表而不是报错。
    #[test]
    fn end_of_list_body_yields_empty_list() {
        for cursor in [4800u64, 999999] {
            let body = serde_json::json!({
                "status_code": 0,
                "cursor": cursor,
                "has_more": 0,
                "total": 0
            });
            let list = parse_comments_body(&body, "").unwrap();
            assert!(list.is_empty(), "cursor={cursor} 应当回空列表");
        }
    }

    /// 非零 status_code 但 `comments` 是非空数组：有可用数据就照常用（不误伤）。
    #[test]
    fn non_zero_status_with_payload_is_kept() {
        let body = serde_json::json!({
            "status_code": 2,
            "comments": [{"cid": "c1", "text": "照样能显示"}]
        });
        let list = parse_comments_body(&body, "").unwrap();
        assert_eq!(list.len(), 1);
    }
}

#[cfg(test)]
mod list_body_tests {
    use super::*;

    /// 上游对「不带 sec_user_id 的 favorite」回的**完整**响应体就是这么 19 字节
    /// （2026-12-13 真机 CDP 实测）：连 status_code 都没有。旧代码 → `success:true, count:0`。
    #[test]
    fn favorite_without_sec_user_id_is_rejected() {
        let body = serde_json::json!({"aweme_list": null});
        let err = list_or_error(&body, "aweme_list", "点赞视频", "")
            .unwrap_err()
            .to_string();
        assert!(err.contains("点赞视频"), "{err}");
        assert!(err.contains("sec_user_id"), "要提示可能的成因：{err}");
    }

    /// 带真实 sec_user_id 但该用户没有点赞：上游回 `status_code:0` + `aweme_list:null`，
    /// 这是**正常空列表**，绝不能报错。
    #[test]
    fn favorite_with_real_sec_uid_and_empty_list_is_ok() {
        let body = serde_json::json!({
            "status_code": 0,
            "uid": "2609569633152361",
            "aweme_list": null,
            "sec_uid": "MS4wLjABAAAAAdkJOtOOpwsCEcJ_mlYprjl9pZMTk8NuQej2PAemTcNlqx5cxhJ4LIae5fi4_0oB",
            "log_pb": {"impr_id": "20261213114742DADE96810ADACBFFEDBE"}
        });
        assert!(list_or_error(&body, "aweme_list", "点赞视频", "").unwrap().is_empty());
    }

    /// 收藏列表上游整条回 `status_code:5` + `aweme_list:null` + `uid:"0"`
    /// （2026-12-13 实测，逐字照抄）。旧代码渲染成 `success:true, count:0`。
    #[test]
    fn collection_status_5_is_rejected() {
        let body = serde_json::json!({
            "aweme_list": null,
            "extra": {"fatal_item_ids": [], "logid": "2026121311224458859812CA4BE02493E1",
                      "now": 1797132164000i64},
            "log_pb": {"impr_id": "2026121311224458859812CA4BE02493E1"},
            "sec_uid": "",
            "status_code": 5,
            "uid": "0"
        });
        let err = list_or_error(&body, "aweme_list", "收藏视频", "")
            .unwrap_err()
            .to_string();
        assert!(err.contains("status_code=5"), "{err}");
        assert!(err.contains("收藏视频"), "{err}");
    }

    /// 正常有数据时照常放行（不误伤）。
    #[test]
    fn list_with_items_is_returned() {
        let body = serde_json::json!({
            "status_code": 0,
            "aweme_list": [{"aweme_id": "1"}, {"aweme_id": "2"}]
        });
        assert_eq!(
            list_or_error(&body, "aweme_list", "点赞视频", "").unwrap().len(),
            2
        );
    }

    /// 「谁」的点赞列表：payload 优先，其次当前登录账号，都没有才报错。
    #[test]
    fn my_sec_uid_prefers_payload_then_current() {
        assert_eq!(my_sec_uid("MS4w payload", "MS4w current").unwrap(), "MS4w payload");
        assert_eq!(my_sec_uid("  ", "MS4w current").unwrap(), "MS4w current");
        assert!(my_sec_uid("", "").is_err());
    }

    /// 看自己的作品**不能**带 `publish_video_strategy_type=2`。
    ///
    /// 参考客户端 `MyPosts` 的注释记录实测：「with the strategy the web page asks
    /// others' with, they come back none (8 against 0 on 2026-11-16)」——
    /// 带了策略看自己 → `status_code=8`，一条都不给。
    /// 我们原来每个调用点都硬编码 `"2"`，等于自己的主页在纯 HTTP 上必然失败。
    #[test]
    fn own_posts_must_not_send_publish_strategy() {
        assert_eq!(
            publish_strategy_for("MS4wMe", "MS4wMe"),
            None,
            "自己 → 不能带策略，否则上游 status_code=8"
        );
        assert_eq!(
            publish_strategy_for(" MS4wMe ", "MS4wMe"),
            None,
            "两端空白不能破坏「是自己」的判定"
        );
        assert_eq!(
            publish_strategy_for("MS4wOther", "MS4wMe"),
            Some("2"),
            "别人 → 必须带策略（网页端就是这么请求的）"
        );
    }

    /// 拿不到当前账号时（未登录 / 配置还没回填）按「别人」处理。
    ///
    /// 这是 fail-safe 方向：不知道是谁，就保持原有行为，不要凭猜测去掉策略
    /// —— 去错了会让**别人**的主页直接拿不到作品。
    #[test]
    fn unknown_current_user_keeps_publish_strategy() {
        assert_eq!(publish_strategy_for("MS4wAnyone", ""), Some("2"));
        assert_eq!(publish_strategy_for("MS4wAnyone", "  "), Some("2"));
        // 空 sec_uid 不该因为「两边都是空」被判成自己。
        assert_eq!(publish_strategy_for("", ""), Some("2"));
        assert_eq!(publish_strategy_for("", "MS4wMe"), Some("2"));
    }

    /// 「还有下一页」必须要求游标**真的变了**，否则前端会无限拉同一页。
    #[test]
    fn has_more_requires_cursor_to_move() {
        // 正常：上游说还有，游标变小（作品列表按发布时间往更早翻）。
        assert!(paged_has_more(1, 1_700_000_000_000, 1_690_000_000_000));
        // 上游说还有但游标不动 → 必须停。继续请求只会拿回同一批。
        assert!(!paged_has_more(1, 1_700_000_000_000, 1_700_000_000_000));
        // 上游说没了 → 停，不管游标怎么动。
        assert!(!paged_has_more(0, 100, 50));
        // 游标塌回 0 → 停。拿 0 再请求等于从头再来一遍。
        assert!(!paged_has_more(1, 100, 0));
        // 首次请求（prev=0）且上游给了游标 → 继续。
        assert!(paged_has_more(1, 0, 12345));
    }

    /// 游标字段两种类型（数字 / 数字字符串）都要认，且多候选键按顺序取。
    #[test]
    fn cursor_field_accepts_number_and_string() {
        let number = serde_json::json!({"max_cursor": 1700000000000i64});
        assert_eq!(cursor_field(&number, &["max_cursor", "cursor"]), 1_700_000_000_000);

        let string = serde_json::json!({"max_cursor": "1700000000000"});
        assert_eq!(cursor_field(&string, &["max_cursor", "cursor"]), 1_700_000_000_000);

        // 首选键缺失时落到次选键（收藏走 `cursor`，作品走 `max_cursor`）。
        let fallback = serde_json::json!({"cursor": 42});
        assert_eq!(cursor_field(&fallback, &["max_cursor", "cursor"]), 42);

        // 全都没有 / 类型不对 → 0，不 panic。
        assert_eq!(cursor_field(&serde_json::json!({}), &["max_cursor"]), 0);
        assert_eq!(
            cursor_field(&serde_json::json!({"max_cursor": null}), &["max_cursor"]),
            0
        );
        assert_eq!(
            cursor_field(&serde_json::json!({"max_cursor": "abc"}), &["max_cursor"]),
            0
        );
    }

    /// `aweme/post` 对**不合法/不存在的 sec_uid** 回 `status_code:5` + `aweme_list:null`
    /// （2026-12-13 实测，110 字节，逐字照抄；`MS4w…bogus` 与 `abc` 两种形状完全一致）。
    ///
    /// 旧 `user_videos` 走 `unwrap_or_default()`，把它渲染成
    /// `{"success":true,"videos":[],"count":0}` —— 用户看到「这个作者没有作品」。
    #[test]
    fn post_with_bad_sec_uid_is_rejected_not_empty_success() {
        let body = serde_json::json!({
            "aweme_list": null,
            "log_pb": {"impr_id": "20261213123844B40CEB04B1F2967ECE56"},
            "status_code": 5,
            "time_list": null
        });
        let err = list_or_error(&body, "aweme_list", "用户作品", "").unwrap_err().to_string();
        assert!(err.contains("status_code=5"), "{err}");
        assert!(err.contains("用户作品"), "{err}");
    }

    /// 翻到末尾时上游回 `status_code:0` 但**不带 `aweme_list` 字段**，属于正常空页。
    #[test]
    fn post_past_end_is_ok_empty() {
        let body = serde_json::json!({"status_code": 0, "has_more": 0});
        assert!(list_or_error(&body, "aweme_list", "用户作品", "")
            .unwrap()
            .is_empty());
    }

    /// 只有「明确未登录」才把空列表改判成需要登录；要验证 / 被风控 / 网络失败 /
    /// 会话有效都不能动原来的空列表语义（否则「这个人真的没点过赞」会变成报错）。
    #[test]
    fn only_not_logged_in_redirects_empty_my_list_to_login() {
        assert!(empty_my_list_needs_login(&http::CookieState::NotLoggedIn));
        assert!(!empty_my_list_needs_login(&http::CookieState::NeedVerify));
        assert!(!empty_my_list_needs_login(&http::CookieState::Blocked(
            "Blocked by ArgusSecurityPlugin".into()
        )));
        assert!(!empty_my_list_needs_login(&http::CookieState::Failed(
            "timeout".into()
        )));
        assert!(!empty_my_list_needs_login(&http::CookieState::Valid(
            serde_json::json!({"nickname": "小水怪"})
        )));
    }

    /// 推荐流的上游回包没有 `aweme_list`、也没有 `status_code`（0 字节 / HTML
    /// 被 `http::finish` 合成 `status_code:200`）时，旧代码回
    /// `success:true, videos:[], has_more:true`，前端 `hasMore: u.has_more ?? …`
    /// 于是永远认为还有下一页。空列表必须配 `has_more:false`。
    #[test]
    fn feed_has_more_is_false_for_empty_result() {
        let empty = serde_json::json!({ "status_code": 0, "aweme_list": [] });
        assert!(!feed_has_more(&empty, 0));
        let missing = serde_json::json!({ "status_code": 200, "status_msg": "请求失败" });
        assert!(!feed_has_more(&missing, 0));
        let with_items = serde_json::json!({ "status_code": 0, "aweme_list": [{"aweme_id": "1"}] });
        assert!(feed_has_more(&with_items, 1));
        // 上游明确给了就一直听它的，不自行改写。
        assert!(!feed_has_more(
            &serde_json::json!({ "status_code": 0, "has_more": 0 }),
            5
        ));
        assert!(feed_has_more(
            &serde_json::json!({ "status_code": 0, "has_more": 1 }),
            0
        ));
    }

    /// 上游空回包不能当「推荐流空了」：必须报错，让前端把 `success:false` 显示出来，
    /// 而不是渲染一个空列表+继续翻页。
    #[test]
    fn feed_empty_body_is_rejected_not_empty_success() {
        let body = serde_json::json!({ "status_code": 200, "status_msg": "请求失败" });
        assert!(list_or_error(&body, "aweme_list", "推荐视频", "请求失败").is_err());
    }
}

#[cfg(test)]
mod share_link_tests {
    use super::*;

    /// 抖音分享文案的真实形状（2026-12-13 实测：旧代码对这段文案 1ms 就回
    /// 「无法从链接中解析出作品 ID」，而对纯短链会真的去请求）。
    #[test]
    fn url_is_extracted_from_share_text() {
        let text = "7.53 复制打开抖音，看看【某某的作品】 https://v.douyin.com/iRNBho6u/ 复制此链接，打开Dou音搜索";
        assert_eq!(extract_url_from_text(text), "https://v.douyin.com/iRNBho6u/");
    }

    #[test]
    fn trailing_chinese_punctuation_is_trimmed() {
        assert_eq!(
            extract_url_from_text("看看这个 https://www.douyin.com/video/7712737964660477224，好看"),
            "https://www.douyin.com/video/7712737964660477224"
        );
        assert_eq!(
            extract_url_from_text("(来源 https://www.douyin.com/note/7712737964660477224)."),
            "https://www.douyin.com/note/7712737964660477224"
        );
    }

    #[test]
    fn bare_url_and_bare_www_are_kept() {
        assert_eq!(
            extract_url_from_text(" https://www.douyin.com/video/7712737964660477224?previous_page=app "),
            "https://www.douyin.com/video/7712737964660477224?previous_page=app"
        );
        assert_eq!(
            extract_url_from_text("www.douyin.com/video/7712737964660477224"),
            "https://www.douyin.com/video/7712737964660477224"
        );
    }

    /// 纯 id / 没有链接的文案必须回空串（由调用方报「无法解析」），
    /// 不能把用户输入原样当 URL 发出去。
    #[test]
    fn non_url_text_yields_empty() {
        assert_eq!(extract_url_from_text("7712737964660477224"), "");
        assert_eq!(extract_url_from_text("7.53 复制打开抖音，看看这个视频"), "");
        assert_eq!(extract_url_from_text("   "), "");
    }

    // ── 弹幕：垃圾 id 与「成功但空」的边界 ──────────────────────────────

    /// 回归锁（2026-12-13）：`danmaku/get_v2` 对垃圾 id 与「这条作品没弹幕」
    /// 回的是**完全同形**的 232 字节体（`status_code:0`、`total:0`、
    /// `danmaku_list:null`）。所以 id 合法性必须在这之前判掉，否则
    /// `/api/get_danmaku` 会把「id 写错了」渲染成「这条视频安静得像没人看」。
    #[test]
    fn valid_aweme_id_accepts_snowflake_and_rejects_junk() {
        assert!(valid_aweme_id("7707914962231938313"), "19 位真实 id 必须放行");
        assert!(valid_aweme_id("7713177761925752911"), "另一个真实 id 必须放行");
        for bad in [
            "",
            "0",
            "123",
            "abc",
            "12a4",
            " 7707914962231938313",
            "7707914962231938313\n",
            "1234567890123456789012345",
        ] {
            assert!(!valid_aweme_id(bad), "非法 id 不该放行：{bad:?}");
        }
    }

    // ── 本地媒体：任意文件读取口子 ──────────────────────────────────────

    /// 回归锁（2026-12-13）：`GET /api/local-media?path=C:/Windows/win.ini`
    /// 以前回 200 + win.ini 全文。只监听 127.0.0.1 不算隔离 —— WebView 里的
    /// 任意脚本都能打本机端口，所以这等于任意文件读取。
    #[test]
    fn local_media_blocks_outside_root_and_non_media() {
        let base = std::env::temp_dir().join(format!("bd_localmedia_{}", std::process::id()));
        let inside = base.join("作者").join("片子");
        std::fs::create_dir_all(&inside).expect("mkdir");
        let mp4 = inside.join("a.mp4");
        std::fs::write(&mp4, b"fake").expect("write mp4");
        let txt = inside.join("secret.txt");
        std::fs::write(&txt, b"secret").expect("write txt");

        // 目录内的媒体：放行，并回规范化后的绝对路径。
        let got = local_media_path_allowed(&base, &mp4).expect("目录内媒体必须放行");
        assert_eq!(
            got,
            std::fs::canonicalize(&mp4).expect("canonicalize"),
            "放行时应当返回规范化路径"
        );

        // 目录内的非媒体：拒。
        let (code, _) = local_media_path_allowed(&base, &txt).expect_err("非媒体必须拒绝");
        assert_eq!(code, StatusCode::FORBIDDEN);

        // 目录外（哪怕文件真的存在）：拒。
        let outside = std::env::temp_dir().join("bd_localmedia_outside.mp4");
        std::fs::write(&outside, b"x").expect("write outside");
        let (code, _) = local_media_path_allowed(&base, &outside).expect_err("目录外必须拒绝");
        assert_eq!(code, StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&outside);

        // `..` 逃逸：指向目录外的 .mp4 也必须拦住。
        let escape = inside.join("..").join("..").join("..").join("bd_localmedia_out.mp4");
        std::fs::write(&escape, b"y").ok();
        if escape.is_file() {
            let (code, _) = local_media_path_allowed(&base, &escape).expect_err(".. 逃逸必须拒绝");
            assert_eq!(code, StatusCode::FORBIDDEN);
            let _ = std::fs::remove_file(&escape);
        }

        // 不存在的路径：404，不是 200 空体。
        let (code, _) = local_media_path_allowed(&base, &inside.join("没有.mp4"))
            .expect_err("不存在的文件必须 404");
        assert_eq!(code, StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&base);
    }

    // ── 媒体代理：SSRF / Cookie 外泄 ─────────────────────────────────────

    /// 回归锁（2026-12-13）：`/api/media/proxy` 以前对 `url` 零校验，实测
    /// `?url=http://127.0.0.1:39143/api/config` 回 200 + 本站配置，
    /// `?url=http://127.0.0.1:9223/json/version` 回 200，`?url=http://127.0.0.1:8787/`
    /// 能摸到隔壁 smart_gateway 的探活；还带把 8650 字节 Cookie 发出去。
    #[test]
    fn media_proxy_rejects_local_and_foreign_hosts() {
        // 真实 CDN / 网页域：放行。
        for ok in [
            "https://v11-weba.douyinvod.com/x/video/tos/cn/?a=1",
            "https://p3-pc-sign.douyinpic.com/aweme/100x100/a.jpeg?x=1",
            "https://sf11-cdn-tos.douyinstatic.com/obj/x.mp3",
            "https://www.douyin.com/aweme/v1/play/?video_id=v0&ratio=1080p",
            "https://api-play-hl.amemv.com/aweme/v1/play/?video_id=v1",
            "https://p26-safelight.byteimg.com/x.jpeg",
        ] {
            assert!(media_proxy_host(ok).is_ok(), "应当放行：{ok}");
        }

        // 本机目标：一律拒（这正是实测能打通的三个）。
        for local in [
            "http://127.0.0.1:39143/api/config",
            "http://127.0.0.1:9223/json/version",
            "http://127.0.0.1:8787/",
            "http://localhost:39143/api/config",
            "http://[::1]:8787/",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            assert!(
                media_proxy_host(local).is_err(),
                "本机/内网目标必须拒绝：{local}"
            );
        }

        // 看着像抖音的假域、带 userinfo 的、非 http(s) 的：都要拒。
        for bad in [
            "https://evil-douyin.com/x.jpg",
            "https://douyin.com.evil.tld/x.jpg",
            "https://xin-douyin.com/x.jpg",
            "https://user:pw@v11-weba.douyinvod.com/x",
            "file:///C:/Windows/win.ini",
            "ftp://v11-weba.douyinvod.com/x",
            "javascript:alert(1)",
        ] {
            assert!(
                media_proxy_host(bad).is_err(),
                "必须拒绝：{bad}"
            );
        }
    }

    /// B 站封面必须能过代理，且 Referer 要换成 `bilibili.com`。
    ///
    /// ★ 2026-12-14 实测：`i1.hdslb.com` 带 `Referer: https://www.douyin.com/`
    /// 回 **403**，带 `bilibili.com` 或空 Referer 回 200 —— 只放行域名不改
    /// Referer 的话，B 站 tab 里的封面会全空。
    #[test]
    fn media_proxy_allows_bilibili_and_swaps_referer() {
        for ok in [
            "https://i1.hdslb.com/bfs/archive/2e42752824225a1c578db1d66fe7ea727c9b7a68.jpg",
            "https://archive.biliimg.com/bfs/archive/fc245aa2544774ae8457374bba45c81b7e098d8d.jpg",
            "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/x.m4s?e=1",
            "https://www.bilibili.com/video/BV1xx411c7mD",
        ] {
            assert!(media_proxy_host(ok).is_ok(), "B 站域名应当放行：{ok}");
            assert_eq!(
                media_proxy_referer(&target_host_bare(ok)),
                "https://www.bilibili.com/",
                "B 站目标必须换 Referer：{ok}"
            );
        }

        // 抖音目标仍然用抖音 Referer；未知/空主机回落到抖音，不会 panic。
        for dy in [
            "https://v11-weba.douyinvod.com/x/video/tos/cn/?a=1",
            "https://p3-pc-sign.douyinpic.com/a.jpeg",
        ] {
            assert_eq!(
                media_proxy_referer(&target_host_bare(dy)),
                "https://www.douyin.com/"
            );
        }
        assert_eq!(media_proxy_referer(&target_host_bare("坏地址")), "https://www.douyin.com/");

        // 只加后缀白名单，不能因此把「长得像」的假域放进来。
        for bad in ["https://evil-hdslb.com/x.jpg", "https://hdslb.com.evil.tld/x.jpg"] {
            assert!(media_proxy_host(bad).is_err(), "假域必须拒绝：{bad}");
        }
    }

    /// CDN 只认 URL 签名，不带 Cookie —— 而网页/API 域才需要。
    #[test]
    fn media_proxy_only_sends_cookie_to_douyin_api_hosts() {
        for host in ["www.douyin.com", "api-play-hl.amemv.com", "api.amemv.com"] {
            assert!(media_proxy_wants_cookie(host), "{host} 需要 Cookie");
        }
        for host in [
            "v11-weba.douyinvod.com",
            "p3-pc-sign.douyinpic.com",
            "sf11-cdn-tos.douyinstatic.com",
        ] {
            assert!(!media_proxy_wants_cookie(host), "{host} 不该带 Cookie");
        }
    }

    /// 跨站来源必须被拦，本应用自己的页面必须放行。
    ///
    /// 实测背景（2026-12-13）：改之前 `/api/health` 对
    /// `Origin: https://evil.example` 回 `200` + `access-control-allow-origin: *`，
    /// `OPTIONS /api/config` 回 `allow-methods: *` / `allow-headers: *`。
    /// WebView 里加载着 `https://www.douyin.com`，所以「抖音页面 → 本机 API」
    /// 是同一台机器上的跨源读，permissive 就等于对抖音敞开。
    #[test]
    fn origin_guard_only_allows_own_page() {
        // 放行：本应用自己（WebView 与 --headless 浏览器都是这个 Origin）。
        assert!(origin_allowed("http://127.0.0.1:39143", 39143));
        assert!(origin_allowed("http://localhost:39143", 39143));
        // PORT 环境变量改端口时按实际端口判。
        assert!(origin_allowed("http://127.0.0.1:41234", 41234));
        // 极端：PORT=80 时浏览器发的 Origin 省略默认端口。
        assert!(origin_allowed("http://127.0.0.1", 80));
        assert!(!origin_allowed("http://127.0.0.1", 39143));

        // 拒：WebView 里真实存在的抖音页面。
        assert!(!origin_allowed("https://www.douyin.com", 39143));
        assert!(!origin_allowed("https://www.douyin.com/", 39143));
        assert!(!origin_allowed("null", 39143));

        // 拒：任意站外来源。
        assert!(!origin_allowed("https://evil.example", 39143));
        assert!(!origin_allowed("https://127.0.0.1:39143", 39143)); // https 不对
        assert!(!origin_allowed("http://10.0.0.1:39143", 39143));
        assert!(!origin_allowed("http://127.0.0.1:8787", 39143)); // 别的本地服务（smart_gateway.py）
        assert!(!origin_allowed("http://127.0.0.1:39143/?x=1", 39143)); // 带 query 不是浏览器发法
        assert!(!origin_allowed("http://127.0.0.1:39143/page", 39143));
        assert!(!origin_allowed("http://user:pw@127.0.0.1:39143", 39143));
        // 子域名/后缀伪装不能混进来。
        assert!(!origin_allowed("http://127.0.0.1.evil.tld:39143", 39143));
        assert!(!origin_allowed("http://localhost.evil.tld:39143", 39143));
    }
}

#[cfg(test)]
mod search_body_tests {
    use super::*;

    fn user(sec_uid: &str) -> Value {
        serde_json::json!({ "type": 1, "user_info": { "sec_uid": sec_uid } })
    }

    /// 正常回包：`data[].data[]` 里的用户条目照旧提取出来，顺序不变。
    #[test]
    fn real_search_payload_is_returned_unchanged() {
        let body = serde_json::json!({
            "status_code": 0,
            "data": [
                { "type": 1, "data": [user("a"), user("b")] },
                { "type": 1, "data": [user("c")] },
            ],
        });
        let list = search_users_or_error(&body, "").expect("normal payload");
        assert_eq!(list.len(), 3);
        assert_eq!(
            list[2].get("user_info").and_then(|v| v.get("sec_uid")).and_then(|v| v.as_str()),
            Some("c")
        );
    }

    /// `status_code:0` + 没有 `data` 键 = 上游明确说「没有匹配用户」，
    /// 这是正常空态，不能报错。
    #[test]
    fn explicit_zero_without_data_is_a_genuine_empty() {
        let body = serde_json::json!({ "status_code": 0 });
        assert!(
            search_users_or_error(&body, "").expect("status 0 means genuinely empty").is_empty()
        );
    }

    /// 非零 `status_code` 但带着可用条目：有数据就不丢（与 `list_or_error` 同口径）。
    #[test]
    fn non_zero_status_with_data_still_keeps_the_data() {
        let body = serde_json::json!({
            "status_code": 5,
            "data": [{ "type": 1, "data": [user("a")] }],
        });
        let list = search_users_or_error(&body, "").expect("data wins over status code");
        assert_eq!(list.len(), 1);
    }

    /// 回归锁（2026-12-14）：上游回空对象 / 残包 / 非 0 码时，旧实现一律
    /// 得到空列表 → `search_user` 回「未找到匹配的用户」，把风控和会话失效
    /// 说成「这个关键词搜不到人」。
    #[test]
    fn residual_packets_are_errors_not_empty_results() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({ "status_code": 5 }),
            serde_json::json!({ "status_code": 8, "status_msg": "用户未登录" }),
            serde_json::json!({ "data": null }),
            serde_json::json!({ "status_code": 0, "data": [] }),
        ] {
            // 最后一条 `data: []` 是「真的没有候选」，属于正常空态。
            if body.get("status_code").and_then(|v| v.as_i64()) == Some(0)
                && body.get("data").is_some()
            {
                let list = search_users_or_error(&body, "").expect("explicit empty is ok");
                assert!(list.is_empty());
                continue;
            }
            let err = search_users_or_error(&body, "").unwrap_err();
            assert!(err.contains("搜索失败"), "unexpected: {err}");
        }
    }

    /// 上游回 0 字节时 `finish()` 会合成 `status_code` 字段吗？不会 ——
    /// 搜索这条链路根本没有合成逻辑，所以「无 status_code 的空对象」是最常见的
    /// 伪成功来源。文案必须说清「上游未返回有效回包」，且带上上游 msg。
    #[test]
    fn missing_status_code_is_reported_with_upstream_message() {
        let err = search_users_or_error(&serde_json::json!({}), "请求失败").unwrap_err();
        assert!(err.contains("未返回有效回包"), "{err}");
        assert!(err.contains("请求失败"), "上游文案要带上：{err}");
    }

    /// body 不是对象（HTML 错误页会被 `page_fetch` 之外的上游路径喂成字符串）
    /// 必须报错，并说清类型，而不是渲染成「搜不到人」。
    #[test]
    fn non_object_body_is_an_error_with_a_readable_type() {
        let err = search_users_or_error(&Value::String("<html>502</html>".into()), "").unwrap_err();
        assert!(err.contains("不是 JSON 对象"), "{err}");
        assert!(err.contains("字符串"), "{err}");
        assert!(body_type_name(&Value::Null) == "null");
        assert!(body_type_name(&serde_json::json!([])) == "数组");
    }

    /// `need_login` 只在文案真的提到登录态时才补，避免把参数问题也送去重扫码。
    #[test]
    fn search_failure_marks_login_only_for_login_words() {
        assert!(search_message_mentions_login(
            "搜索失败（status_code=8）：用户未登录"
        ));
        assert!(search_message_mentions_login("搜索失败（status_code=8）"));
        assert!(search_message_mentions_login("Session Expired"));
        assert!(!search_message_mentions_login("搜索失败（status_code=5）"));
        assert!(!search_message_mentions_login(
            "搜索失败：上游未返回有效回包"
        ));
    }

    /// 关键字搜索在「残包 + 未登录」时，回包必须同时带上 `success:false` 与
    /// `need_login:true`，否则前端只会弹一条普通的「搜索失败」toast。
    #[test]
    fn login_gap_in_search_reply_sets_need_login() {
        let err = search_users_or_error(
            &serde_json::json!({ "status_code": 8, "status_msg": "用户未登录" }),
            "",
        )
        .unwrap_err();
        assert!(search_message_mentions_login(&err), "{err}");
    }
}
