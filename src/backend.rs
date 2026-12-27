//! Inference backend abstraction: native `metal-lm` C-ABI (default) or OpenAI-compatible HTTP/SSE.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::ffi::{Engine, GenStats, MetalLmLib, Session, TelemetrySnapshot, resolve_model_path};
use crate::json::Value;
use crate::tool_parser::{Message, format_messages};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_HTTP_HEADERS: usize = 128;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_MODELS_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_TOOL_CALLS: usize = 64;
const MAX_TOOL_ARGS_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct BackendMeta {
    pub model_name: String,
    pub device_name: String,
    pub quant_label: String,
    pub chat_template: String,
    pub engine_label: String,
    pub max_ctx: u32,
}

#[derive(Debug, Clone)]
pub struct GenerateParams {
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_k: u32,
    pub top_p: f32,
    pub repeat_penalty: f32,
    pub seed: u64,
    pub stop_sequences: Vec<String>,
}

#[cfg(test)]
pub type MockGenerateFn = Arc<
    dyn Fn(&[Message], &[Value], &GenerateParams, &AtomicBool) -> Result<(String, GenStats), String>
        + Send
        + Sync,
>;

pub enum Backend {
    Native {
        engine: Arc<Engine>,
        /// Serializes GPU calls across sessions sharing one `MetalLMEngine`.
        engine_lock: Arc<Mutex<()>>,
        session: Session,
        meta: BackendMeta,
    },
    Http {
        host: String,
        port: u16,
        base_path: String,
        api_key: Option<String>,
        meta: BackendMeta,
    },
    #[cfg(test)]
    Mock {
        handler: MockGenerateFn,
        meta: BackendMeta,
    },
}

impl Backend {
    pub fn open_native(model_spec: Option<&str>, max_ctx: u32) -> Result<Self, String> {
        let (name, path) = resolve_model_path(model_spec)?;
        let lib = MetalLmLib::load_default()?;
        Self::open_native_with_lib(lib, &name, &path, max_ctx)
    }

    pub fn open_native_with_lib(
        lib: Arc<MetalLmLib>,
        name: &str,
        path: &Path,
        max_ctx: u32,
    ) -> Result<Self, String> {
        if max_ctx == 0 {
            return Err("max_ctx must be greater than 0".to_string());
        }
        let engine = Arc::new(Engine::load(lib, path)?);
        let info = engine.info.clone();
        let effective_ctx = if info.max_position_embeddings > 0 {
            max_ctx.min(info.max_position_embeddings)
        } else {
            max_ctx
        };
        let session = engine.create_session(effective_ctx)?;
        let meta = BackendMeta {
            model_name: name.to_string(),
            device_name: info.device_name.clone(),
            quant_label: info.quant_label(),
            chat_template: info.chat_template.clone(),
            engine_label: format!("native ({:.0} ms load)", info.load_ms),
            max_ctx: effective_ctx,
        };
        Ok(Self::Native {
            engine,
            engine_lock: Arc::new(Mutex::new(())),
            session,
            meta,
        })
    }

    pub fn open_http(
        server_url: &str,
        model_spec: Option<&str>,
        max_ctx: u32,
        api_key: Option<String>,
    ) -> Result<Self, String> {
        if max_ctx == 0 {
            return Err("max_ctx must be greater than 0".to_string());
        }
        if let Some(ref k) = api_key {
            validate_header_value(k, "api_key")?;
        }
        let (host, port, base_path) = parse_http_url(server_url)?;
        let detected_model = if let Some(m) = model_spec {
            if m.trim().is_empty() {
                return Err("model name must not be empty".to_string());
            }
            m.to_string()
        } else {
            fetch_first_model(&host, port, &base_path, api_key.as_deref())
                .unwrap_or_else(|_| "local-model".to_string())
        };
        let host_display = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let meta = BackendMeta {
            model_name: detected_model,
            device_name: format!("http://{host_display}:{port}"),
            quant_label: String::new(),
            chat_template: "openai".to_string(),
            engine_label: "openai-http".to_string(),
            max_ctx,
        };
        Ok(Self::Http {
            host,
            port,
            base_path,
            api_key,
            meta,
        })
    }

    /// Creates an isolated session backend for a subagent worker.
    ///
    /// - In native mode, shares the loaded `MetalLMEngine` weights in unified memory,
    ///   allocates a separate KV-cache `Session`, and serializes GPU execution via `engine_lock`.
    /// - In HTTP mode, clones the client config so workers issue requests concurrently.
    pub fn fork_session(&self, max_ctx: u32) -> Result<Self, String> {
        match self {
            Self::Native {
                engine,
                engine_lock,
                meta,
                ..
            } => {
                let effective_ctx = if engine.info.max_position_embeddings > 0 {
                    max_ctx.min(engine.info.max_position_embeddings)
                } else {
                    max_ctx
                };
                let _guard = engine_lock
                    .lock()
                    .map_err(|_| "native engine lock poisoned".to_string())?;
                let session = engine.create_session(effective_ctx)?;
                let mut child_meta = meta.clone();
                child_meta.max_ctx = effective_ctx;
                Ok(Self::Native {
                    engine: Arc::clone(engine),
                    engine_lock: Arc::clone(engine_lock),
                    session,
                    meta: child_meta,
                })
            }
            Self::Http {
                host,
                port,
                base_path,
                api_key,
                meta,
            } => {
                let mut child_meta = meta.clone();
                child_meta.max_ctx = max_ctx.min(meta.max_ctx);
                Ok(Self::Http {
                    host: host.clone(),
                    port: *port,
                    base_path: base_path.clone(),
                    api_key: api_key.clone(),
                    meta: child_meta,
                })
            }
            #[cfg(test)]
            Self::Mock { handler, meta } => {
                let mut child_meta = meta.clone();
                child_meta.max_ctx = max_ctx.min(meta.max_ctx);
                Ok(Self::Mock {
                    handler: Arc::clone(handler),
                    meta: child_meta,
                })
            }
        }
    }

    pub fn is_native(&self) -> bool {
        matches!(self, Self::Native { .. })
    }

    #[cfg(test)]
    pub fn mock(handler: MockGenerateFn, max_ctx: u32) -> Self {
        Self::Mock {
            handler,
            meta: BackendMeta {
                model_name: "mock-model".to_string(),
                device_name: "mock-gpu".to_string(),
                quant_label: "mock".to_string(),
                chat_template: "chatml".to_string(),
                engine_label: "mock".to_string(),
                max_ctx,
            },
        }
    }

    pub fn meta(&self) -> &BackendMeta {
        match self {
            Self::Native { meta, .. } | Self::Http { meta, .. } => meta,
            #[cfg(test)]
            Self::Mock { meta, .. } => meta,
        }
    }

    pub fn set_model_name(&mut self, name: String) {
        match self {
            Self::Native { meta, .. } | Self::Http { meta, .. } => meta.model_name = name,
            #[cfg(test)]
            Self::Mock { meta, .. } => meta.model_name = name,
        }
    }

    pub fn reset(&self) {
        if let Self::Native {
            session,
            engine_lock,
            ..
        } = self
            && let Ok(_guard) = engine_lock.lock()
        {
            session.reset();
        }
    }

    pub fn telemetry(&self) -> Option<TelemetrySnapshot> {
        match self {
            Self::Native {
                session,
                engine_lock,
                ..
            } => {
                let _guard = engine_lock.lock().ok()?;
                Some(session.telemetry())
            }
            Self::Http { .. } => None,
            #[cfg(test)]
            Self::Mock { .. } => None,
        }
    }

    pub fn native_cancel_handle(&self) -> Option<crate::ffi::CancelHandle> {
        match self {
            Self::Native { session, .. } => Some(session.cancel_handle()),
            Self::Http { .. } => None,
            #[cfg(test)]
            Self::Mock { .. } => None,
        }
    }

    pub fn generate<F>(
        &self,
        messages: &[Message],
        tools_json: &[Value],
        params: &GenerateParams,
        cancel_flag: &AtomicBool,
        mut on_delta: F,
    ) -> Result<GenStats, String>
    where
        F: FnMut(&str) -> bool,
    {
        match self {
            Self::Native {
                session,
                engine_lock,
                meta,
                ..
            } => {
                let prompt = format_messages(&meta.chat_template, messages, tools_json, true);
                let _guard = engine_lock
                    .lock()
                    .map_err(|_| "native engine lock poisoned".to_string())?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Ok(GenStats {
                        prompt_tokens: 0,
                        cached_prefix_tokens: 0,
                        prefill_tokens: 0,
                        generated_tokens: 0,
                        prefill_ms: 0.0,
                        decode_ms: 0.0,
                        ttft_ms: 0.0,
                        stop_reason: "cancelled".to_string(),
                    });
                }
                session.generate(
                    &prompt,
                    params.max_tokens,
                    params.temperature,
                    params.top_k,
                    params.top_p,
                    params.repeat_penalty,
                    params.seed,
                    &params.stop_sequences,
                    |chunk| {
                        if cancel_flag.load(Ordering::Relaxed) {
                            return false;
                        }
                        on_delta(chunk)
                    },
                )
            }
            Self::Http {
                host,
                port,
                base_path,
                api_key,
                meta,
            } => http_chat_stream(
                host,
                *port,
                base_path,
                api_key.as_deref(),
                &meta.model_name,
                messages,
                tools_json,
                params,
                cancel_flag,
                &mut on_delta,
            ),
            #[cfg(test)]
            Self::Mock { handler, .. } => {
                let (text, stats) = handler(messages, tools_json, params, cancel_flag)?;
                if !text.is_empty() {
                    let _ = on_delta(&text);
                }
                Ok(stats)
            }
        }
    }
}

fn validate_header_value(val: &str, label: &str) -> Result<(), String> {
    if val.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(format!("{label} contains invalid control characters"));
    }
    Ok(())
}

fn format_host_header(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err("server URL contains whitespace or control characters".to_string());
    }
    let rest = trimmed.strip_prefix("http://").ok_or_else(|| {
        "Only http:// URLs are supported for --server (e.g. http://127.0.0.1:8080)".to_string()
    })?;
    if rest.contains('?') || rest.contains('#') {
        return Err("server URL must not include query parameters or fragments".to_string());
    }
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if host_port.is_empty() {
        return Err("server URL is missing host".to_string());
    }
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return Err("invalid IPv6 host literal in server URL".to_string());
        };
        if ipv6.is_empty() {
            return Err("server URL is missing IPv6 host".to_string());
        }
        let port = if tail.is_empty() {
            80
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| format!("invalid port '{p}'"))?
        } else {
            return Err(format!("invalid host/port '{host_port}'"));
        };
        (ipv6.to_string(), port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (
                h.to_string(),
                p.parse::<u16>().map_err(|_| format!("invalid port '{p}'"))?,
            ),
            None => (host_port.to_string(), 80),
        }
    };
    if host.is_empty() {
        return Err("server URL is missing host".to_string());
    }
    if port == 0 {
        return Err("server URL port must be 1..=65535".to_string());
    }
    let clean_path = path.strip_suffix("/v1").unwrap_or(path).to_string();
    Ok((host, port, clean_path))
}

fn connect_http(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("Failed to resolve {host}:{port}: {e}"))?;
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "Failed to connect to http://{}: {}",
        format_host_header(host, port),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no resolved addresses".to_string())
    ))
}

fn parse_http_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn read_headers<R: BufRead>(
    reader: &mut R,
    cancel_flag: &AtomicBool,
) -> Result<(bool, bool), String> {
    let mut chunked = false;
    for _ in 0..MAX_HTTP_HEADERS {
        let mut hdr = String::new();
        match read_line_bounded_cancellable(
            reader,
            &mut hdr,
            MAX_HEADER_LINE_BYTES,
            cancel_flag,
            120,
        )? {
            ReadOutcome::Cancelled => return Ok((false, true)),
            ReadOutcome::Eof => break,
            ReadOutcome::Line if hdr == "\r\n" || hdr == "\n" => break,
            ReadOutcome::Line => {
                if let Some((k, v)) = hdr.split_once(':')
                    && k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }
    }
    Ok((chunked, false))
}

fn fetch_first_model(
    host: &str,
    port: u16,
    base_path: &str,
    api_key: Option<&str>,
) -> Result<String, String> {
    let mut stream = connect_http(host, port, Duration::from_secs(5))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let host_hdr = format_host_header(host, port);
    let mut req = format!(
        "GET {base_path}/v1/models HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n"
    );
    if let Some(key) = api_key {
        validate_header_value(key, "api_key")?;
        req.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let cancel = AtomicBool::new(false);
    let mut status_line = String::new();
    match read_line_bounded_cancellable(
        &mut reader,
        &mut status_line,
        MAX_HEADER_LINE_BYTES,
        &cancel,
        10,
    )? {
        ReadOutcome::Line => {}
        _ => return Err("malformed HTTP response".to_string()),
    }
    let code = parse_http_status_code(&status_line)
        .ok_or_else(|| "malformed HTTP status line".to_string())?;
    if !(200..300).contains(&code) {
        return Err(format!("HTTP {code} from /v1/models"));
    }
    let (chunked, _) = read_headers(&mut reader, &cancel)?;
    let mut body_bytes = Vec::new();
    if chunked {
        let mut decoder = ChunkedStreamReader::new(reader, MAX_MODELS_BODY_BYTES);
        while let Some(chunk) = decoder.read_line_cancellable(&cancel, 10)? {
            body_bytes.extend_from_slice(chunk.as_bytes());
            if body_bytes.len() > MAX_MODELS_BODY_BYTES {
                return Err("/v1/models response exceeded size limit".to_string());
            }
        }
    } else {
        reader
            .take(MAX_MODELS_BODY_BYTES as u64)
            .read_to_end(&mut body_bytes)
            .map_err(|e| e.to_string())?;
    }
    let body = String::from_utf8_lossy(&body_bytes);
    let v = Value::parse(body.trim())?;
    let first = v
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get_str("id"))
        .ok_or_else(|| "no models in /v1/models".to_string())?;
    Ok(first.to_string())
}

#[allow(clippy::too_many_arguments)]
fn http_chat_stream<F>(
    host: &str,
    port: u16,
    base_path: &str,
    api_key: Option<&str>,
    model_name: &str,
    messages: &[Message],
    tools_json: &[Value],
    params: &GenerateParams,
    cancel_flag: &AtomicBool,
    on_delta: &mut F,
) -> Result<GenStats, String>
where
    F: FnMut(&str) -> bool,
{
    let started = Instant::now();
    let mut first_token_ms = 0.0;

    let mut body = Value::object();
    body.insert("model", Value::from(model_name));
    body.insert("stream", Value::from(true));
    body.insert("max_tokens", Value::from(params.max_tokens as u64));
    body.insert("temperature", Value::from(params.temperature as f64));
    body.insert("top_p", Value::from(params.top_p as f64));
    let mut so = Value::object();
    so.insert("include_usage", Value::from(true));
    body.insert("stream_options", so);

    let msg_arr: Vec<Value> = messages.iter().map(|m| m.to_openai_value()).collect();
    body.insert("messages", Value::Array(msg_arr));
    if !tools_json.is_empty() {
        body.insert("tools", Value::Array(tools_json.to_vec()));
    }
    if !params.stop_sequences.is_empty() {
        body.insert(
            "stop",
            Value::Array(
                params
                    .stop_sequences
                    .iter()
                    .map(|s| Value::from(s.as_str()))
                    .collect(),
            ),
        );
    }

    let payload = body.to_json_string();
    let mut stream = connect_http(host, port, HTTP_CONNECT_TIMEOUT)?;
    let _ = stream.set_read_timeout(Some(HTTP_READ_POLL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));
    let host_hdr = format_host_header(host, port);
    let mut req = format!(
        "POST {base_path}/v1/chat/completions HTTP/1.1\r\n\
         Host: {host_hdr}\r\n\
         Content-Type: application/json\r\n\
         Accept: text/event-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        payload.len()
    );
    if let Some(key) = api_key {
        validate_header_value(key, "api_key")?;
        req.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut stats = GenStats {
        prompt_tokens: 0,
        cached_prefix_tokens: 0,
        prefill_tokens: 0,
        generated_tokens: 0,
        prefill_ms: 0.0,
        decode_ms: 0.0,
        ttft_ms: 0.0,
        stop_reason: "stop".to_string(),
    };

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    match read_line_bounded_cancellable(
        &mut reader,
        &mut status_line,
        MAX_HEADER_LINE_BYTES,
        cancel_flag,
        120,
    )? {
        ReadOutcome::Cancelled => {
            stats.stop_reason = "cancelled".to_string();
            return Ok(stats);
        }
        ReadOutcome::Eof => return Err("HTTP connection closed before status line".to_string()),
        ReadOutcome::Line => {}
    }
    let status_code = parse_http_status_code(&status_line).unwrap_or(0);
    if status_code != 200 && status_code != 201 {
        let mut rest_bytes = Vec::new();
        let _ = reader
            .take(MAX_ERROR_BODY_BYTES as u64)
            .read_to_end(&mut rest_bytes);
        let rest = String::from_utf8_lossy(&rest_bytes);
        return Err(format!("HTTP error: {} {}", status_line.trim(), rest.trim()));
    }

    // Consume headers and detect chunked transfer encoding.
    let (is_chunked, was_cancelled) = read_headers(&mut reader, cancel_flag)?;
    if was_cancelled {
        stats.stop_reason = "cancelled".to_string();
        return Ok(stats);
    }

    // Accumulate streamed OpenAI `delta.tool_calls` fragments by `index` and serialize them
    // into `<tool_call>...</tool_call>` once complete so one StreamParser handles both backends.
    let mut pending_calls: BTreeMap<usize, (String, String)> = BTreeMap::new();
    let mut in_reasoning = false;
    let mut line = String::new();
    let (mut chunked_reader, mut plain_reader) = if is_chunked {
        (Some(ChunkedStreamReader::new(reader, MAX_SSE_LINE_BYTES)), None)
    } else {
        (None, Some(reader))
    };
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            stats.stop_reason = "cancelled".to_string();
            break;
        }
        line.clear();
        let got_line = if let Some(cr) = chunked_reader.as_mut() {
            match cr.read_line_cancellable(cancel_flag, 120)? {
                Some(l) => {
                    line = l;
                    true
                }
                None => false,
            }
        } else if let Some(pr) = plain_reader.as_mut() {
            match read_line_bounded_cancellable(
                pr,
                &mut line,
                MAX_SSE_LINE_BYTES,
                cancel_flag,
                120,
            )? {
                ReadOutcome::Cancelled => {
                    stats.stop_reason = "cancelled".to_string();
                    break;
                }
                ReadOutcome::Eof => false,
                ReadOutcome::Line => true,
            }
        } else {
            false
        };
        if cancel_flag.load(Ordering::Relaxed) {
            stats.stop_reason = "cancelled".to_string();
            break;
        }
        if !got_line {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(chunk) = Value::parse(data) else {
            continue;
        };
        if let Some(err) = chunk.get("error") {
            return Err(err
                .get_str("message")
                .unwrap_or("stream error")
                .to_string());
        }
        if let Some(usage) = chunk.get("usage") {
            stats.prompt_tokens = usage.get_u64("prompt_tokens").unwrap_or(0) as u32;
            stats.generated_tokens = usage.get_u64("completion_tokens").unwrap_or(0) as u32;
            if let Some(details) = usage.get("prompt_tokens_details") {
                stats.cached_prefix_tokens =
                    details.get_u64("cached_tokens").unwrap_or(0) as u32;
            }
        }
        if let Some(choice) = chunk
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        {
            if let Some(fr) = choice.get_str("finish_reason") {
                stats.stop_reason = fr.to_string();
            }
            if let Some(delta) = choice.get("delta") {
                if let Some(reasoning) = delta
                    .get_str("reasoning_content")
                    .or_else(|| delta.get_str("reasoning"))
                    && !reasoning.is_empty()
                {
                    if first_token_ms == 0.0 {
                        first_token_ms = started.elapsed().as_secs_f64() * 1000.0;
                    }
                    if !in_reasoning {
                        in_reasoning = true;
                        if !on_delta("<think>") {
                            stats.stop_reason = "cancelled".to_string();
                            break;
                        }
                    }
                    if !on_delta(reasoning) {
                        stats.stop_reason = "cancelled".to_string();
                        break;
                    }
                }
                if let Some(txt) = delta.get_str("content")
                    && !txt.is_empty()
                {
                    if in_reasoning {
                        in_reasoning = false;
                        if !on_delta("</think>\n") {
                            stats.stop_reason = "cancelled".to_string();
                            break;
                        }
                    }
                    if first_token_ms == 0.0 {
                        first_token_ms = started.elapsed().as_secs_f64() * 1000.0;
                    }
                    if !on_delta(txt) {
                        stats.stop_reason = "cancelled".to_string();
                        break;
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    accumulate_streamed_tool_calls(&mut pending_calls, tcs);
                    if first_token_ms == 0.0 {
                        first_token_ms = started.elapsed().as_secs_f64() * 1000.0;
                    }
                }
            }
        }
    }

    if in_reasoning {
        let _ = on_delta("</think>\n");
    }
    if stats.stop_reason != "cancelled" && !pending_calls.is_empty() {
        let xml = flush_accumulated_tool_calls(&mut pending_calls);
        if !xml.is_empty() && !on_delta(&xml) {
            stats.stop_reason = "cancelled".to_string();
        }
    }

    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    stats.ttft_ms = first_token_ms;
    stats.decode_ms = (total_ms - first_token_ms).max(0.0);
    Ok(stats)
}

fn accumulate_streamed_tool_calls(
    pending: &mut BTreeMap<usize, (String, String)>,
    tcs: &[Value],
) {
    for (fallback_idx, tc) in tcs.iter().enumerate() {
        let idx = tc.get_usize("index").unwrap_or(fallback_idx);
        if !pending.contains_key(&idx) && pending.len() >= MAX_PENDING_TOOL_CALLS {
            continue;
        }
        let entry = pending.entry(idx).or_default();
        if let Some(func) = tc.get("function") {
            if let Some(name) = func.get_str("name")
                && !name.is_empty()
                && entry.0.len() + name.len() <= 256
            {
                entry.0.push_str(name);
            }
            if let Some(arg_val) = func.get("arguments") {
                match arg_val {
                    Value::String(arg_frag) => {
                        if entry.1.len() + arg_frag.len() <= MAX_TOOL_ARGS_BYTES {
                            entry.1.push_str(arg_frag);
                        }
                    }
                    Value::Object(_) => {
                        let s = arg_val.to_json_string();
                        if entry.1.len() + s.len() <= MAX_TOOL_ARGS_BYTES {
                            entry.1 = s;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn flush_accumulated_tool_calls(pending: &mut BTreeMap<usize, (String, String)>) -> String {
    let mut out = String::new();
    for (_idx, (name, raw_args)) in std::mem::take(pending) {
        if name.trim().is_empty() {
            continue;
        }
        let args_str = if raw_args.trim().is_empty() {
            "{}"
        } else {
            raw_args.trim()
        };
        let args_val = Value::parse(args_str).unwrap_or_else(|_| Value::object());
        let mut obj = Value::object();
        obj.insert("name", Value::from(name.trim()));
        obj.insert("arguments", args_val);
        out.push_str(&format!("<tool_call>\n{}\n</tool_call>\n", obj.to_json_string()));
    }
    out
}

enum ReadOutcome {
    Line,
    Eof,
    Cancelled,
}

fn read_line_bounded_cancellable<R: BufRead>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
    cancel_flag: &AtomicBool,
    idle_timeout_secs: u64,
) -> Result<ReadOutcome, String> {
    let deadline = Instant::now() + Duration::from_secs(idle_timeout_secs);
    let mut raw: Vec<u8> = Vec::new();
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Ok(ReadOutcome::Cancelled);
        }
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if cancel_flag.load(Ordering::Relaxed) {
                    return Ok(ReadOutcome::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(format!("HTTP stream timed out after {idle_timeout_secs}s"));
                }
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        if avail.is_empty() {
            if raw.is_empty() {
                return Ok(ReadOutcome::Eof);
            }
            buf.push_str(&String::from_utf8_lossy(&raw));
            return Ok(ReadOutcome::Line);
        }
        let newline_pos = avail.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(avail.len(), |i| i + 1);
        if raw.len().saturating_add(take) > max_bytes {
            return Err(format!("HTTP line exceeded {max_bytes} bytes"));
        }
        raw.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if newline_pos.is_some() {
            buf.push_str(&String::from_utf8_lossy(&raw));
            return Ok(ReadOutcome::Line);
        }
    }
}

/// Decodes HTTP/1.1 `Transfer-Encoding: chunked` framing into complete UTF-8 lines
/// so SSE `data:` events split across chunk boundaries never get corrupted.
struct ChunkedStreamReader<R: BufRead> {
    reader: R,
    chunk_remaining: usize,
    done: bool,
    pending: Vec<u8>,
    max_line_bytes: usize,
}

impl<R: BufRead> ChunkedStreamReader<R> {
    fn new(reader: R, max_line_bytes: usize) -> Self {
        Self {
            reader,
            chunk_remaining: 0,
            done: false,
            pending: Vec::new(),
            max_line_bytes,
        }
    }

    fn read_exact_cancellable(
        &mut self,
        mut remaining: usize,
        cancel_flag: &AtomicBool,
        idle_timeout_secs: u64,
    ) -> Result<bool, String> {
        let deadline = Instant::now() + Duration::from_secs(idle_timeout_secs);
        while remaining > 0 {
            if cancel_flag.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let avail = match self.reader.fill_buf() {
                Ok(b) => b,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(format!("HTTP stream timed out after {idle_timeout_secs}s"));
                    }
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            if avail.is_empty() {
                self.done = true;
                return Ok(false);
            }
            let take = avail.len().min(remaining);
            if self.pending.len().saturating_add(take) > self.max_line_bytes {
                return Err(format!("HTTP line exceeded {} bytes", self.max_line_bytes));
            }
            self.pending.extend_from_slice(&avail[..take]);
            self.reader.consume(take);
            remaining -= take;
        }
        Ok(true)
    }

    fn read_line_cancellable(
        &mut self,
        cancel_flag: &AtomicBool,
        idle_timeout_secs: u64,
    ) -> Result<Option<String>, String> {
        loop {
            if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                let bytes: Vec<u8> = self.pending.drain(..=pos).collect();
                return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
            }
            if self.done || cancel_flag.load(Ordering::Relaxed) {
                if !self.pending.is_empty() && !cancel_flag.load(Ordering::Relaxed) {
                    let bytes = std::mem::take(&mut self.pending);
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
                return Ok(None);
            }
            if self.chunk_remaining == 0 {
                let mut size_line = String::new();
                match read_line_bounded_cancellable(
                    &mut self.reader,
                    &mut size_line,
                    MAX_HEADER_LINE_BYTES,
                    cancel_flag,
                    idle_timeout_secs,
                )? {
                    ReadOutcome::Cancelled | ReadOutcome::Eof => {
                        self.done = true;
                        continue;
                    }
                    ReadOutcome::Line => {}
                }
                let size_token = size_line
                    .trim()
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim();
                if size_token.is_empty() {
                    continue;
                }
                let chunk_len = usize::from_str_radix(size_token, 16)
                    .map_err(|_| format!("invalid HTTP chunk size '{size_token}'"))?;
                if chunk_len == 0 {
                    self.done = true;
                    continue;
                }
                self.chunk_remaining = chunk_len;
            }
            let want = self.chunk_remaining;
            let got = self.read_exact_cancellable(want, cancel_flag, idle_timeout_secs)?;
            if !got {
                continue;
            }
            self.chunk_remaining = 0;
            // Consume trailing CRLF after each chunk payload.
            let mut crlf = String::new();
            let _ = read_line_bounded_cancellable(
                &mut self.reader,
                &mut crlf,
                MAX_HEADER_LINE_BYTES,
                cancel_flag,
                idle_timeout_secs,
            )?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_chunked_openai_tool_calls() {
        let mut pending: BTreeMap<usize, (String, String)> = BTreeMap::new();
        let c1 = Value::parse(r#"[{"index":0,"function":{"name":"read_file","arguments":""}}]"#)
            .unwrap();
        let c2 = Value::parse(r#"[{"index":0,"function":{"arguments":"{\"path\":\"src/"}}]"#)
            .unwrap();
        let c3 = Value::parse(r#"[{"index":0,"function":{"arguments":"main.rs\"}"}}]"#).unwrap();
        accumulate_streamed_tool_calls(&mut pending, c1.as_array().unwrap());
        accumulate_streamed_tool_calls(&mut pending, c2.as_array().unwrap());
        accumulate_streamed_tool_calls(&mut pending, c3.as_array().unwrap());
        let xml = flush_accumulated_tool_calls(&mut pending);
        assert!(xml.contains("<tool_call>"));
        assert!(xml.contains("\"name\":\"read_file\""));
        assert!(xml.contains("\"path\":\"src/main.rs\""));
    }

    #[test]
    fn parses_http_urls_and_rejects_injection_or_bad_schemes() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:8080/v1/").unwrap(),
            ("127.0.0.1".to_string(), 8080, "".to_string())
        );
        assert_eq!(
            parse_http_url("http://[::1]:9000/api/v1").unwrap(),
            ("::1".to_string(), 9000, "/api".to_string())
        );
        assert_eq!(
            parse_http_url("http://[::1]").unwrap(),
            ("::1".to_string(), 80, "".to_string())
        );
        assert!(parse_http_url("https://example.com").is_err());
        assert!(parse_http_url("http://:8080").is_err());
        assert!(parse_http_url("http://localhost:0").is_err());
        assert!(parse_http_url("http://localhost:8080\r\nX-Inject: 1").is_err());
        assert!(parse_http_url("http://localhost:8080/v1?foo=bar").is_err());
        assert!(validate_header_value("secret\r\nInject: 1", "api_key").is_err());
    }

    #[test]
    fn chunked_reader_reassembles_split_sse_line() {
        let part1 = "data: {\"choices\":[{\"delta\":{\"con";
        let part2 = "tent\":\"hello\"}}]}\n\n";
        let wire = format!(
            "{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            part1.len(),
            part1,
            part2.len(),
            part2
        );
        let cancel = AtomicBool::new(false);
        let mut cr = ChunkedStreamReader::new(BufReader::new(wire.as_bytes()), 1024);
        let line1 = cr.read_line_cancellable(&cancel, 5).unwrap().unwrap();
        let line2 = cr.read_line_cancellable(&cancel, 5).unwrap().unwrap();
        let eof = cr.read_line_cancellable(&cancel, 5).unwrap();
        assert_eq!(
            line1,
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n"
        );
        assert_eq!(line2, "\n");
        assert!(eof.is_none());
    }

    #[test]
    fn read_line_bounded_rejects_oversize_line() {
        let long = format!("{}\n", "a".repeat(200));
        let cancel = AtomicBool::new(false);
        let mut out = String::new();
        let res = read_line_bounded_cancellable(
            &mut BufReader::new(long.as_bytes()),
            &mut out,
            64,
            &cancel,
            5,
        );
        assert!(res.is_err());
    }
}
