//! 抖音直播弹幕的 **WebSocket 推送** 通道（纯 Rust，签名借用页面上下文）。
//!
//! 移植自参考项目 `internal/dy/live_ws.go`（360 行）与 `internal/app/live_room_web.go`
//! 的签名部分。它解决的是轮询路（`/webcast/im/fetch/`）治不好的两件事：
//!
//! 1. **延迟**：轮询每 2.5s 才拉一次，弹幕天然慢半拍；推送是实时的。
//! 2. **成本**：每轮都要重新算 `a_bogus` + 换一个 107 字符的 `msToken`，一分钟 24 次
//!    签名请求；推送只在建连时签一次（重连才再签）。
//!
//! ## 唯一离不开浏览器的一步：`frontierSign`
//!
//! 建连 query 里的 `signature=` 不是 a_bogus，而是
//! `webmssdk frontierSign({"X-MS-STUB": <stub>})["X-Bogus"]` 的结果，而 webmssdk 只会
//! 在抖音自己的源上初始化（它靠 `location`/`navigator` 指纹生成密钥）。参考项目的做
//! 法是开一个 2×2 的隐藏 WebView 载 `liveFrontierSignPage` 到
//! `https://live.douyin.com/robots.txt` 上算；**我们不需要额外窗口** —— 动作代理窗
//! 本来就是靠 CDP 在抖音源里 eval 的（`page_proxy::live_page_eval` 会把这一页导航到
//! `https://live.douyin.com/<web_rid>` 上，并给空闲回收线程一个短租约）。
//!
//! 所以这一层的分工是：
//! - 连接、心跳、解帧、ack、重连退避 —— 全在 Rust 里（本文件）；
//! - 只把「算一个 32 位 stub 的 X-Bogus」外派给页面。
//!
//! ## 为什么不必每次重连都换身份
//!
//! 参考实现只在「调用方没指定 `UserUniqueID` 且提供了 Sign 回调」时每次重连换一个
//! 19 位访客 id。我们照抄：换 id 等于换一个访客，能绕过「这个 did 已断过 20 次」的
//! 服务端节流；但换 id 就要重签，所以签名失败时不要换。
//!
//! ## 和轮询的关系
//!
//! 不是替代关系。`live_api::live_messages` 的策略是**推送优先、轮询兜底**：推送连上
//! 就从本地缓冲取（零上游请求），连不上或断了就继续走原来的轮询。这样前端一行都不用
//! 改，而且没登录窗/签名失败时行为与原来完全一致。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use md5::{Digest, Md5};

use crate::live::{LIVE_ORIGIN, LiveMessage, ack_frame, decode_push_frame};

/// 参考项目同值：`wss://webcast5-ws-web-lf.douyin.com/webcast/im/push/v2/`。
const DEFAULT_WS_URL: &str = "wss://webcast5-ws-web-lf.douyin.com/webcast/im/push/v2/";

/// 4 字节心跳 Protobuf PushFrame（field 7 = "hb"）：`0x3a 0x02 'h' 'b'`。
///
/// 这不是 WebSocket 的 ping —— 抖音在**应用层**用这个帧保活，不回会被判死连接。
const HEARTBEAT: [u8; 4] = [0x3a, 0x02, b'h', b'b'];

/// 心跳周期。参考项目 `defaultLiveHBInterval = 10s`。
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// 单帧上限。`decode_push_frame` 内部对解压后还有 4 MiB 的限制，这里是对**压缩前**
/// 的帧做一次粗筛：超过就别往 JSON 里塞了（正常弹幕帧几十 KB）。
const MAX_FRAME: usize = 8 << 20;

/// 重连上限：参考项目 `liveWSMaxReconnectTries = 20`。用尽就放弃这条信道，
/// 由调用方回落到轮询。
const MAX_RETRIES: u32 = 20;

/// 本地缓冲上限。前端一轮只取一次，这里留够 5 分钟的量即可；直播刷屏时宁可丢老的。
const BUFFER_LIMIT: usize = 512;

/// 19 位访客 id 的基数/幅度（参考项目 `liveGuestUniqueIDBase/Range`）。
const GUEST_UID_BASE: i64 = 7_319_000_000_000_000_000;
const GUEST_UID_RANGE: i64 = 1_000_000_000;

// ────────────────────────────── 纯函数 ──────────────────────────────

/// `X-MS-STUB`：固定参数串的 MD5（小写 hex）。
///
/// 参数顺序与值**一个都不能动** —— 服务端会拿同样的串自己算一遍，对不上就直接拒。
/// 测试向量取自参考项目 `live_upgrade_test.go:TestLiveWSStubAndPushFrameGunzipAckAndReconnect`。
pub fn ws_stub(room_id: &str, user_unique_id: &str) -> String {
    let raw = format!(
        "live_id=1,aid=6383,version_code=180800,webcast_sdk_version=1.0.14-beta.0,\
         room_id={room_id},sub_room_id=,sub_channel_id=,did_rule=3,\
         user_unique_id={user_unique_id},device_platform=web,device_type=,ac=,identity=audience"
    );
    hex::encode(Md5::digest(raw.as_bytes()))
}

/// 一个 19 位访客 id（`7319xxxxxxxxxxxxxxxx`）。
///
/// 为什么不用 `rand::random::<i64>()`：抖音直播网页端的 `user_unique_id` 全是这个
/// 量级（`Device_ID` 派生的 19 位十进制），随便一个随机 64 位数会明显偏小/偏大。
pub fn new_guest_uid() -> String {
    use rand::Rng;
    let offset = rand::thread_rng().gen_range(0..GUEST_UID_RANGE);
    (GUEST_UID_BASE + offset).to_string()
}

/// 建连 URL（参考项目 `buildLiveWSEndpoint`）。
///
/// `now_ms` 刻意由调用方传入：里面 `cursor=t-<ms>_r-1_d-1_u-1_fh-...`、
/// `first_req_ms`/`fetch_time`/`wss_info` 是同一时刻的三个副本，各取一次
/// `SystemTime::now()` 会差几毫秒，服务端不认。
pub fn ws_endpoint(base: &str, room_id: &str, user_unique_id: &str, sig: &str, now_ms: i64) -> String {
    let base = if base.trim().is_empty() {
        DEFAULT_WS_URL
    } else {
        base.trim()
    };
    let now = now_ms.to_string();
    let internal_ext = format!(
        "internal_src:dim|wss_push_room_id:{room_id}|wss_push_did:{user_unique_id}|\
         first_req_ms:{now}|fetch_time:{now}|seq:1|wss_info:0-{now}-0-0"
    );
    let query = [
        ("app_name", "douyin_web".to_string()),
        ("version_code", "180800".to_string()),
        ("webcast_sdk_version", "1.0.14-beta.0".to_string()),
        ("update_version_code", "1.0.14-beta.0".to_string()),
        ("compress", "gzip".to_string()),
        ("device_platform", "web".to_string()),
        ("cookie_enabled", "true".to_string()),
        ("screen_width", "1920".to_string()),
        ("screen_height", "1080".to_string()),
        ("browser_language", "zh-CN".to_string()),
        ("browser_platform", "Win32".to_string()),
        ("browser_name", "Mozilla".to_string()),
        ("browser_version", "5.0".to_string()),
        ("browser_online", "true".to_string()),
        ("tz_name", "Asia/Shanghai".to_string()),
        (
            "cursor",
            format!("t-{now}_r-1_d-1_u-1_fh-7392091211001140287"),
        ),
        ("internal_ext", internal_ext),
        ("host", LIVE_ORIGIN.to_string()),
        ("aid", "6383".to_string()),
        ("live_id", "1".to_string()),
        ("did_rule", "3".to_string()),
        ("endpoint", "live_pc".to_string()),
        ("support_wrds", "1".to_string()),
        ("user_unique_id", user_unique_id.to_string()),
        ("im_path", "/webcast/im/fetch/".to_string()),
        ("identity", "audience".to_string()),
        ("need_persist_msg_count", "4".to_string()),
        ("insert_task_id", String::new()),
        ("live_reason", String::new()),
        ("room_id", room_id.to_string()),
        ("heartbeatDuration", "0".to_string()),
        ("signature", sig.to_string()),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
    .collect::<Vec<_>>()
    .join("&");
    if base.contains('?') {
        format!("{base}&{query}")
    } else {
        format!("{base}?{query}")
    }
}

/// 重连退避：`3s * 1.6^n`，封顶 30s（参考项目 `liveWSReconnectDelay`）。
pub fn reconnect_delay(attempt: u32) -> Duration {
    let seconds = 3.0 * 1.6f64.powi(attempt.min(20) as i32);
    if !seconds.is_finite() || seconds >= 30.0 {
        Duration::from_secs(30)
    } else {
        Duration::from_secs_f64(seconds)
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 签名前先看代理窗在不在。
///
/// ★ 为什么不是「直接调 `live_page_eval` 然后等它冷启」：`ws_or_spawn` 找不到 target
/// 就会**拉一个登录窗**（`ensure_action_proxy`），那是 750 MB 的窗口，而这里只是
/// 「顺手升级到推送」的后台任务 —— 为了弹幕快 1 秒去开一个窗口，用户会先看到资源
/// 占用飙升。所以：窗在跑才签，不在就退回轮询（等下个 tick 再看一眼）。
///
/// ★ 必须用**异步**版 `page_target_ws`：`page_target_ws_blocking` 内部是
/// `reqwest::blocking`，在 tokio 运行时里调用会直接 panic（「Cannot block the
/// current thread from within a runtime」）—— 一条后台任务能把整个 HTTP 服务带走。
async fn signer_available() -> bool {
    crate::page_proxy::page_target_ws().await.is_some()
}

// ────────────────────────────── 签名（外派给页面） ──────────────────────────────

/// 在 `https://live.douyin.com/<web_rid>` 页面上用 webmssdk 算 X-Bogus。
///
/// 页面侧的等待是必须的：`live_page_eval` 只保证**文档**落在直播间上，webmssdk 是
/// 之后异步初始化的。参考实现的做法就是每 180ms 探一次、总共 5s。这里放在 JS 里循环，
/// 省下几十次 CDP 往返；超时返回 `error` 让上层按「签名失败」处理（不换 uid、退避重试）。
async fn sign_stub(web_rid: &str, stub: &str) -> Result<String, String> {
    if web_rid.trim().is_empty() {
        return Err("缺少 web_rid，无法在直播间页面上签名".to_string());
    }
    if !signer_available().await {
        return Err("动作代理窗没在运行，暂不升级到推送".to_string());
    }
    let body_js = format!(
        r#"
        const stub = {};
        const ac = window.byted_acrawler || window.BDMS || (window.bdms && window.bdms.__acrawler) || null;
        const deadline = Date.now() + 8000;
        while (Date.now() < deadline) {{
          const sdk = ac || window.byted_acrawler || window.BDMS || (window.bdms && window.bdms.__acrawler) || null;
          if (sdk && typeof sdk.frontierSign === 'function') {{
            try {{
              const res = sdk.frontierSign({{ 'X-MS-STUB': stub }});
              const sig = res && res['X-Bogus'] ? String(res['X-Bogus']) : '';
              if (sig) return JSON.stringify({{ signature: sig }});
            }} catch (e) {{
              return JSON.stringify({{ error: 'frontierSign 抛出异常: ' + ((e && e.message) || e) }});
            }}
          }}
          await new Promise(r => setTimeout(r, 180));
        }}
        return JSON.stringify({{ error: 'webmssdk 未就绪（页面里没有 frontierSign）' }});
        "#,
        serde_json::to_string(stub).unwrap_or_else(|_| "\"\"".to_string())
    );
    let value = crate::page_proxy::live_page_eval(web_rid, &body_js).await?;
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let signature = value
        .get("signature")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if signature.is_empty() {
        return Err("webmssdk 没有返回 X-Bogus".to_string());
    }
    Ok(signature)
}

// ────────────────────────────── 信道 ──────────────────────────────

/// 一条直播推送信道的状态（给 `/api/live_messages` 与诊断用）。
#[derive(Debug, Clone, Default)]
pub struct WsStatus {
    pub connected: bool,
    /// 建连次数（含重连）。用来区分「一次连上」与「一直在重连」。
    pub dials: u32,
    /// 收到过的帧数。
    pub frames: u64,
    /// 收到过的消息条数。
    pub messages: u64,
    /// 连续失败次数；>= MAX_RETRIES 后这条信道作废。
    pub retries: u32,
    /// 最近一次错误（连上后清空）。
    pub last_error: String,
    /// 已经放弃（轮询兜底，别再重启它）。
    pub given_up: bool,
}

pub struct LiveChannel {
    room_id: String,
    web_rid: String,
    stop: Arc<AtomicBool>,
    buffer: Arc<Mutex<Vec<LiveMessage>>>,
    status: Arc<Mutex<WsStatus>>,
}

impl LiveChannel {
    /// 取走缓冲里的消息（不清状态）。空 Vec 表示「连上了但还没有新消息」。
    pub fn drain(&self) -> Vec<LiveMessage> {
        match self.buffer.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
    }

    /// 是否处于「可以替代轮询」的状态：连着、没放弃。
    ///
    /// 只看 `connected`，不看缓冲是否为空 —— 空缓冲正是「连上了、这 2 秒没人说话」，
    /// 这时候去打一次 HTTP 轮询纯属浪费。
    pub fn live(&self) -> bool {
        match self.status.lock() {
            Ok(guard) => guard.connected && !guard.given_up,
            Err(poisoned) => poisoned.into_inner().connected,
        }
    }

    pub fn status(&self) -> WsStatus {
        match self.status.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn channels() -> &'static Mutex<HashMap<String, Arc<LiveChannel>>> {
    static CHANNELS: OnceLock<Mutex<HashMap<String, Arc<LiveChannel>>>> = OnceLock::new();
    CHANNELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 拿到（必要时新建）某个房间的信道。已放弃的不会被重启 —— 那就成死循环了。
pub fn channel(room_id: &str) -> Option<Arc<LiveChannel>> {
    let map = match channels().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    map.get(room_id).cloned()
}

/// 确保这个房间有一条信道在跑。返回 `None` 表示「不值得再开」（已放弃）。
///
/// `cookie` 由调用方给（`live::live_enter_cookie` 的匿名 ttwid + `__ac_nonce`）：
/// 直播推送是**匿名**通道，用登录态 Cookie 反而会被当成异常。
pub fn ensure_channel(room_id: &str, web_rid: &str, cookie: String) -> Option<Arc<LiveChannel>> {
    let room_id = room_id.trim();
    if room_id.is_empty() {
        return None;
    }
    {
        let mut map = match channels().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // 顺手清掉已放弃且缓冲已空的信道，避免换房间时无限增长。
        map.retain(|_, channel| !(channel.status().given_up && channel.buffer_is_empty()));
        if let Some(existing) = map.get(room_id) {
            return Some(existing.clone());
        }
    }

    let channel = Arc::new(LiveChannel {
        room_id: room_id.to_string(),
        web_rid: web_rid.trim().to_string(),
        stop: Arc::new(AtomicBool::new(false)),
        buffer: Arc::new(Mutex::new(Vec::new())),
        status: Arc::new(Mutex::new(WsStatus::default())),
    });
    {
        let mut map = match channels().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // 双检：上面放锁去清表期间别的请求可能已经建好同一条信道。
        if let Some(existing) = map.get(room_id) {
            return Some(existing.clone());
        }
        map.insert(room_id.to_string(), channel.clone());
    }
    let worker = channel.clone();
    tokio::spawn(async move { run(worker, cookie).await });
    Some(channel)
}

impl LiveChannel {
    fn buffer_is_empty(&self) -> bool {
        match self.buffer.lock() {
            Ok(guard) => guard.is_empty(),
            Err(poisoned) => poisoned.into_inner().is_empty(),
        }
    }

    fn push(&self, messages: Vec<LiveMessage>) {
        if messages.is_empty() {
            return;
        }
        let count = messages.len() as u64;
        let mut guard = match self.buffer.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.extend(messages);
        if guard.len() > BUFFER_LIMIT {
            // 丢最老的：直播刷屏时保最新才有意义。
            let drop = guard.len() - BUFFER_LIMIT;
            guard.drain(..drop);
        }
        drop(guard);
        if let Ok(mut status) = self.status.lock() {
            status.messages = status.messages.saturating_add(count);
        }
    }

    fn update(&self, f: impl FnOnce(&mut WsStatus)) {
        match self.status.lock() {
            Ok(mut guard) => f(&mut guard),
            Err(poisoned) => f(&mut poisoned.into_inner()),
        }
    }
}

/// 单个房间的工作循环：建连 → 读帧（回 ack）→ 断了就按 3s·1.6^n 重连。
async fn run(channel: Arc<LiveChannel>, cookie: String) {
    let mut uid = new_guest_uid();
    let mut retries: u32 = 0;
    loop {
        if channel.stop.load(Ordering::SeqCst) {
            return;
        }
        channel.update(|s| {
            s.dials = s.dials.saturating_add(1);
        });

        // 每次建连（含重连）都要重新签名：stub 里带 uid 和 room_id，index 里带时间戳。
        let stub = ws_stub(&channel.room_id, &uid);
        let signature = match sign_stub(&channel.web_rid, &stub).await {
            Ok(sig) => sig,
            Err(err) => {
                // 「窗没在跑」不算失败次数：用户可能刚关掉登录窗、过会儿又打开。
                // 计入 retries 会让信道在 20 个 tick 后永久放弃，之后再也不升级。
                if err.contains("没在运行") {
                    channel.update(|s| s.last_error = err.clone());
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
                channel.update(|s| {
                    s.retries = retries.saturating_add(1);
                    s.last_error = format!("签名失败：{err}");
                });
                retries += 1;
                if retries >= MAX_RETRIES {
                    channel.update(|s| {
                        s.given_up = true;
                        s.connected = false;
                    });
                    eprintln!(
                        "[live_ws] 房间 {} 签名连续失败 {} 次，改用轮询兜底：{err}",
                        channel.room_id, retries
                    );
                    return;
                }
                tokio::time::sleep(reconnect_delay(retries)).await;
                continue;
            }
        };

        let endpoint = ws_endpoint(DEFAULT_WS_URL, &channel.room_id, &uid, &signature, now_ms());
        match connect(&endpoint, &cookie).await {
            Ok(socket) => {
                channel.update(|s| {
                    s.connected = true;
                    s.last_error.clear();
                });
                let got_frame = serve(channel.clone(), socket).await;
                channel.update(|s| s.connected = false);
                if channel.stop.load(Ordering::SeqCst) {
                    return;
                }
                if got_frame {
                    // 连上过并且真收到帧 → 服务端没在节流我们，退避从头算。
                    retries = 0;
                }
                // ★ 每次重连换一个访客身份（参考项目同逻辑）：只有在「本来就没指定
                // uid」时才有意义，我们本来就是随机生成的，所以总是换。
                uid = new_guest_uid();
            }
            Err(err) => {
                channel.update(|s| {
                    s.last_error = err.clone();
                    s.connected = false;
                });
                eprintln!("[live_ws] 房间 {} 建连失败：{err}", channel.room_id);
            }
        }

        retries += 1;
        if retries >= MAX_RETRIES {
            channel.update(|s| {
                s.given_up = true;
            });
            eprintln!("[live_ws] 房间 {} 重连 {} 次仍不可用，改用轮询兜底", channel.room_id, retries);
            return;
        }
        channel.update(|s| s.retries = retries);
        tokio::time::sleep(reconnect_delay(retries)).await;
    }
}

type Socket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn connect(endpoint: &str, cookie: &str) -> Result<Socket, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = endpoint
        .to_string()
        .into_client_request()
        .map_err(|e| format!("WS 请求构造失败: {e}"))?;
    {
        let headers = request.headers_mut();
        headers.insert(
            "User-Agent",
            crate::http::UA
                .parse()
                .map_err(|e| format!("User-Agent 非法: {e}"))?,
        );
        // Origin 必须是 live 源：www 源会被服务端拒（参考项目同样固定这一条）。
        headers.insert(
            "Origin",
            LIVE_ORIGIN.parse().map_err(|e| format!("Origin 非法: {e}"))?,
        );
        if !cookie.trim().is_empty() {
            headers.insert(
                "Cookie",
                cookie.parse().map_err(|e| format!("Cookie 非法: {e}"))?,
            );
        }
    }
    match tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request))
        .await
    {
        Err(_) => Err("WS 建连超时（10s）".to_string()),
        Ok(Err(e)) => Err(format!("WS 建连失败: {e}")),
        Ok(Ok((socket, _response))) => Ok(socket),
    }
}

/// 读帧直到连接断开。返回「这次连接里有没有真收到过帧」。
///
/// ★ 心跳必须**按固定周期发**，不能「读超时才发」：实测这个房间每秒都有推送帧，
/// 永远不会有 10s 的读空闲，于是永远不会发心跳 —— 服务端照样 10s 一个 `serve`
/// 保活帧，但那是**它**在保活，不代替我们的心跳；参考实现也是独立 ticker。
/// 所以这里用 `select!` 把「定时心跳」和「读帧」放进同一循环（不 split socket，
/// 免得 ack 与心跳两条写路径抢锁）。
async fn serve(channel: Arc<LiveChannel>, mut socket: Socket) -> bool {
    use futures_util::{SinkExt, StreamExt};
    let mut got_frame = false;
    let mut ticker = tokio::time::interval(HEARTBEAT_EVERY);
    // 第一个 tick 立刻到期，白白提前发一次心跳：先消费掉。
    ticker.tick().await;
    loop {
        if channel.stop.load(Ordering::SeqCst) {
            let _ = socket.close(None).await;
            return got_frame;
        }
        let frame = tokio::select! {
            _ = ticker.tick() => {
                if socket
                    .send(tokio_tungstenite::tungstenite::Message::Binary(
                        HEARTBEAT.to_vec().into(),
                    ))
                    .await
                    .is_err()
                {
                    return got_frame;
                }
                continue;
            }
            frame = socket.next() => match frame {
                None => return got_frame,
                Some(Err(err)) => {
                    channel.update(|s| s.last_error = format!("WS 读帧失败: {err}"));
                    return got_frame;
                }
                Some(Ok(message)) => message,
            },
        };

        let raw = match frame {
            tokio_tungstenite::tungstenite::Message::Binary(data) => data,
            // 抖音推送只走二进制；文本帧（若有）按 base64 解一层，与私信那条链一致。
            tokio_tungstenite::tungstenite::Message::Text(text) => {
                use base64::Engine;
                match base64::engine::general_purpose::STANDARD.decode(text.trim()) {
                    Ok(bytes) => bytes.into(),
                    Err(_) => continue,
                }
            }
            tokio_tungstenite::tungstenite::Message::Close(_) => return got_frame,
            _ => continue,
        };
        if raw.len() > MAX_FRAME {
            // 异常大帧直接丢：解出来也是垃圾，还白吃内存。
            continue;
        }
        let decoded = match decode_push_frame(raw.as_ref()) {
            Ok(decoded) => decoded,
            // 解不出来的帧跳过即可（服务端偶尔会插一条我们没建模的类型）。
            Err(_) => continue,
        };
        got_frame = true;
        channel.update(|s| s.frames = s.frames.saturating_add(1));
        if let Some(ack) = decoded.ack {
            // ★ ack 必须在同一连接上回，而且不重试：这是对**上一帧**的确认，
            // 断了就等新的推送（服务端会重发），补发一个旧 ack 反而乱序。
            let _ = socket
                .send(tokio_tungstenite::tungstenite::Message::Binary(ack.into()))
                .await;
        }
        channel.push(decoded.messages);
    }
}

/// 诊断用：全部信道的状态（`/api/live_ws_status`）。
pub fn status_json() -> serde_json::Value {
    let map = match channels().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let rooms: Vec<serde_json::Value> = map
        .values()
        .map(|channel| {
            let status = channel.status();
            json!({
                "room_id": channel.room_id,
                "web_rid": channel.web_rid,
                "connected": status.connected,
                "dials": status.dials,
                "frames": status.frames,
                "messages": status.messages,
                "retries": status.retries,
                "given_up": status.given_up,
                "last_error": status.last_error,
                "buffered": channel.buffer_is_empty() == false,
            })
        })
        .collect();
    json!({ "success": true, "rooms": rooms })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 参考项目 `live_upgrade_test.go:225` 的期望值（那个用例自己算了一遍 MD5）。
    #[test]
    fn stub_matches_reference_vector() {
        assert_eq!(
            ws_stub("73001", "7319000000000000123"),
            "bf31161521ff171a6b54e18b5cdf28bf"
        );
    }

    /// 参数串里 room_id / uid 都必须真的替换进去（少一个都会静默签错）。
    #[test]
    fn stub_changes_with_room_and_uid() {
        let a = ws_stub("73001", "7319000000000000123");
        let b = ws_stub("73002", "7319000000000000123");
        let c = ws_stub("73001", "7319000000000000124");
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert_ne!(a, c);
    }

    /// 建连 URL 的每个关键参数都要出现一次，且时间戳四处一致。
    #[test]
    fn endpoint_carries_required_params_once() {
        let url = ws_endpoint(DEFAULT_WS_URL, "7380123456789012345", "7319000000000000123", "SIG+X/1=", 1_700_000_000_123);
        assert!(url.starts_with(DEFAULT_WS_URL));
        for key in [
            "room_id=7380123456789012345",
            "user_unique_id=7319000000000000123",
            "identity=audience",
            "signature=SIG%2BX%2F1%3D",
            "support_wrds=1",
            "endpoint=live_pc",
        ] {
            assert_eq!(url.matches(key).count(), 1, "{key} 应出现一次：{url}");
        }
        // cursor / first_req_ms / fetch_time / wss_info 用的是同一个毫秒 —— 恰好四处。
        assert!(url.contains("cursor=t-1700000000123_r-1_d-1_u-1_fh-7392091211001140287"));
        assert_eq!(
            url.matches("1700000000123").count(),
            4,
            "时间戳应恰好四处（cursor + first_req_ms + fetch_time + wss_info）：{url}"
        );
        assert!(url.contains("internal_ext=internal_src%3Adim"));
    }

    /// 传了带 `?` 的 base（自测服务器）时要接 `&` 而不是再造一个 `?`。
    #[test]
    fn endpoint_appends_with_ampersand_when_base_has_query() {
        let url = ws_endpoint("ws://127.0.0.1:9/push?x=1", "1", "2", "s", 5);
        assert!(url.starts_with("ws://127.0.0.1:9/push?x=1&app_name=douyin_web"));
        assert_eq!(url.matches('?').count(), 1);
    }

    /// 参考项目断言的 ack 三字段（log_id / "ack" / internal_ext）。
    #[test]
    fn ack_frame_carries_log_id_type_and_ext() {
        let frame = ack_frame(424242, b"ext_seq_1");
        let fields = crate::im_proto::Fields::parse(&frame);
        assert_eq!(fields.first_int(2), 424242);
        assert_eq!(fields.first_string(7), "ack");
        assert_eq!(fields.first_bytes(8), b"ext_seq_1");
    }

    /// 退避序列：3s、4.8s、7.68s…… 封顶 30s，且永不返回 0。
    #[test]
    fn reconnect_delay_grows_then_caps() {
        assert_eq!(
            reconnect_delay(0).as_millis(),
            Duration::from_secs(3).as_millis()
        );
        // 1.6^1 在浮点里不是精确的 4.8，按毫秒容差比。
        assert!((reconnect_delay(1).as_millis() as i64 - 4800).abs() <= 1);
        assert_eq!(reconnect_delay(20), Duration::from_secs(30));
        for attempt in 0..40 {
            let delay = reconnect_delay(attempt);
            assert!(delay >= Duration::from_secs(3) && delay <= Duration::from_secs(30));
        }
    }

    /// 访客 id 必须是 19 位、以 7319 开头（与页面上的身份同量级）。
    #[test]
    fn guest_uid_is_nineteen_digits() {
        for _ in 0..20 {
            let uid = new_guest_uid();
            assert_eq!(uid.len(), 19, "{uid}");
            assert!(uid.starts_with("7319"), "{uid}");
        }
    }

    /// 缓冲满时丢最老的、保最新的，且不超过上限。
    #[test]
    fn buffer_keeps_newest_and_is_bounded() {
        let channel = LiveChannel {
            room_id: "1".into(),
            web_rid: "1".into(),
            stop: Arc::new(AtomicBool::new(false)),
            buffer: Arc::new(Mutex::new(Vec::new())),
            status: Arc::new(Mutex::new(WsStatus::default())),
        };
        for i in 0..(BUFFER_LIMIT as u64 + 10) {
            channel.push(vec![LiveMessage {
                id: i,
                text: format!("m{i}"),
                ..Default::default()
            }]);
        }
        let out = channel.drain();
        assert_eq!(out.len(), BUFFER_LIMIT);
        assert_eq!(out.last().map(|m| m.id), Some(BUFFER_LIMIT as u64 + 9));
        assert!(channel.drain().is_empty(), "drain 要清空");
    }
}
