//! 评论配图上传：`/aweme/v1/web/comment/upload/auth/` 换一次 ImageX 临时凭证，
//! 再按 `ApplyImageUpload → 直传 → CommitImageUpload` 三步把图片传上去。
//!
//! 参考项目 `internal/dy/comment_upload.go`（`UploadCommentImage` 一族）。
//!
//! 为什么单独一个模块而不是塞进 [`crate::im_upload`]：两者**网关与签名域不同** ——
//! 私信走 VOD（`vod.bytedanceapi.com` / `2020-11-19` / service `vod`），评论走
//! ImageX（`imagex.bytedanceapi.com` / `2018-08-01` / service `imagex`）。签名本体
//! 已经抽到 [`crate::im_upload::amz_signed_request`]，这里只保留差异部分。
//!
//! 凭据同样是一次性的：每次上传重换一次，不缓存、不落盘、不进日志。

use std::collections::BTreeMap;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};

use crate::im_upload::{
    Aws4Creds, amz_date_with_offset, amz_signed_request, crc32, nonce, reply_int, reply_str,
    rfc3986, send, str_at, value_at,
};

const AUTH_PATH: &str = "/aweme/v1/web/comment/upload/auth/?content_type=0\
                          &device_platform=webapp&aid=6383&channel=channel_pc_web";
const IMAGEX_GATEWAY: &str = "https://imagex.bytedanceapi.com";
const IMAGEX_REGION: &str = "cn-north-1";
const IMAGEX_SERVICE: &str = "imagex";
const IMAGEX_VERSION: &str = "2018-08-01";

/// 评论配图上限：抖音网页版单张 10MB（与私信图片同一口径）。
pub const MAX_COMMENT_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 允许的最长边。超过这个尺寸的图抖音会直接拒，早点拦住比传完再失败好。
pub const MAX_COMMENT_IMAGE_EDGE: u32 = 10_000;

/// 重编码时的目标最长边（参考 `commentReencodeEdge = 2560`）。
const REENCODE_EDGE: u32 = 2560;

/// 一次上传的结果：发布评论时 `image_uri_list` / `image_widths` /
/// `image_heights` / `image_formats` 四个参数就取自这里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentImage {
    pub uri: String,
    pub width: i64,
    pub height: i64,
    pub format: String,
}

impl CommentImage {
    /// 发布评论时要带的四个表单字段（参考 `comment_publish.go:214-218`）。
    pub fn publish_pairs(&self) -> Vec<(&'static str, String)> {
        vec![
            ("image_uri_list", self.uri.clone()),
            ("image_widths", self.width.to_string()),
            ("image_heights", self.height.to_string()),
            ("image_formats", self.format.clone()),
        ]
    }
}

/// 换一次 ImageX 上传凭证。
///
/// 必须走**页面上下文**：`/aweme/v1/web/comment/upload/auth/` 在纯 HTTP 下会被
/// Argus 判成非真实客户端（和评论发布同一条风控线）。
///
/// 返回的 `status_code == 8` 是「用户未登录」，调用方要把它翻译成 `need_login`，
/// 不能报成「上传失败」让用户去查网络。
async fn load_auth() -> Result<(Aws4Creds, String, i64), String> {
    let url = format!("https://www.douyin.com{AUTH_PATH}");
    let resp = crate::page_proxy::page_fetch_get(&url)
        .await
        .map_err(|e| format!("获取传图凭证失败：{e}"))?;
    let status = resp.get("http_status").and_then(|v| v.as_u64()).unwrap_or(0);
    if status != 200 {
        return Err(format!("获取传图凭证失败（HTTP {status}）"));
    }
    let body = resp.get("body").and_then(|v| v.as_str()).unwrap_or("");
    let parsed: Value = serde_json::from_str(body)
        .map_err(|e| format!("传图凭证解析失败：{e}"))?;
    let code = parsed
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if code == 8 {
        return Err(NEED_LOGIN.to_string());
    }
    let access = str_at(&parsed, &["access_key"]);
    let secret = str_at(&parsed, &["secret_key"]);
    let session = str_at(&parsed, &["session_token"]);
    // `service_id` 有时是字符串、有时是数字（参考实现用 RawMessage + 去引号）。
    let service_id = match parsed.get("service_id") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if code != 0 || access.is_empty() || secret.is_empty() || session.is_empty() || service_id.is_empty()
    {
        let message = str_at(&parsed, &["status_msg"]);
        return Err(if message.is_empty() {
            "抖音未返回图片上传凭证".to_string()
        } else {
            message
        });
    }
    // 时钟偏移：签名时间戳偏差过大会被网关当过期请求拒掉。差值超过一分钟才校正
    // （小抖动校正反而引入误差）。
    let offset = parsed
        .get("current_time")
        .and_then(|v| v.as_f64())
        .map(|server_secs| server_secs.round() as i64 - chrono::Utc::now().timestamp())
        .filter(|gap| gap.abs() > 60)
        .unwrap_or(0);
    Ok((
        Aws4Creds { access, secret, session },
        service_id,
        offset,
    ))
}

/// 凭证失效时的标记（`status_code == 8`）。
///
/// 用字符串常量而不是 error 类型，是因为整条链路（`page_proxy`、`action_api`）
/// 的错误都是 `Result<_, String>`；调用方按 `contains(NEED_LOGIN)` 判定即可。
pub const NEED_LOGIN: &str = "评论图片上传需要重新登录";

/// 上传一张评论配图，返回可以直接填进发布参数的 `CommentImage`。
///
/// `measured` 是前端解码出来的宽高：`CommitImageUpload` 的 `PluginResult`
/// 通常会给更权威的尺寸，拿不到时才用这两个兜底（0 宽的评论图会渲染成空白）。
pub async fn upload_comment_image(
    http: &reqwest::Client,
    uid: &str,
    data: &[u8],
    file_name: &str,
    measured: CommentImage,
) -> Result<CommentImage, String> {
    if data.is_empty() {
        return Err("图片内容为空".to_string());
    }
    if data.len() > MAX_COMMENT_IMAGE_BYTES {
        return Err("图片超过 10MB，抖音不支持上传".to_string());
    }
    let file_name = if file_name.trim().is_empty() {
        "comment.jpg"
    } else {
        file_name
    };
    let (creds, service_id, offset) = load_auth().await?;
    let amz_date = amz_date_with_offset(offset);

    let addr = apply_image_upload(http, &creds, &service_id, data.len(), &amz_date).await?;
    let upload_reply = post_image_bytes(http, &addr, data, uid, file_name).await?;
    let code = reply_int(&upload_reply, &["code"]);
    if code != 2000 {
        let message = reply_str(&upload_reply, &["message"]);
        return Err(if message.is_empty() {
            format!("图片上传失败（传图 {code}）")
        } else {
            format!("图片上传失败（传图 {code}：{message}）")
        });
    }
    commit_image_upload(http, &creds, &service_id, &addr.session_key, &amz_date, measured).await
}

#[derive(Debug, Clone)]
struct ImagexAddress {
    host: String,
    store_uri: String,
    auth: String,
    session_key: String,
    extra_headers: Vec<(String, String)>,
}

async fn apply_image_upload(
    http: &reqwest::Client,
    creds: &Aws4Creds,
    service_id: &str,
    file_size: usize,
    amz_date: &str,
) -> Result<ImagexAddress, String> {
    let mut query = BTreeMap::new();
    query.insert("Action".to_string(), "ApplyImageUpload".to_string());
    query.insert("Version".to_string(), IMAGEX_VERSION.to_string());
    query.insert("ServiceId".to_string(), service_id.to_string());
    query.insert("NeedFallback".to_string(), "true".to_string());
    query.insert("FileSize".to_string(), file_size.to_string());
    query.insert("s".to_string(), nonce());
    let (url, headers) = amz_signed_request(
        IMAGEX_GATEWAY,
        IMAGEX_REGION,
        IMAGEX_SERVICE,
        "GET",
        &query,
        None,
        creds,
        amz_date,
    )?;
    let reply = send(image_headers(http.get(&url), &headers), "申请上传地址").await?;
    parse_apply_image(&reply)
}

/// `ApplyImageUpload` 响应 → 上传地址（纯函数，便于用固定响应做单测）。
///
/// 与 VOD 的差别：这里直接是 `Result.UploadAddress`（没有 `InnerUploadAddress`
/// 那层），并且 `UploadHosts` 是数组。
fn parse_apply_image(reply: &Value) -> Result<ImagexAddress, String> {
    let addr = value_at(reply, &["Result", "UploadAddress"])
        .cloned()
        .ok_or_else(|| "图片上传失败（申请返回的数据无法解析）".to_string())?;
    let host = value_at(&addr, &["UploadHosts"])
        .and_then(|v| v.as_array())
        .and_then(|hosts| hosts.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let info = value_at(&addr, &["StoreInfos"])
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .cloned()
        .unwrap_or(Value::Null);
    let parsed = ImagexAddress {
        host: host.clone(),
        store_uri: str_at(&info, &["StoreUri"]),
        auth: str_at(&info, &["Auth"]),
        session_key: str_at(&addr, &["SessionKey"]),
        extra_headers: value_at(&addr, &["UploadHeader"])
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
    };
    // host / store_uri 直接拼进 URL：服务端给的东西不能无条件当 URL 片段用。
    if parsed.host.is_empty()
        || parsed
            .host
            .chars()
            .any(|c| matches!(c, '/' | '@' | '?' | '#'))
        || parsed.store_uri.is_empty()
        || parsed.auth.is_empty()
        || parsed.session_key.is_empty()
    {
        return Err("图片上传失败（申请未返回完整上传地址）".to_string());
    }
    Ok(parsed)
}

async fn post_image_bytes(
    http: &reqwest::Client,
    addr: &ImagexAddress,
    data: &[u8],
    uid: &str,
    file_name: &str,
) -> Result<Value, String> {
    let url = format!("https://{}/upload/v1/{}", addr.host, addr.store_uri);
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
    insert(
        &mut headers,
        "content-crc32",
        &format!("{:08x}", crc32(data)),
    );
    insert(&mut headers, "x-storage-u", &rfc3986(uid));
    insert(&mut headers, "content-type", "application/octet-stream");
    insert(
        &mut headers,
        "content-disposition",
        &format!("attachment; filename=\"{}\"", rfc3986(file_name)),
    );
    // 传图接口的失败语义与元数据接口不同：非 2xx 时 body 里只有
    // `{code,message}`，所以这里不用 `send` 的响应元数据解析，自己判。
    let response = http
        .post(&url)
        .headers(headers)
        .body(data.to_vec())
        .send()
        .await
        .map_err(|e| format!("图片上传失败（传图）：{e}"))?;
    let status = response.status();
    let bytes = response.bytes().await.unwrap_or_default();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if value.is_null() {
        return Err(format!("图片上传失败（传图 HTTP {}）", status.as_u16()));
    }
    // `code != 2000` 由调用方统一翻译（这里把 body 原样交回去）。
    Ok(value)
}

async fn commit_image_upload(
    http: &reqwest::Client,
    creds: &Aws4Creds,
    service_id: &str,
    session_key: &str,
    amz_date: &str,
    measured: CommentImage,
) -> Result<CommentImage, String> {
    let mut query = BTreeMap::new();
    query.insert("Action".to_string(), "CommitImageUpload".to_string());
    query.insert("Version".to_string(), IMAGEX_VERSION.to_string());
    query.insert("ServiceId".to_string(), service_id.to_string());
    let raw = serde_json::to_vec(&json!({ "SessionKey": session_key }))
        .map_err(|e| format!("提交图片失败：{e}"))?;
    let (url, headers) = amz_signed_request(
        IMAGEX_GATEWAY,
        IMAGEX_REGION,
        IMAGEX_SERVICE,
        "POST",
        &query,
        Some(&raw),
        creds,
        amz_date,
    )?;
    let reply = send(
        image_headers(http.post(&url), &headers)
            .header("content-type", "application/json")
            .body(raw),
        "提交图片",
    )
    .await?;
    parse_commit_image(&reply, measured)
}

/// `CommitImageUpload` 响应 → 最终图片信息（纯函数）。
///
/// `Result.Results[0].Uri` 是必填；`Result.PluginResult[0]` 是图片处理插件
/// （裁剪/压缩）的结果，**哪一项非空就覆盖哪一项** —— 参考实现同款。
fn parse_commit_image(reply: &Value, measured: CommentImage) -> Result<CommentImage, String> {
    let results = value_at(reply, &["Result", "Results"])
        .and_then(|v| v.as_array())
        .ok_or_else(|| "图片上传失败（提交返回的数据无法解析）".to_string())?;
    let first = results
        .first()
        .ok_or_else(|| "图片上传失败（提交未返回图片 URI）".to_string())?;
    let mut out = CommentImage {
        uri: str_at(first, &["Uri"]),
        width: measured.width,
        height: measured.height,
        format: measured.format,
    };
    if let Some(plugin) = value_at(reply, &["Result", "PluginResult"])
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
    {
        let uri = str_at(plugin, &["ImageUri"]);
        if !uri.is_empty() {
            out.uri = uri;
        }
        let width = crate::im_upload::int_at(plugin, &["ImageWidth"]);
        if width > 0 {
            out.width = width;
        }
        let height = crate::im_upload::int_at(plugin, &["ImageHeight"]);
        if height > 0 {
            out.height = height;
        }
        let format = str_at(plugin, &["ImageFormat"]);
        if !format.is_empty() {
            out.format = format;
        }
    }
    if out.uri.is_empty() {
        return Err("图片上传失败（提交未返回图片 URI）".to_string());
    }
    Ok(out)
}

/// 给 ImageX 元数据请求补上「确实是抖音页面发起」的几项头。
///
/// 参考实现 `doImageXReq` 每次都带 `Origin` / `Referer` / `UA`；这些头不在
/// 签名范围内（AWS4 只签 `x-amz-*`），缺了不一定立刻失败，但补上更接近真实客户端。
fn image_headers(builder: reqwest::RequestBuilder, signed: &HeaderMap) -> reqwest::RequestBuilder {
    builder
        .headers(signed.clone())
        .header("origin", "https://www.douyin.com")
        .header("referer", "https://www.douyin.com/")
        .header("user-agent", crate::http::UA)
}

/// 上传前的准备结果。
#[derive(Debug, Clone)]
pub struct PreparedImage {
    /// 真正要传的字节（可能是原图，也可能是重编码后的 JPEG）。
    pub data: Vec<u8>,
    pub file_name: String,
    /// `image_formats` 参数用：`jpeg` / `png` / `webp` / `gif`。
    pub format: String,
    pub width: i64,
    pub height: i64,
}

/// 校验并按需重编码：JPEG/PNG 且不超 10MB 直接原样上传，其余一律转 JPEG。
///
/// 参考实现 `prepareCommentImage`。为什么要区分：原样上传不会有二次压缩损失，
/// 而 WebP/GIF/超大图抖音不接受或会自己压坏，索性在本地按档位压到合规。
pub fn prepare_comment_image(raw: &[u8], file_name: &str) -> Result<PreparedImage, String> {
    if raw.is_empty() {
        return Err("图片内容为空".to_string());
    }
    let fmt = image::guess_format(raw)
        .map_err(|_| "不支持的图片格式，请选择 JPG、PNG、WebP 或 GIF".to_string())?;
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(raw))
        .with_guessed_format()
        .map_err(|_| "图片解码失败".to_string())?
        .into_dimensions()
        .map_err(|_| "图片解码失败".to_string())?;
    if width == 0 || height == 0 {
        return Err("图片尺寸不合法".to_string());
    }
    if width > MAX_COMMENT_IMAGE_EDGE || height > MAX_COMMENT_IMAGE_EDGE {
        return Err(format!("图片尺寸超出限制（{width}×{height}）"));
    }
    let name = if file_name.trim().is_empty() {
        "comment.jpg"
    } else {
        file_name.trim()
    };
    let (format, passthrough) = match fmt {
        image::ImageFormat::Jpeg => ("jpeg", true),
        image::ImageFormat::Png => ("png", true),
        image::ImageFormat::WebP => ("webp", false),
        image::ImageFormat::Gif => ("gif", false),
        _ => ("jpeg", false),
    };
    if passthrough && raw.len() <= MAX_COMMENT_IMAGE_BYTES {
        return Ok(PreparedImage {
            data: raw.to_vec(),
            file_name: name.to_string(),
            format: format.to_string(),
            width: width as i64,
            height: height as i64,
        });
    }
    let (data, out_format, w, h) = reencode_for_comment(raw)?
        .ok_or_else(|| "图片超过 10MB，压缩后仍超出抖音限制".to_string())?;
    // 重编码后一定是 JPEG，扩展名跟着换 —— 否则 Content-Disposition 与内容不符。
    let stem = name
        .rsplit_once('.')
        .map(|(base, _)| base)
        .filter(|base| !base.is_empty())
        .unwrap_or("comment");
    Ok(PreparedImage {
        data,
        file_name: format!("{stem}.jpg"),
        format: out_format,
        width: w,
        height: h,
    })
}

/// 把任意格式的图片转成符合抖音限制的 JPEG。
///
/// 参考实现 `prepareCommentImage`：JPEG/PNG 且不超 10MB 就**原样上传**（避免
/// 二次压缩掉画质）；其余情况（WebP/GIF/超限）按 `{2560,85} → {2560,65} →
/// {1600,72}` 逐档重编码，取第一个落进 10MB 的结果。
///
/// 返回 `(bytes, ext, width, height)`；`None` 表示「不需要也不该重编码」。
pub fn reencode_for_comment(raw: &[u8]) -> Result<Option<(Vec<u8>, String, i64, i64)>, String> {
    use image::GenericImageView;
    let img = image::load_from_memory(raw)
        .map_err(|_| "不支持的图片格式，请选择 JPG、PNG、WebP 或 GIF".to_string())?;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err("图片尺寸不合法".to_string());
    }
    if w > MAX_COMMENT_IMAGE_EDGE || h > MAX_COMMENT_IMAGE_EDGE {
        return Err(format!("图片尺寸超出限制（{w}×{h}）"));
    }
    for (edge, quality) in [(REENCODE_EDGE, 85u8), (REENCODE_EDGE, 65), (1600, 72)] {
        let scale = (edge as f32 / w.max(h) as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        let resized = if (nw, nh) == (w, h) {
            img.clone()
        } else {
            img.resize_exact(nw, nh, image::imageops::FilterType::CatmullRom)
        };
        let rgb = resized.to_rgb8();
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, quality);
        if rgb.write_with_encoder(encoder).is_err() {
            continue;
        }
        if out.len() <= MAX_COMMENT_IMAGE_BYTES {
            return Ok(Some((out, "jpeg".to_string(), nw as i64, nh as i64)));
        }
    }
    Err("图片超过 10MB，压缩后仍超出抖音限制".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured() -> CommentImage {
        CommentImage {
            uri: String::new(),
            width: 100,
            height: 80,
            format: "png".into(),
        }
    }

    /// 申请响应解析：用参考实现同款结构（`Result.UploadAddress` + `UploadHosts`）。
    #[test]
    fn parse_apply_image_reads_reference_shape() {
        let reply: Value = serde_json::from_str(
            r#"{"ResponseMetadata":{"RequestId":"r","Action":"ApplyImageUpload","Version":"2018-08-01","Service":"imagex"},
                "Result":{"UploadAddress":{"UploadHosts":["tos-cn-i-abc.imagex.cn"],
                "SessionKey":"sk-1","UploadHeader":{"X-Storage-U":"u"},
                "StoreInfos":[{"StoreUri":"tos-cn-i-abc/obj","Auth":"auth-string"}]}}}"#,
        )
        .unwrap();
        let addr = parse_apply_image(&reply).unwrap();
        assert_eq!(addr.host, "tos-cn-i-abc.imagex.cn");
        assert_eq!(addr.store_uri, "tos-cn-i-abc/obj");
        assert_eq!(addr.auth, "auth-string");
        assert_eq!(addr.session_key, "sk-1");
        assert_eq!(addr.extra_headers.len(), 1);
    }

    /// 地址不完整 / host 里带路径分隔符都必须在**发请求之前**拦住。
    #[test]
    fn parse_apply_image_rejects_incomplete_or_hostile() {
        let missing_auth: Value = serde_json::from_str(
            r#"{"Result":{"UploadAddress":{"UploadHosts":["h"],"SessionKey":"s","StoreInfos":[{"StoreUri":"item"}]}}}"#,
        )
        .unwrap();
        assert!(parse_apply_image(&missing_auth).is_err());
        let hostile: Value = serde_json::from_str(
            r#"{"Result":{"UploadAddress":{"UploadHosts":["h/x"],"SessionKey":"s","StoreInfos":[{"StoreUri":"item","Auth":"a"}]}}}"#,
        )
        .unwrap();
        assert!(parse_apply_image(&hostile).is_err());
        assert!(parse_apply_image(&Value::Null).is_err());
    }

    /// 提交响应：`Results[0].Uri` 是基础值，`PluginResult` 有值就覆盖。
    #[test]
    fn parse_commit_image_prefers_plugin_result() {
        let reply: Value = serde_json::from_str(
            r#"{"Result":{"Results":[{"Uri":"tos-cn-i-abc/obj"}],
                "PluginResult":[{"ImageUri":"tos-cn-i-abc/plugin","ImageWidth":1920,
                "ImageHeight":1080,"ImageFormat":"jpeg"}]}}"#,
        )
        .unwrap();
        let out = parse_commit_image(&reply, measured()).unwrap();
        assert_eq!(out.uri, "tos-cn-i-abc/plugin");
        assert_eq!(out.width, 1920);
        assert_eq!(out.height, 1080);
        assert_eq!(out.format, "jpeg");
    }

    /// 没有 `PluginResult` 时用前端测出来的尺寸兜底，`Uri` 仍取 `Results[0]`。
    #[test]
    fn parse_commit_image_falls_back_to_measured() {
        let reply: Value =
            serde_json::from_str(r#"{"Result":{"Results":[{"Uri":"tos-cn-i-abc/obj"}]}}"#).unwrap();
        let out = parse_commit_image(&reply, measured()).unwrap();
        assert_eq!(out.uri, "tos-cn-i-abc/obj");
        assert_eq!(out.width, 100);
        assert_eq!(out.height, 80);
        assert_eq!(out.format, "png");
    }

    /// 没有 `Results` 或 `Results` 为空都必须报错，不能当成成功。
    #[test]
    fn parse_commit_image_requires_uri() {
        let empty: Value = serde_json::from_str(r#"{"Result":{"Results":[]}}"#).unwrap();
        assert!(parse_commit_image(&empty, measured()).is_err());
        let no_result: Value = serde_json::from_str(r#"{"Result":{}}"#).unwrap();
        assert!(parse_commit_image(&no_result, measured()).is_err());
        // Results 里 Uri 空、PluginResult 也没有 → 同样拒绝。
        let blank: Value =
            serde_json::from_str(r#"{"Result":{"Results":[{"Uri":""}]}}"#).unwrap();
        assert!(parse_commit_image(&blank, measured()).is_err());
    }

    /// 发布参数的名字必须与参考实现逐字一致 —— 拼错一个字段服务端就忽略图片。
    #[test]
    fn publish_pairs_match_reference_field_names() {
        let image = CommentImage {
            uri: "tos-cn-i-abc/obj".into(),
            width: 640,
            height: 480,
            format: "jpeg".into(),
        };
        let pairs = image.publish_pairs();
        assert_eq!(
            pairs,
            vec![
                ("image_uri_list", "tos-cn-i-abc/obj".to_string()),
                ("image_widths", "640".to_string()),
                ("image_heights", "480".to_string()),
                ("image_formats", "jpeg".to_string()),
            ]
        );
    }
}
