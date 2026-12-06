//! 抖音 a_bogus 签名（移植自 better-douyin-py/src/api/sign.py，纯 Rust 实现）。
//!
//! 结构：SM3 摘要 + RC4 流加密 + 自定义字母表 base64。

const IV: [u32; 8] = [
    0x7380166F, 0x4914B2B9, 0x172442D7, 0xDA8A0600, 0xA96F30BC, 0x163138AA, 0xE38DEE4D, 0xB0FB0E4E,
];

const S4: &[u8; 65] = b"Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe=";
const S3: &[u8; 64] = b"ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";

const WINDOW_ENV_STR: &str = "1536|747|1536|834|0|30|0|0|1536|834|1536|864|1525|747|24|24|Win32";

#[inline]
fn rotl(x: u32, n: u32) -> u32 {
    let n = n % 32;
    if n == 0 {
        x
    } else {
        x.rotate_left(n)
    }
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
        let mut w_prime = [0u32; 64];
        for i in 0..64 {
            w_prime[i] = w[i] ^ w[i + 4];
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
            let tt1 = ff.wrapping_add(a[3]).wrapping_add(ss2).wrapping_add(w_prime[i]);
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

/// 标准 RC4。
pub fn rc4_encrypt(plaintext: &[u8], key: &[u8]) -> Vec<u8> {
    assert!(!key.is_empty(), "RC4 key cannot be empty");
    let mut s: [u8; 256] = [0; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j: u8 = 0;
    for i in 0..256usize {
        j = j
            .wrapping_add(s[i])
            .wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i: u8 = 0;
    let mut j: u8 = 0;
    let mut out = Vec::with_capacity(plaintext.len());
    for &byte in plaintext {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let t = s[(s[i as usize].wrapping_add(s[j as usize])) as usize];
        out.push(t ^ byte);
    }
    out
}

/// 自定义字母表 base64 编码。
pub fn custom_base64_encode(data: &[u8], table: &[u8], pad: bool) -> String {
    let mut result = String::with_capacity(data.len() * 4 / 3 + 4);
    let full = data.len() - data.len() % 3;
    for chunk in data[..full].chunks(3) {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        result.push(table[((n >> 18) & 0x3F) as usize] as char);
        result.push(table[((n >> 12) & 0x3F) as usize] as char);
        result.push(table[((n >> 6) & 0x3F) as usize] as char);
        result.push(table[(n & 0x3F) as usize] as char);
    }
    match data.len() - full {
        1 => {
            let n = (data[full] as u32) << 16;
            result.push(table[((n >> 18) & 0x3F) as usize] as char);
            result.push(table[((n >> 12) & 0x3F) as usize] as char);
            if pad {
                result.push_str("==");
            }
        }
        2 => {
            let n = ((data[full] as u32) << 16) | ((data[full + 1] as u32) << 8);
            result.push(table[((n >> 18) & 0x3F) as usize] as char);
            result.push(table[((n >> 12) & 0x3F) as usize] as char);
            result.push(table[((n >> 6) & 0x3F) as usize] as char);
            if pad {
                result.push('=');
            }
        }
        _ => {}
    }
    result
}

#[inline]
fn mix_random_byte(value: u32, value_mask: u32, salt: u32, salt_mask: u32) -> u8 {
    (((value & value_mask) | (salt & salt_mask)) & 0xFF) as u8
}

/// 12 字节随机前缀（与 Python 版同算法：用纳秒时间戳三段混入）。
fn generate_random_bytes() -> [u8; 12] {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let r1 = (((now & 0xFFFF_FFFF) as u64).wrapping_mul(10000) % 10000) as u32;
    let r2 = ((((now >> 32) & 0xFFFF_FFFF) as u64).wrapping_mul(10000) % 10000) as u32;
    let r3 = ((((now >> 16) & 0xFFFF_FFFF) as u64).wrapping_mul(10000) % 10000) as u32;
    [
        mix_random_byte(r1, 0xAA, 3, 0x55),
        mix_random_byte(r1, 0x55, 3, 0xAA),
        mix_random_byte(r1 >> 8, 0xAA, 45, 0x55),
        mix_random_byte(r1 >> 8, 0x55, 45, 0xAA),
        mix_random_byte(r2, 0xAA, 1, 0x55),
        mix_random_byte(r2, 0x55, 1, 0xAA),
        mix_random_byte(r2 >> 8, 0xAA, 0, 0x55),
        mix_random_byte(r2 >> 8, 0x55, 0, 0xAA),
        mix_random_byte(r3, 0xAA, 1, 0x55),
        mix_random_byte(r3, 0x55, 1, 0xAA),
        mix_random_byte(r3 >> 8, 0xAA, 5, 0x55),
        mix_random_byte(r3 >> 8, 0x55, 5, 0xAA),
    ]
}

const CHECKSUM_INDEXES: [usize; 43] = [
    18, 20, 26, 30, 38, 40, 42, 21, 27, 31, 35, 39, 41, 43, 22, 28, 32, 36, 23, 29, 33, 37, 44, 45,
    46, 47, 48, 49, 50, 24, 25, 52, 53, 54, 55, 57, 58, 59, 60, 65, 66, 70, 71,
];

fn generate_rc4_bb(params: &str, user_agent: &str, args: (u32, u32, u32)) -> Vec<u8> {
    let start_time = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)) as u32;

    let params_hash2 = sm3_hash(&sm3_hash(params.as_bytes()));
    let cus_hash2 = sm3_hash(&sm3_hash(b"cus"));

    let ua_key = [0u8, 1, (args.2 & 0xFF) as u8];
    let ua_encrypted = rc4_encrypt(user_agent.as_bytes(), &ua_key);
    let ua_encoded = custom_base64_encode(&ua_encrypted, S3, false);
    let ua_hash = sm3_hash(ua_encoded.as_bytes());

    let end_time = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)) as u32;

    let mut b = [0u8; 73];
    b[8] = 3;
    b[44..48].copy_from_slice(&end_time.to_be_bytes());
    b[20..24].copy_from_slice(&start_time.to_be_bytes());
    b[26..30].copy_from_slice(&args.0.to_be_bytes());
    b[34..38].copy_from_slice(&args.2.to_be_bytes());
    b[38] = params_hash2[21];
    b[39] = params_hash2[22];
    b[40] = cus_hash2[21];
    b[41] = cus_hash2[22];
    b[42] = ua_hash[23];
    b[43] = ua_hash[24];
    b[18] = 44;
    b[51] = (6241u32 >> 8) as u8;
    b[56] = (6383u32 & 0xFF) as u8;
    b[57] = (6383u32 & 0xFF) as u8;
    b[58] = ((6383u32 >> 8) & 0xFF) as u8;

    let window_env_bytes = WINDOW_ENV_STR.as_bytes();
    b[64] = window_env_bytes.len() as u8;
    b[65] = window_env_bytes.len() as u8;

    let mut checksum: u8 = 0;
    for index in CHECKSUM_INDEXES {
        checksum ^= b[index];
    }
    b[72] = checksum;

    let mut bb: Vec<u8> = Vec::with_capacity(128);
    bb.extend_from_slice(&b[18..19]);
    bb.extend_from_slice(&b[20..21]);
    bb.extend_from_slice(&b[52..55]);
    bb.extend_from_slice(&b[26..59]);
    bb.extend_from_slice(&b[38..44]);
    bb.extend_from_slice(&b[21..23]);
    bb.extend_from_slice(&b[27..38]);
    bb.extend_from_slice(&b[44..61]);
    bb.extend_from_slice(&b[24..26]);
    bb.extend_from_slice(&b[65..67]);
    bb.extend_from_slice(&b[70..72]);
    bb.extend_from_slice(window_env_bytes);
    bb.push(b[72]);
    rc4_encrypt(&bb, b"y")
}

fn sign(params: &str, user_agent: &str, args: (u32, u32, u32)) -> String {
    let mut combined = Vec::with_capacity(96);
    combined.extend_from_slice(&generate_random_bytes());
    combined.extend_from_slice(&generate_rc4_bb(params, user_agent, args));
    let mut out = custom_base64_encode(&combined, S4, true);
    out.push('=');
    out
}

/// 把参数表拼成待签名的 query 串（与 Python 版一致：`k=quote(str(v))` 以 `&` 连接）。
pub fn build_query(params: &std::collections::BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 与 Python `urllib.parse.quote` 对齐：只保留 `A-Za-z0-9_.-~` 与 `/`。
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

/// 详情/普通接口的 a_bogus。
pub fn sign_detail(params: &str, user_agent: &str) -> String {
    sign(params, user_agent, (0, 1, 14))
}

/// 回复类接口的 a_bogus。
pub fn sign_reply(params: &str, user_agent: &str) -> String {
    sign(params, user_agent, (0, 1, 8))
}

/// 按 uri 选择签名模式（与 Python 版一致：含 `reply` 走 reply 模式）。
pub fn sign_for_uri(uri: &str, params: &str, user_agent: &str) -> String {
    if uri.contains("reply") {
        sign_reply(params, user_agent)
    } else {
        sign_detail(params, user_agent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn sm3_known_vectors() {
        // 标准测试向量。
        assert_eq!(
            hex(&sm3_hash(b"abc")),
            "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
        );
        assert_eq!(
            hex(&sm3_hash(b"abcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcd")),
            "debe9ff92275b8a138604889c18e5a4d6fdb70e5387e5765293dcba39c0c5732"
        );
    }

    #[test]
    fn rc4_known_vector() {
        // RFC 6229 风格：key "Key", plaintext "Plaintext"
        let out = rc4_encrypt(b"Plaintext", b"Key");
        assert_eq!(hex(&out), "bbf316e8d940af0ad3");
    }

    /// ★ 2026-12-05 取证结论的防回归锁：**本仓库的 a_bogus 与线上不是同一算法**。
    ///
    /// 独立取证（`_cap_abogus.py` 抓真实 douyin.com 页面自己签出的 a_bogus）：
    ///   真实值 percent-decode 后长度 **188**，首字符 `Q`，尾 `=`；
    ///   本函数对同一 query/UA 算出来长度 **213**，尾 `==`。
    /// 213 不是 4 的倍数，说明拼接的随机段 + bb 段总长与线上差 25 字节。
    ///
    /// 这条测试**不是**断言我们正确，而是断言"长度仍然是错的 213"。一旦有人把
    /// a_bogus 真正修对，它会失败，提醒同时去掉 `send_text` 里"默认不签名"的临时措施。
    #[test]
    fn abogus_length_still_differs_from_live() {
        let sig = sign_detail("aid=6383&is_full=1&msToken=abc", "Mozilla/5.0 test");
        assert_eq!(
            sig.len(),
            213,
            "a_bogus 长度变了（{}）：若已与线上 188 对齐，请同时删除 send_text 里默认不带 signed query 的临时措施",
            sig.len()
        );
    }

    #[test]
    fn a_bogus_shape() {
        let sig = sign_detail("aid=6383&count=10", "Mozilla/5.0 test");
        assert!(sig.len() > 100, "signature too short: {sig}");
        assert!(sig.ends_with("==") || sig.ends_with('='));
    }
}
