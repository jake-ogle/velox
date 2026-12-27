//! Zero-dependency web fetch, web search, and headless browser tools.
//!
//! Uses system `curl` directly (no shell invocation) and auto-discovers macOS Chromium-based
//! browsers for JS-rendered DOM snapshots, screenshots, and PDFs.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::json::Value;
use crate::tools::{ToolOutcome, resolve_confined_path, run_command_bounded};

const DEFAULT_TIMEOUT_SECS: u64 = 15;
const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024; // 2 MB download cap
const MAX_REDIRECTS: usize = 5;
const DEFAULT_MAX_CHARS: usize = 12_000;
const STATUS_SENTINEL: &str = "\n__VELOX_HTTP_META__";
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub status: u16,
    pub content_type: String,
    pub effective_url: String,
    pub body: String,
}

/// Validates that a URL uses `http://` or `https://`, has a valid host/port,
/// contains no whitespace/control chars or userinfo, and avoids obfuscated IPv4 literals.
pub fn validate_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(format!(
            "Only http:// and https:// URLs are allowed (got '{trimmed}')"
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL must not contain whitespace or control characters".to_string());
    }
    let (host, _port) = parse_url_host_port(trimmed)?;
    if is_obfuscated_ipv4(&host) {
        return Err(format!(
            "Obfuscated IPv4 literal is not allowed in URL host ('{host}')"
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_url_host_port(url: &str) -> Result<(String, u16), String> {
    let scheme_end = url
        .find("://")
        .ok_or_else(|| "URL missing '://'".to_string())?;
    let default_port = if url[..scheme_end].eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let rest = &url[scheme_end + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return Err("URL must contain a non-empty host".to_string());
    }
    if authority.contains('@') {
        return Err("URL must not contain userinfo ('@')".to_string());
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| "Malformed IPv6 literal in URL".to_string())?;
        let host = &after_open[..close];
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(format!("Invalid IPv6 host '{host}'"));
        }
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p_str) = tail.strip_prefix(':') {
            parse_port(p_str)?
        } else {
            return Err(format!("Invalid authority '{authority}'"));
        };
        return Ok((host.to_string(), port));
    }

    if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err(format!("IPv6 host must be bracketed: '{authority}'"));
        }
        if h.is_empty() {
            return Err("URL host must not be empty".to_string());
        }
        let port = parse_port(p_str)?;
        Ok((h.to_string(), port))
    } else {
        Ok((authority.to_string(), default_port))
    }
}

fn parse_port(p_str: &str) -> Result<u16, String> {
    let port = p_str
        .parse::<u16>()
        .map_err(|_| format!("Invalid port '{p_str}'"))?;
    if port == 0 {
        return Err("Port must be between 1 and 65535".to_string());
    }
    Ok(port)
}

/// Rejects single-integer (`2130706433`), hex (`0x7f000001`), and octal (`0177.0.0.1`) IPv4 forms.
fn is_obfuscated_ipv4(host: &str) -> bool {
    if host.is_empty() || host.contains(':') {
        return false;
    }
    let parts: Vec<&str> = host.split('.').collect();
    // Standard dotted-decimal IPv4 is checked via IpAddr parsing; reject leading-zero octets.
    if parts.len() == 4
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return parts.iter().any(|p| p.len() > 1 && p.starts_with('0'));
    }
    // Single/partial numeric or hex parts (e.g. `2130706433`, `0x7f000001`, `127.1`).
    if parts.len() <= 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && (p.starts_with("0x")
                    || p.starts_with("0X")
                    || p.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return true;
    }
    false
}

fn is_blocked_ipv4(ip: Ipv4Addr, allow_private: bool) -> bool {
    let o = ip.octets();
    // Always block unspecified, link-local / cloud metadata, multicast, and reserved ranges.
    if o[0] == 0
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] >= 240
    {
        return true;
    }
    if !allow_private {
        // Block loopback, RFC1918 private, and CGNAT (100.64.0.0/10).
        if ip.is_loopback()
            || ip.is_private()
            || (o[0] == 100 && (64..=127).contains(&o[1]))
        {
            return true;
        }
    }
    false
}

fn is_blocked_ip(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4, allow_private),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped, allow_private);
            }
            let segs = v6.segments();
            // Always block unspecified (`::`), multicast, link-local (`fe80::/10`), and AWS metadata (`fd00:ec2::254`).
            if v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xffc0) == 0xfe80
                || v6 == "fd00:ec2::254".parse::<Ipv6Addr>().unwrap()
            {
                return true;
            }
            if !allow_private {
                // Block loopback (`::1`) and unique local (`fc00::/7`).
                if v6.is_loopback() || (segs[0] & 0xfe00) == 0xfc00 {
                    return true;
                }
            }
            false
        }
    }
}

fn allow_local_fetch_env() -> bool {
    matches!(
        std::env::var("VELOX_ALLOW_LOCAL_FETCH")
            .ok()
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Checks a URL against SSRF rules (metadata/link-local always blocked; private/loopback
/// blocked unless `allow_private` is true). When `resolve_dns` is true, resolves DNS records
/// and rejects if any resolved address is blocked.
pub fn check_ssrf_url(url: &str, allow_private: bool, resolve_dns: bool) -> Result<(), String> {
    let safe = validate_http_url(url)?;
    let (host, port) = parse_url_host_port(&safe)?;
    let host_low = host.to_ascii_lowercase();

    if matches!(
        host_low.as_str(),
        "metadata.google.internal" | "metadata.goog" | "metadata.azure.internal" | "instance-data"
    ) {
        return Err(format!("Blocked cloud metadata endpoint '{host}'"));
    }
    if !allow_private && (host_low == "localhost" || host_low.ends_with(".localhost")) {
        return Err(format!(
            "Blocked loopback host '{host}' (set VELOX_ALLOW_LOCAL_FETCH=1 to allow local URLs)"
        ));
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_blocked_ip(ip, allow_private) {
            return Err(format!(
                "Blocked non-public IP address '{ip}' (set VELOX_ALLOW_LOCAL_FETCH=1 to allow local/private URLs)"
            ));
        }
        return Ok(());
    }

    if resolve_dns
        && let Ok(addrs) = (host.as_str(), port).to_socket_addrs()
    {
        for addr in addrs {
            if is_blocked_ip(addr.ip(), allow_private) {
                return Err(format!(
                    "Blocked URL '{host}': resolved to non-public IP '{}'",
                    addr.ip()
                ));
            }
        }
    }
    Ok(())
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(semi) = rest.strip_prefix('&').and_then(|r| {
            let mut max_scan = r.len().min(12);
            while max_scan > 0 && !r.is_char_boundary(max_scan) {
                max_scan -= 1;
            }
            r[..max_scan].find(';')
        }) {
            let entity = &rest[1..1 + semi];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                "hellip" => Some("…".to_string()),
                "rsquo" | "lsquo" => Some("'".to_string()),
                "rdquo" | "ldquo" => Some("\"".to_string()),
                "copy" => Some("©".to_string()),
                "middot" => Some("·".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(d) = decoded {
                out.push_str(&d);
                i += semi + 2;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start_rel = lower[open..].find('>')?;
    let content_start = open + start_rel + 1;
    let close_rel = lower[content_start..].find("</title>")?;
    let raw = &html[content_start..content_start + close_rel];
    let clean = collapse_inline_ws(&decode_html_entities(raw));
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

/// Converts HTML into readable plain/markdown-ish text, removing scripts, styles, SVGs, and comments.
pub fn html_to_text(html: &str) -> String {
    let without_comments = strip_delimited(html, "<!--", "-->");
    let mut cleaned = without_comments;
    for tag in ["script", "style", "noscript", "svg", "template"] {
        cleaned = strip_tag_block(&cleaned, tag);
    }

    let mut out = String::with_capacity(cleaned.len() / 2 + 16);
    let mut in_pre = false;
    let mut i = 0usize;
    let bytes = cleaned.as_bytes();

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = cleaned[i + 1..].find('>')
        {
            let raw_tag = cleaned[i + 1..i + 1 + rel_end].trim();
            let tag_lower = raw_tag.to_ascii_lowercase();
            let is_close = tag_lower.starts_with('/');
            let name_part = tag_lower.trim_start_matches('/');
            let tag_name = name_part
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");

            match tag_name {
                "pre" => {
                    out.push_str("\n```\n");
                    in_pre = !is_close;
                }
                "br" => out.push('\n'),
                "hr" => out.push_str("\n---\n"),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if is_close {
                        out.push_str("\n\n");
                    } else {
                        let lvl = tag_name[1..].parse::<usize>().unwrap_or(2).min(6);
                        out.push_str("\n\n");
                        for _ in 0..lvl {
                            out.push('#');
                        }
                        out.push(' ');
                    }
                }
                "li" => {
                    if is_close {
                        out.push('\n');
                    } else {
                        out.push_str("\n- ");
                    }
                }
                "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
                | "blockquote" | "tr" | "table" | "ul" | "ol" => {
                    out.push('\n');
                }
                "td" | "th" if !is_close => {
                    out.push_str("  ");
                }
                "title" | "head" => {
                    if !is_close && tag_name == "title" {
                        out.push_str("\n# ");
                    } else if is_close {
                        out.push('\n');
                    }
                }
                _ => {}
            }
            i += rel_end + 2;
            continue;
        }

        let ch = cleaned[i..].chars().next().unwrap();
        if in_pre {
            out.push(ch);
        } else if ch == '\r' || ch == '\n' || ch == '\t' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    let decoded = decode_html_entities(&out);
    normalize_text_lines(&decoded)
}

/// Extracts unique HTTP(S) anchor links `(label, url)` from HTML.
pub fn extract_links(html: &str, base_url: &str, limit: usize) -> Vec<(String, String)> {
    let cleaned = strip_tag_block(&strip_tag_block(html, "script"), "style");
    let lower = cleaned.to_ascii_lowercase();
    let origin = url_origin(base_url);
    let mut results = Vec::new();
    let mut pos = 0usize;

    while results.len() < limit {
        let Some(rel) = lower[pos..].find("<a ") else {
            break;
        };
        let a_start = pos + rel;
        let Some(tag_end_rel) = cleaned[a_start..].find('>') else {
            break;
        };
        let open_tag = &cleaned[a_start..a_start + tag_end_rel + 1];
        let body_start = a_start + tag_end_rel + 1;
        let Some(close_rel) = lower[body_start..].find("</a>") else {
            break;
        };
        let raw_label = &cleaned[body_start..body_start + close_rel];
        pos = body_start + close_rel + 4;

        let Some(href_raw) = extract_attr(open_tag, "href") else {
            continue;
        };
        let href = decode_html_entities(&href_raw);
        let resolved = resolve_href(&href, origin.as_deref());
        let Some(url) = resolved else {
            continue;
        };
        let label = collapse_inline_ws(&strip_all_tags(&decode_html_entities(raw_label)));
        if label.is_empty() {
            continue;
        }
        if results.iter().any(|(_, u)| u == &url) {
            continue;
        }
        results.push((truncate_chars(&label, 72), url));
    }
    results
}

fn resolve_href(href: &str, origin: Option<&str>) -> Option<String> {
    let h = href.trim();
    if h.is_empty() || h.starts_with('#') || h.starts_with("javascript:") || h.starts_with("mailto:") {
        return None;
    }
    if h.starts_with("http://") || h.starts_with("https://") {
        return Some(h.to_string());
    }
    if h.starts_with("//") {
        return Some(format!("https:{h}"));
    }
    if h.starts_with('/')
        && let Some(orig) = origin
    {
        return Some(format!("{orig}{h}"));
    }
    None
}

fn url_origin(url: &str) -> Option<String> {
    let scheme_end = url.find("://")?;
    let after = scheme_end + 3;
    let path_start = url[after..].find('/').map(|i| after + i).unwrap_or(url.len());
    Some(url[..path_start].to_string())
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut offset = 0usize;
    let idx = loop {
        let rel = lower[offset..].find(&needle)?;
        let pos = offset + rel;
        let prev = if pos == 0 {
            None
        } else {
            lower.as_bytes().get(pos - 1).copied()
        };
        if matches!(prev, Some(b' ' | b'\t' | b'\n' | b'\r')) {
            break pos;
        }
        offset = pos + needle.len();
    };
    let val_start = idx + needle.len();
    let rest = &tag[val_start..];
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        Some(stripped[..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn strip_delimited(input: &str, start_pat: &str, end_pat: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = input[pos..].find(start_pat) {
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        let after = start + start_pat.len();
        if let Some(end_rel) = input[after..].find(end_pat) {
            pos = after + end_rel + end_pat.len();
        } else {
            return out;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find(&open_pat) {
        let start = pos + rel;
        let next_b = lower.as_bytes().get(start + open_pat.len()).copied();
        let valid_boundary = matches!(next_b, Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r'));
        if !valid_boundary {
            out.push_str(&input[pos..start + open_pat.len()]);
            pos = start + open_pat.len();
            continue;
        }
        out.push_str(&input[pos..start]);
        if let Some(tag_end_rel) = lower[start..].find('>') {
            let tag_close = start + tag_end_rel;
            let self_closing = lower[start..tag_close].trim_end().ends_with('/');
            if self_closing {
                pos = tag_close + 1;
                continue;
            }
            if let Some(end_rel) = lower[tag_close + 1..].find(&close_pat) {
                pos = tag_close + 1 + end_rel + close_pat.len();
            } else {
                pos = input.len();
                break;
            }
        } else {
            pos = input.len();
            break;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn strip_all_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        if ch == '<' {
            in_tag = true;
            out.push(' ');
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(ch);
        }
    }
    out
}

fn collapse_inline_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_text_lines(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_streak = 0usize;
    for line in raw.lines() {
        let collapsed = line.trim_end();
        let is_blank = collapsed.trim().is_empty();
        if is_blank {
            blank_streak += 1;
            if blank_streak <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_streak = 0;
            let cleaned = if collapsed.starts_with("```") {
                collapsed.to_string()
            } else {
                collapsed.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            lines.push(cleaned);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

// ============================================================================
// HTTP fetch via system curl
// ============================================================================

pub fn curl_get(
    url: &str,
    timeout_secs: u64,
    headers: &[(&str, &str)],
    max_bytes: usize,
) -> Result<FetchResponse, String> {
    curl_get_with_policy(url, timeout_secs, headers, max_bytes, allow_local_fetch_env())
}

fn curl_get_with_policy(
    url: &str,
    timeout_secs: u64,
    headers: &[(&str, &str)],
    max_bytes: usize,
    allow_private: bool,
) -> Result<FetchResponse, String> {
    for (k, v) in headers {
        if k.chars().any(|c| c.is_control()) || v.chars().any(|c| c.is_control()) {
            return Err("HTTP header must not contain control characters".to_string());
        }
    }

    let mut current_url = validate_http_url(url)?;
    check_ssrf_url(&current_url, allow_private, true)?;
    let initial_origin = url_origin(&current_url);
    let clamped_timeout = timeout_secs.clamp(3, 60);
    let clamped_bytes = max_bytes.min(MAX_FETCH_BYTES);

    // Follow redirects manually (no -L) so every redirect hop is validated against SSRF rules.
    for hop in 0..=MAX_REDIRECTS {
        let mut cmd = Command::new("curl");
        cmd.args([
            "-sS",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--connect-timeout",
            "10",
            "--max-time",
            &clamped_timeout.to_string(),
            "--max-filesize",
            &clamped_bytes.to_string(),
            "-A",
            USER_AGENT,
            "-w",
            &format!(
                "{STATUS_SENTINEL}%{{http_code}}|%{{content_type}}|%{{redirect_url}}|%{{url_effective}}"
            ),
        ]);
        let same_origin = url_origin(&current_url) == initial_origin;
        for (k, v) in headers {
            if !same_origin
                && (k.eq_ignore_ascii_case("authorization")
                    || k.eq_ignore_ascii_case("x-subscription-token")
                    || k.eq_ignore_ascii_case("cookie"))
            {
                continue;
            }
            cmd.arg("-H").arg(format!("{k}: {v}"));
        }
        cmd.arg("--").arg(&current_url);

        let output = run_command_bounded(
            &mut cmd,
            Duration::from_secs(clamped_timeout + 5),
            clamped_bytes.saturating_add(8192),
            None,
            "curl",
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let code = output.status.code().unwrap_or(-1);
            return Err(if stderr.is_empty() {
                format!("curl failed (exit {code}) for {current_url}")
            } else {
                format!("curl failed (exit {code}): {stderr}")
            });
        }

        let raw = String::from_utf8_lossy(&output.stdout);
        let (body_part, meta_part) = if let Some(idx) = raw.rfind(STATUS_SENTINEL) {
            (&raw[..idx], &raw[idx + STATUS_SENTINEL.len()..])
        } else {
            (raw.as_ref(), "200|||")
        };
        let mut meta_fields = meta_part.splitn(4, '|');
        let status = meta_fields
            .next()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .unwrap_or(0);
        let content_type = meta_fields.next().unwrap_or("").trim().to_string();
        let redirect_url = meta_fields.next().unwrap_or("").trim().to_string();
        let effective_url = meta_fields
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&current_url)
            .to_string();

        if matches!(status, 301 | 302 | 303 | 307 | 308) && !redirect_url.is_empty() {
            if hop >= MAX_REDIRECTS {
                return Err(format!("Exceeded maximum redirects ({MAX_REDIRECTS})"));
            }
            let next_url = validate_http_url(&redirect_url)?;
            check_ssrf_url(&next_url, allow_private, true)?;
            current_url = next_url;
            continue;
        }

        let mut body = body_part.to_string();
        if output.stdout_truncated {
            body.push_str("\n\n[...response truncated at download size limit...]");
        }
        return Ok(FetchResponse {
            status,
            content_type,
            effective_url,
            body,
        });
    }
    Err(format!("Exceeded maximum redirects ({MAX_REDIRECTS})"))
}

// ============================================================================
// Search parsers (Brave, SearXNG, DuckDuckGo HTML/Lite)
// ============================================================================

pub fn parse_brave_results(raw_json: &str, max_results: usize) -> Result<Vec<SearchResult>, String> {
    let val = Value::parse(raw_json)?;
    let arr = val
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(|r| r.as_array())
        .ok_or_else(|| "Brave response missing web.results array".to_string())?;
    let mut out = Vec::new();
    for item in arr.iter().take(max_results) {
        let title = item.get_str("title").unwrap_or("").trim().to_string();
        let url = item.get_str("url").unwrap_or("").trim().to_string();
        let snippet = strip_all_tags(&decode_html_entities(
            item.get_str("description").unwrap_or(""),
        ));
        if !url.is_empty() && validate_http_url(&url).is_ok() {
            out.push(SearchResult {
                title,
                url,
                snippet: collapse_inline_ws(&snippet),
            });
        }
    }
    Ok(out)
}

pub fn parse_searxng_results(raw_json: &str, max_results: usize) -> Result<Vec<SearchResult>, String> {
    let val = Value::parse(raw_json)?;
    let arr = val
        .get("results")
        .and_then(|r| r.as_array())
        .ok_or_else(|| "SearXNG response missing results array".to_string())?;
    let mut out = Vec::new();
    for item in arr.iter().take(max_results) {
        let title = item.get_str("title").unwrap_or("").trim().to_string();
        let url = item.get_str("url").unwrap_or("").trim().to_string();
        let snippet = collapse_inline_ws(&decode_html_entities(
            item.get_str("content").unwrap_or(""),
        ));
        if !url.is_empty() && validate_http_url(&url).is_ok() {
            out.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }
    Ok(out)
}

pub fn parse_duckduckgo_results(html: &str, max_results: usize) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;

    // Supports both DuckDuckGo HTML (`class="result__a"`) and Lite (`class="result-link"`).
    while results.len() < max_results {
        let next_html = lower[pos..].find("result__a").map(|i| pos + i);
        let next_lite = lower[pos..].find("result-link").map(|i| pos + i);
        let marker_pos = match (next_html, next_lite) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let Some(a_open) = lower[..marker_pos].rfind("<a ") else {
            pos = marker_pos + 10;
            continue;
        };
        let Some(open_end_rel) = html[a_open..].find('>') else {
            break;
        };
        let open_tag = &html[a_open..a_open + open_end_rel + 1];
        let body_start = a_open + open_end_rel + 1;
        let Some(close_rel) = lower[body_start..].find("</a>") else {
            break;
        };
        let title = collapse_inline_ws(&strip_all_tags(&decode_html_entities(
            &html[body_start..body_start + close_rel],
        )));
        pos = body_start + close_rel + 4;

        let Some(raw_href) = extract_attr(open_tag, "href") else {
            continue;
        };
        let url = unwrap_ddg_url(&decode_html_entities(&raw_href));
        if url.is_empty() || !url.starts_with("http") {
            continue;
        }

        // Look ahead for the closest snippet inside this result row.
        let mut look_end = (pos + 1500).min(html.len());
        while look_end > pos && !lower.is_char_boundary(look_end) {
            look_end -= 1;
        }
        let window_lower = &lower[pos..look_end];
        let snippet_marker = window_lower
            .find("result__snippet")
            .or_else(|| window_lower.find("result-snippet"));
        let snippet = if let Some(s_rel) = snippet_marker {
            let s_abs = pos + s_rel;
            if let Some(gt_rel) = html[s_abs..].find('>') {
                let s_body = s_abs + gt_rel + 1;
                let end_tag = lower[s_body..]
                    .find("</a>")
                    .into_iter()
                    .chain(lower[s_body..].find("</td>"))
                    .chain(lower[s_body..].find("</div>"))
                    .min()
                    .unwrap_or(0);
                collapse_inline_ws(&strip_all_tags(&decode_html_entities(
                    &html[s_body..s_body + end_tag],
                )))
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if !results.iter().any(|r: &SearchResult| r.url == url) {
            results.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }
    results
}

fn unwrap_ddg_url(href: &str) -> String {
    let trimmed = href.trim();
    if let Some(uddg_pos) = trimmed.find("uddg=") {
        let after = &trimmed[uddg_pos + 5..];
        let encoded = after.split('&').next().unwrap_or(after);
        return url_decode(encoded);
    }
    if trimmed.starts_with("//") {
        return format!("https:{trimmed}");
    }
    trimmed.to_string()
}

// ============================================================================
// Headless browser discovery (Chrome / Chromium / Brave / Edge)
// ============================================================================

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&candidate)
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return Some(candidate);
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn find_headless_browser() -> Option<(String, PathBuf)> {
    const MAC_CANDIDATES: &[(&str, &str)] = &[
        (
            "Google Chrome",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ),
        (
            "Chromium",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ),
        (
            "Brave Browser",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ),
        (
            "Microsoft Edge",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ),
    ];
    for (name, path) in MAC_CANDIDATES {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(((*name).to_string(), p));
        }
    }
    for bin in ["chromium", "google-chrome", "chrome"] {
        if let Some(p) = find_in_path(bin) {
            return Some((bin.to_string(), p));
        }
    }
    None
}

pub fn browser_status_summary() -> String {
    let mut lines = Vec::new();
    match find_headless_browser() {
        Some((name, path)) => lines.push(format!("headless: {name} ({})", path.display())),
        None => lines.push(
            "headless: not found (install Google Chrome, Chromium, or Brave for JS snapshots/screenshots/PDF)"
                .to_string(),
        ),
    }
    let has_curl = find_in_path("curl").is_some();
    lines.push(format!("curl: {}", if has_curl { "available" } else { "missing" }));
    let has_open = find_in_path("open").is_some();
    lines.push(format!(
        "system open: {}",
        if has_open { "available" } else { "missing" }
    ));
    let search_backend = if std::env::var_os("BRAVE_API_KEY").is_some() {
        "Brave Search API ($BRAVE_API_KEY)"
    } else if std::env::var_os("SEARXNG_URL").is_some() {
        "SearXNG ($SEARXNG_URL)"
    } else {
        "DuckDuckGo HTML/Lite (zero-config fallback)"
    };
    lines.push(format!("web_search backend: {search_backend}"));
    lines.join("\n")
}

// ============================================================================
// Tool executors
// ============================================================================

pub fn exec_web_fetch(args: &Value) -> ToolOutcome {
    let Some(raw_url) = args.get_str("url") else {
        return ToolOutcome::err("missing required parameter 'url'");
    };
    let raw_mode = args.get_bool("raw").unwrap_or(false);
    let max_chars = args
        .get_usize("max_chars")
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(256, 40_000);

    let resp = match curl_get(raw_url, DEFAULT_TIMEOUT_SECS, &[], MAX_FETCH_BYTES) {
        Ok(r) => r,
        Err(e) => return ToolOutcome::err(e),
    };

    let ct_low = resp.content_type.to_ascii_lowercase();
    let is_html = ct_low.contains("html")
        || resp.body.trim_start().starts_with("<!DOCTYPE")
        || resp.body.trim_start().starts_with("<!doctype")
        || resp.body.trim_start().starts_with("<html");

    let (title, body_text) = if raw_mode || !is_html {
        (None, resp.body.clone())
    } else {
        (extract_title(&resp.body), html_to_text(&resp.body))
    };

    let capped = cap_chars(&body_text, max_chars);
    let mut content = format!(
        "URL: {}\nStatus: {}\nContent-Type: {}\n",
        resp.effective_url, resp.status, resp.content_type
    );
    if let Some(t) = &title {
        content.push_str(&format!("Title: {t}\n"));
    }
    content.push('\n');
    content.push_str(&capped);

    let line_count = capped.lines().count();
    let title_part = title
        .as_deref()
        .map(|t| format!(" · \"{}\"", truncate_chars(t, 44)))
        .unwrap_or_default();
    let preview = format!(
        "HTTP {} · {} bytes · {line_count} lines{title_part}",
        resp.status,
        resp.body.len()
    );

    if resp.status >= 400 {
        ToolOutcome {
            content,
            preview,
            is_error: true,
        }
    } else {
        ToolOutcome {
            content,
            preview,
            is_error: false,
        }
    }
}

fn is_ddg_bot_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("anomaly-modal")
        || lower.contains("anomaly.js")
        || lower.contains("challenge-form")
        || lower.contains("unfortunately, bots use duckduckgo")
}

pub fn exec_web_search(args: &Value) -> ToolOutcome {
    let Some(query) = args.get_str("query") else {
        return ToolOutcome::err("missing required parameter 'query'");
    };
    let q = query.trim();
    if q.is_empty() {
        return ToolOutcome::err("'query' must not be empty");
    }
    let max_results = args.get_usize("max_results").unwrap_or(8).clamp(1, 20);
    let encoded = url_encode(q);

    let (backend_name, results) = if let Ok(key) = std::env::var("BRAVE_API_KEY")
        && !key.trim().is_empty()
    {
        let url = format!(
            "https://api.search.brave.com/res/v1/web/search?q={encoded}&count={max_results}"
        );
        let resp = match curl_get(
            &url,
            DEFAULT_TIMEOUT_SECS,
            &[("Accept", "application/json"), ("X-Subscription-Token", key.trim())],
            MAX_FETCH_BYTES,
        ) {
            Ok(r) => r,
            Err(e) => return ToolOutcome::err(format!("Brave search failed: {e}")),
        };
        if resp.status >= 400 {
            return ToolOutcome::err(format!("Brave search HTTP {}: {}", resp.status, truncate_chars(&resp.body, 200)));
        }
        match parse_brave_results(&resp.body, max_results) {
            Ok(r) => ("brave", r),
            Err(e) => return ToolOutcome::err(e),
        }
    } else if let Ok(base) = std::env::var("SEARXNG_URL")
        && !base.trim().is_empty()
    {
        let trimmed = base.trim().trim_end_matches('/');
        if let Err(e) = validate_http_url(trimmed) {
            return ToolOutcome::err(format!("Invalid SEARXNG_URL: {e}"));
        }
        if trimmed.contains('?') || trimmed.contains('#') {
            return ToolOutcome::err("Invalid SEARXNG_URL: must not contain query or fragment");
        }
        let url = format!("{trimmed}/search?q={encoded}&format=json");
        let resp = match curl_get_with_policy(
            &url,
            DEFAULT_TIMEOUT_SECS,
            &[("Accept", "application/json")],
            MAX_FETCH_BYTES,
            true,
        ) {
            Ok(r) => r,
            Err(e) => return ToolOutcome::err(format!("SearXNG search failed: {e}")),
        };
        if resp.status >= 400 {
            return ToolOutcome::err(format!("SearXNG search HTTP {}", resp.status));
        }
        match parse_searxng_results(&resp.body, max_results) {
            Ok(r) => ("searxng", r),
            Err(e) => return ToolOutcome::err(e),
        }
    } else {
        // Default zero-config DuckDuckGo HTML endpoint, with Lite fallback.
        let url = format!("https://html.duckduckgo.com/html/?q={encoded}");
        let resp = match curl_get(&url, DEFAULT_TIMEOUT_SECS, &[], MAX_FETCH_BYTES) {
            Ok(r) => r,
            Err(e) => return ToolOutcome::err(format!("web_search failed: {e}")),
        };
        if is_ddg_bot_challenge(&resp.body) {
            return ToolOutcome::err(
                "DuckDuckGo returned an anti-bot/CAPTCHA challenge; automated search is blocked on the zero-config fallback. Set BRAVE_API_KEY or SEARXNG_URL for reliable web_search, or use web_fetch on a specific URL.",
            );
        }
        let mut parsed = parse_duckduckgo_results(&resp.body, max_results);
        if parsed.is_empty() {
            let lite_url = format!("https://lite.duckduckgo.com/lite/?q={encoded}");
            if let Ok(lite_resp) = curl_get(&lite_url, DEFAULT_TIMEOUT_SECS, &[], MAX_FETCH_BYTES) {
                if is_ddg_bot_challenge(&lite_resp.body) {
                    return ToolOutcome::err(
                        "DuckDuckGo Lite returned an anti-bot/CAPTCHA challenge; automated search is blocked on the zero-config fallback. Set BRAVE_API_KEY or SEARXNG_URL for reliable web_search, or use web_fetch on a specific URL.",
                    );
                }
                parsed = parse_duckduckgo_results(&lite_resp.body, max_results);
            }
        }
        ("duckduckgo", parsed)
    };

    if results.is_empty() {
        return ToolOutcome {
            content: format!("No search results found for '{q}' (backend: {backend_name})."),
            preview: format!("0 results ({backend_name})"),
            is_error: false,
        };
    }

    let mut content = format!("Search results for \"{q}\" ({}, {}):\n\n", results.len(), backend_name);
    let mut preview_lines = vec![format!("{} results for \"{q}\" ({backend_name})", results.len())];
    for (i, r) in results.iter().enumerate() {
        content.push_str(&format!("{}. {}\n   {}\n", i + 1, r.title, r.url));
        if !r.snippet.is_empty() {
            content.push_str(&format!("   {}\n", r.snippet));
        }
        content.push('\n');
        if i < 4 {
            preview_lines.push(format!(
                "{}. {} — {}",
                i + 1,
                truncate_chars(&r.title, 44),
                truncate_chars(&r.url, 50)
            ));
        }
    }

    ToolOutcome {
        content: content.trim_end().to_string(),
        preview: preview_lines.join("\n"),
        is_error: false,
    }
}

pub fn exec_browser(args: &Value, cwd: &Path) -> ToolOutcome {
    let action = args
        .get_str("action")
        .unwrap_or("snapshot")
        .trim()
        .to_ascii_lowercase();

    if action == "status" {
        let info = browser_status_summary();
        return ToolOutcome {
            content: info.clone(),
            preview: info,
            is_error: false,
        };
    }

    let Some(raw_url) = args.get_str("url") else {
        return ToolOutcome::err("missing required parameter 'url'");
    };
    let url = match validate_http_url(raw_url) {
        Ok(u) => u,
        Err(e) => return ToolOutcome::err(e),
    };
    if let Err(e) = check_ssrf_url(&url, allow_local_fetch_env(), true) {
        return ToolOutcome::err(e);
    }

    match action.as_str() {
        "open" => {
            let status = Command::new("open").arg(&url).status();
            match status {
                Ok(st) if st.success() => ToolOutcome {
                    content: format!("Opened {url} in default system browser."),
                    preview: format!("opened {url}"),
                    is_error: false,
                },
                Ok(st) => ToolOutcome::err(format!("`open` exited with code {:?}", st.code())),
                Err(e) => ToolOutcome::err(format!("Failed to launch system browser: {e}")),
            }
        }
        "snapshot" => {
            let Some((browser_name, browser_path)) = find_headless_browser() else {
                // Graceful fallback to curl-based fetch if no Chromium browser is installed.
                let mut fb = exec_web_fetch(args);
                fb.preview = format!("{} (fallback: no headless browser)", fb.preview);
                return fb;
            };
            let wait_ms = args.get_usize("wait_ms").unwrap_or(4000).clamp(500, 20_000);
            let include_links = args.get_bool("include_links").unwrap_or(true);
            let timeout_secs = (wait_ms as u64 / 1000 + 25).clamp(15, 60);
            let mut cmd = Command::new(&browser_path);
            cmd.args([
                "--headless=new",
                "--disable-gpu",
                "--dump-dom",
                &format!("--virtual-time-budget={wait_ms}"),
                &url,
            ]);
            let out = match run_command_bounded(
                &mut cmd,
                Duration::from_secs(timeout_secs),
                MAX_FETCH_BYTES,
                None,
                &browser_name,
            ) {
                Ok(o) => o,
                Err(e) => return ToolOutcome::err(e),
            };
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return ToolOutcome::err(format!(
                    "{browser_name} snapshot failed: {}",
                    truncate_chars(err.trim(), 240)
                ));
            }
            let dom = String::from_utf8_lossy(&out.stdout);
            let title = extract_title(&dom);
            let text = cap_chars(&html_to_text(&dom), DEFAULT_MAX_CHARS);
            let mut content = format!("URL: {url}\nRenderer: {browser_name} (headless)\n");
            if let Some(t) = &title {
                content.push_str(&format!("Title: {t}\n"));
            }
            content.push('\n');
            content.push_str(&text);

            let mut link_count = 0usize;
            if include_links {
                let links = extract_links(&dom, &url, 25);
                link_count = links.len();
                if !links.is_empty() {
                    content.push_str("\n\n## Links\n");
                    for (i, (label, link_url)) in links.iter().enumerate() {
                        content.push_str(&format!("[{}] {} -> {}\n", i + 1, label, link_url));
                    }
                }
            }
            let preview = format!(
                "{browser_name} snapshot · {} lines · {link_count} links{}",
                text.lines().count(),
                title
                    .as_deref()
                    .map(|t| format!(" · \"{}\"", truncate_chars(t, 40)))
                    .unwrap_or_default()
            );
            ToolOutcome {
                content,
                preview,
                is_error: false,
            }
        }
        "screenshot" | "pdf" => {
            let Some((browser_name, browser_path)) = find_headless_browser() else {
                return ToolOutcome::err(
                    "No headless Chromium browser found. Install Google Chrome, Chromium, or Brave Browser.",
                );
            };
            let ext = if action == "pdf" { "pdf" } else { "png" };
            let target_path = if let Some(raw_p) = args.get_str("path") {
                match resolve_confined_path(raw_p, cwd) {
                    Ok(p) => p,
                    Err(e) => return ToolOutcome::err(e),
                }
            } else {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                cwd.join(".velox").join("browser").join(format!("page-{ts}.{ext}"))
            };
            if let Some(parent) = target_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(e) = fs::create_dir_all(parent)
            {
                return ToolOutcome::err(format!("Failed to create output dir: {e}"));
            }

            let wait_ms = args.get_usize("wait_ms").unwrap_or(4000).clamp(500, 20_000);
            let timeout_secs = (wait_ms as u64 / 1000 + 25).clamp(15, 60);
            let mut cmd = Command::new(&browser_path);
            cmd.args([
                "--headless=new",
                "--disable-gpu",
                &format!("--virtual-time-budget={wait_ms}"),
            ]);
            if action == "pdf" {
                cmd.arg(format!("--print-to-pdf={}", target_path.display()));
            } else {
                let w = args.get_usize("width").unwrap_or(1280).clamp(320, 3840);
                let h = args.get_usize("height").unwrap_or(800).clamp(240, 2160);
                cmd.arg(format!("--window-size={w},{h}"));
                cmd.arg(format!("--screenshot={}", target_path.display()));
            }
            cmd.arg(&url);

            let out = match run_command_bounded(
                &mut cmd,
                Duration::from_secs(timeout_secs),
                MAX_FETCH_BYTES,
                None,
                &browser_name,
            ) {
                Ok(o) => o,
                Err(e) => return ToolOutcome::err(e),
            };
            if !out.status.success() || !target_path.exists() {
                let err = String::from_utf8_lossy(&out.stderr);
                return ToolOutcome::err(format!(
                    "{browser_name} {action} failed: {}",
                    truncate_chars(err.trim(), 240)
                ));
            }
            let bytes = fs::metadata(&target_path).map(|m| m.len()).unwrap_or(0);
            let rel = target_path
                .strip_prefix(cwd)
                .unwrap_or(&target_path)
                .display()
                .to_string();
            let msg = format!("Saved {action} ({bytes} bytes) to {rel}");
            ToolOutcome {
                content: msg.clone(),
                preview: msg,
                is_error: false,
            }
        }
        other => ToolOutcome::err(format!(
            "Unknown browser action '{other}'. Use: status | open | snapshot | screenshot | pdf"
        )),
    }
}

fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str(&format!("\n\n[...truncated at {max} chars...]"));
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_and_rejects_unsafe_urls() {
        assert!(validate_http_url("https://example.com/docs?a=1").is_ok());
        assert!(validate_http_url("http://localhost:8080").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
        assert!(validate_http_url("https://bad url.com").is_err());
        assert!(validate_http_url("https://user@example.com/").is_err());
        assert!(validate_http_url("http://2130706433/").is_err());
        assert!(validate_http_url("http://0x7f000001/").is_err());
        assert!(validate_http_url("http://0177.0.0.1/").is_err());
        assert!(validate_http_url("http://example.com:99999/").is_err());
    }

    #[test]
    fn ssrf_blocks_metadata_private_and_loopback() {
        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://127.0.0.1:8080/",
            "http://localhost:3000/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fe80::1]/",
            "http://[fd00:ec2::254]/",
            "http://0.0.0.0/",
        ] {
            assert!(
                check_ssrf_url(blocked, false, false).is_err(),
                "expected SSRF block for {blocked}"
            );
        }
        // Local SearXNG mode allows loopback but still blocks metadata/link-local.
        assert!(check_ssrf_url("http://127.0.0.1:8888/", true, false).is_ok());
        assert!(check_ssrf_url("http://169.254.169.254/", true, false).is_err());
        assert!(check_ssrf_url("http://metadata.google.internal/", true, false).is_err());
        assert!(check_ssrf_url("https://93.184.216.34/", false, false).is_ok());
    }

    #[test]
    fn utf8_boundaries_in_entity_decoding_and_ddg_parsing() {
        // Multibyte em-dash straddles byte offset 12 after '&'.
        let tricky = "&1234567890—rest;";
        let decoded = decode_html_entities(tricky);
        assert_eq!(decoded, tricky);

        // Build DDG HTML where a multibyte char straddles pos + 1500.
        let filler = "a".repeat(1499);
        let html = format!(
            r#"<div class="result"><a class="result__a" href="https://example.com">Title</a>{filler}—<a class="result__snippet">Hi</a></div>"#
        );
        let parsed = parse_duckduckgo_results(&html, 5);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].url, "https://example.com");
    }

    #[test]
    fn extract_attr_ignores_data_href_and_json_search_filters_schemes() {
        let tag = r#"<a data-href="https://wrong.example" href="https://right.example">"#;
        assert_eq!(extract_attr(tag, "href").as_deref(), Some("https://right.example"));

        let brave = r#"{"web":{"results":[{"title":"Bad","url":"javascript:alert(1)","description":"x"},{"title":"Good","url":"https://example.com","description":"ok"}]}}"#;
        let br = parse_brave_results(brave, 5).unwrap();
        assert_eq!(br.len(), 1);
        assert_eq!(br[0].url, "https://example.com");
    }

    #[test]
    fn detects_duckduckgo_bot_challenge_pages() {
        let html = r#"<form id="challenge-form" action="//duckduckgo.com/anomaly.js"><div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div></form>"#;
        assert!(is_ddg_bot_challenge(html));
        assert!(!is_ddg_bot_challenge(
            r#"<a class="result__a" href="https://example.com">Weather</a>"#
        ));
    }

    #[test]
    fn url_encode_and_decode_round_trip() {
        let q = "rust async tokio & hyper!";
        let enc = url_encode(q);
        assert!(!enc.contains(' '));
        assert_eq!(url_decode(&enc), q);
    }

    #[test]
    fn html_to_text_strips_scripts_styles_and_decodes_entities() {
        let html = r#"
            <html><head><title>Velox &amp; Metal</title>
            <script>console.log("ignore me");</script>
            <style>.x { color: red; }</style></head>
            <body><!-- hidden comment -->
            <h1>Hello &ldquo;World&rdquo;</h1>
            <p>Line one<br>Line two &mdash; fast!</p>
            <ul><li>First</li><li>Second</li></ul>
            </body></html>
        "#;
        assert_eq!(extract_title(html).as_deref(), Some("Velox & Metal"));
        let text = html_to_text(html);
        assert!(!text.contains("ignore me"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("hidden comment"));
        assert!(text.contains("# Hello \"World\""));
        assert!(text.contains("Line two — fast!"));
        assert!(text.contains("- First"));
        assert!(text.contains("- Second"));
    }

    #[test]
    fn extracts_and_resolves_links() {
        let html = r##"
            <a href="/docs">Docs</a>
            <a href="https://rust-lang.org">Rust</a>
            <a href="javascript:void(0)">Skip</a>
            <a href="#top">Anchor</a>
        "##;
        let links = extract_links(html, "https://example.com/page", 10);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0], ("Docs".to_string(), "https://example.com/docs".to_string()));
        assert_eq!(links[1], ("Rust".to_string(), "https://rust-lang.org".to_string()));
    }

    #[test]
    fn parses_duckduckgo_html_and_unwraps_redirects() {
        let html = r#"
            <div class="result">
              <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&amp;rut=abc">Rust Programming</a>
              <a class="result__snippet">A language empowering everyone.</a>
            </div>
        "#;
        let results = parse_duckduckgo_results(html, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Rust Programming");
        assert_eq!(results[0].url, "https://www.rust-lang.org/");
        assert!(results[0].snippet.contains("empowering everyone"));
    }

    #[test]
    fn parses_brave_and_searxng_json_results() {
        let brave = r#"{"web":{"results":[{"title":"Metal","url":"https://developer.apple.com/metal/","description":"GPU &amp; <b>compute</b>"}]}}"#;
        let br = parse_brave_results(brave, 5).unwrap();
        assert_eq!(br.len(), 1);
        assert_eq!(br[0].snippet, "GPU & compute");

        let sx = r#"{"results":[{"title":"Velox","url":"https://example.com","content":"Fast agent"}]}"#;
        let sr = parse_searxng_results(sx, 5).unwrap();
        assert_eq!(sr.len(), 1);
        assert_eq!(sr[0].title, "Velox");
    }
}
