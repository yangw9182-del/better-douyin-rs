//! 最小可用的 Socket.IO v5 / Engine.IO v4 服务端（仅 polling 传输）。
//!
//! 前端 `frontend/src/lib/tauri.ts` 用 `window.io({transports:[...]})` 订阅
//! `im_status` / `im_message` 等事件。Rust 版没有 Python 的 python-socketio，
//! 这里手写握手与事件推送，前端在 `index.html` 里把 SOCKET_TRANSPORTS 固定为
//! `["polling"]`，因此不必实现 WebSocket 传输。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Default)]
struct Session {
    queue: Mutex<Vec<String>>,
    notify: Notify,
    connected: AtomicBool,
    closed: AtomicBool,
}

impl Session {
    fn push(&self, packet: String) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push(packet);
        }
        self.notify.notify_waiters();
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
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.insert(sid.clone(), session.clone());
        }
        (sid, session)
    }

    fn get(&self, sid: &str) -> Option<Arc<Session>> {
        self.sessions.lock().ok()?.get(sid).cloned()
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
        for session in sessions {
            if session.connected.load(Ordering::Relaxed) && !session.closed.load(Ordering::Relaxed)
            {
                session.push(packet.clone());
            }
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
