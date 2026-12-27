//! Chat template formatting (matching `metal-lm` conventions) and incremental
//! `<think>`-safe streaming tool-call parser supporting `<tool_call>` XML variants,
//! Qwen/Hermes `<function=...>`, Mistral `[TOOL_CALLS]`, Llama `<|python_tag|>`,
//! fenced JSON tool blocks, and bare JSON tool calls.

use std::collections::HashSet;

use crate::json::Value;

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: String, // "system" | "user" | "assistant" | "tool"
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(name.into()),
        }
    }

    pub fn to_openai_value(&self) -> Value {
        let mut obj = Value::object();
        obj.insert("role", Value::from(self.role.as_str()));
        if self.role == "assistant" && !self.tool_calls.is_empty() {
            if self.content.is_empty() {
                obj.insert("content", Value::Null);
            } else {
                obj.insert("content", Value::from(self.content.as_str()));
            }
            let tcs: Vec<Value> = self
                .tool_calls
                .iter()
                .map(|tc| {
                    let mut f = Value::object();
                    f.insert("name", Value::from(tc.name.as_str()));
                    f.insert("arguments", Value::from(tc.arguments.to_json_string()));
                    let mut item = Value::object();
                    item.insert("id", Value::from(tc.id.as_str()));
                    item.insert("type", Value::from("function"));
                    item.insert("function", f);
                    item
                })
                .collect();
            obj.insert("tool_calls", Value::Array(tcs));
        } else {
            obj.insert("content", Value::from(self.content.as_str()));
        }
        if let Some(id) = &self.tool_call_id {
            obj.insert("tool_call_id", Value::from(id.as_str()));
        }
        if let Some(name) = &self.tool_name {
            obj.insert("name", Value::from(name.as_str()));
        }
        obj
    }

    pub fn to_saved_value(&self) -> Value {
        self.to_openai_value()
    }

    pub fn from_saved_value(v: &Value) -> Option<Self> {
        let role = v.get_str("role")?.to_string();
        let content = v.get_str("content").unwrap_or("").to_string();
        let mut tool_calls = Vec::new();
        if let Some(arr) = v.get("tool_calls").and_then(|t| t.as_array()) {
            for item in arr {
                let id = item.get_str("id").unwrap_or("call_0").to_string();
                if let Some(f) = item.get("function") {
                    let name = f.get_str("name").unwrap_or("").to_string();
                    let args = match f.get("arguments") {
                        Some(Value::String(s)) => {
                            Value::parse(s).unwrap_or_else(|_| Value::object())
                        }
                        Some(other) => other.clone(),
                        None => Value::object(),
                    };
                    if !name.is_empty() {
                        tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments: args,
                        });
                    }
                }
            }
        }
        Some(Self {
            role,
            content,
            tool_calls,
            tool_call_id: v.get_str("tool_call_id").map(ToString::to_string),
            tool_name: v.get_str("name").map(ToString::to_string),
        })
    }
}

fn build_tool_system_section(tools_json: &[Value]) -> String {
    if tools_json.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = tools_json.iter().map(|t| t.to_json_string()).collect();
    format!(
        "\n\n# Tools\n\n\
         You may call one or more functions to assist with the user request.\n\n\
         You are provided with function signatures within <tools></tools> XML tags:\n\
         <tools>\n{}\n</tools>\n\n\
         For each function call, return a json object with function name and arguments \
         within <tool_call></tool_call> XML tags (do NOT wrap tool calls in markdown fences or plain JSON):\n\
         <tool_call>\n{{\"name\": <function-name>, \"arguments\": <args-json-object>}}\n</tool_call>",
        lines.join("\n")
    )
}

/// Extracts tool function names from OpenAI-style tool schema JSON objects.
pub fn tool_names_from_schemas(tools_json: &[Value]) -> Vec<String> {
    tools_json
        .iter()
        .filter_map(|t| {
            t.get("function")
                .and_then(|f| f.get_str("name"))
                .or_else(|| t.get_str("name"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .collect()
}

fn serialize_tool_calls_xml(calls: &[ToolCall]) -> String {
    calls
        .iter()
        .map(|tc| {
            let mut obj = Value::object();
            obj.insert("name", Value::from(tc.name.as_str()));
            obj.insert("arguments", tc.arguments.clone());
            format!("<tool_call>\n{}\n</tool_call>", obj.to_json_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats messages into the model's native chat template with deterministic prefixes
/// so `metal-lm`'s LCP KV-cache reuse hits across every agent turn.
pub fn format_messages(
    chat_template: &str,
    messages: &[Message],
    tools_json: &[Value],
    add_generation_prompt: bool,
) -> String {
    match chat_template.to_ascii_lowercase().as_str() {
        "chatml" => format_chatml(messages, tools_json, add_generation_prompt),
        "llama3" => format_llama3(messages, tools_json, add_generation_prompt),
        "gemma" => format_gemma(messages, tools_json, add_generation_prompt),
        "phi" => format_phi(messages, tools_json, add_generation_prompt),
        "mistral" => format_mistral(messages, tools_json),
        _ => format_chatml(messages, tools_json, add_generation_prompt),
    }
}

fn split_leading_system(messages: &[Message]) -> (String, &[Message]) {
    let mut sys_parts = Vec::new();
    let mut idx = 0;
    while idx < messages.len() && messages[idx].role == "system" {
        if !messages[idx].content.is_empty() {
            sys_parts.push(messages[idx].content.as_str());
        }
        idx += 1;
    }
    (sys_parts.join("\n\n"), &messages[idx..])
}

fn format_chatml(messages: &[Message], tools: &[Value], gen_prompt: bool) -> String {
    let (mut sys, rest) = split_leading_system(messages);
    if !tools.is_empty() {
        if sys.is_empty() {
            sys = "You are velox, a helpful local coding agent.".to_string();
        }
        sys.push_str(&build_tool_system_section(tools));
    }

    let mut out = String::new();
    if !sys.is_empty() {
        out.push_str(&format!("<|im_start|>system\n{sys}<|im_end|>\n"));
    }

    let mut i = 0;
    while i < rest.len() {
        let m = &rest[i];
        if m.role == "tool" {
            // Group consecutive tool responses into one user turn (Qwen2.5/Qwen3 ChatML spec).
            let mut blocks = Vec::new();
            while i < rest.len() && rest[i].role == "tool" {
                blocks.push(format!(
                    "<tool_response>\n{}\n</tool_response>",
                    rest[i].content
                ));
                i += 1;
            }
            out.push_str(&format!(
                "<|im_start|>user\n{}<|im_end|>\n",
                blocks.join("\n")
            ));
            continue;
        }
        if m.role == "assistant" {
            let body = if !m.tool_calls.is_empty() {
                let xml = serialize_tool_calls_xml(&m.tool_calls);
                if m.content.is_empty() {
                    xml
                } else {
                    format!("{}\n{xml}", m.content)
                }
            } else {
                m.content.clone()
            };
            out.push_str(&format!("<|im_start|>assistant\n{body}<|im_end|>\n"));
        } else {
            out.push_str(&format!("<|im_start|>{}\n{}<|im_end|>\n", m.role, m.content));
        }
        i += 1;
    }

    if gen_prompt {
        out.push_str("<|im_start|>assistant\n");
    }
    out
}

fn format_llama3(messages: &[Message], tools: &[Value], gen_prompt: bool) -> String {
    let (mut sys, rest) = split_leading_system(messages);
    if !tools.is_empty() {
        sys.push_str(&build_tool_system_section(tools));
    }
    let mut out = String::from("<|begin_of_text|>");
    if !sys.is_empty() {
        out.push_str(&format!(
            "<|start_header_id|>system<|end_header_id|>\n\n{sys}<|eot_id|>"
        ));
    }
    for m in rest {
        if m.role == "tool" {
            out.push_str(&format!(
                "<|start_header_id|>ipython<|end_header_id|>\n\n{}<|eot_id|>",
                m.content
            ));
        } else if m.role == "assistant" && !m.tool_calls.is_empty() {
            let xml = serialize_tool_calls_xml(&m.tool_calls);
            let body = if m.content.is_empty() {
                xml
            } else {
                format!("{}\n{xml}", m.content)
            };
            out.push_str(&format!(
                "<|start_header_id|>assistant<|end_header_id|>\n\n{body}<|eot_id|>"
            ));
        } else {
            out.push_str(&format!(
                "<|start_header_id|>{}<|end_header_id|>\n\n{}<|eot_id|>",
                m.role, m.content
            ));
        }
    }
    if gen_prompt {
        out.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
    }
    out
}

fn format_gemma(messages: &[Message], tools: &[Value], gen_prompt: bool) -> String {
    let (mut sys, rest) = split_leading_system(messages);
    if !tools.is_empty() {
        sys.push_str(&build_tool_system_section(tools));
    }
    let mut out = String::new();
    let mut pending_sys = if sys.is_empty() {
        String::new()
    } else {
        format!("{sys}\n\n")
    };
    for m in rest {
        if m.role == "tool" {
            out.push_str(&format!(
                "<start_of_turn>user\n<tool_response>\n{}\n</tool_response><end_of_turn>\n",
                m.content
            ));
        } else if m.role == "assistant" {
            let body = if !m.tool_calls.is_empty() {
                let xml = serialize_tool_calls_xml(&m.tool_calls);
                if m.content.is_empty() {
                    xml
                } else {
                    format!("{}\n{xml}", m.content)
                }
            } else {
                m.content.clone()
            };
            out.push_str(&format!("<start_of_turn>model\n{body}<end_of_turn>\n"));
        } else {
            out.push_str(&format!(
                "<start_of_turn>user\n{pending_sys}{}<end_of_turn>\n",
                m.content
            ));
            pending_sys.clear();
        }
    }
    if gen_prompt {
        out.push_str("<start_of_turn>model\n");
    }
    out
}

fn format_phi(messages: &[Message], tools: &[Value], gen_prompt: bool) -> String {
    let (mut sys, rest) = split_leading_system(messages);
    if !tools.is_empty() {
        sys.push_str(&build_tool_system_section(tools));
    }
    let mut out = String::new();
    if !sys.is_empty() {
        out.push_str(&format!("<|system|>\n{sys}<|end|>\n"));
    }
    for m in rest {
        if m.role == "tool" {
            out.push_str(&format!(
                "<|user|>\n<tool_response>\n{}\n</tool_response><|end|>\n",
                m.content
            ));
        } else if m.role == "assistant" {
            let body = if !m.tool_calls.is_empty() {
                let xml = serialize_tool_calls_xml(&m.tool_calls);
                if m.content.is_empty() {
                    xml
                } else {
                    format!("{}\n{xml}", m.content)
                }
            } else {
                m.content.clone()
            };
            out.push_str(&format!("<|assistant|>\n{body}<|end|>\n"));
        } else {
            out.push_str(&format!("<|{}|>\n{}<|end|>\n", m.role, m.content));
        }
    }
    if gen_prompt {
        out.push_str("<|assistant|>\n");
    }
    out
}

fn format_mistral(messages: &[Message], tools: &[Value]) -> String {
    let mut out = String::new();
    let mut sys_prefix = String::new();
    let mut tools_injected = false;
    let tools_block = if tools.is_empty() {
        String::new()
    } else {
        format!(
            "[AVAILABLE_TOOLS] {} [/AVAILABLE_TOOLS]",
            Value::Array(tools.to_vec()).to_json_string()
        )
    };
    for m in messages {
        match m.role.as_str() {
            "system" => {
                sys_prefix.push_str(&m.content);
                sys_prefix.push_str("\n\n");
            }
            "user" => {
                if !tools_injected && !tools_block.is_empty() {
                    out.push_str(&tools_block);
                    tools_injected = true;
                }
                out.push_str(&format!("[INST] {sys_prefix}{} [/INST]", m.content));
                sys_prefix.clear();
            }
            "assistant" => {
                if !m.tool_calls.is_empty() {
                    let arr: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            let mut o = Value::object();
                            o.insert("name", Value::from(tc.name.as_str()));
                            o.insert("arguments", tc.arguments.clone());
                            o
                        })
                        .collect();
                    out.push_str(&format!(
                        " {}[TOOL_CALLS] {}</s>",
                        m.content,
                        Value::Array(arr).to_json_string()
                    ));
                } else {
                    out.push_str(&format!(" {}</s>", m.content));
                }
            }
            "tool" => {
                let mut o = Value::object();
                o.insert(
                    "call_id",
                    Value::from(m.tool_call_id.as_deref().unwrap_or("")),
                );
                o.insert("content", Value::from(m.content.as_str()));
                out.push_str(&format!("[TOOL_RESULTS] [{}] [/TOOL_RESULTS]", o.to_json_string()));
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Text(String),
    ThinkStart,
    Think(String),
    ThinkEnd,
    ToolCall(ToolCall),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Text,
    Think,
    XmlToolCall {
        open_tag: &'static str,
        close_tag: &'static str,
    },
    MistralToolCalls,
    PythonTag,
    FencedBlock,
    PassthroughFence,
    BareJson,
}

const OPEN_TAGS: &[&str] = &[
    "<tool_call>",
    "<tool_calls>",
    "<function_call>",
    "[TOOL_CALLS]",
    "<|python_tag|>",
    "<think>",
    "```",
];
const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";
const XML_OPEN: &str = "<tool_call>";
const XML_CLOSE: &str = "</tool_call>";
const XMLS_OPEN: &str = "<tool_calls>";
const XMLS_CLOSE: &str = "</tool_calls>";
const FN_OPEN: &str = "<function_call>";
const FN_CLOSE: &str = "</function_call>";
const MISTRAL_OPEN: &str = "[TOOL_CALLS]";
const PYTHON_TAG_OPEN: &str = "<|python_tag|>";
const PYTHON_TAG_ENDS: &[&str] = &["<|eom_id|>", "<|eot_id|>"];
const MAX_TOOL_BUFFER_BYTES: usize = 128 * 1024;
const MAX_BARE_JSON_BYTES: usize = 16 * 1024;

/// Incrementally separates prose, `<think>...</think>` reasoning blocks, and
/// tool calls across XML tags, Qwen/Hermes `<function=...>`, Mistral `[TOOL_CALLS]`,
/// Llama `<|python_tag|>`, fenced JSON tool blocks, and bare JSON tool calls.
pub struct StreamParser {
    buf: String,
    state: ParserState,
    next_call_num: usize,
    at_line_start: bool,
    known_tools: Option<HashSet<String>>,
}

impl StreamParser {
    pub fn new(start_call_num: usize) -> Self {
        Self {
            buf: String::new(),
            state: ParserState::Text,
            next_call_num: start_call_num,
            at_line_start: true,
            known_tools: None,
        }
    }

    /// Restricts implicit bare/fenced JSON detection to these active tool names,
    /// preventing false positives on legitimate JSON examples in assistant prose.
    pub fn with_known_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.known_tools = Some(names.into_iter().map(Into::into).collect());
        self
    }

    fn bare_detection_enabled(&self) -> bool {
        !matches!(&self.known_tools, Some(set) if set.is_empty())
    }

    fn push_text_event(events: &mut Vec<StreamEvent>, at_line_start: &mut bool, text: String) {
        if text.is_empty() {
            return;
        }
        *at_line_start = text.ends_with('\n');
        events.push(StreamEvent::Text(text));
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<StreamEvent> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.buf.push_str(chunk);
        let mut events = Vec::new();

        while !self.buf.is_empty() {
            match self.state {
                ParserState::Text => {
                    let tag_match = [
                        find_ascii_ci(&self.buf, XML_OPEN).map(|i| (i, XML_OPEN)),
                        find_ascii_ci(&self.buf, XMLS_OPEN).map(|i| (i, XMLS_OPEN)),
                        find_ascii_ci(&self.buf, FN_OPEN).map(|i| (i, FN_OPEN)),
                        find_ascii_ci(&self.buf, MISTRAL_OPEN).map(|i| (i, MISTRAL_OPEN)),
                        find_ascii_ci(&self.buf, PYTHON_TAG_OPEN).map(|i| (i, PYTHON_TAG_OPEN)),
                        find_ascii_ci(&self.buf, THINK_OPEN).map(|i| (i, THINK_OPEN)),
                    ]
                    .into_iter()
                    .flatten()
                    .min_by_key(|(i, _)| *i);

                    let fence_pos = if self.bare_detection_enabled() {
                        find_line_start_fence(&self.buf, self.at_line_start)
                    } else {
                        None
                    };

                    let bare_pos = if self.bare_detection_enabled() {
                        find_bare_json_start(&self.buf)
                    } else {
                        None
                    };

                    // Pick the earliest candidate among explicit tags, fenced blocks, and bare JSON.
                    #[derive(Clone, Copy)]
                    enum Hit {
                        Tag(&'static str),
                        Fence,
                        Bare,
                    }
                    let earliest = [
                        tag_match.map(|(i, t)| (i, 0u8, Hit::Tag(t))),
                        fence_pos.map(|i| (i, 1u8, Hit::Fence)),
                        bare_pos.map(|i| (i, 2u8, Hit::Bare)),
                    ]
                    .into_iter()
                    .flatten()
                    .min_by_key(|(i, prio, _)| (*i, *prio));

                    if let Some((pos, _, hit)) = earliest {
                        if pos > 0 {
                            let prefix = self.buf[..pos].to_string();
                            self.buf.drain(..pos);
                            Self::push_text_event(&mut events, &mut self.at_line_start, prefix);
                        }
                        match hit {
                            Hit::Tag(tag) => {
                                self.buf.drain(..tag.len());
                                match tag {
                                    THINK_OPEN => {
                                        self.state = ParserState::Think;
                                        events.push(StreamEvent::ThinkStart);
                                    }
                                    XML_OPEN => {
                                        self.state = ParserState::XmlToolCall {
                                            open_tag: XML_OPEN,
                                            close_tag: XML_CLOSE,
                                        };
                                    }
                                    XMLS_OPEN => {
                                        self.state = ParserState::XmlToolCall {
                                            open_tag: XMLS_OPEN,
                                            close_tag: XMLS_CLOSE,
                                        };
                                    }
                                    FN_OPEN => {
                                        self.state = ParserState::XmlToolCall {
                                            open_tag: FN_OPEN,
                                            close_tag: FN_CLOSE,
                                        };
                                    }
                                    PYTHON_TAG_OPEN => {
                                        self.state = ParserState::PythonTag;
                                    }
                                    _ => {
                                        self.state = ParserState::MistralToolCalls;
                                    }
                                }
                            }
                            Hit::Fence => {
                                self.state = ParserState::FencedBlock;
                            }
                            Hit::Bare => {
                                self.state = ParserState::BareJson;
                            }
                        }
                        continue;
                    }

                    let hold = longest_tag_prefix_suffix_ci(&self.buf, OPEN_TAGS);
                    let safe_len = self.buf.len() - hold;
                    if safe_len > 0 {
                        let out = self.buf[..safe_len].to_string();
                        self.buf.drain(..safe_len);
                        Self::push_text_event(&mut events, &mut self.at_line_start, out);
                    }
                    break;
                }
                ParserState::Think => {
                    if let Some(pos) = find_ascii_ci(&self.buf, THINK_CLOSE) {
                        if pos > 0 {
                            events.push(StreamEvent::Think(self.buf[..pos].to_string()));
                        }
                        self.buf.drain(..pos + THINK_CLOSE.len());
                        // Trim leading newlines immediately after </think>
                        let trimmed = self.buf.trim_start_matches(['\n', '\r']).len();
                        let drop_n = self.buf.len() - trimmed;
                        if drop_n > 0 {
                            self.buf.drain(..drop_n);
                        }
                        self.state = ParserState::Text;
                        self.at_line_start = true;
                        events.push(StreamEvent::ThinkEnd);
                        continue;
                    }
                    let hold = longest_tag_prefix_suffix_ci(&self.buf, &[THINK_CLOSE]);
                    let safe_len = self.buf.len() - hold;
                    if safe_len > 0 {
                        events.push(StreamEvent::Think(self.buf[..safe_len].to_string()));
                        self.buf.drain(..safe_len);
                    }
                    break;
                }
                ParserState::XmlToolCall {
                    open_tag,
                    close_tag,
                } => {
                    let Some(pos) = find_ascii_ci(&self.buf, close_tag) else {
                        if self.buf.len() > MAX_TOOL_BUFFER_BYTES {
                            let raw = std::mem::take(&mut self.buf);
                            self.state = ParserState::Text;
                            Self::push_text_event(
                                &mut events,
                                &mut self.at_line_start,
                                format!("{open_tag}{raw}"),
                            );
                        }
                        break;
                    };
                    let raw = self.buf[..pos].trim().to_string();
                    self.buf.drain(..pos + close_tag.len());
                    if self.buf.starts_with('\n') {
                        self.buf.drain(..1);
                    }
                    self.state = ParserState::Text;
                    self.at_line_start = true;
                    let calls = self.parse_calls(&raw, false);
                    if calls.is_empty() {
                        Self::push_text_event(
                            &mut events,
                            &mut self.at_line_start,
                            format!("{open_tag}{raw}{close_tag}"),
                        );
                    } else {
                        for c in calls {
                            events.push(StreamEvent::ToolCall(c));
                        }
                    }
                }
                ParserState::PythonTag => {
                    let end_tag = PYTHON_TAG_ENDS
                        .iter()
                        .filter_map(|t| find_ascii_ci(&self.buf, t).map(|i| (i, *t)))
                        .min_by_key(|(i, _)| *i);

                    if let Some((pos, tag)) = end_tag {
                        let raw = self.buf[..pos].trim().to_string();
                        self.buf.drain(..pos + tag.len());
                        self.state = ParserState::Text;
                        self.at_line_start = true;
                        let calls = self.parse_calls(&raw, false);
                        if calls.is_empty() {
                            Self::push_text_event(
                                &mut events,
                                &mut self.at_line_start,
                                format!("{PYTHON_TAG_OPEN}{raw}{tag}"),
                            );
                        } else {
                            for c in calls {
                                events.push(StreamEvent::ToolCall(c));
                            }
                        }
                        continue;
                    }

                    let trimmed_start = self.buf.len() - self.buf.trim_start().len();
                    let slice = &self.buf[trimmed_start..];
                    if (slice.starts_with('{') || slice.starts_with('['))
                        && let Some(end) = balanced_json_end(slice)
                    {
                        let raw = slice[..end].to_string();
                        self.buf.drain(..trimmed_start + end);
                        self.state = ParserState::Text;
                        let calls = self.parse_calls(&raw, false);
                        if calls.is_empty() {
                            Self::push_text_event(
                                &mut events,
                                &mut self.at_line_start,
                                format!("{PYTHON_TAG_OPEN}{raw}"),
                            );
                        } else {
                            for c in calls {
                                events.push(StreamEvent::ToolCall(c));
                            }
                        }
                        continue;
                    }

                    if self.buf.len() > MAX_TOOL_BUFFER_BYTES {
                        let raw = std::mem::take(&mut self.buf);
                        self.state = ParserState::Text;
                        Self::push_text_event(
                            &mut events,
                            &mut self.at_line_start,
                            format!("{PYTHON_TAG_OPEN}{raw}"),
                        );
                    }
                    break;
                }
                ParserState::MistralToolCalls => {
                    let trimmed_start = self.buf.len() - self.buf.trim_start().len();
                    let slice = &self.buf[trimmed_start..];
                    if slice.is_empty() {
                        break;
                    }
                    if slice.starts_with('[') || slice.starts_with('{') {
                        // Wait until JSON balances cleanly.
                        let Some(end) = balanced_json_end(slice) else {
                            if self.buf.len() > MAX_TOOL_BUFFER_BYTES {
                                let raw = std::mem::take(&mut self.buf);
                                self.state = ParserState::Text;
                                Self::push_text_event(
                                    &mut events,
                                    &mut self.at_line_start,
                                    format!("{MISTRAL_OPEN}{raw}"),
                                );
                            }
                            break;
                        };
                        let raw = slice[..end].to_string();
                        self.buf.drain(..trimmed_start + end);
                        self.state = ParserState::Text;
                        let calls = self.parse_calls(&raw, false);
                        if calls.is_empty() {
                            Self::push_text_event(
                                &mut events,
                                &mut self.at_line_start,
                                format!("{MISTRAL_OPEN} {raw}"),
                            );
                        } else {
                            for c in calls {
                                events.push(StreamEvent::ToolCall(c));
                            }
                        }
                    } else {
                        let rest = std::mem::take(&mut self.buf);
                        self.state = ParserState::Text;
                        Self::push_text_event(
                            &mut events,
                            &mut self.at_line_start,
                            format!("{MISTRAL_OPEN}{rest}"),
                        );
                        break;
                    }
                }
                ParserState::FencedBlock => {
                    // Wait for the opening fence header line so we know the language.
                    let Some(nl_pos) = self.buf.find('\n') else {
                        if self.buf.len() > 64 {
                            let raw = std::mem::take(&mut self.buf);
                            self.state = ParserState::Text;
                            Self::push_text_event(&mut events, &mut self.at_line_start, raw);
                        }
                        break;
                    };
                    let header = self.buf[..nl_pos].trim();
                    let lang = header
                        .strip_prefix("```")
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !is_tool_fence_lang(&lang) {
                        // Not a JSON/XML/tool fence — flush the opening line and pass body
                        // through verbatim until the line-anchored closing ``` fence so code
                        // examples containing JSON or tags are never hijacked as tool calls.
                        let line = self.buf[..=nl_pos].to_string();
                        self.buf.drain(..=nl_pos);
                        self.state = ParserState::PassthroughFence;
                        Self::push_text_event(&mut events, &mut self.at_line_start, line);
                        continue;
                    }
                    let body = &self.buf[nl_pos + 1..];
                    if let Some((close_rel, close_end_rel)) = find_closing_fence(body, true) {
                        let inner = body[..close_rel].trim().to_string();
                        let consume = nl_pos + 1 + close_end_rel;
                        let original = self.buf[..consume].to_string();
                        self.buf.drain(..consume);
                        self.state = ParserState::Text;
                        self.at_line_start = original.ends_with('\n');
                        let calls = self.parse_calls_maybe_wrapped(&inner);
                        if calls.is_empty() {
                            Self::push_text_event(
                                &mut events,
                                &mut self.at_line_start,
                                original,
                            );
                        } else {
                            if self.buf.starts_with('\n') {
                                self.buf.drain(..1);
                                self.at_line_start = true;
                            }
                            for c in calls {
                                events.push(StreamEvent::ToolCall(c));
                            }
                        }
                        continue;
                    }
                    if self.buf.len() > MAX_TOOL_BUFFER_BYTES {
                        let raw = std::mem::take(&mut self.buf);
                        self.state = ParserState::Text;
                        Self::push_text_event(&mut events, &mut self.at_line_start, raw);
                    }
                    break;
                }
                ParserState::PassthroughFence => {
                    if let Some((_close_rel, close_end_rel)) = find_closing_fence(&self.buf, true) {
                        let chunk = self.buf[..close_end_rel].to_string();
                        self.buf.drain(..close_end_rel);
                        self.state = ParserState::Text;
                        Self::push_text_event(&mut events, &mut self.at_line_start, chunk);
                        continue;
                    }
                    // Stream complete lines immediately while keeping only a trailing partial line
                    // so we recognize the line-anchored closing ``` fence across chunk boundaries.
                    if let Some(last_nl) = self.buf.rfind('\n') {
                        let ready = self.buf[..=last_nl].to_string();
                        self.buf.drain(..=last_nl);
                        Self::push_text_event(&mut events, &mut self.at_line_start, ready);
                    }
                    break;
                }
                ParserState::BareJson => {
                    if !could_be_bare_tool_json_prefix(&self.buf)
                        || self.buf.len() > MAX_BARE_JSON_BYTES
                    {
                        let raw = std::mem::take(&mut self.buf);
                        self.state = ParserState::Text;
                        Self::push_text_event(&mut events, &mut self.at_line_start, raw);
                        continue;
                    }
                    let Some(end) = balanced_json_end(&self.buf) else {
                        break;
                    };
                    let raw = self.buf[..end].to_string();
                    self.buf.drain(..end);
                    self.state = ParserState::Text;
                    let calls = self.parse_calls(&raw, true);
                    if calls.is_empty() {
                        Self::push_text_event(&mut events, &mut self.at_line_start, raw);
                    } else {
                        if self.buf.starts_with("\r\n") {
                            self.buf.drain(..2);
                            self.at_line_start = true;
                        } else if self.buf.starts_with('\n') {
                            self.buf.drain(..1);
                            self.at_line_start = true;
                        }
                        for c in calls {
                            events.push(StreamEvent::ToolCall(c));
                        }
                    }
                }
            }
        }

        events
    }

    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.buf.is_empty() {
            if self.state == ParserState::Think {
                self.state = ParserState::Text;
                events.push(StreamEvent::ThinkEnd);
            }
            return events;
        }
        let rem = std::mem::take(&mut self.buf);
        match self.state {
            ParserState::Text | ParserState::PassthroughFence => {
                events.push(StreamEvent::Text(rem));
            }
            ParserState::Think => {
                events.push(StreamEvent::Think(rem));
                events.push(StreamEvent::ThinkEnd);
            }
            ParserState::XmlToolCall { open_tag, .. } => {
                let calls = self.parse_calls(rem.trim(), false);
                if calls.is_empty() {
                    events.push(StreamEvent::Text(format!("{open_tag}{rem}")));
                } else {
                    for c in calls {
                        events.push(StreamEvent::ToolCall(c));
                    }
                }
            }
            ParserState::PythonTag => {
                let calls = self.parse_calls(rem.trim(), false);
                if calls.is_empty() {
                    events.push(StreamEvent::Text(format!("{PYTHON_TAG_OPEN}{rem}")));
                } else {
                    for c in calls {
                        events.push(StreamEvent::ToolCall(c));
                    }
                }
            }
            ParserState::MistralToolCalls => {
                let calls = self.parse_calls(rem.trim(), false);
                if calls.is_empty() {
                    events.push(StreamEvent::Text(format!("{MISTRAL_OPEN}{rem}")));
                } else {
                    for c in calls {
                        events.push(StreamEvent::ToolCall(c));
                    }
                }
            }
            ParserState::FencedBlock => {
                if let Some(nl) = rem.find('\n') {
                    let body = &rem[nl + 1..];
                    let inner = if let Some((close_rel, _)) = find_closing_fence(body, false) {
                        body[..close_rel].trim()
                    } else {
                        body.trim()
                    };
                    let calls = self.parse_calls_maybe_wrapped(inner);
                    if calls.is_empty() {
                        events.push(StreamEvent::Text(rem));
                    } else {
                        for c in calls {
                            events.push(StreamEvent::ToolCall(c));
                        }
                    }
                } else {
                    events.push(StreamEvent::Text(rem));
                }
            }
            ParserState::BareJson => {
                let calls = self.parse_calls(rem.trim(), true);
                if calls.is_empty() {
                    events.push(StreamEvent::Text(rem));
                } else {
                    for c in calls {
                        events.push(StreamEvent::ToolCall(c));
                    }
                }
            }
        }
        self.state = ParserState::Text;
        self.at_line_start = true;
        events
    }

    fn parse_calls_maybe_wrapped(&mut self, inner: &str) -> Vec<ToolCall> {
        let trimmed = inner.trim();
        for (open, close) in [
            (XML_OPEN, XML_CLOSE),
            (XMLS_OPEN, XMLS_CLOSE),
            (FN_OPEN, FN_CLOSE),
        ] {
            if let Some(start) = find_ascii_ci(trimmed, open) {
                let after = &trimmed[start + open.len()..];
                let body = if let Some(end) = find_ascii_ci(after, close) {
                    &after[..end]
                } else {
                    after
                };
                let calls = self.parse_calls(body.trim(), false);
                if !calls.is_empty() {
                    return calls;
                }
            }
        }
        if let Some(start) = find_ascii_ci(trimmed, MISTRAL_OPEN) {
            let body = trimmed[start + MISTRAL_OPEN.len()..].trim();
            let calls = self.parse_calls(body, false);
            if !calls.is_empty() {
                return calls;
            }
        }
        self.parse_calls(trimmed, true)
    }

    fn parse_calls(&mut self, raw: &str, strict: bool) -> Vec<ToolCall> {
        let cleaned = strip_json_fence(raw);
        let direct = Value::parse(&cleaned)
            .or_else(|_| Value::parse(&strip_trailing_commas(&cleaned)));

        let val = match direct {
            Ok(v) => Some(v),
            Err(_) if !strict => {
                if let Some(calls) = self.parse_xml_function_calls(&cleaned) {
                    return calls;
                }
                extract_first_json_slice(&cleaned).and_then(|sub| {
                    Value::parse(sub)
                        .or_else(|_| Value::parse(&strip_trailing_commas(sub)))
                        .ok()
                })
            }
            Err(_) => None,
        };
        let Some(val) = val else {
            return Vec::new();
        };

        let mut out = Vec::new();
        let saved_next = self.next_call_num;
        match val {
            Value::Array(items) => {
                if items.is_empty() {
                    return Vec::new();
                }
                for item in items {
                    if let Some(tc) = self.coerce_call(item, strict) {
                        out.push(tc);
                    } else if strict {
                        self.next_call_num = saved_next;
                        return Vec::new();
                    }
                }
            }
            other => {
                if let Some(tc) = self.coerce_call(other, strict) {
                    out.push(tc);
                }
            }
        }
        out
    }

    /// Parses Qwen3/Hermes XML function calls: `<function=name><parameter=k>v</parameter></function>`.
    fn parse_xml_function_calls(&mut self, raw: &str) -> Option<Vec<ToolCall>> {
        let mut out = Vec::new();
        let mut rest = raw;
        while let Some(fn_pos) = find_ascii_ci(rest, "<function=") {
            let after_eq = &rest[fn_pos + "<function=".len()..];
            let gt_pos = after_eq.find('>')?;
            let fn_name = after_eq[..gt_pos].trim();
            if fn_name.is_empty() || !is_valid_tool_name(fn_name) {
                return None;
            }
            let body_start = &after_eq[gt_pos + 1..];
            let (body, next_rest) = match find_ascii_ci(body_start, "</function>") {
                Some(end) => (&body_start[..end], &body_start[end + "</function>".len()..]),
                None => (body_start, ""),
            };
            let mut args = Value::object();
            let mut p_rest = body;
            while let Some(p_pos) = find_ascii_ci(p_rest, "<parameter=") {
                let p_after = &p_rest[p_pos + "<parameter=".len()..];
                let Some(p_gt) = p_after.find('>') else {
                    break;
                };
                let p_name = p_after[..p_gt].trim();
                let val_start = &p_after[p_gt + 1..];
                let Some(p_end) = find_ascii_ci(val_start, "</parameter>") else {
                    break;
                };
                let p_val_raw = val_start[..p_end].trim();
                if !p_name.is_empty() {
                    let parsed_val = Value::parse(p_val_raw)
                        .unwrap_or_else(|_| Value::from(p_val_raw));
                    args.insert(p_name.to_string(), parsed_val);
                }
                p_rest = &val_start[p_end + "</parameter>".len()..];
            }
            let id = format!("call_{}", self.next_call_num);
            self.next_call_num += 1;
            out.push(ToolCall {
                id,
                name: fn_name.to_string(),
                arguments: args,
            });
            rest = next_rest;
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn coerce_call(&mut self, v: Value, strict: bool) -> Option<ToolCall> {
        let obj = v.as_object()?;
        let has_fn_obj = obj.get("function").and_then(|f| f.as_object()).is_some();
        let name = v
            .get_str("name")
            .or_else(|| v.get_str("tool"))
            .or_else(|| v.get("function").and_then(|f| f.get_str("name")))?
            .trim()
            .to_string();
        if name.is_empty() || !is_valid_tool_name(&name) {
            return None;
        }

        let raw_args = v
            .get("arguments")
            .or_else(|| v.get("parameters"))
            .or_else(|| v.get("args"))
            .or_else(|| v.get("function").and_then(|f| f.get("arguments")))
            .or_else(|| v.get("function").and_then(|f| f.get("parameters")));

        if strict {
            // Bare / fenced JSON must carry an explicit tool-call payload shape and
            // must match an active tool name when `known_tools` is configured.
            if raw_args.is_none() && !has_fn_obj {
                return None;
            }
            if let Some(allowed) = &self.known_tools
                && !allowed.contains(&name)
            {
                return None;
            }
            if let Some(a) = raw_args
                && !matches!(a, Value::Object(_) | Value::String(_))
            {
                return None;
            }
        }

        let args = match raw_args {
            Some(Value::String(s)) => {
                let c = strip_trailing_commas(&strip_json_fence(s));
                match Value::parse(&c) {
                    Ok(parsed) if parsed.as_object().is_some() => parsed,
                    Ok(_) if strict => return None,
                    Ok(_) => Value::object(),
                    Err(_) if c.trim().is_empty() => Value::object(),
                    Err(_) if strict => return None,
                    Err(_) => Value::object(),
                }
            }
            Some(other) => other.clone(),
            None => Value::object(),
        };
        let id = format!("call_{}", self.next_call_num);
        self.next_call_num += 1;
        Some(ToolCall {
            id,
            name,
            arguments: args,
        })
    }
}

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn is_tool_fence_lang(lang: &str) -> bool {
    matches!(
        lang,
        "" | "json"
            | "xml"
            | "tool_call"
            | "tool_calls"
            | "tool"
            | "tools"
            | "tool_code"
            | "function_call"
    )
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    for i in 0..=hb.len() - nb.len() {
        if hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return Some(i);
        }
    }
    None
}

fn find_line_start_fence(buf: &str, at_line_start: bool) -> Option<usize> {
    let bytes = buf.as_bytes();
    let mut pos = 0usize;
    let mut line_start = at_line_start;
    while pos < bytes.len() {
        if line_start {
            let mut ws = pos;
            while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
                ws += 1;
            }
            if bytes[ws..].starts_with(b"```") {
                return Some(ws);
            }
            line_start = false;
        }
        if bytes[pos] == b'\n' {
            line_start = true;
        }
        pos += 1;
    }
    None
}

fn find_closing_fence(body: &str, require_newline: bool) -> Option<(usize, usize)> {
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let nl = body[pos..].find('\n');
        let line_end = nl.map(|r| pos + r).unwrap_or(bytes.len());
        let line = body[pos..line_end].trim_end_matches('\r').trim_start();
        if line.starts_with("```") && line[3..].trim().is_empty() {
            if require_newline && nl.is_none() {
                return None;
            }
            let after = if line_end < bytes.len() {
                line_end + 1
            } else {
                line_end
            };
            return Some((pos, after));
        }
        if line_end == bytes.len() {
            break;
        }
        pos = line_end + 1;
    }
    None
}

fn find_bare_json_start(buf: &str) -> Option<usize> {
    let bytes = buf.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'{' && b != b'[' {
            continue;
        }
        let ok_before = i == 0
            || matches!(
                bytes[i - 1],
                b'\n' | b'\r' | b' ' | b'\t' | b':' | b'('
            );
        if ok_before && could_be_bare_tool_json_prefix(&buf[i..]) {
            return Some(i);
        }
    }
    None
}

fn could_be_bare_tool_json_prefix(slice: &str) -> bool {
    const KEYS: &[&str] = &["name", "tool", "function", "type"];
    let mut s = slice.trim_start();
    if s.is_empty() {
        return false;
    }
    if let Some(after_arr) = s.strip_prefix('[') {
        s = after_arr.trim_start();
        if s.is_empty() {
            return true;
        }
        if !s.starts_with('{') {
            return false;
        }
    }
    let Some(after_brace) = s.strip_prefix('{') else {
        return false;
    };
    let after_ws = after_brace.trim_start();
    if after_ws.is_empty() {
        return true;
    }
    let Some(after_quote) = after_ws.strip_prefix('"') else {
        return false;
    };
    if let Some(end_q) = after_quote.find('"') {
        let key = &after_quote[..end_q];
        KEYS.contains(&key)
    } else {
        // Still streaming the first key name.
        KEYS.iter().any(|k| k.starts_with(after_quote))
    }
}

fn extract_first_json_slice(raw: &str) -> Option<&str> {
    for (i, b) in raw.bytes().enumerate() {
        if (b == b'{' || b == b'[')
            && let Some(end) = balanced_json_end(&raw[i..])
        {
            return Some(&raw[i..i + end]);
        }
    }
    None
}

fn longest_tag_prefix_suffix_ci(text: &str, tags: &[&str]) -> usize {
    let tb = text.as_bytes();
    let mut best = 0;
    for tag in tags {
        let nb = tag.as_bytes();
        let max_k = tb.len().min(nb.len().saturating_sub(1));
        for k in (best + 1..=max_k).rev() {
            if text.is_char_boundary(tb.len() - k) && tb[tb.len() - k..].eq_ignore_ascii_case(&nb[..k])
            {
                best = k;
                break;
            }
        }
    }
    best
}

fn strip_json_fence(raw: &str) -> String {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let after_lang = rest
            .find('\n')
            .map(|i| &rest[i + 1..])
            .unwrap_or(rest);
        if let Some(end) = after_lang.rfind("```") {
            return after_lang[..end].trim().to_string();
        }
        return after_lang.trim().to_string();
    }
    t.to_string()
}

/// Removes trailing commas before `}` or `]` outside quoted strings (common local-LLM quirk).
fn strip_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], '}' | ']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn balanced_json_end(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '[' | '{' => depth += 1,
            ']' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i + ch.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_xml_tool_call_and_ignores_think_mentions() {
        let mut p = StreamParser::new(1);
        let mut evs = Vec::new();
        for piece in [
            "<thi",
            "nk>I should call <tool_call> maybe</thi",
            "nk>\nLet me check.\n<tool_",
            "call>\n{\"name\":\"read_file\",\"arguments\":{\"path\":\"Cargo.toml\"}}\n</tool_call>",
        ] {
            evs.extend(p.feed(piece));
        }
        evs.extend(p.finalize());

        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments.get_str("path"), Some("Cargo.toml"));
    }

    #[test]
    fn parses_mistral_tool_calls() {
        let mut p = StreamParser::new(1);
        let mut evs = p.feed("[TOOL_CALLS] [{\"name\":\"list_dir\",\"arguments\":{\"path\":\".\"}}]");
        evs.extend(p.finalize());
        assert!(matches!(evs.first(), Some(StreamEvent::ToolCall(tc)) if tc.name == "list_dir"));
    }

    #[test]
    fn tolerates_fenced_json_trailing_commas_and_aliases() {
        let mut p = StreamParser::new(1);
        let mut evs = p.feed(
            "<tool_call>\n```json\n{\"tool\":\"read_file\",\"args\":{\"path\":\"Cargo.toml\",},}\n```\n</tool_call>",
        );
        evs.extend(p.finalize());
        assert!(matches!(
            evs.first(),
            Some(StreamEvent::ToolCall(tc))
                if tc.name == "read_file" && tc.arguments.get_str("path") == Some("Cargo.toml")
        ));
    }

    #[test]
    fn unclosed_oversized_tool_call_flushes_as_text() {
        let mut p = StreamParser::new(1);
        let payload = format!("<tool_call>{}", "x".repeat(MAX_TOOL_BUFFER_BYTES + 16));
        let evs = p.feed(&payload);
        assert!(matches!(
            evs.first(),
            Some(StreamEvent::Text(t)) if t.starts_with("<tool_call>")
        ));
    }

    #[test]
    fn unclosed_invalid_tool_call_preserves_tag_on_finalize() {
        let mut p = StreamParser::new(1);
        let mut evs = p.feed("<tool_call>not json");
        evs.extend(p.finalize());
        assert!(matches!(
            evs.first(),
            Some(StreamEvent::Text(t)) if t == "<tool_call>not json"
        ));
    }

    #[test]
    fn handles_utf8_across_chunk_boundaries_and_saved_round_trip() {
        let mut p = StreamParser::new(1);
        let mut evs = Vec::new();
        evs.extend(p.feed("héllo 🚀 "));
        evs.extend(p.feed("<think>café</think>\ndone"));
        evs.extend(p.finalize());
        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "héllo 🚀 done");

        let msg = Message::assistant(
            "",
            vec![ToolCall {
                id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: Value::parse(r#"{"path":"a.rs"}"#).unwrap(),
            }],
        );
        let saved = msg.to_saved_value();
        let loaded = Message::from_saved_value(&saved).unwrap();
        assert_eq!(loaded.role, "assistant");
        assert_eq!(loaded.content, "");
        assert_eq!(loaded.tool_calls.len(), 1);
        assert_eq!(loaded.tool_calls[0].name, "read_file");
    }

    #[test]
    fn parses_bare_json_tool_calls_without_leaking_text() {
        let mut p = StreamParser::new(1).with_known_tools(["read_file", "list_dir"]);
        let mut evs = Vec::new();
        for piece in [
            "Let me inspect.\n",
            "{\"na",
            "me\":\"read_file\",\"arguments\":{\"path\":\"Cargo.toml\"}}",
        ] {
            evs.extend(p.feed(piece));
        }
        evs.extend(p.finalize());

        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Let me inspect.\n");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments.get_str("path"), Some("Cargo.toml"));
    }

    #[test]
    fn preserves_non_tool_bare_and_fenced_json() {
        let mut p = StreamParser::new(1).with_known_tools(["read_file"]);
        let sample = "Config:\n```json\n{\"host\":\"127.0.0.1\",\"port\":8080}\n```\nUser: {\"name\":\"Alice\",\"age\":30}\n";
        let mut evs = p.feed(sample);
        evs.extend(p.finalize());

        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let calls = evs
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCall(_)))
            .count();
        assert_eq!(calls, 0);
        assert_eq!(text, sample);
    }

    #[test]
    fn parses_fenced_json_tool_call_and_unknown_tool_not_intercepted() {
        let mut p = StreamParser::new(1).with_known_tools(["list_dir"]);
        let mut evs = p.feed("```json\n{\"tool\":\"list_dir\",\"args\":{\"path\":\".\"}}\n```\n");
        evs.extend(p.finalize());
        assert!(matches!(
            evs.first(),
            Some(StreamEvent::ToolCall(tc)) if tc.name == "list_dir" && tc.arguments.get_str("path") == Some(".")
        ));

        let mut p2 = StreamParser::new(1).with_known_tools(["read_file"]);
        let mut evs2 = p2.feed("{\"name\":\"not_a_tool\",\"arguments\":{\"x\":1}}");
        evs2.extend(p2.finalize());
        assert!(evs2.iter().all(|e| matches!(e, StreamEvent::Text(_))));
    }

    #[test]
    fn parses_python_tag_xml_variants_and_qwen_function_xml() {
        let mut p = StreamParser::new(1);
        let mut evs = p.feed(
            "<|python_tag|>{\"name\":\"search_files\",\"parameters\":{\"pattern\":\"main\"}}<|eom_id|>",
        );
        evs.extend(p.finalize());
        assert!(matches!(
            evs.first(),
            Some(StreamEvent::ToolCall(tc))
                if tc.name == "search_files" && tc.arguments.get_str("pattern") == Some("main")
        ));

        let mut p2 = StreamParser::new(1);
        let mut evs2 = p2.feed(
            "<tool_call>\n<function=read_file>\n<parameter=path>src/main.rs</parameter>\n<parameter=start_line>10</parameter>\n</function>\n</tool_call>",
        );
        evs2.extend(p2.finalize());
        assert!(matches!(
            evs2.first(),
            Some(StreamEvent::ToolCall(tc))
                if tc.name == "read_file"
                    && tc.arguments.get_str("path") == Some("src/main.rs")
                    && tc.arguments.get_u64("start_line") == Some(10)
        ));

        let mut p3 = StreamParser::new(1);
        let mut evs3 = p3.feed(
            "<TOOL_CALL>\nSure: {\"name\":\"git_status\",\"arguments\":{}}\n</TOOL_CALL>",
        );
        evs3.extend(p3.finalize());
        assert!(matches!(
            evs3.first(),
            Some(StreamEvent::ToolCall(tc)) if tc.name == "git_status"
        ));
    }

    #[test]
    fn parses_consecutive_bare_json_and_array_calls() {
        let mut p = StreamParser::new(1).with_known_tools(["read_file", "git_status"]);
        let mut evs = p.feed(
            "{\"name\":\"git_status\",\"arguments\":{}}\n[{\"name\":\"read_file\",\"arguments\":{\"path\":\"Cargo.toml\"}}]",
        );
        evs.extend(p.finalize());
        let names: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["git_status", "read_file"]);
    }

    #[test]
    fn weather_query_gemma_xml_fence_and_qwen_repros_parse_cleanly() {
        // Exact Gemma-3 12B output observed for "what is the local weather in Ottawa Lake, Michigan?"
        let gemma = "Okay, I can help you with that! I'll use a web search to find the current weather conditions in Ottawa Lake, Michigan.\n\n```xml\n<tool_call>\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"current weather Ottawa Lake, Michigan\"}}\n</tool_call>\n```\n";
        let mut p = StreamParser::new(1).with_known_tools(["web_search", "web_fetch"]);
        let mut evs = Vec::new();
        for ch in gemma.chars() {
            let mut tmp = [0u8; 4];
            evs.extend(p.feed(ch.encode_utf8(&mut tmp)));
        }
        evs.extend(p.finalize());
        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert!(!text.contains("```"), "dangling fence leaked: {text:?}");
        assert!(!text.contains("{"), "raw JSON leaked: {text:?}");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(
            calls[0].arguments.get_str("query"),
            Some("current weather Ottawa Lake, Michigan")
        );

        // Ordinary XML code block must remain intact.
        let xml_doc = "```xml\n<config><host>localhost</host></config>\n```\n";
        let mut px = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut evx = px.feed(xml_doc);
        evx.extend(px.finalize());
        let tx: String = evx
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tx, xml_doc);
        assert!(evx.iter().all(|e| !matches!(e, StreamEvent::ToolCall(_))));

        // Exact Qwen3 1.7B output pattern (with <think> shielding + <tool_call>).
        let qwen = "<think>User wants weather for Ottawa Lake, MI. Call web_search.</think>\n\n<tool_call>\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"current weather in Ottawa Lake, Michigan\"}}\n</tool_call>";
        let mut pq = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut evq = pq.feed(qwen);
        evq.extend(pq.finalize());
        let qcalls: Vec<_> = evq
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(qcalls.len(), 1);
        assert_eq!(qcalls[0].name, "web_search");
        assert_eq!(
            qcalls[0].arguments.get_str("query"),
            Some("current weather in Ottawa Lake, Michigan")
        );

        // Also handle bare JSON weather tool call.
        let bare = "Let me check the weather.\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"Ottawa Lake Michigan weather\"}}";
        let mut pb = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut evb = pb.feed(bare);
        evb.extend(pb.finalize());
        let btext: String = evb
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let bcalls: Vec<_> = evb
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(btext, "Let me check the weather.\n");
        assert_eq!(bcalls.len(), 1);
        assert_eq!(bcalls[0].name, "web_search");
    }

    #[test]
    fn passthrough_fence_shields_json_examples_and_handles_inner_backticks() {
        // Non-tool ```python block containing a line-start JSON object matching a known tool name
        // must NOT be hijacked as a tool call, and no dangling fence may leak.
        let py_example = "```python\n{\n  \"name\": \"web_search\",\n  \"arguments\": {\"query\": \"example\"}\n}\n```\n";
        let mut p = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut evs = Vec::new();
        for ch in py_example.chars() {
            let mut tmp = [0u8; 4];
            evs.extend(p.feed(ch.encode_utf8(&mut tmp)));
        }
        evs.extend(p.finalize());
        let text: String = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, py_example);
        assert!(evs.iter().all(|e| !matches!(e, StreamEvent::ToolCall(_))));

        // ```xml fence containing triple-backticks inside a JSON string arg must still parse cleanly.
        let inner_bt = "```xml\n<tool_call>\n{\"name\":\"web_search\",\"arguments\":{\"query\":\"a```b\"}}\n</tool_call>\n```\n";
        let mut p2 = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut ev2 = p2.feed(inner_bt);
        ev2.extend(p2.finalize());
        let calls: Vec<_> = ev2
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments.get_str("query"), Some("a```b"));

        // ```tool_code fence wrapping JSON tool call (Gemma variant) must suppress fence cleanly.
        let tc_fence = "```tool_code\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"weather\"}}\n```\n";
        let mut p3 = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut ev3 = p3.feed(tc_fence);
        ev3.extend(p3.finalize());
        assert!(ev3.iter().all(|e| !matches!(e, StreamEvent::Text(_))));
        assert!(matches!(ev3.first(), Some(StreamEvent::ToolCall(tc)) if tc.name == "web_search"));

        // Indented opening fence (e.g. "  ```xml\n<tool_call>...") should also be parsed cleanly.
        let indented = "Note:\n  ```xml\n  <tool_call>\n  {\"name\":\"web_search\",\"arguments\":{\"query\":\"Ottawa Lake\"}}\n  </tool_call>\n  ```\n";
        let mut p4 = StreamParser::new(1).with_known_tools(["web_search"]);
        let mut ev4 = p4.feed(indented);
        ev4.extend(p4.finalize());
        assert!(ev4.iter().any(|e| matches!(e, StreamEvent::ToolCall(tc) if tc.name == "web_search")));
        let t4: String = ev4
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(!t4.contains("```"), "indented fence leaked: {t4:?}");
    }
}
