//! Terminal styling, live spinner, markdown output, tool cards, live swarm board, and prompts.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::art::{AMBER, CORAL, CREAM, DIM, MUTED, SAGE, SKY, SLATE, TERRACOTTA, rainbow_rule};
use crate::editor::{ConfirmKey, RawModeGuard, read_confirm_key};
use crate::markdown::render_markdown_block;
use crate::swarm::{SwarmEvent, SwarmReport};

#[cfg(unix)]
unsafe extern "C" {
    fn isatty(fd: i32) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

#[cfg(target_os = "macos")]
const TIOCGWINSZ: u64 = 0x4008_7468;

#[cfg(target_os = "linux")]
const TIOCGWINSZ: u64 = 0x5413;

#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkMode {
    Compact,
    Full,
    Off,
}

impl ThinkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThinkMode::Compact => "compact",
            ThinkMode::Full => "full",
            ThinkMode::Off => "off",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            ThinkMode::Compact => ThinkMode::Full,
            ThinkMode::Full => ThinkMode::Off,
            ThinkMode::Off => ThinkMode::Compact,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" | "mini" | "short" => Some(ThinkMode::Compact),
            "full" | "on" | "all" => Some(ThinkMode::Full),
            "off" | "hide" | "none" => Some(ThinkMode::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Ui {
    pub color: bool,
    pub is_tty: bool,
    pub width: usize,
    pub mobile: bool,
}

impl Ui {
    pub fn detect() -> Self {
        let stdout_tty = unsafe { isatty(1) != 0 };
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let dumb = matches!(std::env::var("TERM").ok().as_deref(), Some("dumb"));
        let color = stdout_tty && !no_color && !dumb;
        let width = detect_width().unwrap_or(96).clamp(48, 200);
        Self {
            color,
            is_tty: stdout_tty,
            width,
            mobile: false,
        }
    }

    pub fn refresh_width(&mut self) {
        let min_w = if self.mobile { 24 } else { 20 };
        if let Some(w) = detect_width() {
            self.width = w.clamp(min_w, 200);
        }
    }

    pub fn current_width(&self) -> usize {
        let min_w = if self.mobile { 24 } else { 20 };
        let fallback = if self.mobile { 44 } else { self.width };
        detect_width().unwrap_or(fallback).clamp(min_w, 200)
    }

    pub fn fg(&self, rgb: (u8, u8, u8), text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        format!("\x1b[38;2;{};{};{}m{text}\x1b[0m", rgb.0, rgb.1, rgb.2)
    }

    pub fn bold_fg(&self, rgb: (u8, u8, u8), text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        format!("\x1b[1;38;2;{};{};{}m{text}\x1b[0m", rgb.0, rgb.1, rgb.2)
    }

    #[allow(dead_code)]
    pub fn dim(&self, text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        format!(
            "\x1b[3;38;2;{};{};{}m{text}\x1b[0m",
            DIM.0, DIM.1, DIM.2
        )
    }

    #[allow(dead_code)]
    pub fn rule(&self) -> String {
        let w = self.current_width().min(96);
        if self.color {
            format!(
                "\x1b[38;2;{};{};{}m{}\x1b[0m",
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(w)
            )
        } else {
            "-".repeat(w)
        }
    }

    pub fn rainbow(&self, w: usize) -> String {
        rainbow_rule(w.min(self.current_width()), self.color)
    }

    #[allow(dead_code)]
    pub fn print_prompt_bar(
        &self,
        model: &str,
        mode: &str,
        kv_pct: Option<f64>,
        git_branch: Option<&str>,
        swarm_badge: Option<&str>,
    ) {
        self.print_prompt_bar_ex(model, mode, kv_pct, git_branch, swarm_badge, false);
    }

    pub fn print_prompt_bar_ex(
        &self,
        model: &str,
        mode: &str,
        kv_pct: Option<f64>,
        git_branch: Option<&str>,
        swarm_badge: Option<&str>,
        plan_mode: bool,
    ) {
        if !self.is_tty {
            return;
        }
        if self.mobile {
            let w = self.current_width();
            let mut plain_parts = Vec::new();
            let mut styled_parts = Vec::new();
            let short_model = truncate_chars(model, w.saturating_sub(18).max(8));
            plain_parts.push(short_model.clone());
            styled_parts.push(self.fg(MUTED, &short_model));
            if plan_mode {
                plain_parts.push("PLAN".to_string());
                styled_parts.push(self.bold_fg(AMBER, "PLAN"));
            }
            plain_parts.push(mode.to_string());
            styled_parts.push(self.fg(MUTED, mode));
            if let Some(br) = git_branch {
                let s = truncate_chars(br, 10);
                styled_parts.push(self.fg(MUTED, &s));
                plain_parts.push(s);
            }
            if let Some(p) = kv_pct {
                let s = format!("{p:.0}%");
                styled_parts.push(self.fg(MUTED, &s));
                plain_parts.push(s);
            }
            if let Some(sw) = swarm_badge {
                let s = sw.replace("swarm ", "sw:");
                styled_parts.push(self.fg(MUTED, &s));
                plain_parts.push(s);
            }
            let max_line = w.saturating_sub(3).max(20);
            let plain_line = plain_parts.join("·");
            if self.color {
                let body = if plain_line.chars().count() <= max_line {
                    let sep = self.fg(MUTED, "·");
                    styled_parts.join(&sep)
                } else if plan_mode {
                    let rest = plain_parts
                        .iter()
                        .filter(|p| p.as_str() != "PLAN")
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("·");
                    let sep = self.fg(MUTED, "·");
                    let truncated = truncate_chars(&rest, max_line.saturating_sub(5));
                    format!("{}{sep}{}", self.bold_fg(AMBER, "PLAN"), self.fg(MUTED, &truncated))
                } else {
                    self.fg(MUTED, &truncate_chars(&plain_line, max_line))
                };
                println!("\n{} {body}", self.fg(TERRACOTTA, "◈"));
            } else {
                println!("\n* {}", truncate_chars(&plain_line, max_line));
            }
            let _ = io::stdout().flush();
            return;
        }
        let w = self.current_width().min(104);
        let mut plain_parts = Vec::new();
        let mut styled_parts = Vec::new();
        plain_parts.push(model.to_string());
        styled_parts.push(self.fg(MUTED, model));
        if plan_mode {
            plain_parts.push("PLAN".to_string());
            styled_parts.push(self.bold_fg(AMBER, "PLAN"));
        }
        plain_parts.push(mode.to_string());
        styled_parts.push(self.fg(MUTED, mode));
        if let Some(br) = git_branch {
            let s = format!("⎇ {br}");
            styled_parts.push(self.fg(MUTED, &s));
            plain_parts.push(s);
        }
        if let Some(p) = kv_pct {
            let s = format!("kv {p:.0}%");
            styled_parts.push(self.fg(MUTED, &s));
            plain_parts.push(s);
        }
        if let Some(sw) = swarm_badge {
            styled_parts.push(self.fg(MUTED, sw));
            plain_parts.push(sw.to_string());
        }
        let plain_right = format!(" {} ", plain_parts.join(" · "));
        let label = "─ velox ";
        let used = label.chars().count() + plain_right.chars().count() + 1;
        let fill = w.saturating_sub(used);
        if self.color {
            let sep = self.fg(MUTED, " · ");
            let styled_right = format!(" {} ", styled_parts.join(&sep));
            print!(
                "\n\x1b[38;2;{};{};{}m╭{label}\x1b[38;2;{};{};{}m{}\x1b[0m{styled_right}\n",
                TERRACOTTA.0,
                TERRACOTTA.1,
                TERRACOTTA.2,
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(fill),
            );
        } else {
            println!("\n+{label}{}{plain_right}", "-".repeat(fill));
        }
        let _ = io::stdout().flush();
    }

    pub fn print_prompt_close(&self) {
        if !self.is_tty {
            return;
        }
        if self.mobile {
            let w = self.current_width().min(28);
            if self.color {
                println!(
                    "\x1b[38;2;{};{};{}m{}\x1b[0m",
                    DIM.0,
                    DIM.1,
                    DIM.2,
                    "─".repeat(w)
                );
            } else {
                println!("{}", "-".repeat(w));
            }
            let _ = io::stdout().flush();
            return;
        }
        let w = self.current_width().min(104);
        if self.color {
            println!(
                "\x1b[38;2;{};{};{}m╰{}\x1b[0m",
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(w.saturating_sub(1))
            );
        } else {
            println!("+{}", "-".repeat(w.saturating_sub(1)));
        }
        let _ = io::stdout().flush();
    }

    pub fn read_user_input(&self) -> io::Result<Option<String>> {
        if self.is_tty {
            if self.color {
                print!(
                    "\x1b[1;38;2;{};{};{}m❯\x1b[0m ",
                    TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
                );
            } else {
                print!("> ");
            }
            io::stdout().flush()?;
        }
        let mut line = String::new();
        let n = io::stdin().lock().read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        while line.trim_end_matches(['\r', '\n']).ends_with('\\') {
            line = line.trim_end_matches(['\r', '\n']).to_string();
            line.pop();
            line.push('\n');
            if self.is_tty {
                if self.color {
                    print!("\x1b[38;2;{};{};{}m…\x1b[0m ", DIM.0, DIM.1, DIM.2);
                } else {
                    print!("... ");
                }
                io::stdout().flush()?;
            }
            let mut next = String::new();
            if io::stdin().lock().read_line(&mut next)? == 0 {
                break;
            }
            line.push_str(&next);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
    }

    pub fn format_tool_call_line(&self, name: &str, summary: &str) -> String {
        let dot = self.fg(TERRACOTTA, "●");
        let label = self.bold_fg(CREAM, name);
        let one_line = summary
            .replace("\r\n", "\n")
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ↵ ");
        if one_line.is_empty() {
            return format!("{dot} {label}");
        }
        let max_arg = self.current_width().saturating_sub(name.len() + 6).max(24);
        let arg = self.fg(MUTED, &truncate_chars(&one_line, max_arg));
        format!("{dot} {label}({arg})")
    }

    pub fn print_tool_call(&self, name: &str, summary: &str) {
        println!("\n{}", self.format_tool_call_line(name, summary));
        let _ = io::stdout().flush();
    }

    #[allow(dead_code)]
    pub fn print_tool_result(&self, preview: &str, is_error: bool) {
        self.print_tool_result_timed(preview, is_error, None);
    }

    pub fn print_tool_result_timed(&self, preview: &str, is_error: bool, elapsed_ms: Option<u64>) {
        self.print_tool_result_ex(preview, None, is_error, elapsed_ms, true);
    }

    pub fn print_tool_result_ex(
        &self,
        preview: &str,
        full_content: Option<&str>,
        is_error: bool,
        elapsed_ms: Option<u64>,
        expanded: bool,
    ) {
        let w = self.current_width();
        let accent = if is_error { CORAL } else { DIM };
        let timing_str = elapsed_ms
            .filter(|&ms| ms >= 100)
            .map(format_elapsed_ms);
        let timing_rgb = if elapsed_ms.unwrap_or(0) >= 2000 {
            AMBER
        } else {
            DIM
        };

        let display_src = if expanded {
            full_content.unwrap_or(preview)
        } else {
            preview
        };
        let lines: Vec<&str> = display_src.lines().collect();
        let full_line_count = full_content.map(|c| c.lines().count()).unwrap_or(lines.len());
        let max_lines = if expanded {
            if self.mobile { 60 } else { 120 }
        } else if self.mobile {
            4
        } else {
            6
        };
        let show = lines.len().min(max_lines);
        if show == 0 {
            let body = if let Some(t) = &timing_str {
                if self.mobile {
                    format!("{} {}", self.fg(DIM, "(ok)"), self.fg(timing_rgb, t))
                } else {
                    let pad = w.saturating_sub(10 + t.len()).max(2);
                    format!("{}{}{}", self.fg(DIM, "(ok)"), " ".repeat(pad), self.fg(timing_rgb, t))
                }
            } else {
                self.fg(DIM, "(ok)")
            };
            println!("{} {body}", self.fg(accent, if self.mobile { "⎿" } else { "  ⎿" }));
            let _ = io::stdout().flush();
            return;
        }
        let indent_pad = if self.mobile { "  " } else { "    " };
        let lead_prefix = if self.mobile { "⎿ " } else { "  ⎿ " };
        let lead_cols = lead_prefix.chars().count();
        for (i, line) in lines.iter().take(show).enumerate() {
            let prefix = if i == 0 {
                self.fg(accent, lead_prefix)
            } else {
                indent_pad.to_string()
            };
            let right_reserve = if i == 0 {
                timing_str.as_ref().map(|t| t.len() + 2).unwrap_or(0)
            } else {
                0
            };
            let margin = if self.mobile { lead_cols + 1 } else { 8 };
            let max_content = w.saturating_sub(margin + right_reserve).max(18);
            let truncated = truncate_chars(line, max_content);
            let styled = if is_error {
                self.fg(CORAL, &truncated)
            } else if truncated.starts_with("@@ ") {
                self.fg(SKY, &truncated)
            } else if truncated.starts_with("--- ") {
                self.fg(SLATE, &truncated)
            } else if truncated.starts_with('+') && !truncated.starts_with("+++") {
                self.fg(SAGE, &truncated)
            } else if truncated.starts_with('-') && !truncated.starts_with("---") {
                self.fg(CORAL, &truncated)
            } else {
                self.fg(MUTED, &truncated)
            };
            if i == 0
                && let Some(t) = &timing_str
            {
                if self.mobile {
                    println!("{prefix}{styled} {}", self.fg(timing_rgb, t));
                } else {
                    let used = 4 + truncated.chars().count();
                    let pad = w.saturating_sub(used + t.len()).max(2);
                    println!("{prefix}{styled}{}{}", " ".repeat(pad), self.fg(timing_rgb, t));
                }
            } else {
                println!("{prefix}{styled}");
            }
        }
        if expanded && lines.len() > max_lines {
            println!(
                "{indent_pad}{}",
                self.fg(DIM, &format!("… (+{} · ^o)", lines.len() - max_lines))
            );
        } else if !expanded && (lines.len() > max_lines || full_line_count > show) {
            let hidden = full_line_count.max(lines.len()).saturating_sub(show);
            let hint = if self.mobile {
                format!("… (+{hidden}L · ^o)")
            } else {
                format!("… ({hidden} more lines · ctrl+o expand)")
            };
            println!("{indent_pad}{}", self.fg(DIM, &hint));
        }
        let _ = io::stdout().flush();
    }

    pub fn print_think_block(&self, text: &str) {
        let w = self.current_width().min(100);
        let bar_w = w.saturating_sub(6).max(20);
        let lines: Vec<&str> = text.lines().collect();
        let header = format!(" 💭 thinking ({} line{}) ", lines.len(), if lines.len() == 1 { "" } else { "s" });
        let fill = bar_w.saturating_sub(header.chars().count() + 1);
        if self.color {
            println!(
                "  \x1b[38;2;{};{};{}m╭─\x1b[3;38;2;{};{};{}m{header}\x1b[0m\x1b[38;2;{};{};{}m{}\x1b[0m",
                DIM.0, DIM.1, DIM.2,
                MUTED.0, MUTED.1, MUTED.2,
                DIM.0, DIM.1, DIM.2,
                "─".repeat(fill)
            );
        } else {
            println!("  +--{header}{}", "-".repeat(fill));
        }
        for line in lines.iter().take(120) {
            if self.color {
                println!(
                    "  \x1b[38;2;{};{};{}m│ \x1b[3;38;2;{};{};{}m{line}\x1b[0m",
                    DIM.0, DIM.1, DIM.2,
                    MUTED.0, MUTED.1, MUTED.2
                );
            } else {
                println!("  | {line}");
            }
        }
        if lines.len() > 120 {
            println!("  {} {}", self.fg(DIM, "│"), self.fg(DIM, &format!("… ({} more lines)", lines.len() - 120)));
        }
        if self.color {
            println!(
                "  \x1b[38;2;{};{};{}m╰{} ctrl+t collapse\x1b[0m",
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(bar_w.saturating_sub(17))
            );
        } else {
            println!("  +{}\n", "-".repeat(bar_w));
        }
        let _ = io::stdout().flush();
    }

    pub fn print_assistant_start(&self) {
        print!("\n{} ", self.fg(TERRACOTTA, "●"));
        let _ = io::stdout().flush();
    }

    pub fn print_assistant_raw(&self, text: &str) {
        print!("{text}");
        let _ = io::stdout().flush();
    }

    pub fn print_stats_footer(&self, text: &str) {
        println!("\n{}", self.fg(DIM, &format!("  └─ {text}")));
        let _ = io::stdout().flush();
    }

    pub fn print_info(&self, msg: &str) {
        println!("{} {}", self.fg(SKY, "ℹ"), self.fg(MUTED, msg));
    }

    pub fn print_ok(&self, msg: &str) {
        println!("{} {}", self.fg(SAGE, "✓"), self.fg(CREAM, msg));
    }

    pub fn print_warn(&self, msg: &str) {
        println!("{} {}", self.fg(AMBER, "!"), self.fg(AMBER, msg));
    }

    pub fn print_error(&self, msg: &str) {
        eprintln!("{} {}", self.fg(CORAL, "✗"), self.fg(CORAL, msg));
    }

    pub fn print_swarm_report(&self, report: &SwarmReport) {
        let w = self.current_width().min(100);
        let bar_w = w.saturating_sub(4).max(24);
        let status_rgb = if report.has_errors() { AMBER } else { SAGE };
        let header = format!(
            " Swarm · {} · {}/{} ok · {:.1}s wall ",
            report.mode.as_str(),
            report.ok_count(),
            report.workers.len(),
            report.wall_ms as f64 / 1000.0
        );
        let fill = bar_w.saturating_sub(header.chars().count() + 1);
        println!();
        if self.color {
            println!(
                "  \x1b[38;2;{};{};{}m╭─\x1b[1;38;2;{};{};{}m{header}\x1b[0m\x1b[38;2;{};{};{}m{}\x1b[0m",
                DIM.0, DIM.1, DIM.2,
                status_rgb.0, status_rgb.1, status_rgb.2,
                DIM.0, DIM.1, DIM.2,
                "─".repeat(fill)
            );
        } else {
            println!("  +--{header}{}", "-".repeat(fill));
        }

        if !report.goal.is_empty() {
            println!(
                "  {} {} {}",
                self.fg(DIM, "│"),
                self.fg(DIM, "goal"),
                self.fg(CREAM, &truncate_chars(&report.goal, bar_w.saturating_sub(8)))
            );
        }

        if !report.board.is_empty() {
            println!(
                "  {} {}",
                self.fg(DIM, "│"),
                self.bold_fg(AMBER, &format!("◆ Shared Board ({})", report.board.len()))
            );
            for m in &report.board {
                println!(
                    "  {}   {} {}",
                    self.fg(DIM, "│"),
                    self.bold_fg(TERRACOTTA, &format!("{}:", m.author)),
                    self.fg(MUTED, &truncate_chars(&m.text, bar_w.saturating_sub(m.author.len() + 8)))
                );
            }
        }

        const PALETTE: [(u8, u8, u8); 5] = [TERRACOTTA, SKY, SAGE, AMBER, CORAL];
        for (idx, worker) in report.workers.iter().enumerate() {
            let accent = PALETTE[idx % PALETTE.len()];
            let (icon, icon_rgb) = if worker.cancelled {
                ("!", AMBER)
            } else if worker.ok {
                ("✓", SAGE)
            } else {
                ("✗", CORAL)
            };
            let access = if worker.read_only { "ro" } else { "rw" };
            let meta = format!(
                "{} [{access}] · {} step{} · {:.1}s · {} tok",
                worker.role,
                worker.steps,
                if worker.steps == 1 { "" } else { "s" },
                worker.elapsed_ms as f64 / 1000.0,
                worker.tokens
            );
            println!(
                "  {} {}",
                self.fg(DIM, "├─"),
                self.fg(DIM, &"─".repeat(bar_w.saturating_sub(2)))
            );
            println!(
                "  {} {} {}  {}",
                self.fg(DIM, "│"),
                self.fg(icon_rgb, icon),
                self.bold_fg(accent, &worker.name),
                self.fg(DIM, &meta)
            );
            let rendered = render_markdown_block(worker.output.trim(), self.color, w.saturating_sub(6), "  ");
            for line in rendered.lines() {
                println!("  {} {line}", self.fg(DIM, "│"));
            }
        }

        if self.color {
            println!(
                "  \x1b[38;2;{};{};{}m╰{}\x1b[0m\n",
                DIM.0,
                DIM.1,
                DIM.2,
                "─".repeat(bar_w + 1)
            );
        } else {
            println!("  +{}\n", "-".repeat(bar_w + 1));
        }
        let _ = io::stdout().flush();
    }

    pub fn confirm_tool(&self, tool_name: &str, detail: &str, preview: Option<&str>) -> PermissionReply {
        if !self.is_tty {
            return PermissionReply::Deny;
        }
        let w = self.current_width();
        let detail_one_line = detail
            .replace("\r\n", "\n")
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ↵ ");
        println!(
            "{}{} {}",
            if self.mobile { "" } else { "  " },
            self.fg(AMBER, "? "),
            self.bold_fg(
                CREAM,
                &truncate_chars(
                    &format!("{tool_name}: {detail_one_line}"),
                    w.saturating_sub(6).max(22)
                )
            )
        );
        if let Some(diff) = preview {
            let max_prev = if self.mobile { 8 } else { 12 };
            let prev_prefix = if self.mobile { "" } else { "  " };
            for line in diff.lines().take(max_prev) {
                let t = truncate_chars(line, w.saturating_sub(if self.mobile { 4 } else { 8 }).max(20));
                let styled = if t.starts_with("@@ ") {
                    self.fg(SKY, &t)
                } else if t.starts_with("--- ") {
                    self.fg(SLATE, &t)
                } else if t.starts_with('+') && !t.starts_with("+++") {
                    self.fg(SAGE, &t)
                } else if t.starts_with('-') && !t.starts_with("---") {
                    self.fg(CORAL, &t)
                } else {
                    self.fg(DIM, &t)
                };
                println!("{prev_prefix}{} {styled}", self.fg(DIM, "│"));
            }
        }
        let prompt_str = if self.mobile {
            "[y] yes [n] no [a] all [Y] yolo"
        } else {
            "[y] allow  [n] deny  [a] always  [Y] yolo  [Esc] cancel"
        };
        print!(
            "{}{} ",
            if self.mobile { "" } else { "    " },
            self.fg(TERRACOTTA, prompt_str)
        );
        let _ = io::stdout().flush();

        // Raw single-keypress prompt with graceful line-mode fallback.
        let reply = if let Ok(_guard) = RawModeGuard::enter() {
            match read_confirm_key() {
                Ok(Some(ConfirmKey::Char('y'))) | Ok(Some(ConfirmKey::Enter)) => {
                    PermissionReply::AllowOnce
                }
                Ok(Some(ConfirmKey::Char('a'))) | Ok(Some(ConfirmKey::Char('A'))) => {
                    PermissionReply::AlwaysAllowTool
                }
                Ok(Some(ConfirmKey::Char('Y'))) => PermissionReply::SwitchYolo,
                Ok(Some(ConfirmKey::Char('n')))
                | Ok(Some(ConfirmKey::Char('N')))
                | Ok(Some(ConfirmKey::Esc))
                | Ok(Some(ConfirmKey::CtrlC))
                | Ok(Some(ConfirmKey::CtrlD)) => PermissionReply::Deny,
                _ => PermissionReply::Deny,
            }
        } else {
            let mut line = String::new();
            let n = match io::stdin().lock().read_line(&mut line) {
                Ok(n) => n,
                Err(_) => return PermissionReply::Deny,
            };
            if n == 0 {
                return PermissionReply::Deny;
            }
            match line.trim() {
                "y" | "yes" | "" => PermissionReply::AllowOnce,
                "a" | "always" => PermissionReply::AlwaysAllowTool,
                "Y" | "yolo" => PermissionReply::SwitchYolo,
                _ => PermissionReply::Deny,
            }
        };

        let verdict = match reply {
            PermissionReply::AllowOnce => self.fg(SAGE, " → allowed"),
            PermissionReply::AlwaysAllowTool => self.fg(SAGE, " → always allow"),
            PermissionReply::SwitchYolo => self.fg(AMBER, " → yolo mode"),
            PermissionReply::Deny => self.fg(CORAL, " → denied"),
        };
        println!("{verdict}");
        let _ = io::stdout().flush();
        reply
    }

    pub fn ask_user_prompt(&self, question: &str, options: &[String]) -> Option<String> {
        if !self.is_tty {
            return None;
        }
        let w = self.current_width();
        let bar_w = if self.mobile {
            w.saturating_sub(2).max(20)
        } else {
            w.min(100).saturating_sub(4).max(24)
        };
        let border = if self.mobile { "" } else { "  " };
        let lead = if self.mobile {
            String::new()
        } else {
            format!("  {} ", self.fg(SLATE, "│"))
        };

        println!();
        if self.mobile {
            println!("{} {}", self.fg(TERRACOTTA, "?"), self.bold_fg(CREAM, "clarify"));
        } else {
            let header = " ? clarify ";
            let fill = bar_w.saturating_sub(header.chars().count() + 1);
            if self.color {
                println!(
                    "{border}\x1b[38;2;{};{};{}m╭─\x1b[1;38;2;{};{};{}m{header}\x1b[0m\x1b[38;2;{};{};{}m{}\x1b[0m",
                    SLATE.0, SLATE.1, SLATE.2,
                    TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
                    SLATE.0, SLATE.1, SLATE.2,
                    "─".repeat(fill)
                );
            } else {
                println!("{border}+--{header}{}", "-".repeat(fill));
            }
        }

        let q_budget = if self.mobile {
            w.saturating_sub(2).max(18)
        } else {
            bar_w.saturating_sub(4).max(20)
        };
        for line in wrap_text(question.trim(), q_budget) {
            println!("{lead}{}", self.bold_fg(CREAM, &line));
        }

        if !options.is_empty() {
            if !self.mobile {
                println!("{lead}");
            }
            for (i, opt) in options.iter().enumerate() {
                let num = format!("[{}]", i + 1);
                let opt_budget = q_budget.saturating_sub(num.len() + 2).max(14);
                let opt_text = truncate_chars(opt.trim(), opt_budget);
                println!("{lead}{} {}", self.bold_fg(TERRACOTTA, &num), self.fg(CREAM, &opt_text));
            }
            let footer_hint = if self.mobile {
                "[0] custom [Esc] cancel"
            } else {
                "[0] custom answer  [Esc] cancel"
            };
            if self.mobile {
                print!("{} ", self.fg(DIM, footer_hint));
            } else {
                println!("{lead}{}", self.fg(DIM, footer_hint));
                if self.color {
                    println!(
                        "{border}\x1b[38;2;{};{};{}m╰{}\x1b[0m",
                        SLATE.0,
                        SLATE.1,
                        SLATE.2,
                        "─".repeat(bar_w + 1)
                    );
                } else {
                    println!("{border}+{}", "-".repeat(bar_w + 1));
                }
                print!("{border}{} ", self.bold_fg(TERRACOTTA, "›"));
            }
            let _ = io::stdout().flush();

            enum Choice {
                Picked(String),
                Custom,
                Cancel,
            }

            let (choice, inline_echo) = if let Ok(guard) = RawModeGuard::enter() {
                let max_digit = options.len().min(9);
                let picked = loop {
                    match read_confirm_key() {
                        Ok(Some(ConfirmKey::Char('0'))) => break Choice::Custom,
                        Ok(Some(ConfirmKey::Char(c))) if ('1'..='9').contains(&c) => {
                            let idx = (c as usize) - ('1' as usize);
                            if idx < max_digit {
                                break Choice::Picked(options[idx].clone());
                            }
                        }
                        Ok(Some(ConfirmKey::Esc))
                        | Ok(Some(ConfirmKey::CtrlC))
                        | Ok(Some(ConfirmKey::CtrlD))
                        | Ok(None)
                        | Err(_) => break Choice::Cancel,
                        _ => {}
                    }
                };
                drop(guard);
                (picked, true)
            } else {
                let mut line = String::new();
                let picked = if io::stdin().lock().read_line(&mut line).ok().unwrap_or(0) == 0 {
                    Choice::Cancel
                } else {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        Choice::Cancel
                    } else if trimmed == "0" {
                        Choice::Custom
                    } else if let Ok(n) = trimmed.parse::<usize>()
                        && n >= 1
                        && n <= options.len()
                    {
                        Choice::Picked(options[n - 1].clone())
                    } else {
                        Choice::Picked(trimmed.to_string())
                    }
                };
                (picked, false)
            };

            let answer = match choice {
                Choice::Picked(chosen) => {
                    let shown = truncate_chars(&chosen, w.saturating_sub(12).max(20));
                    if inline_echo {
                        println!("{} {}", self.fg(SAGE, "→"), self.fg(CREAM, &shown));
                    } else {
                        println!("{border}{} {}", self.fg(SAGE, "→"), self.fg(CREAM, &shown));
                    }
                    Some(chosen)
                }
                Choice::Custom => {
                    if inline_echo {
                        println!("{}", self.fg(MUTED, "custom"));
                    }
                    let custom = self.read_clarify_line(border);
                    if let Some(ref ans) = custom {
                        let shown = truncate_chars(ans, w.saturating_sub(12).max(20));
                        println!("{border}{} {}", self.fg(SAGE, "→"), self.fg(CREAM, &shown));
                    } else {
                        println!("{border}{}", self.fg(DIM, "→ cancelled"));
                    }
                    custom
                }
                Choice::Cancel => {
                    if inline_echo {
                        println!("{}", self.fg(DIM, "→ cancelled"));
                    } else {
                        println!("{border}{}", self.fg(DIM, "→ cancelled"));
                    }
                    None
                }
            };
            let _ = io::stdout().flush();
            answer
        } else {
            if !self.mobile {
                println!("{lead}{}", self.fg(DIM, "type answer (empty or Ctrl+D to cancel)"));
                if self.color {
                    println!(
                        "{border}\x1b[38;2;{};{};{}m╰{}\x1b[0m",
                        SLATE.0,
                        SLATE.1,
                        SLATE.2,
                        "─".repeat(bar_w + 1)
                    );
                } else {
                    println!("{border}+{}", "-".repeat(bar_w + 1));
                }
            } else {
                println!("{}", self.fg(DIM, "(empty to cancel)"));
            }
            let answer = self.read_clarify_line(border);
            if let Some(ref ans) = answer {
                let shown = truncate_chars(ans, w.saturating_sub(12).max(20));
                println!("{border}{} {}", self.fg(SAGE, "→"), self.fg(CREAM, &shown));
            } else {
                println!("{border}{}", self.fg(DIM, "→ cancelled"));
            }
            let _ = io::stdout().flush();
            answer
        }
    }

    fn read_clarify_line(&self, border: &str) -> Option<String> {
        print!("{border}{} ", self.bold_fg(TERRACOTTA, "›"));
        let _ = io::stdout().flush();
        let mut line = String::new();
        let n = io::stdin().lock().read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionReply {
    AllowOnce,
    AlwaysAllowTool,
    SwitchYolo,
    Deny,
}

// ============================================================================
// Thinking / prefill spinner (TTFT feedback)
// ============================================================================

pub struct Spinner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Spinner {
    pub fn start(ui: &Ui, label: &str) -> Self {
        if !ui.is_tty {
            return Self {
                stop: Arc::new(AtomicBool::new(true)),
                handle: None,
            };
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let color = ui.color;
        let lbl = label.to_string();
        let handle = thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let start = Instant::now();
            let mut idx = 0usize;
            while !stop_t.load(Ordering::Relaxed) {
                let secs = start.elapsed().as_secs_f32();
                let frame = FRAMES[idx % FRAMES.len()];
                idx += 1;
                if color {
                    print!(
                        "\r\x1b[2K  \x1b[38;2;{};{};{}m{frame}\x1b[0m \x1b[38;2;{};{};{}m{lbl} · {secs:.1}s\x1b[0m",
                        TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
                        DIM.0, DIM.1, DIM.2
                    );
                } else {
                    print!("\r{lbl} · {secs:.1}s");
                }
                let _ = io::stdout().flush();
                thread::sleep(Duration::from_millis(80));
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Collapsible <think> display
// ============================================================================

pub struct ThinkDisplay {
    mode: ThinkMode,
    color: bool,
    mobile: bool,
    width: usize,
    started: Option<Instant>,
    lines: usize,
    current_line: String,
    last_snippet: String,
    full_text: String,
}

impl ThinkDisplay {
    pub fn new(mode: ThinkMode, ui: &Ui) -> Self {
        Self {
            mode,
            color: ui.color,
            mobile: ui.mobile,
            width: ui.current_width(),
            started: None,
            lines: 0,
            current_line: String::new(),
            last_snippet: String::new(),
            full_text: String::new(),
        }
    }

    pub fn set_mode(&mut self, next: ThinkMode, active: bool) {
        if self.mode == next {
            return;
        }
        let prev = self.mode;
        self.mode = next;
        if !active {
            return;
        }
        match (prev, next) {
            (ThinkMode::Compact | ThinkMode::Off, ThinkMode::Full) => {
                if self.color {
                    print!(
                        "\r\x1b[2K\x1b[3;38;2;{};{};{}m  💭 Thinking… \x1b[0m",
                        DIM.0, DIM.1, DIM.2
                    );
                    if !self.full_text.is_empty() {
                        print!(
                            "\x1b[3;38;2;{};{};{}m{}\x1b[0m",
                            DIM.0, DIM.1, DIM.2, self.full_text
                        );
                    }
                } else {
                    print!("\r  Thinking... {}", self.full_text);
                }
                let _ = io::stdout().flush();
            }
            (ThinkMode::Full, ThinkMode::Compact) => {
                println!();
                self.render_compact_line();
            }
            (_, ThinkMode::Off) => {
                if prev == ThinkMode::Compact {
                    print!("\r\x1b[2K");
                } else {
                    println!();
                }
                let _ = io::stdout().flush();
            }
            _ => {}
        }
    }

    pub fn start(&mut self) {
        self.started = Some(Instant::now());
        self.lines = 1;
        self.current_line.clear();
        self.last_snippet.clear();
        self.full_text.clear();
        match self.mode {
            ThinkMode::Full => {
                if self.color {
                    print!(
                        "\x1b[3;38;2;{};{};{}m  💭 Thinking… \x1b[0m",
                        DIM.0, DIM.1, DIM.2
                    );
                } else {
                    print!("  Thinking... ");
                }
                let _ = io::stdout().flush();
            }
            ThinkMode::Compact => {
                self.render_compact_line();
            }
            ThinkMode::Off => {}
        }
    }

    pub fn delta(&mut self, text: &str) {
        self.full_text.push_str(text);
        for ch in text.chars() {
            if ch == '\n' {
                let t = self.current_line.trim();
                if !t.is_empty() {
                    self.last_snippet = t.to_string();
                }
                self.current_line.clear();
                self.lines += 1;
            } else {
                self.current_line.push(ch);
            }
        }
        match self.mode {
            ThinkMode::Full => {
                if self.color {
                    print!(
                        "\x1b[3;38;2;{};{};{}m{text}\x1b[0m",
                        DIM.0, DIM.1, DIM.2
                    );
                } else {
                    print!("{text}");
                }
                let _ = io::stdout().flush();
            }
            ThinkMode::Compact => {
                self.render_compact_line();
            }
            ThinkMode::Off => {}
        }
    }

    pub fn end(&mut self) {
        let elapsed = self
            .started
            .take()
            .map(|s| s.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        match self.mode {
            ThinkMode::Full => {
                println!();
                let _ = io::stdout().flush();
            }
            ThinkMode::Compact => {
                let line_word = if self.lines == 1 { "line" } else { "lines" };
                let msg = if self.mobile {
                    format!("💭 {}L · {elapsed:.1}s (^t)", self.lines)
                } else {
                    format!(
                        "  💭 thought ({} {line_word} · {elapsed:.1}s · ctrl+t expand)",
                        self.lines
                    )
                };
                if self.color {
                    println!(
                        "\r\x1b[2K\x1b[3;38;2;{};{};{}m{msg}\x1b[0m",
                        DIM.0, DIM.1, DIM.2
                    );
                } else {
                    println!("\r{msg}");
                }
                let _ = io::stdout().flush();
            }
            ThinkMode::Off => {}
        }
    }

    fn render_compact_line(&self) {
        let snippet_src = if !self.current_line.trim().is_empty() {
            self.current_line.trim()
        } else {
            self.last_snippet.as_str()
        };
        let elapsed = self
            .started
            .map(|s| s.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        let msg = if self.mobile {
            let prefix = format!("💭 {}L {elapsed:.1}s", self.lines);
            let budget = self.width.saturating_sub(prefix.chars().count() + 5).max(8);
            if snippet_src.is_empty() || self.width < 34 {
                prefix
            } else {
                format!("{prefix} \"{}\"", truncate_chars(snippet_src, budget))
            }
        } else {
            let budget = self.width.saturating_sub(36).max(16);
            let preview = if snippet_src.is_empty() {
                String::new()
            } else {
                format!(" · \"{}\"", truncate_chars(snippet_src, budget))
            };
            let line_word = if self.lines == 1 { "line" } else { "lines" };
            format!("  💭 thinking · {} {line_word} · {elapsed:.1}s{preview}", self.lines)
        };
        if self.color {
            print!(
                "\r\x1b[2K\x1b[3;38;2;{};{};{}m{msg}\x1b[0m",
                DIM.0, DIM.1, DIM.2
            );
        } else {
            print!("\r{msg}");
        }
        let _ = io::stdout().flush();
    }
}

// ============================================================================
// Live in-place Swarm status board
// ============================================================================

struct WorkerRow {
    idx: usize,
    name: String,
    role: String,
    read_only: bool,
    started_at: Instant,
    action: String,
    finished: Option<(bool, bool, usize, u64, u64, String)>, // (ok, cancelled, steps, elapsed_ms, tokens, summary)
}

pub struct SwarmLiveBoard<'a> {
    ui: &'a Ui,
    live_mode: bool,
    workers: Vec<WorkerRow>,
    drawn_rows: usize,
    board_count: usize,
    last_board_note: String,
    first_linear: bool,
}

impl<'a> SwarmLiveBoard<'a> {
    pub fn new(ui: &'a Ui, detail: &str, serialized_native: bool) -> Self {
        let mode_hint = if serialized_native {
            " · shared Metal engine"
        } else {
            " · parallel HTTP"
        };
        println!(
            "  {} {}{}",
            ui.fg(DIM, "⎿"),
            ui.bold_fg(CREAM, detail),
            ui.fg(DIM, mode_hint)
        );
        let _ = io::stdout().flush();
        Self {
            ui,
            live_mode: ui.is_tty && ui.color,
            workers: Vec::new(),
            drawn_rows: 0,
            board_count: 0,
            last_board_note: String::new(),
            first_linear: true,
        }
    }

    pub fn on_event(&mut self, ev: &SwarmEvent) {
        if !self.live_mode {
            self.print_linear(ev);
            return;
        }
        match ev {
            SwarmEvent::WorkerStarted {
                idx,
                name,
                role,
                read_only,
            } => {
                if let Some(w) = self.workers.iter_mut().find(|w| w.idx == *idx) {
                    w.name = name.clone();
                    w.role = role.clone();
                    w.read_only = *read_only;
                    w.started_at = Instant::now();
                } else {
                    self.workers.push(WorkerRow {
                        idx: *idx,
                        name: name.clone(),
                        role: role.clone(),
                        read_only: *read_only,
                        started_at: Instant::now(),
                        action: format!("{role}…"),
                        finished: None,
                    });
                }
            }
            SwarmEvent::WorkerTool {
                idx,
                tool,
                summary,
                ..
            } => {
                if let Some(w) = self.workers.iter_mut().find(|w| w.idx == *idx) {
                    w.action = format!("{tool}({})", truncate_chars(summary, 44));
                }
            }
            SwarmEvent::BoardPost { name, text, .. } => {
                self.board_count += 1;
                self.last_board_note = format!("{name}: {}", truncate_chars(text, 56));
            }
            SwarmEvent::WorkerFinished {
                idx,
                ok,
                cancelled,
                steps,
                elapsed_ms,
                tokens,
                summary,
                ..
            } => {
                if let Some(w) = self.workers.iter_mut().find(|w| w.idx == *idx) {
                    w.finished = Some((*ok, *cancelled, *steps, *elapsed_ms, *tokens, summary.clone()));
                }
            }
        }
        self.redraw_board();
    }

    pub fn finish(&mut self, ok: usize, total: usize, wall_ms: u64) {
        if self.live_mode {
            self.redraw_board();
        }
        let rgb = if ok == total { SAGE } else { AMBER };
        println!(
            "  {} {}",
            self.ui.fg(DIM, "└─"),
            self.ui.fg(
                rgb,
                &format!(
                    "swarm complete · {ok}/{total} ok · {:.1}s wall",
                    wall_ms as f64 / 1000.0
                )
            )
        );
        let _ = io::stdout().flush();
    }

    fn redraw_board(&mut self) {
        const PALETTE: [(u8, u8, u8); 5] = [TERRACOTTA, SKY, SAGE, AMBER, CORAL];
        let w = self.ui.current_width().min(100);
        if self.drawn_rows > 0 {
            print!("\x1b[{}A", self.drawn_rows);
        }
        let mut rows = 0usize;
        for worker in &self.workers {
            let accent = PALETTE[worker.idx % PALETTE.len()];
            let line = if self.ui.mobile {
                let short_name = truncate_chars(&worker.name, 8);
                if let Some((ok, cancelled, steps, elapsed_ms, _tokens, _summary)) = &worker.finished {
                    let (icon, icon_rgb) = if *cancelled {
                        ("!", AMBER)
                    } else if *ok {
                        ("✓", SAGE)
                    } else {
                        ("✗", CORAL)
                    };
                    let time = format!("{:.1}s", *elapsed_ms as f64 / 1000.0);
                    let mid = format!("{steps}s {time}");
                    format!(
                        "{} {} {}",
                        self.ui.fg(icon_rgb, icon),
                        self.ui.bold_fg(accent, &short_name),
                        self.ui.fg(DIM, &mid)
                    )
                } else {
                    let time = format!("{:.1}s", worker.started_at.elapsed().as_secs_f32());
                    let budget = w
                        .saturating_sub(short_name.chars().count() + time.chars().count() + 5)
                        .max(8);
                    let mid = truncate_chars(&worker.action, budget);
                    format!(
                        "{} {} {} {}",
                        self.ui.fg(accent, "◉"),
                        self.ui.bold_fg(accent, &short_name),
                        self.ui.fg(MUTED, &mid),
                        self.ui.fg(DIM, &time)
                    )
                }
            } else {
                let name_pad = format!("{:<12}", truncate_chars(&worker.name, 12));
                if let Some((ok, cancelled, steps, elapsed_ms, tokens, summary)) = &worker.finished {
                    let (icon, icon_rgb) = if *cancelled {
                        ("!", AMBER)
                    } else if *ok {
                        ("✓", SAGE)
                    } else {
                        ("✗", CORAL)
                    };
                    let time = format!("{:.1}s", *elapsed_ms as f64 / 1000.0);
                    let mid = if *ok {
                        format!("{steps} step{} · {tokens} tok", if *steps == 1 { "" } else { "s" })
                    } else {
                        truncate_chars(summary, w.saturating_sub(32).max(20))
                    };
                    let pad = w.saturating_sub(22 + mid.chars().count() + time.len()).max(2);
                    format!(
                        "  {} {} {} {}{}{}",
                        self.ui.fg(DIM, "│"),
                        self.ui.fg(icon_rgb, icon),
                        self.ui.bold_fg(accent, &name_pad),
                        self.ui.fg(if *ok { DIM } else { icon_rgb }, &mid),
                        " ".repeat(pad),
                        self.ui.fg(DIM, &time)
                    )
                } else {
                    let time = format!("{:.1}s", worker.started_at.elapsed().as_secs_f32());
                    let mid = truncate_chars(&worker.action, w.saturating_sub(30).max(20));
                    let pad = w.saturating_sub(22 + mid.chars().count() + time.len()).max(2);
                    format!(
                        "  {} {} {} {}{}{}",
                        self.ui.fg(DIM, "│"),
                        self.ui.fg(accent, "◉"),
                        self.ui.bold_fg(accent, &name_pad),
                        self.ui.fg(MUTED, &mid),
                        " ".repeat(pad),
                        self.ui.fg(DIM, &time)
                    )
                }
            };
            println!("\r\x1b[2K{line}");
            rows += 1;
        }
        if self.board_count > 0 {
            let max_note = if self.ui.mobile {
                w.saturating_sub(11).max(12)
            } else {
                w.saturating_sub(18).max(20)
            };
            let note = truncate_chars(&self.last_board_note, max_note);
            if self.ui.mobile {
                println!(
                    "\r\x1b[2K{} {}",
                    self.ui.fg(AMBER, &format!("◆{}:", self.board_count)),
                    self.ui.fg(CREAM, &note)
                );
            } else {
                println!(
                    "\r\x1b[2K  {} {} {}",
                    self.ui.fg(DIM, "│"),
                    self.ui.fg(AMBER, &format!("◆ board ({}):", self.board_count)),
                    self.ui.fg(CREAM, &note)
                );
            }
            rows += 1;
        }
        self.drawn_rows = rows;
        let _ = io::stdout().flush();
    }

    fn print_linear(&mut self, ev: &SwarmEvent) {
        const PALETTE: [(u8, u8, u8); 5] = [TERRACOTTA, SKY, SAGE, AMBER, CORAL];
        let color_for = |idx: usize| PALETTE[idx % PALETTE.len()];

        match ev {
            SwarmEvent::WorkerStarted {
                idx,
                name,
                role,
                read_only,
            } => {
                let branch = if self.first_linear { "┌─" } else { "├─" };
                self.first_linear = false;
                let access = if *read_only { "read-only" } else { "workspace" };
                println!(
                    "  {} {} {} {}",
                    self.ui.fg(DIM, branch),
                    self.ui.fg(color_for(*idx), "◉"),
                    self.ui.bold_fg(color_for(*idx), name),
                    self.ui.fg(DIM, &format!("{role} [{access}]"))
                );
            }
            SwarmEvent::WorkerTool {
                idx,
                name,
                tool,
                summary,
            } => {
                let msg = format!("{tool}({})", truncate_chars(summary, 52));
                println!(
                    "  {}  {} {} {}",
                    self.ui.fg(DIM, "│"),
                    self.ui.fg(DIM, "▸"),
                    self.ui.fg(color_for(*idx), name),
                    self.ui.fg(MUTED, &msg)
                );
            }
            SwarmEvent::BoardPost { idx, name, text } => {
                println!(
                    "  {}  {} {} {}",
                    self.ui.fg(DIM, "│"),
                    self.ui.fg(AMBER, "◆"),
                    self.ui.fg(color_for(*idx), name),
                    self.ui.fg(CREAM, &format!("board: {}", truncate_chars(text, 64)))
                );
            }
            SwarmEvent::WorkerFinished {
                idx,
                name,
                ok,
                cancelled,
                steps,
                elapsed_ms,
                tokens,
                summary,
            } => {
                let (icon, icon_rgb) = if *cancelled {
                    ("!", AMBER)
                } else if *ok {
                    ("✓", SAGE)
                } else {
                    ("✗", CORAL)
                };
                let meta = format!(
                    "{steps} step{} · {:.1}s · {tokens} tok",
                    if *steps == 1 { "" } else { "s" },
                    *elapsed_ms as f64 / 1000.0
                );
                let tail = if *ok {
                    String::new()
                } else {
                    format!(" — {}", truncate_chars(summary, 54))
                };
                println!(
                    "  {}  {} {} {}{}",
                    self.ui.fg(DIM, "│"),
                    self.ui.fg(icon_rgb, icon),
                    self.ui.bold_fg(color_for(*idx), name),
                    self.ui.fg(DIM, &meta),
                    self.ui.fg(icon_rgb, &tail)
                );
            }
        }
        let _ = io::stdout().flush();
    }
}

fn read_small_text(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// Fast zero-subprocess git branch detection reading `.git/HEAD` up parent directories.
pub fn detect_git_branch(cwd: &Path) -> Option<String> {
    let mut dir = cwd;
    for _ in 0..64 {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            dot_git.join("HEAD")
        } else if dot_git.is_file() {
            let content = read_small_text(&dot_git, 4096)?;
            let gitdir = content.trim().strip_prefix("gitdir:")?.trim();
            let p = Path::new(gitdir);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                dir.join(p)
            };
            resolved.join("HEAD")
        } else {
            dir = dir.parent()?;
            continue;
        };
        let head = read_small_text(&head_path, 4096)?;
        let trimmed = head.trim();
        if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
            return Some(branch.to_string());
        }
        if trimmed.len() >= 7
            && trimmed.is_char_boundary(7)
            && trimmed[..7].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(trimmed[..7].to_string());
        }
        return None;
    }
    None
}

fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn detect_width() -> Option<usize> {
    let mut ws = WinSize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { ioctl(1, TIOCGWINSZ, &mut ws as *mut WinSize) };
    if rc == 0 && ws.ws_col > 0 {
        Some(ws.ws_col as usize)
    } else {
        None
    }
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let w = max_width.max(8);
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        if raw_line.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_len = 0usize;
        for word in raw_line.split_whitespace() {
            let word_len = word.chars().count();
            if cur.is_empty() {
                if word_len <= w {
                    cur.push_str(word);
                    cur_len = word_len;
                } else {
                    let chars: Vec<char> = word.chars().collect();
                    for chunk in chars.chunks(w) {
                        lines.push(chunk.iter().collect());
                    }
                }
            } else if cur_len + 1 + word_len <= w {
                cur.push(' ');
                cur.push_str(word);
                cur_len += 1 + word_len;
            } else {
                lines.push(std::mem::take(&mut cur));
                cur_len = 0;
                if word_len <= w {
                    cur.push_str(word);
                    cur_len = word_len;
                } else {
                    let chars: Vec<char> = word.chars().collect();
                    for chunk in chars.chunks(w) {
                        lines.push(chunk.iter().collect());
                    }
                }
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_handles_zero_and_utf8() {
        assert_eq!(truncate_chars("hello", 0), "");
        assert_eq!(truncate_chars("hello", 1), "…");
        assert_eq!(truncate_chars("héllo◈world", 6), "héllo…");
        assert_eq!(truncate_chars("ok", 5), "ok");
    }

    #[test]
    fn wrap_text_handles_zero_width_and_long_utf8_words() {
        let lines = wrap_text("éééééééééééé", 0);
        assert!(lines.len() >= 2);
        assert_eq!(lines.concat(), "éééééééééééé");
    }

    #[test]
    fn detect_git_branch_handles_corrupt_non_ascii_head_and_valid_refs() {
        let dir = std::env::temp_dir().join(format!("velox_ui_git_head_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();

        fs::write(dir.join(".git/HEAD"), "ééééééé\n").unwrap();
        assert_eq!(detect_git_branch(&dir), None);

        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feat/hardening\n").unwrap();
        assert_eq!(detect_git_branch(&dir).as_deref(), Some("feat/hardening"));

        fs::write(
            dir.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(detect_git_branch(&dir).as_deref(), Some("0123456"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_tool_call_line_handles_empty_multiline_and_utf8() {
        let ui = Ui {
            color: false,
            is_tty: false,
            width: 40,
            mobile: false,
        };
        assert_eq!(ui.format_tool_call_line("board_read", "  \n  "), "● board_read");
        let multi = ui.format_tool_call_line("bash", "echo one\necho two\n");
        assert!(!multi.contains('\n'));
        assert!(multi.contains("echo one ↵ echo two"));
        let long_utf8 = ui.format_tool_call_line("read_file", &"é".repeat(100));
        assert!(long_utf8.contains('…'));
    }
}
