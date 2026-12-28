//! Trae CN Agent v5 对话通道：官方加密（AES-256-GCM 密封）+ 内置请求模板 + 图片
//! 资源三步上传 + 工具发现桥（ToolSearch → DeferExecuteTool）+ 多轮延续 + SSE 桥接。
//!
//! 对齐 `Agent2Providers` 上游 `wasm/trae` 的 `v5.rs`、`v5_stream.rs`、`v5_tools.rs`、
//! `agent_v3_crypto.rs`、`agent_v3_tools.rs`、`media.rs`、`payload.rs`。原生侧用
//! `aes-gcm` crate 完成密封（与 wasm 手写 AES 语义一致），其余算法逐函数对齐。
//!
//! 上游在 2026-12 后对旧通道 `llm_utils_chat` 与该账号整体拒绝（403 code 4011），
//! 唯一可用通道是 `/api/agent/v5/generate`，故原生转发改为走本模块。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap / expect / panic；网络不在锁内。

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::errors::GatewayError;
use crate::http as egress;

use super::credentials::Credential;

// ─── 常量 ────────────────────────────────────────────────────

/// 图片与对话主域（api5-normal）；与 `endpoints.rs` 的 `BILLING` 一致。
pub(crate) const BILLING_BASE: &str = "https://api5-normal.mchost.guru";
pub(crate) const AGENT_V5_PATH: &str = "/api/agent/v5/generate";

const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
const V5_CLIENT_VERSION: &str = "3.4.44";
const V5_CLIENT_VERSION_CODE: &str = "20261222";

const TEMPLATE_JSON: &str = include_str!("v5_template.json");

/// 普通档 `chat_v3` 等上下文约 100k、服务端在 0.9 比例（约 90k）触发历史压缩，
/// 而 v5 请求每次以空 `history_id_list` 新建会话，触发压缩会返回 4026，
/// 因此普通档按紧凑预算裁剪，Max 档放宽到 180k。
const INPUT_TOKEN_BUDGET: usize = 180_000;
const INPUT_TOKEN_BUDGET_COMPACT: usize = 70_000;

pub(crate) fn input_token_budget(max_mode: bool) -> usize {
    if max_mode {
        INPUT_TOKEN_BUDGET
    } else {
        INPUT_TOKEN_BUDGET_COMPACT
    }
}

pub(crate) fn template_json() -> &'static str {
    TEMPLATE_JSON
}
/// 官方客户端内置基础密钥，前 8 字节按请求与随机 salt 异或。
const BASE_KEY: [u8; 32] = [
    0x61, 0x95, 0xf2, 0x4c, 0xa4, 0xd4, 0x30, 0xf8, 0xa4, 0x83, 0x3d, 0xe7, 0xdb, 0x8d, 0xac, 0x37,
    0xd1, 0x48, 0xa0, 0x84, 0xe7, 0x46, 0x4a, 0x35, 0x1f, 0xfa, 0x68, 0x58, 0x5c, 0x16, 0xb9, 0x55,
];

const SAMPLING_KEYS: [&str; 6] = [
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "n",
];

// ─── 错误辅助 ────────────────────────────────────────────────

fn http_err(status: i32, msg: impl Into<String>) -> GatewayError {
    GatewayError::with_status(status, msg.into())
}

fn invalid(msg: &str) -> GatewayError {
    http_err(400, msg.to_string())
}

// ─── 随机 / 编码工具（对齐 wasm util.rs）──────────────────────

fn random_bytes(count: usize) -> Result<Vec<u8>, GatewayError> {
    if count == 0 || count > 256 {
        return Err(http_err(500, "随机字节数量超出限制"));
    }
    let mut bytes = vec![0u8; count];
    getrandom::getrandom(&mut bytes).map_err(|_| http_err(503, "系统随机源不可用"))?;
    Ok(bytes)
}

pub(crate) fn random_hex(count: usize) -> Result<String, GatewayError> {
    Ok(hex(&random_bytes(count)?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(crate) fn uuid_v4() -> Result<String, GatewayError> {
    let mut bytes = random_bytes(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

pub(crate) fn now_ms() -> i64 {
    egress::now_ms()
}

pub(crate) fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

pub(crate) fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|n| n.is_finite() && n.abs() <= (1_i64 << 53) as f64)
            .map(|n| n as i64)
    })
}

/// 凭据字段做头值时的白名单校验（对齐 util::header）。
fn header_value(value: &str, max: usize) -> Result<String, GatewayError> {
    let value = value.trim();
    if value.len() > max
        || !value.is_ascii()
        || value
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(invalid("Trae 凭据或身份字段格式无效"));
    }
    Ok(value.to_string())
}

// ─── 设备形态派生（对齐 wasm device.rs）───────────────────────

fn is_15_digits(value: &str) -> bool {
    value.len() == 15 && value.bytes().all(|b| b.is_ascii_digit()) && !value.starts_with('0')
}

fn is_64_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn fallback_seed(cred: &Credential) -> String {
    if !cred.uid.trim().is_empty() {
        return cred.uid.trim().to_string();
    }
    let token = if !cred.access_token.trim().is_empty() {
        cred.access_token.trim()
    } else {
        cred.refresh_token.trim()
    };
    if token.is_empty() {
        return String::new();
    }
    digest(format!("trae-cn-seed\0{token}").as_bytes())
}

fn ug_device_id(cred: &Credential) -> String {
    let id = cred.device_id.trim();
    if is_15_digits(id) {
        return id.to_string();
    }
    let seed = fallback_seed(cred);
    if id.is_empty() && seed.is_empty() {
        return id.to_string();
    }
    let hash = digest(format!("trae-cn-device\0{id}\0{seed}").as_bytes());
    let mut rem: u128 = 0;
    for byte in hash.as_bytes().iter().take(30) {
        let nibble = match *byte {
            b'0'..=b'9' => (*byte - b'0') as u128,
            b'a'..=b'f' => (*byte - b'a' + 10) as u128,
            b'A'..=b'F' => (*byte - b'A' + 10) as u128,
            _ => 0,
        };
        rem = (rem * 16 + nibble) % 900_000_000_000_000;
    }
    (100_000_000_000_000u128 + rem).to_string()
}

fn is_old_shape(cred: &Credential) -> bool {
    !is_15_digits(cred.device_id.trim()) || !is_64_hex(cred.machine_id.trim())
}

/// 旧形态账号派生聊天用 15 位 deviceId + 64 位 machineId，不修改持久化凭据。
pub(crate) fn chat_device_ids(cred: &Credential) -> Option<(String, String)> {
    if !is_old_shape(cred) {
        return None;
    }
    let next_device = ug_device_id(cred);
    if !is_15_digits(&next_device) {
        return None;
    }
    let seed = fallback_seed(cred);
    let current_machine = cred.machine_id.trim();
    let next_machine = if is_64_hex(current_machine) {
        current_machine.to_string()
    } else if current_machine.is_empty() && seed.is_empty() {
        return None;
    } else {
        digest(format!("trae-cn-machine\0{current_machine}\0{seed}").as_bytes())
    };
    Some((next_device, next_machine))
}

// ─── 北京日期（对齐 wasm agent_v3::beijing_day）──────────────

pub(crate) fn beijing_day(now_ms: i64) -> (String, String) {
    const WEEKDAYS: [&str; 7] = [
        "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
    ];
    let beijing_sec = now_ms.div_euclid(1000).saturating_add(8 * 3600);
    let days = beijing_sec.div_euclid(86_400);
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{year:04}{month:02}{day:02} 00:00:00, {weekday}"),
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant 的 civil_from_days 算法，公历。
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ─── AES-256-GCM 密封（对齐 wasm agent_v3_crypto::seal）───────

pub(crate) struct SealedBody {
    pub body: String,
    pub pin: String,
    pub at: String,
    pub at_ms: String,
}

pub(crate) fn seal(plaintext: &[u8]) -> Result<SealedBody, GatewayError> {
    let salt = random_bytes(8)?;
    let nonce = random_bytes(12)?;
    seal_with(plaintext, &salt, &nonce)
}

fn seal_with(plaintext: &[u8], salt: &[u8], nonce: &[u8]) -> Result<SealedBody, GatewayError> {
    use aes_gcm::aead::consts::U12;
    use aes_gcm::aead::Aead as _;
    use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};

    if salt.len() != 8 || nonce.len() != 12 {
        return Err(http_err(500, "Trae 密封参数长度异常"));
    }
    let mut key = BASE_KEY;
    for i in 0..8 {
        key[i] ^= salt[i];
    }
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| http_err(500, "Trae 密封密钥无效"))?;
    let nonce_ref = Nonce::<U12>::try_from(nonce).map_err(|_| http_err(500, "Trae 密封 nonce 长度异常"))?;
    let now = now_ms();
    let at_sec = now / 1000;
    let at_ms_val = now;
    let aad = at_sec.to_string();
    let ct = cipher
        .encrypt(&nonce_ref, aes_gcm::aead::Payload { msg: plaintext, aad: aad.as_bytes() })
        .map_err(|_| http_err(500, "Trae 请求体加密失败"))?;
    let mut wire = Vec::with_capacity(nonce.len() + ct.len());
    wire.extend_from_slice(nonce);
    wire.extend_from_slice(&ct);
    Ok(SealedBody {
        body: STANDARD.encode(&wire),
        pin: hex(salt),
        at: at_sec.to_string(),
        at_ms: at_ms_val.to_string(),
    })
}

// ─── 请求头（对齐 wasm v5::v5_headers）───────────────────────

type HeaderList = Vec<(String, String)>;

fn push(headers: &mut HeaderList, k: &str, v: impl Into<String>) {
    headers.push((k.to_string(), v.into()));
}

pub(crate) fn chat_headers(access_token: &str, device_id: &str, machine_id: &str, sealed: &SealedBody) -> Result<HeaderList, GatewayError> {
    let trace = random_hex(16)?;
    let span = random_hex(8)?;
    let span6: String = span.chars().take(6).collect();
    let req_id = format!("req_{}", uuid_v4()?);
    let trae_req_id = format!("req_{}", random_hex(12)?);
    let device_id = header_value(device_id, 480)?;
    let machine_id = header_value(machine_id, 480)?;
    let mut headers: HeaderList = Vec::with_capacity(42);
    for (k, v) in [
        ("content-type", "application/json"),
        ("accept", "*/*"),
        ("user-agent", "TraeClient/TTNet"),
        ("x-ide-token", access_token),
        ("app-version", V5_CLIENT_VERSION),
        ("package-type", "stable_cn"),
        ("x-app-id", APP_ID),
        ("x-app-version", V5_CLIENT_VERSION),
        ("x-app-version-code", V5_CLIENT_VERSION_CODE),
        ("x-ide-version", V5_CLIENT_VERSION),
        ("x-ide-version-code", V5_CLIENT_VERSION_CODE),
        ("x-ide-version-type", "stable"),
        ("x-device-brand", "All Series"),
        ("x-device-cpu", "Intel"),
        ("x-device-type", "windows"),
        ("x-os-version", "Windows 11 Pro"),
        ("x-user-region", "CN"),
        ("x-harness", "1"),
        ("x-bridge-transport", "aha"),
        ("x-agent-host-type", "0"),
        ("x-lgw-req-sdk-type", "3"),
        ("x-trae-exec-review-capability", "exec_review_v1"),
        ("x-custom-trace-id", &trace),
        ("x-request-id", &req_id),
        ("x-trae-request-id", &trae_req_id),
        ("x-lscbd-aid", "787976"),
        ("x-ss-dp", "787976"),
        ("x-lscbd-platform", "windows"),
        ("x-ahanet-timeout", "86400"),
        ("referer", "https://trae-api-cn.mchost.guru/api/agent/v5/generate"),
        ("x-request-pin", &sealed.pin),
        ("x-requested-at", &sealed.at),
        ("x-requested-at-ms", &sealed.at_ms),
    ] {
        push(&mut headers, k, v);
    }
    push(&mut headers, "x-device-id", device_id);
    push(&mut headers, "x-machine-id", machine_id);
    push(&mut headers, "authorization", format!("Cloud-IDE-JWT {access_token}"));
    push(&mut headers, "traceparent", format!("00-{trace}-{span}-01"));
    push(&mut headers, "x-flow-traceparent", format!("04-{trace}-{span}-01"));
    push(&mut headers, "x-tt-trace-id", format!("00-{trace}{span}-{trace}{span6}-01"));
    Ok(headers)
}

/// 图片申请 / 提交这类非流式接口的 JSON 头（对齐 wasm v3_json_headers，v3 客户端版本）。
pub(crate) fn v3_json_headers(access_token: &str, device_id: &str, machine_id: &str) -> Result<HeaderList, GatewayError> {
    let trace = random_hex(16)?;
    let span = random_hex(8)?;
    let req_id = format!("req_{}", uuid_v4()?);
    let trae_req_id = format!("req_{}", random_hex(12)?);
    let device_id = header_value(device_id, 480)?;
    let machine_id = header_value(machine_id, 480)?;
    let mut headers: HeaderList = Vec::with_capacity(40);
    for (k, v) in [
        ("content-type", "application/json"),
        ("accept", "application/json"),
        ("user-agent", "TraeClient/TTNet"),
        ("x-ide-token", access_token),
        ("app-version", V5_CLIENT_VERSION),
        ("package-type", "stable_cn"),
        ("x-app-id", APP_ID),
        ("x-app-version", V5_CLIENT_VERSION),
        ("x-app-version-code", V5_CLIENT_VERSION_CODE),
        ("x-ide-version", V5_CLIENT_VERSION),
        ("x-ide-version-code", V5_CLIENT_VERSION_CODE),
        ("x-ide-version-type", "stable"),
        ("x-device-brand", "All Series"),
        ("x-device-cpu", "Intel"),
        ("x-device-type", "windows"),
        ("x-os-version", "Windows 11 Pro"),
        ("x-user-region", "CN"),
        ("x-harness", "1"),
        ("x-bridge-transport", "aha"),
        ("x-agent-host-type", "0"),
        ("x-lgw-req-sdk-type", "3"),
        ("x-custom-trace-id", &trace),
        ("x-request-id", &req_id),
        ("x-trae-request-id", &trae_req_id),
    ] {
        push(&mut headers, k, v);
    }
    push(&mut headers, "x-device-id", device_id);
    push(&mut headers, "x-machine-id", machine_id);
    push(&mut headers, "authorization", format!("Cloud-IDE-JWT {access_token}"));
    push(&mut headers, "traceparent", format!("00-{trace}-{span}-01"));
    push(&mut headers, "x-flow-traceparent", format!("04-{trace}-{span}-01"));
    Ok(headers)
}

// ─── 消息规范化（对齐 wasm payload::Prepared）────────────────

/// 路由无关的规范化结果：一次整理，切换候选通道时复用。
pub(crate) struct Prepared {
    body: Value,
    asked_effort: Option<String>,
    has_images: bool,
}

impl Prepared {
    pub(crate) fn new(mut obj: Value, session: &str) -> Result<Self, GatewayError> {
        if !obj.is_object() {
            return Err(invalid("Trae 请求体必须是 JSON 对象"));
        }
        if obj
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(|rows| rows.iter().any(|row| !row.is_object()))
        {
            return Err(invalid("Trae messages 必须是对象数组"));
        }
        normalize_legacy_functions(&mut obj)?;
        normalize_tool_choice(&mut obj);
        normalize_tools(&mut obj)?;
        normalize_messages(&mut obj)?;
        drop_orphan_tool_results(&mut obj)?;
        normalize_tool_results(&mut obj);
        let has_images = scan_and_normalize_text_parts(&mut obj);
        if obj
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            return Err(invalid("Trae 请求必须包含非空 messages 数组"));
        }

        let asked_effort = obj
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .or_else(|| {
                obj.get("reasoning")
                    .and_then(|value| value.get("effort"))
                    .and_then(Value::as_str)
            })
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let mut out = serde_json::Map::new();
        out.insert("stream".to_string(), json!(true));
        out.insert("session_id".to_string(), json!(session));
        out.insert("conversation_id".to_string(), json!(session));
        if let Some(fields) = obj.as_object_mut() {
            for key in SAMPLING_KEYS {
                if fields.get(key).is_some_and(Value::is_number) {
                    if let Some(number) = fields.remove(key) {
                        out.insert(key.to_string(), number);
                    }
                }
            }
            if let Some(messages) = fields.remove("messages") {
                out.insert("messages".to_string(), messages);
            }
            if let Some(tools) = fields
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
                .then(|| fields.remove("tools"))
                .flatten()
            {
                out.insert("tools".to_string(), tools);
                if let Some(choice) = fields.remove("tool_choice") {
                    out.insert("tool_choice".to_string(), choice);
                }
            }
            if fields.get("parallel_tool_calls").is_some_and(Value::is_boolean) {
                if let Some(parallel) = fields.remove("parallel_tool_calls") {
                    out.insert("parallel_tool_calls".to_string(), parallel);
                }
            }
            if let Some(stop @ (Value::String(_) | Value::Array(_))) = fields.remove("stop") {
                out.insert("stop".to_string(), stop);
            }
        }
        Ok(Self {
            body: Value::Object(out),
            asked_effort,
            has_images,
        })
    }

    pub(crate) fn has_images(&self) -> bool {
        self.has_images
    }

    pub(crate) fn messages(&self) -> &[Value] {
        self.body
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn tools(&self) -> Option<&[Value]> {
        self.body.get("tools").and_then(Value::as_array).map(Vec::as_slice)
    }

    pub(crate) fn tool_choice(&self) -> Option<&Value> {
        self.body.get("tool_choice")
    }

    pub(crate) fn asked_effort(&self) -> Option<&str> {
        self.asked_effort.as_deref()
    }
}

fn normalize_legacy_functions(obj: &mut Value) -> Result<(), GatewayError> {
    if obj.get("tools").is_none() {
        if let Some(functions) = obj.get("functions") {
            let list = functions
                .as_array()
                .filter(|list| list.len() <= 512)
                .ok_or_else(|| invalid("Trae functions 必须是受限长度数组"))?;
            obj["tools"] = json!(list
                .iter()
                .map(|function| json!({ "type": "function", "function": function }))
                .collect::<Vec<_>>());
        }
    }
    if obj.get("tool_choice").is_none() {
        if let Some(choice) = obj.get("function_call").cloned() {
            obj["tool_choice"] = match choice {
                Value::Object(function) => json!({ "type": "function", "function": function }),
                value => value,
            };
        }
    }
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        let mut pending: Vec<(String, String)> = Vec::new();
        for message in messages {
            if message["role"] == "assistant" {
                if message.get("tool_calls").is_none() {
                    if let Some(function) = message
                        .get("function_call")
                        .filter(|value| value.is_object())
                        .cloned()
                    {
                        let id = format!("call_{}", random_hex(12)?);
                        message["tool_calls"] =
                            json!([{ "id": id, "type": "function", "function": function }]);
                        if let Some(fields) = message.as_object_mut() {
                            fields.remove("function_call");
                        }
                    }
                }
                pending = message["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|call| {
                        let id = call["id"].as_str()?.to_string();
                        let name = call
                            .pointer("/function/name")
                            .or_else(|| call.pointer("/function_call/name"))?
                            .as_str()?
                            .to_string();
                        Some((id, name))
                    })
                    .collect();
            } else if message["role"] == "function" {
                let name = message["name"].as_str().unwrap_or("");
                let position = pending
                    .iter()
                    .position(|(_, expected)| expected == name)
                    .or_else(|| (name.is_empty() && pending.len() == 1).then_some(0))
                    .ok_or_else(|| invalid("Trae 旧函数结果没有对应调用，未丢弃结果"))?;
                let (id, _) = pending.remove(position);
                message["role"] = json!("tool");
                message["tool_call_id"] = json!(id);
            }
        }
    }
    Ok(())
}

fn scan_and_normalize_text_parts(obj: &mut Value) -> bool {
    let mut has_images = false;
    for message in obj["messages"].as_array_mut().into_iter().flatten() {
        for part in message["content"].as_array_mut().into_iter().flatten() {
            if part["type"] == "input_text" {
                part["type"] = json!("text");
            }
            if matches!(
                part["type"].as_str(),
                Some("image_url" | "input_image" | "image")
            ) || part.get("image_url").is_some_and(|v| !v.is_null())
            {
                has_images = true;
            }
        }
    }
    has_images
}

fn normalize_messages(obj: &mut Value) -> Result<(), GatewayError> {
    let Some(messages) = obj.get_mut("messages").and_then(|value| value.as_array_mut()) else {
        return Ok(());
    };
    for slot in messages.iter_mut() {
        let mut mark_null = false;
        {
            let Value::Object(entry) = slot else {
                continue;
            };
            let content_present = entry.contains_key("content");
            let is_developer = entry.get("role").and_then(Value::as_str) == Some("developer");
            if is_developer {
                entry.insert("role".to_string(), json!("system"));
            }
            let is_assistant = entry.get("role").and_then(Value::as_str) == Some("assistant");

            if is_assistant && entry.get("tool_calls").is_some_and(Value::is_array) {
                if let Some(Value::Array(calls)) = entry.remove("tool_calls") {
                    let mut kept: Vec<Value> = Vec::with_capacity(calls.len());
                    for call in calls {
                        let Value::Object(mut call) = call else {
                            return Err(invalid("Trae 历史工具调用不是有效对象"));
                        };
                        if let Some(mut function) = call
                            .remove("function")
                            .or_else(|| call.remove("function_call"))
                        {
                            if let Some(fields) = function.as_object_mut() {
                                if fields
                                    .get("arguments")
                                    .is_some_and(|value| !value.is_string() && !value.is_null())
                                {
                                    if let Some(arguments) = fields.remove("arguments") {
                                        fields.insert("arguments".to_string(), json!(arguments.to_string()));
                                    }
                                }
                            }
                            call.insert("function_call".to_string(), function);
                        }
                        let named = call
                            .get("function_call")
                            .and_then(|fc| fc.get("name"))
                            .and_then(Value::as_str)
                            .is_some_and(|name| !name.trim().is_empty());
                        if !named {
                            return Err(invalid("Trae 历史工具调用缺少名称，未丢弃历史"));
                        }
                        if call.get("id").and_then(Value::as_str).is_none_or(str::is_empty) {
                            return Err(invalid("Trae 历史工具调用缺少ID，未丢弃历史"));
                        }
                        kept.push(Value::Object(call));
                    }
                    if kept.is_empty() {
                        let blank_content = entry.get("content").is_none_or(Value::is_null);
                        if !content_present || blank_content {
                            mark_null = true;
                        }
                    } else {
                        entry.insert("tool_calls".to_string(), Value::Array(kept));
                    }
                }
            }

            if let Some(Value::String(s)) = entry.get("content").cloned() {
                entry.insert("content".to_string(), json!([{ "type": "text", "text": s }]));
            }
        }
        if mark_null {
            *slot = Value::Null;
        }
    }
    Ok(())
}

fn drop_orphan_tool_results(obj: &mut Value) -> Result<(), GatewayError> {
    let Some(messages) = obj.get("messages").and_then(Value::as_array).cloned() else {
        return Ok(());
    };
    let mut known: Vec<String> = Vec::new();
    for message in &messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    known.push(id.to_string());
                }
            }
        }
    }
    let kept: Vec<Value> = messages
        .into_iter()
        .filter(|message| {
            if message.is_null() {
                return false;
            }
            if message.get("role").and_then(Value::as_str) != Some("tool") {
                return true;
            }
            let id = message.get("tool_call_id").and_then(Value::as_str).unwrap_or_default();
            known.iter().any(|known_id| known_id == id)
        })
        .collect();
    obj["messages"] = Value::Array(kept);
    Ok(())
}

fn normalize_tool_results(obj: &mut Value) {
    let Some(messages) = obj.get("messages").and_then(Value::as_array).cloned() else {
        return;
    };
    let mut out: Vec<Value> = Vec::new();
    let mut pending_images: Vec<Value> = Vec::new();
    for mut message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or_default().to_string();
        if role == "tool" {
            let mut content = match message.get("content") {
                Some(Value::Array(parts)) => parts.clone(),
                Some(Value::String(text)) if !text.is_empty() => vec![json!({ "type": "text", "text": text })],
                _ => Vec::new(),
            };
            content.retain(|part| {
                if part.get("type").and_then(Value::as_str) == Some("image_url") {
                    pending_images.push(part.clone());
                    false
                } else {
                    true
                }
            });
            let has_text = content.iter().any(|part| {
                part.get("text").and_then(Value::as_str).is_some_and(|text| !text.is_empty())
            });
            if !has_text {
                content.push(json!({ "type": "text", "text": if pending_images.is_empty() { "(no output)" } else { "(the result's image follows)" } }));
            }
            message["content"] = json!(content);
            out.push(message);
            continue;
        }
        if !pending_images.is_empty() {
            out.push(json!({ "role": "user", "content": std::mem::take(&mut pending_images) }));
        }
        if role == "assistant"
            && out.last().is_some_and(|last| last.get("role").and_then(Value::as_str) == Some("assistant"))
        {
            if let Some(last) = out.last_mut() {
                for field in ["content", "tool_calls"] {
                    let mut parts = last.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
                    parts.extend(
                        message.get(field).and_then(Value::as_array).into_iter().flatten().cloned(),
                    );
                    if !parts.is_empty() {
                        last[field] = json!(parts);
                    }
                }
            }
        } else {
            out.push(message);
        }
    }
    if !pending_images.is_empty() {
        out.push(json!({ "role": "user", "content": pending_images }));
    }
    obj["messages"] = json!(out);
}

fn normalize_tool_choice(obj: &mut Value) {
    let Some(tool_choice) = obj.get("tool_choice").cloned() else {
        return;
    };
    let suppress_tools = |obj: &mut Value| {
        if let Value::Object(map) = obj {
            map.remove("tools");
            map.remove("functions");
        }
    };
    match tool_choice {
        Value::String(name) => {
            if name.trim().eq_ignore_ascii_case("none") {
                if let Value::Object(map) = obj {
                    map.remove("tool_choice");
                }
                suppress_tools(obj);
            }
        }
        Value::Object(wrapper) => {
            let kind = wrapper
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            match kind.as_str() {
                "none" => {
                    if let Value::Object(map) = obj {
                        map.remove("tool_choice");
                    }
                    suppress_tools(obj);
                }
                "auto" | "required" => {
                    obj["tool_choice"] = json!(kind);
                }
                "function" => {
                    let name = wrapper
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| wrapper.get("name").and_then(Value::as_str))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    obj["tool_choice"] = json!(if name.is_empty() { "auto".to_string() } else { name });
                }
                _ => {
                    if let Value::Object(map) = obj {
                        map.remove("tool_choice");
                    }
                }
            }
        }
        _ => {
            if let Value::Object(map) = obj {
                map.remove("tool_choice");
            }
        }
    }
}

fn normalize_tools(obj: &mut Value) -> Result<(), GatewayError> {
    let Some(raw) = obj.get("tools").cloned() else {
        return Ok(());
    };
    let Value::Array(list) = raw else {
        return Ok(());
    };
    if list.is_empty() {
        return Ok(());
    }
    let mut kept: Vec<Value> = Vec::with_capacity(list.len());
    for item in list {
        let Value::Object(mut tool) = item else {
            continue;
        };
        let Some(Value::Object(mut function)) = tool.get("function").cloned() else {
            continue;
        };
        if !function.get("name").and_then(Value::as_str).is_some_and(|name| !name.trim().is_empty()) {
            continue;
        }
        match function.get("parameters") {
            Some(Value::Object(_)) => {
                function.insert("parameters".to_string(), json!(function["parameters"].to_string()));
            }
            Some(Value::String(_)) => {}
            None | Some(Value::Null) => {
                function.insert(
                    "parameters".to_string(),
                    json!(json!({ "type": "object", "properties": {} }).to_string()),
                );
            }
            _ => continue,
        }
        tool.insert("function".to_string(), Value::Object(function));
        kept.push(Value::Object(tool));
    }
    if kept.is_empty() {
        if let Value::Object(map) = obj {
            map.remove("tools");
        }
        return Ok(());
    }
    obj["tools"] = Value::Array(kept);
    Ok(())
}
