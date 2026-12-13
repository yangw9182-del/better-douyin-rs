//! 最小可用的 Socket.IO v5 / Engine.IO v4 服务端（仅 polling 传输）。
//!
//! 前端 `frontend/src/lib/tauri.ts` 用 `window.io({transports:[...]})` 订阅
//! `im_status` / `im_message` 等事件。Rust 版没有 Python 的 python-socketio，
//! 这里手写握手与事件推送，前端在 `index.html` 里把 SOCKET_TRANSPORTS 固定为
//! `["polling"]`，因此不必实现 WebSocket 传输。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::api::SharedState;

const PING_INTERVAL_MS: u64 = 25_000;
const PING_TIMEOUT_MS: u64 = 20_000;
const POLL_TIMEOUT: Duration = Duration::from_millis(20_000);

/// 单会话待发包上限。
///
/// ★ 2026-12-13 巡检：原来 `queue` 是 `Vec::push` 且**没有任何上限**。前端页面被
/// 挂起/最小化（Chrome 会暂停长轮询）时不再来取包，而后端私信推送照常在
/// `emit` 里入队 —— 一个不轮询的会话可以无限攒 `im_message`，每条都是完整
/// JSON，越攒越大。超出上限时丢最老的、保最新的：通知类事件的价值随时间递减，
/// 保头丢尾只会让用户看到一堆过期消息而最新那条迟迟不出现。
const MAX_QUEUE: usize = 512;

/// 会话多久没来轮询就判定为死会话。
///
/// 页面刷新/关闭时 Socket.IO 客户端不保证发出 `41`（标签页直接被杀就没有），
/// 于是会话对象留在表里。见 [`Hub::reap`]。
const SESSION_IDLE_MS: i64 = 5 * 60 * 1000;

/// 会话表上限。超出后按 `last_seen` 从旧到新回收。
const MAX_SESSIONS: usize = 64;

/// `emit` 时判定「死会话太多、值得清一次」的余量。
const REAP_SLACK: usize = 4;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct Session {
    queue: Mutex<Vec<String>>,
    notify: Notify,
    connected: AtomicBool,
    closed: AtomicBool,
    /// 最近一次被轮询/发送的时间（毫秒）。0 表示刚建还没人碰。
    last_seen_ms: AtomicI64,
}

impl Session {
    fn touch(&self) {
        self.last_seen_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn push(&self, packet: String) {
        if let Ok(mut queue) = self.queue.lock() {
            if queue.len() >= MAX_QUEUE {
                // 保最新的：丢掉最老的 `len + 1 - MAX_QUEUE` 条。
                let excess = queue.len() + 1 - MAX_QUEUE;
                queue.drain(..excess);
            }
            queue.push(packet);
        }
        // ★ 2026-12-13 巡检：这里原来是 `notify_waiters()`，会丢唤醒。
        // `notify_waiters` 只叫**已经注册**的 waiter，不存 permit。长轮询的形状是
        //   drain() → (空) → notified().await
        // 如果 push 恰好落在 drain 与 notified() 之间，`notify_waiters` 只是在
        // 计数器上加一（当时没有 waiter），紧接着创建的 `Notified` 把新计数一并
        // 记住，于是它永远不会被唤醒 —— 消息已经进队列了，但要等满 20 秒
        // `POLL_TIMEOUT` 回一个 engine ping、前端再来一轮才拿到。私信通知延迟
        // 20 秒就是这个形态。
        // `notify_one()` 在没有 waiter 时会**存一个 permit**，下一次
        // `notified().await` 立刻返回，竞态窗口被彻底关掉。同一 session 本来就
        // 只允许一个长轮询在等（Engine.IO 语义），存 permit 不会丢事件。
        self.notify.notify_one();
    }

    fn drain(&self) -> Vec<String> {
        self.queue
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default()
    }
}

/// 事件广播中心：把后端事件推给所有已连接的浏览器会话。
pub struct Hub {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }
}

impl Hub {
    fn create(&self) -> (String, Arc<Session>) {
        let sid = random_sid();
        let session = Arc::new(Session::default());
        session.touch();
        if let Ok(mut sessions) = self.sessions.lock() {
            // 表满就先回收：死会话（见 `reap`）优先，其次按 `last_seen` 最旧的。
            if sessions.len() >= MAX_SESSIONS {
                let now = now_ms();
                sessions.retain(|_, s| {
                    s.connected.load(Ordering::Relaxed)
                        && !s.closed.load(Ordering::Relaxed)
                        && now - s.last_seen_ms.load(Ordering::Relaxed) <= SESSION_IDLE_MS
                });
                while sessions.len() >= MAX_SESSIONS {
                    let oldest = sessions
                        .iter()
                        .min_by_key(|(_, s)| s.last_seen_ms.load(Ordering::Relaxed))
                        .map(|(k, _)| k.clone());
                    match oldest {
                        Some(key) => {
                            sessions.remove(&key);
                        }
                        None => break,
                    }
                }
            }
            sessions.insert(sid.clone(), session.clone());
        }
        (sid, session)
    }

    fn get(&self, sid: &str) -> Option<Arc<Session>> {
        let session = self.sessions.lock().ok()?.get(sid).cloned()?;
        session.touch();
        Some(session)
    }

    /// 回收死会话（幂等，`emit` 时顺带调用）。
    ///
    /// ★ 2026-12-13 巡检：原来 `sessions` **只 insert 从不 remove**。标签页刷新、
    /// WebView 重载、页面被直接杀掉时客户端往往发不出 `41`，会话对象就永久留在表里
    /// —— 每个都还带着自己的 `queue`（未设上限，见 `MAX_QUEUE`）和 `Notify`。
    /// 反复刷新几次后会话数只增不减，`emit` 每次都要遍历全部死会话。
    fn reap(&self) {
        let now = now_ms();
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.retain(|_, s| {
                !s.closed.load(Ordering::Relaxed)
                    && now - s.last_seen_ms.load(Ordering::Relaxed) <= SESSION_IDLE_MS
            });
        }
    }

    /// 当前已握手的前端会话数（调试口用来确认「有没有人在听」）。
    pub fn session_count(&self) -> usize {
        self.sessions.lock().map(|map| map.len()).unwrap_or(0)
    }

    /// 广播一个 Socket.IO 事件（例如 `im_status`、`im_message`）。
    pub fn emit(&self, event: &str, payload: Value) {
        let packet = format!(
            "42{}",
            serde_json::to_string(&json!([event, payload])).unwrap_or_else(|_| "[]".into())
        );
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        let mut live = 0usize;
        for session in sessions {
            if session.connected.load(Ordering::Relaxed) && !session.closed.load(Ordering::Relaxed)
            {
                live += 1;
                session.push(packet.clone());
            }
        }
        // 顺手回收：没有活会话（页面早关了）或死会话攒到一定数量时清一次。
        if live == 0 || live + REAP_SLACK < self.session_count() {
            self.reap();
        }
    }

    pub fn connected(&self) -> bool {
        self.sessions
            .lock()
            .map(|map| {
                map.values()
                    .any(|s| s.connected.load(Ordering::Relaxed) && !s.closed.load(Ordering::Relaxed))
            })
            .unwrap_or(false)
    }
}

fn random_sid() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn engine_response(body: String) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=UTF-8"),
        )],
        body,
    )
        .into_response()
}

/// GET /socket.io/ —— 握手或长轮询。
async fn handle_get(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let sid = query.get("sid").cloned().unwrap_or_default();
    if sid.is_empty() {
        // 首次握手：EIO=4，只支持 polling。
        let (new_sid, _session) = state.hub.create();
        let handshake = json!({
            "sid": new_sid,
            "upgrades": [],
            "pingInterval": PING_INTERVAL_MS,
            "pingTimeout": PING_TIMEOUT_MS,
            "maxPayload": 1_000_000,
        });
        return engine_response(format!("0{handshake}"));
    }

    let Some(session) = state.hub.get(&sid) else {
        return engine_response(format!(
            "1{}",
            json!({"message": "Session ID unknown", "code": 1})
        ));
    };

    // 长轮询：有包立刻返回，否则最多等 20 秒。
    let deadline = tokio::time::Instant::now() + POLL_TIMEOUT;
    loop {
        let packets = session.drain();
        if !packets.is_empty() {
            let body = packets.join("\u{1e}");
            return engine_response(body);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            // 超时返回一个 engine ping，客户端会回 pong。
            return engine_response("2".to_string());
        }
        if tokio::time::timeout(remaining, session.notify.notified())
            .await
            .is_err()
        {
            return engine_response("2".to_string());
        }
    }
}

/// POST /socket.io/ —— 接收客户端包（握手确认、ping、事件）。
async fn handle_post(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    body: String,
) -> Response {
    let sid = query.get("sid").cloned().unwrap_or_default();
    let Some(session) = state.hub.get(&sid) else {
        return engine_response(format!(
            "1{}",
            json!({"message": "Session ID unknown", "code": 1})
        ));
    };

    for packet in body.split('\u{1e}') {
        if packet.is_empty() {
            continue;
        }
        // Engine.IO 心跳。
        if packet == "2" {
            session.push("3".to_string());
            continue;
        }
        // Socket.IO connect（命名空间 "/"）。
        if packet == "40" {
            session.connected.store(true, Ordering::Relaxed);
            session.push(format!("40{}", json!({"sid": sid})));
            // 连接成功立即告知私信通道现状，前端好友页据此显示状态。
            let connected = state.im_status.lock().map(|s| s.connected).unwrap_or(false);
            let message = state
                .im_status
                .lock()
                .map(|s| s.message.clone())
                .unwrap_or_default();
            if !message.is_empty() {
                session.push(format!(
                    "42{}",
                    json!(["im_status", {"connected": connected, "message": message}])
                ));
            }
            continue;
        }
        // 客户端主动 emit（如 subscribe），暂不需要处理。
        if packet.starts_with("42") {
            if let Ok(value) = serde_json::from_str::<Value>(&packet[2..]) {
                if let Some(event) = value.get(0).and_then(|v| v.as_str()) {
                    if event == "subscribe_im" {
                        session.connected.store(true, Ordering::Relaxed);
                    }
                }
            }
            continue;
        }
        if packet == "41" {
            session.connected.store(false, Ordering::Relaxed);
            session.closed.store(true, Ordering::Relaxed);
            continue;
        }
    }
    engine_response("ok".to_string())
}

/// 给所有已连接会话推一条「工程外」事件（不含状态缓存语义，纯广播）。
pub fn broadcast(hub: &Hub, event: &str, payload: Value) {
    hub.emit(event, payload);
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/socket.io/", get(handle_get).post(handle_post))
        .route("/socket.io", get(handle_get).post(handle_post))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 队列必须有上限，且超出时**保最新的**。
    ///
    /// 回归锁（2026-12-13）：原来 `queue` 无上限。页面被挂起不轮询时，
    /// `emit` 照样往队列里塞完整 JSON，攒到几百 MB 才会被发现。
    #[test]
    fn queue_is_capped_and_keeps_newest() {
        let session = Session::default();
        for i in 0..(MAX_QUEUE + 10) {
            session.push(format!("42[\"im_message\",{{\"n\":{i}}}]"));
        }
        let queue = session.drain();
        assert_eq!(queue.len(), MAX_QUEUE);
        // 最早的 10 条被丢掉，头是第 10 条，尾是最后一条。
        assert!(queue[0].contains("\"n\":10"), "头部应已丢最老的 10 条");
        let last = format!("\"n\":{}", MAX_QUEUE + 9);
        assert!(queue[MAX_QUEUE - 1].contains(&last), "尾部必须保留最新事件");
    }

    /// 关掉的会话必须被回收，不能只增不减。
    ///
    /// 回归锁（2026-12-13）：原来 `sessions` 只有 `insert`，页面刷新/被直接杀掉
    /// 时客户端发不出 `41`，会话对象永久滞留（还各带一个队列）。
    #[test]
    fn reap_drops_closed_and_idle_sessions() {
        let hub = Hub::default();
        let (live_sid, live) = hub.create();
        let (closed_sid, closed) = hub.create();
        let (idle_sid, idle) = hub.create();

        live.connected.store(true, Ordering::Relaxed);
        closed.closed.store(true, Ordering::Relaxed);
        // 造一个「很久没来轮询」的会话。
        idle.connected.store(true, Ordering::Relaxed);
        idle.last_seen_ms
            .store(now_ms() - SESSION_IDLE_MS - 1000, Ordering::Relaxed);

        assert_eq!(hub.session_count(), 3);
        hub.reap();
        assert_eq!(hub.session_count(), 1, "只该留下还活着的那个");
        assert!(hub.get(&live_sid).is_some());
        assert!(hub.get(&closed_sid).is_none());
        assert!(hub.get(&idle_sid).is_none());
    }

    /// 会话表有上限：反复握手不能把表撑大。
    #[test]
    fn session_table_is_bounded() {
        let hub = Hub::default();
        for _ in 0..(MAX_SESSIONS * 3) {
            hub.create();
        }
        assert!(
            hub.session_count() <= MAX_SESSIONS,
            "会话表必须被钳制在 {MAX_SESSIONS}，实际 {}",
            hub.session_count()
        );
    }

    /// `push` 必须存 permit，关掉 `drain → notified` 之间的丢唤醒窗口。
    ///
    /// 这个测试是异步的：先 push（此时没有任何 waiter），再 `notified()`。
    /// 用 `notify_waiters()` 时这里必然超时；`notify_one()` 会立刻返回。
    #[tokio::test]
    async fn push_wakes_a_later_poller() {
        let session = Arc::new(Session::default());
        session.push("42[\"im_status\",{}]".to_string());
        let waited = tokio::time::timeout(Duration::from_millis(200), session.notify.notified()).await;
        assert!(waited.is_ok(), "push 之后才开始的等待必须立刻被唤醒（permit 不能丢）");
        assert_eq!(session.drain().len(), 1);
    }
}
