//! 私信图片上传：`/aweme/v1/web/im/upload/config/v2` 拿 VOD 临时授权，再直传
//! `vod.bytedanceapi.com`，最后把上传结果拼成 IM 消息体（`aweType 2702/2703`）。
//!
//! 参考项目 `internal/dy/im_upload.go::uploadDM`（image 分支）与
//! `internal/dy/comment_upload.go::aws4Authorization`。
//!
//! 为什么不能「把图片塞进 JSON 直接发」：
//! 私信里的图片消息内容只是一份**引用**（`{oid, skey, md5, data_size, 宽高}`），
//! 真正的字节必须先走抖音自己的对象存储（VOD）。所以发送图片是三步：
//!   1. 用登录态换一次 STS（`space_name/access_key_id/secret_access_key/session_token`）；
//!   2. ApplyUploadInner → 往 CDN 传字节 → CommitUploadInner，拿回 `oid/skey/md5`；
//!   3. 把第 2 步的结果当 `kind=27` 的消息内容发出去。
//!
//! 第 1、2 步全程 **AWS4-HMAC-SHA256** 签名（VOD 是字节跳动的 S3 兼容网关），
//! 所以这里手写了一份最小签名器：只签 `x-amz-*` 头、路径恒为 `/`、region
//! `cn-north-1`、service `vod` —— 与参考实现逐字段对齐。
//!
//! 凭据是**一次性的**：每次上传都重新换一次，不缓存、不落盘、不进日志。

use std::collections::BTreeMap;
use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::http::DouyinClient;

/// 参考实现的上限：抖音网页版单张评论/私信图片 10MB。
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

const IM_UPLOAD_CONFIG: &str = "/aweme/v1/web/im/upload/config/v2";
const VOD_GATEWAY: &str = "https://vod.bytedanceapi.com";
const VOD_VERSION: &str = "2020-11-19";
const VOD_REGION: &str = "cn-north-1";
const VOD_SERVICE: &str = "vod";
/// 分片阈值。参考实现 5MB（>200MB 时 10MB）；图片最多 10MB，只可能落 1~2 片。
const PART_SIZE: usize = 5 * 1024 * 1024;

/// 一次上传拿到的结果，字段名与提交响应（`Result.Results[0].Encryption`）一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedImage {
    pub uri: String,
    pub secret_key: String,
    pub source_md5: String,
    pub size: i64,
    pub width: i64,
    pub height: i64,
}

/// 把 `data:image/png;base64,xxxx` 解成字节。
///
/// 前端（`friends-status-view`）用 `FileReader.readAsDataURL` 读文件，只有这一种形状；
/// 这里同时认「裸 base64」（没有 `data:` 前缀）—— 参考实现也允许直接给字节。
pub fn decode_data_url(raw: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("图片内容为空".to_string());
    }
    let body = match trimmed.strip_prefix("data:") {
        Some(rest) => {
            let (meta, payload) = rest
                .split_once(',')
                .ok_or_else(|| "图片 data URL 缺少逗号分隔".to_string())?;
            if !meta.to_ascii_lowercase().contains(";base64") {
                return Err("只支持 base64 编码的图片 data URL".to_string());
            }
            payload
        }
        None => trimmed,
    };
    // 13MB 的串不做无谓复制：只有真的含空白（前端换了行/粘贴时常见）才过滤一次。
    let cleaned;
    let payload = if body.bytes().any(|b| b.is_ascii_whitespace()) {
        cleaned = body
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>();
        cleaned.as_str()
    } else {
        body
    };
    let engine = base64::engine::general_purpose::STANDARD;
    let bytes = engine
        .decode(payload.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload.as_bytes()))
        .map_err(|e| format!("图片 base64 解码失败：{e}"))?;
    if bytes.is_empty() {
        return Err("图片内容为空".to_string());
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "图片超过 10MB（{} 字节），抖音不支持上传",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// 从文件名 / MIME 里取扩展名（小写、不含点）。
pub fn image_ext(file_name: &str, mime_type: &str) -> String {
    if let Some((_, ext)) = file_name.rsplit_once('.') {
        let ext = ext.trim().to_ascii_lowercase();
        if !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return ext;
        }
    }
    match mime_type.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg".to_string(),
        "image/png" => "png".to_string(),
        "image/gif" => "gif".to_string(),
        "image/webp" => "webp".to_string(),
        _ => "jpg".to_string(),
    }
}

/// 上传一张图片，返回**可以直接当 `kind=27` 消息内容**的 JSON。
///
/// `width`/`height` 是前端解码出来的像素尺寸，只当**兜底**：服务端提交响应里
/// 会给 `img_width`/`img_height`（更权威），拿不到时才用这两个。缺了宽高的图片
/// 消息在客户端里会以 0x0 渲染，等于一张看不见的图。
pub async fn upload_image(
    http: &reqwest::Client,
    client: &DouyinClient,
    uid: &str,
    data: &[u8],
    file_name: &str,
    mime_type: &str,
    width: i64,
    height: i64,
) -> Result<Value, String> {
    if uid.trim().is_empty() {
        return Err("缺少登录账号的数字 uid，无法上传图片".to_string());
    }
    if data.is_empty() {
        return Err("图片内容为空".to_string());
    }
    if data.len() > MAX_IMAGE_BYTES {
        return Err("图片超过 10MB，抖音不支持上传".to_string());
    }
    let ext = image_ext(file_name, mime_type);
    let space = load_space(client).await?;
    let result = upload_to_vod(http, &space, data, uid, file_name).await?;
    Ok(image_content(&result, &ext, width, height))
}

/// 图片消息内容（参考 `uploadDM` 的 image 分支）。
///
/// `aweType`：普通图片 2702，GIF 2703 —— 前端 `Z0()` 里也是这两个数字。
pub fn image_content(
    uploaded: &UploadedImage,
    ext: &str,
    fallback_width: i64,
    fallback_height: i64,
) -> Value {
    let awe_type = if ext.eq_ignore_ascii_case("gif") {
        2703
    } else {
        2702
    };
    let width = if uploaded.width > 0 {
        uploaded.width
    } else {
        fallback_width.max(0)
    };
    let height = if uploaded.height > 0 {
        uploaded.height
    } else {
        fallback_height.max(0)
    };
    json!({
        "aweType": awe_type,
        "resource_url": {
            "oid": uploaded.uri,
            "skey": uploaded.secret_key,
            "md5": uploaded.source_md5,
            "data_size": uploaded.size,
        },
        "cover_width": width,
        "cover_height": height,
        "md5": uploaded.source_md5,
        "from_gallery": 1,
        "check_pics": [],
    })
}

#[derive(Debug, Clone)]
struct VodSpace {
    name: String,
    access: String,
    secret: String,
    session: String,
}

#[derive(Debug, Clone)]
struct UploadAddress {
    host: String,
    store_uri: String,
    auth: String,
    session_key: String,
    upload_id: String,
    extra_headers: Vec<(String, String)>,
}

pub(crate) fn value_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = value;
    for key in path {
        cur = cur.get(*key)?;
    }
    Some(cur)
}

pub(crate) fn str_at(value: &Value, path: &[&str]) -> String {
    value_at(value, path)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn int_at(value: &Value, path: &[&str]) -> i64 {
    match value_at(value, path) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// 换一次 VOD 上传授权（`public_image_config`）。
async fn load_space(client: &DouyinClient) -> Result<VodSpace, String> {
    let body = crate::im::get_json(client, IM_UPLOAD_CONFIG)
        .await
        .map_err(|e| format!("抖音未返回附件上传授权：{e}"))?;
    let space = VodSpace {
        name: str_at(&body, &["public_image_config", "space_name"]),
        access: str_at(&body, &["public_image_config", "access_key_id"]),
        secret: str_at(&body, &["public_image_config", "secret_access_key"]),
        session: str_at(&body, &["public_image_config", "session_token"]),
    };
    if space.name.is_empty()
        || space.access.is_empty()
        || space.secret.is_empty()
        || space.session.is_empty()
    {
        return Err("抖音未返回附件上传授权".to_string());
    }
    Ok(space)
}

async fn upload_to_vod(
    http: &reqwest::Client,
    space: &VodSpace,
    data: &[u8],
    uid: &str,
    file_name: &str,
) -> Result<UploadedImage, String> {
    let addr = apply_upload(http, space, data.len() as i64).await?;
    upload_parts(http, &addr, data, uid, file_name).await?;
    commit_upload(http, space, &addr).await
}

async fn apply_upload(
    http: &reqwest::Client,
    space: &VodSpace,
    size: i64,
) -> Result<UploadAddress, String> {
    let mut query = BTreeMap::new();
    query.insert("Action".to_string(), "ApplyUploadInner".to_string());
    query.insert("Version".to_string(), VOD_VERSION.to_string());
    query.insert("SpaceName".to_string(), space.name.clone());
    query.insert("FileType".to_string(), "image".to_string());
    query.insert("FileSize".to_string(), size.to_string());
    query.insert("IsInner".to_string(), "1".to_string());
    query.insert("NeedFallback".to_string(), "true".to_string());
    query.insert("s".to_string(), nonce());

    let (url, headers) = signed_request("GET", &query, None, space)?;
    let reply = send(http.get(&url).headers(headers), "申请上传地址").await?;
    parse_upload_address(&reply)
}

/// ApplyUploadInner 响应 → 上传地址（纯函数，方便用参考实现同款响应做单测）。
fn parse_upload_address(reply: &Value) -> Result<UploadAddress, String> {
    let node_prefix = ["Result", "InnerUploadAddress", "UploadNodes"];
    let node = value_at(reply, &node_prefix)
        .and_then(|v| v.as_array())
        .and_then(|nodes| nodes.first())
        .cloned()
        .ok_or_else(|| "抖音未返回可用的上传地址".to_string())?;

    let host = str_at(&node, &["UploadHost"]);
    let store = value_at(&node, &["StoreInfos"])
        .and_then(|v| v.as_array())
        .and_then(|stores| stores.first())
        .cloned()
        .unwrap_or(Value::Null);
    let addr = UploadAddress {
        host: host.clone(),
        store_uri: str_at(&store, &["StoreUri"]),
        auth: str_at(&store, &["Auth"]),
        session_key: str_at(&node, &["SessionKey"]),
        upload_id: str_at(&store, &["UploadID"]),
        extra_headers: value_at(&node, &["UploadHeader"])
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
    };
    // host / store_uri 会直接拼进 URL，必须挡住 `/，@，?，#` 这类能把请求导去别处
    // 的字符（服务端返回的东西不能无条件当 URL 片段用）。
    if addr.host.is_empty()
        || addr.host
            .chars()
            .any(|c| matches!(c, '/' | '@' | '?' | '#'))
        || addr.store_uri.is_empty()
        || addr.auth.is_empty()
        || addr.session_key.is_empty()
    {
        return Err("抖音未返回可用的上传地址".to_string());
    }
    Ok(addr)
}

async fn upload_parts(
    http: &reqwest::Client,
    addr: &UploadAddress,
    data: &[u8],
    uid: &str,
    file_name: &str,
) -> Result<(), String> {
    let dest = format!("https://{}/upload/v1/{}", addr.host, addr.store_uri);
    let multi = data.len() > PART_SIZE;
    let mut upload_id = addr.upload_id.clone();
    let mut parts: Vec<String> = Vec::new();

    if multi && upload_id.is_empty() {
        let reply = part_post(
            http,
            &dest,
            addr,
            uid,
            file_name,
            "uploadmode=part&phase=init",
            &[],
            "",
        )
        .await?;
        upload_id = reply_str(&reply, &["data", "UploadID"]);
        if upload_id.is_empty() {
            return Err("附件数据上传失败（未拿到分片会话）".to_string());
        }
    }

    for (index, chunk) in data.chunks(PART_SIZE).enumerate() {
        let crc = format!("{:08x}", crc32(chunk));
        let query = if multi {
            format!(
                "uploadid={}&part_number={}&phase=transfer",
                urlencoding::encode(&upload_id),
                index + 1
            )
        } else {
            String::new()
        };
        if multi {
            parts.push(format!("{}:{crc}", index + 1));
        }
        part_post(http, &dest, addr, uid, file_name, &query, chunk, &crc).await?;
    }

    if multi {
        let finish = format!(
            "uploadmode=part&phase=finish&uploadid={}",
            urlencoding::encode(&upload_id)
        );
        let reply = part_post(
            http,
            &dest,
            addr,
            uid,
            file_name,
            &finish,
            parts.join(",").as_bytes(),
            "",
        )
        .await?;
        if reply_str(&reply, &["data", "Key"]).is_empty() {
            return Err("附件数据上传失败（合并分片未完成）".to_string());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn part_post(
    http: &reqwest::Client,
    dest: &str,
    addr: &UploadAddress,
    uid: &str,
    file_name: &str,
    query: &str,
    body: &[u8],
    crc: &str,
) -> Result<Value, String> {
    let url = if query.is_empty() {
        dest.to_string()
    } else {
        format!("{dest}?{query}")
    };
    let mut headers = HeaderMap::new();
    for (k, v) in &addr.extra_headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(name, value);
        }
    }
    let insert = |headers: &mut HeaderMap, k: &'static str, v: &str| {
        if let (Ok(name), Ok(value)) = (HeaderName::from_static(k), HeaderValue::from_str(v)) {
            headers.insert(name, value);
        }
    };
    insert(&mut headers, "authorization", &addr.auth);
    insert(&mut headers, "x-storage-u", &rfc3986(uid));
    insert(&mut headers, "content-type", "application/octet-stream");
    // 参考实现每次都带这个头；签名不覆盖它（`content-disposition` 不在签名头里），
    // 但服务端记录原始文件名要用，缺了不影响上传、多了只是更接近真实客户端。
    insert(
        &mut headers,
        "content-disposition",
        &format!("attachment; filename=\"{}\"", rfc3986(file_name)),
    );
    if !crc.is_empty() {
        insert(&mut headers, "content-crc32", crc);
    }
    let reply = send(
        http.post(&url).headers(headers).body(body.to_vec()),
        "上传图片数据",
    )
    .await?;
    let code = reply_int(&reply, &["code", "Code"]);
    if code != 2000 {
        let message = reply_str(&reply, &["message"]);
        let message = if message.is_empty() {
            reply_str(&reply, &["Message"])
        } else {
            message
        };
        return Err(if message.is_empty() {
            format!("附件数据上传失败（code {code}）")
        } else {
            format!("附件数据上传失败（code {code}：{message}）")
        });
    }
    if !crc.is_empty() {
        let echoed = reply_str(&reply, &["data", "CRC32"]);
        if !echoed.is_empty() && !echoed.eq_ignore_ascii_case(crc) {
            return Err("附件数据上传失败（CRC 校验不一致）".to_string());
        }
    }
    Ok(reply)
}

async fn commit_upload(
    http: &reqwest::Client,
    space: &VodSpace,
    addr: &UploadAddress,
) -> Result<UploadedImage, String> {
    let policy = json!({ "policy-set": "check,thumb,medium,large" });
    let body = json!({
        "SessionKey": addr.session_key,
        "Functions": [{
            "name": "Encryption",
            "input": { "Config": { "copies": "cipher_v2" }, "PolicyParams": policy },
        }],
    });
    let raw = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let mut query = BTreeMap::new();
    query.insert("Action".to_string(), "CommitUploadInner".to_string());
    query.insert("Version".to_string(), VOD_VERSION.to_string());
    query.insert("SpaceName".to_string(), space.name.clone());

    let (url, headers) = signed_request("POST", &query, Some(&raw), space)?;
    let reply = send(
        http.post(&url)
            .headers(headers)
            .header("content-type", "application/json")
            .body(raw),
        "提交图片",
    )
    .await?;
    parse_commit(&reply)
}

/// CommitUploadInner 响应 → 上传结果（纯函数）。
fn parse_commit(reply: &Value) -> Result<UploadedImage, String> {
    let enc = value_at(reply, &["Result", "Results"])
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("Encryption"))
        .cloned()
        .ok_or_else(|| "附件上传未完成".to_string())?;
    let uploaded = UploadedImage {
        uri: str_at(&enc, &["Uri"]),
        secret_key: str_at(&enc, &["SecretKey"]),
        source_md5: str_at(&enc, &["SourceMd5"]),
        size: int_at(&enc, &["Extra", "img_size"]),
        width: int_at(&enc, &["Extra", "img_width"]),
        height: int_at(&enc, &["Extra", "img_height"]),
    };
    if uploaded.uri.is_empty() || uploaded.secret_key.is_empty() || uploaded.source_md5.is_empty() {
        return Err("附件上传结果不完整".to_string());
    }
    Ok(uploaded)
}

/// 统一发请求并解析：非 2xx 也先把 body 里的元数据错误读出来（VOD 的错误在
/// `ResponseMetadata.Error` 里，光看状态码说不清是签名错还是 space 错）。
pub(crate) async fn send(builder: reqwest::RequestBuilder, step: &str) -> Result<Value, String> {
    let response = builder
        .send()
        .await
        .map_err(|e| format!("{step}失败（网络）：{e}"))?;
    let status = response.status();
    let bytes = response.bytes().await.unwrap_or_default();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if let Some(err) = value_at(&value, &["ResponseMetadata", "Error"]) {
        let code = str_at(err, &["Code"]);
        let message = str_at(err, &["Message"]);
        if !code.is_empty() || !message.is_empty() {
            return Err(format!("{step}失败（{code}：{message}）"));
        }
    }
    if !status.is_success() {
        return Err(format!("{step}失败（HTTP {}）", status.as_u16()));
    }
    if value.is_null() && !bytes.is_empty() {
        return Err(format!("{step}失败（响应不是 JSON）"));
    }
    Ok(value)
}

pub(crate) fn reply_int(value: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(found) = value.get(*key) {
            if let Some(n) = found.as_i64() {
                return n;
            }
            if let Some(s) = found.as_str() {
                if let Ok(n) = s.trim().parse() {
                    return n;
                }
            }
        }
    }
    0
}

pub(crate) fn reply_str(value: &Value, path: &[&str]) -> String {
    // VOD 回的 JSON 字段大小写不固定（`UploadID` / `uploadid` 都出现过），
    // 这里在每一层上做一次大小写兜底。
    let mut cur = value;
    for key in path {
        let next = cur.get(*key).or_else(|| {
            cur.as_object().and_then(|map| {
                map.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| v)
            })
        });
        match next {
            Some(found) => cur = found,
            None => return String::new(),
        }
    }
    cur.as_str().unwrap_or("").trim().to_string()
}

pub(crate) fn nonce() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// 上传专用客户端（超时放宽 + 不跟随重定向），见 [`crate::http::build_upload_client`]。
pub fn build_upload_client(
    ssl_verify: bool,
    proxy: Option<&str>,
) -> anyhow::Result<reqwest::Client> {
    crate::http::build_upload_client(ssl_verify, proxy)
}

// ---------------------------------------------------------------------------
// AWS4-HMAC-SHA256（VOD / S3 兼容网关）
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn hmac_sha256(key: &[u8], msg: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(msg.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// RFC 3986 严格编码（`-_.~` 之外一律 `%XX` 大写）。
///
/// 不能直接用 `urlencoding::encode`：它把 `~` 编成 `%7E`，而 AWS 规范签名要求
/// `~` 原样保留 —— 少数一个字符，整个签名就废了。
pub(crate) fn rfc3986(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn canonical_query(params: &BTreeMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (rfc3986(k), rfc3986(v)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn amz_date_now() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

/// 时间戳（可带时钟偏移）。
///
/// 评论传图凭证会回 `current_time`（秒），本地时钟与它差超过一分钟时用它校正 ——
/// 签名时间戳偏差太大会被网关当过期请求拒掉（`RequestTimeTooSkewed`）。
pub(crate) fn amz_date_with_offset(offset_secs: i64) -> String {
    let base = chrono::Utc::now() + chrono::Duration::seconds(offset_secs);
    base.format("%Y%m%dT%H%M%SZ").to_string()
}

/// AWS4 临时凭据（STS）。VOD 与 ImageX 各自换各的，字段一样。
#[derive(Debug, Clone)]
pub(crate) struct Aws4Creds {
    pub access: String,
    pub secret: String,
    pub session: String,
}

/// 通用 AWS4-HMAC-SHA256 签名（网关、region、service 全部由调用方给）。
///
/// 路径恒为 `/`：VOD 与 ImageX 都是 S3 兼容网关，所有动作放在 query 里。
/// 只签 `x-amz-*` 三类头 —— 与参考实现 `signedUploadRequest` 逐字段一致。
///
/// 抽出来是因为评论传图（ImageX，`2018-08-01` / service `imagex`）与私信传图
/// （VOD，`2020-11-19` / service `vod`）只差这三个常量，签名本体不该抄两遍。
#[allow(clippy::too_many_arguments)]
pub(crate) fn amz_signed_request(
    gateway: &str,
    region: &str,
    service: &str,
    method: &str,
    query: &BTreeMap<String, String>,
    body: Option<&[u8]>,
    creds: &Aws4Creds,
    amz_date: &str,
) -> Result<(String, HeaderMap), String> {
    let body_hash = sha256_hex(body.unwrap_or(&[]));
    let mut signed: Vec<(String, String)> = vec![
        ("x-amz-date".to_string(), amz_date.to_string()),
        ("x-amz-security-token".to_string(), creds.session.clone()),
    ];
    if body.is_some() {
        signed.push(("x-amz-content-sha256".to_string(), body_hash.clone()));
    }
    signed.sort();
    let signed_headers = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers = signed
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect::<String>();
    let canonical_request = format!(
        "{}\n/\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        canonical_query(query),
        canonical_headers,
        signed_headers,
        body_hash
    );
    let day = amz_date
        .get(..8)
        .ok_or_else(|| "签名时间戳格式不合法".to_string())?;
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{}", creds.secret).as_bytes(), day);
    let k_region = hmac_sha256(&k_date, region);
    let k_service = hmac_sha256(&k_region, service);
    let k_signing = hmac_sha256(&k_service, "aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, &string_to_sign));

    let mut headers = HeaderMap::new();
    let insert = |headers: &mut HeaderMap, k: &'static str, v: &str| {
        if let (Ok(name), Ok(value)) = (HeaderName::from_static(k), HeaderValue::from_str(v)) {
            headers.insert(name, value);
        }
    };
    insert(&mut headers, "x-amz-date", amz_date);
    insert(&mut headers, "x-amz-security-token", &creds.session);
    if body.is_some() {
        insert(&mut headers, "x-amz-content-sha256", &body_hash);
    }
    insert(
        &mut headers,
        "authorization",
        &format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            creds.access
        ),
    );
    Ok((
        format!("{}/?{}", gateway.trim_end_matches('/'), canonical_query(query)),
        headers,
    ))
}

/// 拼出签名头 + 最终 URL。路径恒为 `/`（VOD 网关把所有动作都放在 query 里）。
fn signed_request(
    method: &str,
    query: &BTreeMap<String, String>,
    body: Option<&[u8]>,
    space: &VodSpace,
) -> Result<(String, HeaderMap), String> {
    signed_request_at(method, query, body, space, &amz_date_now())
}

/// 同上，但时间戳由调用方给 —— 单测要能对着**固定输入**校验签名，
/// 而不是每次跑都因为 `X-Amz-Date` 变了而「验不了也只能看形状」。
fn signed_request_at(
    method: &str,
    query: &BTreeMap<String, String>,
    body: Option<&[u8]>,
    space: &VodSpace,
    amz_date: &str,
) -> Result<(String, HeaderMap), String> {
    amz_signed_request(
        VOD_GATEWAY,
        VOD_REGION,
        VOD_SERVICE,
        method,
        query,
        body,
        &Aws4Creds {
            access: space.access.clone(),
            secret: space.secret.clone(),
            session: space.session.clone(),
        },
        amz_date,
    )
}

/// CRC-32（IEEE 802.3，与 Go 的 `crc32.ChecksumIEEE` / `crc32fast` 同值）。
///
/// 自己实现而不是加依赖：这条路径只用来填 `Content-CRC32` 头，标准里就一个
/// 多项式，源码比多一个 crate（还要动 Cargo.lock）更可控。
pub(crate) fn crc32(data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 != 0 {
                    0xEDB8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
            }
            *slot = value;
        }
        table
    });
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space() -> VodSpace {
        VodSpace {
            name: "douyin-image".into(),
            access: "AKIDEXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session: "session-token".into(),
        }
    }

    /// 标准 CRC-32 校验值（多项式 0xEDB88320 的公认 check 值）。
    #[test]
    fn crc32_matches_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        // 与 "The quick brown fox jumps over the lazy dog" 的公认值一致。
        assert_eq!(
            format!("{:08x}", crc32(b"The quick brown fox jumps over the lazy dog")),
            "414fa339"
        );
    }

    /// RFC 4231 第 2 组向量：确认 HMAC-SHA256 实现没写错。
    #[test]
    fn hmac_sha256_matches_rfc4231() {
        let mac = hmac_sha256(b"key", "The quick brown fox jumps over the lazy dog");
        assert_eq!(
            hex::encode(mac),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    /// `~` 必须原样保留、空格必须编成 `%20`（不是 `+`）——否则 AWS4 签名必错。
    #[test]
    fn rfc3986_keeps_tilde_and_encodes_space() {
        assert_eq!(rfc3986("a b~c/d"), "a%20b~c%2Fd");
        assert_eq!(rfc3986("picture.jpg-1_2"), "picture.jpg-1_2");
    }

    /// 规范化 query 必须按键排序、且用严格编码。
    #[test]
    fn canonical_query_sorts_and_encodes() {
        let mut query = BTreeMap::new();
        query.insert("SpaceName".to_string(), "dou yin".to_string());
        query.insert("Action".to_string(), "ApplyUploadInner".to_string());
        assert_eq!(
            canonical_query(&query),
            "Action=ApplyUploadInner&SpaceName=dou%20yin"
        );
    }

    /// 签名头形状：Credential 的 scope 必须是 `日期/cn-north-1/vod/aws4_request`，
    /// 且 body 参与签名时 `x-amz-content-sha256` 必须出现在 SignedHeaders 里。
    #[test]
    fn signed_request_has_expected_shape() {
        let mut query = BTreeMap::new();
        query.insert("Action".to_string(), "CommitUploadInner".to_string());
        query.insert("Version".to_string(), VOD_VERSION.to_string());
        query.insert("SpaceName".to_string(), "douyin-image".to_string());
        let (url, headers) = signed_request("POST", &query, Some(b"{}"), &space()).unwrap();
        assert!(url.starts_with("https://vod.bytedanceapi.com/?"));
        assert!(url.contains("Action=CommitUploadInner"));
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"), "{auth}");
        assert!(auth.contains("/cn-north-1/vod/aws4_request"), "{auth}");
        assert!(
            auth.contains(
                "SignedHeaders=x-amz-content-sha256;x-amz-date;x-amz-security-token"
            ),
            "{auth}"
        );
        // 签名是 64 位十六进制。
        let signature = auth.rsplit("Signature=").next().unwrap();
        assert_eq!(signature.len(), 64);
        assert!(signature.chars().all(|c| c.is_ascii_hexdigit()));
        let expected_body_hash = sha256_hex(b"{}");
        assert_eq!(
            headers
                .get("x-amz-content-sha256")
                .and_then(|v| v.to_str().ok()),
            Some(expected_body_hash.as_str())
        );
    }

    /// ★ 逐字节对照：固定时间戳下，签名结果必须与独立实现（Python `hmac`/`hashlib`
    /// 按 AWS4 规范算出的同一组输入）**完全一致**。
    ///
    /// 这是本模块最该有的一条测试：签名算法写错的典型表现是「形状对、值不对」，
    /// 而服务端只会回一个笼统的 `SignatureDoesNotMatch` —— 光看形状永远查不出来。
    #[test]
    fn signature_matches_independent_oracle() {
        let amz = "20261214T101500Z";
        let mut query = BTreeMap::new();
        query.insert("Action".to_string(), "CommitUploadInner".to_string());
        query.insert("Version".to_string(), VOD_VERSION.to_string());
        query.insert("SpaceName".to_string(), "douyin-image".to_string());
        let body = br#"{"SessionKey":"session-key","Functions":[]}"#;
        let (url, headers) = signed_request_at("POST", &query, Some(body), &space(), amz).unwrap();
        assert_eq!(
            url,
            "https://vod.bytedanceapi.com/?Action=CommitUploadInner&SpaceName=douyin-image&Version=2020-11-19"
        );
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261214/cn-north-1/vod/aws4_request,                  SignedHeaders=x-amz-content-sha256;x-amz-date;x-amz-security-token,                  Signature=244216db13a9b5715a17818142c6932659bb24dbb0941eb5b10a074065e2c70c"
            )
        );
        assert_eq!(
            headers.get("x-amz-date").and_then(|v| v.to_str().ok()),
            Some(amz)
        );

        // 无 body 的 ApplyUploadInner：body hash 必须退化为空串的 SHA-256，
        // 且 `x-amz-content-sha256` **不能**出现在签名头里（参考实现同款）。
        let mut apply = BTreeMap::new();
        apply.insert("Action".to_string(), "ApplyUploadInner".to_string());
        apply.insert("FileSize".to_string(), "900".to_string());
        apply.insert("FileType".to_string(), "image".to_string());
        apply.insert("IsInner".to_string(), "1".to_string());
        apply.insert("NeedFallback".to_string(), "true".to_string());
        apply.insert("SpaceName".to_string(), "douyin-image".to_string());
        apply.insert("Version".to_string(), VOD_VERSION.to_string());
        apply.insert("s".to_string(), "0123456789abcdef".to_string());
        let (_, headers) = signed_request_at("GET", &apply, None, &space(), amz).unwrap();
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261214/cn-north-1/vod/aws4_request,                  SignedHeaders=x-amz-date;x-amz-security-token,                  Signature=071cead5bea36477ac6134001a851bd76071638bd1897a1f1f918fa042012ef0"
            )
        );
        assert!(headers.get("x-amz-content-sha256").is_none());
    }

    /// 同一份输入签名两次结果不同（时间戳在变），但**同一秒内**必须只由内容决定；
    /// 换个 body 签名必须变 —— 防止「body 忘了进签名」这类回归。
    #[test]
    fn signature_depends_on_body() {
        let mut query = BTreeMap::new();
        query.insert("Action".to_string(), "CommitUploadInner".to_string());
        let (_, a) = signed_request("POST", &query, Some(b"{\"a\":1}"), &space()).unwrap();
        let (_, b) = signed_request("POST", &query, Some(b"{\"a\":2}"), &space()).unwrap();
        let sig = |h: &HeaderMap| {
            h.get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .rsplit("Signature=")
                .next()
                .unwrap()
                .to_string()
        };
        assert_ne!(sig(&a), sig(&b));
    }

    #[test]
    fn decode_data_url_handles_prefix_and_bare_base64() {
        let with_prefix = decode_data_url("data:image/png;base64,iVBORw0KGgo=").unwrap();
        assert_eq!(with_prefix, b"\x89PNG\r\n\x1a\n".to_vec());
        let bare = decode_data_url("iVBORw0KGgo=").unwrap();
        assert_eq!(bare, with_prefix);
        assert!(decode_data_url("").is_err());
        assert!(decode_data_url("data:image/png,notbase64").is_err());
    }

    #[test]
    fn image_ext_falls_back_to_mime() {
        assert_eq!(image_ext("shot.PNG", ""), "png");
        assert_eq!(image_ext("", "image/gif"), "gif");
        assert_eq!(image_ext("no-extension", "image/webp"), "webp");
        assert_eq!(image_ext("", ""), "jpg");
    }

    /// ApplyUploadInner 响应解析：用参考实现 `im_upload_test.go` 的同款响应体。
    #[test]
    fn parse_apply_response_matches_reference_fixture() {
        let reply: Value = serde_json::from_str(
            r#"{"Result":{"SDKParam":{"server_gcm_encryption_mode":2},
                "InnerUploadAddress":{"AdvanceOption":{"EncryptionKey":"test"},
                "UploadNodes":[{"UploadHost":"store.test","SessionKey":"s",
                "StoreInfos":[{"StoreUri":"item","Auth":"test"}]}]}}}"#,
        )
        .unwrap();
        let addr = parse_upload_address(&reply).unwrap();
        assert_eq!(addr.host, "store.test");
        assert_eq!(addr.store_uri, "item");
        assert_eq!(addr.auth, "test");
        assert_eq!(addr.session_key, "s");
        // 参考响应里没有 UploadID / UploadHeader，必须给空值而不是报错
        // （小文件走单请求，不需要分片会话）。
        assert!(addr.upload_id.is_empty());
        assert!(addr.extra_headers.is_empty());
    }

    /// 地址不完整时要在**上传前**就报错，而不是发一个路径拼错的请求。
    #[test]
    fn parse_apply_rejects_incomplete_address() {
        let missing = serde_json::from_str::<Value>(
            r#"{"Result":{"InnerUploadAddress":{"UploadNodes":[{"UploadHost":"store.test","SessionKey":"s","StoreInfos":[{"StoreUri":"item"}]}]}}}"#,
        )
        .unwrap();
        assert!(parse_upload_address(&missing).is_err(), "缺 Auth 必须拒绝");
        // host 里带路径分隔符 / `@` 之类可以把请求导去别处，同样必须拒绝。
        let hijack = serde_json::from_str::<Value>(
            r#"{"Result":{"InnerUploadAddress":{"UploadNodes":[{"UploadHost":"store.test/x","SessionKey":"s","StoreInfos":[{"StoreUri":"item","Auth":"a"}]}]}}}"#,
        )
        .unwrap();
        assert!(parse_upload_address(&hijack).is_err());
        assert!(parse_upload_address(&Value::Null).is_err());
    }

    /// CommitUploadInner 响应解析（参考实现同款响应体）。
    #[test]
    fn parse_commit_response_matches_reference_fixture() {
        let reply: Value = serde_json::from_str(
            r#"{"Result":{"Results":[{"Uri":"cover","VideoMeta":{"Width":128,"Height":72},
                "Encryption":{"Uri":"result","SourceMd5":"digest","SecretKey":"test",
                "Extra":{"img_width":"80","img_height":"60","img_size":"900",
                         "thumb_uri":"thumb","thumb_md5":"digest","thumb_secret":"test"}}}]}}"#,
        )
        .unwrap();
        let uploaded = parse_commit(&reply).unwrap();
        assert_eq!(uploaded.uri, "result");
        assert_eq!(uploaded.secret_key, "test");
        assert_eq!(uploaded.source_md5, "digest");
        // 数字字段在响应里是字符串（参考实现用 flexID），必须照样解析出来。
        assert_eq!(uploaded.width, 80);
        assert_eq!(uploaded.height, 60);
        assert_eq!(uploaded.size, 900);
    }

    /// 提交响应缺 `Uri` / `SecretKey` / `SourceMd5` 任意一个都不能当成成功 ——
    /// 否则会发出一条指向空对象的图片消息。
    #[test]
    fn parse_commit_requires_complete_encryption() {
        let no_md5 = serde_json::from_str::<Value>(
            r#"{"Result":{"Results":[{"Encryption":{"Uri":"result","SecretKey":"test"}}]}}"#,
        )
        .unwrap();
        assert!(parse_commit(&no_md5).is_err());
        let empty = serde_json::from_str::<Value>(r#"{"Result":{"Results":[]}}"#).unwrap();
        assert!(parse_commit(&empty).is_err());
    }

    /// GIF 走 `aweType 2703`，其余 2702（前端 `Z0()` 与参考 `uploadDM` 同款）。
    #[test]
    fn image_content_uses_2703_for_gif() {
        let uploaded = UploadedImage {
            uri: "tos-cn-i-1/abc".into(),
            secret_key: "sk".into(),
            source_md5: "md5".into(),
            size: 1234,
            width: 800,
            height: 600,
        };
        let png = image_content(&uploaded, "png", 0, 0);
        assert_eq!(png["aweType"], 2702);
        assert_eq!(png["resource_url"]["oid"], "tos-cn-i-1/abc");
        assert_eq!(png["resource_url"]["skey"], "sk");
        assert_eq!(png["resource_url"]["data_size"], 1234);
        assert_eq!(png["cover_width"], 800);
        assert_eq!(png["cover_height"], 600);
        assert_eq!(png["from_gallery"], 1);
        assert_eq!(png["check_pics"].as_array().map(|a| a.len()), Some(0));
        assert_eq!(image_content(&uploaded, "gif", 0, 0)["aweType"], 2703);
    }

    /// 提交响应没给宽高时用前端测出来的尺寸兜底（0x0 的图片消息渲染不出来）。
    #[test]
    fn image_content_falls_back_to_measured_size() {
        let without_size = UploadedImage {
            uri: "u".into(),
            secret_key: "s".into(),
            source_md5: "m".into(),
            size: 1,
            width: 0,
            height: 0,
        };
        let content = image_content(&without_size, "jpg", 1080, 1920);
        assert_eq!(content["cover_width"], 1080);
        assert_eq!(content["cover_height"], 1920);
        // 服务端给了尺寸就以服务端为准（前端给的只是显示用的预览图尺寸）。
        let with_size = UploadedImage { width: 800, height: 600, ..without_size };
        let content = image_content(&with_size, "jpg", 1080, 1920);
        assert_eq!(content["cover_width"], 800);
        assert_eq!(content["cover_height"], 600);
    }
}
