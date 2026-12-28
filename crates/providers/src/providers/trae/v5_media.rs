//! Trae CN 官方图片资源三步上传（v5 通道用）与多模态消息扁平化。
//!
//! 对齐 `wasm/trae/src/media.rs`：
//! 1. `POST https://api5-normal.mchost.guru/api/ide/v1/get_resource_upload_url`
//! 2. `PUT  https://<upload_host>/<store_uri>`（仅带存储凭证、Content-CRC32 与 Content-Type）
//! 3. `POST https://api5-normal.mchost.guru/api/ide/v1/commit_resource_upload_result`（失败非致命）
//!
//! 仅上传当前活跃轮次（最后一次 assistant 之后及最近连续 user 段）的内联图片，
//! 历史旧图保留文字占位不重复上传。

use std::collections::HashMap;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::http as egress;
use agent2api_provider_protocol::WireProxy as ResolvedProxy;

use super::credentials::Credential;
use super::v5_proto::{self, v3_json_headers};

const BILLING_BASE: &str = "https://api5-normal.mchost.guru";
const UPLOAD_URL_PATH: &str = "/api/ide/v1/get_resource_upload_url";
const UPLOAD_COMMIT_PATH: &str = "/api/ide/v1/commit_resource_upload_result";

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_ACTIVE_IMAGES: usize = 24;
const UPLOAD_META_TIMEOUT_MS: u64 = 15_000;
const UPLOAD_PUT_TIMEOUT_MS: u64 = 30_000;
const UPLOAD_COMMIT_TIMEOUT_MS: u64 = 10_000;

pub(crate) const OLD_IMAGE_PLACEHOLDER: &str = "[历史图片（早前轮次已发过，本轮未重新附上）]";
pub(crate) const UNSEEN_IMAGE_PLACEHOLDER: &str = "[an image, which this model can't see]";

fn err(status: i32, msg: impl Into<String>) -> GatewayError {
    GatewayError::with_status(status, msg.into())
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

fn crc32_hex(data: &[u8]) -> String {
    format!("{:08x}", crc32(data))
}

#[derive(Clone, Debug)]
pub(crate) struct InlineImage {
    pub data: Vec<u8>,
    pub mime: &'static str,
    pub ext: &'static str,
    pub sha256: String,
}

pub(crate) struct FlattenedMediaChat {
    pub prompt: String,
    pub system: String,
    pub images: Vec<InlineImage>,
    pub has_unuploadable: bool,
}

fn image_ext(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Some(("image/jpeg", "jpg")),
        "image/webp" => Some(("image/webp", "webp")),
        "image/gif" => Some(("image/gif", "gif")),
        _ => None,
    }
}

fn is_image_part(part: &Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    matches!(
        obj.get("type").and_then(Value::as_str),
        Some("image_url" | "image" | "input_image")
    ) || obj.get("image_url").is_some_and(|v| !v.is_null())
}

fn decode_data_url(raw: &str) -> Option<InlineImage> {
    let rest = raw.trim().strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(',')?;
    let mut segments = meta.split(';');
    let mime_raw = segments.next()?;
    if !segments.any(|seg| seg.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    let (mime, ext) = image_ext(mime_raw)?;
    let compact: String = b64.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
    if compact.is_empty() || compact.len() > MAX_IMAGE_BYTES * 4 / 3 + 16 {
        return None;
    }
    let data = STANDARD.decode(compact.as_bytes()).ok()?;
    if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let sha256 = v5_proto::digest(&data);
    Some(InlineImage { data, mime, ext, sha256 })
}

pub(crate) fn extract_inline_image(part: &Value) -> Option<InlineImage> {
    let obj = part.as_object()?;
    if let Some(url) = obj
        .get("image_url")
        .and_then(Value::as_str)
        .or_else(|| part.pointer("/image_url/url").and_then(Value::as_str))
        .or_else(|| obj.get("url").and_then(Value::as_str))
    {
        return decode_data_url(url);
    }
    if let Some(source) = obj.get("source").and_then(Value::as_object) {
        if source.get("type").and_then(Value::as_str) == Some("base64") {
            let (mime, ext) = image_ext(source.get("media_type").and_then(Value::as_str)?)?;
            let raw = source.get("data").and_then(Value::as_str)?;
            let compact: String = raw.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
            if compact.is_empty() || compact.len() > MAX_IMAGE_BYTES * 4 / 3 + 16 {
                return None;
            }
            let data = STANDARD.decode(compact.as_bytes()).ok()?;
            if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
                return None;
            }
            let sha256 = v5_proto::digest(&data);
            return Some(InlineImage { data, mime, ext, sha256 });
        }
    }
    None
}

fn part_text(part: &Value) -> &str {
    if let Some(s) = part.as_str() {
        return s;
    }
    let Some(obj) = part.as_object() else {
        return "";
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if matches!(kind, Some("text" | "input_text" | "output_text"))
        || (kind.is_none() && obj.contains_key("text"))
    {
        return obj
            .get("text")
            .or_else(|| obj.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
    }
    ""
}

fn role_of(msg: &Value) -> String {
    msg.get("role")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_ascii_lowercase()
}

/// 将 OpenAI 消息数组扁平化为单一文本、系统提示词与当前活跃轮次待上传图片清单。
pub(crate) fn flatten_messages(messages: &[Value], sees: bool) -> Option<FlattenedMediaChat> {
    let mut end = messages.len();
    while end > 0 && role_of(&messages[end - 1]) == "assistant" {
        end -= 1;
    }
    let mut asked = end;
    while asked > 0 && role_of(&messages[asked - 1]) != "assistant" {
        asked -= 1;
    }
    let mut user_end = end;
    while user_end > 0 && role_of(&messages[user_end - 1]) != "user" {
        user_end -= 1;
    }
    let mut user_from = user_end;
    while user_from > 0 && role_of(&messages[user_from - 1]) == "user" {
        user_from -= 1;
    }

    let mut call_names: HashMap<String, String> = HashMap::new();
    for msg in messages {
        for call in msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .pointer("/function/name")
                .or_else(|| call.pointer("/function_call/name"))
                .or_else(|| call.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !id.is_empty() && !name.is_empty() {
                call_names.insert(id.to_string(), name.to_string());
            }
        }
    }

    let mut images: Vec<InlineImage> = Vec::new();
    let mut has_unuploadable = false;
    let mut blocks: Vec<String> = Vec::new();
    let mut system: Vec<String> = Vec::new();

    for (at, msg) in messages.iter().enumerate() {
        if !msg.is_object() {
            continue;
        }
        let active = at >= asked || (at >= user_from && at < user_end);
        let text = render_content(
            msg.get("content"),
            sees,
            active,
            at >= asked,
            &mut images,
            &mut has_unuploadable,
        );
        match role_of(msg).as_str() {
            "system" | "developer" => {
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "user" => {
                blocks.push(format!("User: {text}"));
            }
            "assistant" => {
                let mut out = if text.is_empty() {
                    "Assistant:".to_string()
                } else {
                    format!("Assistant: {text}")
                };
                for call in msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let fn_obj = call.get("function").or_else(|| call.get("function_call")).unwrap_or(call);
                    let name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let args = match fn_obj.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) if !v.is_null() => v.to_string(),
                        _ => String::new(),
                    };
                    out.push_str(&format!(
                        "\n[Assistant called tool {name} (call_id={id}) with arguments: {args}]"
                    ));
                }
                blocks.push(out);
            }
            "tool" | "function" => {
                let id = msg.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                let name = msg
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| call_names.get(id).cloned())
                    .unwrap_or_default();
                let name_part = if name.is_empty() {
                    String::new()
                } else {
                    format!(", name={name}")
                };
                blocks.push(format!("Tool result (call_id={id}{name_part}):\n{text}"));
            }
            other => {
                blocks.push(format!("{other}: {text}"));
            }
        }
    }

    if blocks.is_empty() {
        return None;
    }
    Some(FlattenedMediaChat {
        prompt: blocks.join("\n\n"),
        system: system.join("\n\n"),
        images,
        has_unuploadable,
    })
}

fn render_content(
    content: Option<&Value>,
    sees: bool,
    active: bool,
    in_latest_ask: bool,
    images: &mut Vec<InlineImage>,
    has_unuploadable: &mut bool,
) -> String {
    let Some(content) = content else {
        return String::new();
    };
    let parts: Vec<&Value> = match content {
        Value::Null => return String::new(),
        Value::String(s) => return s.trim().to_string(),
        Value::Array(arr) => arr.iter().collect(),
        other => vec![other],
    };
    let mut rendered = Vec::with_capacity(parts.len());
    for part in parts {
        if is_image_part(part) {
            if !sees {
                rendered.push(UNSEEN_IMAGE_PLACEHOLDER.to_string());
            } else if active {
                if let Some(img) = extract_inline_image(part) {
                    if images.len() < MAX_ACTIVE_IMAGES {
                        images.push(img);
                        rendered.push(format!("[Image #{}]", images.len()));
                    } else {
                        rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
                    }
                } else {
                    if in_latest_ask {
                        *has_unuploadable = true;
                    }
                    rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
                }
            } else {
                rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
            }
        } else {
            let text = part_text(part);
            if !text.is_empty() {
                rendered.push(text.to_string());
            }
        }
    }
    rendered.join("\n").trim().to_string()
}

fn unwrap_upload_envelope(body: &Value) -> &Value {
    for key in ["Result", "result", "data", "Data"] {
        if let Some(inner) = body.get(key).filter(|v| v.is_object()) {
            if inner.get("store_infos").is_some()
                || inner.get("upload_hosts").is_some()
                || inner.get("success_oids").is_some()
                || inner.get("override_resource_id").is_some()
                || inner.get("overrideResourceId").is_some()
            {
                return inner;
            }
        }
    }
    body
}

fn first_upload_host(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(items) => items.iter().find_map(|item| match item {
            Value::String(s) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Value::Object(map) => ["host", "url", "upload_host", "domain"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            _ => None,
        }),
        _ => None,
    }
}

fn find_override_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in ["override_resource_id", "overrideResourceId"] {
                if let Some(s) = map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
            }
            for child in map.values() {
                if let Some(found) = find_override_id(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_override_id),
        _ => None,
    }
}

fn build_put_url(host_raw: &str, store_uri: &str) -> Result<String, GatewayError> {
    let uri = store_uri.trim();
    if uri.is_empty() || uri.bytes().any(|b| b.is_ascii_control()) {
        return Err(err(502, "Trae 图片上传地址无效"));
    }
    if uri.starts_with("https://") {
        let parsed = url::Url::parse(uri).map_err(|_| err(502, "Trae 图片上传地址无效"))?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(err(502, "Trae 图片上传地址不安全"));
        }
        return Ok(uri.to_string());
    }
    let trimmed_host = host_raw.trim().trim_end_matches('/');
    if trimmed_host.is_empty() || trimmed_host.bytes().any(|b| b.is_ascii_control()) {
        return Err(err(502, "Trae 图片上传节点缺失"));
    }
    let base = if trimmed_host.starts_with("https://") {
        trimmed_host.to_string()
    } else if trimmed_host.contains("://") {
        return Err(err(502, "Trae 图片上传仅支持 HTTPS 节点"));
    } else {
        format!("https://{trimmed_host}")
    };
    let parsed_base = url::Url::parse(&base).map_err(|_| err(502, "Trae 图片上传节点格式无效"))?;
    if parsed_base.scheme() != "https"
        || parsed_base.host_str().is_none()
        || !parsed_base.username().is_empty()
        || parsed_base.password().is_some()
    {
        return Err(err(502, "Trae 图片上传节点格式无效"));
    }
    let clean_uri = uri.trim_start_matches('/');
    if clean_uri.is_empty() || clean_uri.contains('\\') || clean_uri.split('/').any(|seg| seg == ".." || seg == ".") {
        return Err(err(502, "Trae 图片存储路径无效"));
    }
    Ok(format!("{base}/{clean_uri}"))
}

async fn post_upload_api(
    access_token: &str,
    device_id: &str,
    machine_id: &str,
    path: &str,
    body: &Value,
    proxy: Option<&ResolvedProxy>,
    timeout_ms: u64,
) -> Result<Value, GatewayError> {
    let url = format!("{BILLING_BASE}{path}");
    let headers = v3_json_headers(access_token, device_id, machine_id)?;
    let response = egress::send_raw("POST", &url, Some(body), &headers, proxy, Some(timeout_ms))
        .await
        .map_err(|error| err(502, format!("Trae 图片上传请求发不出去：{}", egress::describe_chain(&error))))?;
    if !(200..300).contains(&response.status) {
        let head: String = response.payload.as_ref().map(|v| v.to_string()).unwrap_or_default().chars().take(200).collect();
        return Err(err(502, format!("Trae 图片上传失败（HTTP {}）：{head}", response.status)));
    }
    Ok(response.payload.unwrap_or(Value::Null))
}

async fn upload_one(
    access_token: &str,
    device_id: &str,
    machine_id: &str,
    image: &InlineImage,
    proxy: Option<&ResolvedProxy>,
) -> Result<String, GatewayError> {
    let target = format!("{}.{}", v5_proto::uuid_v4()?, image.ext);
    let meta = post_upload_api(
        access_token,
        device_id,
        machine_id,
        UPLOAD_URL_PATH,
        &json!({ "targets": [target], "biz_type": "image" }),
        proxy,
        UPLOAD_META_TIMEOUT_MS,
    )
    .await?;
    let info = unwrap_upload_envelope(&meta);
    let store = info
        .get("store_infos")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .filter(|v| v.is_object())
        .ok_or_else(|| err(502, "Trae 图片上传申请缺少存储信息"))?;
    let store_uri = v5_proto::text(store, &["store_uri", "storeUri"]);
    let auth = v5_proto::text(store, &["auth", "Authorization"]);
    let session_key = v5_proto::text(info, &["session_key", "sessionKey"]);
    let mut override_id = v5_proto::text(store, &["override_resource_id", "overrideResourceId"]);
    if override_id.is_empty() {
        override_id = find_override_id(info).unwrap_or_default();
    }
    let host = first_upload_host(info.get("upload_hosts").or_else(|| info.get("uploadHosts"))).unwrap_or_default();
    let put_url = build_put_url(&host, &store_uri)?;

    // 存储直传仅带本次签发的存储凭证与 CRC32，绝不发送用户账号令牌。
    let client = egress::control_client(proxy, "");
    let mut request = client
        .put(&put_url)
        .header("Content-CRC32", crc32_hex(&image.data))
        .header("Content-Type", image.mime)
        .timeout(Duration::from_millis(UPLOAD_PUT_TIMEOUT_MS));
    if !auth.is_empty() {
        request = request.header("Authorization", auth);
    }
    let put_resp = request
        .body(image.data.clone())
        .send()
        .await
        .map_err(|error| err(502, format!("Trae 图片上传失败：{}", egress::describe_chain(&error))))?;
    let put_status = put_resp.status().as_u16();
    drop(put_resp);
    if !(200..300).contains(&put_status) {
        return Err(err(502, format!("Trae 图片上传失败（HTTP {put_status}）")));
    }

    // 提交确认非致命：PUT 已落盘时，commit 失败不撤销已成功上传的图片。
    if !session_key.is_empty() {
        let commit_body = json!({
            "oids": [store_uri],
            "success_oids": [store_uri],
            "session_key": session_key,
            "biz_type": "image",
        });
        if let Ok(committed) = post_upload_api(
            access_token,
            device_id,
            machine_id,
            UPLOAD_COMMIT_PATH,
            &commit_body,
            proxy,
            UPLOAD_COMMIT_TIMEOUT_MS,
        )
        .await
        {
            if let Some(id) = find_override_id(&committed) {
                override_id = id;
            }
        }
    }

    if !override_id.is_empty() {
        Ok(override_id)
    } else {
        Ok(store_uri)
    }
}

/// 批量上传当前轮图片并返回 `sha256 -> image_id` 映射。
pub(crate) async fn upload_images(
    cred: &Credential,
    device_id: &str,
    machine_id: &str,
    proxy: Option<&ResolvedProxy>,
    images: &[InlineImage],
) -> Result<HashMap<String, String>, GatewayError> {
    let mut out = HashMap::new();
    if images.is_empty() {
        return Ok(out);
    }
    let access_token = cred.access_token.trim();
    for img in images {
        if out.contains_key(&img.sha256) {
            continue;
        }
        let uploaded_id = upload_one(access_token, device_id, machine_id, img, proxy).await?;
        out.insert(img.sha256.clone(), uploaded_id);
    }
    Ok(out)
}
