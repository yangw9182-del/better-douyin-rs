//! 页面上下文动作代理：把抖音写操作放到「真实 douyin.com 页面」里去执行。
//!
//! 为什么需要它（2026-11-20 实测定论）：
//! - 纯 HTTP 仿写的写请求（digg/collect/follow/comment，即使签名、ticket 完全正确）
//!   必被 Argus 判「非真实页面上下文」→ 弹滑块并当场烧掉会话（第 5/6 轮登录态
//!   都是这样死的）。
//! - 从 douyin.com 页面自己的脚本里 `fetch` 同一个接口，`status_code:0` 且**会话存活**
//!   （watcher v14 实测 PASS：digg ON/OFF 各一次，两次 verify 都 valid）。
//!
//! 载体是登录窗（`--login --timeout 7200` + BD_LOGIN_ACTION_PROXY=1）：它是个
//! douyin.com 页面 + 正式 60 天登录态 + CDP 调试口 9233。登录成功后窗口保持常驻，
//! 本模块通过 CDP 在页面上下文里执行 fetch，返回结果给业务路由。

use serde_json::{json, Value};

/// 抖音「主站辅助写入」域名，写接口统一走这（与 action_api / reference 一致）。
const HJ_BASE: &str = "https://www-hj.douyin.com";

/// 与网页版真实请求一致的基础参数串（native_cookie_login.py 同款）。
///
/// ★ 2026-12-05：这里的身份字段必须与**页面真实指纹**一致。
/// 旧实现硬编码 `pc_libra_divert=Mac` / `browser_platform=MacIntel` /
/// `browser_version=148.0.0.0` / `os_name=Mac OS`，而请求实际由 Windows 页面发出
/// （UA 是 `Edg/158`），服务端在同一个请求里看到两套身份 ⇒ 判伪。
fn base_query(fp: Option<&PageFingerprint>) -> String {
    let (platform, browser_name, browser_version, os_name, os_version, cores, mem) = match fp {
        Some(f) => {
            let ver = f
                .browser_version()
                .split_whitespace()
                .find(|seg| seg.starts_with("Chrome/"))
                .and_then(|seg| seg.split('/').nth(1))
                .unwrap_or("158.0.0.0")
                .to_string();
            (
                f.platform.clone(),
                "Edge".to_string(),
                ver,
                "Windows".to_string(),
                "10".to_string(),
                f.cores.to_string(),
                f.mem.to_string(),
            )
        }
        None => (
            "Win32".to_string(),
            "Edge".to_string(),
            "158.0.0.0".to_string(),
            "Windows".to_string(),
            "10".to_string(),
            "8".to_string(),
            "16".to_string(),
        ),
    };
    let platform_enc = urlencoding::encode(&platform);
    let os_enc = urlencoding::encode(&os_name);
    format!(
        "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1\
         &pc_libra_divert={os_enc}&update_version_code=170400&support_h265=1&support_dash=1\
         &version_code=170400&version_name=17.4.0&cookie_enabled=true&browser_language=zh-CN\
         &browser_platform={platform_enc}&browser_name={browser_name}&browser_version={browser_version}\
         &browser_online=true&engine_name=Blink&engine_version={browser_version}&os_name={os_enc}\
         &os_version={os_version}&cpu_core_num={cores}&device_memory={mem}&platform=PC"
    )
}

/// 从 9233 的 /json/list 找一个 douyin.com 页面 target 的 WebSocket 地址。
///
/// ★ 2026-12-13：原来用 `reqwest::get`（默认无超时）。CDP 的 HTTP 端点在页面
/// 被导航/忙住时会迟迟不回包，于是 `ws_or_spawn` → `ensure_action_proxy` 整条
/// 路径都能无限期挂住，且没有任何日志。同步版 `page_target_ws_blocking` 一直
/// 带 5s 超时，这里补齐成一致行为。
pub async fn page_target_ws() -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client.get("http://127.0.0.1:9233/json/list").send().await.ok()?;
    let list: Vec<Value> = resp.json().await.ok()?;
    find_target_ws(&list)
}

/// 阻塞版（同步调用环境用）：连 9233 找 douyin 页面 target 的 WebSocket 地址。
/// 用于 action_api 在拿不到 state 时（或先于 async 上下文判断「代理是否在跑」）。
pub fn page_target_ws_blocking() -> Option<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client.get("http://127.0.0.1:9233/json/list").send().ok()?;
    let list: Vec<Value> = resp.json().ok()?;
    find_target_ws(&list)
}

fn find_target_ws(list: &[Value]) -> Option<String> {
    for target in list {
        let url = target.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if url.contains("douyin.com")
            && target.get("type").and_then(|v| v.as_str()) == Some("page")
        {
            let ws = target
                .get("webSocketDebuggerUrl")
                .and_then(|v| v.as_str())
                .map(String::from);
            if ws.is_some() {
                return ws;
            }
        }
    }
    None
}

/// 从动作代理页的 Cookie 里读回页面自己写下的 `dy_relation_signer`。
///
/// 为什么可信：`LOGIN_PROBE_JS` 在这个窗口（与登录窗同一个 `login_data_dir()`）
/// 里每 1.5s 调一次 `cryptoSDK.getKeysInfoWithOrigin`，票一变就重写这份 Cookie；
/// 而票绑定在 profile 的设备私钥上，所以这份签名天然与「同一 profile 登录时拿到的
/// Cookie」同批。验证窗（独立 profile）产出的签名则不可能同批 —— 调用方必须
/// 用 `reconcile_relation_signer` 校验票，不能直接采信。
///
/// 读不到（窗口没跑 / 探针还没写入）返回 `None`。
pub async fn read_relation_signer() -> Option<Value> {
    use base64::Engine as _;
    let ws = page_target_ws().await?;
    let js = "(() => { \
        const m = document.cookie.match(/(?:^|;\\s*)dy_relation_signer=([^;]*)/); \
        return m ? m[1] : ''; \
    })()";
    let result = eval_in_page(&ws, js).await.ok()?;
    let raw = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if raw.is_empty() {
        return None;
    }
    let decoded = urlencoding::decode(&raw)
        .map(|v| v.into_owned())
        .unwrap_or(raw);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(decoded.trim().as_bytes())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 向 CDP 页面依次发多条命令（每条独立 id），返回与输入同序的 result 列表。
///
/// 用于「不重开连接就能读 Cookie / 写 Cookie / 发请求」的组合动作。
async fn cdp_batch(ws_url: &str, calls: &[(String, Value)]) -> Result<Vec<Value>, String> {
    use futures_util::SinkExt;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| format!("CDP 连接失败: {e}"))?;
    for (idx, (method, params)) in calls.iter().enumerate() {
        let msg = json!({ "id": idx + 1, "method": method, "params": params });
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            msg.to_string().into(),
        ))
        .await
        .map_err(|e| format!("CDP 发送失败: {e}"))?;
    }
    let mut out: Vec<Option<Value>> = vec![None; calls.len()];
    let mut remaining = calls.len();
    loop {
        // ★ 2026-12-13：同 `eval_in_page` —— 无时限读帧会让整条链路永久挂起
        // （`ensure_session` 的补种、`Network.getCookies` 都走这里）。
        let Some(text) = cdp_next_frame(&mut ws, "batch").await? else {
            break;
        };
        if text.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
            continue;
        };
        let idx = (id as usize).saturating_sub(1);
        if idx >= out.len() || out[idx].is_some() {
            continue;
        }
        if let Some(err) = v.get("error") {
            return Err(format!("CDP error({}): {err}", calls[idx].0));
        }
        out[idx] = Some(v.get("result").cloned().unwrap_or(Value::Null));
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    if remaining != 0 {
        return Err("CDP 连接提前关闭".into());
    }
    Ok(out.into_iter().map(|v| v.unwrap_or(Value::Null)).collect())
}

/// 上次确认过「代理窗页面带着登录态」的时间。
///
/// 不每次请求都读 Cookie（播放切条很频繁，省一趟 CDP 往返），120 秒内复用结论。
static SESSION_CHECKED: std::sync::Mutex<Option<(std::time::Instant, String)>> =
    std::sync::Mutex::new(None);

// ── 代理窗空闲回收（省内存，2026-11-29）───────────────────────────────
//
// 实测内存账（同一时刻，`--total` 口径）：
//   - 代理窗停 `/chat`：884.7MB（renderer 444.5MB）→ 整机 2218MB
//   - 代理窗停 `robots.txt`：431~610MB（renderer 45~70MB）→ 整机 1500MB 左右
//   - 代理窗**完全关掉**：只剩主窗约 410MB
//
// 也就是说「停轻量页」省一半，「彻底不常驻」再省一半。而代理窗只在写操作
// （点赞/收藏/关注/评论/置顶/已读/历史上报）时才需要，播放本身完全不经过它。
// 所以这里做两件事：
//   1. `HISTORY_WRITE` 等上报类动作天然刷新 `LAST_USE`，播放中有写操作就不会被回收；
//   2. 空闲超过 `PROXY_IDLE_TIMEOUT` 且当时没有在途调用 → 杀掉代理子进程。
// 下次需要时 `ws_or_spawn()` 会走 `ensure_action_proxy`（冷启 7~8s 实测）自动拉起。
//
// 安全边界：只回收「确认是 action proxy 子进程」的那个（`is_action_proxy_child`），
// 绝不碰用户正在扫码的登录窗；有在途调用（`INFLIGHT > 0`）时一律跳过。

/// 代理窗最近一次被用到的时刻。
static LAST_USE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// 在途的页面调用数量。>0 时禁止回收（避免把正在跑的写操作打断）。
static INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// 代理窗静置多久后回收。
///
/// ★ 2026-12-09 用户要求：**不要常驻，写完就关，有需求才起**。
///
/// 留 5 秒而不是 0：同一次操作（例如点赞）在代码里会连着走「门禁探测 + 写请求」，
/// 偶尔还有紧随其后的上报，5s 足以把它们合进同一个窗；0 会让同一次操作自己打自己。
///
/// 代价（实测，必须知道）：代理窗关闭后下一次写请求要冷启，**约 20~30s**
/// （页面加载 + SDk 挂载 + 门禁轮询）。这是「用完就关」的固有成本，不是 bug。
/// 想让它多活一会儿、把一波连点合并，用 `BD_PROXY_IDLE_SECS=90`。
const PROXY_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 实测/调试用：`BD_PROXY_IDLE_SECS=30` 可以把空闲阈值调大/调小。
fn proxy_idle_timeout() -> std::time::Duration {
    std::env::var("BD_PROXY_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|s| std::time::Duration::from_secs(s.clamp(1, 3600)))
        .unwrap_or(PROXY_IDLE_TIMEOUT)
}
/// 回收线程的检查间隔。1 秒：回收要跟着「最后使用时刻」走，不能等 30 秒。
const REAPER_TICK: std::time::Duration = std::time::Duration::from_secs(1);

fn touch_proxy_use() {
    *LAST_USE.lock().unwrap() = Some(std::time::Instant::now());
}

/// 「正在冷启代理窗」标记。
///
/// ★ 2026-12-09 实测回归：空闲阈值降到 3s、回收线程 1s 一跳后，冷启过程会被回收线程
/// 打断 —— `ensure_action_proxy` 刚 spawn 出子进程、CDP target 才出现，此时
/// `LAST_USE` 还是 `None`（真正记录使用要等 `ensure_session`），回收线程就把
/// 「窗在跑但没用过」判成空闲，立刻杀掉。表现是写请求等 54s 后回
/// 「动作代理不可用：登录窗未运行」，等于每次冷启都自毁。
/// 冷启期间置位，回收线程跳过；拉到 target 后立即 `touch_proxy_use()`。
static SPAWNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_proxy_spawning(v: bool) {
    SPAWNING.store(v, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn mark_proxy_use() {
    touch_proxy_use();
}

/// 「正在聊私信」的租约到期时刻。
///
/// ★ 2026-12-11：用户报「发的信息同步得很慢」，实测一次连续对话是这样：
/// 发一条 → 5s 后代理窗被回收 → 下一条又要冷启 **20s**。聊天时的真实节奏是
/// 「看对方回一句 → 隔十几秒再回一句」，5s 阈值几乎必然把每一条都变成冷启。
///
/// 但「用完即关」的约束仍然成立，所以这里不是常驻，而是**有需求才续租**：
/// 只有真的发了/读了私信才把租约推到 `now + BD_IM_LEASE_SECS`（默认 180s，
/// 0 表示关闭该机制、回到纯 5s 行为）。租约到期后窗口照旧被回收。
static IM_LEASE_UNTIL: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// 聊天租约时长。180s 覆盖「一轮来回对话」，又短到不像是常驻。
const IM_LEASE: std::time::Duration = std::time::Duration::from_secs(180);

fn im_lease() -> std::time::Duration {
    match std::env::var("BD_IM_LEASE_SECS").ok().and_then(|v| v.parse::<u64>().ok()) {
        Some(0) => std::time::Duration::ZERO,
        Some(s) => std::time::Duration::from_secs(s.min(3600)),
        None => IM_LEASE,
    }
}

/// 续一次聊天租约。私信收发/读历史时调用。
pub(crate) fn extend_im_lease() {
    let lease = im_lease();
    if lease.is_zero() {
        return;
    }
    if let Ok(mut guard) = IM_LEASE_UNTIL.lock() {
        *guard = Some(std::time::Instant::now() + lease);
    }
}

fn im_lease_active() -> bool {
    match IM_LEASE_UNTIL.lock() {
        Ok(guard) => guard.map(|at| std::time::Instant::now() < at).unwrap_or(false),
        Err(_) => false,
    }
}

/// 「代理页正停在直播间页面上」的租约到期时刻。
///
/// ★ 2026-12-14：直播评论/送礼**只能在 `live.douyin.com/<web_rid>` 的页面上下文里
/// 成立**（请求由该页自己的脚本签名，`window.bdms` 也只在那个源上有）。而同一个
/// 代理窗同时是 www 写操作（点赞/私信/弹幕）的载体，两边争一份「页面当前在哪个源」。
///
/// 处理方式与 [[IM_LEASE]] 同构：不常驻、不留窗，只是**在用完之后给一个短租约**
/// （25s）。租约唯一的作用是让空闲回收线程在这段时间内**不回收**代理窗 ——
/// 连发几条弹幕时不必每条都重新导航一次几百 KB 的直播间页面。
///
/// 它**不阻塞** www 侧的写操作：真有 www 请求进来，`ensure_page_on_douyin` 会把
/// 页面导航回首页（`release_live_lease` 同时清掉租约）。代价是那一次导航，但比
/// 「点赞被拒」好得多 —— 租约到期后一切恢复原样。
static LIVE_LEASE_UNTIL: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// 租约时长。一条直播评论从「点发送」到「看到自己那条弹幕」约 2~4s，25s 足够把
/// 连着发的几条合并到同一份直播间文档上，又短到不会长期把 www 写操作挡住。
const LIVE_LEASE: std::time::Duration = std::time::Duration::from_secs(25);

/// 别的写操作要照样能推进，所以租约时长可被 `BD_LIVE_LEASE_SECS` 覆盖（0 = 不用租约，
/// 每条直播请求结束后立刻把页面还回 www）。
fn live_lease() -> std::time::Duration {
    match std::env::var("BD_LIVE_LEASE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => std::time::Duration::ZERO,
        Some(s) => std::time::Duration::from_secs(s.min(300)),
        None => LIVE_LEASE,
    }
}

fn mark_live_use() {
    let lease = live_lease();
    if lease.is_zero() {
        return;
    }
    if let Ok(mut guard) = LIVE_LEASE_UNTIL.lock() {
        *guard = Some(std::time::Instant::now() + lease);
    }
}

fn live_lease_active() -> bool {
    match LIVE_LEASE_UNTIL.lock() {
        Ok(guard) => guard.map(|at| std::time::Instant::now() < at).unwrap_or(false),
        Err(_) => false,
    }
}

fn release_live_lease() {
    if let Ok(mut guard) = LIVE_LEASE_UNTIL.lock() {
        *guard = None;
    }
}

/// 在途调用守卫：构造 +1，drop 时 -1（panic 也能正确归还）。
struct InflightGuard;

impl InflightGuard {
    fn new() -> Self {
        INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 启动代理窗空闲回收线程（幂等；进程内只应该调一次）。
pub fn start_idle_reaper() {
    std::thread::Builder::new()
        .name("proxy-idle-reaper".into())
        .spawn(|| loop {
            std::thread::sleep(REAPER_TICK);
            if std::env::var("BD_PROXY_IDLE_REAP").map(|v| v == "0").unwrap_or(false) {
                continue;
            }
            // 冷启进行中绝不回收（否则会杀掉自己刚要用的窗）。
            if SPAWNING.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            if INFLIGHT.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                continue;
            }
            let timeout = proxy_idle_timeout();
            // `LAST_USE == None` 且代理窗确实在跑 = 「拉起来过但一次都没被用」，
            // 同样应该回收（实测：启动过程中有别的代码路径会拉起代理窗，
            // 若只认「用过之后再空闲」，这种窗永远回收不掉）。
            let idle = match *LAST_USE.lock().unwrap() {
                Some(at) => at.elapsed() >= timeout,
                None => page_target_ws_blocking().is_some(),
            };
            if !idle {
                continue;
            }
            // 聊天租约内不回收：连续对话里每一条都冷启 20s 才是用户说的「同步很慢」。
            // 租约只由真的收发/读私信来续（`extend_im_lease`），到期立即恢复 5s 行为。
            if im_lease_active() {
                continue;
            }
            // 直播间租约内不回收：代理页此刻停在 `live.douyin.com/<web_rid>` 上，
            // 正在为用户发评论/送礼服务。被回收掉等于把刚导航好的直播页面扔掉，
            // 下一次还要再导航一次（那是几百 KB 的页面，比写请求本身贵得多）。
            if live_lease_active() {
                continue;
            }
            // 只回收动作代理子进程；登录窗（用户正在扫码）绝不碰。
            if !crate::login_api::is_action_proxy_child() {
                continue;
            }
            if crate::login_api::cancel_login_child() {
                eprintln!(
                    "[page_proxy] 代理窗空闲 {}s，已回收省内存（下次写操作自动冷启）",
                    timeout.as_secs()
                );
                *LAST_USE.lock().unwrap() = None;
                *SESSION_CHECKED.lock().unwrap() = None;
                // 窗都没了，门禁缓存也必须作废：新窗的 ws url 可能逐字相同，
                // 光靠 url 比较挡不住「拿旧窗的结论给新窗放行」。
                if let Ok(mut ready) = PAGE_READY.lock() {
                    *ready = None;
                }
            }
        })
        .ok();
}

/// 取代理窗 target；没有就冷启一个再取。
///
/// 这是「空闲回收」能安全落地的关键：所有页面调用都从这里拿 ws，
/// 窗口被回收后第一次调用会自动拉起，行为与从未回收一致。
async fn ws_or_spawn() -> Result<String, String> {
    if let Some(ws) = page_target_ws().await {
        return Ok(ws);
    }
    if crate::action_api::ensure_action_proxy().await {
        if let Some(ws) = page_target_ws().await {
            // ★ 2026-12-09：所有拿到 ws 的路径都要刷新一次「在用」时刻。
            // `page_fingerprint()`/`query_url()` 也会走这里冷启，但它们不发写请求、
            // 不经过 `page_fetch` 的 touch —— 于是窗在跑而 `LAST_USE` 仍是 None，
            // 回收线程会把刚拉起的窗判成「拉过但没用过」直接杀掉。
            touch_proxy_use();
            return Ok(ws);
        }
    }
    Err("动作代理不可用：登录窗未运行（请先在桌面窗口完成登录）".to_string())
}

/// 确保代理窗页面上下文真的带登录态。
///
/// ★ 2026-11-29 实测根因：`login.rs` 的 `inject_cookies_via_manager`（WebView2
/// CookieManager）调用 `AddOrUpdateCookie` 之后**没有回读校验**，它打印的「已注入 75 条」
/// 只统计了调用发起次数；实测 `Network.getCookies` 里 `sessionid`/`sid_tt` 全部缺席，
/// 确保代理页当前文档真的落在 `douyin.com` 上（不是 `about:blank` / 别的域）。
///
/// ★ 2026-12-12 实测：代理窗冷启时 CDP target 会先以 `about:blank` 出现
/// （`{href:"about:blank", ready:"complete"}` + `document.cookie.length:0`），
/// 这时 `Network.getCookies` 已经能读到 62 条含 sessionid 的 Cookie，但页面在
/// opaque origin 上，`credentials:'include'` 的跨域 fetch 一条都不会带 —— 门禁与
/// 写请求全部收到 `status_code:8 用户未登录`。旧实现把它当成「会话失效」并让用户
/// 重新扫码，是彻底的误诊。
///
/// 处理：导航到首页（`?recommend=1` 能强制一次完整加载），最多等 ~20s 出现
/// 抖音域上的 `complete` 文档。导航本身可能被同 URL 短路，所以还要求
/// `document.cookie.length > 0` 或 SDK 已挂载才算落地。
async fn ensure_page_on_douyin(ws_url: &str) -> Result<(), String> {
    const NAV_BUDGET_MS: u64 = 20_000;
    // ★ 2026-12-12：`document.cookie` 必须包 try/catch。
    // 页面停在 `about:blank` 时它是 **opaque origin**，读 `document.cookie` 会抛
    // `SecurityError: Access is denied for this document`，整个探针表达式随之抛错、
    // 连 `href` 都拿不回来。实测后果：错误文案报出的是上一轮残留的地址
    // （`…停在非抖音文档（https://www.douyin.com/jingxuan）`），而页面其实还是
    // `about:blank` —— 提示词把人和后续排查都引向错误方向。
    // 现在 href 与 SDK 探测都在异常下安全返回，`ck` 用 -1 表示「读不到」。
    let probe = "(() => { \
        let href = '', o = '', rs = '', ck = -1, sdk = false; \
        try { href = String(location.href); } catch (e) {} \
        try { o = String(location.origin); } catch (e) {} \
        try { rs = String(document.readyState); } catch (e) {} \
        try { ck = (document.cookie || '').length; } catch (e) { ck = -1; } \
        try { sdk = !!(window.securitySDK && window.securitySDK.cryptoSDK); } catch (e) {} \
        return JSON.stringify({ href: href, o: o, rs: rs, ck: ck, sdk: sdk }); \
    })()";
    let mut on_src = false;
    let mut navigated = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(NAV_BUDGET_MS);
    loop {
        let mut href = String::new();
        let mut settled = false;
        if let Ok(v) = eval_in_page(ws_url, probe).await {
            if let Some(txt) = v
                .get("result")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
            {
                if let Ok(p) = serde_json::from_str::<Value>(txt) {
                    href = p.get("href").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let done = p.get("rs").and_then(|x| x.as_str()) == Some("complete");
                    // `ck == -1` 是「读不到 document.cookie」（opaque origin），
                    // 这种情况只能靠 SDK 在不在判断页面是否真的起来了。
                    let ck = p.get("ck").and_then(|x| x.as_i64()).unwrap_or(-1);
                    let sdk = p.get("sdk").and_then(|x| x.as_bool()).unwrap_or(false);
                    // ★ 2026-12-14：判据从「href 里含 douyin.com」收紧成「origin 就是
                    // www.douyin.com」。`eval_in_live_room` 会把这一页临时导航到
                    // `live.douyin.com`（直播评论/送礼只在直播间页面里带得上身份），
                    // 而 `live.douyin.com` 也「含 douyin.com」，旧判据会把它当成
                    // 已落地直接放行 —— 随后 www 那一族的写请求就成了**跨子域**
                    // fetch，走 CORS 预检必挂（`profile/self` 门禁尤其明显）。
                    // 收紧后，live 域上的页面会被自动导航回 www，自愈路径不变。
                    let origin = p.get("o").and_then(|x| x.as_str()).unwrap_or("");
                    settled = origin == "https://www.douyin.com" && done && (ck > 0 || sdk);
                    if settled {
                        on_src = true;
                    }
                }
            }
        }
        if on_src {
            return Ok(());
        }
        if !navigated {
            eprintln!("[page_proxy] 代理页不在抖音源上（{href}），先导航到首页再发请求");
            // ★ 2026-12-14：页面可能正停在直播间上（上一条直播评论/送礼留下的）。
            // 这里要把它导航回 www，那么「直播页占用」的租约就该作废 —— 否则空闲
            // 回收会以为直播还在用，白留一个已回到首页的窗。反过来（www → 直播页）
            // 由 `ensure_page_on_live_room` 自己导航，不需要对账。
            release_live_lease();
            let _ = cdp_call(
                ws_url,
                "Page.navigate",
                json!({ "url": "https://www.douyin.com/?recommend=1" }),
            )
            .await;
            navigated = true;
        }
        if std::time::Instant::now() >= deadline {
            let shown = if href.is_empty() { "<空>" } else { &href };
            return Err(format!(
                "动作代理页面停在非抖音文档（{shown}），页面上下文里没有登录态，\
                 写请求会被判未登录。请稍后重试（代理窗会自动重新加载首页）"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
}

/// 页面 `self` 接口回 `status_code:8 用户未登录`。而 `config.json` 里那份 cookie 是好的
/// （纯 HTTP 打 self 能拿到昵称）。
///
/// 所以这里补一道「自愈」：页面没 sessionid 时，用 CDP `Network.setCookie` 把
/// `config.json` 的 cookie 逐条种回 `.douyin.com`（HttpOnly 也能种，页面 JS 读不到但
/// 请求会带上），种完再回读校验。
async fn ensure_session(ws_url: &str) {
    // 每次页面调用都算一次「代理窗在用」：空闲回收线程据此判断能否关窗。
    touch_proxy_use();
    {
        let guard = SESSION_CHECKED.lock().unwrap();
        if let Some((at, url)) = guard.as_ref() {
            // 同一个页面 target 且 120 秒内检查过 → 直接复用结论；换目标要重查。
            if url == ws_url && at.elapsed() < std::time::Duration::from_secs(120) {
                return;
            }
        }
    }
    let _ = refresh_session(ws_url).await;
    *SESSION_CHECKED.lock().unwrap() = Some((std::time::Instant::now(), ws_url.to_string()));
}

async fn refresh_session(ws_url: &str) -> Result<(), String> {
    let got = cdp_batch(
        ws_url,
        &[(
            "Network.getCookies".to_string(),
            json!({ "urls": ["https://www.douyin.com"] }),
        )],
    )
    .await?;
    let has_session = got
        .first()
        .and_then(|v| v.get("cookies"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter().any(|c| {
                c.get("name").and_then(|n| n.as_str()) == Some("sessionid")
                    && !c.get("value").and_then(|x| x.as_str()).unwrap_or("").is_empty()
            })
        })
        .unwrap_or(false);
    if has_session {
        return Ok(());
    }

    let cookie = crate::config::Config::load().cookie;
    if cookie.trim().is_empty() {
        return Err("config.json 没有 cookie，无法补种登录态".into());
    }
    let mut calls: Vec<(String, Value)> = Vec::new();
    for pair in cookie.split(';') {
        let pair = pair.trim();
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        // ★★ 2026-12-12 实测缺陷：这里原来把 config 的 Cookie **全部**种进页面，
        // 包括 `bd_ticket_guard_*` / `bd-web-sign-*` 这些「批次票」。票绑定签发的
        // 那一批会话，页面随后又会用自己的 cryptoSDK 生成新票，于是同一个页面里
        // 同时存在「旧票 Cookie + 新票」——服务端判重放并把刚登录的会话作废
        // （现象：登录成功几分钟后 `profile/self` 变 `status_code:8`，写接口全废）。
        // 登录窗注入路径（`login.rs::inject_cookies_via_manager`）一直有这道过滤，
        // 这条自愈路径漏了，等于给「登录后被踢」留了一个入口。
        if crate::login_api::is_auth_ticket_cookie(name)
            || name == "dy_relation_signer"
            || name == "dy_current_user_profile"
        {
            continue;
        }
        calls.push((
            "Network.setCookie".to_string(),
            json!({
                "name": name,
                "value": value,
                "domain": ".douyin.com",
                "path": "/",
                "secure": true,
                "httpOnly": false,
            }),
        ));
    }
    let count = calls.len();
    let sets = cdp_batch(ws_url, &calls).await?;
    let ok = sets
        .iter()
        .filter(|v| v.get("success").and_then(|x| x.as_bool()).unwrap_or(false))
        .count();
    eprintln!("[page_proxy] 页面缺 sessionid，已用 CDP 补种 Cookie {ok}/{count} 条");
    Ok(())
}

/// 页面上下文一次跨域 fetch 的结果（CORS 头由本进程补齐）。
struct CorsFetch {
    status: u16,
    body: Vec<u8>,
}

/// 在页面上下文里发一次跨域 fetch，并用 CDP `Fetch` 域在**响应阶段**注入 CORS 响应头。
///
/// ★ 2026-12-04 实测根因（本函数存在的唯一理由）：
/// `imapi.douyin.com` 的响应**没有** `Access-Control-Allow-Origin`。实测直接 POST
/// `/v1/message/get_by_conversation`、`/v2/conversation/create`、`/v1/message/send`，
/// 三个接口的响应头 ACAO/ACAC/ACAH 全为 `None`；只有 `OPTIONS` 预检回
/// `ACAO: https://www.douyin.com`，真正的 POST 不回。于是从 `www.douyin.com` 页面里
/// `fetch` 这些接口一律 `TypeError: Failed to fetch`（CDP `Network.loadingFailed` 的
/// `corsErrorStatus.corsError = "MissingAllowOriginHeader"`）。
/// 结论：旧实现 `page_post_protobuf_bytes` / `page_post_protobuf` 从设计上就不可能
/// 成功 —— 它们在页面里 `fetch`，响应过不了 CORS，读到的是异常而不是字节。
///
/// 解法：`Fetch.enable`（`requestStage: Response`）拦下响应，`Fetch.getResponseBody`
/// 取原始字节，补 `Access-Control-Allow-Origin` + `-Credentials` 后
/// `Fetch.fulfillRequest` 回灌给页面。请求仍然是页面自己发的（真实页面上下文，Argus
/// 看到的就是网页发的），只是响应头由本进程补齐。实测同一条 `get_by_conversation`
/// 从「Failed to fetch」变成 `status 200` + 完整 73 字节 body。
///
/// ★ 一个必须避开的坑：`OPTIONS` 预检**也会**被 `requestStage: Response` 拦下。
/// 预检的响应体是空的，但如果对它也 `Fetch.fulfillRequest`，浏览器拿到的预检响应会
/// 缺少 `Access-Control-Allow-Headers/Methods`，后续 POST 直接被 CORS 拒掉，
/// 页面侧表现为「evaluate 永远不返回」。所以预检必须原样 `Fetch.continueRequest`
/// 放行，只处理真正的 POST。
///
/// 收尾一定 `Fetch.disable`，否则拦截会一直挂在这个页面 target 上。
///
/// ★ 2026-12-10：本函数负责**重跑**，真正的 CDP 交互在
/// `eval_with_cors_override_once` 里。重跑的唯一理由是「页面导航把执行上下文
/// 销毁了」——用户实际报的那个错（发私信失败）就是
/// `CDP error(Runtime.evaluate): {"code":-32000,"message":"Execution context was destroyed."}`：
/// 代理页在 `wait_page_ready` 通过之后又自己做了一次硬跳转，
/// `Runtime.evaluate` 落在了已经销毁的上下文里。
///
/// 重跑的安全性靠页面侧的「重复提交防护」保证（见 `wrap_with_dup_guard`）：
/// 每次逻辑请求生成一个 nonce，页面脚本在真正调用 `fetch` 之前先把
/// `{n, s:1}` 写进 `sessionStorage`，拿到结果后再写 `{n, r}`。于是重跑时页面
/// 能区分三种情况：
///   * 上一枪已经拿到结果（只是应答帧丢了）→ 直接回缓存结果，**不重发**；
///   * 上一枪调用过 `fetch` 但没有结果 → 视为「可能已到服务端」，不重发；
///   * 上一枪根本没走到 `fetch`（上下文在 eval 派发前后就没了）→ 安全重发。
/// 第三种是实测的绝大多数情况，所以用户看到的会从「一条都没发出去」变成
/// 「自动补一枪就成功」。`v1/message/send` 非幂等，绝不能靠「服务器大概会去重」
/// 这种假设去盲重试，这层 nonce 就是把它变成可判定的。
async fn eval_with_cors_override(
    ws_url: &str,
    url_pattern: &str,
    origin: &str,
    expression: &str,
) -> Result<CorsFetch, String> {
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0)
    );
    let wrapped = wrap_with_dup_guard(expression, &nonce, url_pattern);
    // ★ 2026-12-10 实测：冷启时 `Page.navigate` 的第二枪会把页面从
    // `https://www.douyin.com/` 打到 `?recommend=1`，中间有一段时间目标是
    // `about:blank`。在 opaque origin 上发跨域 fetch 必然立刻抛
    // `TypeError: Failed to fetch` —— 请求根本没出进程。这里先确认页面真在
    // douyin 源上再发，比让 fetch 自己去撞快得多，也避免把「页面还没站稳」
    // 误报成「动作代理不可用」。
    for _ in 0..3 {
        let origin_js = "JSON.stringify({o: String(location.origin), h: String(document.readyState)})";
        let ok = matches!(
            eval_in_page(ws_url, origin_js).await,
            Ok(v) if v
                .get("result")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
                .map(|s| s.contains("douyin.com"))
                .unwrap_or(false)
        );
        if ok {
            break;
        }
        eprintln!("[page_proxy] 代理页还没落到抖音源（about:blank/其它域），等就绪后再发写请求");
        if !wait_page_ready(ws_url, std::time::Duration::from_secs(50)).await {
            break;
        }
    }
    // ★ 2026-12-10：从 3 提到 5。冷启期页面每 7~8 秒整体重载一次（采样见
    // `wait_page_quiescent` 的注释），单次重载窗口约 2~3s。门禁加强到「同一文档
    // 连续 5 次通过」后，单轮撞上导航的概率已很低，但 5 轮冷启实测里仍出现过
    // 一次「3 轮全撞上」（那一轮用的是加重前的弱门禁），所以次数留余量。
    // 重跑安全性由 `wrap_with_dup_guard` 判定（只在请求被证明没出进程时才重发），
    // `v1/message/send` 不会被重复投递。
    const ATTEMPTS: u32 = 5;
    for attempt in 0..ATTEMPTS {
        match eval_with_cors_override_once(ws_url, url_pattern, origin, &wrapped).await {
            Ok(v) => {
                if attempt > 0 {
                    eprintln!("[page_proxy] 页面导航打断后第 {attempt} 次重跑成功");
                }
                return Ok(v);
            }
            Err(err) => {
                // ★ 2026-12-10 实测：冷启首条**写帧**也会抛 `TypeError: Failed to fetch`。
                //
                // 采样（`_idtok_page.py`，同一窗口）：5.7s `Failed to fetch` +
                // `href=about:blank` → 7.1s 同一 URL 200。也就是说 `wait_page_ready`
                // 通过之后页面还会再软导航一次（实测落到 `?recommend=1`），
                // 落在导航窗口里的 fetch 直接被浏览器判成网络层失败 —— 请求根本
                // 没出进程，**不是**「服务端收到了但应答丢了」。
                //
                // 这类失败原先只有 `is_transient_cdp_error` 会重跑，页面侧的
                // `Failed to fetch` 一次就把整条私信判死（用户看到「动作代理不可用」）。
                // 现在把 `is_transient_page_error` 也算作瞬态：它只匹配
                // Failed to fetch / 空 body / 缺少安全 SDK / 非真实抖音页面 / 导航类，
                // 全都是「请求没送出去」的形态。
                //
                // 唯一不重跑的页面侧终态是 `{__dup_guard:'started'}`
                // （`eval_with_cors_override_once` 已经把它转成
                //  「请求已从页面发出，但应答被页面导航打断…」），那条文案不含上述
                // 任何关键词，因此不会被这里误重发。
                let retryable = is_transient_page_error(&err) || is_transient_cdp_error(&err);
                if !retryable || attempt + 1 >= ATTEMPTS {
                    return Err(err);
                }
                eprintln!(
                    "[page_proxy] 页面请求被中断（{err}），等页面就绪后重跑第 {} 次（请求未送达，不构成重复提交）",
                    attempt + 1
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    400 + 400 * u64::from(attempt),
                ))
                .await;
                // 页面刚跳转过，新上下文要等安全 SDK 挂回来才能发跨域请求。
                if !wait_page_ready(ws_url, std::time::Duration::from_secs(40)).await {
                    eprintln!("[page_proxy] 重跑前页面仍未就绪，仍然再试一枪");
                }
            }
        }
    }
    Err("页面反复被导航打断（已在多次重跑后放弃）".to_string())
}

/// 给页面脚本套一层「重复提交防护」，供 `eval_with_cors_override` 重跑时判定安全性。
///
/// 状态存在页面 `sessionStorage` 里（**按 nonce 分键**，同时维护一个最多 32 条的
/// 索引做淘汰，避免长时间运行把 sessionStorage 撑大）。分键而不是共用一个键，是
/// 因为 IM 的几条请求可能并发：共用一个键时 B 的写入会把 A 的「已发出」状态踩掉，
/// A 重跑就会误判成「没发过」而重发 —— 那正是本机制要防的事。
fn wrap_with_dup_guard(expression: &str, nonce: &str, url_pattern: &str) -> String {
    let nonce_lit = serde_json::to_string(nonce).unwrap_or_else(|_| "\"0\"".to_string());
    // `Fetch.enable` 的 `urlPattern` 只支持末尾 `*`，这里按同样语义折成前缀匹配。
    let prefix = url_pattern.trim_end_matches('*');
    let prefix_lit = serde_json::to_string(prefix).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "(async () => {{ \
           const K = '__bd_dup_'; \
           const IDX = '__bd_dup_idx'; \
           const N = {nonce_lit}; \
           const P = {prefix_lit}; \
           const jp = (s, d) => {{ try {{ return JSON.parse(s); }} catch (e) {{ return d; }} }}; \
           /* about:blank 这类 opaque origin 上访问 sessionStorage 会直接抛
              SecurityError，必须包起来 —— 冷启首枪恰好就在这个状态。 */ \
           const get = (k) => {{ try {{ return sessionStorage.getItem(k); }} catch (e) {{ return null; }} }}; \
           const put = (o) => {{ \
             try {{ \
               sessionStorage.setItem(K + N, JSON.stringify(o)); \
               const idx = jp(sessionStorage.getItem(IDX), []) || []; \
               if (idx.indexOf(N) < 0) idx.push(N); \
               while (idx.length > 32) {{ sessionStorage.removeItem(K + idx.shift()); }} \
               sessionStorage.setItem(IDX, JSON.stringify(idx)); \
             }} catch (e) {{}} \
           }}; \
           const prev = jp(get(K + N), null); \
           if (prev && prev.n === N) {{ \
             if (Object.prototype.hasOwnProperty.call(prev, 'r')) {{ \
               /* 上一次的失败是否**可证明没出进程**：调用 fetch 时页面还不在真实
                  抖音源上（about:blank 的 opaque origin / 其它域），浏览器不会
                  发起跨域请求，只会立刻抛 TypeError。这种失败重发不构成重复提交，
                  清掉记录让这一枪真的重跑。来源正常（https://www.douyin.com）时
                  一律沿用缓存结果，绝不重发非幂等请求。 */ \
               const badO = typeof prev.o === 'string' \
                 && (prev.o === 'null' || prev.o === '' || prev.o.indexOf('douyin.com') < 0); \
               const netFail = typeof prev.r === 'string' \
                 && (prev.r.indexOf('Failed to fetch') >= 0 || prev.r.indexOf('Failed to parse URL') >= 0); \
               if (badO && netFail) {{ \
                 try {{ sessionStorage.removeItem(K + N); }} catch (e) {{}} \
               }} else {{ return prev.r; }} \
             }} else if (prev.s) {{ return JSON.stringify({{ __dup_guard: 'started' }}); }} \
           }} \
           let seenO = ''; \
           const origFetch = window.fetch; \
           if (typeof origFetch === 'function') {{ \
             window.fetch = function (input) {{ \
               try {{ \
                 const u = typeof input === 'string' ? input \
                   : (input && typeof input.url === 'string' ? input.url : ''); \
                 if (u.indexOf(P) === 0) {{ \
                   seenO = String(location.origin); \
                   put({{ n: N, s: 1, o: seenO }}); \
                 }} \
               }} catch (e) {{}} \
               return origFetch.apply(this, arguments); \
             }}; \
           }} \
           let out; \
           try {{ out = await ({expression}); }} \
           catch (e) {{ out = JSON.stringify({{ error: String(e) }}); }} \
           finally {{ if (typeof origFetch === 'function') {{ window.fetch = origFetch; }} }} \
           if (typeof out !== 'string') {{ out = JSON.stringify(out); }} \
           put({{ n: N, r: out, o: seenO }}); \
           return out; \
         }})()"
    )
}

async fn eval_with_cors_override_once(
    ws_url: &str,
    url_pattern: &str,
    origin: &str,
    expression: &str,
) -> Result<CorsFetch, String> {
    use futures_util::{SinkExt, StreamExt};
    use std::collections::HashMap;

    let trace = std::env::var("BD_IM_TRACE").ok().as_deref() == Some("1");
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| format!("CDP 连接失败: {e}"))?;

    // ★ 2026-12-10：**所有**出口都必须 `Fetch.disable`。原来只有「正常结束」和
    // 「总超时」两条路会关拦截，eval 报错（正是用户这次遇到的导航错误）直接
    // `return`，拦截就永久留在这个页面 target 上 —— 此后页面自己发往
    // imapi 的每个请求都会被挂起等本进程 fulfill，表现为「私信越用越卡」。
    // 现在把整段交互放进一个 async 块，出口在最外层统一关一次。
    let mut next_id: u64 = 1;
    let outcome: Result<CorsFetch, String> = async {
    // ── 1. 开拦截（响应阶段）────────────────────────────────────────
    let mut id: u64 = next_id;
    next_id += 1;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({
            "id": id, "method": "Fetch.enable",
            "params": { "patterns": [{ "urlPattern": url_pattern, "requestStage": "Response" }] }
        })
        .to_string()
        .into(),
    ))
    .await
    .map_err(|e| format!("CDP 发送失败: {e}"))?;
    let enable_id = id;
    if trace {
        eprintln!("[page_proxy] Fetch.enable sent");
    }

    // ── 2. 等 enable ack，然后发 evaluate ────────────────────────────
    let mut eval_id: Option<u64> = None;
    let mut eval_result: Option<Value> = None;
    // gid → (requestId, status, phrase, headers)
    let mut paused: HashMap<u64, (String, u64, Vec<Value>)> = HashMap::new();
    let overall_deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);

    while eval_result.is_none() {
        let remaining = overall_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("页面响应超时（CDP Fetch 拦截未完成）".into());
        }
        let frame = match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(f)) => f,
            Ok(None) => return Err("CDP 连接提前关闭".into()),
            Err(_) => return Err("CDP 等待页面响应超时（无任何帧）".into()),
        };
        let frame = frame.map_err(|e| format!("CDP 读帧失败: {e}"))?;
        let tokio_tungstenite::tungstenite::Message::Text(text) = frame else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };

        // ── 事件帧 ─────────────────────────────────────────────────
        if let Some(method) = v.get("method").and_then(|m| m.as_str()) {
            if method != "Fetch.requestPaused" {
                continue;
            }
            let params = v.get("params").cloned().unwrap_or(Value::Null);
            let rid = params
                .get("requestId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if rid.is_empty() {
                continue;
            }
            let req_method = params
                .get("request")
                .and_then(|r| r.get("method"))
                .and_then(|m| m.as_str())
                .unwrap_or("");
            if trace {
                eprintln!(
                    "[page_proxy] paused id={rid} method={req_method} status={:?}",
                    params.get("responseStatusCode")
                );
            }
            // ── 预检（OPTIONS）：由我们自己 fulfill，**不能原样放行** ──────────
            //
            // ★★★ 2026-12-07（决定性根因）：`imapi.douyin.com` 的预检响应里
            // `Access-Control-Allow-Headers` 白名单是：
            //   Origin,Content-Type,Accept,X-Tt-Env,X-Csrftoken,X-Use-Ppe,X-Use-Boe,
            //   Content-Length,X-Tt-Token,Bd-Ticket-Guard-*（一整套）,X-Tt-Session-Dtrait*
            // **没有 `x-secsdk-csrf-token`**。而 `im.rs::post_frame` 会给写帧带这个头
            // （它是抖音 web 写接口的 CSRF 令牌）。浏览器因此直接报：
            //   Access to fetch at '.../v1/message/send' from origin 'https://www.douyin.com'
            //   has been blocked by CORS policy: Request header field x-secsdk-csrf-token
            //   is not allowed by Access-Control-Allow-Headers in preflight
            // 表现为页面 fetch 抛 `TypeError: Failed to fetch`，私信一条都发不出去。
            //
            // 旧代码「原样 continueRequest」就是把服务端这份不完整白名单交给浏览器，
            // 于是必然失败。这里改为自己回一个宽松预检：`Access-Control-Allow-Headers`
            // 直接回显浏览器 `Access-Control-Request-Headers` 里要的那些头，这样
            // 服务端白名单缺项不再是障碍（真实 POST 的响应头下面已经统一补 ACAO/ACAC）。
            if req_method.eq_ignore_ascii_case("OPTIONS") {
                let want = params
                    .get("request")
                    .and_then(|r| r.get("headers"))
                    .and_then(|h| h.as_object())
                    .and_then(|m| {
                        m.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("access-control-request-headers"))
                            .and_then(|(_, v)| v.as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                let allow_headers = if want.is_empty() {
                    "Origin,Content-Type,Accept,X-Csrftoken,X-Secsdk-Csrf-Token \
                     Bd-Ticket-Guard-Client-Cert,Bd-Ticket-Guard-Client-Data,\
                     Bd-Ticket-Guard-Iteration-Version,Bd-Ticket-Guard-Ree-Public-Key,\
                     Bd-Ticket-Guard-Web-Version,Bd-Ticket-Guard-Web-Sign-Type,\
                     X-Tt-Session-Dtrait,X-Tt-Session-Dtrait-V2,X-Tt-Session-Dtrait-Token"
                        .to_string()
                } else {
                    want
                };
                if trace {
                    eprintln!("[page_proxy] preflight fulfill allow={allow_headers}");
                }
                let gid = next_id;
                next_id += 1;
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({
                        "id": gid, "method": "Fetch.fulfillRequest",
                        "params": {
                            "requestId": rid,
                            "responseCode": 204,
                            "responseHeaders": [
                                { "name": "Access-Control-Allow-Origin", "value": origin },
                                { "name": "Access-Control-Allow-Credentials", "value": "true" },
                                { "name": "Access-Control-Allow-Methods", "value": "GET,POST,OPTIONS" },
                                { "name": "Access-Control-Allow-Headers", "value": allow_headers },
                                { "name": "Access-Control-Max-Age", "value": "43200" },
                            ],
                            "body": "",
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .map_err(|e| format!("CDP 发送失败: {e}"))?;
                continue;
            }
            let Some(status) = params.get("responseStatusCode").and_then(|x| x.as_u64()) else {
                let gid = next_id;
                next_id += 1;
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({ "id": gid, "method": "Fetch.continueRequest",
                            "params": { "requestId": rid } })
                        .to_string()
                        .into(),
                ))
                .await
                .map_err(|e| format!("CDP 发送失败: {e}"))?;
                continue;
            };
            // ★ 切勿回传响应短语（CDP 的 responsePhrase 参数）：HTTP/2 响应的状态短语
            // 常为空串，CDP 会直接报 `-32602 Invalid http status code or phrase`，
            // 表现为「fulfill 失败 → 页面 fetch 永不 resolve → evaluate 永不返回 →
            // 整条请求 45 秒超时」。实测：去掉它之后同一条请求立刻成功（200 + 73 字节）。
            let mut headers: Vec<Value> = params
                .get("responseHeaders")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|h| {
                    let name = h
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    !(name == "access-control-allow-origin"
                        || name == "access-control-allow-credentials"
                        || name == "access-control-expose-headers"
                        || name == "content-length"
                        || name == "content-encoding")
                })
                .collect();
            headers.push(json!({ "name": "Access-Control-Allow-Origin", "value": origin }));
            headers.push(json!({ "name": "Access-Control-Allow-Credentials", "value": "true" }));
            let gid = next_id;
            next_id += 1;
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                json!({ "id": gid, "method": "Fetch.getResponseBody",
                        "params": { "requestId": rid } })
                    .to_string()
                    .into(),
            ))
            .await
            .map_err(|e| format!("CDP 发送失败: {e}"))?;
            paused.insert(gid, (rid, status, headers));
            continue;
        }

        // ── 命令应答 ───────────────────────────────────────────────
        let Some(rid_cmd) = v.get("id").and_then(|x| x.as_u64()) else {
            continue;
        };
        if trace {
            eprintln!(
                "[page_proxy] id={} err={:?} result_keys={:?}",
                rid_cmd,
                v.get("error").map(|e| e.to_string()),
                v.get("result").and_then(|r| r.as_object()).map(|o| o.keys().cloned().collect::<Vec<_>>())
            );
        }
        if let Some((req_id, status, headers)) = paused.remove(&rid_cmd) {
            let result = v.get("result").cloned().unwrap_or(Value::Null);
            let raw = result.get("body").and_then(|x| x.as_str()).unwrap_or("");
            let is_b64 = result
                .get("base64Encoded")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let b64 = if is_b64 {
                raw.to_string()
            } else {
                base64_encode(raw.as_bytes())
            };
            let gid = next_id;
            next_id += 1;
            if trace {
                eprintln!(
                    "[page_proxy] fulfill id={gid} req={req_id} code={status} b64len={}",
                    b64.len()
                );
            }
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                json!({
                    "id": gid, "method": "Fetch.fulfillRequest",
                    "params": {
                        "requestId": req_id,
                        "responseCode": status,
                        "responseHeaders": headers,
                        "body": b64,
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .map_err(|e| format!("CDP 发送失败: {e}"))?;
            continue;
        }
        if rid_cmd == enable_id && eval_id.is_none() {
            if let Some(err) = v.get("error") {
                return Err(format!("CDP error(Fetch.enable): {err}"));
            }
            let eid = next_id;
            next_id += 1;
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                json!({
                    "id": eid, "method": "Runtime.evaluate",
                    "params": {
                        "expression": expression,
                        "returnByValue": true,
                        "awaitPromise": true,
                        "timeout": 30_000,
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .map_err(|e| format!("CDP 发送失败: {e}"))?;
            eval_id = Some(eid);
            if trace {
                eprintln!("[page_proxy] Fetch.enable acked, evaluating");
            }
            continue;
        }
        if Some(rid_cmd) == eval_id {
            if let Some(err) = v.get("error") {
                return Err(format!("CDP error(Runtime.evaluate): {err}"));
            }
            eval_result = Some(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    let result = eval_result.unwrap_or(Value::Null);
    if result.get("exceptionDetails").is_some() {
        return Err(format!("页面脚本异常: {result}"));
    }
    let value = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    let parsed: Value =
        serde_json::from_str(value).map_err(|e| format!("页面返回解析失败: {e}"))?;
    // ★ 2026-12-10：上一枪的 fetch 已经发出去了但结果丢了（应答帧被导航打断）。
    // 这时**绝不能**重发 —— `v1/message/send` 非幂等，重发就是第二条私信。
    // 也不能当成功返回（没有服务端应答可解析），所以明确报「已发出、结果未知」，
    // 让上层提示用户去会话里确认，而不是引导他再点一次发送。
    if parsed
        .get("__dup_guard")
        .and_then(|v| v.as_str())
        .map(|s| s == "started")
        .unwrap_or(false)
    {
        return Err("请求已从页面发出，但应答被页面导航打断（结果未知，未重发以免重复提交）"
            .to_string());
    }
    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let status = http_status(&parsed).unwrap_or(0);
    let b64 = parsed
        .get("b64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "页面没有回传响应体".to_string())?;
    use base64::Engine as _;
    let body = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("页面响应 base64 解码失败: {e}"))?;
    if trace {
        let text: String = body
            .iter()
            .map(|c| if (32..127).contains(c) { *c as char } else { '.' })
            .take(300)
            .collect();
        eprintln!("[page_proxy] resp status={status} len={} text={text}", body.len());
    }
    Ok(CorsFetch { status, body })
    }
    .await;

    // 无论成败都关拦截（不等 ack）：这个 target 是共享的，留着的拦截会把
    // 页面自己的 imapi 请求全部挂起。
    let _ = ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({ "id": next_id, "method": "Fetch.disable", "params": {} })
                .to_string()
                .into(),
        ))
        .await;
    // 让 disable 真正出网再断连。
    let _ = ws.close(None).await;
    outcome
}


/// 等 CDP 回包的上限。
///
/// ★★ 2026-12-13 实测根因：`eval_in_page` 原来是 `while let Some(frame) = ws.next().await`
/// —— **完全没有时限**。CDP 的 `params.timeout` 只约束同步求值，**不约束
/// `awaitPromise`**：实测给主窗发一个永不 settle 的 Promise（`await new Promise(()=>{})`，
/// 同样带 `"timeout":30000`、`awaitPromise:true`），75 秒过去**一个字节都没回**。
///
/// 后果（用户可见，实测复现）：页面里任何一次 fetch 永远不返回（文档被导航顶掉、
/// 页面内部把请求挂住），`ws.next()` 就永久挂起 —— 对应 HTTP 请求永不结束、
/// 也不打任何日志。实测 `/api/user_videos` 带合法 sec_uid 重试 180/240/300/380/
/// 420/600/700s **全部超时**，同时段 `/api/get_comments`、`/api/recommended_feed`、
/// `/api/video_detail` 都在 0.2~1.7s 内正常返回（所以不是全局锁），
/// `bd_app.err` 在整个挂起期间只有 `[login] poll` 行、没有一行 `[user_videos]`/
/// `[page_proxy]`；而同一时刻我用独立的 CDP 连接 fetch 同一个 URL 只要 397ms。
/// 重启应用后同一个请求 14.1s 就成功（`via:"page"`）—— 纯属挂起状态没被打破。
///
/// 20s 的取值：门禁自测本身是真网络请求（冷启时 1~2s），写请求最慢的私信建会话也
/// 在 10s 内；20s 足够覆盖所有正常路径，又远短于用户能忍受的「点了没反应」。
/// 超时是**终态**（见 `is_transient_cdp_error`），所以单次页面调用最多 20s 就返回，
/// 不会再出现「挂起 700s、日志一个字都没有」。
const CDP_EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 等 CDP 回包，超时即报错。超时**故意不算瞬态**（见 `is_transient_cdp_error`）：
/// 「这次没等到回包」无法判断那条 fetch 到底发出去没有，重发非幂等写请求就会重复提交。
///
/// 返回 `Ok(None)` = 连接正常关闭；`Ok(Some(""))` = 非文本帧（心跳/pong），
/// 调用方跳过即可。
async fn cdp_next_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    what: &str,
) -> Result<Option<String>, String> {
    use futures_util::StreamExt;
    match tokio::time::timeout(CDP_EVAL_TIMEOUT, ws.next()).await {
        Err(_) => Err(format!(
            "CDP 等待回包超时（{}s，{what}）",
            CDP_EVAL_TIMEOUT.as_secs()
        )),
        Ok(None) => Ok(None),
        Ok(Some(frame)) => match frame {
            Err(e) => Err(format!("CDP 读帧失败: {e}")),
            Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => Ok(Some(text.to_string())),
            Ok(_) => Ok(Some(String::new())),
        },
    }
}

/// 向 CDP 页面发一条 Runtime.evaluate（awaitPromise），返回（可能是 error）的 result。
async fn eval_in_page(ws_url: &str, expression: &str) -> Result<Value, String> {
    use futures_util::SinkExt;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| format!("CDP 连接失败: {e}"))?;
    let msg = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
            "timeout": 30_000,
        }
    });
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        msg.to_string().into(),
    ))
    .await
    .map_err(|e| format!("CDP 发送失败: {e}"))?;
    loop {
        let Some(text) = cdp_next_frame(&mut ws, "Runtime.evaluate").await? else {
            return Err("CDP 连接提前关闭".into());
        };
        if text.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("CDP 响应解析失败: {e}"))?;
        if v.get("id").and_then(|x| x.as_u64()) == Some(1) {
            if let Some(err) = v.get("error") {
                return Err(format!("CDP error: {err}"));
            }
            let result = v.get("result").cloned().unwrap_or(Value::Null);
            // 页面脚本抛异常时 result 里带 exceptionDetails
            if result.get("exceptionDetails").is_some() {
                return Err(format!("页面脚本异常: {result}"));
            }
            return Ok(result);
        }
    }
}

/// 通用 CDP 命令（幂等、无副作用的网络层命令用，如 Network.setCookie）。
async fn cdp_call(ws_url: &str, method: &str, params: Value) -> Result<Value, String> {
    use futures_util::SinkExt;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| format!("CDP 连接失败: {e}"))?;
    let msg = json!({ "id": 1, "method": method, "params": params });
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        msg.to_string().into(),
    ))
    .await
    .map_err(|e| format!("CDP 发送失败: {e}"))?;
    loop {
        // ★ 2026-12-13：与 `eval_in_page` 同一处缺陷 —— 无时限的 `ws.next()`。
        // 这里只是 `Network.*` 之类的控制命令，正常几十毫秒就回；卡住就说明
        // 那条 CDP 连接已经死了，必须超时报错而不是永久挂起。
        let Some(text) = cdp_next_frame(&mut ws, method).await? else {
            return Err("CDP 连接提前关闭".into());
        };
        if text.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("CDP 响应解析失败: {e}"))?;
        if v.get("id").and_then(|x| x.as_u64()) == Some(1) {
            if let Some(err) = v.get("error") {
                return Err(format!("CDP error: {err}"));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

/// 这些错误说明「代理页没登录」——只有明确的未登录信号才算，不能把
/// `Failed to fetch`（导航中的瞬态网络错误）也算进来，否则会误判成登录问题。
fn looks_logged_out(msg: &str) -> bool {
    msg.contains("未登录") || msg.contains("status_code=8")
}

/// 导航/冷启期的瞬态页面错误：重试即可，和「未登录」是两回事。
///
/// ★ 2026-12-09 实测：冷启时首页还在加载（`ready=loading`），页面内 fetch 会抛
/// `TypeError: Failed to fetch`；把它归进「未登录」会让重试预算被补种逻辑吃掉，
/// 单次写请求在第 2 次就放弃。
fn is_transient_page_error(msg: &str) -> bool {
    is_transient_cdp_error(msg)
        || msg.contains("Failed to fetch")
        || msg.contains("空 body")
        // ★ 2026-12-09：冷启时首页偶尔停在「DOM 完整但 SDK 没挂上」（reload 后
        // `ready=complete sdk=false`）。这类页面再给一次加载机会通常就正常，
        // 不该一次判死（判死会让用户看到「请关闭代理窗后重试」）。
        || msg.contains("缺少安全 SDK")
        || msg.contains("非真实抖音页面")
}

/// 把 `config.cookie` 通过 CDP 种进代理页。
///
/// ★ 2026-12-09 实测根因：动作代理窗是**独立 profile**。它启动时若清过 Cookie
/// （或 wry 侧 `CookieManager` 注入静默失败），页面就是未登录状态，写请求会以
/// `TypeError: Failed to fetch` / `空 body` / `status_code=8 用户未登录` 失败，
/// 表现为「代理窗死一次，所有点赞/收藏就废了，只能重新扫码」。
/// 主进程本来就持有 CDP 连接，用 `Network.setCookie` 兜底灌注是最可靠的一条路
/// （CDP 能种 HttpOnly，`document.cookie` 不行）。实测 58 条一灌，页面立即
/// `status_code:0`、点赞 0.9s 成功。
///
/// 认证票类 Cookie（ticket-guard / web-sign）与旧 `dy_relation_signer` 仍然跳过：
/// 跨批续传会「新会话 + 旧票」被判重放，新票由页面内 SDK 重新产出。
async fn seed_proxy_cookies(ws_url: &str) -> Result<u32, String> {
    let cookie = crate::config::Config::load().cookie;
    if cookie.trim().is_empty() {
        return Err("配置里没有 Cookie".into());
    }
    let mut written = 0u32;
    for item in cookie.split(';') {
        let item = item.trim();
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            continue;
        }
        if crate::login_api::is_auth_ticket_cookie(name)
            || name == "dy_relation_signer"
            || name == "dy_current_user_profile"
        {
            continue;
        }
        let ok = cdp_call(
            ws_url,
            "Network.setCookie",
            json!({
                "name": name,
                "value": value,
                "domain": ".douyin.com",
                "path": "/",
                "secure": true,
                "httpOnly": true,
            }),
        )
        .await
        .ok()
        .and_then(|r| r.get("success").and_then(|x| x.as_bool()))
        .unwrap_or(false);
        if ok {
            written += 1;
        }
    }
    if written == 0 {
        return Err("一条 Cookie 都没种进去".into());
    }
    Ok(written)
}

// ---------------------------------------------------------------------------
// 页面真实指纹（唯一可信来源）
// ---------------------------------------------------------------------------

/// 页面真实浏览器指纹。
///
/// ★ 2026-12-05 实测根因（「发私信把登录态烧掉」的真凶）：
/// `a_bogus` 算法把 User-Agent 做了 RC4 加盐 + SM3（`src/sign.rs:215-218`），
/// UA 变了签名就变 —— 实测 157 / 158 / Mac 三种 UA 产出三个不同的
/// `b[42]/b[43]`（`0xfc21` / `0x94e8` / `0x49e5`）。
/// 而写私信帧走的是**页面 fetch**，浏览器禁止脚本覆盖 `User-Agent`
/// （forbidden header），所以请求实际发出的是页面自己的 UA
/// （实测 `Chrome/158.0.0.0 ... Edg/158.0.0.0`）。
/// 旧代码用常量 `UA`（`Chrome/157`）签名 → 签名里的 UA 与请求头的 UA 不一致
/// → 服务端判伪 → 写操作返回空响应，几十秒后整个会话被作废。
///
/// 结论：签名用的 UA 必须**从页面读**，不能硬编码。
#[derive(Clone, Debug)]
pub struct PageFingerprint {
    pub user_agent: String,
    pub platform: String,
    pub cores: u32,
    pub mem: u32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub lang: String,
}

impl PageFingerprint {
    /// 帧内 `browser_version` 字段用的「UA 去掉 `Mozilla/` 前缀」形式
    /// （与 Python 参考实现 `im_client.py:399` 的写法一致）。
    pub fn browser_version(&self) -> String {
        self.user_agent
            .strip_prefix("Mozilla/")
            .unwrap_or(&self.user_agent)
            .to_string()
    }
}

static PAGE_FP: std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, PageFingerprint)>>> =
    std::sync::OnceLock::new();
const PAGE_FP_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// 读页面真实指纹（带 5 分钟缓存）。读不到返回 `None`。
pub async fn page_fingerprint() -> Option<PageFingerprint> {
    let cell = PAGE_FP.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((at, fp)) = guard.as_ref() {
            if at.elapsed() < PAGE_FP_TTL {
                return Some(fp.clone());
            }
        }
    }
    // 指纹探测也会冷启/使用代理窗，必须计入在途，否则回收线程可能在这个空窗
    // （冷启刚结束、写请求还没进来）把窗关掉。
    let _inflight = InflightGuard::new();
    let ws = ws_or_spawn().await.ok()?;
    let js = "(() => { try { return JSON.stringify({\
        ua: navigator.userAgent,\
        platform: navigator.platform || '',\
        cores: navigator.hardwareConcurrency || 0,\
        mem: navigator.deviceMemory || 0,\
        screenW: screen.width || 0,\
        screenH: screen.height || 0,\
        lang: navigator.language || 'zh-CN'\
    }); } catch (e) { return ''; } })()";
    let value = eval_in_page(&ws, js).await.ok()?;
    let text = value.get("result")?.get("value")?.as_str()?;
    let v: Value = serde_json::from_str(text).ok()?;
    let fp = PageFingerprint {
        user_agent: v.get("ua").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        platform: v
            .get("platform")
            .and_then(|x| x.as_str())
            .unwrap_or("Win32")
            .to_string(),
        cores: v.get("cores").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        mem: v.get("mem").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        screen_w: v.get("screenW").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        screen_h: v.get("screenH").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        lang: v
            .get("lang")
            .and_then(|x| x.as_str())
            .unwrap_or("zh-CN")
            .to_string(),
    };
    if fp.user_agent.is_empty() {
        return None;
    }
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((std::time::Instant::now(), fp.clone()));
    }
    Some(fp)
}

/// 写操作门禁的判定：`Ok(())` = 已登录，`Err(原因)` = 未登录。
///
/// 判据必须是**严格**的：`profile/self` 回 `status_code == 0` **且** `user` 非空。
/// 不用 `query/user` 的 `user_uid` 作回落 —— 那是设备级端点，只认
/// `ttwid`+`odin_tt`，完全不读 `sessionid`（实测见 `_probe/p9_queryuser.py`：
/// 仅带设备 Cookie、不含 sessionid 时它照样回 `uid`）。把它当门禁会产生假阳性，
/// 让「会话已失效」伪装成「已登录」，写请求随后被服务端回 `status_code:8`。
fn gate_verdict(st: i64, has_user: bool, probe: &Value) -> Result<(), String> {
    if st == 0 && has_user {
        return Ok(());
    }
    let msg = probe
        .get("status_msg")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    Err(if msg.is_empty() {
        format!(
            "status_code={st}, user={}",
            if has_user { "有" } else { "null" }
        )
    } else {
        format!("status_code={st}「{msg}」")
    })
}

/// 代理页是否具备「页面级签名能力」（`securitySDK.cryptoSDK` + Argus）。
///
/// 缺失时的两种语义完全不同，调用方要能区分：
/// - **静态停放页**（`robots.txt`、错误页）：`contentType` 不是 `text/html`，
///   SDK 永远不会有 —— 必须换页，重试无意义；
/// - **首页加载中**：`readyState` 还是 `loading`/`interactive`，SDK 会稍后注入 ——
///   应当重试而不是判死（实测见 `page_fetch` 里的采样表）。
///
/// 返回 `Err((href, detail))`，`detail` 里带上 `ready`/`ctype` 方便定位。
fn proxy_page_signs(p: &Value) -> Result<(), (String, String)> {
    let has_sdk = p.get("has_sdk").and_then(|x| x.as_bool()).unwrap_or(false);
    let has_argus = p.get("has_argus").and_then(|x| x.as_bool()).unwrap_or(false);
    if has_sdk && has_argus {
        return Ok(());
    }
    let href = p.get("href").and_then(|x| x.as_str()).unwrap_or("?");
    let ready = p.get("ready").and_then(|x| x.as_str()).unwrap_or("?");
    let ctype = p.get("ctype").and_then(|x| x.as_str()).unwrap_or("-");
    Err((
        href.to_string(),
        format!("sdk={has_sdk} argus={has_argus} ready={ready} type={ctype}"),
    ))
}

/// 重新采样一次「代理页是否具备页面级签名能力」，返回采样对象（供
/// `proxy_page_signs` 判定）。CDP 失败/返回不可解析时返回 `None`（调用方保留上一次样本）。
async fn probe_page_signs(ws: &str) -> Option<Value> {
    let js = "JSON.stringify({ \
        has_sdk: !!(window.securitySDK && window.securitySDK.cryptoSDK), \
        has_argus: !!(window.byted_acrawler || window.bytedAcrawler), \
        href: location.href, ready: document.readyState, ctype: document.contentType })";
    let v = eval_in_page(ws, js).await.ok()?;
    let txt = v
        .get("result")
        .and_then(|x| x.get("value"))
        .and_then(|x| x.as_str())?;
    serde_json::from_str::<Value>(txt).ok()
}

/// 等代理页真的「能发请求」：直接自测同源 GET，连续两次成功才算就绪。
///
/// ★ 2026-12-10 实测（冷启第一条私信读）：`ws_or_spawn` 只看 CDP target 是否存在，
/// `ensure_action_proxy` 只等 1.5s，而首页 + SDK 注入实测要 7~8s。于是 IM 链路在
/// 页面还在加载时就发了跨域 fetch，拿到 JS 侧 `TypeError: Failed to fetch`：
///
/// ```text
/// 冷启第一次读 → {"success":false,"message":"…动作代理不可用（TypeError: Failed to fetch）…"} t=6.87s
/// 紧接着第二次 → {"success":true,"messages":[20 条]}                                  t=0.88s
/// 端口监控     → t=10s 9233 LISTENING，t=14s 已回收（窗刚起就被这次失败带走）
/// ```
///
/// 写操作（点赞/收藏）没暴露这个问题，是因为 `page_fetch` 里有 SDK 轮询门禁把
/// 这段加载期吃掉了；IM 的 `page_post_protobuf*` 直接发，没有任何等待。
///
/// ★★ 用标志判就绪被实测证伪两次（`proxy_page_signs` 一次、加
/// `readyState === 'complete'` 一次，t=13.57s 仍然 `Failed to fetch`）。
/// 逐 0.5s 采样（`_probe_ready_timeline.py`，冷启窗 60s）说明原因：
///
/// ```text
/// t=  2.5s sdk=0 argus=1 ready=loading     fetch=200 len=16035
/// t=  3.3s sdk=0 argus=0 ready=complete    fetch=  0 TypeError: Failed to fetch
/// t=  8.1s sdk=1 argus=1 ready=complete    fetch=200 len=16035
/// t=  9.6s sdk=1 argus=1 ready=complete    fetch=  0 TypeError: Failed to fetch  ← 标志全对也在失败
/// t= 23.5s 起连续稳定 200
/// ```
///
/// 首页 SPA 在冷启期反复软导航，SDK 标志来回出现/消失（t+8.1s true → t+10.5s false），
/// **没有任何标志能代表「此刻 fetch 能成」**。所以判据改成直接自测：
/// 真发一次带 Cookie 的同源 GET（`profile/self`），连续两次成功才算就绪。
/// 这是唯一能直接证明「现在发请求不会 Failed to fetch」的观测。
///
/// 自测本身是幂等 GET，不影响会话；每个 IM 请求最多多耗 2×0.7s，可接受。
async fn wait_page_ready(ws: &str, budget: std::time::Duration) -> bool {
    // ★ 2026-12-11：**同一份文档在 25 秒内只过一次完整门禁**。
    //
    // 实测（`_dm_split.js` 拆时）：发一条私信要过两次门禁（建会话 cmd 609 +
    // 发消息 cmd 100），每次 1.5~6s，合计占单条延迟的一半以上，而两次门禁之间页面
    // **没有任何变化**（`performance.timeOrigin` 一致）。所以这里加一层短缓存：
    //   1. 先做一次极轻的探测（只读 `timeOrigin`/`readyState`/`now()`，不发网络请求）；
    //   2. 同一份文档、年龄 > 1.2s、距上次通过 < 25s → 直接放行。
    // 冷启或换文档时探测对不上，自然走下面的完整门禁，稳妥性不变。
    if page_ready_recent(ws).await {
        return true;
    }
    // ★ 2026-12-10（第二次纠偏）：`need` 从 5 降到 2，改用**文档年龄**兜底。
    //
    // 上一版靠「同一文档连续 5 次自测通过」凑时长（5×700ms=3.5s），但冷启期自测
    // 本身每次要 1~2s（`profile/self` 是真实网络请求），实际耗时 10s+，而每条私信
    // 要过两次门禁（建会话 + 发消息），冷启单条 DM 因此被拖到 27~42s。
    //
    // 现在重建载风暴的真凶已经修掉了（`src/login.rs` 的 `hidden_once`：原来
    // `HideProxy` 在一个代理进程里会重复触发 73 次，每次都 `location.replace`
    // 整页重载），重载不再规律性发生，于是「文档已经活了多久」就是最便宜也最准的
    // 稳定性判据 —— `performance.now()` 直接给答案，不需要额外网络请求。
    match wait_page_quiescent(ws, budget, 2).await {
        Some(time_origin) => {
            remember_page_ready(ws, time_origin);
            true
        }
        None => false,
    }
}
/// 「刚才这份文档已经过一次门禁」的缓存：`(通过时刻, ws_url, timeOrigin)`。
///
/// 只存最近一条：同一条消息的「建会话 → 发消息」两次门禁必然相邻，留历史反而
/// 容易在换文档后误放行。
static PAGE_READY: std::sync::Mutex<Option<(std::time::Instant, String, f64)>> =
    std::sync::Mutex::new(None);

/// 缓存有效期。25s：够覆盖一次「建会话 + 发消息 + 已读上报」的全部页面调用，
/// 又短到页面悄悄换文档后能在一个窗口内失效。
const PAGE_READY_TTL: std::time::Duration = std::time::Duration::from_secs(25);

fn remember_page_ready(ws: &str, time_origin: f64) {
    if let Ok(mut guard) = PAGE_READY.lock() {
        *guard = Some((std::time::Instant::now(), ws.to_string(), time_origin));
    }
}

/// 轻量探测：这份文档是否就是刚才过一次门禁的那份，且现在仍然 complete。
async fn page_ready_recent(ws: &str) -> bool {
    let cached_to = {
        let Ok(guard) = PAGE_READY.lock() else {
            return false;
        };
        match guard.as_ref() {
            Some((at, cached_ws, to)) if at.elapsed() < PAGE_READY_TTL && cached_ws == ws => *to,
            _ => return false,
        }
    };
    const PROBE: &str = "(function(){ try { return JSON.stringify({ \
        to: +(performance.timeOrigin || 0), \
        age: +(performance.now() || 0), \
        rs: String(document.readyState), \
        o: String(location.origin) }); } catch (e) { return ''; } })()";
    let Ok(value) = eval_in_page(ws, PROBE).await else {
        return false;
    };
    let Some(text) = value
        .get("result")
        .and_then(|x| x.get("value"))
        .and_then(|x| x.as_str())
    else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let to = parsed.get("to").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let age = parsed.get("age").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let ready = parsed
        .get("rs")
        .and_then(|x| x.as_str())
        .map(|s| s == "complete")
        .unwrap_or(false);
    let on_src = parsed
        .get("o")
        .and_then(|x| x.as_str())
        .map(|s| s.contains("douyin.com"))
        .unwrap_or(false);
    ready && on_src && to > 0.0 && (to - cached_to).abs() < 0.5 && age >= 1200.0
}

/// 「页面真的稳下来了」的门禁：同一份文档（`performance.timeOrigin` 不变）连续
/// `need` 次通过「抖音源 + readyState=complete + 自测 fetch 拿到非空 body」。
///
/// ★★★ 2026-12-10 实测纠偏：原来的门禁只看「连续两次自测成功」（间隔 700ms），
/// 在冷启期是不够的。用 `_cold_nav_timeline.py` 每 250ms 采样 9233 的页面身份，
/// 一次冷启的真实序列是：
///
/// ```text
///  4.74s  href=about:blank            timeOrigin=...807652  (opaque)
///  6.86s  https://www.douyin.com/     timeOrigin=...809475  ← 第 1 次真导航
/// 12.42s  https://www.douyin.com/?recommend=1  （软导航，文档未换）
/// 14.66s  https://www.douyin.com/     timeOrigin=...816554  ← 第 2 次重载
/// 20.01s  https://www.douyin.com/?recommend=1
/// 21.62s  https://www.douyin.com/     timeOrigin=...823956  ← 第 3 次重载
/// ```
///
/// 也就是说冷启期页面每 7~8 秒就整体重载一次，而「两次自测成功」只跨 1.4s，
/// 完全能整体落在两次重载之间的稳定段里、并留出足够余量让写请求正好撞上下一次
/// 重载 —— 这正是 5 轮冷启发私信里 2 次回「动作代理不可用（TypeError: Failed
/// to fetch）」的机制（重跑也一样用弱门禁，于是 3 次全撞进导航窗口）。
///
/// ★★ 2026-12-10 二次纠偏（重要）：上面这段「每 7~8 秒重载」**不是抖音首页的正常
/// 行为**，而是我们自己的 bug —— `src/login.rs` 的 `HideProxy` 在一个代理进程里
/// 被重复投递了 **73 次**（日志里 `post accepted=true` 与「隐藏代理窗口」各 73 行），
/// 每次处理都执行 `location.replace('https://www.douyin.com/')`，于是页面被自己
/// 反复踩着重载。该 bug 修掉之后（`hidden_once` 一次性闸门 + 同 URL 不导航），
/// 同一个 90s 采样里整窗只出现 2 个文档（`about:blank` → `douyin.com`，之后
/// 一直是同一份），冷启 5 轮私信 5/5 成功。
///
/// 所以门禁**不需要**再靠「凑够 3.5s 稳定期」来对抗重载：`need=2` 加上
/// 「文档年龄 ≥1.2s」就足够，否则每过一道门禁都要多花 5~10s（自测本身是真网络
/// 请求），一条冷启私信要过两道门禁，白烧 20s+。
async fn wait_page_quiescent(ws: &str, budget: std::time::Duration, need: u32) -> Option<f64> {
    let deadline = std::time::Instant::now() + budget;
    let self_test = "(async () => { \
        try { \
            const r = await fetch('https://www.douyin.com/aweme/v1/web/user/profile/self/\
                ?device_platform=webapp&aid=6383&channel=channel_pc_web', \
                { method: 'GET', credentials: 'include' }); \
            const t = await r.text(); \
            return JSON.stringify({ s: r.status, n: t.length, \
                o: String(location.origin), rs: String(document.readyState), \
                to: +(performance.timeOrigin || 0), age: +(performance.now() || 0) }); \
        } catch (e) { return JSON.stringify({ e: String(e) }); } \
    })()";
    // 文档至少要活过这么久才算稳：冷启时首页在 `about:blank → douyin.com` 之后
    // 还会做 `?recommend=1` 软导航，并且偶尔再来一次硬导航；文档年龄太小说明
    // 它刚被换过，此刻发写请求仍可能撞进下一次导航。
    const MIN_DOC_AGE_MS: f64 = 1200.0;
    let need = need.max(1);
    let mut stable = 0u32;
    let mut last_doc: Option<f64> = None;
    loop {
        let mut ok_now = false;
        let mut doc: Option<f64> = None;
        if let Ok(v) = eval_in_page(ws, self_test).await {
            if let Some(txt) = v
                .get("result")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(txt) {
                    // 只要没抛 `Failed to fetch` 且拿到了非空响应体，就说明页面
                    // 上下文此刻能发请求（HTTP 状态是不是 200 交给上层判）。
                    // 另外必须确认「这是抖音源上、加载完成的文档」，否则
                    // about:blank / 别的域上的 fetch 永远会失败。
                    let on_src = parsed
                        .get("o")
                        .and_then(|x| x.as_str())
                        .map(|s| s.contains("douyin.com"))
                        .unwrap_or(false);
                    let done = parsed
                        .get("rs")
                        .and_then(|x| x.as_str())
                        .map(|s| s == "complete")
                        .unwrap_or(false);
                    let to = parsed.get("to").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    let age = parsed.get("age").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    ok_now = parsed.get("s").and_then(|x| x.as_u64()).is_some()
                        && parsed.get("n").and_then(|x| x.as_u64()).unwrap_or(0) > 20
                        && on_src
                        && done
                        && to > 0.0
                        && age >= MIN_DOC_AGE_MS;
                    if ok_now {
                        doc = Some(to);
                    }
                }
            }
        }
        // 文档换了（重载）就重新计数：跨文档的「连续成功」没有意义。
        if ok_now {
            match (doc, last_doc) {
                (Some(d), Some(prev)) if (d - prev).abs() < 0.5 => stable += 1,
                (Some(d), _) => {
                    stable = 1;
                    last_doc = Some(d);
                }
                _ => stable = 0,
            }
            if stable >= need {
                // 通过时把文档身份一起带出去，给 `PAGE_READY` 短缓存用。
                return Some(last_doc.unwrap_or(0.0));
            }
        } else {
            stable = 0;
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
}

/// 导航类 CDP 错误：页面正在导航/重载，旧的执行上下文被销毁。
///
/// ★ 2026-12-09 实测（冷启单次点赞）：SDK 门禁的轮询 + `location.reload()`
/// 兜底本身会触发导航，而 `Runtime.evaluate` 恰好在导航瞬间发出，于是回
/// `{"code":-32000,"message":"Execution context was destroyed."}`。
/// 这类错误**不代表页面有问题**：等新上下文建立后重发同一条 eval 就会成功。
/// 与之相对，`status_code≠0`、HTTP 非 200、页面脚本自身抛异常都不是瞬态的，
/// 不能重试（否则会把真正的风控响应重放成更多可疑请求）。
fn is_transient_cdp_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    // ★ 2026-12-13：**故意不把「CDP 等待回包超时」算成瞬态**。
    //
    // 超时意味着「我不知道页面里那条 fetch 到底发出去没有」；重发一条非幂等的
    // 写请求（发私信、发评论）就可能变成重复提交。所以超时一律按终态上报，
    // 由用户自己重试 —— 读接口的外层重试循环（`user_videos_via_page` 等）本来就
    // 是幂等的，它们会自己再打一次。
    m.contains("execution context was destroyed")
        || m.contains("cannot find context")
        || m.contains("inspected target navigated")
        || m.contains("target closed")
        || m.contains("session closed")
        || m.contains("cdp 连接提前关闭")
        || m.contains("cdp 连接失败")
}

/// 带瞬态重试的 `eval_in_page`。只在导航类错误上重试，其余错误立刻返回。
///
/// 用途限制：**只读探针**（登录态探测、签名能力采样）。写操作请求不要用它，
/// 因为「上下文被销毁」时无法判断 fetch 是否已经发出，重试可能造成重复提交。
async fn eval_in_page_retry(ws_url: &str, expression: &str, attempts: u32) -> Result<Value, String> {
    let attempts = attempts.max(1);
    let mut last = String::new();
    for i in 0..attempts {
        match eval_in_page(ws_url, expression).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !is_transient_cdp_error(&e) {
                    return Err(e);
                }
                last = e;
                if i + 1 < attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(300 + 250 * i as u64))
                        .await;
                }
            }
        }
    }
    Err(last)
}

/// 在页面里执行一次写操作 fetch，返回解析后的 `{http_status, body|error}`。
///
/// ★ 安全门禁（2026-11-20 实测教训）：自动拉起的新窗口可能还在初始化（Cookie 注入
/// 生效前页面是未登录的），此时盲发写请求会拿到 403 甚至把会话打残。所以先打一次
/// self 读接口确认页面上下文真的带着登录态，再执行写操作。
async fn page_fetch(url: &str, body: &str) -> Result<Value, String> {
    page_fetch_typed(url, body, "application/x-www-form-urlencoded; charset=UTF-8").await
}

async fn page_fetch_typed(url: &str, body: &str, content_type: &str) -> Result<Value, String> {
    // ★ 2026-12-09：守卫必须**先于** `ws_or_spawn` 成立。原来它建在 spawn 之后，
    // 于是冷启那 20~40s 里 `INFLIGHT == 0`，空闲回收线程按「窗在跑但 LAST_USE 为空」
    // 把刚拉起的窗杀掉 —— 实测单次写请求内部连拉两个窗、日志两行「已回收」，
    // 最后回 `TypeError: Failed to fetch`（68.6s 耗尽重试预算）。
    // 建在这里还能顺带盖住整个门禁轮询（12.6s + 20s），那些 await 同样不该被回收。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    // 登录态自愈：CookieManager 注入没落库时，这里用 CDP 把 config.json 的会话种回去。
    ensure_session(&ws).await;
    // ★★ 2026-12-12 实测缺陷：冷启窗的文档可能还停在 `about:blank`（实测采样
    // `{href:"about:blank", ready:"complete", document.cookie.length:0}`，而
    // `Network.getCookies` 那边已经有 62 条含 sessionid）。opaque origin 上发
    // `credentials:'include'` 的跨域 fetch **不会带上这批 Cookie**，于是门禁和写请求
    // 都收到 `status_code:8 用户未登录` —— 用户明明刚扫码登录过。
    // 更糟的是旧实现把这种失败报成「请在登录窗口重新扫码」，把用户引向无谓的重登。
    // 所以先把页面落到真实抖音文档上，落不下去就如实说页面没起来。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // 三处字面量都用 JSON 字符串序列化嵌入 JS，彻底避开引号/换行/% 的转义坑。
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let body_lit = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let ctype_lit = serde_json::to_string(content_type).map_err(|e| e.to_string())?;

    // 门禁：页面上下文得先确认已登录。
    //
    // ★★★ 2026-12-09 重测纠偏（推翻 2026-12-07 的「第十五处」改动）。
    //
    // 2026-12-07 曾把判据放宽成「`profile/self` 的 `status_code == 0` **或**
    // `query/user` 拿到非空 `user_uid`」，理由是同批 Cookie 打 `profile/self`
    // 会回 `status_code:8`、打 `query/user` 却是 `status_code:0`。
    //
    // 那个理由是把**设备级端点**当成了会话判据。实测（`_probe/p9_queryuser.py`）：
    //
    // | Cookie 组合                        | query/user                  |
    // |------------------------------------|-----------------------------|
    // | 原始 ttwid + 原始 odin_tt          | sc=0, uid=1091189360050631  |
    // | 随机 ttwid + 原始 odin_tt          | sc=12「DeviceId 异常」      |
    // | 完全无 Cookie                      | sc=12「DeviceId 异常」      |
    // | 仅原始 ttwid+odin_tt（无 sessionid）| sc=0, uid=1091189360050631  |
    //
    // 第四行是决定性的：**`query/user` 根本不读 `sessionid`**。它只认
    // `ttwid`+`odin_tt` 这一对设备标识，返回的 `user_uid` 是「这台设备历史上
    // 登录过的账号」，不代表当前会话有效。
    //
    // 用它当写操作门禁的后果是**假阳性**：会话已经失效，但设备 Cookie 还在，
    // 门禁必然放行，随后写请求被服务端回 `status_code:8`。用户看到的就是
    // 「登录了、头像正常，但点赞和私信全部失败」——这比直接报「未登录」更坏，
    // 因为它会把用户引向反复重试，而不是去重新登录。
    //
    // 参照实现（`better-douyin-py`）的语义也是严格的：
    // `src/web/cookie_login.py:218` 与 `src/api/comment_actions.py:86` 在
    // 校验登录/写操作前一律 `get_current_user(strict_profile=True)`；
    // 回落到 `query/user` 的宽松模式只用于「取用户信息」这类非判定场景。
    //
    // 所以这里恢复严格判据：`status_code == 0` **且** `user` 非空才算已登录。
    // 注意 `profile/self` 在会话失效、以及会话有效但被服务端要求额外校验时
    // 都会回 8；两种情况对门禁而言都应拒绝——继续发写请求只会拿到 8 并把
    // 界面状态搅乱，让用户重新扫码才是正确出路。
    let probe_js = "(async () => { \
        try { \
            const r = await fetch('https://www.douyin.com/aweme/v1/web/user/profile/self/?device_platform=webapp&aid=6383&channel=channel_pc_web', { method: 'GET', credentials: 'include' }); \
            const t = await r.text(); \
            let st = -1, hasUser = false; \
            try { \
                const j = JSON.parse(t); \
                st = typeof j.status_code === 'number' ? j.status_code : -1; \
                hasUser = !!(j && j.user && typeof j.user === 'object'); \
            } catch (e) { \
                const m = t.match(/\\\"status_code\\\":(\\d+)/); \
                st = m ? parseInt(m[1]) : -1; \
            } \
            const sm = (t.match(/\\\"status_msg\\\":\\\"([^\\\"]*)\\\"/) || [, ''])[1]; \
            const hasSdk = !!(window.securitySDK && window.securitySDK.cryptoSDK); \
            const hasArgus = !!(window.byted_acrawler || window.bytedAcrawler); \
            return JSON.stringify({ http_status: r.status, st: st, has_user: hasUser, status_msg: sm, has_sdk: hasSdk, has_argus: hasArgus, href: location.href, ready: document.readyState, ctype: document.contentType, body: t.slice(0, 160) }); \
        } catch (e) { \
            return JSON.stringify({ error: String(e) }); \
        } \
    })()";
    // 门禁探测本身也要扛住「页面正在导航」。
    //
    // ★ 2026-12-09 实测（单次冷启写 68.6s 失败）：`eval_in_page_retry` 只重试
    // **CDP 层**的导航错误，而页面内的 `fetch` 在导航/卸载瞬间抛的是 JS 侧的
    // `TypeError: Failed to fetch` —— 它作为 `{error}` 回来，被直接判成
    // `页面上下文异常`，一次就废掉整轮。冷启时第二轮 `Page.navigate` 恰好会制造
    // 这个窗口，于是每次重试都撞在导航上。
    // 这里给门禁探测自己的重试循环：只在瞬态错误上退避重发（最多 20 次 ≈ 20s，
    // 覆盖冷启首页 7~8s + 偶发慢加载），其它错误（未登录、HTTP 异常）立刻返回，
    // 不放大请求。
    const PROBE_RETRIES: u32 = 20;
    const PROBE_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);
    let probe: Value;
    let mut probe_tries = 0u32;
    loop {
        // CDP 层失败（上下文被销毁等）→ 退避重发。
        let probe_result = match eval_in_page_retry(&ws, probe_js, 5).await {
            Ok(v) => v,
            Err(e) => {
                if is_transient_page_error(&e) && probe_tries < PROBE_RETRIES {
                    probe_tries += 1;
                    tokio::time::sleep(PROBE_RETRY_WAIT).await;
                    continue;
                }
                return Err(e);
            }
        };
        let probe_text = match probe_result
            .get("result")
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
        {
            Some(t) => t.to_string(),
            None => return Err("CDP 门禁探测未返回值".to_string()),
        };
        let parsed: Value =
            serde_json::from_str(&probe_text).map_err(|e| format!("门禁响应解析失败: {e}"))?;
        // 页面脚本自身抛错：只有瞬态（导航中 fetch 失败）才重试。
        if let Some(err) = parsed.get("error").and_then(|x| x.as_str()) {
            if is_transient_page_error(err) && probe_tries < PROBE_RETRIES {
                probe_tries += 1;
                tokio::time::sleep(PROBE_RETRY_WAIT).await;
                continue;
            }
            return Err(format!("页面上下文异常: {err}"));
        }
        probe = parsed;
        break;
    }
    if probe_tries > 0 {
        eprintln!("[page_proxy] 门禁探测第 {probe_tries} 次重试后成功（页面导航中）");
    }
    let probe_st = probe.get("st").and_then(|x| x.as_i64()).unwrap_or(-1);
    let probe_has_user = probe.get("has_user").and_then(|x| x.as_bool()).unwrap_or(false);
    if let Err(detail) = gate_verdict(probe_st, probe_has_user, &probe) {
        return Err(format!(
            "动作代理页面未登录（{detail}）：请在登录窗口重新扫码，并点掉「一键登录」确认"
        ));
    }
    // ★ 2026-12-09：页面必须是「真实抖音页面」，否则写请求注定被 Argus 拒。
    //
    // 机制：`page_fetch` 只加 `Content-Type` 与 CSRF 令牌，`a_bogus` 是**页面里的
    // Argus SDK 劫持 fetch/XHR 时自己补的**。如果代理窗停在静态页（曾经是
    // `robots.txt`），`window.byted_acrawler` 与 `securitySDK.cryptoSDK` 都不存在
    // （实测 `_probe/q10_probe_sdk.py`：contentType=text/plain、hasCryptoSDK=false），
    // 于是请求退化成裸 HTTP，服务端直接回 `403 Blocked by ArgusSecurityPlugin`。
    // 这种失败以前会和「未登录」混在一起报，用户完全无从判断。
    // 现在提前拦下并给出可执行的原因，同时暴露实际 href 方便定位。
    //
    // ★ 但**不能单次采样就判死**。实测（`_probe/q11_home_sdk.py`，同一个代理窗
    // 从 `robots.txt` 导航到首页，逐 3 秒采样）：
    //
    //   t+ 3s  readyState=interactive  cryptoSDK=true
    //   t+ 6s  readyState=loading      cryptoSDK=**false**   ← 加载中瞬时缺失
    //   t+ 9s  readyState=interactive  cryptoSDK=true
    //   t+18s  readyState=complete     cryptoSDK=true, SSR_RENDER_DATA=object
    //
    // 冷启首页要 7~8 秒，所以「加载中就判死」会把合法的写请求全挡掉——
    // 那是比原来的 403 更坏的回归。这里给一次 1.5s 后的重采样，
    // 仍在`complete`状态下缺 SDK 才认定页面真的不对。
    // ★ 2026-12-09：单次 1.5s 重采样**不够**，实测冷启会误杀合法写请求。
    //
    // 复现（杀代理窗强制冷启后立刻点赞）：1.5s 后页面仍是
    // `sdk=false argus=true ready=interactive`，于是直接回
    // 「动作代理页面停在非真实抖音页面…缺少安全 SDK」——用户看到的是
    // 一次合法的点赞被当成伪造页拒绝，且提示词让他去手动重启代理窗。
    // 冷启首页实测要 7~8s（见上面的 t+3..t+18 采样表），1.5s 完全落在
    // 「loading/interactive、SDK 时有时无」的窗口里。
    //
    // 现在改成**轮询到真正就绪**（18 × 700ms ≈ 12.6s）；若仍在 douyin 域上
    // 但 12.6s 都拿不到 SDK（页面可能卡在未完成加载），强制 reload 再等一轮
    // （14 × 800ms ≈ 11s）。只有在 reload 后仍缺 SDK 才判死。
    if let Err((href0, detail0)) = proxy_page_signs(&probe) {
        let mut settled = probe.clone();
        let mut ready = false;
        for _ in 0..18 {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            if let Some(pv) = probe_page_signs(&ws).await {
                settled = pv;
            }
            if proxy_page_signs(&settled).is_ok() {
                ready = true;
                break;
            }
        }
        if !ready {
            let href = settled
                .get("href")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if href.contains("douyin.com") {
                eprintln!(
                    "[page_proxy] 代理页 12.6s 内未就绪（{href}），重新导航首页后再等一轮"
                );
                // ★ 2026-12-09：`location.reload()` 不够。实测冷启窗 reload 后会停在
                // `ready=complete sdk=false`（DOM 完整但 SDK 没挂上），写请求随即被判
                // 「非真实抖音页面」。改成重新**导航**到首页（带 cache-buster query，
                // 强制完整加载一次），并把第二轮等更久（20 × 1s = 20s）。
                let _ = cdp_call(
                    &ws,
                    "Page.navigate",
                    json!({ "url": "https://www.douyin.com/?recommend=1" }),
                )
                .await;
                for _ in 0..20 {
                    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                    if let Some(pv) = probe_page_signs(&ws).await {
                        settled = pv;
                    }
                    if proxy_page_signs(&settled).is_ok() {
                        ready = true;
                        break;
                    }
                }
            }
        }
        if !ready {
            if let Err((href, detail)) = proxy_page_signs(&settled) {
                eprintln!("[page_proxy] 代理页缺少安全 SDK：{detail} href={href}");
                return Err(format!(
                    "动作代理页面停在非真实抖音页面（{href}），缺少安全 SDK（{detail}），\
                     写请求会被判为伪造。请关闭代理窗后重试，让它重新加载首页"
                ));
            }
        }
        // 首次采样缺 SDK、轮询后恢复：只记一行，方便确认「冷启瞬时缺失」而不是换页。
        eprintln!(
            "[page_proxy] 代理页 SDK 冷启瞬时缺失（{detail0} href={href0}），轮询后已恢复"
        );
    }

    // ★★★ 2026-12-13 决定性修复：**写请求必须自己带 `bd-ticket-guard-*` 六头**。
    //
    // 前端（`_dy_js/74222.9bcf0a37.js`）的请求层不是「自己拼头」：它把请求交给
    // `securitySDK` 的 fetch/XHR 拦截器，拦截器内部调 `getBdTicketGuardHeader`
    // 算出 `bd-ticket-guard-client-data`（一段 base64，里面含 `ts_sign` + 签名）再塞进
    // headers。代理窗是 **CookieManager 注入**出来的会话（没有走真实登录流程），
    // `String(window.fetch)` 里没有 SDK 的包装、`window.fetch` 未被 patch（实测
    // `fetch_patched:false`），拦截器根本没挂上 —— 于是我们页内 fetch 出去的每个写
    // 请求都只有 `Content-Type` + `x-secsdk-csrf-token`，六个 ticket-guard 头**一个都没有**。
    //
    // 后果实测（本轮）：`danmaku/post_v2` 在页面里回 `status_code:8 用户未登录`；
    // 同一份 Cookie 拿去纯 HTTP 打 `profile/self` 也是 8，说明**会话已被服务端作废**
    // （sid_guard 上的 60 天 TTL 还在，但服务端不认了）。高度怀疑就是这些
    // 「带 sessionid、不带票签名」的写请求被判重放所致 —— 这也是本轮之前反复出现
    // 「登录十来分钟就失效」的机制。没有同批活会话可做对照实验，故此处按推断处理，
    // 但无论推断是否成立，补上这六个头都是**必须**的：真实前端每次写请求都带它们。
    //
    // 好在这件事可以自己做：实测页内直接调
    // `securitySDK.getBdTicketGuardHeader({certType:'header',scene:'web_protect',
    //  path:'/aweme/v1/web/danmaku/post_v2/', ticket, ts_sign})`
    // 就能拿到完整六头（含 372 字节 client-data、`algoType=hmac`、`isPubKeySign=ts.2`）。
    // 所以这里在发请求前就地签一次，把结果并进 headers。
    //
    // 注意：**签名失败绝不能挡住请求**。没有签名的写请求只是会被判未登录，而有签名
    // 却抛异常会让整个动作代理不可用 —— 所以整段包在 try/catch 里，失败就照旧发。
    let js = format!(
        "(async () => {{ \
         try {{ \
           const csrf = (document.cookie.match(/(?:^|;\\s*)passport_csrf_token=([^;]+)/) || [,''])[1] \
             || (document.cookie.match(/(?:^|;\\s*)passport_csrf_token_default=([^;]+)/) || [,''])[1] \
             || 'DOWNGRADE'; \
           const headers = {{ 'Content-Type': {ctype_lit}, 'x-secsdk-csrf-token': csrf }}; \
           let guard = 'none'; \
           try {{ \
             const sdk = window.securitySDK; \
             const c = sdk && sdk.cryptoSDK; \
             if (sdk && c && typeof sdk.getBdTicketGuardHeader === 'function') {{ \
               const info = await c.getKeysInfoWithOrigin({{ certType: 'header', scene: 'web_protect' }}); \
               const sign = (info && info.sign) || {{}}; \
               const path = (() => {{ try {{ return new URL({url_lit}).pathname; }} catch (e) {{ return ''; }} }})(); \
               if (sign.ticket && sign.ts_sign && path) {{ \
                 const res = await sdk.getBdTicketGuardHeader({{ \
                   certType: 'header', scene: 'web_protect', path: path, \
                   ticket: sign.ticket, ts_sign: sign.ts_sign \
                 }}); \
                 const h = (res && res.bdTicketGuardHeaders) || {{}}; \
                 let n = 0; \
                 for (const k of Object.keys(h)) {{ headers[k] = String(h[k]); n += 1; }} \
                 guard = n ? ('ok:' + n) : 'empty'; \
               }} else {{ guard = 'no-ticket'; }} \
             }} else {{ guard = 'no-sdk'; }} \
           }} catch (e) {{ guard = 'error:' + String(e).slice(0, 80); }} \
           const r = await fetch({url_lit}, {{ \
             method: 'POST', \
             headers: headers, \
             credentials: 'include', \
             body: {body_lit} \
           }}); \
           const t = await r.text(); \
           return JSON.stringify({{ http_status: r.status, guard: guard, body: t.slice(0, 20000) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
       }})()"
    );
    let result = eval_in_page(&ws, &js).await?;
    let text = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    let parsed: Value = serde_json::from_str(text).map_err(|e| format!("页面返回解析失败: {e}"))?;
    // 签名链路留痕：`ok:6` = 六头齐；其它值说明页面 SDK 没给出签名，此时服务端会
    // 把请求判成未登录（而不是「缺票但已登录」），必须能从日志一眼看出来。
    let guard = parsed.get("guard").and_then(|v| v.as_str()).unwrap_or("");
    if guard != "ok:6" {
        eprintln!("[page_proxy] ticket-guard 签名未就绪（guard={guard}）");
    }
    Ok(parsed)
}

/// 官方播放历史上报（`history/write`）。
///
/// ★ 2026-11-29 实测：这个接口**不需要** self 门禁的额外往返（每上报一条视频都多
/// 一次请求太贵，播放时切条很频繁），也不需要 a_bogus/msToken 等 34 个指纹参数
/// （删光 query 仍是 `status_code:0`），所以这里不复用 `page_fetch`，而是只发一次
/// 页面上下文 POST。唯一的硬条件是**域名必须是 `www-hj.douyin.com`**（调用方传入）。
pub async fn history_write(url: &str, body: &str) -> Result<Value, String> {
    let parsed = periodic_write_envelope(url, body).await?;
    let body_text = require_non_empty_body(&parsed)?;
    // 成功判定只看能否解析出 status_code==0；解析不出也当成功（接口返回体可能精简）。
    match serde_json::from_str::<Value>(&body_text) {
        Ok(v) => {
            let sc = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
            if sc != 0 {
                let msg = v.get("status_msg").and_then(|x| x.as_str()).unwrap_or("");
                return Err(format!("status_code={sc} {msg}").trim().to_string());
            }
            Ok(v)
        }
        Err(_) => Ok(json!({ "raw": body_text })),
    }
}

/// 播放计数上报（`/aweme/v2/web/aweme/stats/`）—— 参考实现 `Watched` 的第二段。
///
/// 参数全在 **query**、body 空、表单 content-type、**只发一次**：
/// `aweme_type=<0|68>&item_id=<aweme_id>&play_delta=1&source=0`
/// （`internal/dy/write.go:590`，`tries=1`、`interactive=false`、`syncCookie=false`）。
///
/// 参考实现自己把返回值**整个丢掉**，注释写明「抖音对多数视频的播放什么都不回，
/// 它自己的页面也一样（2026-11-19 实测：www.douyin.com 的 fetch/XHR 4 条里 3 条空）」。
/// 所以这里也**不看回包**：HTTP 200 就算过，空 body 不是失败。
///
/// 它的作用不是「涨播放量」，而是**别让推荐流把刚看过的再推回来** —— 真正影响这个
/// 的是同一时刻那条 `history/write`（`Watched` 的第一步，我们早已接入）；这里只是把
/// 官方页面播放时会顺手做的第二件事补齐，代价一次请求。
pub async fn play_stats(aweme_id: &str, aweme_type: i64) -> Result<Value, String> {
    let url = format!(
        "{}&{}",
        query_url("/aweme/v2/web/aweme/stats/").await,
        play_stats_query(aweme_id, aweme_type),
    );
    // ★ 先探代理窗，没跑就跳过（与 history_write 同一条纪律：周期性的上报不为它冷启）。
    let parsed = periodic_write_envelope(&url, "").await?;
    Ok(json!({
        "http_status": http_status(&parsed).unwrap_or(0),
        // 空体/非 JSON 都是常态，原样带出去便于排查，不参与成败判定。
        "body_len": parsed.get("body").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0),
    }))
}

/// 播放计数的 query 段（顺序照抄参考实现：`aweme_type` → `item_id` → `play_delta` → `source`）。
///
/// 单测锁它 —— 这条是写接口（记一次播放），不值得为验证它去真发请求。
fn play_stats_query(aweme_id: &str, aweme_type: i64) -> String {
    format!(
        "aweme_type={aweme_type}&item_id={}&play_delta=1&source=0",
        urlencoding::encode(aweme_id)
    )
}

/// 「周期性上报」这一族共用的页面上下文 POST：代理窗没跑就跳过（不为它冷启），
/// 只发一次，返回 `{http_status, body}` 信封（不做 `status_code` 判定）。
async fn periodic_write_envelope(url: &str, body: &str) -> Result<Value, String> {
    // ★ 2026-12-09：播放历史/播放计数是**周期性**的（每段播放一次）。如果每次都把
    // 代理窗「拉起来」，那「用完即关」就退化成「一直关不掉」——每次播放都要吃
    // 一次 20s 冷启，比常驻还糟。所以：代理窗没跑就直接跳过这次上报，
    // 冷启只由用户主动的写操作（点赞/收藏/关注/评论）触发。
    let Some(ws) = page_target_ws().await else {
        return Err("代理窗未运行（周期性上报跳过，避免为它冷启）".to_string());
    };
    let _inflight = InflightGuard::new();
    ensure_session(&ws).await;
    // ★ 2026-12-12：页面停在 `about:blank` 时这次上报必然失败。上报是周期性的，
    // 直接跳过比再导航一次更省（导航会打断页面里正在跑的东西）。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(format!("周期上报跳过：{msg}"));
    }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let body_lit = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let js = format!(
        "(async () => {{ \
         try {{ \
           const r = await fetch({url_lit}, {{ \
             method: 'POST', \
             headers: {{ 'Content-Type': 'application/x-www-form-urlencoded; charset=UTF-8' }}, \
             credentials: 'include', \
             body: {body_lit} \
           }}); \
           const t = await r.text(); \
           return JSON.stringify({{ http_status: r.status, body: t.slice(0, 2000) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
       }})()"
    );
    let result = eval_in_page(&ws, &js).await?;
    let text = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    let parsed: Value = serde_json::from_str(text).map_err(|e| format!("页面返回解析失败: {e}"))?;
    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let status = http_status(&parsed).unwrap_or(0);
    if status != 200 {
        return Err(format!("页面请求返回 HTTP {status}"));
    }
    Ok(parsed)
}

/// 页面上下文 JSON POST（私信已读上报 `im_communication/msg_read_switch/` 等）。
///
/// ★ 2026-11-29 实测：`msg_read_switch` 只需要 `device_platform/aid/channel` 三个 query
/// 即可回 `err_code:0`，**不需要 a_bogus**；但必须带登录 Cookie，所以仍要走页面上下文。
pub async fn page_post_json(url: &str, body_json: &str) -> Result<Value, String> {
    // 守卫先于 ws_or_spawn：IM 链路同样会冷启，冷启期间不能被空闲回收打断。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    ensure_session(&ws).await;
    // ★ 2026-12-12：先把页面落到抖音文档上（`about:blank` 上的 fetch 必失败）。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // ★ 2026-12-10：等页面真正「能发跨域请求」再发，别在加载期撞 `Failed to fetch`。
    if !wait_page_ready(&ws, std::time::Duration::from_secs(50)).await {
        return Err("代理页加载未就绪（等待安全 SDK 超时），请稍后重试".to_string());
    }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let body_lit = serde_json::to_string(body_json).map_err(|e| e.to_string())?;
    let js = format!(
        "(async () => {{ \
         try {{ \
           const r = await fetch({url_lit}, {{ \
             method: 'POST', \
             headers: {{ 'Content-Type': 'application/json' }}, \
             credentials: 'include', \
             body: {body_lit} \
           }}); \
           const t = await r.text(); \
           return JSON.stringify({{ http_status: r.status, body: t.slice(0, 2000) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
       }})()"
    );
    let result = eval_in_page(&ws, &js).await?;
    let text = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    let parsed: Value = serde_json::from_str(text).map_err(|e| format!("页面返回解析失败: {e}"))?;
    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let status = http_status(&parsed).unwrap_or(0);
    if status != 200 {
        return Err(format!("页面请求返回 HTTP {status}"));
    }
    let body_text = require_non_empty_body(&parsed)?;
    match serde_json::from_str::<Value>(&body_text) {
        Ok(v) => Ok(v),
        Err(_) => Ok(json!({ "raw": body_text })),
    }
}

/// 在页面上下文发一条 protobuf（ArrayBuffer）POST。
///
/// `imapi.douyin.com` 的写接口（置顶 `v1/conversation/set_setting_info` 等）跨域，
/// 后端 reqwest 直连要被 ja3/证书校验挡，页面内 fetch 则带上真实登录态。
/// 实测（`_probe_pin_flip.py`）：`set_setting_info` 不需要 a_bogus、不需要 ECDSA
/// `request_sign`，只要页面内的 Cookie；响应体二进制只取可打印片段回传。
///
/// ★ 2026-12-04：`imapi.douyin.com` 的 POST 响应不带 `Access-Control-Allow-Origin`，
/// 页面里裸 `fetch` 必 `TypeError: Failed to fetch`（详见 `eval_with_cors_override`）。
/// 所以这里也必须走 CORS 头注入路径，否则置顶请求永远到不了服务端。
pub async fn page_post_protobuf(url: &str, body: &[u8]) -> Result<Value, String> {
    // 守卫先于 ws_or_spawn：IM 链路同样会冷启，冷启期间不能被空闲回收打断。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    ensure_session(&ws).await;
    // ★ 2026-12-12：同一处「页面停在 about:blank」的问题在 IM 链路上也必须先落地，
    // 否则等就绪 50s 也等不到（自测 fetch 在 opaque origin 上必然失败）。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // ★ 2026-12-10：冷启时页面还在加载，跨域 fetch 会抛 `TypeError: Failed to fetch`。
    // 只等就绪、不重发请求，所以对非幂等的写帧也安全。
    if !wait_page_ready(&ws, std::time::Duration::from_secs(50)).await {
        return Err("代理页加载未就绪（等待安全 SDK 超时），请稍后重试".to_string());
    }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let b64 = base64_encode(body);
    let b64_lit = serde_json::to_string(&b64).map_err(|e| e.to_string())?;
    let js = format!(
        "(async () => {{ \
         try {{ \
           const raw = atob({b64_lit}); \
           const arr = new Uint8Array(raw.length); \
           for (let i = 0; i < raw.length; i++) arr[i] = raw.charCodeAt(i); \
           const r = await fetch({url_lit}, {{ \
             method: 'POST', \
             headers: {{ 'content-type': 'application/x-protobuf', 'accept': 'application/x-protobuf' }}, \
             credentials: 'include', \
             body: arr \
           }}); \
           const buf = await r.arrayBuffer(); \
           const bytes = new Uint8Array(buf); \
           let bin = ''; \
           const CH = 0x8000; \
           for (let i = 0; i < bytes.length; i += CH) {{ \
             bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CH)); \
           }} \
           let text = ''; \
           for (let i = 0; i < bytes.length; i++) {{ \
             const c = bytes[i]; \
             text += (c >= 32 && c < 127) ? String.fromCharCode(c) : '.'; \
           }} \
           return JSON.stringify({{ http_status: r.status, len: bytes.length, text: text.slice(0, 1200), b64: btoa(bin) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
        }})()"
    );
    let got = eval_with_cors_override(
        &ws,
        "https://imapi.douyin.com/*",
        "https://www.douyin.com",
        &js,
    )
    .await?;
    if got.status != 200 {
        return Err(format!("页面请求返回 HTTP {}", got.status));
    }
    // 只取可打印片段的调用方（置顶看 "OK"）仍然需要 text，从原始字节里重新解出来。
    let parsed: Value = serde_json::from_slice(&got.body).unwrap_or(Value::Null);
    if std::env::var("BD_IM_TRACE").ok().as_deref() == Some("1") {
        // 线上排障最缺的就是「服务端到底回了什么」：把可打印片段打出来，
        // IM 的各种 INVALID_REQUEST / unexepcted session length 都能一眼看出。
        let text: String = got
            .body
            .iter()
            .map(|c| if (32..127).contains(c) { *c as char } else { '.' })
            .take(300)
            .collect();
        eprintln!("[page_proxy] resp status={} len={} text={text}", got.status, got.body.len());
    }
    if parsed.get("text").is_some() {
        return Ok(parsed);
    }
    let text: String = got
        .body
        .iter()
        .map(|c| if (32..127).contains(c) { *c as char } else { '.' })
        .take(1200)
        .collect();
    Ok(json!({ "http_status": got.status, "len": got.body.len(), "text": text }))
}

/// 页面上下文发 protobuf POST，并**把响应体原样取回**（base64）。
///
/// 与 `page_post_protobuf` 的区别：那个只回可打印片段（给置顶之类只看 "OK" 的场景），
/// 这里回完整字节，调用方可以交给 `im_proto::parse_response` 正经解析。
///
/// ★ 2026-12-04 为什么必须有这个函数：私信（建会话 `v2/conversation/create`、
/// 发消息 `v1/message/send`、拉历史 `v1/message/get_by_conversation`）原来全部走
/// `post_frame` 的裸 reqwest。`imapi.douyin.com` 是跨域写接口，裸 HTTP 请求在
/// Argus 眼里就是「非真实页面上下文」——本项目在动作代理那段注释里已经踩过并写明
/// 这个坑（纯 HTTP 仿写写请求必被 Argus 判伪、当场烧掉会话），但私信这条链路当时
/// 漏掉了。实测后果：10:14:07 发一条私信 → 服务端接受（success:true）→
/// 10:17:07 整份会话在服务端被判「用户未登录」，`profile/self` 直连也返回
/// `status_code:8`，用户被迫重新扫码。所以私信所有帧改走页面 fetch，
/// 宁可多依赖一次动作代理窗，也不能再烧登录态。
pub async fn page_post_protobuf_bytes(
    url: &str,
    body: &[u8],
    extra_headers: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let trace = std::env::var("BD_IM_TRACE").ok().as_deref() == Some("1");
    if trace { eprintln!("[page_proxy] enter url={url} bodylen={}", body.len()); }
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    if trace { eprintln!("[page_proxy] ws ready"); }
    ensure_session(&ws).await;
    if trace { eprintln!("[page_proxy] session ensured"); }
    // ★ 2026-12-12：先确保页面在抖音文档上，否则等就绪 50s 也等不到。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // ★ 2026-12-10：私信的建会话/发消息/拉历史全走这里。冷启第一条请求原来会在
    // 页面加载期直接 fetch，拿到 `TypeError: Failed to fetch`（实测单次失败 6.87s，
    // 紧接着重试 0.88s 就成功）。先等页面就绪再发，且**不重发请求** ——
    // `v1/message/send` 非幂等，重复提交会造成重复私信。
    if !wait_page_ready(&ws, std::time::Duration::from_secs(50)).await {
        return Err("代理页加载未就绪（等待安全 SDK 超时），请稍后重试".to_string());
    }
    if trace { eprintln!("[page_proxy] page ready"); }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let b64 = base64_encode(body);
    let b64_lit = serde_json::to_string(&b64).map_err(|e| e.to_string())?;
    // ★★ 2026-12-05 决定性修复：**调用方构造的请求头必须真的发出去**。
    //
    // 原来这里只硬编码了 `content-type` / `accept` 两个头，`im.rs::post_frame` 精心
    // 算出来的 `x-secsdk-csrf-token`、`bd-ticket-guard-*` 六头、`x-tt-session-dtrait`、
    // `referer`、`origin` **全部被静默丢弃**，只有 cookie 靠 `credentials: 'include'`
    // 兜住了。这就是「create 能过、send 被 KICK」的分水岭：发消息是写操作，服务端
    // 要 CSRF 令牌与 TicketGuard 签名，缺了就回 `{"decision": "KICK"}` 并作废会话。
    //
    // 页面 fetch 的白名单里，`cookie`/`host`/`user-agent` 等是 forbidden header，
    // 浏览器会自动补（且补的正是页面真实值，比我们自己塞更可信），所以这里跳过，
    // 其余一律照发。
    let mut hdr_pairs: Vec<(String, String)> = Vec::new();
    for (k, v) in extra_headers {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "cookie" | "host" | "user-agent" | "content-length" | "connection" | "referer" | "origin"
        ) {
            continue;
        }
        hdr_pairs.push((k.clone(), v.clone()));
    }
    hdr_pairs.push(("content-type".to_string(), "application/x-protobuf".to_string()));
    hdr_pairs.push(("accept".to_string(), "application/x-protobuf".to_string()));
    // 直接序列化成 JSON **对象**（而不是键值对数组）：数组字面量塞进 `JSON.parse(...)`
    // 会先被 toString 成 "accept,application/..." 再解析，报
    // `SyntaxError: Unexpected token 'a'`（实测踩过）。对象字面量没有这个问题。
    let hdr_map: serde_json::Map<String, Value> = hdr_pairs
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    let hdr_json = serde_json::to_string(&hdr_map).map_err(|e| e.to_string())?;
    // 页面里用 btoa 回传字节：分片拼接，避免大响应触发 apply 参数上限。
    let js = format!(
        "(async () => {{ \
         try {{ \
           const raw = atob({b64_lit}); \
           const arr = new Uint8Array(raw.length); \
           for (let i = 0; i < raw.length; i++) arr[i] = raw.charCodeAt(i); \
           const hdr = {hdr_json}; \
           const r = await fetch({url_lit}, {{ \
             method: 'POST', \
             headers: hdr, \
             credentials: 'include', \
             body: arr \
           }}); \
           const buf = await r.arrayBuffer(); \
           const bytes = new Uint8Array(buf); \
           let bin = ''; \
           const CH = 0x8000; \
           for (let i = 0; i < bytes.length; i += CH) {{ \
             bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CH)); \
           }} \
           return JSON.stringify({{ http_status: r.status, len: bytes.length, b64: btoa(bin) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
        }})()"
    );
    // 必须走 CORS 头注入路径：`imapi.douyin.com` 的 POST 响应不带
    // `Access-Control-Allow-Origin`，页面里直接 fetch 会 `TypeError: Failed to fetch`。
    let got = eval_with_cors_override(
        &ws,
        "https://imapi.douyin.com/*",
        "https://www.douyin.com",
        &js,
    )
    .await?;
    if got.status != 200 {
        return Err(format!("页面请求返回 HTTP {}", got.status));
    }
    Ok(got.body)
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

fn http_status(v: &Value) -> Option<u16> {
    v.get("http_status").and_then(|x| x.as_u64()).map(|n| n as u16)
}

fn body_str(v: &Value) -> String {
    v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// 取出回包 body，**空体直接判失败**。
///
/// ★ 2026-12-13 巡检：`history_write` / `page_post_json` 原来是「HTTP 200 就算成功」，
/// 空 body 会被包成 `{"raw":""}` 回 `Ok`。一个 200 + 0 字节的响应（中间层吞掉内容、
/// 页面首帧被中止、上游错误页）因此被上层当成「写成功了」。
/// 抽成函数是为了能在单测里锁住这条契约（不需要真的跑页面）。
fn require_non_empty_body(v: &Value) -> Result<String, String> {
    let text = body_str(v);
    if text.trim().is_empty() {
        return Err("页面请求返回 200 但响应体为空（未确认写入结果）".to_string());
    }
    Ok(text)
}

fn error_msg(v: &Value) -> String {
    v.get("error").and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// 统一解析：页面脚本本身出错 / HTTP 非 200 / body 里 status_code != 0 都算失败。
fn parse_result(v: &Value) -> Result<Value, String> {
    if let Some(err) = v.get("error") {
        return Err(err.as_str().unwrap_or("页面脚本异常").to_string());
    }
    let status = http_status(v).unwrap_or(0);
    if status != 200 {
        return Err(format!("页面请求返回 HTTP {status}"));
    }
    let body = body_str(v);
    if body.is_empty() {
        return Err("页面请求返回空 body".into());
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|_| body.clone())?;
    let status_code = parsed.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
    if status_code != 0 {
        let msg = parsed
            .get("status_msg")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        return Err(format!("status_code={status_code} {msg}").trim().to_string());
    }
    Ok(parsed)
}

/// 页面 fetch + 解析，**只对「冷启首帧空 body」重试**。
///
/// ★ 2026-12-09 实测：代理窗被空闲回收（300s）后，第一条写请求会拿到
/// `HTTP 200 + 空 body` —— 页面此时还在 interactive→complete 之间，fetch 被
/// 中止或 302 到空响应。紧接着同一请求再发一次就正常（`status_code:0`）。
/// 用户体验就是「第一次点没反应，再点一次才行」，而首帧失败还会让上层误判
/// 「风控/需要验证」。这里对这种**唯一的瞬时失败**重试 2 次（间隔 1.2s）；
/// 其它错误（HTTP 非 200、status_code≠0、脚本异常）一律不重试，避免把
/// 真正的风控响应重放成更多可疑请求。
///
/// 只用于**幂等**写操作（点赞/收藏/关注/不感兴趣/评论点赞）。发布评论这类
/// 不幂等的请求不要用它。
async fn page_fetch_parsed(url: &str, body: &str) -> Result<Value, String> {
    // ★★ 2026-12-09 关键修复：守卫要覆盖**整个重试循环**，而不是每次 `page_fetch`
    // 一个。原因：`page_fetch` 冷启/门禁可能耗时 20~40s，而 `LAST_USE` 只在每次
    // `page_fetch` **开头**刷新；当它回 Err 进入重试的 `sleep` 间隙时，`LAST_USE`
    // 已经老了 20~40s，远超 5s 空闲阈值 —— 此时若 INFLIGHT 也归零，回收线程会
    // 把刚热好的窗杀掉。实测形态：单次写请求内部连拉两个窗、日志两行「已回收」，
    // 最后回 `TypeError: Failed to fetch`（68.6s）。这里统一持锁到循环结束，
    // 让 `INFLIGHT ≥ 1` 贯穿整个请求（含重试间隙），回收线程全程跳过。
    let _loop_guard = InflightGuard::new();
    let mut last = String::new();
    let mut seeded = false;
    // 「缺少安全 SDK」的重试要单独计数：门禁内部本身已经等了 12.6s + 重新导航 20s，
    // 外层再乘 8 次会把一次请求拖成几分钟。给它 1 次机会就够。
    let mut sdk_retry = 0u32;
    for attempt in 0..8u32 {
        // ★ 2026-12-09：`page_fetch` 也可能因为导航中 eval 被打断而回
        // `CDP error: Execution context was destroyed`（冷启时 SDK 门禁的
        // 轮询/reload 就会触发导航）。这类错误是瞬态的，而本条路径只服务
        // **幂等**写操作，所以在这里一并重试；`comment_publish` 不走这里，
        // 仍保持单发、不重试。
        let raw = match page_fetch(url, body).await {
            Ok(v) => v,
            Err(err) => {
                if looks_logged_out(&err) && !seeded {
                    // 代理页未登录（独立 profile / 注入失败）→ 用主进程持有的
                    // CDP 把 config.cookie 灌进去再重试。
                    seeded = true;
                    if let Some(ws) = page_target_ws().await {
                        match seed_proxy_cookies(&ws).await {
                            Ok(n) => {
                                eprintln!("[page_proxy] 代理页未登录（{err}），已补种 {n} 条 Cookie 后重试");
                                last = err;
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                                continue;
                            }
                            Err(e) => eprintln!("[page_proxy] 补种 Cookie 失败: {e}"),
                        }
                    } else {
                        eprintln!("[page_proxy] 补种 Cookie 失败: 代理页不可用");
                    }
                    return Err(err);
                }
                // ★ 代理窗被回收（用完后 3s 就关）时 `page_fetch` 会直接回
                // 「动作代理不可用」。这不是错误，是「按需冷启」的正常入口：
                // ws_or_spawn 里的 ensure_action_proxy 若因并发/时序没成，这里
                // 再拉一次。
                if err.contains("动作代理不可用") && attempt < 2 {
                    eprintln!("[page_proxy] 代理窗不在（{err}），重新拉起后重试");
                    last = err;
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                if err.contains("缺少安全 SDK") || err.contains("非真实抖音页面") {
                    sdk_retry += 1;
                    if sdk_retry > 1 {
                        return Err(err);
                    }
                    eprintln!("[page_proxy] 代理页 SDK 仍未就绪，重新拉一个窗口再试");
                    // 这个窗已经加载失败，直接杀掉重建（比重试同一个坏页面快）。
                    let _ = crate::login_api::cancel_login_child();
                    if let Ok(ws) = ws_or_spawn().await {
                        last = err;
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        let _ = ws;
                        continue;
                    }
                    return Err(err);
                }
                if !is_transient_page_error(&err) {
                    return Err(err);
                }
                last = err;
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                continue;
            }
        };
        match parse_result(&raw) {
            Ok(parsed) => {
                if attempt > 0 {
                    eprintln!(
                        "[page_proxy] 代理窗冷启首帧失败，第 {} 次重试后成功",
                        attempt
                    );
                }
                return Ok(parsed);
            }
            Err(err) => {
                if looks_logged_out(&err) && !seeded {
                    seeded = true;
                    if let Some(ws) = page_target_ws().await {
                        match seed_proxy_cookies(&ws).await {
                            Ok(n) => {
                                eprintln!("[page_proxy] 代理页未登录（{err}），已补种 {n} 条 Cookie 后重试")
                            }
                            Err(e) => eprintln!("[page_proxy] 补种 Cookie 失败: {e}"),
                        }
                    }
                    last = err;
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    continue;
                }
                if !is_transient_page_error(&err) {
                    return Err(err);
                }
                last = err;
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            }
        }
    }
    Err(last)
}

/// 页面上下文 GET，**返回响应头**（`page_fetch_get` 只给 body，读不到
/// `x-tt-verify-passport-decision` 这类「要不要二次验证」的信号）。
///
/// 2026-12-07 新增。真实抖音前端取私信身份令牌的完整路径（逆向
/// `_dy_js/3191.7c5ff2c3.js` `getIdentitySecurityTokenRequest`）：
///   1. `GET /passport/safe/get_identity_security_token/?scene=web_im&auto_retry_req=0
///      &skip_verify=false&identity_token_force_get_tag=0`
///   2. 成功 → `{identity_security_token, device_id}` →
///      `identity_security_param = JSON.stringify({token})`
///   3. 失败且响应头有 `x-tt-verify-passport-decision` → `need_verify=1` → 弹验证
/// 所以这里必须把响应头一起带回来，否则调用方无法区分「没登录」「要验证」
/// 「被风控拒绝」。
pub async fn page_fetch_get_with_headers(url: &str) -> Result<Value, String> {
    // ★ 守卫先于 ws_or_spawn（见 page_fetch 注释）：冷启 20~40s 也要盖住，防止
    // 空闲回收线程把「窗在跑但还没用过」的窗杀掉。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    ensure_session(&ws).await;
    // ★ 2026-12-12：先确保页面真的在抖音文档上（`about:blank` 上 fetch 必失败）。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // ★ 2026-12-10：冷启时首页还在加载，页面内 fetch 会抛 `TypeError: Failed to fetch`
    // （读接口同样中招，实测私信读冷启第一条就失败）。等页面就绪再发。
    if !wait_page_ready(&ws, std::time::Duration::from_secs(50)).await {
        return Err("代理页加载未就绪（等待安全 SDK 超时），请稍后重试".to_string());
    }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    let js = format!(
        "(async () => {{ \
         try {{ \
           const r = await fetch({url_lit}, {{ \
             method: 'GET', \
             credentials: 'include', \
             headers: {{ 'accept': 'application/json, text/plain, */*' }}, \
             cache: 'no-store' \
           }}); \
           const t = await r.text(); \
           const h = {{}}; \
           r.headers.forEach(function(v, k) {{ h[k] = v; }}); \
           return JSON.stringify({{ http_status: r.status, headers: h, body: t.slice(0, 20000) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
       }})()",
        url_lit = url_lit
    );
    // ★★ 2026-12-10 关键修复：页面脚本抛 `TypeError: Failed to fetch` 时，原来
    // 这里**原样把 {error:...} 当成功返回**，于是 `identity_security_headers`
    // 读到 `http_status` 缺省 0、body 空，把「页面 fetch 被中断」误判成
    // `http_0` 这种没有语义的终态，直接放弃发送 —— 用户看到的是
    // 「无法获取私信身份令牌（http_0）」，重试一次反而能成功。
    //
    // 实测（冷启 20s 时首页还是 about:blank 的那一瞬间）：
    //   about:blank 上 fetch https://www.douyin.com/... ⇒ TypeError: Failed to fetch
    //   页面真正落到 douyin.com 后同一请求 ⇒ 200 / 16027 字节
    // 这是**纯瞬态**：`wait_page_ready` 的自测探测先过了，紧接着页面又发生一次
    // 软导航/重定向（passport 端点还会 302 到 passport.douyin.com，跨域后被
    // CORS 拦成 Failed to fetch）。GET 幂等，重发不会产生副作用，所以这里
    // 只对这类瞬态错误重跑，并把真正的失败原因原样抛给调用方。
    const ATTEMPTS: u32 = 3;
    let mut last = String::new();
    for attempt in 0..ATTEMPTS {
        let result = eval_in_page(&ws, &js).await;
        let parsed = match result {
            Ok(v) => {
                let text = v
                    .get("result")
                    .and_then(|x| x.get("value"))
                    .and_then(|x| x.as_str())
                    .ok_or_else(|| "CDP 未返回值".to_string())?;
                serde_json::from_str::<Value>(text)
                    .map_err(|e| format!("页面返回解析失败: {e}"))?
            }
            Err(e) => {
                if !is_transient_cdp_error(&e) || attempt + 1 >= ATTEMPTS {
                    return Err(e);
                }
                last = e;
                tokio::time::sleep(std::time::Duration::from_millis(500 + 500 * u64::from(attempt)))
                    .await;
                let _ = wait_page_ready(&ws, std::time::Duration::from_secs(40)).await;
                continue;
            }
        };
        let page_err = parsed
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let status = parsed.get("http_status").and_then(|v| v.as_u64()).unwrap_or(0);
        if !page_err.is_empty() || status == 0 {
            let why = if page_err.is_empty() {
                "页面请求没有拿到响应（http_status=0）".to_string()
            } else {
                page_err.clone()
            };
            let transient = is_transient_page_error(&why);
            if !transient || attempt + 1 >= ATTEMPTS {
                return Err(why);
            }
            eprintln!(
                "[page_proxy] 页面 GET 被中断（{why}），等页面就绪后重跑第 {} 次",
                attempt + 1
            );
            last = why;
            tokio::time::sleep(std::time::Duration::from_millis(600 + 600 * u64::from(attempt)))
                .await;
            let _ = wait_page_ready(&ws, std::time::Duration::from_secs(40)).await;
            continue;
        }
        return Ok(parsed);
    }
    Err(if last.is_empty() {
        "页面 GET 连续失败（重跑预算耗尽）".to_string()
    } else {
        last
    })
}

/// 页面上下文 GET 读接口（不强制 self 门禁；读接口不烧会话，且天然带页面指纹
/// 绕过 Argus 的「非真实页面上下文」判定 —— 与写接口同一载体，只是只读）。
///
/// 2026-11-22 新增：`/aweme/v1/web/mix/listcollection/`（带 sec_user_id）在页面
/// fetch 下返回 `status_code:0`；纯 HTTP（webSign）打同端点被 Argus 403。作者主页
/// 合集列表由此路线拉取。
pub async fn page_fetch_get(url: &str) -> Result<Value, String> {
    // 读接口同样走 ws_or_spawn（会冷启），守卫必须提前到 spawn 之前 —— 同 page_fetch。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    ensure_session(&ws).await;
    // ★ 2026-12-12：读接口同样得先落到抖音文档 —— 停在 `about:blank` 时连自测
    // 探测都会 `Failed to fetch`，等 50s 也等不到就绪。
    if let Err(msg) = ensure_page_on_douyin(&ws).await {
        return Err(msg);
    }
    // ★ 2026-12-10：冷启时页面还在加载，跨域 fetch 会抛 `TypeError: Failed to fetch`。
    // 读接口只等就绪、不重发，安全。
    if !wait_page_ready(&ws, std::time::Duration::from_secs(50)).await {
        return Err("代理页加载未就绪（等待安全 SDK 超时），请稍后重试".to_string());
    }
    let url_lit = serde_json::to_string(url).map_err(|e| e.to_string())?;
    // ★ 2026-11-22：body 原样传回会被 4 万字符截断（mix_infos 每个对象含 author 全量
    // 信息，几个对象就超限，JSON 被切断导致解析失败而误回退 HTTP）。所以在页面里
    // 先 JSON.parse + 精简 mix_infos 字段再传回。
    let js = format!(
        "(async () => {{ \
         try {{ \
           const r = await fetch({url_lit}, {{ \
             method: 'GET', \
             credentials: 'include', \
             headers: {{ 'accept': 'application/json' }} \
           }}); \
           const t = await r.text(); \
           try {{ \
             const j = JSON.parse(t); \
              if (j && typeof j.status_code !== 'undefined' && !Array.isArray(j.mix_infos)) {{ \
                return JSON.stringify({{ http_status: r.status, body: JSON.stringify(j) }}); \
              }} \
             if (j && Array.isArray(j.mix_infos)) {{ \
               j.mix_infos = j.mix_infos.map(function(m) {{ \
                 var cu = m.cover_url || m.cover; \
                 var cuu = (cu && cu.url_list && cu.url_list.length) ? cu.url_list[0] : ''; \
                 var au = m.author || {{}}; \
                 var at = (au.avatar_thumb || au.avatar_medium || au.avatar_larger || {{}}); \
                 var atu = (at.url_list && at.url_list.length) ? at.url_list[0] : ''; \
                 return {{ \
                   mix_id: m.mix_id || '', \
                   mix_name: m.mix_name || '', \
                   cover_url: cuu, \
                   desc: m.desc || '', \
                   statis: m.statis || m.statistics || {{}}, \
                   create_time: m.create_time || 0, \
                   update_time: m.update_time || 0, \
                   mix_type: m.mix_type || 0, \
                   author: {{ \
                     nickname: au.nickname || '', \
                     sec_uid: au.sec_uid || '', \
                     avatar_thumb: atu \
                   }} \
                 }}; \
               }}); \
               return JSON.stringify({{ http_status: r.status, body: JSON.stringify(j) }}); \
             }} \
           }} catch (e) {{}} \
           return JSON.stringify({{ http_status: r.status, body: t.slice(0, 200000) }}); \
         }} catch (e) {{ \
           return JSON.stringify({{ error: String(e) }}); \
         }} \
       }})()"
    );
    let result = eval_in_page(&ws, &js).await?;
    let text = result
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    serde_json::from_str(text).map_err(|e| format!("页面返回解析失败: {e}"))
}

/// ── 各写接口的 URL/body 构造 ────────────────────────────────

async fn query_url(path: &str) -> String {
    let fp = page_fingerprint().await;
    format!("{HJ_BASE}{path}?{}", base_query(fp.as_ref()))
}

fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 视频点赞 / 取消点赞。
pub async fn digg(aweme_id: &str, liked: bool) -> Result<Value, String> {
    let typ = if liked { "1" } else { "0" };
    let url = query_url("/aweme/v1/web/commit/item/digg/").await;
    let body = form_body(&[("aweme_id", aweme_id), ("item_type", "0"), ("type", typ)]);
    page_fetch_parsed(&url, &body)
        .await
        .map(|parsed| json!({ "success": true, "liked": liked, "aweme_id": aweme_id, "detail": parsed }))
}

/// 收藏 / 取消收藏。
///
/// ★ 2026-12-14：补上 `aweme_type`。参考实现 `SetSaved` 三个参数是
/// `action` / `aweme_id` / `aweme_type`（图文是 68），我们原来只发前两个。
/// 视频（type 0）不带也能成功，但图文收藏是 `type=68` 走的另一条分支，
/// 缺了它图文收藏会落到视频分支里。默认 0 保持老行为，不会把视频请求改坏。
pub async fn collect(aweme_id: &str, collected: bool, aweme_type: i64) -> Result<Value, String> {
    let action = if collected { "1" } else { "0" };
    let url = query_url("/aweme/v1/web/aweme/collect/").await;
    let aweme_type = aweme_type.to_string();
    let body = form_body(&[
        ("aweme_id", aweme_id),
        ("action", action),
        ("aweme_type", aweme_type.as_str()),
    ]);
    page_fetch_parsed(&url, &body)
        .await
        .map(|parsed| json!({ "success": true, "collected": collected, "aweme_id": aweme_id, "detail": parsed }))
}

/// 稍后再看：加入 / 移出。
///
/// 参考实现 `SetWatchLater`（`internal/dy/write.go:601`）走的是**辅助写域**
/// `www-hj.douyin.com` + **JSON body**，和点赞/收藏那族表单写不同：
///
/// | 方向 | 路径 | body |
/// |------|------|------|
/// | 加入 | `/aweme/v1/web/watchlater/upsert/`  | `{"item_to_playinfo":{"<id>":{"play_duration":0,"loop_status":0}},"action_type":1}` |
/// | 移出 | `/aweme/v1/web/watchlater/remove/`  | `{"remove_item_ids":["<id>"],"remove_type":0}` |
///
/// 所以这里不能用 `page_fetch_parsed`（它固定表单 content-type），
/// 改走 `page_fetch_typed` + `parse_result`。语义上「加入/移出」都是幂等
/// 写（同一条重复发结果一样），可以沿用 `page_fetch_parsed` 那套重试预算。
pub async fn watch_later_set(aweme_id: &str, on: bool) -> Result<Value, String> {
    let (path, body) = watch_later_request(aweme_id, on);
    let url = query_url(path).await;
    let parsed = page_fetch_typed_parsed(&url, &body, JSON_CONTENT_TYPE).await?;
    Ok(json!({
        "success": true,
        "in_watch_later": on,
        "aweme_id": aweme_id,
        "detail": parsed,
    }))
}

/// 稍后再看的「路径 + JSON body」构造，单独拆出来是为了能在单测里锁住形态
/// （不需要真的跑代理窗）。
fn watch_later_request(aweme_id: &str, on: bool) -> (&'static str, String) {
    if on {
        let body = json!({
            "item_to_playinfo": { aweme_id: { "play_duration": 0, "loop_status": 0 } },
            "action_type": 1,
        });
        ("/aweme/v1/web/watchlater/upsert/", body.to_string())
    } else {
        let body = json!({
            "remove_item_ids": [aweme_id],
            "remove_type": 0,
        });
        ("/aweme/v1/web/watchlater/remove/", body.to_string())
    }
}

/// 主动「推荐给朋友」/ 取消推荐（`familiar/recommend/submit|cancel`）。
///
/// 参考实现 `SetRecommended`（`internal/dy/write.go:513`）：表单 body
/// `item_id` / `type=2` / `source=0`，推荐时再加 `is_friend_recommend=0`；
/// 另外 query 上带 `app_name=douyin_web`（`base_query` 已有 `device_platform`，
/// 这里按参考实现补 `app_name`，避免两个不同 app 口径混用）。
pub async fn set_recommended(aweme_id: &str, on: bool) -> Result<Value, String> {
    let path = if on {
        "/aweme/v1/web/familiar/recommend/submit"
    } else {
        "/aweme/v1/web/familiar/recommend/cancel"
    };
    let url = format!("{}&app_name=douyin_web", query_url(path).await);
    let mut pairs: Vec<(&str, String)> = vec![
        ("item_id", aweme_id.to_string()),
        ("type", "2".to_string()),
        ("source", "0".to_string()),
    ];
    if on {
        pairs.push(("is_friend_recommend", "0".to_string()));
    }
    let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let body = form_body(&refs);
    let parsed = page_fetch_parsed(&url, &body).await?;
    Ok(json!({
        "success": true,
        "recommended": on,
        "aweme_id": aweme_id,
        "detail": parsed,
    }))
}

/// 撤回自己发的一条弹幕（`danmaku/delete_v2/`，`user_type=1` 表示「发弹幕的人」）。
///
/// ★ 参数全在 **query**、body 空：参考实现 `DeleteDanmaku`
/// （`internal/dy/write.go:905`）就是
/// `app_name=aweme&format=json&user_type=1&danmaku_id=...` 拼进 query 后
/// `post(path, q.Encode(), "", form)`。`format=json` 不可省 —— 不带的路径
/// 回的是 protobuf。
///
/// ⚠️ 这是**破坏性**接口（弹幕删了拿不回来）。本仓库的巡检纪律禁止拿它做
/// 探测：只允许用户在自己界面里点「撤回」时由前端显式调用，代码里所有验证
/// 都停在「请求形态」这一层（见 `danmaku_delete_query_string` 的单测）。
pub async fn danmaku_delete(danmaku_id: &str) -> Result<Value, String> {
    let url = format!(
        "{}&{}",
        query_url("/aweme/v1/web/danmaku/delete_v2/").await,
        danmaku_delete_query_string(danmaku_id)
    );
    // 参考实现是 `post(path, query, "", form)`：content-type 维持表单、body 空。
    // 重试预算与参考实现一致（`post` = tries 3），见 `page_fetch_typed_parsed`。
    let parsed = page_fetch_typed_parsed(&url, "", FORM_CONTENT_TYPE).await?;
    Ok(json!({ "success": true, "deleted_danmaku_id": danmaku_id, "detail": parsed }))
}

fn danmaku_delete_query_string(danmaku_id: &str) -> String {
    [
        ("app_name", "aweme"),
        ("format", "json"),
        ("user_type", "1"),
        ("danmaku_id", danmaku_id),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
    .collect::<Vec<_>>()
    .join("&")
}

/// 页面上下文写请求 + `parse_result` 语义（HTTP 非 200 / status_code≠0 报错），
/// 可指定 content-type。
///
/// 与 `page_fetch_parsed` 的区别只有 content-type / body 形态：
/// `watchlater/upsert` 这类接口只认 JSON body（表单版回 `status_code:5`），
/// `danmaku/delete_v2` 反过来只认表单（且 body 为空、参数全在 query）。
///
/// ★ 重试语义与 `page_fetch_parsed` 一致（冷启首帧空 body 才重试）：
/// 稍后再看的加/移幂等；撤弹幕虽然第二次会回「弹幕不存在」，但参考实现
/// `DeleteDanmaku` 走的也是 `post`（tries=3），这里对齐它的重试预算。
async fn page_fetch_typed_parsed(
    url: &str,
    body: &str,
    content_type: &str,
) -> Result<Value, String> {
    let _loop_guard = InflightGuard::new();
    let mut last = String::new();
    let mut seeded = false;
    for attempt in 0..4u32 {
        let raw = match page_fetch_typed(url, body, content_type).await {
            Ok(v) => v,
            Err(err) => {
                if looks_logged_out(&err) && !seeded {
                    seeded = true;
                    if let Some(ws) = page_target_ws().await {
                        if let Ok(n) = seed_proxy_cookies(&ws).await {
                            eprintln!("[page_proxy] 代理页未登录（{err}），已补种 {n} 条 Cookie 后重试");
                        }
                    }
                    last = err;
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    continue;
                }
                if !is_transient_page_error(&err) {
                    return Err(err);
                }
                last = err;
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                continue;
            }
        };
        match parse_result(&raw) {
            Ok(parsed) => {
                if attempt > 0 {
                    eprintln!("[page_proxy] 写请求冷启首帧失败，第 {attempt} 次重试后成功");
                }
                return Ok(parsed);
            }
            Err(err) => {
                if !is_transient_page_error(&err) {
                    return Err(err);
                }
                last = err;
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            }
        }
    }
    Err(last)
}

const JSON_CONTENT_TYPE: &str = "application/json";
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";

/// 新建收藏夹（`collects/maintain/` action=1）。
///
/// ★ 这个接口**不重试**：上游可能先建成功再丢响应，重发会多建一个同名收藏夹。
/// 参考实现把重试关掉（`tries=1`）就是为这个。所以这里用单发 `page_fetch`，
/// 只在「HTTP 200 + 可解析 JSON」这一层把错误挡掉，`status_code != 0` 原样交给
/// 上层解析（`collect_folders::created_folder` 负责给出可读原因）。
pub async fn collect_folder_create(name: &str, public: bool) -> Result<Value, String> {
    let url = query_url("/aweme/v1/web/collects/maintain/").await;
    let secret = if public { "0" } else { "1" };
    let body = form_body(&[("action", "1"), ("collects_name", name), ("secret", secret)]);
    let raw = page_fetch(&url, &body).await?;
    if let Some(err) = raw.get("error") {
        return Err(err.as_str().unwrap_or("页面脚本异常").to_string());
    }
    let status = http_status(&raw).unwrap_or(0);
    if status != 200 {
        return Err(format!("页面请求返回 HTTP {status}"));
    }
    let text = body_str(&raw);
    if text.is_empty() {
        return Err("页面请求返回空 body".into());
    }
    serde_json::from_str(&text).map_err(|_| text)
}

/// 把作品放进收藏夹（`collects/video/move/`）。
///
/// ★ `move_collects_list` 是**重复 query 键**，每个勾选项一条，装不进 `BTreeMap`，
/// 所以 query 手拼。语义照抄参考实现 `PutInCollectFolder`：每勾一个收藏夹发一次请求，
/// 但 `move_collects_list` 始终是整份勾选 —— 只发单个目标会把作品从其它收藏夹里挪走。
pub async fn collect_folder_move(
    aweme_id: &str,
    folder_id: &str,
    folder_name: &str,
    selection: &[String],
) -> Result<Value, String> {
    let base = query_url("/aweme/v1/web/collects/video/move/").await;
    let mut url = format!(
        "{base}&item_ids={}&item_type=2&to_collects_id={}&collects_name={}&update_collects_sort=true",
        urlencoding::encode(aweme_id),
        urlencoding::encode(folder_id),
        urlencoding::encode(folder_name),
    );
    for id in selection {
        url.push_str("&move_collects_list=");
        url.push_str(&urlencoding::encode(id));
    }
    page_fetch_parsed(&url, "").await
}

/// 关注 / 取消关注。
pub async fn follow(user_id: &str, follow: bool) -> Result<Value, String> {
    let typ = if follow { "1" } else { "0" };
    let url = query_url("/aweme/v1/web/commit/follow/user/").await;
    let body = form_body(&[
        ("user_id", user_id),
        ("sec_user_id", user_id),
        ("type", typ),
    ]);
    page_fetch_parsed(&url, &body)
        .await
        .map(|parsed| json!({ "success": true, "follow": follow, "user_id": user_id, "detail": parsed }))
}

/// 「不感兴趣」上报的请求形态：路径 + form body。
///
/// ★★ 2026-12-13 实测定论 —— 旧路径已下架，上报一直是 404。
///
/// 原来打的是 `/aweme/v1/web/commit/item/dislike/`，这条是照「digg 同族」猜的。
/// 现网（`route.manifest.1-0-9-7411.json` 的 208 个 async chunk，共 48MB bundle）
/// 里 `/aweme/v1/web/commit/item/digg`、`commit/follow/user`、`comment/publish`
/// 都在受保护清单里出现 7~10 次，**唯独 `commit/item/dislike` 一次都没有**；
/// 直连它回 `404 Unsupported path(Janus)`，页面内 fetch 回 `404`（同一窗口里
/// digg/collect/follow 都能走到业务层）。
///
/// 真实前端是 `_dy_js` 模块 833165 的 `w()`：
/// ```js
/// async function a(e){ let t=await v_("/aweme/v1/web/commit/dislike/item/",
///                          {...{aweme_id:e}, ...COMMON_SEARCH_PARAMS}, {aweme_id:e}); }
/// ```
/// 撤销走同模块的 `m()`：`/aweme/v1/web/dislike/dimension/update/`（body `block_type=2`）。
///
/// 同窗 A/B（同一代理页、同一 Cookie/SDK、只改 path/body）：
/// | 请求                                      | 结果                              |
/// |------------------------------------------|-----------------------------------|
/// | `commit/item/dislike/` + 旧三参数          | `404`（现网代码）                  |
/// | `commit/dislike/item/` + body `aweme_id`  | `status_code:0`，153ms / 188ms    |
/// 与 aweme_id 是否真实无关（服务端不校验），失败与否只取决于路径对不对。
fn dislike_request(aweme_id: &str) -> (&'static str, String) {
    (
        "/aweme/v1/web/commit/dislike/item/",
        form_body(&[("aweme_id", aweme_id)]),
    )
}

/// 「不感兴趣」上报（fire-and-forget 类，也走页面上下文避免烧会话）。
pub async fn dislike(aweme_id: &str) -> Result<Value, String> {
    let (path, body) = dislike_request(aweme_id);
    let url = query_url(path).await;
    page_fetch_parsed(&url, &body)
        .await
        .map(|parsed| json!({ "success": true, "aweme_id": aweme_id, "detail": parsed }))
}

/// 评论点赞 / 取消点赞。
///
/// ★ 2026-11-20 实测定论：参数必须在 **query** 里（cid/aweme_id/digg_type/channel_id/
/// app_name/item_type/level/enter_from/previous_page/type），body 留空；旧实现把
/// cid/comment_id/item_type/type/level 全塞 body → 恒 `status_code:5 参数不合法`。
/// digg_type/type: 1=点赞, 2=取消（参考实现 comment_actions.set_comment_liked 同款）。
pub async fn comment_digg(aweme_id: &str, comment_id: &str, liked: bool) -> Result<Value, String> {
    let typ = if liked { "1" } else { "2" };
    let url = format!(
        "{}&cid={}&aweme_id={}&digg_type={}&channel_id=0&app_name=aweme&item_type=0&level=1\
         &enter_from=discover&previous_page=discover&type={}",
        query_url("/aweme/v1/web/comment/digg/").await,
        urlencoding::encode(comment_id),
        urlencoding::encode(aweme_id),
        typ,
        typ,
    );
    let body = String::new();
    page_fetch_parsed(&url, &body)
        .await
        .map(|parsed| json!({ "success": true, "liked": liked, "comment_id": comment_id, "detail": parsed }))
}

/// 发布评论（含回复）。
pub async fn comment_publish(
    aweme_id: &str,
    text: &str,
    reply_id: &str,
    reply_to_reply_id: &str,
    mentions: &[crate::comment_mentions::PublishMention],
    image_pairs: &[(&str, String)],
) -> Result<Value, String> {
    // ★ 先 trim 再解析提及：`text_extra` 的偏移相对**发出去的那段文本**，
    // 前端草稿里可能带首尾空白/换行，直接拿原串算会整体偏几格。
    let text = text.trim();
    let resolved = crate::comment_mentions::resolve_mentions(text, mentions);
    let text_extra = crate::comment_mentions::encode_text_extra(&resolved);
    let url = query_url("/aweme/v1/web/comment/publish/").await;
    let mut pairs = vec![
        ("aweme_id", aweme_id),
        ("text", text),
        ("text_extra", text_extra.as_str()),
        // 参考实现（comment_publish.go）真实前端带的这两个计时字段。
        ("comment_send_celltime", "0"),
        ("comment_video_celltime", "0"),
    ];
    if !reply_id.is_empty() {
        pairs.push(("reply_id", reply_id));
        pairs.push((
            "reply_to_reply_id",
            if reply_to_reply_id.is_empty() {
                "0"
            } else {
                reply_to_reply_id
            },
        ));
    }
    // 配图：`image_uri_list` / `image_widths` / `image_heights` / `image_formats`
    // 四个参数必须**一起**带。参考实现还带 `paste_edit_method` 与
    // `one_level_comment_rank=-1` —— 缺了它们评论能发出去但图不显示。
    for (key, value) in image_pairs {
        pairs.push((key, value.as_str()));
    }
    if !image_pairs.is_empty() {
        pairs.push(("paste_edit_method", "non_paste"));
        pairs.push(("one_level_comment_rank", "-1"));
    }
    let body = form_body(&pairs);
    parse_result(&page_fetch(&url, &body).await?).map(|parsed| {
        json!({
            "success": true,
            "message": "评论已发布",
            // 上游有时不回 text_extra；本地按同样规则算一份，前端直接可渲染。
            "links": crate::comment_links::links_json(
                text,
                &crate::comment_mentions::extras_for_links(&resolved),
            ),
            "detail": parsed,
        })
    })
}

/// 发送弹幕。
///
/// ★ 2026-12-12 端点实测（用户报「为什么没有发弹幕的地方」）：
/// `/aweme/v1/web/danmaku/` 下 publish|send|create|add|submit 全部回
/// `status_msg:"url doesn't match"`（路由不存在），只有 **`post_v2`** 是真路由：
/// 纯 HTTP POST 回 `status_code:8 用户未登录`、GET 回 `url doesn't match`。
/// 也就是说它要的是「页面上下文的登录态 + webSign」，和评论/点赞同一条路径，
/// 所以这里走 `page_fetch`（页面内 fetch），不直连。
///
/// 参数以**真实前端**为准（`_dy_js/client-entry~399aacbc.33d618f0.js` 模块 12256
/// 的 `async function S(e)`）：
///
/// ```js
/// let {COMMON_SEARCH_PARAMS:c} = n(566538)||{};
/// async function S(e){ let {item_id:t="",offset_time:n=0,text:o="",user_id:s=""}=e,
///   f = await (0,l.v_)("/aweme/v1/web/danmaku/post_v2/",
///     (0,r._)((0,i._)({}, c), {item_id:t, offset_time:n, text:o, user_id:s,
///       enter_from:(0,u.vM)(), previous_page:(0,d.yW)()}));
/// ```
///
/// ★★★ 2026-12-13 决定性实测：**这些参数走 query string，body 是空的**。
///
/// 之前两版都把参数塞进 body（先表单、后 JSON），一直回 `status_code:5 参数不合法`。
/// 原因在 `v_()` 的签名（模块 599090）：`F(url, params, data, ...)` 里
/// **`params` 是 axios 的 `params`（挂在 URL 上）**，只有第三个参数 `data` 才进 body。
/// `S(e)` 只传了 `params`，没传 `data` —— 所以真实请求是「URL 带一串参数 + 空 body」。
///
/// 同一个代理窗里做的 A/B（Cookie/SDK/六头全同，只改形态）：
///
/// | 形态                                  | 服务端响应 |
/// |---------------------------------------|-----------|
/// | JSON body（上一版实现）                | `status_code:5 参数不合法` |
/// | 参数全在 query + 空 body（真实前端）   | `status_code:0, danmaku_id:7718481139979387685` |
///
/// `COMMON_SEARCH_PARAMS = {device_platform:"webapp", aid:6383, channel:"channel_pc_web"}`
/// 确实要带，但同样在 query（`base_query` 已经含这三个字段）。
///
/// `offset_time` 单位**毫秒**（前端传 `currentTime*1000`）。
pub async fn danmaku_publish(aweme_id: &str, text: &str, offset_time: i64) -> Result<Value, String> {
    let user_id = {
        let cfg = crate::config::Config::load();
        crate::im::current_uid_of(&cfg)
    };
    let url = danmaku_post_url(aweme_id, text, offset_time, &user_id).await;
    // body 必须为空字符串：见上面 v_() 的说明。
    let parsed = parse_result(&page_fetch(&url, "").await?)?;
    // `post_v2` 回的是 `{status_code:0, danmaku_id:..., log_pb:...}`。没有 danmaku_id
    // 也放行（不同版本字段有差异），但 status_code 必须为 0 才算发出去了。
    Ok(json!({ "success": true, "message": "弹幕已发送", "detail": parsed }))
}

/// 拼 `post_v2` 的完整 URL：`base_query` 在前，弹幕业务参数追加在后（全部 query）。
fn danmaku_query_string(aweme_id: &str, text: &str, offset_time: i64, user_id: &str) -> String {
    [
        ("item_id", aweme_id.to_string()),
        ("offset_time", offset_time.max(0).to_string()),
        ("text", text.to_string()),
        ("user_id", user_id.to_string()),
        // ★ 2026-12-14：这两项原来是空串。与参考项目 `internal/dy/write.go`
        // （`SendDanmaku`，`enter_from=video_detail&previous_page=video_detail`）
        // 比对后改为 `video_detail` —— 抖音页面自己发弹幕时带的也是这两个值。
        ("enter_from", "video_detail".to_string()),
        ("previous_page", "video_detail".to_string()),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
    .collect::<Vec<_>>()
    .join("&")
}

async fn danmaku_post_url(
    aweme_id: &str,
    text: &str,
    offset_time: i64,
    user_id: &str,
) -> String {
    let base = query_url("/aweme/v1/web/danmaku/post_v2/").await;
    format!("{base}&{}", danmaku_query_string(aweme_id, text, offset_time, user_id))
}

// ─────────────────────── 直播间页面上下文（live.douyin.com）───────────────────────
//
// 直播评论与送礼和 www 那一族写操作**不是同一个源**：
//   · 请求必须由 `https://live.douyin.com/<web_rid>` 这个页面自己发出（同源），
//     服务端才认；换 www 页面发就是跨子域 + 跨站，必被 Argus 挡；
//   · `window.bdms`（直播间页面的埋点/签名对象）只在那个源上存在，参考项目的
//     `live_comment.go` / `live_gifts.go` 都把它当成「页面真的起来了」的判据。
//
// 所以这里复用**同一个**代理窗，只是把它临时导航到直播间页面。窗口不额外常驻：
// 用完给一个短租约（`LIVE_LEASE`），租约内 www 侧请求会把它导航回首页并清租约。

/// 确保代理页当前文档是 `https://live.douyin.com/<web_rid>`。
///
/// 与 `ensure_page_on_douyin` 的差别只有目标和判据：这里要求 `origin` 精确等于
/// `https://live.douyin.com`、`pathname` 精确等于 `/<web_rid>`、`readyState=complete`。
///
/// ★ 判据里**不强制** `window.bdms`：参考项目只在「送礼」那一步校验它
/// （`live_gifts.go` 的 send 分支），读礼物目录时只看 `document.readyState`。
/// 把它写进入场条件会让「目录能读、送礼不能」这种半就绪状态整个不可用，
/// 所以 bdms 检查留在调用方的 JS 里，谁需要谁检查。
async fn ensure_page_on_live_room(ws_url: &str, web_rid: &str) -> Result<(), String> {
    const NAV_BUDGET_MS: u64 = 30_000;
    let want_path = format!("/{web_rid}");
    // 直播间页面是几百 KB 的重页面，比 www 首页慢；预算给到 30s。
    let probe = "(() => { \
        let o = '', p = '', rs = '', b = false; \
        try { o = String(location.origin); } catch (e) {} \
        try { p = String(location.pathname); } catch (e) {} \
        try { rs = String(document.readyState); } catch (e) {} \
        try { b = typeof window.bdms === 'object' && window.bdms !== null; } catch (e) {} \
        return JSON.stringify({ o: o, p: p, rs: rs, b: b }); \
    })()";
    let mut navigated = false;
    let mut last = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(NAV_BUDGET_MS);
    loop {
        let mut ready = false;
        if let Ok(v) = eval_in_page(ws_url, probe).await {
            if let Some(txt) = v
                .get("result")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
            {
                if let Ok(p) = serde_json::from_str::<Value>(txt) {
                    let origin = p.get("o").and_then(|x| x.as_str()).unwrap_or("");
                    let path = p.get("p").and_then(|x| x.as_str()).unwrap_or("");
                    let state = p.get("rs").and_then(|x| x.as_str()).unwrap_or("");
                    let bdms = p.get("b").and_then(|x| x.as_bool()).unwrap_or(false);
                    last = format!("{origin}{path} ready={state} bdms={bdms}");
                    ready = origin == "https://live.douyin.com"
                        && path == want_path
                        && state == "complete";
                }
            }
        }
        if ready {
            return Ok(());
        }
        if !navigated {
            eprintln!("[page_proxy] 代理页不在直播间上，导航到 live.douyin.com/{web_rid}");
            let _ = cdp_call(
                ws_url,
                "Page.navigate",
                json!({ "url": format!("https://live.douyin.com/{web_rid}") }),
            )
            .await;
            navigated = true;
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "代理页没能进到直播间页面（当前 {last}）。直播间可能已下播，或者页面脚本没起来；\
                 稍后重试一次"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
}

/// 在**直播间页面上下文**里执行一段 JS，返回页面 `JSON.stringify` 出来的对象。
///
/// `body_js` 是 async 箭头函数的函数体，自己负责 `return`。这样调用方能像参考项目
/// 那样把「参数解构 + 前置校验 + 请求」写成一段连续代码，不用在这里拼字符串。
pub async fn live_page_eval(web_rid: &str, body_js: &str) -> Result<Value, String> {
    let web_rid = web_rid.trim();
    if web_rid.is_empty() {
        return Err("缺少 web_rid（先用 /api/live_room 拿到）".to_string());
    }
    // 守卫先于 ws_or_spawn：这条路径同样会冷启，冷启期间不能被空闲回收打断。
    let _inflight = InflightGuard::new();
    let ws = match ws_or_spawn().await {
        Ok(w) => w,
        Err(e) => return Err(e),
    };
    ensure_session(&ws).await;
    ensure_page_on_live_room(&ws, web_rid).await?;
    let expression = format!("(async () => {{ {body_js} }})()");
    let value = eval_in_page(&ws, &expression).await?;
    let text = value
        .get("result")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CDP 未返回值".to_string())?;
    let parsed: Value =
        serde_json::from_str(text).map_err(|e| format!("页面返回解析失败: {e}（原文 {text:.120}）"))?;
    // 页面侧回 `{error}` 就是「请求没送出去 / 页面没准备好」，不是网络层错误，
    // 原样往上抛让路由层决定文案。
    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    // 这条路径确实用了代理窗，续一次直播租约（续租约在**成功 eval 之后**才做，
    // 失败时不要把一个坏页面锁住）。
    mark_live_use();
    Ok(parsed)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 回归锁：门禁只认 `profile/self` 的 `status_code == 0` 且 `user` 非空。
    ///
    /// 2026-12-09 重测确认的事实（`_probe/p9_queryuser.py`）：
    /// `query/user` 只认 `ttwid`+`odin_tt` 设备对，**不含 sessionid 也照样返回
    /// user_uid**。所以「`query/user` 有 uid」不能作为「会话有效」的证据，
    /// 曾经用它做回落判据导致「登录了却点不了赞」的假阳性。
    ///
    /// 这条测试锁死：任何 `status_code != 0` 或 `user` 缺失的情况都必须拒绝，
    /// 不许再加任何「设备级端点」的旁路。
    #[test]
    fn gate_rejects_when_profile_self_says_not_logged_in() {
        // 会话失效（实测真值）
        let probe = json!({"st": 8, "has_user": false, "status_msg": "用户未登录"});
        assert!(gate_verdict(8, false, &probe).is_err());

        // 即便调用方误传 has_user，只要 status_code 非 0 也必须拒绝
        assert!(gate_verdict(8, true, &probe).is_err());

        // 设备 Cookie 齐全、query/user 能回 uid 的场合，取值依然是 8 —— 必须拒绝
        assert!(gate_verdict(8, false, &json!({"st": 8, "status_msg": "用户未登录"})).is_err());
    }

    #[test]
    fn gate_rejects_when_user_object_missing() {
        // status_code 为 0 但没有 user 对象：不是有效登录态
        let probe = json!({"st": 0, "has_user": false, "status_msg": ""});
        assert!(gate_verdict(0, false, &probe).is_err());
    }

    #[test]
    fn gate_accepts_only_full_success() {
        let probe = json!({"st": 0, "has_user": true, "status_msg": ""});
        assert!(gate_verdict(0, true, &probe).is_ok());
    }

    /// HTTP 200 + 空 body 必须判失败，不能当成「写成功了」。
    ///
    /// 回归锁（2026-12-13）：`history_write` / `page_post_json` 原来是
    /// 「HTTP 200 就 Ok」，空 body 也会被包成 `{"raw":""}` 往上回。
    #[test]
    fn empty_page_body_is_not_success() {
        // 真正的空体：字段缺失 / 空串 / 只有空白。
        assert!(require_non_empty_body(&json!({})).is_err());
        assert!(require_non_empty_body(&json!({ "body": "" })).is_err());
        assert!(require_non_empty_body(&json!({ "body": "  \n\t " })).is_err());
        // 非空就照常返回原文（后面按 status_code 判定）。
        assert_eq!(
            require_non_empty_body(&json!({ "body": "{\"status_code\":0}" })).unwrap(),
            "{\"status_code\":0}"
        );
    }

    #[test]
    fn gate_detail_message_includes_server_text() {
        let probe = json!({"st": 8, "has_user": false, "status_msg": "用户未登录"});
        let msg = gate_verdict(8, false, &probe).unwrap_err();
        assert!(msg.contains("8"), "应带 status_code：{msg}");
        assert!(msg.contains("用户未登录"), "应带服务端原文：{msg}");
    }

    #[test]
    fn gate_detail_message_survives_missing_status_msg() {
        let msg = gate_verdict(-1, false, &json!({})).unwrap_err();
        assert!(msg.contains("-1"), "应带 status_code：{msg}");
        assert!(msg.contains("null"), "应说明 user 缺失：{msg}");
    }

    /// 回归锁：发弹幕的请求形态必须和真实前端一致 —— **参数在 query，body 为空**。
    ///
    /// 前端原函数（`_dy_js/client-entry~399aacbc.33d618f0.js` 模块 12256）：
    /// ```js
    /// async function S(e){let{item_id:t="",offset_time:n=0,text:o="",user_id:s=""}=e,
    ///  f=await (0,l.v_)("/aweme/v1/web/danmaku/post_v2/", (0,r._)((0,i._)({},c),
    ///  {item_id:t, offset_time:n,text:o,user_id:s,enter_from:...,previous_page:...}))}
    /// ```
    /// `v_` 的签名是 `F(url, params, data, ...)`（模块 599090）：**第二个参数进
    /// URL query，第三个 `data` 才进 body**，而 `S(e)` 只传了第二个。所以真实请求是
    /// 「query 一串参数 + 空 body」。
    ///
    /// 2026-12-13 同窗 A/B 实测（Cookie/SDK/六头相同，只改形态）：
    /// - 参数放 JSON body → `status_code:5 参数不合法`
    /// - 参数放 query + 空 body → `status_code:0, danmaku_id:...`
    #[test]
    fn danmaku_publish_params_go_in_query_not_body() {
        let qs = danmaku_query_string("7710874095159708962", "测试 弹幕&1", 3000, "1091189360050631");
        assert!(qs.contains("item_id=7710874095159708962"), "{qs}");
        assert!(qs.contains("offset_time=3000"), "{qs}");
        // 中文与空格必须百分号编码，且 `&` 不能原样穿出去把参数截断。
        assert!(qs.contains("text=%E6%B5%8B%E8%AF%95%20%E5%BC%B9%E5%B9%95%261"), "{qs}");
        assert!(qs.contains("user_id=1091189360050631"), "{qs}");
        assert!(qs.contains("enter_from=video_detail&previous_page=video_detail"), "{qs}");
        // 负数偏移要夹到 0，别把 -1 发给服务端。
        let neg = danmaku_query_string("1", "x", -5, "");
        assert!(neg.contains("offset_time=0"), "{neg}");
        // 真实前端不带这些字段：`aweme_id`/`danmaku_type`/`text_extra` 是照读接口猜的。
        for bad in ["aweme_id=", "danmaku_type=", "text_extra="] {
            assert!(!qs.contains(bad), "不应再发 {bad}：{qs}");
        }
    }

    /// 回归锁：「不感兴趣」必须打**现网存在的路径**，且不要再发旧的三参数。
    ///
    /// 2026-12-13 实测（见 `dislike_request` 注释）：旧路径
    /// `/aweme/v1/web/commit/item/dislike/` 在 48MB 站点 bundle 里 0 命中，
    /// 直连与页面内都是 `404`，功能一直是死的；真实路径是
    /// `/aweme/v1/web/commit/dislike/item/`，body 只带 `aweme_id`。
    #[test]
    fn dislike_hits_live_path_with_single_param() {
        let (path, body) = dislike_request("7712737964660477224");
        assert_eq!(path, "/aweme/v1/web/commit/dislike/item/");
        assert_eq!(body, "aweme_id=7712737964660477224");
        // 旧路径/旧参数一旦回潮，就又会 404。
        assert!(!path.contains("commit/item/dislike"));
        for bad in ["item_type=", "type="] {
            assert!(!body.contains(bad), "不应再发 {bad}：{body}");
        }
    }

    /// 回归锁：「稍后再看」必须按参考实现 `SetWatchLater` 的形态发 ——
    /// 加入是 `upsert` + JSON body `item_to_playinfo`，移出是 `remove` + `remove_item_ids`。
    ///
    /// 这两条都不能退化成表单（表单版会被服务端回 `status_code:5 参数不合法`），
    /// 也不能把加入/移出的 body 写反（写反的后果是「点了加入，稍后再看里没有」）。
    #[test]
    fn watch_later_request_matches_reference_shape() {
        let (path, body) = watch_later_request("7710874095159708962", true);
        assert_eq!(path, "/aweme/v1/web/watchlater/upsert/");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["action_type"], 1);
        assert_eq!(
            v["item_to_playinfo"]["7710874095159708962"]["play_duration"],
            0
        );
        assert_eq!(v["item_to_playinfo"]["7710874095159708962"]["loop_status"], 0);

        let (path, body) = watch_later_request("7710874095159708962", false);
        assert_eq!(path, "/aweme/v1/web/watchlater/remove/");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["remove_item_ids"][0], "7710874095159708962");
        assert_eq!(v["remove_type"], 0);
        // 加入的分支不能带 remove_*，移出的不能带 item_to_playinfo。
        assert!(v.get("item_to_playinfo").is_none());
    }

    /// 回归锁：撤回弹幕的参数全在 **query**，且必须带 `format=json` 与 `user_type=1`。
    ///
    /// 参考实现 `DeleteDanmaku`：`app_name=aweme&format=json&user_type=1&danmaku_id=...`
    /// 拼进 query、body 为空。漏掉 `format=json` 时同路径回 protobuf，
    /// `parse_result` 会把它当成解析失败。
    #[test]
    fn danmaku_delete_query_has_required_fields() {
        let qs = danmaku_delete_query_string("7718481139979387685");
        assert!(qs.contains("app_name=aweme"), "{qs}");
        assert!(qs.contains("format=json"), "{qs}");
        assert!(qs.contains("user_type=1"), "{qs}");
        assert!(qs.contains("danmaku_id=7718481139979387685"), "{qs}");
        // 特殊字符不能把参数截断。
        let odd = danmaku_delete_query_string("a&b=c");
        assert!(odd.contains("danmaku_id=a%26b%3Dc"), "{odd}");
    }

    /// 回归锁：播放计数的 query 必须与参考实现 `Watched` 第二步逐项一致。
    ///
    /// `aweme_type`（图文 68）/`item_id`/`play_delta=1`/`source=0`，全在 query、body 空。
    /// 少 `play_delta` 就不算一次播放；`aweme_type` 错会把图文当视频记。
    #[test]
    fn play_stats_query_matches_reference_shape() {
        let qs = play_stats_query("7718773850490743409", 68);
        assert!(qs.contains("aweme_type=68"), "{qs}");
        assert!(qs.contains("item_id=7718773850490743409"), "{qs}");
        assert!(qs.contains("play_delta=1"), "{qs}");
        assert!(qs.contains("source=0"), "{qs}");
        // 视频默认 0 也要显式带出来（省略会被服务端当缺参）。
        assert!(play_stats_query("1", 0).contains("aweme_type=0"));
        // 特殊字符不能把参数截断成另一条 id。
        assert!(play_stats_query("a&b=c", 0).contains("item_id=a%26b%3Dc"));
    }

    /// 回归锁：代理页必须同时具备 `securitySDK.cryptoSDK` 与 Argus 才算可写。
    ///
    /// 实测取值（`_probe/q10_probe_sdk.py` / `q11_home_sdk.py`）：
    /// - `robots.txt` 停放页：`sdk=false argus=false ctype=text/plain` → 必须拒绝
    /// - 真实首页加载完成：`sdk=true argus=true ctype=text/html` → 放行
    #[test]
    fn proxy_page_signs_rejects_parked_text_page() {
        let parked = json!({
            "has_sdk": false, "has_argus": false,
            "href": "https://www.douyin.com/robots.txt",
            "ready": "complete", "ctype": "text/plain"
        });
        let (href, detail) = proxy_page_signs(&parked).unwrap_err();
        assert_eq!(href, "https://www.douyin.com/robots.txt");
        assert!(detail.contains("sdk=false"), "应带 sdk 状态：{detail}");
        assert!(detail.contains("text/plain"), "应带 contentType：{detail}");
    }

    #[test]
    fn proxy_page_signs_accepts_real_homepage() {
        let home = json!({
            "has_sdk": true, "has_argus": true,
            "href": "https://www.douyin.com/jingxuan",
            "ready": "complete", "ctype": "text/html"
        });
        assert!(proxy_page_signs(&home).is_ok());
    }

    /// 只有一半能力也不行：`securitySDK` 在但 Argus 不在，页面内 fetch 不会被补
    /// `a_bogus`，写请求仍会被 `403 Blocked by ArgusSecurityPlugin` 拒掉。
    #[test]
    fn proxy_page_signs_requires_both_sdk_and_argus() {
        let half = json!({
            "has_sdk": true, "has_argus": false,
            "href": "https://www.douyin.com/", "ready": "complete", "ctype": "text/html"
        });
        assert!(proxy_page_signs(&half).is_err());

        let half2 = json!({
            "has_sdk": false, "has_argus": true,
            "href": "https://www.douyin.com/", "ready": "loading", "ctype": "text/html"
        });
        assert!(proxy_page_signs(&half2).is_err());
    }

    /// 回归锁：CDP 等待回包超时**不得**被判成瞬态。
    ///
    /// 2026-12-13 实测：`Runtime.evaluate` 的 `params.timeout` 只管同步求值，
    /// `awaitPromise:true` 时完全不管 —— 给一个永不 settle 的 Promise，75 秒一个
    /// 字节都不回。旧实现 `while let Some(frame) = ws.next().await` 于是永久挂起：
    /// `/api/user_videos` 带合法 sec_uid 重试 180/240/300/380/420/600/700s 全超时，
    /// 期间没有任何日志，而同一时段其它读接口都正常（不是全局锁）。
    ///
    /// 超时后如果又把它算成「瞬态」重发，非幂等的写请求就可能重复提交（发一条私信
    /// 变成两条），所以这里必须是终态。
    #[test]
    fn cdp_reply_timeout_is_not_transient() {
        let msg = format!(
            "CDP 等待回包超时（{}s，Runtime.evaluate）",
            CDP_EVAL_TIMEOUT.as_secs()
        );
        assert!(
            !is_transient_cdp_error(&msg),
            "超时必须按终态处理，不能被写请求重试逻辑重发"
        );
        assert!(!is_transient_page_error(&msg));
        // 真正的导航类错误仍然要重试（别把这道闸门做死）。
        assert!(is_transient_cdp_error("CDP error: Execution context was destroyed."));
        assert!(is_transient_cdp_error("CDP 连接提前关闭"));
    }

    /// 超时预算必须落在「正常请求够用、用户等不了」之间。
    #[test]
    fn cdp_eval_timeout_is_bounded() {
        assert!(CDP_EVAL_TIMEOUT.as_secs() >= 15);
        assert!(CDP_EVAL_TIMEOUT.as_secs() <= 60);
    }

    /// 回归锁：直播页租约必须是**有限、非零**的短租约。
    ///
    /// 三个方向的错都会真出事：
    ///   · 0 → 每发一条直播评论后就立刻回收代理窗，连发 3 条 = 3 次 20~30s 冷启；
    ///   · 过长（比如 10 分钟）→ 用户发完评论回去刷视频，点赞被导航打断一次还算小事，
    ///     但「用完即关」这条用户约束就废了，代理窗会长期占着 300~400MB；
    ///   · 无限 → 一旦进了直播页就再也回不到 www，点赞/私信全部失效。
    #[test]
    fn live_lease_is_short_and_finite() {
        assert!(!LIVE_LEASE.is_zero());
        assert!(LIVE_LEASE.as_secs() >= 10);
        assert!(LIVE_LEASE.as_secs() <= 60);
        // 默认值必须短于聊天租约：直播页比首页贵，但用户停留更短。
        assert!(LIVE_LEASE < IM_LEASE);
    }

    /// 回归锁：`live_page_eval` 的空 web_rid 必须在**冷启之前**拒绝。
    ///
    /// 空 web_rid 会拼出 `https://live.douyin.com/`（首页），导航过去也过不了
    /// 「pathname == '/'+web_rid」的判据，白等 30s 才报错；而且会把代理窗留在
    /// 直播首页。前端 `GiftPanel` 在 `roomId` 为空时直接不渲染，但路由是可以被
    /// 直接调的，所以后端必须自己挡。
    #[test]
    fn live_page_eval_rejects_blank_web_rid() {
        // 这条路径不发网络请求，也不需要 tokio runtime（空串在开头的 if 就返回）。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(live_page_eval("   ", "return '{}';"))
            .expect_err("空 web_rid 必须报错");
        assert!(err.contains("web_rid"), "错误文案要指向入参：{err}");
    }
}
