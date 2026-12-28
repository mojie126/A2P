//! Trae CN v5 流式辅助：SSE 帧解码、工具名解析、`ToolSearch` 文本构造、
//! 嵌套参数分片深合并、多步用量累计，以及明文提示词与预算裁剪。
//!
//! 对齐 `wasm/trae/src/v5_tools.rs` 与 `v5.rs` 的 `fit_v5` / `plain_prompt` /
//! `estimate_tokens` / `tail_within_budget` 等。

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::errors::GatewayError;

use super::v5_media;
use super::v5_proto;

const MAX_EVENT_BYTES: usize = 1024 * 1024;

fn http_err(status: i32, msg: impl Into<String>) -> GatewayError {
    GatewayError::with_status(status, msg.into())
}

// ─── SSE 帧解码 ─────────────────────────────────────────────

#[derive(Default)]
pub(crate) struct V5SseDecoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl V5SseDecoder {
    fn end_line(&mut self, out: &mut Vec<(String, String)>) -> Result<(), GatewayError> {
        let bytes = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&bytes)
            .map_err(|_| http_err(502, "Trae v5 SSE 不是有效 UTF-8"))?;
        if line.is_empty() {
            if !self.event.is_empty() || !self.data.is_empty() {
                out.push((std::mem::take(&mut self.event), std::mem::take(&mut self.data)));
            }
            self.bytes = 0;
        } else if let Some(ev) = line.strip_prefix("event:") {
            self.event = ev.trim().to_string();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        Ok(())
    }

    pub(crate) fn push(&mut self, input: &[u8]) -> Result<Vec<(String, String)>, GatewayError> {
        let mut frames = Vec::new();
        for &byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            self.bytes = self.bytes.saturating_add(1);
            if self.bytes > MAX_EVENT_BYTES {
                return Err(http_err(502, "Trae v5 单个流式事件超过大小限制"));
            }
            if matches!(byte, b'\r' | b'\n') {
                self.end_line(&mut frames)?;
                self.skip_lf = byte == b'\r';
            } else {
                self.line.push(byte);
            }
        }
        Ok(frames)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<(String, String)>, GatewayError> {
        let mut frames = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut frames)?;
        }
        self.end_line(&mut frames)?;
        Ok(frames)
    }
}

// ─── 工具名解析 ─────────────────────────────────────────────

fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) struct OfferedTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub(crate) fn resolve_declared<'a>(
    offered: &'a [OfferedTool],
    raw: &str,
    loose: bool,
) -> Option<&'a OfferedTool> {
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }
    if let Some(exact) = offered.iter().find(|t| t.name == key) {
        return Some(exact);
    }
    if let Some(ci) = offered.iter().find(|t| t.name.eq_ignore_ascii_case(key)) {
        return Some(ci);
    }
    let normalized = norm_name(key);
    if !normalized.is_empty() {
        if let Some(hit) = offered.iter().find(|t| norm_name(&t.name) == normalized) {
            return Some(hit);
        }
        if loose && normalized.len() >= 2 {
            let near: Vec<&OfferedTool> = offered
                .iter()
                .filter(|t| {
                    let tn = norm_name(&t.name);
                    tn.contains(&normalized) || normalized.contains(&tn)
                })
                .collect();
            if near.len() == 1 {
                return Some(near[0]);
            }
        }
    }
    None
}

pub(crate) fn tool_search_text(names: &[String], offered: &[OfferedTool]) -> String {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for raw in names {
        let Some(tool) = resolve_declared(offered, raw, true) else {
            continue;
        };
        if !seen.insert(tool.name.clone()) {
            continue;
        }
        let schema = match &tool.parameters {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
        };
        items.push(format!(
            "## {}\n{}\n\nParameters:\n```json\n{}\n```",
            tool.name, tool.description, schema
        ));
    }
    if items.is_empty() {
        for tool in offered.iter().take(40) {
            let schema = match &tool.parameters {
                Value::String(s) => s.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
            };
            items.push(format!(
                "## {}\n{}\n\nParameters:\n```json\n{}\n```",
                tool.name, tool.description, schema
            ));
        }
    }
    if items.is_empty() {
        return "No tools are available to this client.".into();
    }
    format!(
        "Found {} tool(s). Use DeferExecuteTool to invoke them.\n\n{}",
        items.len(),
        items.join("\n\n")
    )
}

pub(crate) fn extract_search_names(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["tool_names", "names"] {
        if let Some(arr) = args.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(s.to_string());
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    for key in ["tool_name", "query"] {
        if let Some(s) = args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(s.to_string());
            break;
        }
    }
    out
}

fn merge_v5_value(dst: &mut serde_json::Map<String, Value>, src: serde_json::Map<String, Value>) {
    for (k, v) in src {
        match v {
            Value::String(s) => match dst.get_mut(&k) {
                Some(Value::String(cur)) if !cur.is_empty() => {
                    if s.starts_with(cur.as_str()) {
                        *cur = s;
                    } else {
                        cur.push_str(&s);
                    }
                }
                _ => {
                    dst.insert(k, Value::String(s));
                }
            },
            Value::Object(src_obj) => {
                let entry = dst.entry(k).or_insert_with(|| Value::Object(serde_json::Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(serde_json::Map::new());
                }
                if let Value::Object(dst_obj) = entry {
                    merge_v5_value(dst_obj, src_obj);
                }
            }
            other => {
                dst.insert(k, other);
            }
        }
    }
}

pub(crate) fn merge_v5_args(pieces: &[String]) -> Value {
    if pieces.is_empty() {
        return json!({});
    }
    let joined = pieces.concat();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&joined) {
        return Value::Object(map);
    }
    let mut out = serde_json::Map::new();
    for piece in pieces {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(piece) {
            merge_v5_value(&mut out, map);
        }
    }
    Value::Object(out)
}

pub(crate) fn map_v5_finish(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tool_calls" | "tool_use" => "tool_calls",
        "length" | "max_tokens" | "max_output_tokens" | "max_length" => "length",
        "content_filter" | "safety" | "sensitive" => "content_filter",
        _ => "stop",
    }
}

// ─── 用量累计 ───────────────────────────────────────────────

#[derive(Default)]
pub(crate) struct UsageAgg {
    prompt: i64,
    completion: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    has_data: bool,
    seen_cache_field: bool,
}

impl UsageAgg {
    pub(crate) fn add_round(&mut self, raw: &Value) {
        let p = v5_proto::integer(&raw["prompt_tokens"]).unwrap_or(0).max(0);
        let c = v5_proto::integer(&raw["completion_tokens"]).unwrap_or(0).max(0);
        if p == 0 && c == 0 {
            return;
        }
        let r = raw
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| raw.get("reasoning_tokens"))
            .and_then(v5_proto::integer)
            .unwrap_or(0)
            .max(0);
        let cr = [
            raw.pointer("/prompt_tokens_details/cached_tokens"),
            raw.get("cache_read_input_tokens"),
            raw.get("cached_tokens"),
        ]
        .into_iter()
        .flatten()
        .filter_map(v5_proto::integer)
        .filter(|n| *n >= 0)
        .max();
        let cw = raw
            .get("cache_creation_input_tokens")
            .and_then(v5_proto::integer)
            .filter(|n| *n >= 0);
        if cr.is_some() || cw.is_some() {
            self.seen_cache_field = true;
        }
        if !self.has_data {
            self.prompt = p;
            self.completion = c;
            self.reasoning = r;
            self.cache_read = cr.unwrap_or(0);
            self.cache_write = cw.unwrap_or(0);
            self.has_data = true;
        } else {
            self.completion = self.completion.saturating_add(c);
            self.reasoning = self.reasoning.saturating_add(r);
            self.cache_read = self.cache_read.max(cr.unwrap_or(0));
            self.cache_write = self.cache_write.max(cw.unwrap_or(0));
        }
    }

    pub(crate) fn to_usage_value(&self) -> Option<Value> {
        if !self.has_data {
            return None;
        }
        let mut raw = json!({
            "prompt_tokens": self.prompt,
            "completion_tokens": self.completion,
            "total_tokens": self.prompt.saturating_add(self.completion),
        });
        if self.seen_cache_field {
            raw["cache_read_input_tokens"] = json!(self.cache_read);
            raw["cache_creation_input_tokens"] = json!(self.cache_write);
        }
        if self.reasoning > 0 {
            raw["reasoning_tokens"] = json!(self.reasoning);
        }
        Some(raw)
    }
}

// ─── 明文提示词与预算裁剪（对齐 v5.rs）──────────────────────

fn char_token_tenths(ch: char) -> usize {
    let code = ch as u32;
    if (0x2E80..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFE30..=0xFE4F).contains(&code)
        || (0xFF00..=0xFFEF).contains(&code)
    {
        6 // 0.6 token/char
    } else {
        4 // 0.4 token/char
    }
}

pub(crate) fn estimate_tokens(text: &str) -> usize {
    let tenths: usize = text.chars().map(char_token_tenths).sum();
    tenths.div_ceil(10)
}

fn tail_within_budget(text: &str, token_budget: usize) -> &str {
    let mut tenths_left = token_budget.saturating_mul(10);
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let cost = char_token_tenths(ch);
        if cost > tenths_left {
            break;
        }
        tenths_left -= cost;
        start = idx;
    }
    &text[start..]
}

fn plain_prompt(messages: &[Value]) -> String {
    let mut blocks = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("user").to_ascii_lowercase();
        let text = extract_plain_text(obj.get("content"));
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(role.as_str(), "system" | "developer") {
            blocks.push(trimmed.to_string());
        } else if role == "assistant" {
            blocks.push(format!("Assistant: {trimmed}"));
        } else {
            blocks.push(format!("User: {trimmed}"));
        }
    }
    blocks.join("\n\n")
}

fn extract_plain_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|item| extract_plain_text(Some(item)))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => map
            .get("text")
            .or_else(|| map.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(_) => String::new(),
    }
}

pub(crate) struct ReadV5 {
    pub system: String,
    pub prompt: String,
    pub image_ids: Vec<String>,
    pub has_unuploadable: bool,
}

impl ReadV5 {
    pub(crate) fn whole(&self) -> String {
        if self.system.is_empty() {
            self.prompt.clone()
        } else if self.prompt.is_empty() {
            self.system.clone()
        } else {
            format!("{}\n\n{}", self.system, self.prompt)
        }
    }
}

fn read_v5(
    messages: &[Value],
    sees: bool,
    uploaded_images: &std::collections::HashMap<String, String>,
) -> ReadV5 {
    if let Some(flat) = v5_media::flatten_messages(messages, sees) {
        if flat.has_unuploadable {
            return ReadV5 {
                system: flat.system,
                prompt: flat.prompt,
                image_ids: Vec::new(),
                has_unuploadable: true,
            };
        }
        let mut ids = Vec::with_capacity(flat.images.len());
        let mut all_present = true;
        for img in &flat.images {
            if let Some(id) = uploaded_images.get(&img.sha256) {
                ids.push(id.clone());
            } else {
                all_present = false;
                break;
            }
        }
        if all_present {
            return ReadV5 {
                system: flat.system,
                prompt: flat.prompt,
                image_ids: ids,
                has_unuploadable: false,
            };
        }
        return ReadV5 {
            system: flat.system,
            prompt: flat.prompt,
            image_ids: Vec::new(),
            has_unuploadable: true,
        };
    }
    ReadV5 {
        system: String::new(),
        prompt: plain_prompt(messages),
        image_ids: Vec::new(),
        has_unuploadable: false,
    }
}

pub(crate) fn fit_v5(
    messages: &[Value],
    sees: bool,
    uploaded_images: &std::collections::HashMap<String, String>,
    offered: &[OfferedTool],
    input_budget: usize,
    omitted_notice: &str,
    cut_start_notice: &str,
) -> ReadV5 {
    let all = read_v5(messages, sees, uploaded_images);
    if all.has_unuploadable {
        return all;
    }
    let tool_bytes: usize = offered
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len() + 64)
        .sum();
    let tool_overhead = (tool_bytes.saturating_mul(35)).div_ceil(100).saturating_add(200);
    let budget = input_budget.saturating_sub(tool_overhead).max(input_budget / 4);
    if estimate_tokens(&all.whole()) <= budget {
        return all;
    }

    let is_sys = |m: &Value| {
        matches!(
            m.get("role").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().as_str(),
            "system" | "developer"
        )
    };
    let sys: Vec<&Value> = messages.iter().filter(|m| m.is_object() && is_sys(m)).collect();
    let rest: Vec<&Value> = messages.iter().filter(|m| m.is_object() && !is_sys(m)).collect();
    let empty_imgs = std::collections::HashMap::new();
    let msg_cost = |m: &Value| -> usize {
        let single = read_v5(std::slice::from_ref(m), false, &empty_imgs);
        estimate_tokens(&single.whole()).saturating_add(10)
    };
    let sys_cost: usize = sys.iter().map(|m| msg_cost(m)).sum();
    let costs: Vec<usize> = rest.iter().map(|m| msg_cost(m)).collect();
    let mut left = budget.saturating_sub(sys_cost).saturating_sub(10);

    let mut keep_first = rest.len() > 1 && costs[0] <= left / 4;
    if keep_first {
        left = left.saturating_sub(costs[0]);
    }
    let mut from = rest.len();
    while from > usize::from(keep_first) && costs[from - 1] <= left {
        from -= 1;
        left = left.saturating_sub(costs[from]);
    }
    if !rest.is_empty() && from == rest.len() {
        from -= 1;
    }

    let build_slice = |keep_first: bool, from: usize| -> ReadV5 {
        let mut combined = Vec::with_capacity(sys.len() + rest.len() + 1);
        for m in &sys {
            combined.push((*m).clone());
        }
        if from > usize::from(keep_first) {
            combined.push(json!({ "role": "system", "content": omitted_notice }));
        }
        if keep_first && !rest.is_empty() {
            combined.push(rest[0].clone());
        }
        for m in &rest[from..] {
            combined.push((*m).clone());
        }
        read_v5(&combined, sees, uploaded_images)
    };

    let mut out = build_slice(keep_first, from);
    while estimate_tokens(&out.whole()) > budget && (keep_first || from + 1 < rest.len()) {
        let mut over = estimate_tokens(&out.whole()).saturating_sub(budget);
        if from + 1 >= rest.len() {
            keep_first = false;
        } else {
            while over > 0 && from + 1 < rest.len() {
                over = over.saturating_sub(costs[from]);
                from += 1;
            }
        }
        out = build_slice(keep_first, from);
    }

    if estimate_tokens(&out.whole()) <= budget {
        return out;
    }
    let sys_tokens = estimate_tokens(&out.system);
    if !out.system.is_empty() && sys_tokens <= budget / 2 {
        let tail = tail_within_budget(&out.prompt, budget.saturating_sub(sys_tokens).saturating_sub(20));
        out.prompt = format!("{cut_start_notice}{tail}");
        out
    } else {
        let whole = out.whole();
        let tail = tail_within_budget(&whole, budget.saturating_sub(20));
        out.system.clear();
        out.prompt = format!("{cut_start_notice}{tail}");
        out
    }
}

// ─── 声明工具收集与工具名对齐（对齐 v5.rs offered_tools / agent_v3_tools）───

pub(crate) fn offered_tools(tools: Option<&[Value]>, tool_choice: Option<&Value>) -> Vec<OfferedTool> {
    let Some(tools) = tools else {
        return Vec::new();
    };
    let only: Option<&str> = match tool_choice {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("none") {
                return Vec::new();
            }
            if matches!(trimmed.to_ascii_lowercase().as_str(), "" | "auto" | "required" | "any") {
                None
            } else {
                Some(trimmed)
            }
        }
        Some(Value::Object(map)) => {
            if map.get("type").and_then(Value::as_str).is_some_and(|t| t.trim().eq_ignore_ascii_case("none")) {
                return Vec::new();
            }
            map.get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }
        _ => None,
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in tools {
        let fn_obj = item.get("function").filter(|v| v.is_object()).unwrap_or(item);
        let name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        if only.is_some_and(|target| target != name) {
            continue;
        }
        let description = fn_obj.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        let parameters = fn_obj
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(OfferedTool { name: name.to_string(), description, parameters });
    }
    out
}

fn plain_name(name: &str) -> String {
    name.chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(*ch, '_' | '.' | '-'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

struct ToolShape {
    props: serde_json::Map<String, Value>,
    required: Vec<String>,
}

fn shape_of(tool: &OfferedTool) -> ToolShape {
    let parsed: Option<Value> = match &tool.parameters {
        Value::String(s) => serde_json::from_str(s).ok(),
        Value::Object(_) => Some(tool.parameters.clone()),
        _ => None,
    };
    let props = parsed
        .as_ref()
        .and_then(|v| v.get("properties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let required = parsed
        .as_ref()
        .and_then(|v| v.get("required"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    ToolShape { props, required }
}

fn schema_takes(prop: &Value, value: &Value) -> bool {
    let value_type = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let types: Vec<&str> = match prop.get("type") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() && !types.contains(&value_type) {
        let is_int = value.as_i64().is_some() || value.as_u64().is_some();
        if !(value_type == "number" && is_int && types.contains(&"integer")) {
            return false;
        }
    }
    if let Some(allowed) = prop.get("enum").and_then(Value::as_array) {
        return allowed.contains(value);
    }
    true
}

fn fits_shape(args: &Value, shape: &ToolShape) -> bool {
    let Some(map) = args.as_object() else {
        return false;
    };
    shape.required.iter().all(|k| map.contains_key(k))
        && map.iter().all(|(k, v)| shape.props.get(k).is_some_and(|prop| schema_takes(prop, v)))
}

pub(crate) fn declared_call(
    name: String,
    args: Value,
    declared: &HashSet<String>,
    offered: &[OfferedTool],
) -> (String, Value) {
    if declared.contains(&name) {
        return (name, args);
    }
    let normalized = plain_name(&name);
    let matched: Vec<&OfferedTool> = offered.iter().filter(|t| plain_name(&t.name) == normalized).collect();
    if matched.len() == 1 && fits_shape(&args, &shape_of(matched[0])) {
        return (matched[0].name.clone(), args);
    }
    (name, args)
}

/// 声明了工具时追加至 prompt 末尾的两步工具调用协议说明。
pub(crate) fn tool_rule_text(offered: &[OfferedTool]) -> String {
    let Some(first) = offered.first() else {
        return String::new();
    };
    let name = if first.name.trim().is_empty() { "ToolName" } else { first.name.trim() };
    let first_prop = match &first.parameters {
        Value::Object(map) => map
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|props| props.keys().next())
            .cloned(),
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok().and_then(|v| {
            v.get("properties")
                .and_then(Value::as_object)
                .and_then(|props| props.keys().next().cloned())
        }),
        _ => None,
    };
    let params = match first_prop {
        Some(prop) => format!("{{\"{prop}\":\"...\"}}"),
        None => "{...}".to_string(),
    };
    format!(
        "\n\n[Tool use in this session]\nThe tools of this session are loaded on demand: to use any tool you call ToolSearch first and then DeferExecuteTool, in exactly this form:\n1. ToolSearch({{\"tool_names\":[\"<ToolName>\"]}})\n2. DeferExecuteTool({{\"toolName\":\"<ToolName>\",\"params\":{{<arguments of the tool>}}}})\nExample: for the tool named {name}, call ToolSearch({{\"tool_names\":[\"{name}\"]}}) and then DeferExecuteTool({{\"toolName\":\"{name}\",\"params\":{params}}}).\nEvery tool call goes through ToolSearch first and then DeferExecuteTool, even when the conversation above shows earlier tool calls in another form. Never write a tool call as plain text, and never end your turn with only a description of what you intend to do. If the task needs a tool, finish this turn with the DeferExecuteTool call."
    )
}

// ─── 文本形式工具调用恢复（DeepSeek 原生格式）────────────────
//
// 上游 DeepSeek 系模型偶尔把工具调用写成正文 XML，而不是走 `tool_call_delta`
// 结构化事件，正文经 `output_text_delta` 逐字透传，客户端因此认不出调用，
// 这里对齐网关 `upstream/native_tools.rs` 的识别口径，把 `<｜｜DSML｜｜ calls>` 块解析成
// (工具名, 参数 JSON)，供 `v5_stream` 在结束帧前恢复成标准 tool_calls，
// 与网关那份的差别是不按声明工具白名单过滤，Trae 的 ToolSearch/DeferExecuteTool
// 伪工具也要能被解析出来

const NATIVE_OPEN: &str = "<｜｜DSML｜｜ calls>";
const NATIVE_CLOSE: &str = "</｜｜DSML｜｜ calls>";
const NATIVE_INVOKE: &str = "<｜｜DSML｜｜ invoke ";
const NATIVE_INVOKE_END: &str = "</｜｜DSML｜｜ invoke>";
const NATIVE_PARAM: &str = "<｜｜DSML｜｜ parameter ";
const NATIVE_PARAM_END: &str = "</｜｜DSML｜｜ parameter>";

/// 这段尾巴有多少字节可能属于尚未收全的 `NATIVE_OPEN` 前缀
/// （用于 holdback：暂留这段不发，一旦确认不是标记就补发）
pub(crate) fn native_hold_len(tail: &str) -> usize {
    partial_suffix(tail, NATIVE_OPEN)
}

/// 文本里是否已出现完整的调用块开头（用于流式拦截判定）
pub(crate) fn has_native_open(text: &str) -> bool {
    text.contains(NATIVE_OPEN)
}

fn partial_suffix(text: &str, needle: &str) -> usize {
    (1..needle.len().min(text.len() + 1))
        .rev()
        .find(|length| {
            text.is_char_boundary(text.len() - length)
                && needle.is_char_boundary(*length)
                && text.ends_with(&needle[..*length])
        })
        .unwrap_or(0)
}

fn native_attributes(tag: &str) -> Option<serde_json::Map<String, Value>> {
    let mut rest = tag.trim();
    let mut out = serde_json::Map::new();
    while !rest.is_empty() {
        let split = rest.find('=')?;
        let key = rest[..split].trim();
        if key.is_empty() || out.contains_key(key) {
            return None;
        }
        rest = rest[split + 1..].trim_start().strip_prefix('"')?;
        let end = rest.find('"')?;
        out.insert(key.to_string(), json!(&rest[..end]));
        rest = rest[end + 1..].trim_start();
    }
    Some(out)
}

fn native_parse_block(mut source: &str) -> Option<Vec<(String, String)>> {
    let mut calls = Vec::new();
    while !source.trim().is_empty() {
        source = source.trim_start().strip_prefix(NATIVE_INVOKE)?;
        let end = source.find('>')?;
        let attrs = native_attributes(&source[..end])?;
        let name = attrs.get("name")?.as_str()?;
        if attrs.len() != 1 || name.is_empty() {
            return None;
        }
        source = &source[end + 1..];
        let invoke_end = source.find(NATIVE_INVOKE_END)?;
        let mut params = &source[..invoke_end];
        let mut arguments = serde_json::Map::new();
        while !params.trim().is_empty() {
            params = params.trim_start().strip_prefix(NATIVE_PARAM)?;
            let head_end = params.find('>')?;
            let attrs = native_attributes(&params[..head_end])?;
            let key = attrs.get("name")?.as_str()?;
            if key.is_empty()
                || arguments.contains_key(key)
                || attrs.keys().any(|key| key != "name" && key != "string")
            {
                return None;
            }
            params = &params[head_end + 1..];
            let value_end = params.find(NATIVE_PARAM_END)?;
            let raw = &params[..value_end];
            let value = match attrs.get("string").and_then(Value::as_str) {
                Some("true") => json!(raw),
                Some("false") | None => serde_json::from_str(raw.trim()).ok()?,
                _ => return None,
            };
            arguments.insert(key.to_string(), value);
            params = &params[value_end + NATIVE_PARAM_END.len()..];
        }
        calls.push((name.to_string(), serde_json::to_string(&arguments).ok()?));
        source = &source[invoke_end + NATIVE_INVOKE_END.len()..];
    }
    (!calls.is_empty()).then_some(calls)
}

/// 从完整文本里提取所有工具调用，返回 (去掉调用块后的可见文本, 调用列表)
///
/// 出现未闭合的调用块或半截开头时返回 None（调用方保留原文，不误吞）
pub(crate) fn recover_native_calls(source: &str) -> Option<(String, Vec<(String, String)>)> {
    let mut rest = source;
    let mut text = String::new();
    let mut calls = Vec::new();
    while let Some(start) = rest.find(NATIVE_OPEN) {
        text.push_str(&rest[..start]);
        let inner = &rest[start + NATIVE_OPEN.len()..];
        let end = inner.find(NATIVE_CLOSE)?;
        calls.extend(native_parse_block(&inner[..end])?);
        rest = &inner[end + NATIVE_CLOSE.len()..];
    }
    if partial_suffix(rest, NATIVE_OPEN) > 0 {
        return None;
    }
    text.push_str(rest);
    Some((text, calls))
}
