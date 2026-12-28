//! Trae 的转发（**有状态路径**：`is_stateful() = true`）。
//!
//! ── 通道 ────────────────────────────────────────────────────
//! 上游在 2026-12 后对旧通道 `POST /api/agent/v3/llm_utils_chat` 整体拒绝
//! （该账号一律 403 code 4011 access_rejected），唯一可用的对话通道是加密的
//! `POST /api/agent/v5/generate`：请求体经 AES-256-GCM 密封、走内置模板，响应是
//! 另一套 SSE 方言（`output_text_delta` / `reasoning_delta` / `tool_call_delta` /
//! `token_usage` / `request_completion`）。因此本家与 accio / codearts 同一处置：
//! 走 stateful 路径，自己发请求、自己翻帧、自己产出对客户端可见的字节。
//!
//! v5 通道的算法细节（密封 / 模板 / 工具发现桥 / 多轮延续）在 `v5_proto`、
//! `v5_tools`、`v5_media`、`v5_stream` 四个模块。
//!
//! ── 有状态路径**不会**换账号重试（必须自己续期）──────────────
//! `provider_loop::attempt_stateful` 对错误是「一律透传」：不换号、不冷却、
//! 不重试。所以临期主动续期（发送前）与真被拒 401 时强制续一次再发一次都在本
//! 文件完成。第二条不能省：Trae 的 refreshToken 一次一换，被拒时手里那份
//! accessToken 多半是服务端已吊销而非过期，不重发就直接把一次可救的调用报失败。
//!
//! 状态码映射表（本家特有）：`SessionDead` → 401、`SoftRate` / `PlanLimit` →
//! 429、`InputTooLarge` → 413、`ModelUnavailable` → 404、其余 → 502。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap / expect / panic；网络不在锁内。

use std::time::Duration;

use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::logging;
use crate::telemetry::RequestTelemetry;
use agent2api_provider_protocol as proto;
use agent2api_provider_protocol::WireProxy as ResolvedProxy;
use agent2api_provider_sdk::{ConversationSink, PluginCtx};

use super::catalog::Route;
use super::credentials::Credential;
use super::errors::ErrorKind;
use super::v5_proto::{self, Prepared};
use super::v5_stream::{self, V5Opener, V5Runner};
use super::{AGENT_BASE_URL, PROVIDER_ID};

/// 流式的读空闲上限（与其它几家同一个配置源）。
fn stream_idle() -> Duration {
    Duration::from_millis(crate::timeouts::current().stream_idle_ms())
}

/// 限额标记的上下文（有状态路径不换号，所以冷却要自己记）。
pub struct Limit<'a> {
    pub ctx: &'a PluginCtx,
    pub account_id: String,
    pub model: String,
}

impl Limit<'_> {
    /// 按错误类别落冷却/禁用标记。返回的是**给客户端的状态码**。
    async fn punish(&self, kind: ErrorKind, status: u16, message: &str) -> u16 {
        if self.account_id.is_empty() {
            return status;
        }
        match kind {
            ErrorKind::SoftRate | ErrorKind::PlanLimit => {
                if let Err(error) = self.ctx.store_mark_limited(&self.account_id, &self.model, None).await {
                    logging::verbose("[Trae]", &format!("标记账号限额失败（不影响本次转发）：{error}"));
                    return status;
                }
                logging::log(
                    "[Trae]",
                    &format!("⚠️ 账号 {} 对模型 {} 已限额（{status}），进入冷却：{message}", self.account_id, self.model),
                );
            }
            ErrorKind::SessionDead => {
                if let Err(error) = self.ctx.store_mark_limited(&self.account_id, &self.model, None).await {
                    logging::verbose("[Trae]", &format!("标记账号失效失败（不影响本次转发）：{error}"));
                    return status;
                }
                logging::log("[Trae]", &format!("⚠️ 账号 {} 会话失效（{status}），请重新登录", self.account_id));
            }
            _ => {}
        }
        status
    }
}

/// 错误类别 → 客户端可见状态码（映射表见模块头）。
///
/// `pub(crate)` 给 `usage.rs` / `checkin.rs` 复用：积分/额度那条链的 401/429 判档
/// 与转发侧用**同一张表**，两处各写一份会让「余额查询报 401 时上层要不要刷新重试」
/// 悄悄不一致。
pub(crate) fn status_for(kind: ErrorKind) -> u16 {
    match kind {
        ErrorKind::SessionDead => 401,
        ErrorKind::SoftRate | ErrorKind::PlanLimit => 429,
        ErrorKind::InputTooLarge => 413,
        ErrorKind::ModelUnavailable => 404,
        ErrorKind::NotFound => 404,
        _ => 502,
    }
}

async fn final_error(error: GatewayError, limit: &Limit<'_>) -> GatewayError {
    let kind = match (error.status_code, error.upstream_code) {
        (401, _) => ErrorKind::SessionDead,
        (403, _) => ErrorKind::Client,
        (429, Some(1005 | 4008)) => ErrorKind::PlanLimit,
        (429, _) => ErrorKind::SoftRate,
        (_, Some(code)) => super::errors::stream_error_kind(code, &error.message),
        _ => super::errors::classify(error.status_code as u16, &error.message),
    };
    limit.punish(kind, error.status_code as u16, &error.message).await;
    error
}

/// 取整数字段：整数直取，浮点与数值字符串在 2^53 安全范围内转整数。
#[allow(dead_code)]
fn usage_integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|number| number.is_finite() && number.abs() <= (1_i64 << 53) as f64)
            .map(|number| number as i64)
    })
}

/// 把上游多套别名键的用量投影成标准键名，别名不再静默记 0。
///
/// 对齐官方 wasm/trae/src/stream.rs 的 `usage()`：三层归一为白名单键直接投影、
/// details 块字段投影、别名组按「非零优先、零值兜底」取值；缓存命中取多源最大值
/// 写回 `prompt_tokens_details`，`total_tokens` 至少为输入加输出之和；一个缓存键
/// 都没有时标记 `magpie_cache_unknown`（官方键名），由账目侧区分「无缓存」与「口径未知」。
#[allow(dead_code)]
fn normalize_usage(raw: &Value) -> Option<Value> {
    let value = raw.get("usage").filter(|value| value.is_object()).unwrap_or(raw);
    let mut out = json!({});
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "input_tokens",
        "output_tokens",
        "promptTokens",
        "completionTokens",
        "totalTokens",
        "inputTokens",
        "outputTokens",
        "reasoning_tokens",
        "cached_tokens",
        "cache_read_input_tokens",
        "cacheReadInputTokens",
        "cache_creation_input_tokens",
        "cacheCreationInputTokens",
        "prompt_cache_hit_tokens",
    ] {
        if let Some(count) = usage_integer(&value[key]).filter(|count| *count >= 0) {
            out[key] = json!(count);
        }
    }
    for key in [
        "prompt_tokens_details",
        "completion_tokens_details",
        "input_tokens_details",
        "output_tokens_details",
    ] {
        let mut details = json!({});
        for field in [
            "cached_tokens",
            "cache_write_tokens",
            "reasoning_tokens",
            "audio_tokens",
            "accepted_prediction_tokens",
            "rejected_prediction_tokens",
        ] {
            if let Some(count) = value.get(key).and_then(|detail| detail.get(field)).and_then(usage_integer).filter(|count| *count >= 0) {
                details[field] = json!(count);
            }
        }
        if details.as_object().is_some_and(|fields| !fields.is_empty()) {
            out[key] = details;
        }
    }
    for (target, aliases) in [
        ("prompt_tokens", ["prompt_tokens", "input_tokens", "promptTokens", "inputTokens"].as_slice()),
        ("completion_tokens", ["completion_tokens", "output_tokens", "completionTokens", "outputTokens"].as_slice()),
        ("total_tokens", ["total_tokens", "totalTokens"].as_slice()),
        ("cache_read_input_tokens", ["cache_read_input_tokens", "cacheReadInputTokens"].as_slice()),
        ("cache_creation_input_tokens", ["cache_creation_input_tokens", "cacheCreationInputTokens"].as_slice()),
    ] {
        let mut zero = None;
        let count = aliases
            .iter()
            .filter_map(|key| usage_integer(&value[key]))
            .filter(|count| *count >= 0)
            .find(|count| {
                if *count == 0 {
                    zero = Some(0);
                    false
                } else {
                    true
                }
            })
            .or(zero);
        if let Some(count) = count {
            out[target] = json!(count);
        }
    }
    if let Some(thought) = usage_integer(&value["reasoning_tokens"]).filter(|count| *count >= 0) {
        if !out["completion_tokens_details"].is_object() {
            out["completion_tokens_details"] = json!({});
        }
        if out["completion_tokens_details"]["reasoning_tokens"].is_null() {
            out["completion_tokens_details"]["reasoning_tokens"] = json!(thought);
        }
    }
    let read = [
        out.pointer("/prompt_tokens_details/cached_tokens"),
        out.pointer("/input_tokens_details/cached_tokens"),
        out.get("cached_tokens"),
        out.get("prompt_cache_hit_tokens"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_i64)
    .filter(|count| *count >= 0)
    .max();
    if let Some(read) = read {
        if !out["prompt_tokens_details"].is_object() {
            out["prompt_tokens_details"] = json!({});
        }
        out["prompt_tokens_details"]["cached_tokens"] = json!(read);
    }
    if let Some((prompt, completion)) = out["prompt_tokens"].as_i64().zip(out["completion_tokens"].as_i64()) {
        out["total_tokens"] = json!(out["total_tokens"].as_i64().unwrap_or(0).max(prompt.saturating_add(completion)));
    }
    let known = [
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cached_tokens",
        "prompt_cache_hit_tokens",
    ]
    .iter()
    .any(|key| out.get(*key).is_some())
        || out.pointer("/prompt_tokens_details/cached_tokens").is_some()
        || out.pointer("/input_tokens_details/cached_tokens").is_some()
        || out.pointer("/prompt_tokens_details/cache_write_tokens").is_some();
    if !known && out.as_object().is_some_and(|fields| !fields.is_empty()) {
        out["magpie_cache_unknown"] = json!(true);
    }
    if out.as_object().is_some_and(|fields| !fields.is_empty()) {
        Some(out)
    } else {
        None
    }
}

/// 有客户端会话标识时按账号隔离；没有时使用首条用户消息，工具回灌不另起会话。
fn session_id(body: &Value, session: &str, account: &str) -> Result<String, GatewayError> {
    use sha2::{Digest, Sha256};
    let first = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        })
        .and_then(|message| message.get("content"));
    let seed = if !session.trim().is_empty() {
        format!("session:{}", session.trim())
    } else if let Some(first) = first {
        format!("message:{first}")
    } else {
        return super::oauth::uuid_v4().map_err(GatewayError::new);
    };
    let digest = format!("{:x}", Sha256::digest(format!("trae:{account}:{seed}").as_bytes()));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &digest[..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    ))
}

/// 用一条凭据打一次上游并产出对客户端可见的结果（有状态路径的入口）。
pub(crate) async fn forward(
    ctx: &PluginCtx,
    req: proto::ConversationRequest,
    sink: &mut ConversationSink<'_>,
) -> Result<(), GatewayError> {
    forward_at(ctx, req, sink, AGENT_BASE_URL).await
}

/// 同上，但上游基址由调用方给（并发测试隔离用）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_at(
    ctx: &PluginCtx,
    req: proto::ConversationRequest,
    sink: &mut ConversationSink<'_>,
    _base: &str,
) -> Result<(), GatewayError> {
    let account_id = req.account.as_str();
    let body = &req.body;
    let stream = req.stream;
    let proxy = req.proxy.clone();
    let telemetry = std::sync::Arc::new(RequestTelemetry::new());
    if account_id.is_empty() {
        return Err(GatewayError::with_status(503, "没有可用的 Trae 账号：请在账号页添加并启用账号"));
    }
    let record = crate::store::record(ctx, PROVIDER_ID, account_id).await?;
    let account_proxy = super::adapter::account_proxy(&record)?;
    let effective = proxy.or(account_proxy);
    let mut credential = Credential::from_payload(&record).map_err(GatewayError::new)?;
    credential = super::adapter::renew_if_due(ctx, &record, &credential, effective.as_ref()).await?;
    if super::credentials::is_intl_variant(credential.variant()) {
        return Err(GatewayError::with_status(400, super::credentials::INTL_UNSUPPORTED));
    }
    let requested = body.get("model").and_then(Value::as_str).unwrap_or_default();
    let wire_model = if req.wire_model.trim().is_empty() { requested } else { req.wire_model.trim() };

    let outcome = models_refresh(&credential, effective.as_ref()).await;
    if let Some(reason) = outcome.message.as_deref() {
        logging::verbose("[Trae]", &format!("请求路由目录未刷新：{reason}"));
    }
    let mut routes = super::models::routes_for(&credential, wire_model);
    if routes.is_empty() {
        if outcome.message.is_none() {
            return Err(GatewayError::with_status(404, "Trae 当前账号的目录没有该模型，请重新获取模型或调整绑定"));
        }
        let config = super::payload::sanitize_model_name(wire_model);
        let config = if config.is_empty() { super::payload::DEFAULT_CONFIG_NAME } else { &config };
        routes.push(Route::fallback(config, super::payload::PRIMARY_FUNCTION));
    }
    let session = session_id(body, &req.session, account_id)?;
    let limit = Limit { ctx, account_id: account_id.to_string(), model: requested.to_string() };

    let mut prepared = Prepared::new(body.clone(), &session)?;

    let mut renewed = false;
    let mut last_error: Option<GatewayError> = None;
    for route in &routes {
        let result = run_v5_channel(
            ctx,
            account_id,
            &record,
            &mut credential,
            &mut renewed,
            route,
            &mut prepared,
            effective.as_ref(),
            requested,
            stream,
            &telemetry,
            sink,
            &limit,
        )
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(error) if error.status_code == 401 && !renewed => {
                let record = crate::store::record(ctx, PROVIDER_ID, account_id).await?;
                let current = Credential::from_payload(&record).map_err(GatewayError::new)?;
                credential = super::adapter::renew_forced(ctx, &record, &current, effective.as_ref()).await?;
                renewed = true;
                // 续期后用同一路由再试一次。
                let retry = run_v5_channel(
                    ctx, account_id, &record, &mut credential, &mut renewed, route, &mut prepared,
                    effective.as_ref(), requested, stream, &telemetry, sink, &limit,
                )
                .await;
                match retry {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        if super::errors::retry_route(error.status_code as u16, error.upstream_code, &error.message) {
                            last_error = Some(error);
                            continue;
                        }
                        return Err(final_error(error, &limit).await);
                    }
                }
            }
            Err(error) if super::errors::retry_route(error.status_code as u16, error.upstream_code, &error.message) => {
                logging::verbose(
                    "[Trae]",
                    &format!("通道 {} 不可用，尝试同模型下一条目录路由：{}", route.function, error.message),
                );
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(final_error(error, &limit).await),
        }
    }
    let error = last_error.unwrap_or_else(|| GatewayError::with_status(404, "Trae 没有可用的模型通道"));
    Err(final_error(error, &limit).await)
}

async fn models_refresh(
    credential: &Credential,
    proxy: Option<&ResolvedProxy>,
) -> proto::RefreshOutcome {
    super::models::refresh(credential, proxy, false).await
}

/// 发一次流式请求（**不设总超时**：长推理会被总超时截断，读空闲由 `V5Reader` 兜）。
async fn send(
    url: &str,
    headers: &[(String, String)],
    body: &str,
    proxy: Option<&ResolvedProxy>,
) -> Result<reqwest::Response, GatewayError> {
    let mut request = crate::http::stream_client(proxy, "direct").post(url).body(body.to_string());
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    request.send().await.map_err(|error| {
        GatewayError::with_status(502, format!("Trae 请求发不出去：{}", crate::http::describe_chain(&error)))
    })
}

/// 跑一条 v5 通道（含首帧门、图片上传、流式/非流式）。
#[allow(clippy::too_many_arguments)]
async fn run_v5_channel(
    _ctx: &PluginCtx,
    _account_id: &str,
    _record: &Value,
    credential: &mut Credential,
    _renewed: &mut bool,
    route: &Route,
    prepared: &mut Prepared,
    proxy: Option<&ResolvedProxy>,
    requested: &str,
    stream: bool,
    telemetry: &std::sync::Arc<RequestTelemetry>,
    sink: &mut ConversationSink<'_>,
    _limit: &Limit<'_>,
) -> Result<(), GatewayError> {
    // 设备形态：旧形态账号派生 15 位 + 64 位聊天设备标识，避免上游 4011。
    let (device_id, machine_id) = match v5_proto::chat_device_ids(credential) {
        Some((d, m)) => (d, m),
        None => (credential.device_id.trim().to_string(), credential.machine_id.trim().to_string()),
    };

    // 收集本轮待上传图片并上传。
    let uploaded_images = prepare_images(credential, &device_id, &machine_id, prepared, proxy).await?;

    let request = match v5_stream::build_v5_request(
        prepared,
        route,
        &uploaded_images,
        &device_id,
        credential.uid.trim(),
    )? {
        Some(req) => req,
        None => return Err(GatewayError::with_status(400, "Trae 当前模型无法承载本次请求（图片或消息为空）")),
    };
    let v5_stream::V5Request { body, user_message_id, offered, declared, continuation } = request;

    // 首包：密封 + POST。首帧出错前不回任何字节，交给上层换路由/换号。
    let plain = serde_json::to_vec(&body).map_err(|_| GatewayError::with_status(500, "Trae v5 请求体序列化失败"))?;
    let sealed = v5_proto::seal(&plain)?;
    let headers = v5_proto::chat_headers(
        credential.access_token.trim(),
        &device_id,
        &machine_id,
        &sealed,
    )?;
    let url = format!("{}{}", v5_proto::BILLING_BASE, v5_proto::AGENT_V5_PATH);
    let response = send(&url, &headers, &sealed.body, proxy).await?;
    let status = response.status().as_u16();
    let json_response = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"));
    if !(200..300).contains(&status) || json_response {
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let (code, detail) = super::errors::error_event_fields(&payload);
        let kind = match status {
            401 => ErrorKind::SessionDead,
            429 => ErrorKind::SoftRate,
            403 => ErrorKind::Client,
            _ if code != 0 => super::errors::stream_error_kind(code, &detail),
            _ => super::errors::classify(status, &text),
        };
        let head: String = (if detail.is_empty() { &text } else { &detail }).chars().take(240).collect();
        let mapped = if status == 403 { 403 } else { status_for(kind) };
        return Err(GatewayError::with_status(i32::from(mapped), format!("Trae 上游返回 {status}: {head}"))
            .with_optional_code((code != 0).then_some(code)));
    }

    let reader = v5_stream::V5Reader::from_response(response, stream_idle());
    let mut opener = V5Opener::new(
        credential.access_token.trim().to_string(),
        device_id,
        machine_id,
        proxy.cloned(),
        stream_idle(),
    );

    if stream {
        let mut adapter = StreamFrameSink { sink, started: false };
        let mut runner = V5Runner::new(&mut adapter, telemetry.clone(), requested, &user_message_id, declared, offered, continuation);
        match runner.run(reader, &mut opener).await {
            Ok(()) => Ok(()),
            // 已发出首帧（200 流头）后再报错：错误已由 `fail_and_close` 写进流内并补 [DONE]，
            // 不能当作「首帧前错误」返回给上层换路由（否则会重复 head、或已发首帧后二次报错）。
            Err(error) => {
                if runner.started {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    } else {
        let mut collector = CollectFrameSink { bytes: Vec::new(), done: false };
        {
            let mut runner = V5Runner::new(&mut collector, telemetry.clone(), requested, &user_message_id, declared, offered, continuation);
            runner.run(reader, &mut opener).await?;
        }
        let chunks = parse_sse_chunks(&collector.bytes);
        let completion = super::stream::aggregate_chunks(chunks.as_slice(), requested);
        let payload = serde_json::to_vec(&completion)
            .map_err(|error| GatewayError::with_status(500, format!("Trae 聚合结果序列化失败：{error}")))?;
        sink.head(proto::StreamHead {
            status: 200,
            headers: [("content-type".to_string(), "application/json".to_string())].into_iter().collect(),
            upstream: proto::UpstreamKind::Chat,
        })
        .await
        .map_err(|error| GatewayError::with_status(499, error))?;
        sink.send(&payload).await.map_err(|error| GatewayError::with_status(499, error))?;
        Ok(())
    }
}

/// 流式输出目标：直接写客户端 sink，首次数据前补发 200 流头。
struct StreamFrameSink<'a, 'b> {
    sink: &'a mut ConversationSink<'b>,
    started: bool,
}

impl v5_stream::FrameSink for StreamFrameSink<'_, '_> {
    fn head_ok(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + '_>> {
        Box::pin(async move {
            if !self.started {
                self.sink
                    .head(proto::StreamHead {
                        status: 200,
                        headers: [("content-type".to_string(), "text/event-stream".to_string())].into_iter().collect(),
                        upstream: proto::UpstreamKind::Chat,
                    })
                    .await
                    .map_err(|e| GatewayError::with_status(499, e))?;
                self.started = true;
            }
            Ok(())
        })
    }

    fn push<'x>(&'x mut self, bytes: &'x [u8]) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + 'x>> {
        Box::pin(async move {
            if !self.started {
                self.sink
                    .head(proto::StreamHead {
                        status: 200,
                        headers: [("content-type".to_string(), "text/event-stream".to_string())].into_iter().collect(),
                        upstream: proto::UpstreamKind::Chat,
                    })
                    .await
                    .map_err(|e| GatewayError::with_status(499, e))?;
                self.started = true;
            }
            self.sink.send(bytes).await.map_err(|e| GatewayError::with_status(499, e))
        })
    }
}

/// 非流式收集目标：把客户端可见 SSE 字节攒进内存，随后聚合成一个 completion。
struct CollectFrameSink {
    bytes: Vec<u8>,
    done: bool,
}

impl v5_stream::FrameSink for CollectFrameSink {
    fn head_ok(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + '_>> {
        self.done = true;
        Box::pin(async move { Ok(()) })
    }

    fn push<'x>(&'x mut self, bytes: &'x [u8]) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + 'x>> {
        self.bytes.extend_from_slice(bytes);
        Box::pin(async move { Ok(()) })
    }
}

/// 从客户端可见的 SSE 字节里解析出 OpenAI chunk 列表。
fn parse_sse_chunks(bytes: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(bytes);
    let mut chunks = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                if value.get("choices").is_some() {
                    chunks.push(value);
                }
            }
        }
    }
    chunks
}

/// 收集本轮待上传图片并上传（仅当前活跃轮次）。
async fn prepare_images(
    credential: &Credential,
    device_id: &str,
    machine_id: &str,
    prepared: &Prepared,
    proxy: Option<&ResolvedProxy>,
) -> Result<std::collections::HashMap<String, String>, GatewayError> {
    if !prepared.has_images() {
        return Ok(std::collections::HashMap::new());
    }
    let Some(flat) = super::v5_media::flatten_messages(prepared.messages(), true) else {
        return Ok(std::collections::HashMap::new());
    };
    if flat.has_unuploadable || flat.images.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    super::v5_media::upload_images(credential, device_id, machine_id, proxy, &flat.images).await
}
