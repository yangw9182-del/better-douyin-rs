//! 抖音直播：房间流地址、弹幕轮询、礼物/福袋、分类分区。
//!
//! 端口来源是参考项目 `internal/dy/live_*.go`（7 个文件共 1979 行）。这里刻意分成
//! 两层：
//! - **纯函数**（protobuf 解码、流地址解析、分类解析）不碰网络，全部带单测，测试向量
//!   直接取自参考项目 `live_messages_test.go` / `live_poll_test.go`，可以离线验证；
//! - **异步函数**只负责拼 query、签名、发请求，逻辑尽量薄。
//!
//! 之所以先做这一块：这是我们此前**完全没有**的能力（0 行），而它需要的 a_bogus 已经
//! 用浏览器 oracle 逐字节验证过（见 `src/sign.rs`），是当前性价比最高的一块新增。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::http::{DouyinClient, UA};
use crate::im_proto::{Field, Fields, proto_bytes, proto_int, proto_string};
use crate::sign;

pub const LIVE_ORIGIN: &str = "https://live.douyin.com";

/// 参考项目 `client.go:3253` 的 `liveWebQuery`：live 站点所有接口的公共参数。
const LIVE_WEB_QUERY: &str = "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN";

/// 参考项目 `client.go:3151`：匿名访客固定带的 `__ac_nonce`（不是随机值，
/// 页面自己也是这个常量，换成随机串反而是异常特征）。
const AC_NONCE: &str = "__ac_nonce=0123407cc00a9e438deb4";

const ALNUM_TOKEN: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// 单次推送最大 4 MiB（参考项目同值）：超过就是异常，不能无限读。
const LIVE_DECODE_LIMIT: usize = 4 << 20;

// ────────────────────────────── 数据结构 ──────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveBadge {
    pub kind: u64,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveLottery {
    pub id: u64,
    /// 0 表示「已结束/没有进行中的福袋」。
    pub draw_at: i64,
    pub prize: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveMessage {
    pub id: u64,
    pub user: String,
    pub text: String,
    pub gift_count: u64,
    pub badges: Vec<LiveBadge>,
    pub lottery: LiveLottery,
}

#[derive(Debug, Clone, Default)]
pub struct LiveStream {
    pub name: String,
    pub sdk_key: String,
    pub url: String,
    pub backup_url: String,
    pub flv: String,
    pub backup_flv: String,
    pub codec: String,
    pub h264: bool,
    pub level: i64,
}

#[derive(Debug, Clone, Default)]
pub struct LiveRoomInfo {
    pub room_id: String,
    pub web_rid: String,
    pub owner_id: String,
    /// 主播 `sec_uid`：卡片点进主页要用，`owner_id` 是数值 uid，不可互换。
    pub sec_uid: String,
    pub author: String,
    pub title: String,
    pub viewers: String,
    pub cover: String,
    pub avatar: String,
    pub hls: String,
    pub h264_hls: String,
    pub default_quality: String,
    pub ended: bool,
    pub streams: Vec<LiveStream>,
}

impl LiveRoomInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "room_id": self.room_id,
            "web_rid": self.web_rid,
            "owner_id": self.owner_id,
            "sec_uid": self.sec_uid,
            "author": self.author,
            "title": self.title,
            "viewers": self.viewers,
            "cover": self.cover,
            "avatar": self.avatar,
            "hls": self.hls,
            "h264_hls": self.h264_hls,
            "default_quality": self.default_quality,
            "ended": self.ended,
            "streams": self.streams.iter().map(|s| json!({
                "name": s.name,
                "sdk_key": s.sdk_key,
                "url": s.url,
                "backup_url": s.backup_url,
                "flv": s.flv,
                "backup_flv": s.backup_flv,
                "codec": s.codec,
                "h264": s.h264,
                "level": s.level,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct LivePartition {
    pub id: String,
    pub kind: i64,
    pub title: String,
}

#[derive(Debug, Clone, Default)]
pub struct LiveCategory {
    pub partition: LivePartition,
    pub children: Vec<LiveCategory>,
}

impl LiveCategory {
    pub fn to_json(&self) -> Value {
        json!({
            "partition": {
                "id_str": self.partition.id,
                "type": self.partition.kind,
                "title": self.partition.title,
            },
            "sub_partition": self.children.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
        })
    }
}

// ────────────────────────────── 弹幕解码 ──────────────────────────────

/// 一帧推送解出来的东西：消息 + （需要时）必须回给抖音的 ack 帧。
///
/// ack 不是可选的礼貌：`Response.field9 != 0` 时服务端会**一直重发**同一批消息直到
/// 收到 ack（参考项目 `live_ws.go:93` 的注释与 `live_upgrade_test.go` 的断言）。
pub struct PushFrame {
    pub messages: Vec<LiveMessage>,
    pub ack: Option<Vec<u8>>,
}

/// 解一帧推送（`/webcast/im/fetch/` 响应体或 WS 二进制帧都走这里）。
pub fn decode_push_frame(frame: &[u8]) -> Result<PushFrame, String> {
    let push = Fields::parse(frame);
    let data = match field_bytes(&push, 8) {
        Some(raw) if !raw.is_empty() => raw.to_vec(),
        // 心跳或应答：没有消息体。
        _ => {
            return Ok(PushFrame {
                messages: Vec::new(),
                ack: None,
            });
        }
    };
    let data = if data.starts_with(&[0x1f, 0x8b]) {
        gunzip_limited(&data).map_err(|e| format!("直播推送解压失败: {e}"))?
    } else {
        data
    };
    let batch = Fields::parse(&data);
    // ack PushFrame：field 2 = 本帧 log_id，field 7 = "ack"，field 8 = 本批 internal_ext。
    let ack = if field_int(&batch, 9) != 0 {
        Some(ack_frame(
            field_int(&push, 2),
            field_bytes(&batch, 5).unwrap_or(&[]),
        ))
    } else {
        None
    };
    Ok(PushFrame {
        messages: decode_batch(&batch),
        ack,
    })
}

/// ack 帧：`field 2 = log_id`、`field 7 = "ack"`、`field 8 = internal_ext`。
///
/// 单独抽出来是因为它只依赖两个已解出的值，不碰网络，可以离线断言（编码规则
/// 全仓库只有这一份，WS 那一路也必须用它）。
pub fn ack_frame(log_id: u64, internal_ext: &[u8]) -> Vec<u8> {
    let mut out = proto_int(2, log_id);
    out.extend(proto_string(7, "ack"));
    out.extend(proto_bytes(8, internal_ext));
    out
}

/// 只要消息的入口（轮询路径与单测用；WS 路径要 ack，用 [`decode_push_frame`]）。
#[allow(dead_code)]
pub fn live_messages(frame: &[u8]) -> Result<Vec<LiveMessage>, String> {
    decode_push_frame(frame).map(|push| push.messages)
}

fn gunzip_limited(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut decoder = flate2::read::GzDecoder::new(data);
    {
        let mut limited = (&mut decoder).take(LIVE_DECODE_LIMIT as u64 + 1);
        limited
            .read_to_end(&mut out)
            .map_err(|e| e.to_string())?;
    }
    if out.len() > LIVE_DECODE_LIMIT {
        return Err("解压后超过 4 MiB 上限".to_string());
    }
    Ok(out)
}

fn decode_batch(batch: &Fields) -> Vec<LiveMessage> {
    let mut out = Vec::new();
    for (num, value) in batch.entries() {
        if *num != 1 {
            continue;
        }
        let raw = match value {
            Field::Bytes(_, _) => batch.bytes_of(value),
            _ => continue,
        };
        let msg = Fields::parse(raw);
        let kind = field_string(&msg, 1);
        match kind.as_str() {
            "WebcastChatMessage"
            | "WebcastGiftMessage"
            | "WebcastLotteryEventMessage"
            | "WebcastLotteryEventNewMessage"
            | "WebcastLotteryDrawResultEventMessage" => {}
            _ => continue,
        }
        let payload = match field_bytes(&msg, 2) {
            Some(raw) => Fields::parse(raw),
            None => continue,
        };
        // 消息自身的 ID 在它自己的 Common（payload.field1.field2）里；信封的 field 3
        // 是这一批推送独有的，发送回执里给的是前者（参考项目 #17）。
        let common = field_bytes(&payload, 1)
            .map(Fields::parse)
            .unwrap_or_else(|| Fields::parse(&[]));
        let mut message = LiveMessage {
            id: {
                let own = field_int(&common, 2);
                if own != 0 { own } else { field_int(&msg, 3) }
            },
            ..Default::default()
        };
        // 文本只认**合法 UTF-8**（参考项目用 `utf8.ValidString` 挡掉乱码帧）。
        // 不能先 `from_utf8_lossy` 再判断 —— 那样永远合法，等于没挡。
        let mut text_ok = true;
        match kind.as_str() {
            "WebcastChatMessage" => {
                let (user, badges) = live_user(field_bytes(&payload, 2).unwrap_or(&[]));
                message.user = user;
                message.badges = badges;
                match field_bytes(&payload, 3) {
                    Some(raw) => match std::str::from_utf8(raw) {
                        Ok(text) => message.text = text.to_string(),
                        Err(_) => text_ok = false,
                    },
                    None => text_ok = false,
                }
            }
            "WebcastGiftMessage" => {
                let (user, badges) = live_user(field_bytes(&payload, 7).unwrap_or(&[]));
                message.user = user;
                message.badges = badges;
                if let Some(gift_raw) = field_bytes(&payload, 15) {
                    let gift = Fields::parse(gift_raw);
                    match field_bytes(&gift, 16) {
                        Some(raw) => match std::str::from_utf8(raw) {
                            Ok(text) => message.text = text.to_string(),
                            Err(_) => text_ok = false,
                        },
                        None => text_ok = false,
                    }
                } else {
                    text_ok = false;
                }
                message.gift_count = field_int(&payload, 6).max(1);
            }
            _ => {
                message.lottery.id = field_int(&payload, 2);
                let draw = field_int(&payload, 5);
                // 开奖结果帧只带 id，没有进行中的福袋信息。
                if kind != "WebcastLotteryDrawResultEventMessage"
                    && field_int(&payload, 3) == 1
                    && draw > 0
                {
                    message.lottery.draw_at = draw as i64;
                    // 奖品名同样只认合法 UTF-8（参考项目 `ToValidUTF8(s, "")`）。
                    message.lottery.prize = field_bytes(&payload, 18)
                        .and_then(|raw| std::str::from_utf8(raw).ok())
                        .unwrap_or("")
                        .to_string();
                }
            }
        }
        // 参考项目的落地条件：有福袋信息，或有**合法 UTF-8** 且非空的文本。
        if message.lottery.id != 0 || (text_ok && !message.text.is_empty()) {
            out.push(message);
        }
    }
    out
}

fn live_user(data: &[u8]) -> (String, Vec<LiveBadge>) {
    let user = Fields::parse(data);
    let name = field_string(&user, 3);
    let mut badges: Vec<LiveBadge> = Vec::new();

    // field 78 存在时按「公屏徽章映射 + 单独的展示顺序」解；显式存在但为空 = 没有徽章，
    // 不能再回落到老的 field 21（参考项目测试里明确锁了这一条）。
    if let Some(public_raw) = field_bytes(&user, 78) {
        let public = Fields::parse(public_raw);
        let mut by_id: HashMap<u64, LiveBadge> = HashMap::new();
        let mut order: Vec<u64> = Vec::new();
        for (num, value) in public.entries() {
            match (*num, value) {
                (1, Field::Bytes(_, _)) => {
                    let entry = Fields::parse(public.bytes_of(value));
                    let id = field_int(&entry, 1);
                    let badge = decode_live_badge(field_bytes(&entry, 2).unwrap_or(&[]));
                    by_id.insert(id, badge);
                }
                // 单个 varint（非 packed）。
                (2, Field::Varint(v)) => order.push(*v),
                // packed：一串 varint。
                (2, Field::Bytes(_, _)) => {
                    let mut rest = public.bytes_of(value);
                    while !rest.is_empty() {
                        let (id, used) = read_uvarint(rest);
                        if used == 0 {
                            break;
                        }
                        order.push(id);
                        rest = &rest[used..];
                    }
                }
                _ => {}
            }
        }
        for id in order {
            if let Some(badge) = by_id.get(&id) {
                push_badge(&mut badges, badge.clone());
            }
        }
        return (name, badges);
    }

    // 老格式：field 21 重复出现。
    for (num, value) in user.entries() {
        if *num == 21 {
            push_badge(&mut badges, decode_live_badge(user.bytes_of(value)));
        }
    }
    (name, badges)
}

/// 徽章最多 4 个、空标签丢弃、重复去重（参考项目 `liveUser` 里的 `add`）。
fn push_badge(badges: &mut Vec<LiveBadge>, badge: LiveBadge) {
    if badge.label.is_empty() || badges.len() >= 4 {
        return;
    }
    if !badges.contains(&badge) {
        badges.push(badge);
    }
}

fn decode_live_badge(data: &[u8]) -> LiveBadge {
    let fs = Fields::parse(data);
    let mut kind = field_int(&fs, 6);
    let content = field_bytes(&fs, 8)
        .map(Fields::parse)
        .unwrap_or_else(|| Fields::parse(&[]));
    let level = field_int(&content, 3);
    // 徽章文字必须严格是 UTF-8（参考项目 `utf8.ValidString`）。用 lossy 会把乱码
    // 替换成 U+FFFD 后照样显示出去，等于没校验。
    let strict = |num: u32| -> Option<String> {
        field_bytes(&content, num)
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .map(|s| s.to_string())
    };
    let mut label = strict(4).map(|s| s.trim().to_string()).unwrap_or_default();
    match kind {
        1 => {
            if level > 0 {
                label = format!("荣誉 {level}");
            }
        }
        7 | 51 => {
            kind = 7;
            if level > 0 {
                let mut fan = strict(1).map(|s| s.trim().to_string()).unwrap_or_default();
                if fan.is_empty() {
                    fan = "粉丝团".to_string();
                }
                label = format!("{fan} {level}");
            }
        }
        _ => {}
    }
    if label.is_empty() || label.chars().any(|c| matches!(c, '\r' | '\n' | '\t')) {
        return LiveBadge::default();
    }
    // 超过 16 个字符截成 15 + 省略号（按字符不按字节，中文不会被切坏）。
    let mut chars: Vec<char> = label.chars().collect();
    if chars.len() > 16 {
        chars.truncate(15);
        label = chars.into_iter().collect::<String>() + "…";
    }
    LiveBadge { kind, label }
}

// ────────────────────────────── 字段小工具 ──────────────────────────────
//
// `im_proto::Fields` 原来的取用接口是「给字段号、返回第一个匹配」，直播解码需要的
// 恰恰是「按出现顺序遍历 + 区分 wire 类型」，所以这里包一层。

fn field_at<'a>(fs: &'a Fields, num: u32) -> Option<&'a Field> {
    for (n, value) in fs.entries() {
        if *n == num {
            return Some(value);
        }
    }
    None
}

fn field_bytes<'a>(fs: &'a Fields, num: u32) -> Option<&'a [u8]> {
    let value = field_at(fs, num)?;
    if matches!(value, Field::Bytes(_, _)) {
        Some(fs.bytes_of(value))
    } else {
        None
    }
}

fn field_int(fs: &Fields, num: u32) -> u64 {
    field_at(fs, num).map(|value| fs.int_of(value)).unwrap_or(0)
}

fn field_string(fs: &Fields, num: u32) -> String {
    field_bytes(fs, num)
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .unwrap_or_default()
}

/// 读一个 varint，返回 (值, 消耗字节数)；`used == 0` 表示数据不完整。
fn read_uvarint(data: &[u8]) -> (u64, usize) {
    let mut value = 0u64;
    for (i, byte) in data.iter().enumerate().take(10) {
        value |= ((byte & 0x7f) as u64) << (7 * i);
        if *byte < 0x80 {
            return (value, i + 1);
        }
    }
    (0, 0)
}

// ────────────────────────────── 流地址解析 ──────────────────────────────

fn https_url(u: &str) -> String {
    match u.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => u.to_string(),
    }
}

/// 直播 URL 去掉扩展名的文件名：HLS 与 FLV 的同一个变体共享它（参考项目
/// `liveStreamName`），用它把两种协议的同一档位对上。
fn stream_name(u: &str) -> String {
    let parsed = match url::Url::parse(u) {
        Ok(p) => p,
        Err(_) => return String::new(),
    };
    let base = parsed.path().rsplit('/').next().unwrap_or("");
    match base.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => base.to_string(),
    }
}

fn sdk_params_codec(params: &str) -> (String, bool) {
    if params.is_empty() {
        return (String::new(), false);
    }
    let value: Value = match serde_json::from_str(params) {
        Ok(v) => v,
        Err(_) => return (String::new(), false),
    };
    let vc = value
        .get("VCodec")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if vc.is_empty() {
        return (String::new(), false);
    }
    if vc.contains("264") || vc.contains("avc") {
        return ("h264".to_string(), true);
    }
    if vc.contains("265") || vc.contains("hevc") || vc.contains("bytevc1") {
        return ("hevc".to_string(), false);
    }
    (vc, false)
}

fn live_sdk_name(key: &str) -> String {
    match key.to_lowercase().as_str() {
        "origin" => "原画",
        "uhd" => "蓝光",
        "hd" => "超清",
        "sd" => "高清",
        "ld" => "标清",
        "md" => "流畅",
        _ => "",
    }
    .to_string()
}

fn live_map_name(key: &str, resolution: &Value) -> String {
    if let Some(name) = get_key(resolution, key).and_then(|v| v.as_str()) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    match key.to_uppercase().as_str() {
        "ORIGION" | "ORIGIN" => "原画",
        "FULL_HD1" => "蓝光",
        "HD1" => "超清",
        "SD2" => "高清",
        "SD1" => "标清",
        _ => "",
    }
    .to_string()
}

fn live_key_rank(key: &str) -> i64 {
    match key.to_lowercase().as_str() {
        "origin" | "origion" => 6,
        "uhd" | "full_hd1" => 5,
        "hd" | "hd1" => 4,
        "sd" | "sd2" => 3,
        "ld" | "sd1" => 2,
        "md" => 1,
        _ => 0,
    }
}

/// 大小写不敏感的对象取值（Go 的 encoding/json 行为，抖音字段名大小写不稳定）。
fn get_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let obj = value.as_object()?;
    if let Some(v) = obj.get(key) {
        return Some(v);
    }
    obj.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn get_path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let mut cur = value;
    for key in keys {
        cur = get_key(cur, key)?;
    }
    Some(cur)
}

fn get_str(value: &Value, keys: &[&str]) -> String {
    get_path(value, keys)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn obj_u64(value: &Value, keys: &[&str]) -> u64 {
    get_path(value, keys)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0)
}

/// 参考项目 `client.go:471` 的 `parseLiveStreams`。
///
/// 返回 (候选档位, 默认档位名, 首选 HLS, H264 HLS)。
/// 组装一个码率档位（参考项目 `parseLiveStreams` 里的 `makeStream`）。
///
/// 主地址缺失时用备地址顶上；两者相同则只留一个；FLV 缺省时按「同流名换扩展名」
/// 到 `flv_pull_url` 里找。`None` = 这一档没有任何可播地址。
fn make_variant(
    flv_of: &dyn Fn(&str) -> String,
    name: String,
    key: String,
    level: i64,
    main: &Value,
    backup: &Value,
) -> Option<LiveStream> {
    let mut primary = https_url(&get_str(main, &["hls"]));
    let mut secondary = https_url(&get_str(backup, &["hls"]));
    if primary.is_empty() && secondary.is_empty() {
        return None;
    }
    let (mut codec, mut is_h264) = sdk_params_codec(&get_str(main, &["sdk_params"]));
    if primary.is_empty() {
        primary = std::mem::take(&mut secondary);
        let (bak_codec, bak_h264) = sdk_params_codec(&get_str(backup, &["sdk_params"]));
        if codec.is_empty() {
            codec = bak_codec;
        }
        if !is_h264 {
            is_h264 = bak_h264;
        }
    } else {
        if codec.is_empty() {
            codec = sdk_params_codec(&get_str(backup, &["sdk_params"])).0;
        }
        if secondary == primary {
            secondary.clear();
        }
    }
    // 主 FLV 缺省时按同流名去 flv_pull_url 找；备 FLV 同理。
    let mut flv = {
        let direct = https_url(&get_str(main, &["flv"]));
        if direct.is_empty() {
            flv_of(&primary)
        } else {
            direct
        }
    };
    let mut backup_flv = {
        let direct = https_url(&get_str(backup, &["flv"]));
        if direct.is_empty() {
            flv_of(&secondary)
        } else {
            direct
        }
    };
    if flv.is_empty() || flv == backup_flv {
        flv = std::mem::take(&mut backup_flv);
    }
    Some(LiveStream {
        name,
        sdk_key: key,
        url: primary,
        backup_url: secondary,
        flv,
        backup_flv,
        codec,
        h264: is_h264,
        level,
    })
}

pub fn parse_live_streams(stream: &Value) -> (Vec<LiveStream>, String, String, String) {
    let sdk_data = get_path(stream, &["sdk", "pull_data", "stream_data"])
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let sdk_json: Value = if sdk_data.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(sdk_data).unwrap_or(Value::Null)
    };

    let flv_map = get_key(stream, "flv_pull_url").cloned().unwrap_or(Value::Null);
    let hls_map = get_key(stream, "hls_pull_url_map").cloned().unwrap_or(Value::Null);
    let resolution = get_key(stream, "resolution_name").cloned().unwrap_or(Value::Null);

    // 同一个流名在 flv_pull_url 里对应的地址（同一个变体、换个扩展名）。
    let flv_of = |hls: &str| -> String {
        let name = stream_name(hls);
        if name.is_empty() {
            return String::new();
        }
        let Some(map) = flv_map.as_object() else {
            return String::new();
        };
        for candidate in map.values() {
            let url = candidate.as_str().unwrap_or("");
            if !url.is_empty() && stream_name(url) == name {
                return https_url(url);
            }
        }
        String::new()
    };

    let mut streams: Vec<LiveStream> = Vec::new();

    // 1) 优先按 sdk 的 qualities 列表（带名字、档位、是否禁用）。
    let qualities = get_path(stream, &["sdk", "pull_data", "options", "qualities"]);
    let sdk_object = get_key(&sdk_json, "data");

    if let Some(list) = qualities.and_then(|v| v.as_array()) {
        if !list.is_empty() && sdk_object.is_some() {
            for q in list {
                let sdk_key = get_str(q, &["sdk_key"]);
                if sdk_key.eq_ignore_ascii_case("ao") {
                    continue;
                }
                if obj_u64(q, &["disable"]) == 1 {
                    continue;
                }
                let Some(data) = sdk_object.and_then(|d| get_key(d, &sdk_key)) else {
                    continue;
                };
                let mut name = get_str(q, &["name"]);
                if name.is_empty() {
                    name = live_sdk_name(&sdk_key);
                }
                if name.is_empty() {
                    name = sdk_key.clone();
                }
                let level = get_path(q, &["level"])
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if let Some(st) = make_variant(
                    &flv_of,
                    name,
                    sdk_key,
                    level,
                    get_key(data, "main").unwrap_or(&Value::Null),
                    get_key(data, "backup").unwrap_or(&Value::Null),
                ) {
                    streams.push(st);
                }
            }
        }
    }

    // 2) qualities 一个都没产出：直接遍历 sdk data 的 key。
    //    判断依据是「已产出档位数」而不是「有没有 qualities 列表」——列表全被禁用/
    //    缺失时仍需走这条回落（与参考项目 `len(streams) == 0` 一致）。
    if streams.is_empty() {
        if let Some(data) = sdk_object.and_then(|v| v.as_object()) {
            let mut keys: Vec<&String> = data.keys().collect();
            keys.sort();
            for key in keys {
                if key.eq_ignore_ascii_case("ao") {
                    continue;
                }
                let entry = &data[key];
                let mut name = live_sdk_name(key);
                if name.is_empty() {
                    name = key.clone();
                }
                if let Some(st) = make_variant(
                    &flv_of,
                    name,
                    key.clone(),
                    live_key_rank(key),
                    get_key(entry, "main").unwrap_or(&Value::Null),
                    get_key(entry, "backup").unwrap_or(&Value::Null),
                ) {
                    streams.push(st);
                }
            }
        }
    }

    // 3) 还没有：只剩 hls_pull_url_map。
    if streams.is_empty() {
        if let Some(map) = hls_map.as_object() {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                let url = map[key].as_str().unwrap_or("");
                if url.is_empty() || key.eq_ignore_ascii_case("ao") {
                    continue;
                }
                let mut name = live_map_name(key, &resolution);
                if name.is_empty() {
                    name = key.clone();
                }
                let full = https_url(url);
                streams.push(LiveStream {
                    name,
                    sdk_key: key.clone(),
                    flv: flv_of(&full),
                    backup_url: String::new(),
                    backup_flv: String::new(),
                    codec: String::new(),
                    h264: false,
                    level: live_key_rank(key),
                    url: full,
                });
            }
        }
    }

    // 排序：档位高的在前；同档位按 sdk_key 的语义权重；再按名字。
    streams.sort_by(|a, b| {
        b.level
            .cmp(&a.level)
            .then_with(|| live_key_rank(&b.sdk_key).cmp(&live_key_rank(&a.sdk_key)))
            .then_with(|| a.name.cmp(&b.name))
    });

    // 同名去重，优先保留 h264 那一档（兼容性更好）。
    let mut deduped: Vec<LiveStream> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for stream in streams {
        if let Some(&idx) = seen.get(&stream.name) {
            if !deduped[idx].h264 && stream.h264 {
                deduped[idx] = stream;
            }
            continue;
        }
        seen.insert(stream.name.clone(), deduped.len());
        deduped.push(stream);
    }
    let streams = deduped;

    // 默认档位：优先按名字匹配，其次按 sdk_key。
    let def_name = get_str(stream, &["sdk", "pull_data", "options", "default_quality", "name"]);
    let def_key = get_str(stream, &["sdk", "pull_data", "options", "default_quality", "sdk_key"]);
    let mut default_quality = String::new();
    let mut hls = String::new();
    if !def_name.is_empty() || !def_key.is_empty() {
        for st in &streams {
            let by_name = !def_name.is_empty() && st.name == def_name;
            let by_key = !def_key.is_empty() && st.sdk_key == def_key;
            if by_name || by_key {
                default_quality = st.name.clone();
                hls = st.url.clone();
                break;
            }
        }
        if default_quality.is_empty() {
            default_quality = def_name;
        }
    }

    // H264 变体：有的播放器（含 AVFoundation）不吃 HEVC。
    let mut h264 = streams
        .iter()
        .find(|s| s.h264 && !s.url.is_empty())
        .map(|s| s.url.clone())
        .unwrap_or_default();
    if h264.is_empty() {
        h264 = live_h264(sdk_data);
    }

    if hls.is_empty() {
        hls = get_str(stream, &["hls_pull_url"]);
        for key in ["SD2", "HD1"] {
            if let Some(u) = hls_map.as_object().and_then(|m| m.get(key)) {
                if let Some(u) = u.as_str() {
                    if !u.is_empty() {
                        hls = u.to_string();
                    }
                }
            }
        }
        hls = https_url(&hls);
    }
    if hls.is_empty() {
        if let Some(first) = streams.first() {
            hls = first.url.clone();
        }
    }
    if hls.is_empty() {
        hls = h264.clone();
    }
    (streams, default_quality, hls, h264)
}

/// 参考项目 `liveH264`：sdk stream_data 里第一个声明 264/avc 的 main/backup HLS。
fn live_h264(stream_data: &str) -> String {
    if stream_data.is_empty() {
        return String::new();
    }
    let root: Value = match serde_json::from_str(stream_data) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let Some(data) = get_key(&root, "data").and_then(|v| v.as_object()) else {
        return String::new();
    };
    for entry in data.values() {
        for which in ["main", "backup"] {
            let Some(variant) = get_key(entry, which) else {
                continue;
            };
            let params = get_str(variant, &["sdk_params"]);
            if sdk_params_codec(&params).1 {
                let hls = https_url(&get_str(variant, &["hls"]));
                if !hls.is_empty() {
                    return hls;
                }
            }
        }
    }
    String::new()
}

/// 从一份房间 JSON 里取直播信息（参考项目 `decodeRoom`）。
///
/// `on_air` = true 时接受 `status:0`（直播间列表里的条目都是这个值，表示在播）。
pub fn decode_room(raw: &Value, on_air: bool) -> Option<LiveRoomInfo> {
    let status = get_path(raw, &["status"])
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status != 2 && !(on_air && status == 0) {
        return None;
    }
    let stream = get_key(raw, "stream_url").cloned().unwrap_or(Value::Null);
    let (streams, default_quality, hls, h264) = parse_live_streams(&stream);
    Some(LiveRoomInfo {
        room_id: get_str(raw, &["id_str"]),
        web_rid: get_str(raw, &["owner", "web_rid"]),
        owner_id: get_str(raw, &["owner", "id_str"]),
        sec_uid: get_str(raw, &["owner", "sec_uid"]),
        author: get_str(raw, &["owner", "nickname"]),
        title: get_str(raw, &["title"]),
        viewers: get_str(raw, &["stats", "user_count_str"]),
        cover: first_url(get_key(raw, "cover").unwrap_or(&Value::Null)),
        avatar: first_url(
            get_path(raw, &["owner", "avatar_thumb"]).unwrap_or(&Value::Null),
        ),
        hls,
        h264_hls: h264,
        default_quality,
        ended: false,
        streams,
    })
}

/// 参考项目 `addr.first()`：`{"url_list": [...]}` 取第一个地址。
fn first_url(value: &Value) -> String {
    get_path(value, &["url_list"])
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

// ────────────────────────────── 网络：公共请求 ──────────────────────────────

fn rand_token(n: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..n)
        .map(|_| ALNUM_TOKEN[rng.gen_range(0..ALNUM_TOKEN.len())] as char)
        .collect()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// live 站点的一次 GET：签名 query 拼在 URL 上原样发出（与 `http.rs` 同一原则：
/// 签的串就是发的串）。
async fn live_get(
    client: &DouyinClient,
    path: &str,
    query: &str,
    referer: &str,
    cookie: &str,
) -> Result<Vec<u8>, String> {
    let a_bogus = sign::sign_detail(query, UA);
    let url = format!(
        "{LIVE_ORIGIN}{path}?{query}&a_bogus={}",
        sign::query_encode(&a_bogus)
    );
    let resp = client
        .http
        .get(url.as_str())
        .header("user-agent", UA)
        .header("referer", format!("{LIVE_ORIGIN}/{referer}"))
        .header("cookie", cookie)
        .send()
        .await
        .map_err(|e| format!("live 请求失败: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("读取 live 响应失败: {e}"))?;
    if status != 200 {
        return Err(format!("live 接口 {path} 返回 HTTP {status}"));
    }
    // ★ 空 body 不在这里判错。参考项目 `liveWebGet` 的语义是「空 = 可能被风控，
    // 换一份匿名 Cookie 再试一次」，所以空与否必须由调用方看到才能决定重试。
    Ok(body.to_vec())
}

/// 参考项目 `client.go:3255` 的 `liveWebGet`：先用手上的匿名 Cookie，回空就
/// **强制刷新 ttwid 再试一次**，两次都空才算失败。
///
/// 这条重试不是冗余：live 站点对「看过一两次就不再下发的匿名身份」会回 200 + 0 字节，
/// 不重试就会把「换个设备身份就行」误报成「接口挂了」。
async fn live_web_get(
    client: &DouyinClient,
    path: &str,
    query: &str,
    referer: &str,
) -> Result<Vec<u8>, String> {
    let cookie = live_enter_cookie(client, false).await;
    let first = live_get(client, path, query, referer, &cookie).await?;
    if !first.is_empty() {
        return Ok(first);
    }
    let cookie = live_enter_cookie(client, true).await;
    let second = live_get(client, path, query, referer, &cookie).await?;
    if second.is_empty() {
        return Err(format!("live 接口 {path} 返回空 body"));
    }
    Ok(second)
}

/// 匿名访客用的 `ttwid`：live 站点对**未登录**的访客也会下发，但登录态 Cookie 里那个
/// `ttwid` 带着 ticket_guard 的痕迹，混着用会被判异常。参考项目因此专门另取一份。
///
/// 缓存在进程内、30 分钟过期（参考项目 `liveTTWIDTTL`）。缓存是必须的：不缓存的话
/// 每次接口调用都要多打两次 `live.douyin.com/`，而这些接口是秒级轮询的。
fn ttwid_cache() -> &'static Mutex<Option<(String, Instant)>> {
    static CACHE: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

const TTWID_TTL: Duration = Duration::from_secs(30 * 60);

/// 会话 Cookie 是否「已登录 / 带 ticket_guard 痕迹」。
///
/// 参考项目 `hasLoggedInOrTicketGuardCookie`：命中这几类名字就不能复用它的 `ttwid`。
fn tainted_session(raw: &str) -> bool {
    for part in raw.split(';') {
        let kv = part.trim();
        if kv.is_empty() {
            continue;
        }
        let name = kv
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "sessionid" | "sessionid_ss" | "sid_tt" | "uid_tt"
        ) || name.starts_with("bd_ticket_guard_")
            || name.starts_with("passport_")
        {
            return true;
        }
    }
    false
}

/// 从一串 Cookie 里抠出 `ttwid=...`（大小写不敏感）。
fn cookie_pair(raw: &str, want: &str) -> Option<String> {
    for part in raw.split(';') {
        let kv = part.trim();
        // 没有 `=` 的片段（脏 Cookie / 尾部残留）跳过，不能让整串提前返回 None。
        let Some((name, value)) = kv.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(want) && !value.trim().is_empty() {
            return Some(format!("{want}={}", value.trim()));
        }
    }
    None
}

/// 参考项目 `client.go:3214` 的 `liveAnonTTWID`。
///
/// 顺序：缓存 → 会话里未受污染的 `ttwid` → 现抓一份。`force_refresh` 跳过前两步。
async fn anon_ttwid(client: &DouyinClient, force_refresh: bool) -> Option<String> {
    if !force_refresh {
        if let Ok(guard) = ttwid_cache().lock() {
            if let Some((value, at)) = guard.as_ref() {
                if at.elapsed() < TTWID_TTL {
                    return Some(value.clone());
                }
            }
        }
        if !client.cookie.is_empty() && !tainted_session(&client.cookie) {
            if let Some(pair) = cookie_pair(&client.cookie, "ttwid") {
                store_ttwid(&pair);
                return Some(pair);
            }
        }
    }
    let fresh = fetch_fresh_ttwid(client).await?;
    store_ttwid(&fresh);
    Some(fresh)
}

fn store_ttwid(pair: &str) {
    if let Ok(mut guard) = ttwid_cache().lock() {
        *guard = Some((pair.to_string(), Instant::now()));
    }
}

async fn fetch_fresh_ttwid(client: &DouyinClient) -> Option<String> {
    for method in [reqwest::Method::HEAD, reqwest::Method::GET] {
        let resp = match client
            .http
            .request(method, format!("{LIVE_ORIGIN}/"))
            .header("user-agent", UA)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => continue,
        };
        for cookie in resp.headers().get_all("set-cookie").iter() {
            let Ok(text) = cookie.to_str() else { continue };
            // `Set-Cookie` 一条一个 cookie，属性（Path/Max-Age…）用 `;` 分隔，
            // 所以整体按 `;` 切开找 `ttwid=` 是安全的。
            for part in text.split(';') {
                let pair = part.trim();
                if let Some(value) = pair.strip_prefix("ttwid=") {
                    if !value.is_empty() {
                        return Some(format!("ttwid={value}"));
                    }
                }
            }
        }
    }
    None
}

/// live 站点访问用的 Cookie：匿名 ttwid（可能取不到）+ 固定 __ac_nonce。
async fn live_enter_cookie(client: &DouyinClient, force_refresh: bool) -> String {
    match anon_ttwid(client, force_refresh).await {
        Some(ttwid) => format!("{ttwid}; {AC_NONCE}"),
        None => AC_NONCE.to_string(),
    }
}

/// 给 `live_ws` 用的公开入口：推送信道是**匿名**通道，用这份 Cookie 而不是登录态
/// 那一份（登录 Cookie 带 ticket_guard 痕迹，混进来会被判异常）。
pub async fn enter_cookie(client: &DouyinClient, force_refresh: bool) -> String {
    live_enter_cookie(client, force_refresh).await
}

// ────────────────────────────── 网络：房间信息 ──────────────────────────────

/// 参考项目 `client.go:3299` 的 `LiveRoom`：按 web_rid 拿当前流地址。
pub async fn live_room(client: &DouyinClient, web_rid: &str) -> Result<LiveRoomInfo, String> {
    if web_rid.is_empty() {
        return Err("直播间 web_rid 为空".to_string());
    }
    let query = format!(
        "{LIVE_WEB_QUERY}&enter_from=web_live&cookie_enabled=true&screen_width=1920&screen_height=1080\
         &browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0\
         &web_rid={}",
        urlencoding::encode(web_rid)
    );
    let body = live_web_get(client, "/webcast/room/web/enter/", &query, web_rid).await?;
    let value: Value = serde_json::from_slice(&body).map_err(|e| format!("直播间响应不是 JSON: {e}"))?;
    let status_code = value
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status_code != 0 {
        return Err(format!("直播间接口返回 status_code={status_code}"));
    }
    let room_status = get_path(&value, &["data", "room_status"])
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if room_status != 0 {
        return Ok(LiveRoomInfo {
            web_rid: web_rid.to_string(),
            ended: true,
            ..Default::default()
        });
    }
    let first = get_path(&value, &["data", "data"])
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .cloned()
        .ok_or_else(|| "直播间接口没有返回房间数据".to_string())?;
    let status = get_path(&first, &["status"])
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status != 2 {
        return Ok(LiveRoomInfo {
            web_rid: web_rid.to_string(),
            ended: true,
            ..Default::default()
        });
    }
    let mut info =
        decode_room(&first, true).ok_or_else(|| "直播间没有可播放的流".to_string())?;
    if info.web_rid.is_empty() {
        info.web_rid = web_rid.to_string();
    }
    Ok(info)
}

// ────────────────────────────── 网络：弹幕轮询 ──────────────────────────────

/// 弹幕轮询器。参考项目是闭包 + 可变 cursor；Rust 里用结构体持有游标，
/// **同一个房间必须串行调用**（cursor 会互相覆盖）。
pub struct LivePoller {
    web_rid: String,
    room_id: String,
    cursor: String,
    internal_ext: String,
    query: BTreeMap<String, String>,
}

impl LivePoller {
    pub fn new(web_rid: &str, room_id: &str) -> Self {
        let mut query = BTreeMap::new();
        for (k, v) in [
            ("aid", "6383"),
            ("app_name", "douyin_web"),
            ("live_id", "1"),
            ("endpoint", "live_pc"),
            ("room_id", room_id),
            ("resp_content_type", "protobuf"),
            ("version_code", "180800"),
            ("did_rule", "3"),
            ("device_id", ""),
            // ★ `user_unique_id` 在**构造时**定一次（参考项目 `live_poll.go`：
            // 它在闭包外就把 `time.Now().UnixNano()` 算好了，每次轮询只换
            // `msToken`）。我一开始写成每次 poll 都重新取纳秒 —— 那等于同一房间
            // 每轮换一个「设备身份」，比不带更像异常流量。
            ("user_unique_id", ""),
            ("support_wrds", "1"),
            ("identity", "audience"),
            ("fetch_rule", "1"),
            ("need_persist_msg_count", "15"),
            ("insert_task_id", ""),
            ("live_reason", ""),
            ("last_rtt", "0"),
            ("cursor", ""),
            ("internal_ext", ""),
            ("device_platform", "web"),
            ("cookie_enabled", "true"),
            ("screen_width", "1280"),
            ("screen_height", "820"),
            ("browser_language", "zh-CN"),
            ("browser_platform", "Win32"),
            ("browser_name", "Mozilla"),
            ("browser_version", UA.trim_start_matches("Mozilla/")),
            ("browser_online", "true"),
            ("tz_name", "Asia/Shanghai"),
        ] {
            query.insert(k.to_string(), v.to_string());
        }
        // 设备身份只生成一次，整条轮询生命周期保持不变。
        query.insert("user_unique_id".to_string(), now_nanos().to_string());
        Self {
            web_rid: web_rid.to_string(),
            room_id: room_id.to_string(),
            cursor: String::new(),
            internal_ext: String::new(),
            query,
        }
    }

    /// 拉一批。返回 (消息, 建议等待时长)。
    ///
    /// 服务端会回一个 `wait`（毫秒），参考项目夹到 800..=10000。
    pub async fn poll(&mut self, client: &DouyinClient) -> Result<(Vec<LiveMessage>, Duration), String> {
        if self.room_id.is_empty() {
            return Err("直播间信息还没准备好".to_string());
        }
        self.query
            .insert("msToken".to_string(), rand_token(107));
        self.query.insert("cursor".to_string(), self.cursor.clone());
        self.query
            .insert("internal_ext".to_string(), self.internal_ext.clone());
        let query = self
            .query
            .iter()
            .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let body = live_get(
            client,
            "/webcast/im/fetch/",
            &query,
            &self.web_rid,
            &client.cookie,
        )
        .await?;
        let batch = Fields::parse(&body);
        let cursor = field_bytes(&batch, 2).unwrap_or(&[]);
        if cursor.is_empty() {
            return Err("直播响应里没有 cursor".to_string());
        }
        self.cursor = String::from_utf8_lossy(cursor).into_owned();
        self.internal_ext =
            String::from_utf8_lossy(field_bytes(&batch, 5).unwrap_or(&[])).into_owned();
        let wait = field_int(&batch, 3).clamp(800, 10_000);
        Ok((decode_batch(&batch), Duration::from_millis(wait)))
    }
}

// ────────────────────────────── 网络：福袋 ──────────────────────────────

/// 参考项目 `live_lottery.go`：当前进行中的福袋（没有就返回 `id == 0`）。
pub async fn live_lottery(
    client: &DouyinClient,
    room: &LiveRoomInfo,
) -> Result<LiveLottery, String> {
    let query = format!(
        "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&query_from=1&room_id={}",
        urlencoding::encode(&room.room_id)
    );
    let body = live_get(
        client,
        "/webcast/lottery/melon/lottery_info/",
        &query,
        &room.web_rid,
        &client.cookie,
    )
    .await?;
    let value: Value = serde_json::from_slice(&body).map_err(|e| format!("福袋响应不是 JSON: {e}"))?;
    let status = value
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status != 0 {
        return Err(format!("福袋接口返回 status_code={status}"));
    }
    let id = get_path(&value, &["data", "lottery_info", "lottery_id"])
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let state = get_path(&value, &["data", "lottery_info", "status"])
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let draw = get_path(&value, &["data", "lottery_info", "draw_time"])
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                .or_else(|| v.as_f64().map(|f| f as i64))
        })
        .unwrap_or(0);
    if id == 0 || state != 1 || draw <= 0 {
        return Ok(LiveLottery::default());
    }
    Ok(LiveLottery {
        id,
        draw_at: draw,
        prize: get_str(&value, &["data", "lottery_info", "prize_info", "name"]),
    })
}

// ────────────────────────────── 网络：分类/分区 ──────────────────────────────

/// 参考项目 `DefaultLiveCategories`：首页抓不到时的兜底导航。
pub fn default_live_categories() -> Vec<LiveCategory> {
    fn part(id: &str, kind: i64, title: &str) -> LivePartition {
        LivePartition {
            id: id.to_string(),
            kind,
            title: title.to_string(),
        }
    }
    fn cat(id: &str, kind: i64, title: &str, children: Vec<LiveCategory>) -> LiveCategory {
        LiveCategory {
            partition: part(id, kind, title),
            children,
        }
    }
    vec![
        cat("101", 4, "聊天", vec![]),
        cat("102", 4, "音乐", vec![]),
        cat(
            "103",
            4,
            "游戏",
            vec![
                cat("1011032", 1, "三角洲行动", vec![]),
                cat("1010045", 1, "王者荣耀", vec![]),
                cat("1010032", 1, "和平精英", vec![]),
                cat("1010017", 1, "无畏契约", vec![]),
                cat("1010014", 1, "英雄联盟", vec![]),
                cat("1010146", 1, "QQ飞车端游", vec![]),
                cat("1010042", 1, "火影忍者手游", vec![]),
                cat("1010055", 1, "金铲铲之战", vec![]),
            ],
        ),
        cat("104", 4, "二次元", vec![]),
        cat("105", 4, "舞蹈", vec![]),
        cat("106", 4, "文化", vec![]),
        cat("107", 4, "生活", vec![]),
        cat("108", 4, "运动", vec![]),
    ]
}

/// 从 live 首页 HTML 里抠 `categoryData`（可能是被转义过的 JS 字符串）。
pub fn parse_live_categories(body: &str) -> Vec<LiveCategory> {
    for key in ["\"categoryData\"", "\\\"categoryData\\\""] {
        let Some(pos) = body.find(key) else {
            continue;
        };
        let mut tail = body[pos + key.len()..].trim_start();
        if let Some(stripped) = tail.strip_prefix(':') {
            tail = stripped.trim_start();
        }
        let owned;
        let slice = if key.starts_with('\\') {
            owned = tail.replace("\\\"", "\"");
            owned.as_str()
        } else {
            tail
        };
        let tree: Vec<Value> = match serde_json::Deserializer::from_str(slice)
            .into_iter::<Vec<Value>>()
            .next()
        {
            Some(Ok(v)) => v,
            _ => continue,
        };
        if tree.is_empty() {
            continue;
        }
        let parsed: Vec<LiveCategory> = tree.iter().map(parse_category_node).collect();
        // 结构不完整就整体回落到默认值，别让导航出现空分类。
        let broken = parsed.iter().any(|node| {
            !partition_valid(&node.partition)
                || (node.partition.id == "103" && node.children.is_empty())
                || node
                    .children
                    .iter()
                    .any(|sub| !partition_valid(&sub.partition))
        });
        if broken {
            return default_live_categories();
        }
        return parsed;
    }
    default_live_categories()
}

fn partition_valid(p: &LivePartition) -> bool {
    !p.id.is_empty() && p.kind > 0 && !p.title.is_empty()
}

fn parse_category_node(node: &Value) -> LiveCategory {
    let partition = LivePartition {
        id: get_str(node, &["partition", "id_str"]),
        kind: get_path(node, &["partition", "type"])
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
        title: get_str(node, &["partition", "title"]),
    };
    let children = node
        .get("sub_partition")
        .and_then(|v| v.as_array())
        .map(|list| list.iter().map(parse_category_node).collect())
        .unwrap_or_default();
    LiveCategory {
        partition,
        children,
    }
}

/// 参考项目 `LiveCategories`：抓首页；任何一步失败都回默认分类。
pub async fn live_categories(client: &DouyinClient) -> Vec<LiveCategory> {
    let resp = client
        .http
        .get(format!("{LIVE_ORIGIN}/"))
        .header("user-agent", UA)
        .send()
        .await;
    let Ok(resp) = resp else {
        return default_live_categories();
    };
    if resp.status().as_u16() != 200 {
        return default_live_categories();
    }
    match resp.text().await {
        Ok(body) => parse_live_categories(&body),
        Err(_) => default_live_categories(),
    }
}

/// 参考项目 `LivePartitionRooms`：取值——分类 id 用作 URL 片段，父分类优先。
pub async fn live_partition_rooms(    client: &DouyinClient,
    parent: &LivePartition,
    sub: &LivePartition,
    offset: i64,
    count: i64,
) -> Result<(Vec<LiveRoomInfo>, i64), String> {
    let mut partition = parent.clone();
    let mut reference = format!("categorynew/{}_{}", parent.kind, parent.id);
    if !sub.id.is_empty() {
        partition = sub.clone();
        reference = format!(
            "categorynew/{}_{}_{}_{}",
            parent.kind, parent.id, sub.kind, sub.id
        );
    }
    let query = format!(
        "{LIVE_WEB_QUERY}&count={}&offset={}&partition={}&partition_type={}&req_from=2",
        count.clamp(1, 50),
        offset.max(0),
        urlencoding::encode(&partition.id),
        partition.kind
    );
    let body = live_web_get(
        client,
        "/webcast/web/partition/detail/room/v2/",
        &query,
        &reference,
    )
    .await?;
    let value: Value = serde_json::from_slice(&body).map_err(|e| format!("分区列表不是 JSON: {e}"))?;
    let status = value
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status != 0 {
        return Err(format!("分区列表返回 status_code={status}"));
    }
    let next_offset = get_path(&value, &["data", "offset"])
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    if let Some(list) = get_path(&value, &["data", "data"]).and_then(|v| v.as_array()) {
        for card in list {
            let room = card.get("room").cloned().unwrap_or(Value::Null);
            let Some(mut info) = decode_room(&room, true) else {
                continue;
            };
            if info.hls.is_empty() {
                continue;
            }
            if info.web_rid.is_empty() {
                info.web_rid = get_str(card, &["web_rid"]);
            }
            let key = if info.room_id.is_empty() {
                info.web_rid.clone()
            } else {
                info.room_id.clone()
            };
            if !seen.insert(key) {
                continue;
            }
            out.push(info);
        }
    }
    Ok((out, next_offset))
}

/// 参考项目 `client.go:3543` 的 `LiveRooms`：直播首页推荐流。
///
/// ★ 注意域不一样：这条走 **`www.douyin.com`** 的 `/webcast/feed/`（参考项目用的是
/// `getJSON`，不是 `liveWebGet`），所以直接复用 `DouyinClient::get`，让统一的
/// 签名/风控判定链路处理，而不是 live 那套匿名 Cookie。
pub async fn live_home_rooms(client: &DouyinClient) -> Result<Vec<LiveRoomInfo>, String> {
    let mut params = BTreeMap::new();
    for (k, v) in [
        ("app_name", "douyin_web"),
        ("live_id", "1"),
        ("request_tag_from", "web"),
        ("need_map", "1"),
        ("liveid", "1"),
        ("is_draw", "1"),
        ("inner_from_drawer", "0"),
        ("custom_count", "30"),
        ("action", "load_more"),
        ("action_type", "loadmore"),
        ("enter_source", "web_homepage_hot_web_live_card"),
        ("source_key", "web_homepage_hot_web_live_card"),
        ("maxtime", "0"),
    ] {
        params.insert(k.to_string(), v.to_string());
    }
    let resp = client
        .get("/webcast/feed/", params, &[], None, 1)
        .await
        .map_err(|e| format!("直播推荐流请求失败: {e}"))?;
    if resp.needs_auth_action() {
        return Err(format!("直播推荐流需要重新登录或验证（HTTP {}）", resp.status));
    }
    if !resp.is_success() {
        let code = resp
            .body
            .get("status_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(-1);
        return Err(format!("直播推荐流返回 status_code={code}"));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    if let Some(list) = resp.body.get("data").and_then(|v| v.as_array()) {
        for card in list {
            // type != 1 的卡片是广告/占位；is_pseudo_living 是「假直播」（挂录像）。
            if card.get("type").and_then(|v| v.as_i64()).unwrap_or(0) != 1 {
                continue;
            }
            if card
                .get("is_pseudo_living")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let Some(room) = card.get("data") else {
                continue;
            };
            let Some(info) = decode_room(room, true) else {
                continue;
            };
            // 没有可播地址的条目点进去就是黑屏（参考项目 `room()` 同样要求 HLS）。
            if info.hls.is_empty() {
                continue;
            }
            let key = if info.room_id.is_empty() {
                info.web_rid.clone()
            } else {
                info.room_id.clone()
            };
            if !seen.insert(key) {
                continue;
            }
            out.push(info);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── protobuf 小工具（只测用）──

    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return out;
            }
            out.push(b | 0x80);
        }
    }

    fn key(field: u32, wire: u8) -> Vec<u8> {
        varint(((field as u64) << 3) | wire as u64)
    }

    fn u(field: u32, v: u64) -> Vec<u8> {
        let mut out = key(field, 0);
        out.extend(varint(v));
        out
    }

    fn b(field: u32, data: &[u8]) -> Vec<u8> {
        let mut out = key(field, 2);
        out.extend(varint(data.len() as u64));
        out.extend_from_slice(data);
        out
    }

    fn s(field: u32, text: &str) -> Vec<u8> {
        b(field, text.as_bytes())
    }

    fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.iter().flatten().copied().collect()
    }

    /// 参考项目 `live_messages_test.go:TestLiveMessagesDecodeChatAndGift`。
    #[test]
    fn decodes_chat_and_gift() {
        let person = s(3, "观众甲");
        let msg = |kind: &str, id: u64, payload: Vec<u8>| {
            let common = cat(&[s(1, kind), u(2, id)]);
            cat(&[s(1, kind), b(2, &cat(&[b(1, &common), payload])), u(3, id + 1000)])
        };
        let chat = msg(
            "WebcastChatMessage",
            10,
            cat(&[b(2, &person), s(3, "你好 👋")]),
        );
        let gift = msg(
            "WebcastGiftMessage",
            11,
            cat(&[u(6, 3), b(7, &person), b(15, &s(16, "小心心"))]),
        );
        // 一个不认识的类型必须被跳过。
        let like = msg("WebcastLikeMessage", 12, Vec::new());
        let data = cat(&[b(1, &chat), b(1, &gift), b(1, &like)]);

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &data).unwrap();
        let compressed = gz.finish().unwrap();

        let got = live_messages(&b(8, &compressed)).unwrap();
        assert_eq!(got.len(), 2, "不认识的类型应被跳过: {got:?}");
        assert_eq!(
            got[0],
            LiveMessage {
                id: 10,
                user: "观众甲".into(),
                text: "你好 👋".into(),
                ..Default::default()
            }
        );
        assert_eq!(
            got[1],
            LiveMessage {
                id: 11,
                user: "观众甲".into(),
                text: "小心心".into(),
                gift_count: 3,
                ..Default::default()
            }
        );
    }

    /// 未压缩的推送也要能解（参考项目只在有 gzip 魔数时才解压）。
    #[test]
    fn decoded_plain_push_is_not_gunzipped() {
        let payload = cat(&[b(2, &s(3, "观众")), s(3, "hello")]);
        let common = cat(&[s(1, "WebcastChatMessage"), u(2, 7)]);
        let one = cat(&[
            s(1, "WebcastChatMessage"),
            b(2, &cat(&[b(1, &common), payload])),
        ]);
        let got = live_messages(&b(8, &b(1, &one))).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "hello");
        assert_eq!(got[0].id, 7);
    }

    #[test]
    fn heartbeat_yields_nothing() {
        // field 8 缺失 / 为空 = 心跳或应答。
        assert!(live_messages(&u(1, 3)).unwrap().is_empty());
        assert!(live_messages(&b(8, &[])).unwrap().is_empty());
        assert!(live_messages(&[]).unwrap().is_empty());
    }

    /// 参考项目 `live_messages_test.go:TestLiveMessagesDecodeLottery`。
    #[test]
    fn decodes_lottery_events() {
        const DRAW: u64 = 1_796_314_320;
        const LOTTERY: u64 = 7_002_348_001_234_439_123;
        let event = cat(&[
            s(1, "WebcastLotteryEventNewMessage"),
            b(2, &cat(&[u(2, LOTTERY), u(3, 1), u(5, DRAW), s(18, "小礼物")])),
        ]);
        let draw = cat(&[
            s(1, "WebcastLotteryDrawResultEventMessage"),
            b(2, &u(2, LOTTERY)),
        ]);
        let batch = cat(&[b(1, &event), b(1, &draw)]);
        let got = live_messages(&b(8, &batch)).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0].lottery,
            LiveLottery {
                id: LOTTERY,
                draw_at: DRAW as i64,
                prize: "小礼物".into()
            }
        );
        // 开奖结果帧只带 id，没有进行中的福袋信息。
        assert_eq!(
            got[1].lottery,
            LiveLottery {
                id: LOTTERY,
                draw_at: 0,
                prize: String::new()
            }
        );
    }

    /// 参考项目 `live_messages_test.go:TestLiveUserUsesPublicBadgeOrder`。
    #[test]
    fn badges_follow_public_order() {
        let honor = cat(&[u(6, 1), b(8, &u(3, 18))]);
        let fan = cat(&[u(6, 51), b(8, &cat(&[s(1, "小星星"), u(3, 5)]))]);
        let admin = cat(&[u(6, 27), b(8, &s(4, "房管"))]);
        let entry = |id: u64, badge: &[u8]| cat(&[u(1, id), b(2, badge)]);
        // packed 顺序 12,6,12（重复的 12 只保留一次），随后再来一个**非 packed**
        // 的 field 2 = 21 —— 参考项目测试里就是这个混合形态。
        let public = cat(&[
            b(1, &entry(6, &honor)),
            b(1, &entry(12, &fan)),
            b(1, &entry(21, &admin)),
            b(2, &cat(&[varint(12), varint(6), varint(12)])),
            u(2, 21),
        ]);
        let legacy = cat(&[s(3, "观众甲"), b(21, &honor), b(21, &honor)]);
        let user = cat(&[legacy.clone(), b(78, &public)]);

        let (name, badges) = live_user(&user);
        assert_eq!(name, "观众甲");
        assert_eq!(
            badges,
            vec![
                LiveBadge {
                    kind: 7,
                    label: "小星星 5".into()
                },
                LiveBadge {
                    kind: 1,
                    label: "荣誉 18".into()
                },
                LiveBadge {
                    kind: 27,
                    label: "房管".into()
                },
            ]
        );

        // 没有 field 78：走老格式，只认 field 21，且重复的只留一个。
        let (_, legacy_badges) = live_user(&legacy);
        assert_eq!(
            legacy_badges,
            vec![LiveBadge {
                kind: 1,
                label: "荣誉 18".into()
            }]
        );

        // field 78 显式为空的 bytes：不能再回落到 field 21。
        let (_, empty) = live_user(&cat(&[legacy.clone(), b(78, &[])]));
        assert!(empty.is_empty(), "显式空的公屏徽章应压掉老字段: {empty:?}");
    }

    #[test]
    fn badge_label_is_trimmed_and_only_utf8() {
        // kind 1 且有等级 → 「荣誉 N」，忽略 field 4 的原文。
        let badge = decode_live_badge(&cat(&[u(6, 1), b(8, &cat(&[u(3, 9), s(4, "ignored")]))]));
        assert_eq!(badge.label, "荣誉 9");

        // 非法 UTF-8 的 label 必须丢弃（参考项目用 utf8.ValidString 挡）。
        let invalid = cat(&[u(6, 27), b(8, &b(4, &[0xff, 0xfe]))]);
        assert_eq!(decode_live_badge(&invalid), LiveBadge::default());

        // 超过 16 字符要截成 15 + 省略号，且按字符截（中文不能被切坏）。
        let long: String = "一二三四五六七八九十甲乙丙丁戊己庚辛".chars().take(18).collect();
        let truncated = decode_live_badge(&cat(&[u(6, 27), b(8, &s(4, &long))]));
        assert_eq!(truncated.label.chars().count(), 16);
        assert!(truncated.label.ends_with('…'));
    }

    // ── 流地址解析 ──

    fn room_json() -> Value {
        serde_json::json!({
            "status": 2,
            "id_str": "7380000000000000001",
            "title": "巅峰赛",
            "owner": {
                "id_str": "10001",
                "sec_uid": "MS4wLjABAAAA",
                "nickname": "国一野猪",
                "web_rid": "645585351083",
                "avatar_thumb": { "url_list": ["https://p.example/avatar.jpg"] }
            },
            "stats": { "user_count_str": "1.2万" },
            "cover": { "url_list": ["https://p.example/cover.jpg"] },
            "stream_url": {
                "hls_pull_url": "http://pull.example/room/abc_sd.m3u8",
                "hls_pull_url_map": {
                    "ORIGION": "http://pull.example/room/abc_or4.m3u8",
                    "SD2": "http://pull.example/room/abc_sd2.m3u8",
                    "HD1": "http://pull.example/room/abc_hd1.m3u8"
                },
                "flv_pull_url": {
                    "ORIGION": "http://pull.example/room/abc_or4.flv",
                    "SD2": "http://pull.example/room/abc_sd2.flv"
                },
                "resolution_name": { "ORIGION": "原画" },
                "sdk": {
                    "pull_data": {
                        "options": {
                            "default_quality": { "name": "超清", "sdk_key": "HD1" },
                            "qualities": [
                                { "name": "原画", "sdk_key": "ORIGION", "level": 8, "disable": 0 },
                                { "name": "", "sdk_key": "uhd", "level": 6, "disable": 0 },
                                { "name": "禁用的", "sdk_key": "ao", "level": 9, "disable": 0 },
                                { "name": "关掉的", "sdk_key": "md", "level": 1, "disable": 1 }
                            ]
                        },
                        "stream_data": "{\"data\":{\"ORIGION\":{\"main\":{\"hls\":\"http://pull.example/room/abc_or4.m3u8\",\"flv\":\"http://pull.example/room/abc_or4.flv\",\"sdk_params\":\"{\\\"VCodec\\\":\\\"hevc\\\"}\"},\"backup\":{}},\"uhd\":{\"main\":{\"hls\":\"http://pull.example/room/abc_uhd.m3u8\",\"sdk_params\":\"{\\\"VCodec\\\":\\\"avc1.640028\\\"}\"},\"backup\":{}}}}"
                    }
                }
            }
        })
    }

    #[test]
    fn http_urls_are_upgraded_to_https() {
        assert_eq!(https_url("http://a/b.m3u8"), "https://a/b.m3u8");
        assert_eq!(https_url("https://a/b.m3u8"), "https://a/b.m3u8");
        assert_eq!(https_url(""), "");
    }

    #[test]
    fn stream_name_matches_across_protocols() {
        assert_eq!(stream_name("https://a/room/abc_or4.m3u8?x=1"), "abc_or4");
        assert_eq!(stream_name("https://a/room/abc_or4.flv"), "abc_or4");
        assert_eq!(stream_name("not a url"), "");
    }

    #[test]
    fn parses_room_streams_by_qualities() {
        let raw = room_json();
        let stream = raw.get("stream_url").unwrap();
        let (streams, default_quality, hls, h264) = parse_live_streams(stream);

        // `ao` 与 disable=1 的档位被跳过，剩下 原画 与 uhd（没名字时回落到中文名）。
        let names: Vec<&str> = streams.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["原画", "蓝光"], "{names:?}");

        // 原画是 hevc，uhd 是 avc → 只有后者 h264。
        assert_eq!(streams[0].codec, "hevc");
        assert!(!streams[0].h264);
        assert_eq!(streams[1].codec, "h264");
        assert!(streams[1].h264);

        // http → https。
        assert!(streams.iter().all(|s| s.url.starts_with("https://")));

        // FLV 按同名的「换扩展名」规则配到同一个变体。
        assert_eq!(streams[0].flv, "https://pull.example/room/abc_or4.flv");

        // 默认档位 sdk_key=HD1 不在候选里，按名字也匹配不到 → 只有名字被记下来。
        assert_eq!(default_quality, "超清");
        // HLS 兜底顺序：hls_pull_url → SD2 → HD1（HD1 最后覆盖），所以落在 HD1。
        assert_eq!(hls, "https://pull.example/room/abc_hd1.m3u8");
        // H264 取第一个 h264 档。
        assert_eq!(h264, "https://pull.example/room/abc_uhd.m3u8");
    }

    #[test]
    fn room_decoding_rejects_offline_and_fills_fields() {
        let mut raw = room_json();
        let info = decode_room(&raw, true).unwrap();
        assert_eq!(info.room_id, "7380000000000000001");
        assert_eq!(info.web_rid, "645585351083");
        assert_eq!(info.owner_id, "10001");
        assert_eq!(info.sec_uid, "MS4wLjABAAAA");
        assert_eq!(info.author, "国一野猪");
        assert_eq!(info.title, "巅峰赛");
        assert_eq!(info.viewers, "1.2万");
        assert_eq!(info.cover, "https://p.example/cover.jpg");
        assert_eq!(info.avatar, "https://p.example/avatar.jpg");
        assert!(!info.ended);

        // status=4（已结束）：即使 on_air 也不接受。
        raw["status"] = serde_json::json!(4);
        assert!(decode_room(&raw, true).is_none());

        // status=0：只有 on_air=true（列表条目）才接受。
        raw["status"] = serde_json::json!(0);
        assert!(decode_room(&raw, true).is_some());
        assert!(decode_room(&raw, false).is_none());
    }

    #[test]
    fn hls_falls_back_to_hls_map_then_streams() {
        // 没有 sdk、没有 qualities：只剩 hls_pull_url_map。
        let stream = serde_json::json!({
            "hls_pull_url_map": {
                "SD2": "http://a/sd2.m3u8",
                "HD1": "http://a/hd1.m3u8"
            },
            "resolution_name": { "SD2": "高清" }
        });
        let (streams, _default, hls, _h264) = parse_live_streams(&stream);
        assert_eq!(streams.len(), 2);
        // 有名字用名字，没名字走内置中文名。
        assert!(streams.iter().any(|s| s.name == "高清"));
        assert!(streams.iter().any(|s| s.name == "超清"));
        // hls 兜底按 SD2 → HD1 顺序，所以是 HD1。
        assert_eq!(hls, "https://a/hd1.m3u8");
    }

    // ── 分类 ──

    #[test]
    fn categories_fall_back_when_absent() {
        assert_eq!(
            parse_live_categories("<html>nothing here</html>").len(),
            default_live_categories().len()
        );
        // 结构不完整（103 没有子分类）也必须整体回落。
        let broken = r#"<script>"categoryData":[{"partition":{"id_str":"103","type":4,"title":"游戏"},"sub_partition":[]}]</script>"#;
        assert_eq!(
            parse_live_categories(broken).len(),
            default_live_categories().len()
        );
    }

    #[test]
    fn categories_parse_from_escaped_script() {
        let body = r#"<script>window.__DATA__ = "{\"categoryData\":[{\"partition\":{\"id_str\":\"103\",\"type\":4,\"title\":\"游戏\"},\"sub_partition\":[{\"partition\":{\"id_str\":\"1010045\",\"type\":1,\"title\":\"王者荣耀\"},\"sub_partition\":[]}]}]}"</script>"#;
        let cats = parse_live_categories(body);
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].partition.id, "103");
        assert_eq!(cats[0].partition.title, "游戏");
        assert_eq!(cats[0].children.len(), 1);
        assert_eq!(cats[0].children[0].partition.title, "王者荣耀");
    }

    #[test]
    fn uvarint_reader_matches_protobuf() {
        assert_eq!(read_uvarint(&[0x00]), (0, 1));
        assert_eq!(read_uvarint(&[0xac, 0x02]), (300, 2));
        assert_eq!(read_uvarint(&[0x80, 0x80]), (0, 0)); // 不完整
    }

    // ── 匿名 Cookie ──

    /// 参考项目 `hasLoggedInOrTicketGuardCookie` 的等价判定。
    ///
    /// 这条判定的作用不是「有没有登录」，而是「能不能拿它里面的 ttwid 去访问 live
    /// 站点」：登录态/ticket_guard 沾过的 ttwid 混进匿名请求会被判异常。
    #[test]
    fn tainted_session_detects_login_and_guard_cookies() {
        // 纯匿名：只有 ttwid / __ac_nonce / msToken 之类，可以复用。
        assert!(!tainted_session("ttwid=abc; __ac_nonce=0123; odin_tt=xyz"));
        assert!(!tainted_session(""));

        // 已登录。
        for cookie in [
            "sessionid=1; ttwid=abc",
            "sessionid_ss=1; ttwid=abc",
            "sid_tt=1; ttwid=abc",
            "uid_tt=1; ttwid=abc",
        ] {
            assert!(tainted_session(cookie), "{cookie}");
        }
        // ticket_guard / passport 前缀（大小写不敏感）。
        assert!(tainted_session("BD_TICKET_GUARD_CLIENT_DATA=x; ttwid=abc"));
        assert!(tainted_session("passport_csrf_token=x; ttwid=abc"));
        // 键名两侧空白不影响判定。
        assert!(tainted_session("  sessionid = 1 ; ttwid=abc"));
    }

    #[test]
    fn cookie_pair_extracts_ttwid() {
        assert_eq!(
            cookie_pair("a=1; ttwid=abc123; b=2", "ttwid").as_deref(),
            Some("ttwid=abc123")
        );
        // 大小写不敏感、值带空白会被 trim。
        assert_eq!(
            cookie_pair("TTWID = abc ", "ttwid").as_deref(),
            Some("ttwid=abc")
        );
        // 没有 `=` 的脏片段不能让整串提前判空（原来写成 `split_once('=')?` 的坑）。
        assert_eq!(
            cookie_pair("garbage; ttwid=abc", "ttwid").as_deref(),
            Some("ttwid=abc")
        );
        assert_eq!(cookie_pair("ttwid=; x=1", "ttwid"), None);
        assert_eq!(cookie_pair("x=1", "ttwid"), None);
    }

    /// `user_unique_id` 必须是「整条轮询生命周期不变」的设备身份。
    ///
    /// 参考项目在构造闭包时算一次；我第一版写在 `poll()` 里，等于每秒换一次身份，
    /// 比不带更像异常流量。
    #[test]
    fn poller_keeps_one_device_identity() {
        let poller = LivePoller::new("645585351083", "7380000000000000001");
        let id = poller
            .query
            .get("user_unique_id")
            .cloned()
            .unwrap_or_default();
        assert!(!id.is_empty(), "构造时就该写入 user_unique_id");
        assert!(id.parse::<u128>().is_ok(), "应该是纳秒十进制: {id}");
        // 游标初始为空：第一次请求必须让服务端决定起点。
        assert_eq!(poller.query.get("cursor").map(String::as_str), Some(""));
        assert_eq!(
            poller.query.get("internal_ext").map(String::as_str),
            Some("")
        );
        // `poll()` 每次都会覆盖 `msToken`，所以它不能是构造期写死的。
        assert!(!poller.query.contains_key("msToken"));
    }

    /// 首页推荐流里 type≠1 / 假直播 / 无流地址的卡片都必须被丢弃。
    ///
    /// 这里不测网络，只锁 `decode_room` 的前置条件：它们各自返回 None 或空 hls。
    #[test]
    fn home_feed_cards_are_filtered() {
        let real = room_json();
        assert!(decode_room(&real, true).is_some());

        // 已结束的房间（status=4）。
        let mut ended = room_json();
        ended["status"] = serde_json::json!(4);
        assert!(decode_room(&ended, true).is_none());

        // 在播但没有流地址：调用方按 `hls.is_empty()` 丢弃。
        let mut no_stream = room_json();
        no_stream.as_object_mut().unwrap().remove("stream_url");
        let info = decode_room(&no_stream, true).unwrap();
        assert!(info.hls.is_empty(), "没有 stream_url 时不该编出地址");
    }
}
