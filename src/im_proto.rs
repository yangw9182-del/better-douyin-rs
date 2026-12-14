//! 抖音 IM 私信协议（手写 protobuf 编解码）。
//!
//! 抖音私信走的是 `imapi.douyin.com` 上的自定义 protobuf 帧，字段号与 Python 版
//! `src/api/douyin_im_proto.py` 保持一致（同协议同字段，才能互通）。

use base64::Engine;

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

fn key(field: u32, wire_type: u8) -> Vec<u8> {
    varint(((field as u64) << 3) | wire_type as u64)
}

fn int_field(field: u32, value: u64) -> Vec<u8> {
    let mut out = key(field, 0);
    out.extend(varint(value));
    out
}

fn bytes_field(field: u32, value: &[u8]) -> Vec<u8> {
    let mut out = key(field, 2);
    out.extend(varint(value.len() as u64));
    out.extend_from_slice(value);
    out
}

fn string_field(field: u32, value: &str) -> Vec<u8> {
    bytes_field(field, value.as_bytes())
}

// 给别的模块（直播 WS 的 ack 帧）拼 protobuf 用的公开入口。这里只是把内部
// writer 暴露出来，不新增实现 —— 编码规则必须只有一份。
pub fn proto_int(field: u32, value: u64) -> Vec<u8> {
    int_field(field, value)
}

pub fn proto_bytes(field: u32, value: &[u8]) -> Vec<u8> {
    bytes_field(field, value)
}

pub fn proto_string(field: u32, value: &str) -> Vec<u8> {
    string_field(field, value)
}

fn map_entry(field: u32, k: &str, v: &str) -> Vec<u8> {
    let mut inner = string_field(1, k);
    inner.extend(string_field(2, v));
    bytes_field(field, &inner)
}

fn packed_ints_field(field: u32, values: &[u64]) -> Vec<u8> {
    let mut inner = Vec::new();
    for value in values {
        inner.extend(varint(*value));
    }
    bytes_field(field, &inner)
}

/// IM 请求帧。
pub struct RequestParts<'a> {
    pub cmd: u32,
    pub sequence_id: u64,
    pub token: &'a str,
    pub ts_sign: &'a str,
    pub sdk_cert_b64: &'a str,
    pub request_sign: &'a str,
    pub body: &'a [u8],
    pub headers: &'a [(String, String)],
    pub sdk_version: &'a str,
    pub build_number: &'a str,
}

pub fn build_request(parts: &RequestParts<'_>) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend(int_field(1, parts.cmd as u64));
    payload.extend(int_field(2, parts.sequence_id));
    payload.extend(string_field(3, parts.sdk_version));
    payload.extend(string_field(4, parts.token));
    payload.extend(int_field(5, 3));
    payload.extend(int_field(6, 0));
    payload.extend(string_field(7, parts.build_number));
    payload.extend(bytes_field(8, parts.body));
    payload.extend(string_field(9, "0"));
    payload.extend(string_field(11, "douyin_pc"));
    for (k, v) in parts.headers {
        payload.extend(map_entry(15, k, v));
    }
    payload.extend(int_field(18, 4));
    payload.extend(string_field(21, "douyin_web"));
    payload.extend(string_field(22, "web_sdk"));
    payload.extend(string_field(23, parts.ts_sign));
    payload.extend(string_field(24, parts.sdk_cert_b64));
    if !parts.request_sign.is_empty() {
        payload.extend(string_field(25, parts.request_sign));
    }
    payload
}

/// `sdk_cert` 在帧里是 base64 文本再编码一次。
pub fn encode_sdk_cert(client_cert: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(client_cert.as_bytes())
}

// ---------- body 构造 ----------

pub fn create_conversation_body(to_uid: u64, my_uid: u64) -> Vec<u8> {
    let mut inner = int_field(1, 1);
    inner.extend(packed_ints_field(2, &[to_uid, my_uid]));
    bytes_field(609, &inner)
}

#[allow(clippy::too_many_arguments)]
pub fn send_message_body(
    conversation_id: &str,
    conversation_short_id: u64,
    ticket: &str,
    content: &str,
    client_message_id: &str,
    now_ms: u64,
    message_type: u32,
) -> Vec<u8> {
    let mut ext_client = string_field(1, "s:client_message_id");
    ext_client.extend(string_field(2, client_message_id));
    let mut ext_time = string_field(1, "s:stime");
    ext_time.extend(string_field(2, &now_ms.to_string()));
    let mut ext_mentions = string_field(1, "s:mentioned_users");
    ext_mentions.extend(string_field(2, ""));

    let mut inner = Vec::new();
    inner.extend(string_field(1, conversation_id));
    inner.extend(int_field(2, 1));
    inner.extend(int_field(3, conversation_short_id));
    inner.extend(string_field(4, content));
    inner.extend(bytes_field(5, &ext_mentions));
    inner.extend(bytes_field(5, &ext_client));
    inner.extend(bytes_field(5, &ext_time));
    inner.extend(int_field(6, message_type as u64));
    inner.extend(string_field(7, ticket));
    inner.extend(string_field(8, client_message_id));
    bytes_field(100, &inner)
}

pub fn get_user_message_body(cursor: i64) -> Vec<u8> {
    let mut cursor_inner = int_field(1, cursor.max(0) as u64);
    cursor_inner.extend(int_field(3, 0));
    let mut status = int_field(1, 0);
    status.extend(int_field(2, 0));
    cursor_inner.extend(bytes_field(4, &status));
    bytes_field(128, &cursor_inner)
}

pub fn get_by_conversation_body(
    conversation_id: &str,
    conversation_short_id: u64,
    conversation_type: u32,
    cursor: i64,
    count: u32,
) -> Vec<u8> {
    let mut inner = Vec::new();
    inner.extend(string_field(1, conversation_id));
    inner.extend(int_field(2, conversation_type as u64));
    inner.extend(int_field(3, conversation_short_id));
    inner.extend(int_field(4, 1));
    if cursor > 0 {
        inner.extend(int_field(5, cursor as u64));
    }
    inner.extend(int_field(6, count.clamp(1, 100) as u64));
    bytes_field(301, &inner)
}

/// 置顶 / 取消置顶（cmd 921）的**完整帧**。
///
/// ★ 2026-11-29 实测：`v1/conversation/set_setting_info` 只收完整 IM 帧（cmd + 19 条
/// header map 等），只发 body 时浏览器侧表现为 `TypeError: Failed to fetch`
/// （服务端错误响应没有 CORS 头，页面拿不到原因）；同样帧带全 header 就回 `OK`。
pub fn set_setting_info_frame(
    conversation_id: &str,
    conversation_short_id: u64,
    conversation_type: u32,
    stick_top: bool,
    headers: &[(String, String)],
) -> Vec<u8> {
    let body = set_setting_info_body(
        conversation_id,
        conversation_short_id,
        conversation_type,
        stick_top,
    );
    let parts = RequestParts {
        cmd: 921,
        sequence_id: 10_000
            + (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_millis() as u64)
                .unwrap_or(0)
                % 1000),
        token: "",
        ts_sign: "",
        sdk_cert_b64: "",
        request_sign: "",
        body: &body,
        headers,
        sdk_version: "0.1.8",
        build_number: "0d50935:feat/pc-im-group",
    };
    build_request(&parts)
}

/// 置顶 / 取消置顶会话（cmd 921）的 body。
///
/// ★ 2026-11-29 实测（`_probe_pin_flip.py`）：外层帧的 field 8 里还要再套一层
/// `field 921`（与 cmd 号相同的包装层），否则服务端回
/// `SetConversationCoreInfoBody is nil` 且置顶不生效。内层字段：
/// `1 conversation_id`、`2 conversation_short_id`、`3 conversation_type`、
/// `4 stick_top`（1 = 置顶，0 = 取消）。
pub fn set_setting_info_body(
    conversation_id: &str,
    conversation_short_id: u64,
    conversation_type: u32,
    stick_top: bool,
) -> Vec<u8> {
    let mut inner = Vec::new();
    inner.extend(string_field(1, conversation_id));
    inner.extend(int_field(2, conversation_short_id));
    inner.extend(int_field(3, conversation_type as u64));
    inner.extend(int_field(4, if stick_top { 1 } else { 0 }));
    bytes_field(921, &inner)
}

// ---------- 解析 ----------

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Varint(u64),
    Bytes(usize, usize),
    /// wire type 1：64 位定长（`fixed64` / `double`）。存原始 8 字节的区间。
    Fixed64(usize, usize),
    /// wire type 5：32 位定长（`fixed32` / `float`）。存原始 4 字节的区间。
    Fixed32(usize, usize),
}

/// 解析出的字段表：字段号 -> 出现顺序的取值切片引用。
pub struct Fields {
    entries: Vec<(u32, Field)>,
    buf: Vec<u8>,
}

impl Fields {
    pub fn parse(data: &[u8]) -> Self {
        let mut entries = Vec::new();
        let mut index = 0usize;
        while index < data.len() {
            let (tag, next) = read_varint(data, index);
            index = next;
            let field = (tag >> 3) as u32;
            let wire = (tag & 0x07) as u8;
            match wire {
                0 => {
                    let (value, next) = read_varint(data, index);
                    index = next;
                    entries.push((field, Field::Varint(value)));
                }
                2 => {
                    let (len, next) = read_varint(data, index);
                    index = next;
                    let end = index.saturating_add(len as usize).min(data.len());
                    entries.push((field, Field::Bytes(index, end)));
                    index = end;
                }
                // ★ 2026-12-14：补上 wire 1 / 5。
                //
                // 原来 here 是 `_ => break` —— 遇到定长字段就**整条消息停止解析**，
                // 后面所有字段全部丢失。私信自己的帧里恰好不出现这两种 wire，所以
                // 一直没暴露；但直播推送（`/webcast/im/fetch/`、WS 帧）的 protobuf
                // 里 double/float 很常见，一旦命中就等于「解析出半条消息」。
                // 参考项目 `internal/dy/im.go:52` 的 `fields()` 对 1/5 是跳过并继续。
                1 => {
                    // 64 位定长：8 字节。
                    if index + 8 > data.len() {
                        break;
                    }
                    entries.push((field, Field::Fixed64(index, index + 8)));
                    index += 8;
                }
                5 => {
                    // 32 位定长：4 字节。
                    if index + 4 > data.len() {
                        break;
                    }
                    entries.push((field, Field::Fixed32(index, index + 4)));
                    index += 4;
                }
                // wire 3/4（已废弃的 group 起止）和 6/7 非法值：无从判断边界，只能停。
                _ => break,
            }
        }
        Self {
            entries,
            buf: data.to_vec(),
        }
    }

    pub fn first_int(&self, field: u32) -> u64 {
        for (f, value) in &self.entries {
            if *f == field {
                if let Field::Varint(v) = value {
                    return *v;
                }
            }
        }
        0
    }

    pub fn first_bytes(&self, field: u32) -> &[u8] {
        for (f, value) in &self.entries {
            if *f == field {
                if let Field::Bytes(start, end) = value {
                    return &self.buf[*start..*end];
                }
            }
        }
        &[]
    }

    pub fn first_string(&self, field: u32) -> String {
        String::from_utf8_lossy(self.first_bytes(field)).into_owned()
    }

    /// 诊断用：报告某字段在原始 wire 上的编码类型。
    pub fn wire_type_of(&self, field: u32) -> &'static str {
        for (f, value) in &self.entries {
            if *f == field {
                return match value {
                    Field::Varint(_) => "varint",
                    Field::Bytes(_, _) => "bytes",
                    Field::Fixed64(_, _) => "fixed64",
                    Field::Fixed32(_, _) => "fixed32",
                };
            }
        }
        "absent"
    }

    /// 读取「可能是 varint、也可能是 bytes」的整型字段并渲染成十进制字符串。
    ///
    /// 用途：uid 类字段（如消息体的 field 7 sender）在不同接口/版本里编码未必一致。
    /// 实测桌面端推送的 field 7 是 **varint**（`BD_IM_TRACE=1` 可复核），但这种
    /// 「只认一种 wire 类型、否则静默返回 0」的写法一旦遇到 bytes 编码就会让 uid
    /// 变成 "0" 并连带让各种比较失效，因此这里两种都认，避免再次出现静默退化。
    pub fn first_int_or_string(&self, field: u32) -> String {
        for (f, value) in &self.entries {
            if *f != field {
                continue;
            }
            match value {
                Field::Varint(v) => return v.to_string(),
                Field::Bytes(start, end) => {
                    let raw = &self.buf[*start..*end];
                    let text = String::from_utf8_lossy(raw).trim().to_string();
                    if !text.is_empty() {
                        return text;
                    }
                    return "0".to_string();
                }
                // 定长整型按小端读成十进制，语义上仍是「一个整数」。
                Field::Fixed64(start, end) => {
                    return self.le_int(*start, *end).to_string();
                }
                Field::Fixed32(start, end) => {
                    return self.le_int(*start, *end).to_string();
                }
            }
        }
        "0".to_string()
    }

    pub fn all_bytes(&self, field: u32) -> Vec<&[u8]> {
        let mut out = Vec::new();
        for (f, value) in &self.entries {
            if *f == field {
                if let Field::Bytes(start, end) = value {
                    out.push(&self.buf[*start..*end]);
                }
            }
        }
        out
    }

    pub fn all_strings(&self, field: u32) -> Vec<String> {
        self.all_bytes(field)
            .into_iter()
            .map(|raw| String::from_utf8_lossy(raw).into_owned())
            .collect()
    }

    /// 按出现顺序遍历全部字段（字段号 + 值引用）。
    ///
    /// 直播推送解码要用这个而不是 `first_*`/`all_*`：既要读到**重复**的同号字段，
    /// 又要区分同一字段号是按 wire 0 还是 wire 2 出现的 —— 参考项目
    /// `live_messages.go` 的徽章顺序就依赖这个差别（`case 2` 里 `f.raw == nil`
    /// 才算单个 varint，否则按 packed 解）。
    pub fn entries(&self) -> &[(u32, Field)] {
        &self.entries
    }

    /// 取字段的字节内容（wire 2）；其它 wire 类型返回空切片。
    pub fn bytes_of(&self, field: &Field) -> &[u8] {
        match field {
            Field::Bytes(start, end) => &self.buf[*start..*end],
            _ => &[],
        }
    }

    /// 取字段的整数值：varint 直接给；定长（wire 1/5）按小端读；bytes 不做转换。
    pub fn int_of(&self, field: &Field) -> u64 {
        match field {
            Field::Varint(v) => *v,
            Field::Fixed64(start, end) | Field::Fixed32(start, end) => self.le_int(*start, *end),
            Field::Bytes(_, _) => 0,
        }
    }

    /// 把 `buf[start..end]` 当小端无符号整数读（wire 1/5 定长字段用）。
    fn le_int(&self, start: usize, end: usize) -> u64 {
        let mut value = 0u64;
        for (i, byte) in self.buf[start..end].iter().enumerate().take(8) {
            value |= (*byte as u64) << (8 * i);
        }
        value
    }
}

fn read_varint(data: &[u8], mut index: usize) -> (u64, usize) {
    let mut shift = 0u32;
    let mut value = 0u64;
    while index < data.len() {
        let byte = data[index];
        index += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte < 0x80 {
            return (value, index);
        }
        shift += 7;
        if shift > 63 {
            break;
        }
    }
    (value, index)
}

/// 一条私信消息。
#[derive(Debug, Clone, Default)]
pub struct ImMessage {
    pub conversation_id: String,
    pub conversation_short_id: u64,
    pub conversation_type: u64,
    pub server_message_id: u64,
    pub index_in_conversation: u64,
    pub sender: String,
    pub content: String,
    pub raw_content: String,
    pub message_type: u64,
    pub create_time: i64,
}

pub fn parse_message_body(data: &[u8]) -> ImMessage {
    let fields = Fields::parse(data);
    let mut ext: Vec<(String, String)> = Vec::new();
    for field in [9u32, 15u32] {
        for raw in fields.all_bytes(field) {
            let entry = Fields::parse(raw);
            let k = entry.first_string(1);
            let v = entry.first_string(2);
            if !k.is_empty() {
                ext.push((k, v));
            }
        }
    }
    let mut create_time = fields.first_int(9) as i64;
    if create_time == 0 {
        for (k, v) in &ext {
            if k == "s:server_message_create_time" || k == "server_message_create_time" {
                create_time = v.parse::<i64>().unwrap_or(0);
                break;
            }
        }
    }
    if create_time == 0 {
        let version = fields.first_int(12) as i64;
        if version > 0 && version < 10_000_000_000 {
            create_time = version * 1000;
        } else {
            create_time = version;
        }
    }
    ImMessage {
        conversation_id: fields.first_string(1),
        conversation_type: fields.first_int(2),
        server_message_id: fields.first_int(3),
        index_in_conversation: fields.first_int(4),
        conversation_short_id: fields.first_int(5),
        message_type: fields.first_int(6),
        sender: {
            // 诊断：BD_IM_TRACE=1 时打印字段 7 的真实 wire 编码，用于确认线上到底是
            // varint 还是 bytes。只打印不改变行为。
            if std::env::var("BD_IM_TRACE").as_deref() == Ok("1") {
                eprintln!(
                    "[im-trace] field7 wire={} value={:?}",
                    fields.wire_type_of(7),
                    fields.first_int_or_string(7)
                );
            }
            fields.first_int_or_string(7)
        },
        content: fields.first_string(8),
        create_time,
        raw_content: fields.first_string(8),
    }
}

#[derive(Debug, Default)]
pub struct ConversationInfo {
    pub conversation_id: String,
    pub conversation_short_id: u64,
    pub conversation_type: u64,
    pub ticket: String,
}

fn parse_conversation_info(data: &[u8]) -> ConversationInfo {
    let fields = Fields::parse(data);
    ConversationInfo {
        conversation_id: fields.first_string(1),
        conversation_short_id: fields.first_int(2),
        conversation_type: fields.first_int(3),
        ticket: fields.first_string(4),
    }
}

fn conversation_list(data: &[u8]) -> Vec<ConversationInfo> {
    let fields = Fields::parse(data);
    let mut out = Vec::new();
    for raw in fields.all_bytes(1) {
        let item = parse_conversation_info(raw);
        if !item.conversation_id.is_empty() {
            out.push(item);
        }
    }
    out
}

/// IM 响应帧。
#[derive(Debug, Default)]
pub struct ImResponse {
    pub cmd: u64,
    pub sequence_id: u64,
    pub error_desc: String,
    pub message: String,
    pub messages: Vec<ImMessage>,
    pub next_cursor: i64,
    pub has_more: bool,
    pub conversation: Option<ConversationInfo>,
    pub ack_message: Option<ImMessage>,
}

impl ImResponse {
    pub fn ok(&self) -> bool {
        self.error_desc.is_empty()
            && (self.message.is_empty()
                || self.message.eq_ignore_ascii_case("ok")
                || self.message.eq_ignore_ascii_case("success"))
    }
}

pub fn parse_response(data: &[u8]) -> ImResponse {
    let fields = Fields::parse(data);
    let cmd = fields.first_int(1);
    let mut out = ImResponse {
        cmd,
        sequence_id: fields.first_int(2),
        error_desc: fields.first_string(3),
        message: fields.first_string(4),
        ..Default::default()
    };

    let body_raw = fields.first_bytes(6);
    if body_raw.is_empty() {
        return out;
    }
    let body = Fields::parse(body_raw);

    if let Some(raw) = body.first_bytes_opt(301) {
        let messages = Fields::parse(raw);
        out.messages = messages
            .all_bytes(1)
            .into_iter()
            .map(parse_message_body)
            .collect();
        out.next_cursor = messages.first_int(2) as i64;
        if out.next_cursor == 0 {
            out.next_cursor = messages.first_int(3) as i64;
        }
        out.has_more = messages.first_int(4) != 0 || messages.first_int(6) != 0;
        return out;
    }
    if let Some(raw) = body.first_bytes_opt(128) {
        let messages = Fields::parse(raw);
        out.messages = messages
            .all_bytes(1)
            .into_iter()
            .map(parse_message_body)
            .collect();
        out.next_cursor = messages.first_int(2) as i64;
        out.has_more = messages.first_int(4) != 0;
        return out;
    }
    if let Some(raw) = body.first_bytes_opt(500) {
        let notify = Fields::parse(raw);
        let message_raw = notify.first_bytes(5);
        if !message_raw.is_empty() {
            out.ack_message = Some(parse_message_body(message_raw));
        }
        return out;
    }
    if let Some(raw) = body.first_bytes_opt(609) {
        let list = conversation_list(raw);
        out.conversation = list.into_iter().next();
        return out;
    }
    if cmd == 128 || cmd == 301 {
        let messages = Fields::parse(body_raw);
        out.messages = messages
            .all_bytes(1)
            .into_iter()
            .map(parse_message_body)
            .collect();
    }
    out
}

impl Fields {
    fn first_bytes_opt(&self, field: u32) -> Option<&[u8]> {
        for (f, value) in &self.entries {
            if *f == field {
                if let Field::Bytes(start, end) = value {
                    return Some(&self.buf[*start..*end]);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        assert_eq!(varint(0), vec![0]);
        assert_eq!(varint(127), vec![127]);
        assert_eq!(varint(128), vec![0x80, 1]);
        assert_eq!(varint(300), vec![0xac, 2]);
    }

    /// 回归锁：定长 wire（1/5）不得截断解析。
    ///
    /// 参考项目 `internal/dy/im.go:52` 的 `fields()` 对 wire 1/5 是「读够字节跳过、
    /// 继续解析后面的字段」。我们原来是 `_ => break`，遇到 double/float 就把**后面
    /// 所有字段全丢掉**。直播推送的 protobuf 里这两种 wire 很常见（如礼物价格、
    /// 进度条时间戳），这条锁保证以后不会再退回去。
    #[test]
    fn fixed_width_wires_do_not_stop_parsing() {
        let mut body = int_field(1, 7);
        // wire 1：64 位定长，值 0x0102030405060708（小端）。
        body.extend(key(2, 1));
        body.extend([8u8, 7, 6, 5, 4, 3, 2, 1]);
        // wire 5：32 位定长，值 0x0a0b0c0d。
        body.extend(key(3, 5));
        body.extend([13u8, 12, 11, 10]);
        // 定长之后的字段必须还能读到。
        body.extend(string_field(4, "after"));

        let fields = Fields::parse(&body);
        assert_eq!(fields.first_int(1), 7);
        assert_eq!(fields.wire_type_of(2), "fixed64");
        assert_eq!(fields.wire_type_of(3), "fixed32");
        assert_eq!(fields.first_string(4), "after");
        // 小端读出来应该是原样的大小端反转。
        assert_eq!(fields.first_int_or_string(2), 0x0102030405060708u64.to_string());
        assert_eq!(fields.first_int_or_string(3), 0x0a0b0c0du64.to_string());
    }

    /// 定长字段被截断（字节不够）时必须停下来，不能越界读。
    #[test]
    fn truncated_fixed_width_stops_safely() {
        let mut body = int_field(1, 7);
        body.extend(key(2, 1));
        body.extend([1u8, 2, 3]); // 只给了 3 字节，不足 8
        let fields = Fields::parse(&body);
        assert_eq!(fields.first_int(1), 7);
        assert_eq!(fields.wire_type_of(2), "absent");
    }

    #[test]
    fn create_conversation_body_has_field_609() {
        let body = create_conversation_body(111, 222);
        let fields = Fields::parse(&body);
        assert!(!fields.first_bytes(609).is_empty());
    }

    #[test]
    fn parse_message_reads_text_and_sender() {
        let mut inner = Vec::new();
        inner.extend(string_field(1, "conv-1"));
        inner.extend(int_field(2, 1));
        inner.extend(int_field(3, 42));
        inner.extend(int_field(5, 777));
        inner.extend(int_field(7, 12345));
        inner.extend(string_field(8, "hello"));
        inner.extend(int_field(9, 1700000000000));
        let mut body = bytes_field(301, &bytes_field(1, &inner));
        body.extend(int_field(2, 0));
        let mut frame = int_field(1, 301);
        frame.extend(bytes_field(6, &body));
        let parsed = parse_response(&frame);
        assert_eq!(parsed.messages.len(), 1);
        assert_eq!(parsed.messages[0].content, "hello");
        assert_eq!(parsed.messages[0].sender, "12345");
        assert_eq!(parsed.messages[0].create_time, 1_700_000_000_000);
    }

    /// 线上推送里 sender 常以十进制字符串的 bytes 编码出现（不是 varint）。
    /// 旧的 `first_int(7).to_string()` 在这种情况下静默返回 "0"，自己发的消息就过滤不掉。
    #[test]
    fn parse_message_reads_bytes_encoded_sender() {
        let mut inner = Vec::new();
        inner.extend(string_field(1, "conv-2"));
        inner.extend(int_field(2, 1));
        inner.extend(int_field(3, 43));
        inner.extend(string_field(7, "4254423470322595"));
        inner.extend(string_field(8, "echo"));
        inner.extend(int_field(9, 1700000000000));
        let mut body = bytes_field(301, &bytes_field(1, &inner));
        body.extend(int_field(2, 0));
        let mut frame = int_field(1, 301);
        frame.extend(bytes_field(6, &body));
        let parsed = parse_response(&frame);
        assert_eq!(parsed.messages.len(), 1);
        assert_eq!(parsed.messages[0].content, "echo");
        assert_eq!(parsed.messages[0].sender, "4254423470322595");
    }

    /// varint 与 bytes 两种编码都必须渲染出同样的十进制 uid。
    #[test]
    fn sender_reader_accepts_both_encodings() {
        let mut varint_msg = Vec::new();
        varint_msg.extend(int_field(7, 42));
        let f1 = Fields::parse(&varint_msg);
        assert_eq!(f1.first_int_or_string(7), "42");

        let mut bytes_msg = Vec::new();
        bytes_msg.extend(string_field(7, "42"));
        let f2 = Fields::parse(&bytes_msg);
        assert_eq!(f2.first_int_or_string(7), "42");

        // 带空白的 bytes 也要收敛掉
        let mut padded = Vec::new();
        padded.extend(string_field(7, "  42  "));
        let f3 = Fields::parse(&padded);
        assert_eq!(f3.first_int_or_string(7), "42");
    }
}
