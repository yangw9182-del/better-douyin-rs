//! 抖音 a_bogus 签名。
//!
//! ★ 2026-12-14 重写。原实现（移植自 `better-douyin-py/src/api/sign.py`）**与线上
//! 不是同一套算法**：它算出来 213 字节、尾 `b==`，而浏览器 bdms.js 1.0.1.19-fix.01
//! 算出来 192 字节、尾 `JOf`。长度差 21 字节，服务端一直判签名无效——`im.rs` 里
//! 四处「决定性修复/回退」注释和 `send_text` 默认不签名，根因都在这里。
//!
//! 本文件按参考项目 `internal/sign/abogus.go`（它又源自 Apache-2.0 的
//! Evil0ctal/Douyin_TikTok_Download_API）重写，并用该项目的**浏览器 oracle**
//! （`testdata/abogus_browser.json`，3 条 bdms.js 真实产物）做逐字节回归，
//! 见 `tests::matches_browser_oracle`：算法、常量、RNG 抽取顺序全部对上，
//! 不是「字段相似」而是整条签名串一致。
//!
//! 结构（与 bdms.js 一致）：
//!   1. 50 个标量字段（L24..L85）按固定置换 `FIELD_ORDER` 串成 50 字节；
//!   2. 追加 browserInfo 与 `"<now+3 & 0xFF>,"` 尾串，再追加 XOR 校验字节；
//!   3. 每 3 字节借 `NOISE_MASKS`/`DATA_MASKS` 展开成 4 字节（`expand_noise`）；
//!   4. 前置 8 字节版本头（两次 `mask_pair`），整体用 **SDK 变体** RC4（key 0xD3）
//!      加密——注意不是标准 RC4：S 盒倒序播种、密钥调度带乘法；
//!   5. 再加 4 字节掩码头（magic `3,82`），自定义字母表 base64 并以 `=` 补位。
//!
//! 关键结论：a_bogus **不含任何会话值**，只由 query 串、请求体、UA、时间决定。
//! 因此它可以在纯 Rust 里算，不需要 WebView、不需要 secsdk、不需要每次开页面。

use rand::Rng;

/// `digest_twice` 的盐。常量，来自 bdms.js。
const SALT: &[u8] = b"dhzx";
/// SDK 变体 RC4 的载荷密钥。
const PAYLOAD_KEY: u8 = 0xD3;
/// 页面 ID（web 端固定）。
const PAGE_ID: i64 = 6241;
/// 应用 ID。
const AID: i64 = 6383;
/// 2024-07-24T16:00:00Z 的毫秒值；有一个字段按「双周」计数。
const FORTNIGHT_EPOCH: i64 = 1_721_836_800_000;

/// UA 摘要用的字母表（无 `=`）。
const ALPHABET_S3: &str = "ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";
/// 最终输出用的字母表（无 `=`，补位单独做）。
const ALPHABET_S4: &str = "Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe";

/// 浏览器视口/屏幕尺寸与平台。载荷里唯一「可读」的部分，用常量比每次随机更稳。
pub const DEFAULT_BROWSER_INFO: &str = "1920|947|1920|1032|1920|1032|1920|1080|Win32";

const NOISE_MASKS: [u8; 3] = [0x91, 0x42, 0x2C];
const DATA_MASKS: [u8; 3] = [0x6E, 0xBD, 0xD3];

/// 50 个标量字段的固定置换（字段名即 `L<n>`）。
const FIELD_ORDER: [usize; 50] = [
    34, 44, 56, 61, 73, 29, 70, 45, 35, 49, 38, 66, 51, 68, 28, 48, 64, 47, 30, 71, 26, 55, 31, 69,
    59, 40, 62, 63, 27, 72, 41, 74, 57, 52, 42, 39, 33, 67, 53, 43, 65, 46, 36, 24, 60, 32, 79, 80,
    84, 85,
];

/// 字段表的最大下标 + 1（L85）。
const FIELD_SLOTS: usize = 86;

const IV: [u32; 8] = [
    0x7380166F, 0x4914B2B9, 0x172442D7, 0xDA8A0600, 0xA96F30BC, 0x163138AA, 0xE38DEE4D, 0xB0FB0E4E,
];

// ───────────────────────────── 随机源 ─────────────────────────────

/// 抽签接口。抽签顺序是算法的一部分：Go 版每一处 `IntN` 的先后都不能变，
/// 否则整条签名串就不同。测试用脚本化实现回放 oracle 样本。
trait Draw {
    fn int_n(&mut self, n: u32) -> u32;
}

/// 线上用的随机源。
struct OsDraw;

impl Draw for OsDraw {
    fn int_n(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        rand::thread_rng().gen_range(0..n)
    }
}

// ───────────────────────────── SM3 ─────────────────────────────

#[inline]
fn rotl(x: u32, n: u32) -> u32 {
    let n = n % 32;
    if n == 0 { x } else { x.rotate_left(n) }
}

#[inline]
fn p0(x: u32) -> u32 {
    x ^ rotl(x, 9) ^ rotl(x, 17)
}

#[inline]
fn p1(x: u32) -> u32 {
    x ^ rotl(x, 15) ^ rotl(x, 23)
}

/// 标准 SM3 摘要，输出 32 字节。
pub fn sm3_hash(data: &[u8]) -> [u8; 32] {
    let mut state = IV;
    let mut buffer: Vec<u8> = Vec::with_capacity(data.len() + 72);
    buffer.extend_from_slice(data);
    let bit_len = (data.len() as u64).wrapping_mul(8);
    buffer.push(0x80);
    while buffer.len() % 64 != 56 {
        buffer.push(0);
    }
    buffer.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in buffer.chunks(64) {
        let mut w = [0u32; 68];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..68 {
            w[i] = p1(w[i - 16] ^ w[i - 9] ^ rotl(w[i - 3], 15))
                ^ rotl(w[i - 13], 7)
                ^ w[i - 6];
        }
        let mut a = state;
        for i in 0..64 {
            let tj: u32 = if i < 16 { 0x79CC4519 } else { 0x7A879D8A };
            let ss1 = rotl(
                rotl(a[0], 12)
                    .wrapping_add(a[4])
                    .wrapping_add(rotl(tj, i as u32)),
                7,
            );
            let ss2 = ss1 ^ rotl(a[0], 12);
            let ff = if i < 16 {
                a[0] ^ a[1] ^ a[2]
            } else {
                (a[0] & a[1]) | (a[0] & a[2]) | (a[1] & a[2])
            };
            let gg = if i < 16 {
                a[4] ^ a[5] ^ a[6]
            } else {
                (a[4] & a[5]) | ((!a[4]) & a[6])
            };
            let tt1 = ff
                .wrapping_add(a[3])
                .wrapping_add(ss2)
                .wrapping_add(w[i] ^ w[i + 4]);
            let tt2 = gg.wrapping_add(a[7]).wrapping_add(ss1).wrapping_add(w[i]);

            a[3] = a[2];
            a[2] = rotl(a[1], 9);
            a[1] = a[0];
            a[0] = tt1;
            a[7] = a[6];
            a[6] = rotl(a[5], 19);
            a[5] = a[4];
            a[4] = p0(tt2);
        }
        for i in 0..8 {
            state[i] ^= a[i];
        }
    }

    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    out
}

// ─────────────────────── SDK 变体 RC4 / base64 ───────────────────────

/// SDK 变体 RC4：S 盒**倒序**播种，密钥调度带乘法（`j = (j*box[i] + j + key) % 256`）。
///
/// 与标准 RC4 的差别就在这里，别拿 `rc4` crate 替换。
pub fn sdk_rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    assert!(!key.is_empty(), "rc4 key must not be empty");
    let mut box_: [u8; 256] = [0; 256];
    for i in 0..256 {
        box_[255 - i] = i as u8;
    }
    let mut j: usize = 0;
    for i in 0..256 {
        j = (j * box_[i] as usize + j + key[i % key.len()] as usize) % 256;
        box_.swap(i, j);
    }
    let mut i: usize = 0;
    let mut j: usize = 0;
    let mut out = Vec::with_capacity(data.len());
    for &c in data {
        i = (i + 1) % 256;
        j = (j + box_[i] as usize) % 256;
        box_.swap(i, j);
        out.push(c ^ box_[(box_[i] as usize + box_[j] as usize) % 256]);
    }
    out
}

/// 自定义字母表 base64，末尾以 `=` 补到 4 的倍数。
///
/// 注意与「标准 base64」不同：残余 1 字节出 2 个字符、2 字节出 3 个字符
/// （因为补位是最后统一做的）。
pub fn b64(data: &[u8], alphabet: &str) -> String {
    let table = alphabet.as_bytes();
    let mut out = Vec::with_capacity((data.len() + 2) / 3 * 4 + 4);
    for chunk in data.chunks(3) {
        let mut blk = [0u8; 3];
        blk[..chunk.len()].copy_from_slice(chunk);
        let v = ((blk[0] as u32) << 16) | ((blk[1] as u32) << 8) | blk[2] as u32;
        for (i, sh) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(table[((v >> sh) & 0x3F) as usize]);
            }
        }
    }
    while out.len() % 4 != 0 {
        out.push(b'=');
    }
    String::from_utf8(out).expect("alphabet must be ASCII")
}

// ───────────────────────────── 位/字节工具 ─────────────────────────────

/// 把字符串转成 SDK 眼里的字节：U+0100 以下每个 UTF-16 单元占 1 字节，
/// 以上占 2 字节（大端）。**不是** UTF-8。
pub fn js_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for u in s.encode_utf16() {
        if u & 0xFF00 != 0 {
            out.push((u >> 8) as u8);
        }
        out.push((u & 0xFF) as u8);
    }
    out
}

/// `sm3(sm3(UTF-8(text) + salt))`。
///
/// 注意：这里的 `text` 是 **UTF-8** 字节（Go 的 `[]byte(s)`），不是 `js_bytes`。
/// 两处口径不同，混用会让 L48..L59 整片跑偏。
fn digest_twice(text: &str) -> [u8; 32] {
    let mut first = Vec::with_capacity(text.len() + SALT.len());
    first.extend_from_slice(text.as_bytes());
    first.extend_from_slice(SALT);
    sm3_hash(&sm3_hash(&first))
}

/// 取摘要里 offset 之后第一个不等于 sentinel 的字节，全中就回退 fallback。
fn canary_of(d: &[u8], offset: usize, sentinel: u8, fallback: u8) -> u8 {
    for &b in &d[offset..] {
        if b != sentinel {
            return b;
        }
    }
    fallback
}

/// 小端写 n 个字节。
fn write_le(f: &mut [u8; FIELD_SLOTS], first: usize, v: i64, n: usize) {
    for i in 0..n {
        f[first + i] = (v >> (8 * i)) as u8;
    }
}

// ───────────────────────────── 50 个字段 ─────────────────────────────

/// 构造 50 个标量字段（下标即 L 号）。
fn build_fields(query: &str, body: &str, now: i64, user_agent: &str) -> [u8; FIELD_SLOTS] {
    let mut f = [0u8; FIELD_SLOTS];

    let qd = digest_twice(query);
    let bd = digest_twice(body);
    // UA 走的是另一条路：SDK 变体 RC4(key=[0,1,14]) 加密 jsBytes(UA)，再 S3 字母表
    // base64、再 SM3。和 query/body 的 digest_twice 完全不同，别统一。
    let ua_rc4 = sdk_rc4(&[0, 1, 14], &js_bytes(user_agent.trim()));
    let ud = sm3_hash(b64(&ua_rc4, ALPHABET_S3).as_bytes());

    // 常量字段：L24=41、L27=6、L28=3、L35=1、L36=0、L38=0x21、L39=0、L66=3。
    f[24] = 41;
    f[27] = 6;
    f[28] = 3;
    f[35] = 1;
    f[36] = 0;
    f[38] = 0x21;
    f[39] = 0;
    f[66] = 3;
    // L26：自 2024-07-24T16:00:00Z 起的双周数。
    f[26] = ((now - FORTNIGHT_EPOCH) / (1000 * 60 * 60 * 24 * 14)) as u8;

    let info = js_bytes(DEFAULT_BROWSER_INFO);
    f[79] = info.len() as u8;
    f[80] = (info.len() >> 8) as u8;
    let tail = js_bytes(&format!("{},", (now + 3) & 0xFF));
    f[84] = tail.len() as u8;
    f[85] = (tail.len() >> 8) as u8;

    write_le(&mut f, 29, now, 6);
    write_le(&mut f, 44, 14, 4);
    write_le(&mut f, 40, 0, 4);
    write_le(&mut f, 60, now - 1, 6);
    write_le(&mut f, 67, PAGE_ID, 4);
    write_le(&mut f, 71, AID, 4);

    // 三条「链」：每个摘要取两个定字节 + 一个哨兵扫描字节。
    // 顺序是 query → body → UA，slot 分别 48/49/51、52/53/55、56/57/59。
    let mut chain = |d: &[u8; 32], slots: [usize; 3], i0: usize, i1: usize, canary: (usize, u8, u8)| {
        f[slots[0]] = d[i0];
        f[slots[1]] = d[i1];
        f[slots[2]] = canary_of(d, canary.0, canary.1, canary.2);
    };
    chain(&qd, [48, 49, 51], 9, 18, (3, 11, 12));
    chain(&bd, [52, 53, 55], 10, 19, (4, 8, 9));
    chain(&ud, [56, 57, 59], 11, 21, (5, 12, 13));

    f
}

// ───────────────────────────── 噪声 ─────────────────────────────

/// 把两字节摊到四字节，各取一半来自噪声。`None` 表示该半来自本次噪声。
fn mask_pair(draw: &mut dyn Draw, a: u8, b: u8, low: Option<u8>, high: Option<u8>) -> [u8; 4] {
    let noise = draw.int_n(65535);
    let l = low.unwrap_or((noise & 0xFF) as u8);
    let h = high.unwrap_or(((noise >> 8) & 0xFF) as u8);
    [
        (l & 0xAA) | (a & 0x55),
        (l & 0x55) | (a & 0xAA),
        (h & 0xAA) | (b & 0x55),
        (h & 0x55) | (b & 0xAA),
    ]
}

/// 「探针」噪声：110..239 之间的偶数会被抬 1，落成 110..240 的奇数带。
fn probe_noise(draw: &mut dyn Draw) -> u8 {
    let v = draw.int_n(240);
    let v = if v > 109 { v + v % 2 + 1 } else { v };
    v as u8
}

/// 每 3 字节正文 + 1 字节噪声展开成 4 字节载体。尾部不足 3 字节时按原样输出。
fn expand_noise(draw: &mut dyn Draw, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() / 3 * 4 + 4);
    let mut off = 0;
    while off < body.len() {
        let g = &body[off..(off + 3).min(body.len())];
        if g.len() < 3 {
            out.push(g[0]);
            if g.len() > 1 && g[1] != 0 {
                out.push(g[1]);
            }
            off += 3;
            continue;
        }
        let noise = draw.int_n(1000) as u8;
        for i in 0..3 {
            out.push((noise & NOISE_MASKS[i]) | (g[i] & DATA_MASKS[i]));
        }
        out.push((g[0] & NOISE_MASKS[0]) | (g[1] & NOISE_MASKS[1]) | (g[2] & NOISE_MASKS[2]));
        off += 3;
    }
    out
}

// ───────────────────────────── 主流程 ─────────────────────────────

/// 可注入时间与随机源的签名入口（测试用）。
fn sign_with(
    query: &str,
    body: &str,
    now: i64,
    user_agent: &str,
    draw: &mut dyn Draw,
) -> String {
    let f = build_fields(query, body, now, user_agent);

    // 版本头：前 4 字节两半都来自噪声；后 4 字节低半是探针、高半报告「探针完好」。
    let mut version = mask_pair(draw, 1, 0, None, None).to_vec();
    let probe = probe_noise(draw);
    let high = (draw.int_n(255) & 0x4D | 0xB2) as u8;
    version.extend_from_slice(&mask_pair(draw, 1, 0, Some(probe), Some(high)));

    // 校验字节：先 XOR 版本头，再 XOR 50 个字段。
    let mut checksum: u8 = 0;
    for &b in &version {
        checksum ^= b;
    }
    let mut plain = Vec::with_capacity(128);
    for &n in FIELD_ORDER.iter() {
        checksum ^= f[n];
        plain.push(f[n]);
    }
    plain.extend_from_slice(&js_bytes(DEFAULT_BROWSER_INFO));
    plain.extend_from_slice(&js_bytes(&format!("{},", (now + 3) & 0xFF)));
    plain.push(checksum);

    // 头部噪声：第二个字节报告「Chrome」（0..39 档）。
    let hd = draw.int_n(40) as u8;
    let header = mask_pair(draw, 3, 82, None, Some(hd));

    let frame = expand_noise(draw, &plain);
    let mut sealed_input = version;
    sealed_input.extend_from_slice(&frame);
    let sealed = sdk_rc4(&[PAYLOAD_KEY], &sealed_input);

    let mut all = header.to_vec();
    all.extend_from_slice(&sealed);
    b64(&all, ALPHABET_S4)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 计算 a_bogus。`query` 是**不含** `a_bogus` 的参数字符串，`body` 是请求体
/// （GET 传 `""`；POST 必须传真实 body，否则字段 L52//L53/L55 会算错）。
pub fn sign_request(query: &str, body: &str, user_agent: &str) -> String {
    sign_with(query, body, now_ms(), user_agent, &mut OsDraw)
}

/// 详情/普通接口的 a_bogus（GET，无 body）。
pub fn sign_detail(params: &str, user_agent: &str) -> String {
    sign_request(params, "", user_agent)
}

/// 回复类接口的 a_bogus。
///
/// 2026-12-14 结论：**新版算法没有「回复专用」变体**——旧的 `(0,1,8)`/`(0,1,14)`
/// 分叉属于那套错误算法。这里保留函数只为兼容调用点，行为与 `sign_detail` 相同。
pub fn sign_reply(params: &str, user_agent: &str) -> String {
    sign_request(params, "", user_agent)
}

/// 按 uri 选择签名模式（保留兼容；现在两种模式一致）。
pub fn sign_for_uri(uri: &str, params: &str, user_agent: &str) -> String {
    let _ = uri;
    sign_request(params, "", user_agent)
}

/// 把参数表拼成待签名的 query 串（`k=quote(v)` 以 `&` 连接）。
pub fn build_query(params: &std::collections::BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 与 Go `url.QueryEscape` 对齐的 query 值编码（用于把 a_bogus 挂到 URL 上）。
///
/// a_bogus 里会出现 `+` `/` `=` `-` `_`：`+` 在 query 里表示空格，必须转义，
/// 否则服务端拿到的签名串会被改掉一个字节。
pub fn query_encode(value: &str) -> String {
    urlencode(value)
}

/// 与 Python `urllib.parse.quote` 对齐：只保留 `A-Za-z0-9_.-~`。
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    // ── 基础原语 ──

    #[test]
    fn sm3_known_vectors() {
        // GB/T 32905-2016 附录 A 例 1。
        assert_eq!(
            hex(&sm3_hash(b"abc")),
            "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
        );
        assert_eq!(
            hex(&sm3_hash(
                b"abcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcd"
            )),
            "debe9ff92275b8a138604889c18e5a4d6fdb70e5387e5765293dcba39c0c5732"
        );
    }

    #[test]
    fn js_bytes_is_utf16_view_not_utf8() {
        // ASCII 一字节；U+0100 以上两字节大端；U+4E2D（中）= 4e 2d。
        assert_eq!(js_bytes("A"), vec![0x41u8]);
        assert_eq!(js_bytes("中"), vec![0x4Eu8, 0x2D]);
        assert_eq!(js_bytes("A中"), vec![0x41u8, 0x4E, 0x2D]);
        // UTF-8 会是 e4 b8 ad，三者不同，这条锁住口径。
        assert_ne!(js_bytes("中"), "中".as_bytes().to_vec());
    }

    #[test]
    fn sdk_rc4_is_involutive_with_same_key() {
        let key = [PAYLOAD_KEY];
        let data = b"the quick brown fox".to_vec();
        let once = sdk_rc4(&key, &data);
        assert_ne!(once, data);
        assert_eq!(sdk_rc4(&key, &once), data);
    }

    #[test]
    fn b64_pads_to_multiple_of_four() {
        for n in 0..12usize {
            let s = b64(&vec![0x41u8; n], ALPHABET_S4);
            assert_eq!(s.len() % 4, 0, "len {n} -> {s}");
        }
        assert_eq!(b64(b"", ALPHABET_S4), "");
    }

    // ── 解码器（只测试用，与 Go 版 abogus_test.go 的 decode 同构） ──

    fn unb64(s: &str, alphabet: &str) -> Vec<u8> {
        let table = alphabet.as_bytes();
        let body = s.trim_end_matches('=');
        let mut out = Vec::new();
        let bytes = body.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let chunk = &bytes[i..(i + 4).min(bytes.len())];
            let mut blk: u32 = 0;
            for &c in chunk {
                let idx = table
                    .iter()
                    .position(|&t| t == c)
                    .unwrap_or_else(|| panic!("not an alphabet digit: {}", c as char));
                blk = (blk << 6) | idx as u32;
            }
            blk <<= 6 * (4 - chunk.len());
            for sh in [16u32, 8, 0].into_iter().take(chunk.len().saturating_sub(1)) {
                out.push((blk >> sh) as u8);
            }
            i += 4;
        }
        out
    }

    /// 返回 a_bogus 里掩进四字节的 `(a, b)` 原值（注意不是 low/high）。
    fn unmask_pair(c: &[u8]) -> (u8, u8) {
        ((c[0] & 0x55) | (c[1] & 0xAA), (c[2] & 0x55) | (c[3] & 0xAA))
    }

    /// 拆开 a_bogus：字段、browserInfo、内嵌时间、校验是否通过。
    fn decode(v: &str) -> ([u8; FIELD_SLOTS], String, i64, bool) {
        let p = unb64(v, ALPHABET_S4);
        let (a, b) = unmask_pair(&p[..4]);
        assert_eq!((a, b), (3, 82), "header magic");
        let plain = sdk_rc4(&[PAYLOAD_KEY], &p[4..]);
        let ver = &plain[..8];
        let frame = &plain[8..];
        let mut un = Vec::new();
        let mut off = 0;
        while off + 4 <= frame.len() {
            let g = &frame[off..off + 4];
            for i in 0..3 {
                un.push((g[i] & DATA_MASKS[i]) | (g[3] & NOISE_MASKS[i]));
            }
            off += 4;
        }
        let mut f = [0u8; FIELD_SLOTS];
        for (i, &n) in FIELD_ORDER.iter().enumerate() {
            f[n] = un[i];
        }
        let info_len = f[79] as usize | (f[80] as usize) << 8;
        let tail_len = f[84] as usize | (f[85] as usize) << 8;
        let end = FIELD_ORDER.len() + info_len + tail_len;
        let mut sum: u8 = 0;
        for &x in ver {
            sum ^= x;
        }
        for &n in FIELD_ORDER.iter() {
            sum ^= f[n];
        }
        let ok = un.get(end).copied() == Some(sum);
        let info = String::from_utf8_lossy(&un[FIELD_ORDER.len()..FIELD_ORDER.len() + info_len])
            .into_owned();
        let mut now: i64 = 0;
        for i in 0..6 {
            now |= (f[29 + i] as i64) << (8 * i);
        }
        (f, info, now, ok)
    }

    // ── 浏览器 oracle 回归 ──

    struct Scripted {
        draws: Vec<u32>,
        at: usize,
    }

    impl Draw for Scripted {
        fn int_n(&mut self, n: u32) -> u32 {
            let v = match self.draws.get(self.at) {
                Some(&v) => v,
                None => panic!("脚本化抽签用尽（第 {} 次）", self.at + 1),
            };
            self.at += 1;
            assert!(v < n, "脚本值 {v} 越界 {n}（第 {} 次）", self.at);
            v
        }
    }

    const ORACLE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=7372484719365098803&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&browser_online=true&engine_name=Blink&engine_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC";
    const ORACLE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

    /// 三条 bdms.js 1.0.1.19-fix.01 的真实产物（2026-09-09 采集）+ 各自的抽签脚本。
    const ORACLE: [(&str, [u32; 39]); 3] = [
        (
            "QyUVhFWEmq5nFd/tmcJuHtnlDFgMNTSySTi2WjKPyOu8LheY58Pe/PGbaxLLshEybbBzho372xMAYEdcpUUhp9HpLmkkuBGSCGVc960Lhqw4G0kQLHb0euvzowMxUcGqaAV4ilU6gUrogfxAkHdm/dl9yKoK5bWBPZOWk/ucE9sg1MyAgpnePpbdOhPxUJOf",
            [
                5002, 157, 8, 0, 22, 111, 1, 18, 20, 198, 22, 197, 207, 206, 118, 84, 74, 35, 33, 28,
                123, 108, 212, 182, 217, 107, 6, 54, 60, 58, 109, 40, 209, 59, 223, 40, 230, 143, 225,
            ],
        ),
        (
            "d6UnDHtLd2AbCdFSYcJmHtrlhF9lNP8ySTidWGOPtOK0yqFYCWPr/OGbnxLwsZjybbpzhFV70xM/YddcpsXkpCHkFmkfuQsjctV59X8LMqq4TFiQEqbkewvzuw0nU5sqlQ5GiAWI2Uro6fnAkqdE/BAyeKoeQc8BFZxSkMYbO9BhZFyAgZc1PQtdxXTYUCcj",
            [
                10310, 207, 65, 0, 35, 77, 165, 86, 168, 194, 163, 34, 82, 250, 83, 86, 182, 17, 102,
                178, 102, 28, 172, 92, 196, 211, 152, 197, 102, 126, 68, 214, 164, 9, 228, 235, 140,
                126, 69,
            ],
        ),
        (
            "Ey05hH7wQNR5cVKGYCJDHSrlhFL/NsuybGTQWbPT9OK0LwlYc8P-/Otcbxo74hEybbpThqVHhxMlbdncq0UwpH9kwmkfuQ4yctV596moMqqRT0kQgNjzewvzuwMn0bTql/5Ui1WI/UJogjnAirdE/p5yyKLeQcuBFZObkMzbP9BXZFgADZnlPQbDTXTz06dy",
            [
                23365, 98, 4, 0, 31, 195, 237, 70, 19, 217, 221, 78, 107, 209, 167, 82, 20, 76, 144, 74,
                98, 28, 191, 119, 58, 211, 114, 161, 214, 188, 133, 123, 44, 15, 161, 247, 150, 17, 42,
            ],
        ),
    ];

    /// ★ 决定性回归：给定 oracle 样本里嵌的时间与同一套抽签，我们的签名必须
    /// **逐字节**等于浏览器产物。只要有任何一个常量、掩码、字段顺序或抽签顺序
    /// 错了，这条就会挂。
    #[test]
    fn matches_browser_oracle() {
        for (idx, (sig, draws)) in ORACLE.iter().enumerate() {
            assert_eq!(sig.len(), 192, "sample{idx} 长度");
            let (_f, info, now, ok) = decode(sig);
            assert!(ok, "sample{idx} 校验字节不通过（解码器本身有问题）");
            assert_eq!(info, DEFAULT_BROWSER_INFO, "sample{idx} browserInfo");

            let mut draw = Scripted {
                draws: draws.to_vec(),
                at: 0,
            };
            let mine = sign_with(ORACLE_QUERY, "", now, ORACLE_UA, &mut draw);
            assert_eq!(draw.at, 39, "sample{idx} 抽签次数");
            assert_eq!(mine, *sig, "sample{idx} 签名不一致");

            // 回解自己也必须通过校验，且字段与浏览器版本一致。
            let (mf, _, mnow, mok) = decode(&mine);
            assert!(mok);
            assert_eq!(mnow, now);
            let (bf, _, _, _) = decode(sig);
            // 跳过 L60..L65（now-1 与浮点噪声车道），其余必须完全一致。
            for &n in FIELD_ORDER.iter() {
                if (60..66).contains(&n) {
                    continue;
                }
                assert_eq!(mf[n], bf[n], "L{n} 不一致");
            }
        }
    }

    /// 线上路径（真随机源、真时间）也得产出结构合法的签名。
    #[test]
    fn signature_is_self_consistent() {
        let sig = sign_request(ORACLE_QUERY, "", ORACLE_UA);
        assert!(sig.len() % 4 == 0, "base64 长度应是 4 的倍数：{}", sig.len());
        let (_, info, now, ok) = decode(&sig);
        assert!(ok, "自己算的签名校验字节不通过");
        assert_eq!(info, DEFAULT_BROWSER_INFO);
        let delta = (now_ms() - now).abs();
        assert!(delta < 10_000, "内嵌时间偏离过大：{delta} ms");
    }

    /// 同一 query 两次签名应当不同（噪声不同），但解出的确定性字段相同。
    #[test]
    fn noise_varies_but_fields_are_stable() {
        let a = sign_request(ORACLE_QUERY, "", ORACLE_UA);
        let b = sign_request(ORACLE_QUERY, "", ORACLE_UA);
        assert_ne!(a, b, "两次签名相同说明噪声没生效");
        let (fa, _, na, _) = decode(&a);
        let (fb, _, nb, _) = decode(&b);
        for &n in FIELD_ORDER.iter() {
            // L29..L34（时间）、L60..L65（now-1 车道）允许不同。
            if (29..35).contains(&n) || (60..66).contains(&n) {
                continue;
            }
            assert_eq!(fa[n], fb[n], "L{n} 不该随噪声变化");
        }
        assert!((na - nb).abs() < 10_000);
    }

    /// POST 的 body 参与签名（L52/L53/L55 走 body 摘要）。body 不同则字段不同。
    #[test]
    fn body_changes_chain_fields() {
        let q = "aid=6383&aweme_id=1";
        let (f0, _, _, _) = decode(&sign_request(q, "", ORACLE_UA));
        let (f1, _, _, _) = decode(&sign_request(q, "text=hi", ORACLE_UA));
        let changed: Vec<usize> = [52usize, 53, 55]
            .into_iter()
            .filter(|&n| f0[n] != f1[n])
            .collect();
        assert!(!changed.is_empty(), "body 没有参与签名，L52/L53/L55 完全没变");
    }
}
