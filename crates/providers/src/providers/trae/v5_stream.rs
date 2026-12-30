//! Trae CN Agent v5（`POST /api/agent/v5/generate`）请求构建、流式 SSE 桥接与多轮延续。
//!
//! 对齐 `wasm/trae/src/v5.rs`（`build_v5_request` / `v5_reasoning_level` /
//! `resolve_v5_model`）与 `v5_stream.rs`（`V5Runner` / `consume_round`）。
//!
//! 关键能力：
//! - 实时透传 `reasoning_delta` / `output_text_delta`（首帧发出后绝不重放）；
//! - 自动完成 `ToolSearch` 工具发现轮次、`DeferExecuteTool` 解包与裸名工具拒绝提醒续问；
//! - 纯推理无正文且无工具调用时同上下文续问（最多 3 次）；
//! - 仅收到 `progress_notice` 且 90 秒无有效进展时主动报错；
//! - 多处 `token_usage` 通过 `UsageAgg` 去重汇总，只在结束帧发给客户端。

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::telemetry::RequestTelemetry;

use super::catalog::Route;
use super::v5_proto::{self, Prepared};
use super::text_tools::{TextToolCall, TextToolParser};
use super::v5_tools::{
    self, declared_call, extract_search_names, map_v5_finish, merge_v5_args, resolve_declared,
    tool_rule_text, tool_search_text, OfferedTool, UsageAgg, V5SseDecoder,
};

/// 输出目标：流式直发客户端的适配器，或非流式收集到内存的收集器。
///
/// 方法返回装箱的 Send future：`async fn` in trait 默认产物不是 Send，
/// 而上层转发 future 需要 Send（会被 spawn），故显式装箱并加 `Send`。
pub(crate) trait FrameSink {
    fn head_ok(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + '_>>;
    fn push<'x>(&'x mut self, bytes: &'x [u8]) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GatewayError>> + Send + 'x>>;
}

const MAX_ROUNDS: usize = 10;
const MAX_THOUGHT_RETRIES: usize = 3;
const MAX_TOOL_REJECT_RETRIES: usize = 2;
const MAX_TEXT_SEARCH_ROUNDS: usize = 3;
const MAX_LOOP_RETRIES: usize = 2;
const MAX_TOOL_SLOTS: usize = 512;
const MAX_TOOL_BUFFER: usize = 4 * 1024 * 1024;
const MAX_REASONING_BUFFER: usize = 8 * 1024 * 1024;
const TOOL_KEEPALIVE_INTERVAL_MS: i64 = 5_000;
const STALL_TIMEOUT_MS: i64 = 90_000;

const THINK_ON_PROMPT: &str = "Your previous reply ended after reasoning only, before you wrote any answer or made any tool call. Do not start your reasoning over: keep it short and write the answer or make the tool call directly now.";
const LOOP_RETRY_PROMPT: &str = "Your previous reply was interrupted because its content started repeating. Continue the task now with new content; do not repeat earlier text or reasoning.";

fn err(status: i32, msg: impl Into<String>) -> GatewayError {
    GatewayError::with_status(status, msg.into())
}

fn transport(msg: String) -> GatewayError {
    err(502, msg)
}

// ─── 请求构建 ───────────────────────────────────────────────

pub(crate) fn resolve_v5_model(route: &Route) -> &str {
    let raw = route.config_name.trim();
    match raw {
        "Doubao_1_6" | "doubao-for-auto" => "Doubao-Seed-Code",
        other => other,
    }
}

/// 目录里的 Max 档路由：`-max` 合成路由带 `max_window`，
/// 兼容上游原生 `__max` 模型名与历史 `-solo-max` 后缀。
fn is_max_route(route: &Route) -> bool {
    route.max_window.is_some()
        || route
            .model_name
            .as_deref()
            .map(str::trim)
            .is_some_and(|name| name.ends_with("__max"))
        || route.config_name.trim().to_ascii_lowercase().ends_with("-max")
}

fn v5_reasoning_level(asked: Option<&str>, route: &Route) -> &'static str {
    let resolved = asked
        .and_then(|value| route.reasoning_effort(value))
        .or(asked)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match resolved.as_str() {
        "max" | "xhigh" | "extra_high" | "extra-high" => "extra_high",
        "low" | "light" | "minimal" => "light",
        _ => "high",
    }
}

/// v5 续轮所需的上下文快照（对齐 `V5ContinuationContext`）。
#[derive(Clone)]
pub(crate) struct V5ContinuationContext {
    turn: Value,
    turn_context: Value,
    options: Value,
    render_state: Value,
    biz_context: Value,
    compaction_capabilities: Value,
}

pub(crate) struct V5Request {
    pub body: Value,
    pub user_message_id: String,
    pub offered: Vec<OfferedTool>,
    pub declared: HashSet<String>,
    pub continuation: V5ContinuationContext,
}

/// 构造 `POST /api/agent/v5/generate` 明文请求体与续轮上下文。
pub(crate) fn build_v5_request(
    prepared: &Prepared,
    route: &Route,
    uploaded_images: &HashMap<String, String>,
    device_id: &str,
    uid: &str,
) -> Result<Option<V5Request>, GatewayError> {
    let cfg = resolve_v5_model(route);
    if cfg.is_empty() {
        return Ok(None);
    }
    let offered = v5_tools::offered_tools(prepared.tools(), prepared.tool_choice());
    let declared: HashSet<String> = prepared
        .tools()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.pointer("/function/name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect();

    let max_mode = is_max_route(route);
    let sees = true;
    let fitted = v5_tools::fit_v5(
        prepared.messages(),
        sees,
        uploaded_images,
        &offered,
        v5_proto::input_token_budget(max_mode),
        "[Earlier messages were omitted.]",
        "[The start of this message was omitted.]\n",
    );
    if fitted.has_unuploadable {
        return Ok(None);
    }
    let base_prompt = fitted.whole();
    if base_prompt.trim().is_empty() {
        return Ok(None);
    }
    let prompt = if offered.is_empty() {
        base_prompt
    } else {
        format!("{base_prompt}{}", tool_rule_text(&offered))
    };

    let mut body: Value = serde_json::from_str(v5_proto::template_json())
        .map_err(|_| err(500, "Trae v5 请求模板解析失败"))?;

    let umid = v5_proto::random_hex(12)?;
    let conv_id = v5_proto::uuid_v4()?.replace('-', "");
    let run_id = format!("arun_{}", v5_proto::random_hex(10)?);
    let turn = json!({
        "user_message_id": umid,
        "conversation_id": conv_id,
        "agent_run_id": run_id,
    });
    body["turn"] = turn.clone();

    let fn_name = route.function.trim();
    if let Some(agent) = body.pointer_mut("/run_context/agent").and_then(Value::as_object_mut) {
        agent.insert("model_name".to_string(), json!(cfg));
        agent.insert("config_name".to_string(), json!(cfg));
        agent.insert("mode_type".to_string(), json!(if max_mode { 2 } else { 0 }));
        if !fn_name.is_empty() {
            agent.insert("agent_type".to_string(), json!(fn_name));
            agent.insert("agent_id".to_string(), json!(fn_name));
            agent.insert("function".to_string(), json!(fn_name));
            agent.insert(
                "agent_name".to_string(),
                json!(if fn_name == "solo_agent" { "Agent" } else { fn_name }),
            );
        }
    }

    let effort_level = v5_reasoning_level(prepared.asked_effort(), route);
    body["options"]["reasoning_effort_level"] = json!(effort_level);

    let mut user_msgs = vec![json!({ "type": "text", "text_content": prompt })];
    for id in &fitted.image_ids {
        user_msgs.push(json!({ "type": "image", "image_id": id }));
    }
    body["input"]["user_message"]["messages"] = Value::Array(user_msgs);
    body["history_id_list"] = json!([]);

    let now_ms = v5_proto::now_ms();
    let (date, stamp) = v5_proto::beijing_day(now_ms);
    let unique_user_id = if device_id.trim().is_empty() { uid.trim() } else { device_id.trim() };
    if let Some(rc) = body
        .pointer_mut("/run_context/base_render_context/render_context")
        .and_then(Value::as_object_mut)
    {
        let mut vars: Value = rc
            .get("variables")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(v) = vars.as_object_mut() {
            v.insert("input".into(), json!(prompt));
            v.insert("raw_input".into(), json!(prompt));
            v.insert("date".into(), json!(date));
            v.insert("current_time".into(), json!(stamp));
            v.insert("unique_user_id".into(), json!(unique_user_id));
            v.insert("system_type".into(), json!("Windows"));
            v.insert("os_version".into(), json!("Windows 11 Pro"));
            v.insert("terminal_shell_type".into(), json!("powershell5"));
            v.insert(
                "external_memory_context".into(),
                json!(json!({
                    "schemaVersion": 1,
                    "requestId": umid,
                    "settingsRevision": 0,
                    "enabled": false,
                    "status": "disabled",
                    "text": ""
                })
                .to_string()),
            );
            if !fn_name.is_empty() {
                v.insert("agent_type".into(), json!(fn_name));
            }
        }
        rc.insert("variables".into(), json!(vars.to_string()));
    }

    if let Some(cap) = body.pointer_mut("/run_context/capabilities").and_then(Value::as_object_mut) {
        if !offered.is_empty() {
            let names: Vec<String> = offered.iter().map(|t| t.name.clone()).collect();
            let tools_json: Vec<Value> = offered
                .iter()
                .map(|t| {
                    let schema = match &t.parameters {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    json!({
                        "name": t.name,
                        "label": Value::Null,
                        "full_label": t.name,
                        "description": t.description,
                        "input_schema": schema,
                    })
                })
                .collect();
            cap.insert("available_tool_list".into(), json!(["ToolSearch", "DeferExecuteTool"]));
            cap.insert("mcp_tool_names".into(), json!({ "client": names }));
            cap.insert(
                "mcp_tools".into(),
                json!([{
                    "server_name": "client",
                    "server_label": Value::Null,
                    "description": Value::Null,
                    "defer_loading_server_name": "client",
                    "tools": tools_json,
                }]),
            );
        } else {
            cap.insert("available_tool_list".into(), json!([]));
            cap.insert("mcp_tool_names".into(), json!({}));
            cap.insert("mcp_tools".into(), json!([]));
        }
    }

    let continuation = V5ContinuationContext {
        turn,
        turn_context: body["turn_context"].clone(),
        options: body["options"].clone(),
        render_state: body["render_state"].clone(),
        biz_context: body["biz_context"].clone(),
        compaction_capabilities: body["compaction_capabilities"].clone(),
    };

    Ok(Some(V5Request {
        body,
        user_message_id: umid,
        offered,
        declared,
        continuation,
    }))
}

struct ToolDeltaSlot {
    id: String,
    name: String,
    pieces: Vec<String>,
}

struct RoundResult {
    finish: &'static str,
    usage: Option<Value>,
    tool_order: Vec<String>,
    tool_slots: HashMap<String, ToolDeltaSlot>,
    rejected_tools: Vec<String>,
    /// 从正文流中还原出的文本工具调用，见 `text_tools::TextToolParser`
    text_calls: Vec<TextToolCall>,
    /// 本轮是否有工具调用块在结束前被截断（未完整收尾）
    truncated_text_call: bool,
}

pub(crate) struct V5Runner<'a, S: FrameSink> {
    sink: &'a mut S,
    telemetry: std::sync::Arc<RequestTelemetry>,
    id: String,
    model: String,
    created: i64,
    declared: HashSet<String>,
    offered: Vec<OfferedTool>,
    continuation: V5ContinuationContext,
    pub started: bool,
    said_text: bool,
    reasoning_buf: String,
    reasoning_chars: usize,
    last_reasoning: String,
    last_keepalive: Option<i64>,
    context_id: String,
    history_ids: Vec<String>,
    usage_agg: UsageAgg,
    think_retries: usize,
    tool_reject_retries: usize,
    text_search_retries: usize,
    loop_retries: usize,
}

impl<'a, S: FrameSink> V5Runner<'a, S> {
    pub(crate) fn new(
        sink: &'a mut S,
        telemetry: std::sync::Arc<RequestTelemetry>,
        model: &str,
        _user_message_id: &str,
        declared: HashSet<String>,
        offered: Vec<OfferedTool>,
        continuation: V5ContinuationContext,
    ) -> Self {
        Self {
            sink,
            telemetry,
            id: format!("chatcmpl-{}", v5_proto::random_hex(16).unwrap_or_default()),
            model: model.to_string(),
            created: v5_proto::now_ms() / 1000,
            declared,
            offered,
            continuation,
            started: false,
            said_text: false,
            reasoning_buf: String::new(),
            reasoning_chars: 0,
            last_reasoning: String::new(),
            last_keepalive: None,
            context_id: String::new(),
            history_ids: Vec::new(),
            usage_agg: UsageAgg::default(),
            think_retries: 0,
            tool_reject_retries: 0,
            text_search_retries: 0,
            loop_retries: 0,
        }
    }

    async fn ensure_head(&mut self) -> Result<(), GatewayError> {
        if !self.started {
            self.sink.head_ok().await?;
            self.started = true;
        }
        Ok(())
    }

    async fn sink_send(&mut self, text: &str) -> Result<(), GatewayError> {
        self.sink.push(text.as_bytes()).await
    }

    async fn emit_frame(&mut self, delta: Value, finish: Option<&str>, usage: Option<Value>) -> Result<(), GatewayError> {
        let mut frame = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        if let Some(u) = usage {
            frame["usage"] = u;
        }
        self.ensure_head().await?;
        self.last_keepalive = None;
        let text = format!("data: {frame}\n\n");
        self.sink_send(&text).await
    }

    async fn keepalive(&mut self) -> Result<(), GatewayError> {
        if !self.started {
            self.ensure_head().await?;
            self.sink_send(": keepalive\n\n").await?;
            self.last_keepalive = Some(v5_proto::now_ms());
            return Ok(());
        }
        let now = v5_proto::now_ms();
        match self.last_keepalive {
            None => self.last_keepalive = Some(now),
            Some(last) if now.saturating_sub(last) >= TOOL_KEEPALIVE_INTERVAL_MS => {
                self.sink_send(": keepalive\n\n").await?;
                self.last_keepalive = Some(now);
            }
            Some(_) => {}
        }
        Ok(())
    }

    async fn fail_and_close(&mut self, error: GatewayError) -> GatewayError {
        if self.started {
            let frame = json!({
                "error": {
                    "message": error.message.clone(),
                    "type": "upstream_error",
                }
            });
            let _ = self.sink_send(&format!("data: {frame}\n\n")).await;
            let _ = self.sink_send("data: [DONE]\n\n").await;
        }
        error
    }

    fn dedup_reasoning(&mut self, incoming: &str) -> Result<String, GatewayError> {
        if incoming.is_empty() {
            self.last_reasoning.clear();
            return Ok(String::new());
        }
        if incoming.len() > MAX_REASONING_BUFFER {
            return Err(err(502, "Trae v5 思考流超过受控缓冲大小"));
        }
        let at_least = |s: &str, min: usize| s.len() >= min && s.chars().nth(min - 1).is_some();
        let duplicate = (incoming == self.last_reasoning && at_least(incoming, 8))
            || (self.reasoning_chars >= 16 && at_least(incoming, 16) && self.reasoning_buf.ends_with(incoming));
        self.last_reasoning.clear();
        self.last_reasoning.push_str(incoming);
        if duplicate {
            return Ok(String::new());
        }
        let delta = if self.reasoning_chars >= 16 {
            incoming.strip_prefix(self.reasoning_buf.as_str()).unwrap_or(incoming)
        } else {
            incoming
        };
        if self.reasoning_buf.len().saturating_add(delta.len()) > MAX_REASONING_BUFFER {
            return Err(err(502, "Trae v5 思考流超过受控缓冲大小"));
        }
        if self.reasoning_chars < 16 {
            self.reasoning_chars += delta.chars().take(16 - self.reasoning_chars).count();
        }
        self.reasoning_buf.push_str(delta);
        Ok(delta.to_string())
    }

    fn build_continuation_payload(&self, input: Value) -> Value {
        json!({
            "context_id": self.context_id,
            "history_id_list": self.history_ids,
            "input": input,
            "turn_context": self.continuation.turn_context,
            "options": self.continuation.options,
            "render_state": self.continuation.render_state,
            "turn": self.continuation.turn,
            "biz_context": self.continuation.biz_context,
            "compaction_capabilities": self.continuation.compaction_capabilities,
            "output_length_recovery_supported": true,
            "trustlayer_context": {},
        })
    }

    async fn consume_round(&mut self, reader: &mut V5Reader) -> Result<RoundResult, GatewayError> {
        let mut decoder = V5SseDecoder::default();
        let mut finish: Option<&'static str> = None;
        let mut status = "completed".to_string();
        let mut usage: Option<Value> = None;
        let mut tool_order: Vec<String> = Vec::new();
        let mut tool_slots: HashMap<String, ToolDeltaSlot> = HashMap::new();
        let mut tool_bytes: usize = 0;
        let mut rejected_tools: Vec<String> = Vec::new();
        let mut text_calls: Vec<TextToolCall> = Vec::new();
        let mut text_tools = if self.offered.is_empty() && self.declared.is_empty() {
            crate::logging::verbose("[Trae]", "v5 文本工具解析器未启用：declared 与 offered 均为空");
            TextToolParser::disabled()
        } else {
            let mut allowed = Vec::with_capacity(self.declared.len() + self.offered.len() + 2);
            allowed.push("ToolSearch".to_string());
            allowed.push("DeferExecuteTool".to_string());
            for name in &self.declared {
                allowed.push(name.clone());
            }
            for tool in &self.offered {
                allowed.push(tool.name.clone());
            }
            TextToolParser::new(allowed)
        };
        let mut last_progress = v5_proto::now_ms();

        // 用局部状态处理单帧，避免在闭包里过度借用 self。
        while finish.is_none() {
            let chunk = reader.next_chunk().await?;
            let frames = match chunk {
                Some(bytes) => decoder.push(&bytes)?,
                None => {
                    let frames = decoder.finish()?;
                    for (raw_event, raw_data) in frames {
                        self.process_frame(
                            &raw_event,
                            &raw_data,
                            &mut finish,
                            &mut status,
                            &mut usage,
                            &mut tool_order,
                            &mut tool_slots,
                            &mut tool_bytes,
                            &mut rejected_tools,
                            &mut text_tools,
                            &mut text_calls,
                            &mut last_progress,
                        )
                        .await?;
                    }
                    break;
                }
            };
            for (raw_event, raw_data) in frames {
                self.process_frame(
                    &raw_event,
                    &raw_data,
                    &mut finish,
                    &mut status,
                    &mut usage,
                    &mut tool_order,
                    &mut tool_slots,
                    &mut tool_bytes,
                    &mut rejected_tools,
                    &mut text_tools,
                    &mut text_calls,
                    &mut last_progress,
                )
                .await?;
                if finish.is_some() {
                    break;
                }
            }
        }

        let Some(finish) = finish else {
            if !status.is_empty() && !status.eq_ignore_ascii_case("completed") {
                let safe_status: String = status
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(*c, '_' | '-'))
                    .take(32)
                    .collect();
                let msg = if safe_status.is_empty() {
                    "Trae v5 任务未正常完成".to_string()
                } else {
                    format!("Trae v5 任务未正常完成（状态 {safe_status}）")
                };
                return Err(err(502, msg).with_code("trae_v5_incomplete"));
            }
            return Err(err(502, "Trae v5 流在任务完成前中断，回答可能不完整").with_code("trae_missing_terminal"));
        };

        // 收尾：把解析器缓冲里剩余的正文补发，并收集最后的调用与截断标记
        let tail = text_tools.finish()?;
        if !tail.text.is_empty() {
            if !tail.text.trim().is_empty() {
                self.said_text = true;
            }
            self.emit_frame(json!({ "content": tail.text }), None, None).await?;
        }
        text_calls.extend(tail.calls);
        let truncated_text_call = text_tools.had_truncated_call();

        Ok(RoundResult {
            finish,
            usage,
            tool_order,
            tool_slots,
            rejected_tools,
            text_calls,
            truncated_text_call,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_frame(
        &mut self,
        raw_event: &str,
        raw_data: &str,
        finish: &mut Option<&'static str>,
        status: &mut String,
        usage: &mut Option<Value>,
        tool_order: &mut Vec<String>,
        tool_slots: &mut HashMap<String, ToolDeltaSlot>,
        tool_bytes: &mut usize,
        rejected_tools: &mut Vec<String>,
        text_tools: &mut TextToolParser,
        text_calls: &mut Vec<TextToolCall>,
        last_progress: &mut i64,
    ) -> Result<(), GatewayError> {
        let data_trimmed = raw_data.trim();
        if data_trimmed.is_empty() || data_trimmed == "[DONE]" {
            return Ok(());
        }
        let parsed: Value = match serde_json::from_str(data_trimmed) {
            Ok(v) => v,
            Err(_) if raw_event.eq_ignore_ascii_case("error") => {
                return Err(upstream_error(200, &json!({ "message": data_trimmed })));
            }
            Err(_) => return Ok(()),
        };
        let ev = if !raw_event.is_empty() {
            raw_event.to_ascii_lowercase()
        } else {
            parsed
                .get("event")
                .or_else(|| parsed.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        let now = v5_proto::now_ms();
        if matches!(
            ev.as_str(),
            "output_text_delta" | "reasoning_delta" | "tool_call_delta" | "request_completion" | "error" | "token_usage"
        ) {
            *last_progress = now;
        } else if now.saturating_sub(*last_progress) > STALL_TIMEOUT_MS {
            return Err(upstream_error(400, &json!({ "providerCode": "trae_v5_stall" })));
        }

        match ev.as_str() {
            "error" => return Err(upstream_error(200, &parsed)),
            "context_config" => {
                if self.context_id.is_empty() {
                    if let Some(cid) = parsed
                        .get("context_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.context_id = cid.to_string();
                    }
                }
            }
            "history" => {
                if let Some(hid) = parsed
                    .pointer("/history/history_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !self.history_ids.iter().any(|existing| existing == hid) {
                        self.history_ids.push(hid.to_string());
                    }
                }
                let src = parsed
                    .pointer("/history/source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !src.is_empty() {
                    let hist_msg = match parsed.pointer("/history/messages") {
                        Some(Value::String(s)) => s.to_ascii_lowercase(),
                        Some(v) if !v.is_null() => v.to_string().to_ascii_lowercase(),
                        _ => String::new(),
                    };
                    if hist_msg.contains("not available in given tool list")
                        && !rejected_tools.iter().any(|existing| existing == src)
                    {
                        rejected_tools.push(src.to_string());
                    }
                }
            }
            "reasoning_delta" => {
                if let Some(delta) = parsed.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    let piece = self.dedup_reasoning(delta)?;
                    if !piece.is_empty() {
                        self.emit_frame(json!({ "reasoning_content": piece }), None, None).await?;
                    }
                }
            }
            "output_text_delta" => {
                if let Some(delta) = parsed.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    // 正文可能混入以 DSML/XML 文本形式漏出的工具调用，统一交给
                    // 状态机截留还原：普通正文实时下发，调用块被吸收，半截标记暂存
                    let out = text_tools.push(delta)?;
                    if !out.text.is_empty() {
                        // 仍按正文下发但疑似工具调用文本：记录下来供排查解析器漏识别
                        if out.text.contains("ToolSearch") || out.text.contains("DeferExecuteTool") {
                            crate::logging::verbose(
                                "[Trae]",
                                &format!("v5 正文疑似工具调用未被截留：{:?}", out.text),
                            );
                        }
                        if !out.text.trim().is_empty() {
                            self.said_text = true;
                        }
                        self.emit_frame(json!({ "content": out.text }), None, None).await?;
                    }
                    if !out.calls.is_empty() {
                        text_calls.extend(out.calls);
                        self.keepalive().await?;
                    } else if out.holding_call {
                        self.keepalive().await?;
                    }
                }
            }
            "tool_call_delta" => {
                let id = v5_proto::text(&parsed, &["tool_call_id", "id"]);
                let idx_fallback = parsed
                    .get("index")
                    .and_then(v5_proto::integer)
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let name = v5_proto::text(&parsed, &["tool_name", "name"]);
                let key = if !id.is_empty() {
                    id.clone()
                } else if !idx_fallback.is_empty() {
                    idx_fallback
                } else if !name.is_empty() {
                    format!("name:{name}")
                } else {
                    return Ok(());
                };
                if !tool_slots.contains_key(&key) {
                    if tool_slots.len() >= MAX_TOOL_SLOTS {
                        return Err(err(502, "Trae v5 工具调用数量超过限制"));
                    }
                    tool_order.push(key.clone());
                    tool_slots.insert(key.clone(), ToolDeltaSlot { id: id.clone(), name: name.clone(), pieces: Vec::new() });
                }
                if let Some(slot) = tool_slots.get_mut(&key) {
                    if !name.is_empty() {
                        slot.name = name;
                    }
                    if !id.is_empty() && slot.id.is_empty() {
                        slot.id = id;
                    }
                    if let Some(delta) = parsed.get("arguments_delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        *tool_bytes = tool_bytes.saturating_add(delta.len());
                        if *tool_bytes > MAX_TOOL_BUFFER {
                            return Err(err(502, "Trae v5 工具参数超过受控缓冲大小"));
                        }
                        slot.pieces.push(delta.to_string());
                    }
                }
                self.keepalive().await?;
            }
            "token_usage" => *usage = Some(parsed),
            "request_completion" => {
                if let Some(st) = parsed.get("status").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    *status = st.to_string();
                }
                let raw_finish = v5_proto::text(&parsed, &["finish_reason", "stop_reason"]);
                if !raw_finish.is_empty() {
                    *finish = Some(map_v5_finish(&raw_finish));
                } else if status.eq_ignore_ascii_case("completed") {
                    *finish = Some("stop");
                }
                return Ok(());
            }
            _ => {}
        }
        Ok(())
    }

    /// 跑完一轮或多轮工具发现，把结果推给客户端。
    pub(crate) async fn run(
        &mut self,
        mut reader: V5Reader,
        opener: &mut V5Opener,
    ) -> Result<(), GatewayError> {
        for _round in 0..MAX_ROUNDS {
            let round = match self.consume_round(&mut reader).await {
                Ok(r) => r,
                Err(e) => {
                    // 上游对模型输出重复内容会报 content loop detected：追加一段短续问再试
                    if e.message.to_ascii_lowercase().contains("content loop detected")
                        && self.loop_retries < MAX_LOOP_RETRIES
                        && !self.context_id.is_empty()
                    {
                        if let Some(next) = self.continue_with_user_text(opener, LOOP_RETRY_PROMPT).await? {
                            self.loop_retries += 1;
                            crate::logging::verbose("[Trae]", "上游报 content loop detected，已追加用户文本续轮重试");
                            reader = next;
                            continue;
                        }
                    }
                    return Err(self.fail_and_close(e).await);
                }
            };
            if let Some(usage) = round.usage.clone() {
                self.usage_agg.add_round(&usage);
            }
            if round.finish == "content_filter" {
                let e = upstream_error(403, &json!({ "providerCode": "trae_content_blocked" }));
                return Err(self.fail_and_close(e).await);
            }

            let native_parsed: Vec<(String, String, Value)> = round
                .tool_order
                .iter()
                .filter_map(|key| round.tool_slots.get(key))
                .filter(|slot| !slot.name.is_empty())
                .map(|slot| (slot.id.clone(), slot.name.clone(), merge_v5_args(&slot.pieces)))
                .collect();
            let text_parsed: Vec<(String, String, Value)> = round
                .text_calls
                .into_iter()
                .filter(|call| !call.name.is_empty())
                .map(|call| (String::new(), call.name, call.arguments))
                .collect();

            let is_real = |name: &str| {
                name == "DeferExecuteTool"
                    || (name != "ToolSearch"
                        && (self.declared.contains(name)
                            || self.offered.iter().any(|t| t.name.eq_ignore_ascii_case(name))
                            || resolve_declared(&self.offered, name, false).is_some()))
            };
            // 结构化通道优先，正文文本恢复的调用仅在结构化通道为空时补位
            let mut real: Vec<&(String, String, Value)> =
                native_parsed.iter().filter(|(_, name, _)| is_real(name)).collect();
            if real.is_empty() {
                real.extend(text_parsed.iter().filter(|(_, name, _)| is_real(name)));
            }
            let native_searches: Vec<&(String, String, Value)> = native_parsed
                .iter()
                .filter(|(_, name, _)| name == "ToolSearch")
                .collect();
            let text_searches: Vec<&(String, String, Value)> = text_parsed
                .iter()
                .filter(|(_, name, _)| name == "ToolSearch")
                .collect();
            if !text_parsed.is_empty() || !native_parsed.is_empty() {
                crate::logging::verbose(
                    "[Trae]",
                    &format!(
                        "v5 本轮调用采样：text_calls={:?} native={} text_searches={} declared={} offered={} finish={}",
                        text_parsed.iter().map(|(_, n, _)| n.as_str()).collect::<Vec<_>>(),
                        native_parsed.len(),
                        text_searches.len(),
                        self.declared.len(),
                        self.offered.len(),
                        round.finish
                    ),
                );
            }

            if round.finish == "tool_calls" && !native_searches.is_empty() && real.is_empty() {
                if self.context_id.is_empty() {
                    let e = err(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续");
                    return Err(self.fail_and_close(e).await);
                }
                let mut results = Vec::with_capacity(native_searches.len());
                for (cid, _, args) in native_searches {
                    let names = extract_search_names(args);
                    let call_id = if cid.is_empty() {
                        format!("call_{}", v5_proto::random_hex(8).unwrap_or_default())
                    } else {
                        cid.clone()
                    };
                    results.push(json!({
                        "tool_call_id": call_id,
                        "tool_name": "ToolSearch",
                        "status": "success",
                        "content": tool_search_text(&names, &self.offered),
                        "is_truncated": false,
                    }));
                }
                let payload = self.build_continuation_payload(json!({
                    "tool_results": {
                        "results": results,
                        "materials": { "goal": { "reason": 4 }, "session_initial_items": Value::Null }
                    }
                }));
                reader = match opener.open(&payload).await {
                    Ok(next) => next,
                    Err(e) => return Err(self.fail_and_close(e).await),
                };
                continue;
            }

            // 模型把 ToolSearch 以 DSML/XML 文本形式漏进正文流：服务端历史里没有对应
            // tool_call_id，必须用同一会话上下文的用户续问消息把工具定义直接喂回模型
            if !text_searches.is_empty() && real.is_empty() {
                if self.text_search_retries >= MAX_TEXT_SEARCH_ROUNDS {
                    let e = err(502, "Trae v5 文本工具发现轮次超出上限");
                    return Err(self.fail_and_close(e).await);
                }
                let mut requested_names = Vec::new();
                for (_, _, args) in text_searches {
                    for name in extract_search_names(args) {
                        if !requested_names.iter().any(|existing| existing == &name) {
                            requested_names.push(name);
                        }
                    }
                }
                let schemas = tool_search_text(&requested_names, &self.offered);
                let follow_up = format!(
                    "[ToolSearch result]\n{schemas}\n\n\
The requested tool definitions are provided above. Now invoke the required tool directly with DeferExecuteTool({{\"toolName\":\"<ToolName>\",\"params\":{{<arguments of the tool>}}}}). Do not call ToolSearch again for these tools, and do not output raw DSML or XML markup as plain text."
                );
                if self.context_id.is_empty() {
                    let e = err(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续");
                    return Err(self.fail_and_close(e).await);
                }
                match self.continue_with_user_text(opener, &follow_up).await? {
                    Some(next) => {
                        self.text_search_retries += 1;
                        reader = next;
                        continue;
                    }
                    None => {
                        let e = err(502, "Trae v5 文本工具发现续轮失败");
                        return Err(self.fail_and_close(e).await);
                    }
                }
            }

            if round.finish == "tool_calls" && !native_parsed.is_empty() && real.is_empty() {
                let e = err(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                return Err(self.fail_and_close(e).await);
            }

            // 正文文本里调用了未声明工具：先提醒一次改走 DeferExecuteTool，仍不改正则中止
            if real.is_empty() && !text_parsed.is_empty() {
                let undeclared: Vec<String> = text_parsed
                    .iter()
                    .map(|(_, name, _)| name.clone())
                    .filter(|name| name != "ToolSearch" && !is_real(name))
                    .take(3)
                    .collect();
                if !undeclared.is_empty() {
                    if self.tool_reject_retries < MAX_TOOL_REJECT_RETRIES {
                        let reminder = format!(
                            "Your previous turn tried to invoke undeclared tool(s) {} via text markup. Only tools declared in this session are available, and every call must go through ToolSearch and DeferExecuteTool rather than raw DSML/XML text.",
                            undeclared.join(", ")
                        );
                        if let Some(next) = self.continue_with_user_text(opener, &reminder).await? {
                            self.tool_reject_retries += 1;
                            reader = next;
                            continue;
                        }
                    }
                    let e = err(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                    return Err(self.fail_and_close(e).await);
                }
            }

            // 正文工具调用在完成前被截断：不提交不完整调用，直接报错由上层处理
            if real.is_empty() && round.truncated_text_call {
                let e = err(502, "Trae v5 工具调用在完成前被截断，未提交不完整调用");
                return Err(self.fail_and_close(e).await);
            }

            if real.is_empty()
                && (!round.rejected_tools.is_empty() || round.finish == "tool_calls")
                && self.tool_reject_retries < MAX_TOOL_REJECT_RETRIES
            {
                let reminder = if let Some(first) = round.rejected_tools.first() {
                    let listed: String = round.rejected_tools.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                    format!(
                        "Your previous turn called the tool {listed} directly by its bare name and the call was refused. Every tool call in this session goes through ToolSearch first and then DeferExecuteTool. Make the call now in exactly that form: ToolSearch({{\"tool_names\":[\"{first}\"]}}) and then DeferExecuteTool({{\"toolName\":\"{first}\",\"params\":{{<arguments of the tool>}}}})."
                    )
                } else {
                    "Your previous turn ended as a tool call turn without a tool call being made. Every tool call in this session goes through ToolSearch first and then DeferExecuteTool. If the task needs a tool, make the call now in exactly that form: ToolSearch({\"tool_names\":[\"<ToolName>\"]}) and then DeferExecuteTool({\"toolName\":\"<ToolName>\",\"params\":{<arguments of the tool>}}).".to_string()
                };
                if let Some(next) = self.continue_with_user_text(opener, &reminder).await? {
                    self.tool_reject_retries += 1;
                    reader = next;
                    continue;
                }
            }

            if real.is_empty()
                && !self.said_text
                && round.finish != "tool_calls"
                && self.think_retries < MAX_THOUGHT_RETRIES
            {
                if let Some(next) = self.continue_with_user_text(opener, THINK_ON_PROMPT).await? {
                    self.think_retries += 1;
                    reader = next;
                    continue;
                }
            }

            let mut out_calls = Vec::new();
            for (cid, name, args) in real {
                if let Some((final_name, final_args_str)) = self.emit_params(name, args.clone()) {
                    let call_id = if cid.is_empty() {
                        format!("call_{}", v5_proto::random_hex(8).unwrap_or_default())
                    } else {
                        cid.clone()
                    };
                    out_calls.push((call_id, final_name, final_args_str));
                }
            }

            if out_calls.is_empty() && !self.said_text {
                let e = err(502, "Trae v5 任务结束前没有返回有效回答");
                return Err(self.fail_and_close(e).await);
            }

            let final_usage = self.usage_agg.to_usage_value();
            if let Some(usage) = final_usage.as_ref() {
                self.telemetry.report_usage(usage);
            }
            return self.finish_stream(out_calls, final_usage, round.finish).await;
        }

        let e = err(502, "Trae v5 工具发现轮次超出上限");
        Err(self.fail_and_close(e).await)
    }

    /// 解包并规范化一个工具调用（DeferExecuteTool 解出真实工具与参数）。
    ///
    /// 返回 (最终工具名, 参数 JSON 字符串)，参数为空串或名称为 DeferExecuteTool
    /// 本身时返回 None（不产生调用）。
    fn emit_params(&self, name: &str, args: Value) -> Option<(String, String)> {
        let (unwrapped_name, unwrapped_args) = if name == "DeferExecuteTool" {
            let map = args.as_object();
            let tn = map
                .and_then(|m| {
                    m.get("toolName").or_else(|| m.get("tool_name")).or_else(|| m.get("name")).and_then(Value::as_str)
                })
                .unwrap_or("")
                .trim();
            let raw_params = map.and_then(|m| {
                m.get("params").or_else(|| m.get("arguments")).or_else(|| m.get("input")).or_else(|| m.get("args"))
            });
            let params = match raw_params {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "input": s })),
                Some(Value::Object(obj)) => Value::Object(obj.clone()),
                _ => json!({}),
            };
            let resolved = resolve_declared(&self.offered, tn, false)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| tn.to_string());
            (resolved, params)
        } else {
            let resolved = resolve_declared(&self.offered, name, false)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| name.to_string());
            let params = if args.is_object() { args.clone() } else { json!({}) };
            (resolved, params)
        };
        let (final_name, final_args) = declared_call(unwrapped_name, unwrapped_args, &self.declared, &self.offered);
        (!final_name.is_empty() && final_name != "DeferExecuteTool")
            .then(|| (final_name, final_args.to_string()))
    }

    /// 以本轮最终工具调用收尾：发出 tool_calls 帧、收尾帧与 [DONE]。
    ///
    /// 有工具调用且非 length 截断时 finish_reason 记为 tool_calls，否则沿用
    /// 本轮 finish_reason。
    async fn finish_stream(
        &mut self,
        out_calls: Vec<(String, String, String)>,
        usage: Option<Value>,
        base_finish: &str,
    ) -> Result<(), GatewayError> {
        if !out_calls.is_empty() {
            let calls_json: Vec<Value> = out_calls
                .iter()
                .enumerate()
                .map(|(idx, (id, name, args))| {
                    json!({
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": args },
                    })
                })
                .collect();
            self.emit_frame(json!({ "tool_calls": calls_json }), None, None).await?;
        }
        let final_reason = if !out_calls.is_empty() && base_finish != "length" {
            "tool_calls"
        } else {
            base_finish
        };
        self.emit_frame(json!({}), Some(final_reason), usage).await?;
        self.sink_send("data: [DONE]\n\n").await
    }

    async fn continue_with_user_text(&mut self, opener: &mut V5Opener, text: &str) -> Result<Option<V5Reader>, GatewayError> {
        if self.context_id.is_empty() {
            return Ok(None);
        }
        let payload = self.build_continuation_payload(json!({
            "user_message": { "messages": [{ "type": "text", "text_content": text }] }
        }));
        match opener.open(&payload).await {
            Ok(reader) => Ok(Some(reader)),
            Err(e) if e.code.as_deref() == Some("aborted") => Err(e),
            Err(_) => Ok(None),
        }
    }
}

fn upstream_error(status: u16, body: &Value) -> GatewayError {
    let (code, detail) = super::errors::error_event_fields(body);
    let head: String = (if detail.is_empty() { body.to_string() } else { detail })
        .chars()
        .take(240)
        .collect();
    let kind = super::errors::stream_error_kind(code, &head);
    let status = if status == 403 { 403 } else { super::forward::status_for(kind) };
    GatewayError::with_status(i32::from(status), format!("Trae 上游返回 {status}: {head}"))
        .with_optional_code((code != 0).then_some(code))
}

// ─── 流读取与续轮 opener ────────────────────────────────────

pub(crate) struct V5Reader {
    inner: futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>,
}

impl V5Reader {
    pub(crate) fn from_response(response: reqwest::Response, idle: std::time::Duration) -> Self {
        let source = futures::StreamExt::map(response.bytes_stream(), |item| {
            item.map_err(|e| std::io::Error::other(crate::http::describe_chain(&e)))
        });
        let guarded = crate::stall::idle_guard(Box::pin(source), idle);
        Self { inner: guarded }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GatewayError> {
        use futures::StreamExt;
        match self.inner.next().await {
            Some(Ok(bytes)) => Ok(Some(bytes.to_vec())),
            Some(Err(e)) => Err(transport(format!("Trae v5 上游流中断: {e}"))),
            None => Ok(None),
        }
    }
}

/// 续轮 opener：持有加密所需的账号 token 与设备标识。
pub(crate) struct V5Opener {
    access_token: String,
    device_id: String,
    machine_id: String,
    proxy: Option<agent2api_provider_protocol::WireProxy>,
    idle: std::time::Duration,
}

impl V5Opener {
    pub(crate) fn new(
        access_token: String,
        device_id: String,
        machine_id: String,
        proxy: Option<agent2api_provider_protocol::WireProxy>,
        idle: std::time::Duration,
    ) -> Self {
        Self { access_token, device_id, machine_id, proxy, idle }
    }

    pub(crate) async fn open(&mut self, payload: &Value) -> Result<V5Reader, GatewayError> {
        let plain = serde_json::to_vec(payload).map_err(|_| err(500, "Trae v5 续轮请求体序列化失败"))?;
        let sealed = v5_proto::seal(&plain)?;
        let headers = v5_proto::chat_headers(&self.access_token, &self.device_id, &self.machine_id, &sealed)?;
        let url = format!("{}{}", v5_proto::BILLING_BASE, v5_proto::AGENT_V5_PATH);
        let client = crate::http::stream_client(self.proxy.as_ref(), "direct");
        let mut builder = client.post(&url).body(sealed.body);
        for (k, v) in &headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let response = builder
            .send()
            .await
            .map_err(|e| transport(format!("Trae v5 续轮请求发不出去：{}", crate::http::describe_chain(&e))))?;
        let status = response.status().as_u16();
        let json_response = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("application/json"));
        if !(200..300).contains(&status) || json_response {
            let text = response.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(upstream_error(status, &body));
        }
        Ok(V5Reader::from_response(response, self.idle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_routes_get_max_mode_and_larger_budget() {
        let mut max_route = Route::fallback("deepseek-v4.1-flash-1214", "solo_agent");
        max_route.max_window = Some(1_000_000);
        assert!(is_max_route(&max_route));
        assert_eq!(v5_proto::input_token_budget(is_max_route(&max_route)), 180_000);

        let normal = Route::fallback("deepseek-v4.1-flash-1214", "chat_v3");
        assert!(!is_max_route(&normal));
        assert_eq!(v5_proto::input_token_budget(is_max_route(&normal)), 70_000);

        let legacy_name = Route {
            model_name: Some("glm-5.3-flash__max".to_string()),
            ..Route::fallback("glm-5.3-flash", "solo_agent")
        };
        assert!(is_max_route(&legacy_name));
    }

    /// 模拟上游真实 SSE 帧：output_text_delta 的 delta 是裸 ToolSearch{...}
    /// 验证解码器 + 文本解析器整条链路能把这个调用截留出来
    #[test]
    fn output_text_delta_with_bare_toolsearch_is_captured() {
        let line = format!(
            "event: output_text_delta\ndata: {{\"delta\":{}}}\n\n",
            serde_json::to_string("ToolSearch{\"tool_names\": [\"Edit\", \"Write\", \"show_diff\", \"MultiEdit\"]}").unwrap()
        );
        let mut dec = V5SseDecoder::default();
        let frames = dec.push(line.as_bytes()).expect("frame");
        let mut parser = TextToolParser::new([
            "ToolSearch",
            "DeferExecuteTool",
            "Edit",
            "Write",
            "show_diff",
            "MultiEdit",
        ]);
        let mut calls = Vec::new();
        for (ev, data) in &frames {
            assert_eq!(ev, "output_text_delta");
            let v: Value = serde_json::from_str(data).unwrap();
            if let Some(d) = v.get("delta").and_then(Value::as_str) {
                let out = parser.push(d).unwrap();
                assert!(out.text.is_empty(), "正文不应泄漏: {:?}", out.text);
                calls.extend(out.calls);
            }
        }
        let tail = parser.finish().unwrap();
        calls.extend(tail.calls);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "ToolSearch");
    }
}
