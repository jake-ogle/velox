//! Lightweight, zero-dependency streaming Markdown renderer for terminal output.
//!
//! Styles headings, **bold**, `inline code`, bullet markers, and fenced code blocks
//! using the `velox` obsidian/titanium/cyan palette while staying flicker-free during streaming.

use crate::art::{CODE_BG, CREAM, DIM, MUTED, SKY, SLATE, TERRACOTTA};

const MAX_SINGLE_LINE_BYTES: usize = 64 * 1024;

/// Incremental line-aware Markdown formatter safe for token-by-token streaming.
pub struct StreamingMarkdown {
    color: bool,
    width: usize,
    line_buf: String,
    in_fence: bool,
    fence_lang: String,
    first_chunk: bool,
    indent: String,
}

impl StreamingMarkdown {
    pub fn new(color: bool, width: usize) -> Self {
        Self {
            color,
            width: width.max(24),
            line_buf: String::new(),
            in_fence: false,
            fence_lang: String::new(),
            first_chunk: true,
            indent: String::new(),
        }
    }

    pub fn with_indent(mut self, indent: &str) -> Self {
        self.indent = indent.to_string();
        self
    }

    pub fn set_width(&mut self, width: usize) {
        self.width = width.max(24);
    }

    /// Feeds a streamed text delta and returns styled ANSI output ready to print.
    pub fn push(&mut self, delta: &str) -> String {
        if !self.color {
            return if self.indent.is_empty() {
                delta.to_string()
            } else {
                let mut out = String::new();
                for ch in delta.chars() {
                    if self.first_chunk {
                        out.push_str(&self.indent);
                        self.first_chunk = false;
                    }
                    out.push(ch);
                    if ch == '\n' {
                        self.first_chunk = true;
                    }
                }
                out
            };
        }

        let mut out = String::new();
        for ch in delta.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.line_buf);
                out.push_str(&self.render_complete_line(&line));
                out.push('\n');
                self.first_chunk = false;
            } else {
                self.line_buf.push(ch);
                if self.line_buf.len() >= MAX_SINGLE_LINE_BYTES {
                    let line = std::mem::take(&mut self.line_buf);
                    out.push_str(&self.render_complete_line(&line));
                    self.first_chunk = false;
                }
            }
        }
        out
    }

    /// Flushes any trailing partial line without forcing an extra newline.
    pub fn finish(&mut self) -> String {
        if !self.color {
            return String::new();
        }
        if self.line_buf.is_empty() {
            if self.in_fence {
                self.in_fence = false;
                self.fence_lang.clear();
            }
            return String::new();
        }
        let line = std::mem::take(&mut self.line_buf);
        let rendered = self.render_complete_line(&line);
        if self.in_fence {
            self.in_fence = false;
            self.fence_lang.clear();
        }
        rendered
    }

    fn render_complete_line(&mut self, raw: &str) -> String {
        let trimmed = raw.trim_start();
        let lead_spaces = raw.len() - trimmed.len();
        let prefix_ws = &raw[..lead_spaces];
        let ind = &self.indent;

        // Handle fenced code block open/close markers (```lang).
        if let Some(rest) = trimmed.strip_prefix("```") {
            let bar_w = self.width.saturating_sub(ind.len() + 4).clamp(12, 68);
            if !self.in_fence {
                self.in_fence = true;
                self.fence_lang = rest.trim().to_string();
                let label = if self.fence_lang.is_empty() {
                    String::new()
                } else {
                    format!(" {} ", self.fence_lang)
                };
                let fill = bar_w.saturating_sub(label.chars().count() + 2);
                return format!(
                    "{ind}{prefix_ws}\x1b[38;2;{};{};{}m╭─\x1b[1;38;2;{};{};{}m{label}\x1b[0m\x1b[38;2;{};{};{}m{}\x1b[0m",
                    DIM.0,
                    DIM.1,
                    DIM.2,
                    TERRACOTTA.0,
                    TERRACOTTA.1,
                    TERRACOTTA.2,
                    DIM.0,
                    DIM.1,
                    DIM.2,
                    "─".repeat(fill)
                );
            } else {
                self.in_fence = false;
                self.fence_lang.clear();
                return format!(
                    "{ind}{prefix_ws}\x1b[38;2;{};{};{}m╰{}\x1b[0m",
                    DIM.0,
                    DIM.1,
                    DIM.2,
                    "─".repeat(bar_w + 1)
                );
            }
        }

        if self.in_fence {
            return format!(
                "{ind}\x1b[38;2;{};{};{}m│ \x1b[38;2;{};{};{}m{raw}\x1b[0m",
                DIM.0, DIM.1, DIM.2, SLATE.0, SLATE.1, SLATE.2
            );
        }

        // Horizontal rules (---, ***, ___).
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                || trimmed.chars().all(|c| c == '*' || c == ' ')
                || trimmed.chars().all(|c| c == '_' || c == ' '))
            && trimmed.chars().filter(|c| !c.is_whitespace()).count() >= 3
        {
            let w = self.width.saturating_sub(ind.len() + 4).clamp(12, 64);
            return format!(
                "{ind}\x1b[38;2;{};{};{}m{}\x1b[0m",
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(w)
            );
        }

        // Headings (#, ##, ###).
        if let Some(level) = heading_level(trimmed) {
            let text = trimmed[level..].trim_start();
            let rgb = match level {
                1 => TERRACOTTA,
                2 => SKY,
                _ => CREAM,
            };
            let styled = render_inline(text, rgb, true);
            return format!("{ind}{styled}");
        }

        // Blockquote (> ...).
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let styled = render_inline(rest, MUTED, false);
            return format!(
                "{ind}{prefix_ws}\x1b[38;2;{};{};{}m▎ \x1b[0m{styled}",
                TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
            );
        }

        // Unordered list bullets (- item, * item).
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let marker = if lead_spaces >= 2 { "◦" } else { "•" };
            let styled = render_inline(rest, CREAM, false);
            return format!(
                "{ind}{prefix_ws}\x1b[38;2;{};{};{}m{marker}\x1b[0m {styled}",
                TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
            );
        }

        // Ordered list (1. item).
        if let Some((num, rest)) = ordered_list_item(trimmed) {
            let styled = render_inline(rest, CREAM, false);
            return format!(
                "{ind}{prefix_ws}\x1b[38;2;{};{};{}m{num}.\x1b[0m {styled}",
                TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
            );
        }

        format!("{ind}{prefix_ws}{}", render_inline(trimmed, CREAM, false))
    }
}

/// Convenience helper for rendering a complete multi-line Markdown block with optional left indent.
pub fn render_markdown_block(text: &str, color: bool, width: usize, indent: &str) -> String {
    let mut md = StreamingMarkdown::new(color, width).with_indent(indent);
    let mut out = md.push(text);
    out.push_str(&md.finish());
    out
}

fn heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        Some(hashes)
    } else {
        None
    }
}

fn ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let dot = trimmed.find(". ")?;
    if dot == 0 || dot > 4 {
        return None;
    }
    let num = &trimmed[..dot];
    if num.bytes().all(|b| b.is_ascii_digit()) {
        Some((num, &trimmed[dot + 2..]))
    } else {
        None
    }
}

/// Renders inline `**bold**` and `` `code` `` spans within a single line.
fn render_inline(line: &str, base_rgb: (u8, u8, u8), base_bold: bool) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut bold = base_bold;
    let mut plain_buf = String::new();

    let flush_plain = |out: &mut String, buf: &mut String, bold: bool| {
        if buf.is_empty() {
            return;
        }
        let weight = if bold { "1;" } else { "" };
        out.push_str(&format!(
            "\x1b[{weight}38;2;{};{};{}m{buf}\x1b[0m",
            base_rgb.0, base_rgb.1, base_rgb.2
        ));
        buf.clear();
    };

    while i < len {
        // Inline code span: `...`
        if bytes[i] == b'`'
            && let Some(rel_end) = line[i + 1..].find('`')
        {
            flush_plain(&mut out, &mut plain_buf, bold);
            let code = &line[i + 1..i + 1 + rel_end];
            out.push_str(&format!(
                "\x1b[38;2;{};{};{};48;2;{};{};{}m {code} \x1b[0m",
                TERRACOTTA.0,
                TERRACOTTA.1,
                TERRACOTTA.2,
                CODE_BG.0,
                CODE_BG.1,
                CODE_BG.2
            ));
            i += rel_end + 2;
            continue;
        }

        // Bold marker: **
        if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            flush_plain(&mut out, &mut plain_buf, bold);
            bold = !bold;
            i += 2;
            continue;
        }

        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        plain_buf.push(ch);
        i += ch.len_utf8();
    }
    flush_plain(&mut out, &mut plain_buf, bold);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_mode_passes_through_without_ansi() {
        let mut md = StreamingMarkdown::new(false, 80);
        let out = md.push("# Title\n- **bold** and `code`\n");
        assert_eq!(out, "# Title\n- **bold** and `code`\n");
        assert!(!out.contains("\x1b["));
    }

    #[test]
    fn styles_headings_bullets_bold_inline_code_and_fences() {
        let mut md = StreamingMarkdown::new(true, 80);
        let out = md.push("# Head\n- **hi** `x`\n```rs\nlet a = 1;\n```\n");
        assert!(out.contains("Head"));
        assert!(out.contains("•"));
        assert!(out.contains("hi"));
        assert!(out.contains(" x "));
        assert!(out.contains("╭─"));
        assert!(out.contains("rs"));
        assert!(out.contains("│ "));
        assert!(out.contains("let a = 1;"));
        assert!(out.contains("╰"));
    }

    #[test]
    fn streams_split_tokens_across_chunks() {
        let mut md = StreamingMarkdown::new(true, 80);
        let mut out = String::new();
        out.push_str(&md.push("hel"));
        out.push_str(&md.push("lo **wor"));
        out.push_str(&md.push("ld**!\n"));
        out.push_str(&md.finish());
        assert!(out.contains("hello "));
        assert!(out.contains("world"));
        assert!(out.contains("!"));
    }

    #[test]
    fn handles_utf8_unclosed_backtick_and_long_lines() {
        let mut md = StreamingMarkdown::new(true, 80);
        let mut out = md.push("café `unclosed **🚀**");
        out.push_str(&md.finish());
        assert!(out.contains("café"));
        assert!(out.contains("🚀"));

        let huge = "a".repeat(MAX_SINGLE_LINE_BYTES + 10);
        let mut flushed = md.push(&huge);
        flushed.push_str(&md.finish());
        assert!(flushed.contains("aaaa"));
    }
}
