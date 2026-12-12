//! 抖音登录窗口（独立子进程）。
//!
//! 为什么单独一个进程：wry 的 `WebView` 不是 `Send`，而主线程被主窗口的 tao 事件循环占着。
//! 用 `better-douyin-rs.exe --login --port <port>` 起一个只跑登录窗口的进程，登录完成后
//! 把 Cookie 通过 `POST /api/cookie/browser_login/status_sync` 回传给主进程，然后自己退出。
//!
//! 登录页里注入 `assets/login_probe.js`（移植自 Python 版 `inject_relation_signer_probe`）：
//! 抖音的 `dy_relation_signer`（私信发送/历史必需的 ECDSA 签名参数）只能在浏览器上下文里由
//! `window.securitySDK.cryptoSDK` 生成，HTTP 请求拿不到。
//!
//! 注意：**不能用 `webview.cookies_for_url()`**。wry 的实现是同步等待 WebView2 的异步回调，
//! 而回调要在主线程派发 —— 在主线程里调用会直接死锁。这里改用非阻塞的
//! `evaluate_script_with_callback` 读 `document.cookie`（探针也是写 `document.cookie`，同源可见）。

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use tao::{
    dpi::LogicalSize,
    event::Event,
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

/// 登录页初始化脚本：生成并写入 `dy_relation_signer` / `dy_current_user_profile` Cookie。
const LOGIN_PROBE_JS: &str = include_str!("assets/login_probe.js");
/// 登录窗口打开后自动点开「登录」弹层，否则用户看到的只有精选信息流，找不到登录入口。
const LOGIN_AUTOCLICK_JS: &str = include_str!("assets/login_autoclick.js");

const LOGIN_URL: &str = "https://www.douyin.com/";

/// 动作代理窗的首屏地址。
///
/// ★★★ 2026-12-09 纠偏：**必须加载真实页面，不能用 `robots.txt` 停放。**
///
/// 2026-11-29 为了省内存把首屏换成了 `https://www.douyin.com/robots.txt`
/// （纯文本，372MB vs 首页 SPA 1130MB）。当时的前提是「代理窗只负责在页面上下文里
/// fetch，不需要 SDK」——这个前提是**错的**，实测把代理窗整条链路打残了：
///
/// ```text
/// 在 9233 代理窗里 Runtime.evaluate（_probe/q10_probe_sdk.py）：
///   location.href      = https://www.douyin.com/robots.txt
///   document.contentType = "text/plain"
///   window.securitySDK.cryptoSDK = false   ← 私信/关系签名全靠它
///   window.byted_acrawler        = false   ← a_bogus 由它注入
///   window.SSR_RENDER_DATA       = undefined
/// ```
///
/// 由此产生三个连锁故障：
///  1. `login_probe.js` 的 `syncLoop` 永远拿不到 `cryptoSDK` → `dy_relation_signer`
///     一次都写不出来（登录窗日志实测 `signer=false` 无限循环）→ 写请求只能拿旧
///     签名，或被 `status_sync` 的「同批」校验挡在门外。
///  2. 页面内的 `fetch` 不再被 Argus SDK 劫持补 `a_bogus` —— `page_fetch` 只加
///     `Content-Type` 与 CSRF 令牌，签名本来指望页面自己加。没有 SDK 就是裸请求，
///     服务端回 `403 Blocked by ArgusSecurityPlugin`。
///  3. 没有 `SSR_RENDER_DATA` → `myUid()` 为空 → signer 即使拿到也因缺 uid 不写。
///
/// 现在改回首页。内存代价由「空闲回收」兜住：`PROXY_IDLE_TIMEOUT=300s`，
/// 只有真正在写操作时才常驻，冷启 7~8 秒（见 `page_proxy` 的回收注释）。
/// 正确性优先于内存：代理窗存在的**唯一目的**就是带着页面上下文与签名能力发写请求，
/// 一个没有 SDK 的停放页等于把它变成纯 HTTP 裸请求 —— 那正是它要避免的形态。
///
/// 必须留在 `www.douyin.com` 域内（`favicon.ico` 会 302 跳到 CDN 域，
/// 那会让 `page_target_ws` 找不到 target，代理链路断掉）。
const ACTION_PROXY_URL: &str = "https://www.douyin.com/";

/// 当前是动作代理窗吗（`BD_LOGIN_ACTION_PROXY=1`）。
fn action_proxy_mode() -> bool {
    std::env::var("BD_LOGIN_ACTION_PROXY").ok().as_deref() == Some("1")
}
const POLL_INTERVAL: Duration = Duration::from_millis(1_500);

/// 登录窗口模式：由主进程用 `--login --port N` 拉起。
pub fn login_mode_requested() -> bool {
    std::env::args().any(|a| a == "--login")
}

/// 验证窗口模式：由主进程用 `--verify --url <target> --port N` 拉起。
///
/// 抖音的滑块验证只能在真实浏览器上下文里完成（`verify_data` 之类的挑战参数由前端
/// 安全 SDK 现场生成），所以收藏/喜欢等接口一旦返回 `need_verify`，就必须给用户一个
/// 能真正拖动滑块的窗口，完成后把新 Cookie 回传主进程。
pub fn verify_mode_requested() -> bool {
    std::env::args().any(|a| a == "--verify")
}

/// 验证窗口要打开的网址（缺省抖音首页）。
pub fn verify_target_url() -> String {
    arg_value("--url").unwrap_or_else(|| LOGIN_URL.to_string())
}

/// 验证窗口超时（缺省 30 分钟，用户可能要慢慢拖滑块）。
pub fn verify_timeout() -> u64 {
    arg_value("--timeout")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1800)
}

/// 验证窗口的 WebView2 数据目录：必须与主窗口、登录窗口都分开。
fn verify_data_dir() -> std::path::PathBuf {
    let dir = crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("verify_webview_data");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn arg_value(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next();
        }
        if let Some(rest) = arg.strip_prefix(&format!("{name}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

fn login_data_dir() -> std::path::PathBuf {
    // 必须与主窗口的 webview2_data 分开，否则同一 user data folder 会被 WebView2 拒绝。
    let dir = crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("login_webview_data");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 已登录标记：sessionid / sessionid_ss / sid_guard / uid_tt，或 passport_auth_status=1。
fn has_login_cookie(cookie_header: &str) -> bool {
    let pairs = parse_cookie_header(cookie_header);
    let passport = pairs
        .iter()
        .find(|(k, _)| k == "passport_auth_status")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    if passport == "1" {
        return true;
    }
    ["sessionid", "sessionid_ss", "sid_guard", "uid_tt"]
        .iter()
        .any(|key| pairs.iter().any(|(k, v)| k == key && !v.is_empty()))
}

fn parse_cookie_header(header: &str) -> Vec<(String, String)> {
    header
        .split(';')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), v.trim().to_string()))
        })
        .collect()
}

/// 这些 Cookie 代表「某个账号的登录态」，登录窗口里必须剔除：
///
/// 登录窗口的职责是「让用户重新登录」。如果把上次那份已经失效的 sessionid 灌进去，
/// 页面一加载 `document.cookie` 里就有登录标记，探针第 0 次轮询就判定「已登录」并把这份
/// **失效** Cookie 回传主进程；主进程校验失败后窗口自己关掉 —— 用户看到的现象就是
/// 「点了登录，窗口一闪就没了，一直登不进去」。
const LOGIN_SCOPED_COOKIES: [&str; 8] = [
    "sessionid",
    "sessionid_ss",
    "sid_guard",
    "sid_tt",
    "uid_tt",
    "uid_tt_ss",
    "passport_auth_status",
    "passport_auth_status_ss",
];

fn is_login_scoped_cookie(name: &str) -> bool {
    LOGIN_SCOPED_COOKIES.contains(&name)
        || name.starts_with("dy_relation_signer")
        || name == "dy_current_user_profile"
        // ★ 2026-12-09：批次票（bd_ticket_guard_* / bd-web-sign-* / _bd_ticket_crypt_*）
        //   和 sessionid 一样是「这一批会话的产物」。`skip_login` 模式下绝不能从旧配置
        //   灌进登录窗 —— 新 sessionid 配旧票，服务端判重放并当场作废会话。
        || crate::login_api::is_auth_ticket_cookie(name)
}

/// 把已有 Cookie 灌进窗口。
///
/// `skip_login` 为真时剔除账号级 Cookie，只保留 `ttwid` / `msToken` / `UIFID` 这类设备
/// Cookie —— 它们是「不用重新做人机验证」的关键，但不会让页面误以为已经登录。
fn cookie_seed_script(cookie: &str, skip_login: bool) -> String {
    if cookie.trim().is_empty() {
        return String::new();
    }
    let filtered;
    let raw: &str = if skip_login {
        filtered = cookie
            .split(';')
            .map(|item| item.trim())
            .filter(|item| !item.is_empty())
            .filter(|item| match item.split_once('=') {
                Some((name, _)) => !is_login_scoped_cookie(name.trim()),
                None => false,
            })
            .collect::<Vec<_>>()
            .join("; ");
        filtered.as_str()
    } else {
        cookie
    };
    if raw.trim().is_empty() {
        return String::new();
    }
    let literal = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"
(() => {{
  const raw = {literal};
  if (!raw) return;
  try {{
    if (sessionStorage.getItem('__bd_cookie_seeded') === '1') return;
    sessionStorage.setItem('__bd_cookie_seeded', '1');
  }} catch (error) {{}}
  raw.split(';').map((item) => item.trim()).filter(Boolean).forEach((item) => {{
    try {{ document.cookie = `${{item}}; domain=.douyin.com; path=/`; }} catch (error) {{}}
    try {{ document.cookie = `${{item}}; path=/`; }} catch (error) {{}}
  }});
}})();
"#
    )
}

/// 通过 WebView2 的 `CookieManager.GetCookies` 异步读取全部 Cookie，结果经 channel 送回。
///
/// 为什么必须走这条路：`sessionid` / `sessionid_ss` / `sid_guard` 都是 **HttpOnly**，
/// `document.cookie` 永远读不到它们，于是「登录成功」在探针眼里恒等于「还没登录」——
/// 窗口不自关、Cookie 不回传、用户信息不更新，全是这一个原因。
///
/// 为什么不用 `webview.cookies()` / `cookies_for_url()`：wry 的实现内部用
/// `webview2_com::wait_with_pump` 同步等回调，而回调要在主线程派发 —— 在事件循环里
/// 调用就是死锁（见文件头注释）。这里自己发 `GetCookies`，立刻返回，回调把拼好的
/// Cookie 头塞进 channel，由事件循环的下一次 tick 取走。
#[cfg(target_os = "windows")]
/// 每 400ms 往事件循环投一个 `LoginEvent::Tick`，把可能已经进入等待状态的
/// 消息泵叫醒，从而让 `NewEvents` 里的 Cookie 轮询持续运行。
///
/// 没有这个线程时，登录窗/验证窗被遮挡后事件循环会静默停摆：日志里只剩一行
/// `poll #0`，之后不再有任何 `poll #N` 或 `cookie len=`，用户完成登录也不会回传。
/// 线程随进程结束自动退出（`send_event` 返回 Err 时 break）。
fn spawn_keepawake(proxy: EventLoopProxy<LoginEvent>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(400));
        if proxy.send_event(LoginEvent::Tick).is_err() {
            break;
        }
    });
}

fn spawn_cookie_read(webview: &wry::WebView, tx: std::sync::mpsc::Sender<String>) {
    use webview2_com::GetCookiesCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    unsafe {
        let core = webview.webview();
        let v2 = match core.cast::<ICoreWebView2_2>() {
            Ok(v2) => v2,
            Err(err) => {
                eprintln!("[login] ICoreWebView2_2 unavailable: {err}");
                let _ = tx.send(String::new());
                return;
            }
        };
        let manager = match v2.CookieManager() {
            Ok(manager) => manager,
            Err(err) => {
                eprintln!("[login] CookieManager unavailable: {err}");
                let _ = tx.send(String::new());
                return;
            }
        };
        let handler = GetCookiesCompletedHandler::create(Box::new(move |error_code, cookies| {
            let header = match (error_code, cookies) {
                (Ok(()), Some(list)) => cookie_list_to_header(&list),
                (Err(err), _) => {
                    eprintln!("[login] GetCookies callback error: {err}");
                    String::new()
                }
                _ => String::new(),
            };
            let _ = tx.send(header);
            Ok(())
        }));
        // uri 传 null = 取该 profile 下的全部 Cookie（登录 profile 只服务 douyin.com）。
        if let Err(err) = manager.GetCookies(windows::core::PCWSTR::null(), &handler) {
            eprintln!("[login] GetCookies call failed: {err}");
        }
    }
}

/// 把 `ICoreWebView2CookieList` 拼成 `name=value; name=value` 的请求头形式。
#[cfg(target_os = "windows")]
fn cookie_list_to_header(
    list: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2CookieList,
) -> String {
    use windows::core::PWSTR;

    let mut count = 0u32;
    if unsafe { list.Count(&mut count) }.is_err() {
        return String::new();
    }
    let mut parts = Vec::with_capacity(count as usize);
    for index in 0..count {
        unsafe {
            let Ok(cookie) = list.GetValueAtIndex(index) else {
                continue;
            };
            let mut raw_name = PWSTR::null();
            let mut raw_value = PWSTR::null();
            if cookie.Name(&mut raw_name).is_err() || cookie.Value(&mut raw_value).is_err() {
                continue;
            }
            let name = webview2_com::take_pwstr(raw_name);
            let value = webview2_com::take_pwstr(raw_value);
            if name.is_empty() {
                continue;
            }
            parts.push(format!("{name}={value}"));
        }
    }
    parts.join("; ")
}

/// 非 Windows 平台（本应用只发 Windows 版，这里仅为编译通过）：
/// 退回流式读 `document.cookie`，拿不到 HttpOnly，但保证代码能编。
#[cfg(not(target_os = "windows"))]
fn spawn_cookie_read(_webview: &wry::WebView, tx: std::sync::mpsc::Sender<String>) {
    let _ = tx.send(String::new());
}

/// 用 WebView2 的 `CookieManager` 把整份 Cookie 写进窗口所属 profile。
///
/// 为什么必须走这条路：验证窗用独立 `verify_webview_data` profile，页面从零开始；
/// 而登录态全在 **HttpOnly** Cookie 里（`sessionid` / `sid_guard` / `sessionid_ss`…），
/// `document.cookie` 永远写不进去（`cookie_seed_script` 只能注入设备类 Cookie）。
/// 没有登录态，抖音不会下发滑块 —— 验证窗「没有任何可验证的东西」，用户看到的
/// 就是「不管刚才是否登录过，这个窗口里都是未登录」。
///
/// `ICoreWebView2CookieManager::CreateCookie` + `AddOrUpdateCookie` 是同步 COM 调用，
/// 必须在 `builder.build()` 之后调用（此时 Controller 已初始化），且要赶在页面
/// 后续请求之前；这里统一按 `.douyin.com` 域 + `/` 路径写入（父域 cookie 对
/// `www.douyin.com` 同样可见），HttpOnly 与普通 cookie 一视同仁。
#[cfg(target_os = "windows")]
fn inject_cookies_via_manager(webview: &wry::WebView, cookie: &str) -> u32 {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    if cookie.trim().is_empty() {
        return 0;
    }
    let mut written = 0u32;
    unsafe {
        let core = match webview.webview().cast::<ICoreWebView2_2>() {
            Ok(v2) => v2,
            Err(err) => {
                eprintln!("[verify] CookieManager 不可用（无法注入登录态）: {err}");
                return 0;
            }
        };
        let manager = match core.CookieManager() {
            Ok(manager) => manager,
            Err(err) => {
                eprintln!("[verify] CookieManager 不可用: {err}");
                return 0;
            }
        };
        let domain = windows::core::HSTRING::from(".douyin.com");
        let path = windows::core::HSTRING::from("/");
        for item in cookie.split(';') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let Some((name, value)) = item.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() {
                continue;
            }
            // ★ 2026-12-06：认证票类 Cookie 不能从旧配置灌进登录窗。
            // 灌进去的就是上一批会话的票（实测 create_time 2026-11-29），新会话一
            // 配旧票发出去，服务端判重放并作废会话 —— 表现为「登录后两分钟就未登录」。
            if crate::login_api::is_auth_ticket_cookie(name) {
                continue;
            }
            // ★ 2026-12-09：`dy_relation_signer` / `dy_current_user_profile` 是**上一批
            //   会话的产物**，跨批续传只会造成「Cookie 票 ≠ signer 票」的错配（本轮线上
            //   实测 Cookie `hash.kNCHh+jj…` vs signer `hash.nSuETzD…`，pubkey 还是
            //   验证窗那个 profile 的）。登录窗 entries 里一旦带着这份旧 signer，
            //   status_sync 拿它跟本批 Cookie 票比对必然「不同批」→ signer 被清掉 →
            //   写操作（点赞/收藏）全 403。新 signer 由页面内探针（login_probe.js）
            //   在本窗口的页面上下文里重新产出，不需要从老 Cookie 里继承。
            if name == "dy_relation_signer" || name == "dy_current_user_profile" {
                continue;
            }
            let name_w = windows::core::HSTRING::from(name);
            let value_w = windows::core::HSTRING::from(value);
            let Ok(c) = manager.CreateCookie(
                windows::core::PCWSTR(name_w.as_ptr()),
                windows::core::PCWSTR(value_w.as_ptr()),
                windows::core::PCWSTR(domain.as_ptr()),
                windows::core::PCWSTR(path.as_ptr()),
            ) else {
                continue;
            };
            let Ok(()) = manager.AddOrUpdateCookie(&c) else {
                continue;
            };
            written += 1;
        }
        if written > 0 {
            eprintln!("[verify] 已注入 {written} 条 Cookie（含 HttpOnly 登录态）");
        }
    }
    written
}

/// 登录子进程内部事件：后台线程通知主线程「可以退了」。
#[derive(Debug, Clone)]
pub enum LoginEvent {
    /// 已把 Cookie / signer 回传主进程，窗口可以关闭。
    Done,
    /// 登录成功且处于动作代理模式：把窗口隐藏（进程继续常驻，页面仍是
    /// douyin.com 上下文，写操作代理不断）。用户看到的体验 =「登录完窗口自动消失」。
    HideProxy,
    /// 定时「提醒」事件：由后台线程每 400ms 投递一次，仅用来把事件循环叫醒。
    ///
    /// 为什么需要它：`Event::NewEvents` 在 tao 0.34 里并不是「永远每轮都来」——
    /// 登录窗被别的窗口盖住、或 WebView2 子窗口让消息泵进入等待状态时，
    /// 事件循环会长时间不再派发任何事件，`NewEvents` 里的 Cookie 轮询就停摆
    /// （实测日志只有一行 `poll #0`，此后 10 分钟什么都没有，用户登录成功也
    /// 永远回传不了）。`EventLoopProxy::send_event` 会往窗口消息队列投一条消息，
    /// 能把循环强制叫醒，于是轮询重新开始跑。
    Tick,
}

/// 后台线程回传 Cookie 的状态，避免在主线程里做阻塞 HTTP。
struct Shared {
    posting: AtomicBool,
    posted_login: AtomicBool,
    signer_saved: AtomicBool,
    /// 上一次已经回传过的 Cookie 头。只有真的变了才再回传 —— 否则用户在窗口里慢慢登录时，
    /// 每 1.5 秒都会拿同一份（已失效的）Cookie 去打一次 verify，既浪费也容易触发风控。
    last_posted: Mutex<Option<String>>,
    /// ★ 2026-12-10：`HideProxy` 只准发一次。
    ///
    /// 实测（`_run_err.log`）：一个代理进程里 `post accepted=true` 与
    /// `隐藏代理窗口` 各出现 **73 次**，`accepted=false` 为 0。原因是
    /// `handle_cookie_header` 的放行条件是「还没 posted_login **且** signer 已就绪」——
    /// 而本账号 `dy_relation_signer` 迟迟不到位（日志 `signer=false`），于是每轮轮询
    /// 只要 Cookie 头变了（msToken/ttwid 之类在页面活动时会刷新）就再回传一次，
    /// 每次 `accepted=true` 都重发 `HideProxy`，而 `HideProxy` 处理里有一句
    /// `location.replace('https://www.douyin.com/')` —— **每发一次就整页重载一次**。
    /// 这就是「冷启期页面每 7~8 秒换一个 `performance.timeOrigin`」的真凶：
    /// 页面刚稳定下来就又被自己踩着重载，写请求必然撞上 `Failed to fetch`。
    hidden_once: AtomicBool,
}

/// 清掉登录专用 profile 里持久化的 Cookie 数据库。
///
/// 为什么非要在磁盘层面删：待登录的那份 Cookie 是**旧的、已失效的**，而
/// `sessionid` / `sid_guard` 都是 HttpOnly —— JS 既读不到也删不掉（用 `document.cookie`
/// 设同名过期项只会造出一个新的普通 Cookie，HttpOnly 那个照样发给服务器）。
/// 结果就是每次打开登录窗口，页面一加载就带着失效登录态：探针以为已登录 → 立刻回传
/// → 主进程校验失败 → 窗口自关。用户永远等不到登录界面。
///
/// `login_webview_data` 是登录窗口独占的 profile，删掉它的 Cookies 不影响主窗口；
/// 设备类 Cookie（ttwid / msToken / UIFID）随后由 `cookie_seed_script` 从 config 重新灌回去。
fn reset_login_profile_cookies() {
    let dir = login_data_dir();
    let network = dir.join("EBWebView").join("Default").join("Network");
    let names = ["Cookies", "Cookies-journal", "Cookies-wal", "Cookies-shm"];
    // ★ 2026-12-09：WebView2 进程刚被 kill 时，Cookie DB 的文件句柄还没释放，
    //   `remove_file` 会以 ERROR_SHARING_VIOLATION 失败。旧实现用 `let _ =` 吞掉错误，
    //   于是「清空 profile」实际上没清 —— 上一次会话（哪怕是已失效的）留在了窗口里：
    //   页面显示已登录、verify 每 1.5s 回「登录已失效」、而 sessionid 是 HttpOnly
    //   （autoclick 读不到 → 判定未登录）→ 弹层关了又开，就是用户报的
    //   「登录页一直刷新」。现在重试到文件真的消失（最多 ~15s），失败也打日志。
    for attempt in 0..60 {
        let mut busy: Option<String> = None;
        for name in names {
            let path = network.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => busy = Some(format!("{name}: {err}")),
            }
        }
        if busy.is_none() {
            if attempt > 0 {
                eprintln!(
                    "[login] 已清空登录 profile 的 Cookie DB（第 {} 次重试后成功）",
                    attempt + 1
                );
            }
            return;
        }
        if attempt == 0 {
            eprintln!("[login] Cookie DB 仍被占用，等待 WebView2 释放句柄…（{busy:?}）");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    eprintln!("[login] 警告：Cookie DB 15s 内仍被占用，旧登录态可能残留在登录窗里");
}

/// 跑登录窗口，阻塞到登录完成 / 取消 / 超时。
pub fn run_login_window(port: u16, timeout_secs: u64) -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<LoginEvent>::with_user_event().build();
    let proxy: EventLoopProxy<LoginEvent> = event_loop.create_proxy();
    spawn_keepawake(proxy.clone());

    // 窗口必须够宽：抖音桌面版导航栏里的「登录」入口在 x≈648~700 处，
    // 之前开 560px 宽时该按钮整块落在视口外（innerWidth=560），
    // 导致自动点击与可信鼠标点击都打不中，用户也看不到登录入口。
    // ★ 2026-11-29 修「账号登录页显示 robots.txt」：
    // 动作代理窗的首屏是 `ACTION_PROXY_URL = https://www.douyin.com/robots.txt`
    //（纯文本页，只为了极低内存停放）。上一轮加了这个停放页却忘了它是个**可见窗口** ——
    // 于是用户点「登录」时看到的就是一屏 robots.txt 规则文本。
    // 代理窗从头到尾不该被人看见（它只是页面上下文载体），所以直接建成隐藏窗口；
    // 扫码登录窗（非代理模式）必须可见。
    let is_action_proxy = action_proxy_mode();
    let mut window_builder = WindowBuilder::new()
        .with_title("登录抖音（完成后自动关闭）")
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(1024.0, 640.0));
    if is_action_proxy {
        window_builder = window_builder.with_visible(false);
    }
    let window = window_builder
        .build(&event_loop)
        .expect("create login window");
    // ★ 2026-12-06：与主窗同一根因 —— LogicalSize(1280x820) 在 DPR 1.25 下是物理
    //   1600x1025，超过本机屏幕 1536x864，窗口右侧/底部（含扫码区）被裁到屏幕外，
    //   用户表现为「登录窗口打不开」。代理窗是隐藏窗，不需要也不该被挪动。
    if !is_action_proxy {
        crate::shell::fit_window_to_monitor(&window);
    }

    // ★ 2026-11-20：BD_LOGIN_NO_SEED=1 时不再把 config 里旧的（可能已死的）Cookie
    // 种进窗口 —— 拿死会话 seed 会让窗口页面显示「已登录」，用户以为不用扫码，
    // watcher 永远等不到新会话（第七轮实测：窗口 logged_in=true 持续 50 分钟、
    // dy_relation_signer 为空、config 不动）。干净窗口直接展示扫码页。
    let existing_cookie = if std::env::var("BD_LOGIN_NO_SEED").ok().as_deref() == Some("1") {
        String::new()
    } else {
        crate::config::Config::load().cookie
    };
    let seed = cookie_seed_script(&existing_cookie, true);

    // 顺序很重要：先把上次留下的登录态从磁盘抹掉，再 new WebContext，否则 WebView2 会把
    // 旧 Cookie 数据库读进内存，之后删文件也不影响本次会话。
    // 调试用：BD_LOGIN_KEEP_COOKIES=1 时保留 profile 里的 Cookie，便于不扫码复测回传链路。
    if std::env::var("BD_LOGIN_KEEP_COOKIES").ok().as_deref() != Some("1") {
        reset_login_profile_cookies();
    }

    let mut web_context = wry::WebContext::new(Some(login_data_dir()));
    // 代理窗首屏直接上轻量同源页（省 750MB，见 ACTION_PROXY_URL 注释）；扫码登录窗仍走首页。
    let start_url = if action_proxy_mode() {
        ACTION_PROXY_URL
    } else {
        LOGIN_URL
    };
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(start_url)
        .with_devtools(cfg!(debug_assertions))
        .with_initialization_script(LOGIN_PROBE_JS)
        .with_initialization_script(LOGIN_AUTOCLICK_JS)
        .with_initialization_script(crate::shell::AUDIO_GUARD_JS)
        .with_initialization_script(seed)
        .with_new_window_req_handler(|_url, _features| wry::NewWindowResponse::Deny);
    // 调试用：BD_LOGIN_DEBUG_PORT=9224 时给登录窗口开 CDP，方便外部检查页面状态。
    if let Ok(port) = std::env::var("BD_LOGIN_DEBUG_PORT") {
        if port.parse::<u16>().is_ok() {
            #[cfg(target_os = "windows")]
            {
                use wry::WebViewBuilderExtWindows;
                builder = builder.with_additional_browser_args(&format!(
                    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port={port}"
                ));
            }
        }
    }
    let webview = builder.build(&window)?;
    eprintln!("[login] window ready: {start_url} (timeout {timeout_secs}s, report port {port})");

    // ★ 2026-11-20：动作代理常驻模式下，必须把主会话 Cookie（含 HttpOnly 的
    // sessionid 家族）用 CookieManager 写进窗口 profile —— `cookie_seed_script` 用
    // `document.cookie` 只能写设备类 Cookie，写不了 HttpOnly；没有它页面上下文永远
    // 是未登录（实测 action_via_page 回 status_code=8）。验证窗早就是这么干的（见
    // run_verify_window），登录窗补上同一套。NO_SEED 模式 existing_cookie 为空，
    // 注入 0 条，对扫码流程无影响。
    // ★ 2026-12-09：返回值必须打日志。此前写 0 条也静默通过，导致「代理窗页面
    // 永远未登录、所有写请求 Failed to fetch」完全无迹可查。代理窗（action proxy）
    // 依赖它才能以登录态发写请求，注入失败至少要在日志里留痕。
    #[cfg(target_os = "windows")]
    if !existing_cookie.trim().is_empty() {
        let written = inject_cookies_via_manager(&webview, &existing_cookie);
        if written == 0 {
            eprintln!("[login] CookieManager 注入 0 条（页面将处于未登录，写请求会失败）");
        } else if action_proxy_mode() {
            eprintln!("[login] 动作代理窗已注入 {written} 条 Cookie");
        }
    }

    let status_url = format!("http://127.0.0.1:{port}/api/cookie/browser_login/status_sync");
    let shared = Arc::new(Shared {
        posting: AtomicBool::new(false),
        posted_login: AtomicBool::new(false),
        signer_saved: AtomicBool::new(false),
        last_posted: Mutex::new(None),
        hidden_once: AtomicBool::new(false),
    });

    // ★ 2026-11-20：动作代理常驻模式（--login BD_LOGIN_ACTION_PROXY=1）。
    // 该窗口登录成功后不关窗，长期挂 douyin.com 页面供写操作代理；若还按 timeout
    // 超时自关，页面代理就断了。这里在函数开头取一次，事件循环闭包内不再重复访问 env。
    let action_proxy = std::env::var("BD_LOGIN_ACTION_PROXY").ok().as_deref() == Some("1");

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(30));
    let mut next_poll = Instant::now();
    let mut poll_count = 0u32;
    // CookieManager 的异步回调送回这里；事件循环每 tick 非阻塞取一次。
    let (cookie_tx, cookie_rx) = std::sync::mpsc::channel::<String>();
    // 上一次 GetCookies 还没回来就不再发，避免回调堆积。
    let mut cookie_read_inflight = false;
    // 上一次发起 GetCookies 的时刻。用于 watchdog：WebView2 的 GetCookies 回调偶尔
    // 永远不回来（实测页面停在 /jingxuan 满载时出现过一次，此后 inflight 永远为 true，
    // 轮询彻底停摆，日志只有一行 `poll #0`），必须超时后强制复位，否则「登录成功也
    // 永远不回传」会重现。
    let mut cookie_read_started: Option<Instant> = None;
    const COOKIE_READ_TIMEOUT: Duration = Duration::from_secs(6);
    // ★ 2026-12-09：登录态被主进程接受后，要告诉页面里的自动点击脚本「别再动了」。
    //   详见 `login_autoclick.js` 的 `loggedIn()`：它读 `document.cookie` 里的
    //   `sessionid`，而抖音的登录态全是 HttpOnly（JS 永远读不到）→ 判定恒为「未登录」
    //   → 关掉弹层又重开、把页面剥了又恢复，用户看到的就是「登录页一直刷新」。
    //   这里在主进程确认 accepted 后注入一个标记，脚本看到就彻底停手。
    let mut login_done_set = false;

    event_loop.run(move |event, _, control_flow| {
        // ★ 2026-11-22：改 WaitUntil + 1.5s 超时，不再无脑 Poll。
        //   Poll（无超时）让事件循环在没有任何消息时也持续空转，实测代理窗在主线程
        //   上烧满整整 1 核（cpu=98.4，页面 JS 本身完全空闲）。以前担心 WaitUntil
        //   「触发一次后不再唤醒」—— 那是在无超时 Wait 下踩的坑（login.rs 注释 2026-11-15）；
        //   WaitUntil 带超时（shell.rs 同款用法）每 1.5s 必被 `NewEvents` 驱动一次，
        //   轮询不会停摆，代价是事件循环真正休眠到超时才醒。
        *control_flow = ControlFlow::WaitUntil(next_poll);
        match event {
            Event::WindowEvent {
                event: tao::event::WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            // 动作代理模式下登录成功后隐藏窗口（进程继续当代理，不关）。
            Event::UserEvent(LoginEvent::HideProxy) => {
                eprintln!("[login] 隐藏代理窗口（登录成功，进程保持常驻）");
                #[cfg(target_os = "windows")]
                {
                    window.set_visible(false);
                    // ★ 2026-11-21：窗口隐藏后立即让页面安静下来 —— 停止播放 / 静音 /
                    // 隐藏所有媒体元素（CPU 归因 [ba9f8684 报告]：视频合成占播放成本
                    // 74~76%，暂停+隐藏后整机可降到 0.3~0.7 核心%）。页面 DOM 与 Cookie
                    // 原样保留，动作代理（CDP 9233 页面内 fetch）不受影响。
                    let quiet_js = r#"
(() => {
  const quiet = () => {
    document.querySelectorAll('video,audio').forEach((m) => { try { m.pause(); m.muted = true; } catch (_) {} });
  };
  quiet();
  try {
    const s = document.createElement('style');
    s.textContent = 'video{visibility:hidden!important}';
    document.head.appendChild(s);
  } catch (_) {}
  window.setInterval(quiet, 2000);
})();
"#;
                    let _ = webview.evaluate_script(quiet_js);

                    // ★ 2026-11-29：把代理窗从重量级 SPA（`/chat`，实测 renderer 444MB）
                    // 挪到轻量同源页。省内存的根因就是 SPA 的 renderer 进程体积 ——
                    // 主进程只在这页里 `fetch`，完全不依赖 SPA 的 DOM/全局对象。
                    //
                    // 实测（_probe_light_pages.py / _probe_park_light.py）：停在
                    // `https://www.douyin.com/robots.txt` 之后，页面内 fetch 打
                    // `/aweme/v1/web/...` 仍是 `Origin: https://www.douyin.com` + 登录
                    // Cookie，`msg_read_switch` 回 `status_code:5 参数不合法`（=请求到达、
                    // 登录态被接受），`/api/pin_friend`（protobuf 921 帧）与
                    // `/api/history/write` 均 `success:true`。代理链路不回归。
                    //
                    // 整窗实测：代理 profile 884.7MB → 433.1MB（renderer 444.5→70.0），
                    // 且 GPU/浏览器进程继续保留，写操作无需冷启动（对比关窗再拉起要 8~12s）。
                    // ★ 2026-12-10：只在**真的需要挪**的时候才导航。`location.replace`
                    //   即使目标就是当前 URL 也会触发一次完整重载（实测 73 次隐藏 →
                    //   73 次换 `performance.timeOrigin`）。代理窗首屏本来就是
                    //   `ACTION_PROXY_URL`，登录成功后这一步通常是多余的重载，而它恰好
                    //   发生在冷启写请求进行中 → `TypeError: Failed to fetch`。
                    let park_js = format!(
                        "try {{ \
                           const want = '{ACTION_PROXY_URL}'; \
                           const now = String(location.href).split('#')[0]; \
                           if (now !== want) {{ location.replace(want); }} \
                         }} catch (_) {{}}"
                    );
                    let _ = webview.evaluate_script(&park_js);
                }
            }
            Event::UserEvent(LoginEvent::Done) => *control_flow = ControlFlow::Exit,
            // ★ 必须是 `NewEvents`，不是 `MainEventsCleared`。
            //
            // 踩过的坑（两个窗口都中招，2026-11-15）：tao 0.34 的 Windows 实现里
            // `MainEventsCleared` 只在 runner 状态机进入 HandlingRedrawEvents 时才派发；
            // 窗口里挂了 WebView2 子窗口之后，消息泵经常一轮都走不到那个状态 ——
            // 实测登录窗开了 5 分钟，stderr 里除了 "window ready" 一行 `[login] poll #N`
            // 都没有，也就是**一次 Cookie 都没读、一次都没回传**。用户看到的就是
            // 「登录成功后状态丢失 / 登录了还是未登录」。
            // `NewEvents` 每轮迭代都来（Poll 模式下持续驱动），所以轮询放这里。
            // shell.rs 早就因为同一个问题把遮挡检测从 MainEventsCleared 挪到了 NewEvents。
            Event::NewEvents(_) | Event::UserEvent(LoginEvent::Tick) => {
                let now = Instant::now();
                // 动作代理常驻模式：登录成功后（signer 已就绪）不再受超时限制，窗口一直挂。
                if now >= deadline && !shared.signer_saved.load(Ordering::Relaxed) && !action_proxy {
                    *control_flow = ControlFlow::Exit;
                    return;
                }

                // 主进程已接受登录态：通知页面里的 autoclick 脚本收手，别再关弹层/重开。
                // 页面导航会换 document，`window.__dyLoginDone` 会丢，所以只要已登录就
                // 每次 tick 重设一遍（evaluate_script 很便宜）；日志只打一次。
                if shared.posted_login.load(Ordering::Relaxed) {
                    let _ = webview.evaluate_script(
                        "try { window.__dyLoginDone = true; } catch (_) {}",
                    );
                    if !login_done_set {
                        login_done_set = true;
                        eprintln!("[login] 已置 window.__dyLoginDone（页面脚本停止重开登录弹层）");
                    }
                }

                // 异步 Cookie 读取的结果每 tick 先取一次（不受 1.5s 轮询间隔限制），
                // 这样登录一完成就能立刻回传、立刻关窗，而不必等到下一个轮询点。
                match cookie_rx.try_recv() {
                    Ok(header) => {
                        cookie_read_inflight = false;
                        cookie_read_started = None;
                        handle_cookie_header(header, &shared, &proxy, &status_url);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                }

                // watchdog：回调一直不回就强制复位 inflight，否则轮询永久停摆。
                if let Some(started) = cookie_read_started {
                    if now.duration_since(started) >= COOKIE_READ_TIMEOUT {
                        eprintln!("[login] GetCookies 回调超时，重置 inflight 重试");
                        cookie_read_inflight = false;
                        cookie_read_started = None;
                    }
                }

                if now < next_poll {
                    return;
                }
                next_poll = now + POLL_INTERVAL;

                if shared.posting.load(Ordering::Relaxed) {
                    return;
                }
                // 上一次读还没回来就跳过这一轮，别让 GetCookies 回调堆起来。
                if cookie_read_inflight {
                    return;
                }

                eprintln!("[login] poll #{poll_count}");
                poll_count += 1;
                cookie_read_inflight = true;
                cookie_read_started = Some(now);
                spawn_cookie_read(&webview, cookie_tx.clone());
            }
            _ => {}
        }
    })
}

/// 拿到一份完整 Cookie 头后决定要不要回传主进程、以及是否该关窗。
///
/// 从事件循环里拆出来是因为「取 Cookie」现在有两处触发点（异步回调 + 手动重试），
/// 逻辑只写一份。
fn handle_cookie_header(
    header: String,
    shared: &Arc<Shared>,
    proxy: &EventLoopProxy<LoginEvent>,
    status_url: &str,
) {
    if header.is_empty() {
        return;
    }
    let logged_in = has_login_cookie(&header);
    let has_signer = header.contains("dy_relation_signer=");
    eprintln!(
        "[login] cookie len={} logged_in={logged_in} signer={has_signer}",
        header.len()
    );
    // ★ 只回传「真的登录了」的 Cookie。
    // 旧实现是 `if !logged_in && !has_signer { return; }` —— 但 `dy_relation_signer` 是
    // 探针脚本在**未登录状态**下也会写入的（它只表示拿到了 ECDSA 签名参数，
    // 不代表登录成功），于是窗口一打开就把一份没有 sessionid 的 Cookie 回传主进程
    // → 校验失败 → UI 弹「Cookie 校验失败」提示，用户看到的就是「一打开登录窗就说登录失败」。
    if !logged_in {
        return;
    }
    if shared.posted_login.load(Ordering::Relaxed) && shared.signer_saved.load(Ordering::Relaxed) {
        return;
    }
    // 和上次回传的内容完全一样就别再打了：用户在窗口里可能停留好几分钟，
    // 每 1.5 秒重复回传同一份失效 Cookie 只会白白刷 verify 接口。
    {
        let mut last = shared.last_posted.lock().unwrap();
        if last.as_deref() == Some(header.as_str()) {
            return;
        }
        *last = Some(header.clone());
    }
    if shared.posting.swap(true, Ordering::Relaxed) {
        return;
    }
    let shared2 = shared.clone();
    let proxy2 = proxy.clone();
    let status_url = status_url.to_string();
    std::thread::spawn(move || {
        let entries = parse_cookie_header(&header)
            .into_iter()
            .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
            .collect::<Vec<_>>();
        let body = serde_json::json!({
            "event": "cookies_polled",
            // ★ 2026-12-12：代理窗只是写操作的页面载体，它注入时被过滤掉了认证票，
            // 回传的是一份降级会话。主进程据此判断「只接受、绝不落盘」，否则
            // 代理窗每 1.5s 就把 config 里的完整登录态覆盖成无票会话（实测
            // profile/self 从 sc=0 变 sc=8，点赞/弹幕/私信全废）。
            "action_proxy": action_proxy_mode(),
            "cookies": entries,
        });
        // 关键：不能只看 HTTP 状态码，也不能只看 `success`。
        // `success` 现在只表示「这次回传处理成功」；真正表达「这份 Cookie
        // 已被接受、可以关窗口了」的是 `accepted`。以前 `success:true`
        // 连「还没有登录 Cookie，继续等」都算，于是窗口在用户登录前就自关。
        let outcome = post_json(&status_url, &body);
        let (accepted, raw_success) = match &outcome {
            Ok(text) => match serde_json::from_str::<serde_json::Value>(text) {
                Ok(value) => (
                    value
                        .get("accepted")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    value
                        .get("success")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                ),
                Err(_) => (false, false),
            },
            Err(_) => (false, false),
        };
        eprintln!("[login] post accepted={accepted} success={raw_success} raw={outcome:?}");
        shared2.posting.store(false, Ordering::Relaxed);
        if !accepted {
            // 校验没过（或还没登录）：继续轮询，让用户在窗口里真的把登录做完。
            return;
        }
        shared2.posted_login.store(true, Ordering::Relaxed);
        // Cookie 已被主进程接受并落盘。signer 拿不到只是私信签名不可用，不该把用户按在窗口里。
        if has_signer {
            shared2.signer_saved.store(true, Ordering::Relaxed);
        }
        // ★ 2026-11-20：写操作代理模式。
        // 反复实测（5 轮）：纯 HTTP 仿写的写请求（digg/collect/follow，即使签名、票完全
        // 正确）必被 Argus 判「非真实页面上下文」→ 弹滑块并当场烧掉会话。唯一可行的
        // 做法是让写请求从 douyin.com 页面自己的脚本里发出（native_cookie_login.py 的
        // dtrait 捕获用的就是页面内 XHR，它从不烧会话）。登录窗正好是「douyin.com 页面 +
        // 正式 60 天登录态 + CDP 调试口」的现成载体：登录成功后不关窗，转常驻动作代理，
        // 外部 action proxy 通过 CDP 在页面里 fetch/XHR 写接口。
        if std::env::var("BD_LOGIN_ACTION_PROXY").ok().as_deref() == Some("1") {
            eprintln!(
                "[login] 登录成功（accepted=true）→ 动作代理常驻模式：窗口保持，CDP 由外部 action proxy 使用"
            );
            // ★ 2026-12-12：代理窗**不需要**再证明自己「签名就绪」—— 它回传的 Cookie
            // 现在只被接受、绝不落盘（见 `status_sync` 的 `action_proxy` 分支）。
            // 旧实现没有 signer 就每 1.5s 重发一次，单次代理窗生命周期实测 117 次
            // `poll #`；这些回传既无意义，又会用「无票会话」去打 verify 接口。
            // 置位后 `handle_cookie_header` 直接跳过，轮询彻底安静。
            shared2.signer_saved.store(true, Ordering::Relaxed);
            // 用事件告诉事件循环隐藏窗口（如果它还没隐藏过）。posting 已复位，后续
            // Cookie 变化仍会被 handle_cookie_header 处理，但窗口隐藏后用户看不到页面。
            // ★ 2026-12-10：只发一次。隐藏动作里带 `location.replace(ACTION_PROXY_URL)`，
            //   重复发 = 反复整页重载（实测 73 次），冷启写帧必崩。用 swap 做一次性闸门。
            if !shared2.hidden_once.swap(true, Ordering::SeqCst) {
                let _ = proxy2.send_event(LoginEvent::HideProxy);
            }
            // 不回传 Done，窗口继续留。posted_login/signer_saved 已置位，handle_cookie_header
            // 不会重复回传；deadline 检查 !signer_saved 也不再会杀窗口（signer 已就绪）。
            return;
        }
        std::thread::sleep(Duration::from_millis(1_500));
        let _ = proxy2.send_event(LoginEvent::Done);
    });
}

/// wry 的 callback 拿到的是 JSON 序列化后的字符串（带引号与转义）。
fn decode_js_string(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<String>(raw) {
        Ok(text) => text,
        Err(_) => raw.trim_matches('"').to_string(),
    }
}

fn post_json(url: &str, body: &serde_json::Value) -> anyhow::Result<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let text = client.post(url).json(body).send()?.text()?;
    Ok(text)
}

/// 跑验证窗口：打开抖音（或指定 target），灌入现有 Cookie，轮询回传新 Cookie，
/// 用户关窗或超时后退出。
///
/// 与登录窗口的区别：**不等登录标记**，只要 Cookie 变化就回传。但两个历史缺陷
/// 必须绕开（它们合起来就是用户报的「窗口验证了也没有反应」）：
///
/// 1. 旧实现用 `document.cookie` 轮询并和注入前的字符串做全等比较。可抖音的登录态
///    全在 **HttpOnly** 里（`sessionid` / `sessionid_ss` / `sid_guard`），JS 永远看不到，
///    所以「滑块过了、Cookie 真的变了」这件事在 `document.cookie` 上根本不体现，
///    基线比对一辈子相等 → 后端永远收不到新 Cookie。现在改用 CookieManager 读全量。
///
/// 2. 旧实现不看后端回复，于是 Cookie 已经无效（服务端说未登录 / 风控拦截）时，
///    窗口还会一直挂着等一个不可能到来的成功。现在读 `accepted`，确认才算完成。
pub fn run_verify_window(port: u16, target_url: String, timeout_secs: u64) -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<LoginEvent>::with_user_event().build();
    let proxy: EventLoopProxy<LoginEvent> = event_loop.create_proxy();
    // 验证窗同样需要被定时叫醒，否则轮询一样会静默停摆。
    spawn_keepawake(proxy.clone());

    let window = WindowBuilder::new()
        .with_title("抖音验证（完成后关闭本窗口）")
        .with_inner_size(LogicalSize::new(1100.0, 780.0))
        .with_min_inner_size(LogicalSize::new(640.0, 520.0))
        .build(&event_loop)
        .expect("create verify window");
    // ★ 2026-12-06：同 `fit_window_to_monitor` 注释 —— 高 DPI 下 1100x780 逻辑像素
    //   会变成 1375x975 物理像素，超过 1536x864 屏幕高度，验证滑块会被裁到屏幕外。
    crate::shell::fit_window_to_monitor(&window);

    let existing_cookie = crate::config::Config::load().cookie;
    // 验证窗口必须带上**当前登录态**（哪怕已失效），否则抖音不会弹滑块，用户无从验证。
    let seed = cookie_seed_script(&existing_cookie, false);
    // 基线用注入的那份，仅用于「和上一次读到的比」去重，不参与「是否变化」的判断 ——
    // 是否变化交给后端 `check_cookie` 判定，那才是唯一权威。
    let mut last_sent = existing_cookie.clone();

    let mut web_context = wry::WebContext::new(Some(verify_data_dir()));
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(target_url.as_str())
        .with_devtools(cfg!(debug_assertions))
        .with_initialization_script(crate::shell::AUDIO_GUARD_JS)
        .with_initialization_script(&seed)
        // ★★★ 2026-12-09：验证窗**也要**注入关系签名探针。
        //
        // 这是 3.27 漏掉的另一半。滑块验证通过后，服务端会换发一批新的
        // `bd_ticket_guard_ticket` / `bd_ticket_guard_tssign`，但验证窗此前从不产出
        // `dy_relation_signer`，于是回传的 Cookie 是「新票 + 旧签名」。
        // 修复前 `verify_status_sync` 也不对账，旧签名就这么留在 config 里，
        // 下一次写请求拿旧票签新会话 → 服务端判伪造 → 会话被吊销（8 分钟就死）。
        // 修复后 `verify_status_sync` 会清掉不同批的签名，所以「不再伪造」是成立的，
        // 但代价是私信/点赞一时没有签名可用。注入探针能让它当场就产出一份同批签名。
        //
        // 探针只写本地 Cookie（`dy_relation_signer` / `dy_current_user_profile`），
        // 不发任何请求，验证窗的 CookieManager 回传会自动把它一起带走。
        .with_initialization_script(LOGIN_PROBE_JS)
        .with_new_window_req_handler(|_url, _features| {
            // 让抖音自己的 helper 页在新窗口打开，不要吞掉。
            wry::NewWindowResponse::Allow
        });
    if let Ok(port) = std::env::var("BD_VERIFY_DEBUG_PORT") {
        if port.parse::<u16>().is_ok() {
            #[cfg(target_os = "windows")]
            {
                use wry::WebViewBuilderExtWindows;
                builder = builder.with_additional_browser_args(&format!(
                    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port={port}"
                ));
            }
        }
    }
    let webview = builder.build(&window)?;
    eprintln!(
        "[verify] window ready: {target_url} (timeout {timeout_secs}s, report port {port})"
    );

    // 关键：把主会话 Cookie（含 HttpOnly 的 sessionid 家族）用 CookieManager 直接写进
    // 验证窗的独立 profile，否则窗口里永远是未登录 → 抖音不下发滑块 → 无从验证。
    // `cookie_seed_script` 用 document.cookie 只能写设备类 Cookie，写不了 HttpOnly。
    #[cfg(target_os = "windows")]
    inject_cookies_via_manager(&webview, &existing_cookie);

    let status_url = format!("http://127.0.0.1:{port}/api/verify_browser/status_sync");
    let shared = Arc::new(Shared {
        posting: AtomicBool::new(false),
        posted_login: AtomicBool::new(false),
        signer_saved: AtomicBool::new(false),
        last_posted: Mutex::new(None),
        hidden_once: AtomicBool::new(false),
    });

    // CookieManager 读全量 Cookie（含 HttpOnly）的通道：和登录窗口同一套实现。
    let (cookie_tx, cookie_rx) = std::sync::mpsc::channel::<String>();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(60));
    let mut next_poll = Instant::now();

    event_loop.run(move |event, _, control_flow| {
        // ★ 2026-11-22：同登录窗，改 WaitUntil + 轮询超时，去掉无脑 Poll 的空转。
        *control_flow = ControlFlow::WaitUntil(next_poll);
        match event {
            Event::WindowEvent {
                event: tao::event::WindowEvent::CloseRequested,
                ..
            } => {
                // 关窗时先做最后一次同步，把可能刚完成的验证写回主进程。
                if !shared.posting.load(Ordering::Relaxed) {
                    shared.posting.store(true, Ordering::Relaxed);
                    spawn_cookie_read(&webview, cookie_tx.clone());
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(LoginEvent::Done) => *control_flow = ControlFlow::Exit,
            // 同上：必须用 `NewEvents`。用 `MainEventsCleared` 时验证窗里
            // `spawn_cookie_read` 一次都不会被调用，滑块验证完成后 Cookie 永远不回传主进程。
            Event::NewEvents(_) | Event::UserEvent(LoginEvent::Tick) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = proxy.send_event(LoginEvent::Done);
                    return;
                }

                // 先收 CookieManager 的读取结果（不受 1.5s 轮询限制：变化了就立刻回传）。
                while let Ok(header) = cookie_rx.try_recv() {
                    if header.is_empty() {
                        continue;
                    }
                    let changed = normalize_cookie_header(&header) != normalize_cookie_header(&last_sent);
                    if !changed {
                        continue;
                    }
                    if shared.posting.swap(true, Ordering::Relaxed) {
                        continue;
                    }
                    last_sent = header.clone();
                    let shared2 = shared.clone();
                    let proxy2 = proxy.clone();
                    let status_url = status_url.clone();
                    std::thread::spawn(move || {
                        let entries = parse_cookie_header(&header)
                            .into_iter()
                            .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
                            .collect::<Vec<_>>();
                        let body = serde_json::json!({
                            "event": "cookies_polled",
                            "reason": "cookie_changed",
                            "cookies": entries,
                        });
                        let reply = post_json(&status_url, &body);
                        match verify_reply_decision(&reply) {
                            VerifyDecision::Accepted => {
                                // 后端确认这份 Cookie 可用：可以关窗了。
                                shared2.posting.store(false, Ordering::Relaxed);
                                let _ = proxy2.send_event(LoginEvent::Done);
                            }
                            VerifyDecision::KeepWaiting => {
                                shared2.posting.store(false, Ordering::Relaxed);
                            }
                            VerifyDecision::GiveUp(reason) => {
                                // 再等也不会成功（风控拦截 / 回传失败）：关窗，别让用户对着
                                // 一个永远不会变化的窗口干等 30 分钟。
                                eprintln!("[verify] 放弃等待：{reason}");
                                shared2.posting.store(false, Ordering::Relaxed);
                                let _ = proxy2.send_event(LoginEvent::Done);
                            }
                        }
                    });
                }

                if now < next_poll {
                    return;
                }
                next_poll = now + POLL_INTERVAL;
                if shared.posting.load(Ordering::Relaxed) {
                    return;
                }
                spawn_cookie_read(&webview, cookie_tx.clone());
            }
            _ => {}
        }
    })
}

/// 验证窗回传后的处理决策。
#[derive(Debug, PartialEq, Eq)]
enum VerifyDecision {
    /// 后端确认 Cookie 可用，关窗。
    Accepted,
    /// 还需要用户继续操作（例如滑块没过），继续等。
    KeepWaiting,
    /// 再等也没意义（风控拦截、网络/解析失败）。
    GiveUp(String),
}

/// 从 `post_json` 的返回值里读后端决策。
///
/// 后端 `verify_status_sync` 现在会回 `accepted: true` 表示「确认可用」，
/// 回 `keep_waiting: false` 表示「别等了」。两者都没有时退回旧行为（继续等）。
fn verify_reply_decision(reply: &anyhow::Result<String>) -> VerifyDecision {
    let text = match reply {
        Ok(t) => t,
        Err(err) => return VerifyDecision::GiveUp(format!("回传失败：{err}")),
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return VerifyDecision::KeepWaiting;
    };
    if value.get("accepted").and_then(|v| v.as_bool()) == Some(true) {
        return VerifyDecision::Accepted;
    }
    if value.get("keep_waiting").and_then(|v| v.as_bool()) == Some(false) {
        let msg = value
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("校验未通过")
            .to_string();
        return VerifyDecision::GiveUp(msg);
    }
    VerifyDecision::KeepWaiting
}

/// Cookie 头归一化：只用于「这次读到的和上次是不是同一份」的比较。
///
/// 直接全等比较太脆：CookieManager 与 `document.cookie` 的排序、分隔空格都可能不同，
/// 同一个状态会来回判成「变了」，把后端打爆。按 name=value 排序后拼接。
fn normalize_cookie_header(header: &str) -> String {
    let mut pairs: Vec<String> = header
        .split(';')
        .filter_map(|piece| {
            let piece = piece.trim();
            if piece.is_empty() {
                return None;
            }
            Some(piece.to_string())
        })
        .collect();
    pairs.sort();
    pairs.join("; ")
}

/// 解析 `--port`（缺省用与主进程相同的环境变量规则）。
pub fn login_port() -> u16 {
    arg_value("--port")
        .or_else(|| std::env::var("PORT").ok())
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(39143)
}

/// 解析 `--timeout` 秒数。
pub fn login_timeout() -> u64 {
    arg_value("--timeout")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300)
}
