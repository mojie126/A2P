//! Trae 流式正文中的文本工具调用截留与还原（状态机入口，零外部正则依赖）。
//!
//! 解决 DeepSeek V4 / V4.1（如 `deepseek-v4.1-flash-1214`）及部分模型在 Trae 上游
//! 将原生工具调用漏进正文流的问题：
//! - DeepSeek DSML 标记（兼容全角 `｜` / 半角 `|`、单双竖线、多余空格及 `calls` / `function_calls` / `tool_calls`）；
//! - Hermes / GLM `<tool_call>...</tool_call>`（JSON 与 `<arg_key>`/`<arg_value>`）及残留闭合尾渣；
//! - Anthropic 风格 `<function_calls><invoke name="...">...</invoke></function_calls>`（仅对允许的工具生效）。
//!
//! 位于 Markdown 代码围栏（``` / ~~~）、行内反引号或引用块中的示例文本原样放行，
//! 不误拦截普通解释内容；跨分片截断的标签按最小前缀暂存，绝不把半截标记漏到客户端。
//!
//! 对齐上游 `wasm/trae/src/text_tools.rs`，仅把 SDK 的 `Error` / `Result` / `Value`
//! 换成原生 `GatewayError` / `serde_json::Value`，逻辑保持逐行一致

use std::collections::HashSet;

use serde_json::Value;

use crate::errors::GatewayError;

use super::text_tools_parse::{
    attr_value, could_start_known_tag, find_angle_tag_end, find_bracket_tag_end,
    find_json_object_end, find_tool_call_close, parse_attributes, parse_dsml_invoke_body,
    parse_dsml_tag, parse_glm_args, parse_tag_attrs, parse_tool_call_json,
    parse_xml_invoke_body, skip_ws, BlockParse, DsmlTagMatch, MAX_XML_HEAD_BYTES,
};

const MAX_HOLD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct TextToolCall {
    pub name: String,
    pub arguments: Value,
}

#[derive(Default, Debug)]
pub struct PushOutput {
    pub text: String,
    pub calls: Vec<TextToolCall>,
    /// 当前是否正暂存一个已识别到的工具调用块，外层可据此发 SSE keepalive 防超时
    pub holding_call: bool,
}

/// “标签名即工具名”形态单步处理结果
enum ToolTagStep {
    /// 不是该形态，按普通文本继续
    None,
    /// 已识别但数据未收全，暂存等待更多分片
    Hold,
    /// 已解析出一个调用并推进缓冲区
    Consumed(TextToolCall),
}

/// 在 `rest` 中大小写不敏感地查找闭合标签，返回其起始字节下标
fn find_close_tag_ci(rest: &str, close_tag: &str) -> Option<usize> {
    rest.to_ascii_lowercase()
        .find(&close_tag.to_ascii_lowercase())
}

/// ASCII 大小写不敏感前缀判断
fn starts_with_ci(s: &str, pat: &str) -> bool {
    s.len() >= pat.len() && s.as_bytes()[..pat.len()].eq_ignore_ascii_case(pat.as_bytes())
}

/// ASCII 大小写不敏感子串查找
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    hay.to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

#[derive(Clone, Default)]
struct QuoteState {
    at_line_start: bool,
    fence_char: u8,
    fence_len: usize,
    pending_fence_char: u8,
    pending_fence_len: usize,
    pending_gt: bool,
    in_blockquote: bool,
    inline_tick_len: usize,
    pending_tick_len: usize,
}

impl QuoteState {
    fn new() -> Self {
        Self {
            at_line_start: true,
            ..Default::default()
        }
    }

    fn is_quoted(&self) -> bool {
        self.fence_len >= 3
            || self.inline_tick_len > 0
            || self.in_blockquote
            || (self.fence_len == 0
                && self.pending_fence_char == b'`'
                && self.pending_fence_len > 0)
    }

    fn advance(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte == b'\n' {
                if self.fence_len >= 3 && self.pending_fence_len >= self.fence_len {
                    self.fence_char = 0;
                    self.fence_len = 0;
                } else if self.fence_len == 0 && self.pending_fence_len >= 3 {
                    self.fence_char = self.pending_fence_char;
                    self.fence_len = self.pending_fence_len;
                    self.inline_tick_len = 0;
                    self.pending_tick_len = 0;
                }
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                self.pending_gt = false;
                self.in_blockquote = false;
                self.at_line_start = true;
                continue;
            }
            if byte == b'\r' {
                continue;
            }
            if self.pending_gt {
                self.pending_gt = false;
                if byte == b' ' || byte == b'\t' {
                    self.in_blockquote = true;
                    continue;
                }
            }
            if self.at_line_start {
                if byte == b' ' || byte == b'\t' {
                    continue;
                }
                if self.fence_len == 0 && byte == b'>' {
                    self.pending_gt = true;
                    self.at_line_start = false;
                    continue;
                }
                if (self.fence_len == 0 && (byte == b'`' || byte == b'~'))
                    || (self.fence_len >= 3 && byte == self.fence_char)
                {
                    self.pending_fence_char = byte;
                    self.pending_fence_len = 1;
                    self.at_line_start = false;
                    continue;
                }
                self.at_line_start = false;
            } else if self.pending_fence_len > 0 {
                if byte == self.pending_fence_char {
                    self.pending_fence_len += 1;
                    continue;
                }
                if self.fence_len >= 3 {
                    if byte == b' ' || byte == b'\t' {
                        continue;
                    }
                    self.pending_fence_char = 0;
                    self.pending_fence_len = 0;
                    continue;
                }
                if self.pending_fence_len >= 3 {
                    if self.pending_fence_char == b'`' && byte == b'`' {
                        self.pending_fence_char = 0;
                        self.pending_fence_len = 0;
                    }
                    continue;
                }
                let ticks = if self.pending_fence_char == b'`' {
                    self.pending_fence_len
                } else {
                    0
                };
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                if ticks > 0 {
                    self.apply_ticks(ticks);
                }
            }
            if self.fence_len >= 3 {
                continue;
            }
            if byte == b'`' {
                self.pending_tick_len += 1;
            } else if self.pending_tick_len > 0 {
                let ticks = std::mem::take(&mut self.pending_tick_len);
                self.apply_ticks(ticks);
            }
        }
        if self.pending_tick_len > 0 && self.fence_len == 0 {
            let ticks = std::mem::take(&mut self.pending_tick_len);
            self.apply_ticks(ticks);
        }
    }

    fn apply_ticks(&mut self, ticks: usize) {
        if self.inline_tick_len == 0 {
            self.inline_tick_len = ticks;
        } else if self.inline_tick_len == ticks {
            self.inline_tick_len = 0;
        }
    }
}

fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

pub struct TextToolParser {
    enabled: bool,
    allowed_exact: HashSet<String>,
    allowed_norm: HashSet<String>,
    buf: String,
    quote: QuoteState,
    after_tag: bool,
    truncated: bool,
}

impl TextToolParser {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            allowed_exact: HashSet::new(),
            allowed_norm: HashSet::new(),
            buf: String::new(),
            quote: QuoteState::new(),
            after_tag: false,
            truncated: false,
        }
    }

    pub fn new<I, S>(allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut allowed_exact = HashSet::new();
        let mut allowed_norm = HashSet::new();
        for item in allowed {
            let name = item.into();
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                allowed_norm.insert(norm_name(trimmed));
                allowed_exact.insert(trimmed.to_string());
            }
        }
        Self {
            enabled: !allowed_exact.is_empty(),
            allowed_exact,
            allowed_norm,
            buf: String::new(),
            quote: QuoteState::new(),
            after_tag: false,
            truncated: false,
        }
    }

    pub fn had_truncated_call(&self) -> bool {
        self.truncated
    }

    fn is_allowed_tool(&self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.allowed_exact.contains(trimmed)
            || self.allowed_norm.contains(&norm_name(trimmed))
    }

    fn is_quoted_after(&self, prefix: &str) -> bool {
        let mut q = self.quote.clone();
        q.advance(prefix);
        q.is_quoted()
    }

    fn emit_visible(&mut self, out: &mut String, piece: &str) {
        if !piece.is_empty() {
            self.quote.advance(piece);
            out.push_str(piece);
        }
    }

    /// 判断 `rest` 是否以某个允许的工具名开头（大小写不敏感），返回规范名与消耗字节数
    fn match_tool_tag_name(&self, rest: &str) -> Option<(String, usize)> {
        for canonical in self.allowed_exact.iter() {
            let nlen = canonical.len();
            if rest.len() < nlen || !rest.is_char_boundary(nlen) {
                continue;
            }
            let head = &rest[..nlen];
            if !head.eq_ignore_ascii_case(canonical) {
                continue;
            }
            let after = &rest[nlen..];
            let ok = after.is_empty()
                || after.starts_with(|c: char| {
                    c.is_ascii_whitespace() || matches!(c, '>' | ']' | '<' | '/' | '{' | '=')
                });
            if ok {
                return Some((canonical.clone(), nlen));
            }
        }
        None
    }

    /// `rest` 是否可能是某个允许工具名的前缀（用于分片未收全时暂存）
    fn could_be_tool_tag_prefix(&self, rest: &str) -> bool {
        if rest.is_empty() {
            return true;
        }
        self.allowed_exact
            .iter()
            .any(|name| name.starts_with(rest))
    }

    /// 在缓冲区中查找最早的、以 `[` 开头的“标签名即工具名”起点
    fn find_bracket_tag_start(&self) -> Option<usize> {
        let mut idx = 0;
        while let Some(rel) = self.buf[idx..].find('[') {
            let at = idx + rel;
            let rest = &self.buf[at + 1..];
            if self.match_tool_tag_name(rest).is_some() {
                return Some(at);
            }
            if !rest.contains('[')
                && rest.len() <= MAX_XML_HEAD_BYTES
                && self.could_be_tool_tag_prefix(rest)
            {
                return Some(at);
            }
            idx = at + 1;
        }
        None
    }

    /// 在缓冲区中查找最早的裸工具名起点（模型把工具调用写成无定界的 `Tool{...}` 串接）
    ///
    /// 仅当工具名后紧跟 `{`、`={` 或 `= {` 才算起点，按字符边界扫描，避免误伤正文
    fn find_bare_start(&self) -> Option<usize> {
        let mut st = 0;
        while st < self.buf.len() {
            let rest = &self.buf[st..];
            let ch = match rest.chars().next() {
                Some(c) => c,
                None => break,
            };
            if ch.is_ascii_alphanumeric() {
                if let Some((_, name_len)) = self.match_tool_tag_name(rest) {
                    let after = &rest[name_len..];
                    // 仅“工具名紧贴 {”或“工具名={" 才视为起点，避免误伤正文与属性形态
                    if after.starts_with('{') || after.starts_with("={") || after.starts_with("= {") {
                        return Some(st);
                    }
                }
            }
            st += ch.len_utf8();
        }
        None
    }

    /// 尝试把 `buf` 开头的“标签名即工具名”形态解析成一个调用
    ///
    /// 覆盖模型自造的 `<DeferExecuteTool toolName="Read" params={...}>...</DeferExecuteTool>`
    /// 与 `[ToolSearch tool_names=[...]]</ToolSearch>`，标签名即工具名、属性即参数
    fn step_tool_tag(&mut self, end: bool) -> ToolTagStep {
        let Some(&first) = self.buf.as_bytes().first() else {
            return ToolTagStep::None;
        };
        let is_bracket = first == b'[';
        let is_angle = first == b'<';
        let is_bare = first.is_ascii_alphanumeric();
        if !is_bracket && !is_angle && !is_bare {
            return ToolTagStep::None;
        }
        // 定界形态跳过一个定界符，裸形态从工具名首字符起
        let (rest, base) = if is_bracket || is_angle {
            (&self.buf[1..], 1usize)
        } else {
            (&self.buf[..], 0usize)
        };
        let Some((name, name_len)) = self.match_tool_tag_name(rest) else {
            if !end && self.could_be_tool_tag_prefix(rest) {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        };
        let ws = skip_ws(&self.buf, base + name_len);
        if ws >= self.buf.len() {
            if !end {
                return ToolTagStep::Hold;
            }
            self.buf.clear();
            return ToolTagStep::None;
        }
        let first_after = self.buf.as_bytes()[ws];

        // C) 标签名后直接跟 JSON 对象：<Tool{...}> / [Tool{...}] / Tool{...}
        if first_after == b'{' {
            let (arguments, adv) = match find_json_object_end(&self.buf[ws..]) {
                Some(n) => {
                    let raw = &self.buf[ws..ws + n];
                    (
                        serde_json::from_str::<Value>(raw).unwrap_or(Value::Null),
                        ws + n,
                    )
                }
                None => {
                    if !end {
                        return ToolTagStep::Hold;
                    }
                    return ToolTagStep::None;
                }
            };
            let closing = if is_angle {
                Some('>')
            } else if is_bracket {
                Some(']')
            } else {
                None
            };
            let mut pos = adv;
            if let Some(closing) = closing {
                let tail = &self.buf[adv..];
                let tw = skip_ws(tail, 0);
                if let Some(ch) = tail[tw..].chars().next() {
                    if ch == closing {
                        pos = adv + tw + ch.len_utf8();
                    }
                }
            }
            self.buf.drain(..pos);
            self.after_tag = true;
            return ToolTagStep::Consumed(TextToolCall { name, arguments });
        }

        // D) 工具名与 JSON 之间用 `=` 连接：Tool={...}
        if first_after == b'=' {
            let json_start = skip_ws(&self.buf, ws + 1);
            if self.buf.as_bytes().get(json_start) != Some(&b'{') {
                return ToolTagStep::None;
            }
            let Some(n) = find_json_object_end(&self.buf[json_start..]) else {
                if !end {
                    return ToolTagStep::Hold;
                }
                return ToolTagStep::None;
            };
            let consumed = json_start + n;
            let end_ok = end || self.buf.len() > consumed;
            if end_ok {
                let raw = &self.buf[json_start..consumed];
                let arguments = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
                self.buf.drain(..consumed);
                self.after_tag = true;
                return ToolTagStep::Consumed(TextToolCall { name, arguments });
            }
            return ToolTagStep::None;
        }

        let tag_end = if is_bracket {
            find_bracket_tag_end(&self.buf)
        } else {
            find_angle_tag_end(&self.buf)
        };
        let Some(end_idx) = tag_end else {
            if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        };
        let attrs_raw = &self.buf[base + name_len..end_idx];
        let arguments = Value::Object(parse_tag_attrs(attrs_raw));
        let after = end_idx + 1;
        let close_tag = format!("</{name}>");
        let rest_after = &self.buf[after..];
        if let Some(rel) = find_close_tag_ci(rest_after, &close_tag) {
            self.buf.drain(..after + rel + close_tag.len());
            self.after_tag = true;
            return ToolTagStep::Consumed(TextToolCall { name, arguments });
        }
        if end {
            self.buf.drain(..after);
            self.after_tag = true;
            return ToolTagStep::Consumed(TextToolCall { name, arguments });
        }
        ToolTagStep::Hold
    }

    /// 识别字段标签形态：`<toolName>名</toolName><params>{json}</params>`，可选残留 `</名>`
    ///
    /// 模型把工具名与参数拆成两个字段标签输出，工具名取自 toolName，参数取 params 内 JSON
    fn step_field_tag(&mut self, end: bool) -> ToolTagStep {
        const OPEN: &str = "<toolName>";
        const CLOSE: &str = "</toolName>";
        const PARAMS_OPEN: &str = "<params>";
        const PARAMS_CLOSE: &str = "</params>";
        if !starts_with_ci(&self.buf, OPEN) {
            // 可能是尚未收全的 <toolName> 前缀，暂存等待后续分片
            if !end && self.buf.len() < OPEN.len() && starts_with_ci(OPEN, &self.buf) {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        }
        let rest = &self.buf[OPEN.len()..];
        let Some(close_pos) = find_ci(rest, CLOSE) else {
            if !end {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        };
        let name = rest[..close_pos].trim().to_string();
        let mut pos = OPEN.len() + close_pos + CLOSE.len();
        let ws = skip_ws(&self.buf, pos);
        pos = ws;
        if pos >= self.buf.len() {
            if !end {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        }
        if !starts_with_ci(&self.buf[pos..], PARAMS_OPEN) {
            // 可能是尚未收全的 <params> 前缀
            if !end
                && self.buf.len() - pos < PARAMS_OPEN.len()
                && starts_with_ci(PARAMS_OPEN, &self.buf[pos..])
            {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        }
        let pstart = pos + PARAMS_OPEN.len();
        let Some(pend_rel) = find_ci(&self.buf[pstart..], PARAMS_CLOSE) else {
            if !end {
                return ToolTagStep::Hold;
            }
            return ToolTagStep::None;
        };
        let raw = self.buf[pstart..pstart + pend_rel].trim();
        let arguments = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
        pos = pstart + pend_rel + PARAMS_CLOSE.len();
        // 可选残留闭合标签 </名>
        let tail = &self.buf[pos..];
        let tw = skip_ws(tail, 0);
        let close_tag = format!("</{name}>");
        if starts_with_ci(&tail[tw..], &close_tag) {
            pos += tw + close_tag.len();
        }
        self.buf.drain(..pos);
        self.after_tag = true;
        if name.is_empty() {
            return ToolTagStep::None;
        }
        ToolTagStep::Consumed(TextToolCall { name, arguments })
    }

    pub fn push(&mut self, chunk: &str) -> Result<PushOutput, GatewayError> {
        if !self.enabled {
            return Ok(PushOutput {
                text: chunk.to_string(),
                calls: Vec::new(),
                holding_call: false,
            });
        }
        if self.buf.len().saturating_add(chunk.len()) > MAX_HOLD_BYTES {
            return Err(GatewayError::with_status(502, "Trae 文本工具调用超过受控缓冲大小"));
        }
        self.buf.push_str(chunk);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Result<PushOutput, GatewayError> {
        if !self.enabled {
            return Ok(PushOutput::default());
        }
        self.drain(true)
    }

    fn drain(&mut self, end: bool) -> Result<PushOutput, GatewayError> {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut holding_call = false;

        loop {
            if self.buf.is_empty() {
                break;
            }
            if self.after_tag {
                let ws_end = skip_ws(&self.buf, 0);
                if ws_end == self.buf.len() {
                    if end {
                        self.buf.clear();
                    }
                    break;
                }
                let next = self.buf.as_bytes()[ws_end];
                if next == b'>' {
                    // 调用后多写的孤立 `>` 属残留闭合符，连同前导空白一并吞掉
                    self.buf.drain(..ws_end + 1);
                    continue;
                }
                if ws_end > 0 {
                    if matches!(next, b'<' | b'[') {
                        self.buf.drain(..ws_end);
                    } else {
                        self.after_tag = false;
                    }
                }
            }

            match self.step_tool_tag(end) {
                ToolTagStep::Consumed(call) => {
                    calls.push(call);
                    continue;
                }
                ToolTagStep::Hold => {
                    holding_call = true;
                    break;
                }
                ToolTagStep::None => {}
            }

            // 残留的工具闭合标签（如模型在调用后多写的 `</ToolSearch>`）：直接吞掉
            if self.buf.starts_with("</") {
                if let Some(end_idx) = self.buf.find('>') {
                    let inner = self.buf[2..end_idx].trim();
                    if !inner.contains(char::is_whitespace)
                        && self.allowed_exact.iter().any(|n| n.eq_ignore_ascii_case(inner))
                    {
                        self.buf.drain(..end_idx + 1);
                        self.after_tag = true;
                        continue;
                    }
                } else if !end {
                    let rest = &self.buf[2..];
                    if self
                        .allowed_exact
                        .iter()
                        .any(|n| n.starts_with(rest) || rest.is_empty())
                    {
                        holding_call = true;
                        break;
                    }
                }
            }

            match self.step_field_tag(end) {
                ToolTagStep::Consumed(call) => {
                    calls.push(call);
                    continue;
                }
                ToolTagStep::Hold => {
                    holding_call = true;
                    break;
                }
                ToolTagStep::None => {}
            }

            // 标签起点可能是 '<'、“[工具名…” 形态的 '['
            let angle = self.buf.find('<');
            let bracket = self.find_bracket_tag_start();
            let bare = self.find_bare_start();
            let lt = [angle, bracket].into_iter().flatten().min();
            // 裸工具名起点在无 '<'/']' 更早命中时生效（典型：串接的 `Bash{...}Bash{...}`）
            let start = match (lt, bare) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            // step_tool_tag 已确认 buf 开头不是工具起点；若起点在中间则先剥离前缀
            let Some(start) = start else {
                let whole = std::mem::take(&mut self.buf);
                self.after_tag = false;
                self.emit_visible(&mut text, &whole);
                break;
            };

            if start > 0 {
                let head = self.buf[..start].to_string();
                let quoted = self.is_quoted_after(&head);
                self.buf.drain(..start);
                self.after_tag = false;
                self.emit_visible(&mut text, &head);
                if quoted {
                    let one = self.buf[..1].to_string();
                    self.buf.drain(..1);
                    self.emit_visible(&mut text, &one);
                    continue;
                }
                // 回到循环顶，让 step_tool_tag 在起点处重新判定
                continue;
            } else if self.quote.is_quoted() {
                let one = self.buf[..1].to_string();
                self.buf.drain(..1);
                self.emit_visible(&mut text, &one);
                continue;
            }

            // 1) DeepSeek DSML 标签
            match parse_dsml_tag(&self.buf) {
                DsmlTagMatch::Incomplete => {
                    if end {
                        let tail = std::mem::take(&mut self.buf);
                        if tail.contains("DSML") {
                            self.truncated = true;
                        } else {
                            self.emit_visible(&mut text, &tail);
                        }
                    } else {
                        holding_call = self.buf.contains("DSML");
                    }
                    break;
                }
                // 合法闭合 invoke 不带属性；模型退化时会把开启标签写成带 name 属性的
                // “闭合形态”，这里不区分 closing，只要带 name 就按 invoke 开启标签还原，
                // 避免其后 parameter 正文漏成可见文本
                DsmlTagMatch::Matched { len, closing, kind, attrs, .. } => {
                    if kind == "invoke" {
                        let parsed_attrs = parse_attributes(attrs);
                        let attr_name = attr_value(&parsed_attrs, "name")
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        // 真正不带属性的闭合 invoke 直接跳过；否则按开启标签解析参数体
                        if !closing || !attr_name.is_empty() {
                            match parse_dsml_invoke_body(&self.buf[len..], &attr_name, end) {
                                BlockParse::Wait => {
                                    holding_call = true;
                                    break;
                                }
                                BlockParse::Ready { mut call, consumed } => {
                                    // 模型漏写 name 属性时，从参数里的 toolName 还原为 DeferExecuteTool
                                    if call.name.is_empty() {
                                        let has_tool_name = call
                                            .arguments
                                            .get("toolName")
                                            .or_else(|| call.arguments.get("tool_name"))
                                            .and_then(Value::as_str)
                                            .map(str::trim)
                                            .is_some_and(|s| !s.is_empty());
                                        if has_tool_name {
                                            call.name = "DeferExecuteTool".to_string();
                                        }
                                    }
                                    if !call.name.is_empty() {
                                        calls.push(call);
                                        self.buf.drain(..len + consumed);
                                        self.after_tag = true;
                                        continue;
                                    }
                                    // 无法确定工具名：只跳过标签头，正文按普通文本处理
                                    self.buf.drain(..len);
                                    self.after_tag = true;
                                    continue;
                                }
                                BlockParse::Truncated => {
                                    self.truncated = true;
                                    self.buf.clear();
                                    break;
                                }
                            }
                        }
                    }
                    self.buf.drain(..len);
                    self.after_tag = true;
                    continue;
                }
                DsmlTagMatch::None => {}
            }

            // 2) <tool_call> / <toolcall> 及残留闭合标签
            if let Some(close_len) = ["</tool_call>", "</tool_calls>", "</toolcall>"]
                .iter()
                .find(|t| self.buf.starts_with(*t))
                .map(|t| t.len())
            {
                self.buf.drain(..close_len);
                self.after_tag = true;
                continue;
            }
            if self.buf.starts_with("<tool_call>")
                || self.buf.starts_with("<tool_call ")
                || self.buf.starts_with("<toolcall>")
            {
                let Some(head_end) = self.buf.find('>') else {
                    if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                        holding_call = true;
                        break;
                    }
                    self.truncated = true;
                    self.buf.clear();
                    break;
                };
                let open_len = head_end + 1;
                let attrs = if self.buf.starts_with("<tool_call ") {
                    parse_attributes(&self.buf["<tool_call ".len()..head_end])
                } else {
                    Vec::new()
                };
                let named = attr_value(&attrs, "name").map(str::to_string);
                let inner_ws = skip_ws(&self.buf, open_len);
                if inner_ws == self.buf.len() {
                    if !end {
                        holding_call = true;
                        break;
                    }
                    self.buf.clear();
                    self.after_tag = true;
                    break;
                }
                if !matches!(parse_dsml_tag(&self.buf[inner_ws..]), DsmlTagMatch::None) {
                    self.buf.drain(..inner_ws);
                    self.after_tag = true;
                    continue;
                }
                if let Some((close_rel, close_len)) = find_tool_call_close(&self.buf[open_len..]) {
                    let region = &self.buf[open_len..open_len + close_rel];
                    let parsed = if region.contains("<arg_key>") {
                        parse_glm_args(region)
                    } else {
                        parse_tool_call_json(region, named.as_deref())
                    };
                    if let Some(call) = parsed {
                        calls.push(call);
                        self.buf.drain(..open_len + close_rel + close_len);
                        self.after_tag = true;
                        continue;
                    }
                    let head_txt = self.buf[..open_len].to_string();
                    self.buf.drain(..open_len);
                    self.emit_visible(&mut text, &head_txt);
                    continue;
                }
                if !end {
                    holding_call = true;
                    break;
                }
                let region = &self.buf[open_len..];
                if let Some(obj_end) = find_json_object_end(region) {
                    if let Some(call) = parse_tool_call_json(&region[..obj_end], named.as_deref()) {
                        calls.push(call);
                        self.buf.drain(..open_len + obj_end);
                        self.after_tag = true;
                        continue;
                    }
                }
                self.truncated = true;
                self.buf.clear();
                break;
            }

            // 3) Anthropic / XML <function_calls> 与 <invoke name="...">
            if let Some(wrap_len) = [
                "<function_calls>",
                "</function_calls>",
                "<antml:function_calls>",
                "</antml:function_calls>",
            ]
            .iter()
            .find(|t| self.buf.starts_with(*t))
            .map(|t| t.len())
            {
                let is_open = !self.buf.starts_with("</");
                if is_open {
                    let next_ws = skip_ws(&self.buf, wrap_len);
                    if next_ws == self.buf.len() {
                        if !end {
                            holding_call = true;
                            break;
                        }
                        let head_txt = std::mem::take(&mut self.buf);
                        self.emit_visible(&mut text, &head_txt);
                        break;
                    }
                    let rest = &self.buf[next_ws..];
                    if could_start_known_tag(rest)
                        && !rest.starts_with("<invoke ")
                        && !rest.starts_with("<antml:invoke ")
                        && !end
                    {
                        holding_call = true;
                        break;
                    }
                    if rest.starts_with("<invoke ") || rest.starts_with("<antml:invoke ") {
                        let inv_prefix = if rest.starts_with("<antml:invoke ") {
                            "<antml:invoke ".len()
                        } else {
                            "<invoke ".len()
                        };
                        match rest[inv_prefix..].find('>') {
                            None if !end && rest.len() <= MAX_XML_HEAD_BYTES => {
                                holding_call = true;
                                break;
                            }
                            Some(head_rel) => {
                                let attrs =
                                    parse_attributes(&rest[inv_prefix..inv_prefix + head_rel]);
                                let name = attr_value(&attrs, "name").unwrap_or("");
                                if self.is_allowed_tool(name) {
                                    self.buf.drain(..next_ws);
                                    self.after_tag = true;
                                    continue;
                                }
                            }
                            None => {}
                        }
                    }
                    let head_txt = self.buf[..wrap_len].to_string();
                    self.buf.drain(..wrap_len);
                    self.emit_visible(&mut text, &head_txt);
                    continue;
                } else if self.after_tag {
                    self.buf.drain(..wrap_len);
                    continue;
                }
            }

            if self.buf.starts_with("<invoke ") || self.buf.starts_with("<antml:invoke ") {
                let prefix_len = if self.buf.starts_with("<antml:invoke ") {
                    "<antml:invoke ".len()
                } else {
                    "<invoke ".len()
                };
                let Some(head_rel) = self.buf[prefix_len..].find('>') else {
                    if !end && self.buf.len() <= MAX_XML_HEAD_BYTES {
                        holding_call = true;
                        break;
                    }
                    let one = self.buf[..1].to_string();
                    self.buf.drain(..1);
                    self.emit_visible(&mut text, &one);
                    continue;
                };
                let open_len = prefix_len + head_rel + 1;
                let attrs = parse_attributes(&self.buf[prefix_len..prefix_len + head_rel]);
                let name = attr_value(&attrs, "name")
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if self.is_allowed_tool(&name) {
                    match parse_xml_invoke_body(&self.buf[open_len..], &name, end) {
                        BlockParse::Wait => {
                            holding_call = true;
                            break;
                        }
                        BlockParse::Ready { call, consumed } => {
                            calls.push(call);
                            self.buf.drain(..open_len + consumed);
                            self.after_tag = true;
                            continue;
                        }
                        BlockParse::Truncated => {
                            self.truncated = true;
                            self.buf.clear();
                            break;
                        }
                    }
                }
            }

            if !end && could_start_known_tag(&self.buf) {
                break;
            }

            self.buf.drain(..1);
            self.emit_visible(&mut text, "<");
        }

        Ok(PushOutput {
            text,
            calls,
            holding_call,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_chunks(input: &str, allowed: &[&str], step: usize) -> (String, Vec<TextToolCall>, bool) {
        let mut parser = TextToolParser::new(allowed.iter().copied());
        let mut text = String::new();
        let mut calls = Vec::new();
        if step == 0 {
            let out = parser.push(input).unwrap();
            text.push_str(&out.text);
            calls.extend(out.calls);
        } else {
            let chars: Vec<char> = input.chars().collect();
            for chunk in chars.chunks(step) {
                let piece: String = chunk.iter().collect();
                let out = parser.push(&piece).unwrap();
                text.push_str(&out.text);
                calls.extend(out.calls);
            }
        }
        let tail = parser.finish().unwrap();
        text.push_str(&tail.text);
        calls.extend(tail.calls);
        (text, calls, parser.had_truncated_call())
    }

    #[test]
    fn parses_dsml_tool_search_fullwidth_and_ascii_pipes_across_arbitrary_splits() {
        let samples = [
            r#"<｜｜DSML｜｜ calls> <｜｜DSML｜｜ invoke name="ToolSearch"> <｜｜DSML｜｜ parameter name="tool_names" string="false">["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]</｜｜DSML｜｜ parameter> </｜｜DSML｜｜ invoke> </｜｜DSML｜｜ calls>"#,
            r#"< | | DSML | | calls> < | | DSML | | invoke name="ToolSearch"> < | | DSML | | parameter name="tool_names" string="false">["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]</ | | DSML | | parameter> </ | | DSML | | invoke> </ | | DSML | | calls>"#,
            "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"ToolSearch\">\n<｜DSML｜parameter name=\"tool_names\" string=\"false\">[\"pwsh\", \"mcp__mem0__mem0_search\", \"read\", \"write\", \"edit\"]</｜DSML｜parameter>\n</invoke>\n</function_calls>",
        ];
        for sample in samples {
            for step in [0, 1, 2, 5, 13] {
                let (text, calls, trunc) =
                    run_chunks(sample, &["ToolSearch", "DeferExecuteTool", "pwsh"], step);
                assert!(!trunc, "step={step}");
                assert_eq!(text, "", "step={step} 不应泄漏任何 DSML 或空白");
                assert_eq!(calls.len(), 1, "step={step}");
                assert_eq!(calls[0].name, "ToolSearch");
                assert_eq!(
                    calls[0].arguments,
                    json!({ "tool_names": ["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"] })
                );
            }
        }
    }

    #[test]
    fn parses_parallel_dsml_defer_execute_and_preserves_leading_prose() {
        let input = concat!(
            "我先查看这两个文件。\n",
            "<｜｜DSML｜｜ calls>",
            "<｜｜DSML｜｜ invoke name=\"DeferExecuteTool\">",
            "<｜｜DSML｜｜ parameter name=\"toolName\" string=\"true\">read</｜｜DSML｜｜ parameter>",
            "<｜｜DSML｜｜ parameter name=\"params\" string=\"false\">{\"path\":\"a.rs\"}</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke>",
            "<｜｜DSML｜｜ invoke name=\"DeferExecuteTool\">",
            "<｜｜DSML｜｜ parameter name=\"toolName\" string=\"true\">write</｜｜DSML｜｜ parameter>",
            "<｜｜DSML｜｜ parameter name=\"params\" string=\"false\">{\"path\":\"b.html\",\"content\":\"<div>a < b</div>\"}</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke>",
            "</｜｜DSML｜｜ calls>"
        );
        for step in [0, 1, 3, 9] {
            let (text, calls, trunc) =
                run_chunks(input, &["ToolSearch", "DeferExecuteTool", "read", "write"], step);
            assert!(!trunc);
            assert_eq!(text, "我先查看这两个文件。\n");
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].name, "DeferExecuteTool");
            assert_eq!(
                calls[0].arguments,
                json!({ "toolName": "read", "params": { "path": "a.rs" } })
            );
            assert_eq!(calls[1].name, "DeferExecuteTool");
            assert_eq!(
                calls[1].arguments,
                json!({ "toolName": "write", "params": { "path": "b.html", "content": "<div>a < b</div>" } })
            );
        }
    }

    #[test]
    fn preserves_dsml_and_xml_examples_inside_code_fences_and_backticks() {
        let sample_call = r#"<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name="ToolSearch"><｜｜DSML｜｜ parameter name="tool_names" string="false">["read"]</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>"#;
        for doc in [
            format!("示例：\n```xml\n{sample_call}\n```\n结束。"),
            format!("行内 `{sample_call}` 说明。"),
            format!("引用：\n> {sample_call}\n完成。"),
        ] {
            for step in [0, 1, 7] {
                let (text, calls, trunc) = run_chunks(&doc, &["ToolSearch", "read"], step);
                assert!(!trunc);
                assert!(calls.is_empty(), "代码块/引用内不应误解析为调用: {doc}");
                assert_eq!(text, doc);
            }
        }
    }

    #[test]
    fn parses_tool_call_json_and_strips_stray_closers() {
        let json_call = "先执行命令。\n<tool_call>{\"name\":\"pwsh\",\"arguments\":{\"command\":\"ls\"}}</tool_call>";
        for step in [0, 1, 4] {
            let (text, calls, trunc) = run_chunks(json_call, &["pwsh"], step);
            assert!(!trunc);
            assert_eq!(text, "先执行命令。\n");
            assert_eq!(
                calls,
                vec![TextToolCall {
                    name: "pwsh".into(),
                    arguments: json!({"command": "ls"})
                }]
            );
        }

        let stray = "</｜｜DSML｜｜ calls>";
        for step in [0, 1, 3] {
            let (text, calls, trunc) = run_chunks(stray, &["pwsh"], step);
            assert!(!trunc);
            assert_eq!(text, "");
            assert!(calls.is_empty());
        }
    }

    #[test]
    fn parses_bare_dsml_invoke_without_calls_wrapper() {
        // 复现失败会话 8ef0af70：模型漏掉 calls 外层包裹，直接输出裸 invoke 块，
        // 且后续 invoke 的开头被写成带属性的闭合形态
        // DSML 前缀用 unicode 转义拼出（全角竖线 + DSML + 全角竖线），避免字面量歧义
        let p = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} ";
        let input = format!(
            concat!(
                "<{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Read</{p}parameter>\n",
                "<{p}parameter name=\"params\" string=\"false\">{{\"file_path\": \"e:\\\\yysls\\\\yysls-storage-router\\\\README.md\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "<{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Read</{p}parameter name=\"params\" string=\"false\">{{\"file_path\": \"e:\\\\yysls\\\\yysls-storage-router\\\\docs\\\\DESIGN.md\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "</{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Bash</{p}parameter name=\"params\" string=\"false\">{{\"command\": \"ls -la\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "</{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Read</{p}parameter name=\"params\" string=\"false\">{{\"file_path\": \"e:\\\\yysls\\\\yysls-storage-router\\\\router.ps1\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "</{p}calls>",
            ),
            p = p
        );
        let (text, calls, _trunc) =
            run_chunks(&input, &["ToolSearch", "DeferExecuteTool", "Read", "Bash"], 0);
        // 修复后：四个 invoke 全部还原（含闭合形态开头与粘连的闭合形态 parameter），
        // 正文不泄漏任何 DSML 标记
        assert!(!text.contains("invoke name="), "不应把 DSML invoke 标记当正文泄漏");
        assert_eq!(calls.len(), 4, "四个 invoke 块都应还原");
        assert_eq!(calls[0].name, "DeferExecuteTool");
        assert_eq!(calls[0].arguments["toolName"], "Read");
        assert_eq!(
            calls[0].arguments["params"]["file_path"],
            "e:\\yysls\\yysls-storage-router\\README.md"
        );
        assert_eq!(
            calls[1].arguments["params"]["file_path"],
            "e:\\yysls\\yysls-storage-router\\docs\\DESIGN.md",
            "粘连的闭合形态 parameter 不应丢掉 params"
        );
        assert_eq!(calls[2].arguments["params"]["command"], "ls -la");
        assert_eq!(calls[3].arguments["params"]["file_path"], "e:\\yysls\\yysls-storage-router\\router.ps1");
    }

    #[test]
    fn recovers_closing_shape_invoke_openers_without_leaking_params() {
        // 复现会话 8ef0af70 第二轮：模型把每个 invoke 开头都写成带 name 属性的
        // “闭合形态”，参数块本身完整；修复后应按开启标签还原，正文不泄漏参数
        let p = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} ";
        let input = format!(
            concat!(
                "</{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Bash</{p}parameter>\n",
                "<{p}parameter name=\"params\" string=\"false\">{{\"command\": \"echo one\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "</{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Bash</{p}parameter>\n",
                "<{p}parameter name=\"params\" string=\"false\">{{\"command\": \"echo two\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "</{p}calls>",
            ),
            p = p
        );
        let (text, calls, trunc) =
            run_chunks(&input, &["ToolSearch", "DeferExecuteTool", "Bash"], 0);
        assert!(!trunc);
        assert_eq!(text, "", "参数正文不应泄漏为可见文本");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "DeferExecuteTool");
        assert_eq!(calls[0].arguments["toolName"], "Bash");
        assert_eq!(calls[0].arguments["params"]["command"], "echo one");
        assert_eq!(calls[1].arguments["params"]["command"], "echo two");
    }

    #[test]
    fn recovers_tag_name_as_tool_format() {
        // 复现会话 f142322d：模型自造“标签名即工具名”形态，
        // [ToolSearch tool_names=[...]]</ToolSearch> 与 <DeferExecuteTool toolName=".." params={..}>...</DeferExecuteTool>
        let input = r#"我先确认相关文件内容，再修改启动入口、提权逻辑与发布清单。

[ToolSearch tool_names=["Read","Edit","Bash"]]
</ToolSearch>

<DeferExecuteTool toolName="Read" params={"file_path":"e:\\yysls\\yysls-storage-router\\Start-GUI.cmd"}>
</DeferExecuteTool>

<DeferExecuteTool toolName="Read" params={"file_path":"e:\\yysls\\yysls-storage-router\\gui.ps1","limit":25,"offset":120}>
</DeferExecuteTool>"#;
        let (text, calls, trunc) =
            run_chunks(input, &["ToolSearch", "DeferExecuteTool", "Read", "Edit", "Bash"], 0);
        assert!(!trunc);
        assert_eq!(text.trim(), "我先确认相关文件内容，再修改启动入口、提权逻辑与发布清单。");
        assert_eq!(calls.len(), 3, "应还原出 1 个 ToolSearch + 2 个 DeferExecuteTool");
        assert_eq!(calls[0].name, "ToolSearch");
        assert_eq!(calls[0].arguments["tool_names"], json!(["Read", "Edit", "Bash"]));
        assert_eq!(calls[1].name, "DeferExecuteTool");
        assert_eq!(calls[1].arguments["toolName"], "Read");
        assert_eq!(
            calls[1].arguments["params"]["file_path"],
            "e:\\yysls\\yysls-storage-router\\Start-GUI.cmd"
        );
        assert_eq!(calls[2].arguments["params"]["limit"], 25);
        assert_eq!(calls[2].arguments["params"]["offset"], 120);
    }

    #[test]
    fn recovers_invoke_missing_name_and_glued_parameter() {
        // 复现会话 9b39624e 的两种退化：
        // A) invoke 漏写 name 属性，参数里有 toolName → 应还原为 DeferExecuteTool；
        // B) 参数开启标签被写成闭合形态（粘连），不应丢掉 params 导致空参数调用
        let p = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} ";
        let input = format!(
            concat!(
                "<{p}invoke>\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Grep</{p}parameter>\n",
                "<{p}parameter name=\"params\" string=\"false\">{{\"pattern\":\"x\"}}</{p}parameter>\n",
                "</{p}invoke>\n",
                "<{p}invoke name=\"DeferExecuteTool\">\n",
                "<{p}parameter name=\"toolName\" string=\"true\">Read</{p}parameter name=\"params\" string=\"false\">{{\"file_path\":\"a.rs\"}}</{p}parameter>\n",
                "</{p}invoke>",
            ),
            p = p
        );
        let (text, calls, trunc) =
            run_chunks(&input, &["ToolSearch", "DeferExecuteTool", "Grep", "Read"], 0);
        assert!(!trunc);
        assert_eq!(text.trim(), "", "参数值不应漏成正文");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "DeferExecuteTool");
        assert_eq!(calls[0].arguments["toolName"], "Grep");
        assert_eq!(calls[0].arguments["params"]["pattern"], "x");
        assert_eq!(calls[1].name, "DeferExecuteTool");
        assert_eq!(calls[1].arguments["toolName"], "Read");
        assert_eq!(calls[1].arguments["params"]["file_path"], "a.rs");
    }

    #[test]
    fn recovers_bare_and_tagged_json_object_formats() {
        // 复现会话 4f179683：
        // A) 裸工具名紧跟 JSON 串接：Bash{...}Bash{...}（无任何定界）
        // B) 标签名后紧跟 JSON：<DeferExecuteTool{...}>、[ToolSearch{...}]
        let input = concat!(
            "先确认改动。\n",
            "Bash{\"command\":\"git status\",\"description\":\"状态\"}",
            "Bash{\"command\":\"git diff\",\"description\":\"差异\"}\n",
            "[ToolSearch{\"tool_names\":[\"Bash\",\"Read\"]}]\n",
            "<DeferExecuteTool{\"toolName\":\"Bash\",\"params\":{\"command\":\"cargo test\"}}>"
        );
        let (text, calls, trunc) = run_chunks(
            input,
            &["ToolSearch", "DeferExecuteTool", "Bash", "Read"],
            0,
        );
        assert!(!trunc);
        assert_eq!(text.trim(), "先确认改动。");
        assert_eq!(calls.len(), 4, "2 个裸 Bash + 1 个 ToolSearch + 1 个角括号 DeferExecuteTool");
        assert_eq!(calls[0].name, "Bash");
        assert_eq!(calls[0].arguments["command"], "git status");
        assert_eq!(calls[1].arguments["command"], "git diff");
        assert_eq!(calls[2].name, "ToolSearch");
        assert_eq!(calls[2].arguments["tool_names"], json!(["Bash", "Read"]));
        assert_eq!(calls[3].name, "DeferExecuteTool");
        assert_eq!(calls[3].arguments["toolName"], "Bash");
        assert_eq!(calls[3].arguments["params"]["command"], "cargo test");
    }

    #[test]
    fn recovers_field_tag_toolname_params_format() {
        // 复现会话 4f179683 第 768 行：模型把工具名与参数拆成 <toolName>/<params> 字段标签，
        // 并在末尾多写一个残留闭合标签 </ToolSearch>
        let input = concat!(
            "我先加载工具，复核工作区改动与相关文档现状。\n\n",
            "<toolName>ToolSearch</toolName>\n",
            "<params>{\"tool_names\":[\"Bash\",\"Read\",\"Grep\",\"Edit\"]}</params>\n",
            "</ToolSearch>\n",
            "<toolName>DeferExecuteTool</toolName>\n",
            "<params>{\"toolName\":\"Bash\",\"params\":{\"command\":\"ls\"}}</params>"
        );
        let allowed = ["ToolSearch", "DeferExecuteTool", "Bash", "Read", "Grep", "Edit"];
        for step in [0, 1, 5, 11] {
            let (text, calls, trunc) = run_chunks(input, &allowed, step);
            assert!(!trunc, "step={step}");
            assert_eq!(text.trim(), "我先加载工具，复核工作区改动与相关文档现状。", "step={step}");
            assert_eq!(calls.len(), 2, "step={step}");
            assert_eq!(calls[0].name, "ToolSearch");
            assert_eq!(calls[0].arguments["tool_names"], json!(["Bash", "Read", "Grep", "Edit"]));
            assert_eq!(calls[1].name, "DeferExecuteTool");
            assert_eq!(calls[1].arguments["toolName"], "Bash");
            assert_eq!(calls[1].arguments["params"]["command"], "ls");
        }
    }

    #[test]
    fn swallows_stray_gt_after_call() {
        // 复现会话 4f179683 第 791/829 行：调用后多写的孤立 `>` 漏成可见文本
        let input = concat!(
            "我先确认最新提交内容和文档状态。\n\n",
            "<toolName>ToolSearch</toolName>\n",
            "<params>{\"tool_names\":[\"Bash\"]}</params>\n",
            "</ToolSearch>\n>\n\n"
        );
        let allowed = ["ToolSearch", "DeferExecuteTool", "Bash"];
        for step in [0, 1, 7] {
            let (text, calls, trunc) = run_chunks(input, &allowed, step);
            assert!(!trunc, "step={step}");
            assert_eq!(text.trim(), "我先确认最新提交内容和文档状态。", "step={step}");
            assert_eq!(calls.len(), 1, "step={step}");
            assert_eq!(calls[0].name, "ToolSearch");
        }
    }

    #[test]
    fn recovers_bracket_delimited_dsml_tags() {
        // 复现会话 4f179683 第 863 行：模型把 DSML 分隔符写成 `<[DSML] ...>` 方括号形态
        let input = concat!(
            "<[DSML] calls>\n",
            "<[DSML] invoke name=\"Read\">\n",
            "<[DSML] parameter name=\"file_path\" string=\"true\">e:\\yysls\\shiyin\\README.md</[DSML] parameter>\n",
            "<[DSML] parameter name=\"limit\" string=\"false\">10</[DSML] parameter>\n",
            "<[DSML] parameter name=\"offset\" string=\"false\">139</[DSML] parameter>\n",
            "</[DSML] invoke>\n",
            "<[DSML] invoke name=\"Grep\">\n",
            "<[DSML] parameter name=\"-n\" string=\"false\">true</[DSML] parameter>\n",
            "<[DSML] parameter name=\"pattern\" string=\"true\">power_guard|PowerGuard</[DSML] parameter>\n",
            "</[DSML] invoke>\n",
            "</[DSML] calls>"
        );
        let allowed = ["ToolSearch", "DeferExecuteTool", "Read", "Grep"];
        for step in [0, 1, 5, 13] {
            let (text, calls, trunc) = run_chunks(input, &allowed, step);
            assert!(!trunc, "step={step}");
            assert_eq!(text, "", "step={step}");
            assert_eq!(calls.len(), 2, "step={step}");
            assert_eq!(calls[0].name, "Read");
            assert_eq!(calls[0].arguments["file_path"], "e:\\yysls\\shiyin\\README.md");
            assert_eq!(calls[0].arguments["limit"], 10);
            assert_eq!(calls[0].arguments["offset"], 139);
            assert_eq!(calls[1].name, "Grep");
            assert_eq!(calls[1].arguments["pattern"], "power_guard|PowerGuard");
        }
    }
}
