//! Raw-mode line editor with bracketed paste, multi-line wrapping, Ctrl+R history search,
//! persistent `~/.velox/history`, and live slash-command & argument autocomplete dropdown.

use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use crate::art::{CREAM, DIM, MUTED, SELECT_BG, TERRACOTTA};
use crate::tools::atomic_write;
use crate::ui::Ui;

const MAX_DROPDOWN_ROWS: usize = 8;
const MAX_HISTORY_ENTRIES: usize = 500;
const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
const MAX_PASTE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct SlashCmd {
    pub cmd: &'static str,
    pub usage: &'static str,
    pub arg_hint: &'static str,
    pub desc: &'static str,
    pub takes_arg: bool,
}

/// Single source of truth for `/help`, ghost-text hints, and interactive autocomplete.
pub const SLASH_COMMANDS: &[SlashCmd] = &[
    SlashCmd { cmd: "/help", usage: "/help", arg_hint: "", desc: "Show this command list", takes_arg: false },
    SlashCmd { cmd: "/reset", usage: "/reset", arg_hint: "", desc: "Clear conversation history and reset GPU KV cache", takes_arg: false },
    SlashCmd { cmd: "/compact", usage: "/compact", arg_hint: "", desc: "Compact older tool outputs to free context", takes_arg: false },
    SlashCmd { cmd: "/stats", usage: "/stats", arg_hint: "", desc: "Show KV cache, prefix-reuse hit rate, and memory", takes_arg: false },
    SlashCmd { cmd: "/context", usage: "/context", arg_hint: "", desc: "Show context token budget breakdown & auto-compact %", takes_arg: false },
    SlashCmd { cmd: "/config", usage: "/config [init]", arg_hint: "[init]", desc: "Show active config or write starter .velox/config.json", takes_arg: false },
    SlashCmd { cmd: "/init", usage: "/init", arg_hint: "", desc: "Generate a starter VELOX.md project instruction file", takes_arg: false },
    SlashCmd { cmd: "/retry", usage: "/retry", arg_hint: "", desc: "Pop and re-run the last user turn", takes_arg: false },
    SlashCmd { cmd: "/diff", usage: "/diff", arg_hint: "[full]", desc: "Show git diff --stat (or full diff)", takes_arg: false },
    SlashCmd { cmd: "/undo", usage: "/undo [n|list]", arg_hint: "[n|list]", desc: "Revert last edit(s) or list session undo stack", takes_arg: false },
    SlashCmd { cmd: "/copy", usage: "/copy", arg_hint: "", desc: "Copy the last assistant message to clipboard (pbcopy)", takes_arg: false },
    SlashCmd { cmd: "/models", usage: "/models", arg_hint: "", desc: "List installed local metal-lm models", takes_arg: false },
    SlashCmd { cmd: "/model", usage: "/model <name>", arg_hint: "<name>", desc: "Switch to another local metal-lm model", takes_arg: true },
    SlashCmd { cmd: "/skills", usage: "/skills", arg_hint: "", desc: "List discovered SKILL.md skills", takes_arg: false },
    SlashCmd { cmd: "/skill", usage: "/skill <name>", arg_hint: "<name>", desc: "Activate a skill into the conversation", takes_arg: true },
    SlashCmd { cmd: "/tools", usage: "/tools", arg_hint: "", desc: "List built-in agent tools", takes_arg: false },
    SlashCmd { cmd: "/todos", usage: "/todos", arg_hint: "", desc: "Show the active task checklist", takes_arg: false },
    SlashCmd { cmd: "/plan", usage: "/plan [on|off|approve]", arg_hint: "[on|off|approve]", desc: "Toggle read-only plan mode or approve edits", takes_arg: false },
    SlashCmd { cmd: "/profile", usage: "/profile [p]", arg_hint: "<minimal|coding|full>", desc: "Switch active tool schema profile", takes_arg: true },
    SlashCmd { cmd: "/tasks", usage: "/tasks", arg_hint: "", desc: "List running/recent background tasks", takes_arg: false },
    SlashCmd { cmd: "/swarm", usage: "/swarm <goal>", arg_hint: "<audit|plan|review|custom|goal>", desc: "Run a swarm preset or custom goal, or inspect last run", takes_arg: true },
    SlashCmd { cmd: "/mode", usage: "/mode [m]", arg_hint: "<ask|auto|yolo>", desc: "Set permission mode: ask | auto | yolo", takes_arg: true },
    SlashCmd { cmd: "/temp", usage: "/temp <f>", arg_hint: "<float>", desc: "Update sampling temperature", takes_arg: true },
    SlashCmd { cmd: "/think", usage: "/think [m]", arg_hint: "[compact|full|off]", desc: "Cycle <think> display: compact | full | off", takes_arg: false },
    SlashCmd { cmd: "/system", usage: "/system <txt>", arg_hint: "<prompt>", desc: "Set a custom system prompt (resets history)", takes_arg: true },
    SlashCmd { cmd: "/save", usage: "/save [name]", arg_hint: "[name]", desc: "Save session to ~/.velox/sessions/", takes_arg: true },
    SlashCmd { cmd: "/sessions", usage: "/sessions", arg_hint: "", desc: "List saved sessions", takes_arg: false },
    SlashCmd { cmd: "/load", usage: "/load <name>", arg_hint: "<name>", desc: "Load a saved session", takes_arg: true },
    SlashCmd { cmd: "/avatar", usage: "/avatar", arg_hint: "", desc: "Display the velox monogram state sheet", takes_arg: false },
    SlashCmd { cmd: "/mobile", usage: "/mobile", arg_hint: "", desc: "Toggle compact narrow-screen mobile layout (Termius)", takes_arg: false },
    SlashCmd { cmd: "/quit", usage: "/quit", arg_hint: "", desc: "Exit velox", takes_arg: false },
    SlashCmd { cmd: "/exit", usage: "/exit", arg_hint: "", desc: "Exit velox (alias for /quit)", takes_arg: false },
    SlashCmd { cmd: "/export", usage: "/export [p]", arg_hint: "[path]", desc: "Export conversation transcript as Markdown", takes_arg: true },
];

#[derive(Debug, Clone, Default)]
pub struct CompletionContext {
    pub skills: Vec<(String, String)>, // (name, description)
    pub models: Vec<(String, String)>, // (name, size label)
    pub sessions: Vec<String>,
    pub files: Vec<String>,
}

/// Computes `@file` mention completions for the token immediately before `cursor`.
pub fn compute_at_completions(buf: &str, cursor: usize, ctx: &CompletionContext) -> Option<(usize, Vec<CompletionItem>)> {
    let safe_cursor = clamp_char_boundary(buf, cursor);
    let before = &buf[..safe_cursor];
    let tok_start = before
        .rfind(|c: char| c.is_whitespace())
        .map(|i| i + before[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1))
        .unwrap_or(0);
    let token = &before[tok_start..];
    let query = token.strip_prefix('@')?.to_ascii_lowercase();
    if query.contains('@') {
        return None;
    }
    let mut prefix_hits = Vec::new();
    let mut contains_hits = Vec::new();
    for path in &ctx.files {
        let low = path.to_ascii_lowercase();
        let item = CompletionItem {
            insert: format!("@{path}"),
            label: path.clone(),
            desc: "attach file".to_string(),
            append_space: true,
            auto_submit: false,
        };
        if query.is_empty() || low.starts_with(&query) {
            prefix_hits.push(item);
        } else if low.contains(&query) {
            contains_hits.push(item);
        }
    }
    prefix_hits.extend(contains_hits);
    prefix_hits.truncate(20);
    if prefix_hits.is_empty() {
        None
    } else {
        Some((tok_start, prefix_hits))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub insert: String,
    pub label: String,
    pub desc: String,
    pub append_space: bool,
    pub auto_submit: bool,
}

/// Computes slash-command or sub-argument completions for the current input buffer.
pub fn compute_completions(input: &str, ctx: &CompletionContext) -> Vec<CompletionItem> {
    if !input.starts_with('/') || input.contains('\n') {
        return Vec::new();
    }

    if let Some((cmd, rest)) = input.split_once(' ') {
        let arg_prefix = rest.trim_start().to_ascii_lowercase();
        let make_arg = |cmd: &str, val: &str, desc: &str, auto_submit: bool| CompletionItem {
            insert: format!("{cmd} {val}"),
            label: val.to_string(),
            desc: desc.to_string(),
            append_space: !auto_submit,
            auto_submit,
        };
        return match cmd {
            "/skill" => filter_pairs(&ctx.skills, &arg_prefix)
                .into_iter()
                .map(|(n, d)| make_arg("/skill", n, d, true))
                .collect(),
            "/model" => filter_pairs(&ctx.models, &arg_prefix)
                .into_iter()
                .map(|(n, d)| make_arg("/model", n, d, true))
                .collect(),
            "/mode" => {
                let modes = [
                    ("ask".to_string(), "Prompt before write_file, edit_file, bash".to_string()),
                    ("auto".to_string(), "Auto-allow file edits, prompt for bash".to_string()),
                    ("yolo".to_string(), "Auto-allow all tools".to_string()),
                ];
                filter_pairs(&modes, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| make_arg("/mode", n, d, true))
                    .collect()
            }
            "/profile" => {
                let profiles = [
                    ("minimal".to_string(), "Core read/edit/glob/search/bash tools".to_string()),
                    ("coding".to_string(), "Coding, git, outline, test & web search/fetch tools".to_string()),
                    ("full".to_string(), "All tools including browser & background tasks".to_string()),
                ];
                filter_pairs(&profiles, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| make_arg("/profile", n, d, true))
                    .collect()
            }
            "/plan" => {
                let actions = [
                    ("on".to_string(), "Enable read-only plan mode (block edits)".to_string()),
                    ("off".to_string(), "Exit plan mode and resume normal editing".to_string()),
                    ("approve".to_string(), "Approve the current plan and allow edits".to_string()),
                ];
                filter_pairs(&actions, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| make_arg("/plan", n, d, true))
                    .collect()
            }
            "/think" => {
                let modes = [
                    ("compact".to_string(), "Single updating line + collapsed summary".to_string()),
                    ("full".to_string(), "Stream full <think> reasoning inline".to_string()),
                    ("off".to_string(), "Hide <think> reasoning blocks".to_string()),
                ];
                filter_pairs(&modes, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| make_arg("/think", n, d, true))
                    .collect()
            }
            "/load" => {
                let items: Vec<(String, String)> = ctx
                    .sessions
                    .iter()
                    .map(|s| (s.clone(), "saved session".to_string()))
                    .collect();
                filter_pairs(&items, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| make_arg("/load", n, d, true))
                    .collect()
            }
            "/swarm" => {
                let actions = [
                    ("audit".to_string(), "Security, bug & quality audit preset (3 workers)".to_string()),
                    ("plan".to_string(), "Architecture & surgical plan preset (3 workers)".to_string()),
                    ("review".to_string(), "Code review & edge-case preset (3 workers)".to_string()),
                    ("custom".to_string(), "Interactive custom swarm builder".to_string()),
                    ("status".to_string(), "Show last swarm worker summary".to_string()),
                    ("board".to_string(), "Show shared message board notes".to_string()),
                    ("on".to_string(), "Enable swarm_run tool for the model".to_string()),
                    ("off".to_string(), "Disable swarm_run tool for the model".to_string()),
                ];
                filter_pairs(&actions, &arg_prefix)
                    .into_iter()
                    .map(|(n, d)| {
                        let immediate = matches!(n, "custom" | "status" | "board" | "on" | "off");
                        make_arg("/swarm", n, d, immediate)
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
    }

    let query = input.to_ascii_lowercase();
    let mut prefix_hits = Vec::new();
    let mut contains_hits = Vec::new();
    for entry in SLASH_COMMANDS {
        let cmd_low = entry.cmd.to_ascii_lowercase();
        let item = CompletionItem {
            insert: entry.cmd.to_string(),
            label: entry.usage.to_string(),
            desc: entry.desc.to_string(),
            append_space: entry.takes_arg,
            auto_submit: !entry.takes_arg,
        };
        if cmd_low.starts_with(&query) {
            prefix_hits.push(item);
        } else if query.len() > 1 && cmd_low.contains(&query[1..]) {
            contains_hits.push(item);
        }
    }
    prefix_hits.extend(contains_hits);
    prefix_hits
}

/// Returns dim inline ghost text for slash commands expecting an argument.
pub fn inline_arg_hint(input: &str) -> Option<&'static str> {
    if !input.starts_with('/') || input.contains('\n') {
        return None;
    }
    if let Some((cmd, rest)) = input.split_once(' ') {
        if !rest.is_empty() {
            return None;
        }
        return SLASH_COMMANDS
            .iter()
            .find(|c| c.cmd == cmd && !c.arg_hint.is_empty())
            .map(|c| c.arg_hint);
    }
    None
}

fn filter_pairs<'a>(items: &'a [(String, String)], prefix: &str) -> Vec<(&'a str, &'a str)> {
    let mut p_hits = Vec::new();
    let mut c_hits = Vec::new();
    for (name, desc) in items {
        let low = name.to_ascii_lowercase();
        if prefix.is_empty() || low.starts_with(prefix) {
            p_hits.push((name.as_str(), desc.as_str()));
        } else if low.contains(prefix) {
            c_hits.push((name.as_str(), desc.as_str()));
        }
    }
    p_hits.extend(c_hits);
    p_hits
}

// ============================================================================
// Persistent history (~/.velox/history)
// ============================================================================

pub fn history_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".velox/history");
    }
    PathBuf::from(".velox/history")
}

pub fn escape_history_entry(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn unescape_history_entry(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        let decoded = if ch == '\\' {
            match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('\\') => '\\',
                Some(other) => {
                    out.push('\\');
                    other
                }
                None => '\\',
            }
        } else {
            ch
        };
        if decoded == '\n' || decoded == '\t' || !decoded.is_control() {
            out.push(decoded);
        }
    }
    out
}

pub fn load_history() -> Vec<String> {
    let path = history_path();
    let Ok(meta) = fs::metadata(&path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_HISTORY_BYTES as u64 {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(&path) else {
        return Vec::new();
    };
    let mut raw_bytes = Vec::new();
    if file
        .take(MAX_HISTORY_BYTES as u64 + 1)
        .read_to_end(&mut raw_bytes)
        .is_err()
        || raw_bytes.len() > MAX_HISTORY_BYTES
    {
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&raw_bytes);
    let mut items: Vec<String> = raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(unescape_history_entry)
        .collect();
    if items.len() > MAX_HISTORY_ENTRIES {
        let start = items.len() - MAX_HISTORY_ENTRIES;
        items.drain(..start);
    }
    items
}

pub fn save_history(history: &[String]) {
    let path = history_path();
    let start = history.len().saturating_sub(MAX_HISTORY_ENTRIES);
    let mut content = String::new();
    for entry in &history[start..] {
        if !entry.trim().is_empty() {
            content.push_str(&escape_history_entry(entry));
            content.push('\n');
        }
    }
    let _ = atomic_write(&path, &content, Some(0o600));
}

fn push_history(history: &mut Vec<String>, entry: &str) {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return;
    }
    if history.last().map(|s| s.as_str()) == Some(trimmed) {
        return;
    }
    history.push(trimmed.to_string());
    if history.len() > MAX_HISTORY_ENTRIES {
        let drop_n = history.len() - MAX_HISTORY_ENTRIES;
        history.drain(..drop_n);
    }
    save_history(history);
}

/// Finds history indices matching `query` (newest first): substring first, then subsequence fuzzy.
pub fn search_history_matches(history: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..history.len()).rev().collect();
    }
    let q_low = query.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    for (idx, item) in history.iter().enumerate().rev() {
        let low = item.to_ascii_lowercase();
        if low.contains(&q_low) {
            exact.push(idx);
        } else if is_subsequence(&q_low, &low) {
            fuzzy.push(idx);
        }
    }
    exact.extend(fuzzy);
    exact
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut n = needle.chars();
    let mut cur = match n.next() {
        Some(c) => c,
        None => return true,
    };
    for h in haystack.chars() {
        if h == cur {
            match n.next() {
                Some(c) => cur = c,
                None => return true,
            }
        }
    }
    false
}

// ============================================================================
// macOS / POSIX raw-mode termios helper
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u64,
    c_oflag: u64,
    c_cflag: u64,
    c_lflag: u64,
    c_cc: [u8; 20],
    c_ispeed: u64,
    c_ospeed: u64,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const STDIN_FD: i32 = 0;
const TCSANOW: i32 = 0;
const ECHO: u64 = 0x8;
const ICANON: u64 = 0x100;
const ISIG: u64 = 0x80;
const IEXTEN: u64 = 0x400;
const IXON: u64 = 0x200;
const ICRNL: u64 = 0x100;
const VMIN: usize = 16;
const VTIME: usize = 17;
const POLLIN: i16 = 0x0001;

unsafe extern "C" {
    fn tcgetattr(fd: i32, termios_p: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, optional_actions: i32, termios_p: *const Termios) -> i32;
    fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
}

pub(crate) struct RawModeGuard {
    orig: Termios,
}

impl RawModeGuard {
    pub(crate) fn enter() -> io::Result<Self> {
        let mut orig = unsafe { std::mem::zeroed::<Termios>() };
        if unsafe { tcgetattr(STDIN_FD, &mut orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = orig;
        raw.c_iflag &= !(IXON | ICRNL);
        raw.c_lflag &= !(ECHO | ICANON | ISIG | IEXTEN);
        raw.c_cc[VMIN] = 1;
        raw.c_cc[VTIME] = 0;
        if unsafe { tcsetattr(STDIN_FD, TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { orig })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        unsafe {
            tcsetattr(STDIN_FD, TCSANOW, &self.orig);
        }
    }
}

struct BracketedPasteGuard;

impl BracketedPasteGuard {
    fn enter() -> Self {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[?2004h");
        let _ = out.flush();
        Self
    }
}

impl Drop for BracketedPasteGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[?2004l");
        let _ = out.flush();
    }
}

/// Non-blocking cbreak guard used during streaming generation so Ctrl+T / Ctrl+O
/// work live while keeping ISIG enabled so Ctrl+C still triggers SIGINT.
pub(crate) struct LiveKeyGuard {
    orig: Termios,
}

impl LiveKeyGuard {
    pub(crate) fn enter(enable: bool) -> Option<Self> {
        if !enable {
            return None;
        }
        let mut orig = unsafe { std::mem::zeroed::<Termios>() };
        if unsafe { tcgetattr(STDIN_FD, &mut orig) } != 0 {
            return None;
        }
        let mut raw = orig;
        raw.c_lflag &= !(ECHO | ICANON);
        raw.c_cc[VMIN] = 0;
        raw.c_cc[VTIME] = 0;
        if unsafe { tcsetattr(STDIN_FD, TCSANOW, &raw) } != 0 {
            return None;
        }
        Some(Self { orig })
    }
}

impl Drop for LiveKeyGuard {
    fn drop(&mut self) {
        unsafe {
            tcsetattr(STDIN_FD, TCSANOW, &self.orig);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorShortcut {
    ToggleThink,
    ToggleTools,
}

/// Polls stdin non-blockingly for live Ctrl+T / Ctrl+O toggles during streaming.
pub(crate) fn poll_live_toggle() -> Option<EditorShortcut> {
    if !has_pending_byte(0) {
        return None;
    }
    let mut b = 0u8;
    let n = unsafe { read(STDIN_FD, (&mut b as *mut u8).cast(), 1) };
    if n <= 0 {
        return None;
    }
    match b {
        0x14 => Some(EditorShortcut::ToggleThink), // Ctrl+T
        0x0f => Some(EditorShortcut::ToggleTools), // Ctrl+O
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmKey {
    Char(char),
    Enter,
    Esc,
    CtrlC,
    CtrlD,
    Other,
}

/// Reads a single keypress while in raw mode for instant permission prompts.
pub(crate) fn read_confirm_key() -> io::Result<Option<ConfirmKey>> {
    let Some(b) = read_byte()? else {
        return Ok(None);
    };
    let key = match b {
        b'\r' | b'\n' => ConfirmKey::Enter,
        0x03 => ConfirmKey::CtrlC,
        0x04 => ConfirmKey::CtrlD,
        0x1b => {
            // Drain any trailing escape sequence bytes so arrows don't leave junk behind.
            if has_pending_byte(20) {
                consume_escape_tail()?;
                ConfirmKey::Other
            } else {
                ConfirmKey::Esc
            }
        }
        c if (0x20..0x7f).contains(&c) => ConfirmKey::Char(c as char),
        _ => ConfirmKey::Other,
    };
    Ok(Some(key))
}

enum Key {
    Char(char),
    Paste(String),
    Enter,
    AltEnter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Up,
    Down,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlG,
    CtrlK,
    CtrlL,
    CtrlN,
    CtrlO,
    CtrlP,
    CtrlR,
    CtrlT,
    CtrlU,
    CtrlW,
    None,
}

fn read_byte() -> io::Result<Option<u8>> {
    let mut b = 0u8;
    loop {
        let n = unsafe { read(STDIN_FD, (&mut b as *mut u8).cast(), 1) };
        if n > 0 {
            return Ok(Some(b));
        }
        if n == 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn has_pending_byte(timeout_ms: i32) -> bool {
    let mut pfd = PollFd {
        fd: STDIN_FD,
        events: POLLIN,
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
    rc > 0 && (pfd.revents & POLLIN) != 0
}

fn consume_escape_tail() -> io::Result<()> {
    let Some(b1) = read_byte()? else {
        return Ok(());
    };
    if b1 == b'[' {
        while has_pending_byte(10) {
            let Some(b) = read_byte()? else {
                break;
            };
            if (0x40..=0x7e).contains(&b) {
                break;
            }
        }
    }
    Ok(())
}

/// Reads raw bytes from a bracketed paste (`\x1b[200~` already consumed) until `\x1b[201~`.
fn read_bracketed_paste() -> io::Result<String> {
    const END_MARKER: &[u8] = b"\x1b[201~";
    let mut raw = Vec::new();
    let mut match_pos = 0usize;
    while let Some(b) = read_byte()? {
        if b == END_MARKER[match_pos] {
            match_pos += 1;
            if match_pos == END_MARKER.len() {
                break;
            }
            continue;
        }
        if match_pos > 0 {
            if raw.len() < MAX_PASTE_BYTES {
                raw.extend_from_slice(&END_MARKER[..match_pos]);
            }
            match_pos = 0;
            if b == END_MARKER[0] {
                match_pos = 1;
                continue;
            }
        }
        if raw.len() < MAX_PASTE_BYTES {
            raw.push(b);
        }
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    Ok(normalize_pasted_text(&text))
}

fn normalize_pasted_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn read_csi_sequence() -> io::Result<Key> {
    let mut params = Vec::new();
    let final_byte: u8;
    loop {
        if !has_pending_byte(25) {
            return Ok(Key::None);
        }
        let Some(b) = read_byte()? else {
            return Ok(Key::None);
        };
        if (0x40..=0x7e).contains(&b) {
            final_byte = b;
            break;
        }
        params.push(b);
        if params.len() > 32 {
            return Ok(Key::None);
        }
    }

    let p = std::str::from_utf8(&params).unwrap_or("");
    // Bracketed paste start: ESC [ 200 ~
    if final_byte == b'~' && p == "200" {
        let pasted = read_bracketed_paste()?;
        return Ok(Key::Paste(pasted));
    }
    // SGR mouse / scroll wheel events: ESC [ < ... M or m — swallow safely.
    if p.starts_with('<') && (final_byte == b'M' || final_byte == b'm') {
        return Ok(Key::None);
    }
    // X10 mouse event: ESC [ M + 3 bytes — swallow safely.
    if params.is_empty() && final_byte == b'M' {
        for _ in 0..3 {
            if has_pending_byte(15) {
                let _ = read_byte()?;
            }
        }
        return Ok(Key::None);
    }

    let key = match (p, final_byte) {
        ("", b'A') => Key::Up,
        ("", b'B') => Key::Down,
        ("", b'C') => Key::Right,
        ("", b'D') => Key::Left,
        ("", b'H') | ("1", b'~') | ("7", b'~') => Key::Home,
        ("", b'F') | ("4", b'~') | ("8", b'~') => Key::End,
        ("3", b'~') => Key::Delete,
        // Alt+Left/Right & Ctrl+Left/Right (macOS iTerm, Ghostty, Terminal.app, xterm)
        ("1;3C", b'C') | ("1;5C", b'C') | ("1;9C", b'C') => Key::WordRight,
        ("1;3D", b'D') | ("1;5D", b'D') | ("1;9D", b'D') => Key::WordLeft,
        ("1;3A", b'A') | ("1;5A", b'A') => Key::Up,
        ("1;3B", b'B') | ("1;5B", b'B') => Key::Down,
        ("1;3C", _) | ("1;5C", _) | ("1;9C", _) => Key::WordRight,
        ("1;3D", _) | ("1;5D", _) | ("1;9D", _) => Key::WordLeft,
        // Shift+Enter in kitty keyboard protocol (ESC [ 13;2 u)
        ("13;2", b'u') | ("13;5", b'u') => Key::AltEnter,
        _ => Key::None,
    };
    Ok(key)
}

fn read_key() -> io::Result<Option<Key>> {
    let Some(b) = read_byte()? else {
        return Ok(None);
    };
    let key = match b {
        b'\r' | b'\n' => Key::Enter,
        b'\t' => Key::Tab,
        0x7f | 0x08 => Key::Backspace,
        0x01 => Key::CtrlA,
        0x03 => Key::CtrlC,
        0x04 => Key::CtrlD,
        0x05 => Key::CtrlE,
        0x07 => Key::CtrlG,
        0x0b => Key::CtrlK,
        0x0c => Key::CtrlL,
        0x0e => Key::CtrlN,
        0x0f => Key::CtrlO,
        0x10 => Key::CtrlP,
        0x12 => Key::CtrlR,
        0x14 => Key::CtrlT,
        0x15 => Key::CtrlU,
        0x17 => Key::CtrlW,
        0x1b => {
            if !has_pending_byte(25) {
                return Ok(Some(Key::Esc));
            }
            let Some(b1) = read_byte()? else {
                return Ok(Some(Key::Esc));
            };
            match b1 {
                b'[' => read_csi_sequence()?,
                b'O' => {
                    if !has_pending_byte(25) {
                        Key::Esc
                    } else {
                        match read_byte()? {
                            Some(b'A') => Key::Up,
                            Some(b'B') => Key::Down,
                            Some(b'C') => Key::Right,
                            Some(b'D') => Key::Left,
                            Some(b'H') => Key::Home,
                            Some(b'F') => Key::End,
                            _ => Key::None,
                        }
                    }
                }
                // macOS Terminal.app default Option+Left (ESC b) and Option+Right (ESC f)
                b'b' | b'B' => Key::WordLeft,
                b'f' | b'F' => Key::WordRight,
                b'\r' | b'\n' => Key::AltEnter,
                _ => Key::Esc,
            }
        }
        c if c >= 0x20 => {
            let expected = if c < 0x80 {
                1
            } else if (c & 0xE0) == 0xC0 {
                2
            } else if (c & 0xF0) == 0xE0 {
                3
            } else if (c & 0xF8) == 0xF0 {
                4
            } else {
                1
            };
            let mut bytes = vec![c];
            for _ in 1..expected {
                if let Some(nb) = read_byte()? {
                    bytes.push(nb);
                }
            }
            if let Ok(s) = std::str::from_utf8(&bytes)
                && let Some(ch) = s.chars().next()
            {
                Key::Char(ch)
            } else {
                Key::None
            }
        }
        _ => Key::None,
    };
    Ok(Some(key))
}

// ============================================================================
// Wrapped multi-line cursor math
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorLayout {
    total_rows: usize,
    cursor_row: usize,
    cursor_col: usize, // 0-based terminal column
}

/// Computes visual terminal rows and cursor position for multi-line, soft-wrapped input.
fn compute_layout(buf: &str, cursor: usize, term_width: usize, prompt_w: usize) -> CursorLayout {
    let w = term_width.max(12);
    let safe_cursor = clamp_char_boundary(buf, cursor);
    let mut row = 0usize;
    let mut col = prompt_w;
    let mut cursor_row = 0usize;
    let mut cursor_col = prompt_w;
    let mut cursor_set = false;

    for (byte_idx, ch) in buf.char_indices() {
        if byte_idx == safe_cursor {
            cursor_row = row;
            cursor_col = col;
            cursor_set = true;
        }
        if ch == '\n' {
            row += 1;
            col = prompt_w;
            continue;
        }
        let cw = 1usize; // good baseline for monospace UTF-8 chars
        if col + cw >= w {
            row += 1;
            col = cw;
        } else {
            col += cw;
        }
    }

    if !cursor_set {
        cursor_row = row;
        cursor_col = col;
    }

    CursorLayout {
        total_rows: row + 1,
        cursor_row,
        cursor_col,
    }
}

/// Interactive line editor with bracketed paste, multi-line wrapping, Ctrl+R search,
/// Ctrl+L redraw, Ctrl+T/Ctrl+O live toggles, Option+Left/Right word nav, and autocomplete.
pub fn read_line_interactive<F, S>(
    ui: &Ui,
    history: &mut Vec<String>,
    ctx: &CompletionContext,
    mut reprint_header: F,
    mut on_shortcut: S,
) -> io::Result<Option<String>>
where
    F: FnMut(&Ui),
    S: FnMut(&Ui, EditorShortcut),
{
    if !ui.is_tty {
        return ui.read_user_input();
    }

    let _raw = match RawModeGuard::enter() {
        Ok(g) => g,
        Err(_) => return ui.read_user_input(),
    };
    let _paste = BracketedPasteGuard::enter();

    let prompt_visible_len = 2usize; // "❯ " or "… "
    let mut buf = String::new();
    let mut cursor = 0usize; // byte offset in buf (always on char boundary)
    let mut selected = 0usize;
    let mut menu_navigated = false;
    let mut dismissed = false;
    let mut prev_cursor_row = 0usize;
    let mut hist_idx: Option<usize> = None;
    let mut hist_draft = String::new();

    // Reverse history search state (Ctrl+R)
    let mut search_active = false;
    let mut search_query = String::new();
    let mut search_matches: Vec<usize> = Vec::new();
    let mut search_pos = 0usize;
    let mut search_saved_buf = String::new();
    let mut search_saved_cursor = 0usize;

    let write_buffer_lines = |out: &mut io::Stdout, ui: &Ui, buf: &str, ghost: Option<&str>| -> io::Result<()> {
        let lines: Vec<&str> = buf.split('\n').collect();
        for (i, line) in lines.iter().enumerate() {
            if i == 0 {
                if ui.color {
                    write!(
                        out,
                        "\x1b[1;38;2;{};{};{}m❯\x1b[0m {line}",
                        TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
                    )?;
                } else {
                    write!(out, "> {line}")?;
                }
            } else {
                write!(out, "\r\n")?;
                if ui.color {
                    write!(
                        out,
                        "\x1b[38;2;{};{};{}m…\x1b[0m {line}",
                        DIM.0, DIM.1, DIM.2
                    )?;
                } else {
                    write!(out, ". {line}")?;
                }
            }
        }
        if let Some(hint) = ghost {
            if ui.color {
                write!(
                    out,
                    "\x1b[38;2;{};{};{}m{hint}\x1b[0m",
                    DIM.0, DIM.1, DIM.2
                )?;
            } else {
                write!(out, "{hint}")?;
            }
        }
        Ok(())
    };

    let render = |ui: &Ui,
                  buf: &str,
                  cursor: usize,
                  items: &[CompletionItem],
                  show_menu: bool,
                  selected: usize,
                  search_info: Option<(&str, Option<&str>, usize, usize)>,
                  prev_cursor_row: &mut usize|
     -> io::Result<()> {
        let term_w = ui.current_width();
        let mut out = io::stdout();
        // Move up from previous cursor visual row to line 0 of our prompt block and clear below.
        if *prev_cursor_row > 0 {
            write!(out, "\x1b[{}A", *prev_cursor_row)?;
        }
        write!(out, "\r\x1b[J")?;

        let ghost = if search_info.is_none() && cursor == buf.len() {
            inline_arg_hint(buf)
        } else {
            None
        };
        write_buffer_lines(&mut out, ui, buf, ghost)?;

        let layout = compute_layout(buf, cursor, term_w, prompt_visible_len);
        let mut extra_rows = 0usize;

        if let Some((query, matched, pos, total)) = search_info {
            write!(out, "\r\n")?;
            let count_lbl = if total == 0 {
                "no matches".to_string()
            } else {
                format!("{}/{}", pos + 1, total)
            };
            let preview = matched
                .map(|m| truncate_simple(&m.replace('\n', " ↵ "), term_w.saturating_sub(32).max(16)))
                .unwrap_or_default();
            if ui.color {
                write!(
                    out,
                    "  \x1b[48;2;{};{};{}m\x1b[38;2;{};{};{}m (reverse-i-search) \x1b[1;38;2;{};{};{}m'{query}'\x1b[0m\x1b[48;2;{};{};{}m: \x1b[38;2;{};{};{}m{preview}  \x1b[38;2;{};{};{}m[{count_lbl}] \x1b[0m",
                    SELECT_BG.0, SELECT_BG.1, SELECT_BG.2,
                    TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
                    CREAM.0, CREAM.1, CREAM.2,
                    SELECT_BG.0, SELECT_BG.1, SELECT_BG.2,
                    MUTED.0, MUTED.1, MUTED.2,
                    DIM.0, DIM.1, DIM.2,
                )?;
            } else {
                write!(out, "  (reverse-i-search) '{query}': {preview} [{count_lbl}]")?;
            }
            extra_rows += 1;
        } else if show_menu && !items.is_empty() {
            let total = items.len();
            let max_rows = if ui.mobile { 5 } else { MAX_DROPDOWN_ROWS };
            let visible = total.min(max_rows);
            let start = if selected >= visible {
                (selected + 1 - visible).min(total - visible)
            } else {
                0
            };
            let end = start + visible;
            let max_w = if ui.mobile { term_w } else { term_w.min(96) };
            let label_w = items[start..end]
                .iter()
                .map(|it| it.label.chars().count())
                .max()
                .unwrap_or(10)
                .clamp(if ui.mobile { 8 } else { 12 }, if ui.mobile { 14 } else { 24 });

            for (i, item) in items[start..end].iter().enumerate() {
                let abs_idx = start + i;
                let active = abs_idx == selected;
                let margin = if ui.mobile { 4 } else { 8 };
                let desc_budget = max_w.saturating_sub(label_w + margin).max(10);
                let desc = truncate_simple(&item.desc, desc_budget);
                let padded = format!("{:<label_w$}", truncate_simple(&item.label, label_w));
                let lead = if ui.mobile { "" } else { "  " };
                let inactive_lead = if ui.mobile { "  " } else { "    " };
                write!(out, "\r\n")?;
                if ui.color {
                    if active {
                        write!(
                            out,
                            "{lead}\x1b[48;2;{};{};{}m\x1b[1;38;2;{};{};{}m▸ {padded}\x1b[0m\x1b[48;2;{};{};{}m \x1b[38;2;{};{};{}m{desc} \x1b[0m",
                            SELECT_BG.0, SELECT_BG.1, SELECT_BG.2,
                            TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
                            SELECT_BG.0, SELECT_BG.1, SELECT_BG.2,
                            CREAM.0, CREAM.1, CREAM.2,
                        )?;
                    } else {
                        write!(
                            out,
                            "{inactive_lead}\x1b[38;2;{};{};{}m{padded}\x1b[0m \x1b[38;2;{};{};{}m{desc}\x1b[0m",
                            CREAM.0, CREAM.1, CREAM.2, MUTED.0, MUTED.1, MUTED.2
                        )?;
                    }
                } else {
                    let marker = if active { ">" } else { " " };
                    write!(out, "{lead}{marker} {padded} {desc}")?;
                }
                extra_rows += 1;
            }

            if total > visible {
                write!(out, "\r\n")?;
                let hint = if ui.mobile {
                    format!("  {visible}/{total} (↑/↓ · Tab)")
                } else {
                    format!(
                        "    ↑/↓ navigate · Tab complete · Enter run ({}/{} shown)",
                        visible, total
                    )
                };
                if ui.color {
                    write!(
                        out,
                        "\x1b[38;2;{};{};{}m{hint}\x1b[0m",
                        DIM.0, DIM.1, DIM.2
                    )?;
                } else {
                    write!(out, "{hint}")?;
                }
                extra_rows += 1;
            }
        }

        // Current physical row is at the end of buffer + extra rows.
        let current_end_row = (layout.total_rows - 1) + extra_rows;
        let up_by = current_end_row.saturating_sub(layout.cursor_row);
        if up_by > 0 {
            write!(out, "\x1b[{up_by}A")?;
        }
        let col_1 = layout.cursor_col + 1;
        write!(out, "\r\x1b[{col_1}G")?;
        out.flush()?;
        *prev_cursor_row = layout.cursor_row;
        Ok(())
    };

    let clear_and_commit = |ui: &Ui, buf: &str, prev_cursor_row: usize| -> io::Result<()> {
        let mut out = io::stdout();
        if prev_cursor_row > 0 {
            write!(out, "\x1b[{prev_cursor_row}A")?;
        }
        write!(out, "\r\x1b[J")?;
        let lines: Vec<&str> = buf.split('\n').collect();
        for (i, line) in lines.iter().enumerate() {
            if i == 0 {
                if ui.color {
                    write!(
                        out,
                        "\x1b[1;38;2;{};{};{}m❯\x1b[0m {line}\r\n",
                        TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2
                    )?;
                } else {
                    write!(out, "> {line}\r\n")?;
                }
            } else if ui.color {
                write!(
                    out,
                    "\x1b[38;2;{};{};{}m…\x1b[0m {line}\r\n",
                    DIM.0, DIM.1, DIM.2
                )?;
            } else {
                write!(out, ". {line}\r\n")?;
            }
        }
        out.flush()
    };

    render(ui, &buf, cursor, &[], false, 0, None, &mut prev_cursor_row)?;

    loop {
        let at_comp = compute_at_completions(&buf, cursor, ctx);
        let (is_at_menu, at_start, items) = if let Some((st, list)) = at_comp {
            (true, st, list)
        } else {
            (false, 0, compute_completions(&buf, ctx))
        };
        let show_menu = !search_active
            && !dismissed
            && (is_at_menu || buf.starts_with('/'))
            && !items.is_empty();
        if selected >= items.len() {
            selected = 0;
        }

        let Some(key) = read_key()? else {
            clear_and_commit(ui, &buf, prev_cursor_row)?;
            return Ok(None);
        };

        if search_active {
            match key {
                Key::CtrlR => {
                    if !search_matches.is_empty() {
                        search_pos = (search_pos + 1) % search_matches.len();
                        buf = history[search_matches[search_pos]].clone();
                        cursor = buf.len();
                    }
                }
                Key::Char(ch) => {
                    search_query.push(ch);
                    search_matches = search_history_matches(history, &search_query);
                    search_pos = 0;
                    if let Some(&idx) = search_matches.first() {
                        buf = history[idx].clone();
                        cursor = buf.len();
                    }
                }
                Key::Backspace => {
                    search_query.pop();
                    search_matches = search_history_matches(history, &search_query);
                    search_pos = 0;
                    if let Some(&idx) = search_matches.first() {
                        buf = history[idx].clone();
                        cursor = buf.len();
                    } else {
                        buf = search_saved_buf.clone();
                        cursor = search_saved_cursor;
                    }
                }
                Key::Enter => {
                    clear_and_commit(ui, &buf, prev_cursor_row)?;
                    push_history(history, &buf);
                    return Ok(Some(buf));
                }
                Key::Tab | Key::Right | Key::Left | Key::End | Key::Home => {
                    search_active = false;
                    dismissed = true;
                }
                Key::Esc | Key::CtrlG | Key::CtrlC => {
                    search_active = false;
                    buf = search_saved_buf.clone();
                    cursor = search_saved_cursor;
                }
                Key::CtrlL => {
                    let mut out = io::stdout();
                    write!(out, "\x1b[2J\x1b[H")?;
                    out.flush()?;
                    reprint_header(ui);
                    prev_cursor_row = 0;
                }
                _ => {}
            }
        } else {
            match key {
                Key::Char(ch) => {
                    if !ch.is_control() {
                        buf.insert(cursor, ch);
                        cursor += ch.len_utf8();
                        dismissed = false;
                        selected = 0;
                        menu_navigated = false;
                        hist_idx = None;
                    }
                }
                Key::Paste(text) => {
                    if !text.is_empty() {
                        buf.insert_str(cursor, &text);
                        cursor += text.len();
                        dismissed = true;
                        selected = 0;
                        menu_navigated = false;
                        hist_idx = None;
                    }
                }
                Key::AltEnter => {
                    buf.insert(cursor, '\n');
                    cursor += 1;
                    dismissed = true;
                    menu_navigated = false;
                }
                Key::Backspace => {
                    if cursor > 0 {
                        let prev = prev_char_boundary(&buf, cursor);
                        buf.drain(prev..cursor);
                        cursor = prev;
                        dismissed = false;
                        selected = 0;
                        menu_navigated = false;
                    }
                }
                Key::Delete => {
                    if cursor < buf.len() {
                        let next = next_char_boundary(&buf, cursor);
                        buf.drain(cursor..next);
                        dismissed = false;
                        selected = 0;
                        menu_navigated = false;
                    }
                }
                Key::Left => {
                    cursor = prev_char_boundary(&buf, cursor);
                }
                Key::Right => {
                    cursor = next_char_boundary(&buf, cursor);
                }
                Key::WordLeft => {
                    cursor = prev_word_boundary(&buf, cursor);
                }
                Key::WordRight => {
                    cursor = next_word_boundary(&buf, cursor);
                }
                Key::Home | Key::CtrlA => {
                    cursor = line_start(&buf, cursor);
                }
                Key::End | Key::CtrlE => {
                    cursor = line_end(&buf, cursor);
                }
                Key::CtrlU => {
                    let start = line_start(&buf, cursor);
                    buf.drain(start..cursor);
                    cursor = start;
                    dismissed = false;
                    selected = 0;
                    menu_navigated = false;
                }
                Key::CtrlK => {
                    let end = line_end(&buf, cursor);
                    buf.drain(cursor..end);
                    dismissed = false;
                    selected = 0;
                    menu_navigated = false;
                }
                Key::CtrlW => {
                    if cursor > 0 {
                        let p = prev_word_boundary(&buf, cursor);
                        buf.drain(p..cursor);
                        cursor = p;
                        dismissed = false;
                        selected = 0;
                        menu_navigated = false;
                    }
                }
                Key::CtrlL => {
                    let mut out = io::stdout();
                    write!(out, "\x1b[2J\x1b[H")?;
                    out.flush()?;
                    reprint_header(ui);
                    prev_cursor_row = 0;
                }
                Key::CtrlT => {
                    if prev_cursor_row > 0 {
                        let mut out = io::stdout();
                        write!(out, "\x1b[{prev_cursor_row}A")?;
                        out.flush()?;
                    }
                    let mut out = io::stdout();
                    write!(out, "\r\x1b[J")?;
                    out.flush()?;
                    on_shortcut(ui, EditorShortcut::ToggleThink);
                    reprint_header(ui);
                    prev_cursor_row = 0;
                }
                Key::CtrlO => {
                    if prev_cursor_row > 0 {
                        let mut out = io::stdout();
                        write!(out, "\x1b[{prev_cursor_row}A")?;
                        out.flush()?;
                    }
                    let mut out = io::stdout();
                    write!(out, "\r\x1b[J")?;
                    out.flush()?;
                    on_shortcut(ui, EditorShortcut::ToggleTools);
                    reprint_header(ui);
                    prev_cursor_row = 0;
                }
                Key::CtrlR => {
                    if !history.is_empty() {
                        search_active = true;
                        search_saved_buf = buf.clone();
                        search_saved_cursor = cursor;
                        search_query.clear();
                        search_matches = search_history_matches(history, "");
                        search_pos = 0;
                        if let Some(&idx) = search_matches.first() {
                            buf = history[idx].clone();
                            cursor = buf.len();
                        }
                        dismissed = true;
                    }
                }
                Key::Esc => {
                    if show_menu {
                        dismissed = true;
                        menu_navigated = false;
                    }
                }
                Key::Tab => {
                    if show_menu && let Some(item) = items.get(selected) {
                        if is_at_menu {
                            let repl = if item.append_space {
                                format!("{} ", item.insert)
                            } else {
                                item.insert.clone()
                            };
                            buf.replace_range(at_start..cursor, &repl);
                            cursor = at_start + repl.len();
                            dismissed = true;
                        } else {
                            buf = if item.append_space {
                                format!("{} ", item.insert)
                            } else {
                                item.insert.clone()
                            };
                            cursor = buf.len();
                            dismissed = false;
                        }
                        selected = 0;
                        menu_navigated = false;
                    }
                }
                Key::Up | Key::CtrlP => {
                    if show_menu {
                        selected = if selected == 0 {
                            items.len() - 1
                        } else {
                            selected - 1
                        };
                        menu_navigated = true;
                    } else if !history.is_empty() {
                        match hist_idx {
                            None => {
                                hist_draft = buf.clone();
                                hist_idx = Some(history.len() - 1);
                                buf = history[history.len() - 1].clone();
                            }
                            Some(idx) if idx > 0 => {
                                hist_idx = Some(idx - 1);
                                buf = history[idx - 1].clone();
                            }
                            _ => {}
                        }
                        cursor = buf.len();
                        dismissed = true;
                    }
                }
                Key::Down | Key::CtrlN => {
                    if show_menu {
                        selected = (selected + 1) % items.len();
                        menu_navigated = true;
                    } else if let Some(idx) = hist_idx {
                        if idx + 1 < history.len() {
                            hist_idx = Some(idx + 1);
                            buf = history[idx + 1].clone();
                        } else {
                            hist_idx = None;
                            buf = std::mem::take(&mut hist_draft);
                        }
                        cursor = buf.len();
                        dismissed = true;
                    }
                }
                Key::CtrlC => {
                    if !buf.is_empty() {
                        buf.clear();
                        cursor = 0;
                        selected = 0;
                        menu_navigated = false;
                        dismissed = false;
                    } else {
                        clear_and_commit(ui, "", prev_cursor_row)?;
                        return Ok(None);
                    }
                }
                Key::CtrlD => {
                    if buf.is_empty() {
                        clear_and_commit(ui, "", prev_cursor_row)?;
                        return Ok(None);
                    }
                }
                Key::CtrlG => {}
                Key::Enter => {
                    // Trailing backslash continuation inserts a newline instead of submitting.
                    if cursor > 0 && buf[..cursor].ends_with('\\') && !has_escaped_trailing_backslash(&buf[..cursor]) {
                        buf.remove(cursor - 1);
                        cursor -= 1;
                        buf.insert(cursor, '\n');
                        cursor += 1;
                        dismissed = true;
                        menu_navigated = false;
                    } else {
                        // Accept the highlighted entry when the user navigated the menu or typed a prefix.
                        if show_menu
                            && is_at_menu
                            && menu_navigated
                            && let Some(item) = items.get(selected)
                        {
                            let repl = format!("{} ", item.insert);
                            buf.replace_range(at_start..cursor, &repl);
                            cursor = at_start + repl.len();
                            selected = 0;
                            menu_navigated = false;
                            dismissed = true;
                            render(ui, &buf, cursor, &[], false, 0, None, &mut prev_cursor_row)?;
                            continue;
                        }
                        if show_menu
                            && !is_at_menu
                            && let Some(item) = items.get(selected)
                            && !buf.eq_ignore_ascii_case(&item.insert)
                            && (menu_navigated
                                || item
                                    .insert
                                    .to_ascii_lowercase()
                                    .starts_with(&buf.to_ascii_lowercase()))
                        {
                            if item.auto_submit {
                                buf = item.insert.clone();
                            } else {
                                buf = format!("{} ", item.insert);
                                cursor = buf.len();
                                selected = 0;
                                menu_navigated = false;
                                dismissed = false;
                                let next_items = compute_completions(&buf, ctx);
                                let next_show = !next_items.is_empty();
                                render(
                                    ui,
                                    &buf,
                                    cursor,
                                    &next_items,
                                    next_show,
                                    0,
                                    None,
                                    &mut prev_cursor_row,
                                )?;
                                continue;
                            }
                        }

                        clear_and_commit(ui, &buf, prev_cursor_row)?;
                        push_history(history, &buf);
                        return Ok(Some(buf));
                    }
                }
                Key::None => {}
            }
        }

        let next_at = compute_at_completions(&buf, cursor, ctx);
        let next_items = if let Some((_, list)) = next_at {
            list
        } else {
            compute_completions(&buf, ctx)
        };
        let next_show = !search_active
            && !dismissed
            && (compute_at_completions(&buf, cursor, ctx).is_some() || buf.starts_with('/'))
            && !next_items.is_empty();
        if selected >= next_items.len() {
            selected = 0;
        }
        let search_info = if search_active {
            let matched = search_matches.get(search_pos).map(|&i| history[i].as_str());
            Some((
                search_query.as_str(),
                matched,
                search_pos,
                search_matches.len(),
            ))
        } else {
            None
        };
        render(
            ui,
            &buf,
            cursor,
            &next_items,
            next_show,
            selected,
            search_info,
            &mut prev_cursor_row,
        )?;
    }
}

fn has_escaped_trailing_backslash(before_cursor: &str) -> bool {
    let slashes = before_cursor.bytes().rev().take_while(|&b| b == b'\\').count();
    slashes % 2 == 0
}

fn clamp_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

fn line_start(s: &str, cursor: usize) -> usize {
    let c = clamp_char_boundary(s, cursor);
    s[..c].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn line_end(s: &str, cursor: usize) -> usize {
    let c = clamp_char_boundary(s, cursor);
    s[c..].find('\n').map(|i| c + i).unwrap_or(s.len())
}

fn prev_char_boundary(s: &str, pos: usize) -> usize {
    let p = clamp_char_boundary(s, pos);
    if p == 0 {
        return 0;
    }
    let mut prev = p - 1;
    while prev > 0 && !s.is_char_boundary(prev) {
        prev -= 1;
    }
    prev
}

fn next_char_boundary(s: &str, pos: usize) -> usize {
    let p = clamp_char_boundary(s, pos);
    if p >= s.len() {
        return s.len();
    }
    let mut next = p + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}

fn prev_word_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos;
    while p > 0 {
        let prev = prev_char_boundary(s, p);
        let ch = s[prev..p].chars().next().unwrap_or(' ');
        if ch.is_alphanumeric() || ch == '_' {
            break;
        }
        p = prev;
    }
    while p > 0 {
        let prev = prev_char_boundary(s, p);
        let ch = s[prev..p].chars().next().unwrap_or(' ');
        if !(ch.is_alphanumeric() || ch == '_') {
            break;
        }
        p = prev;
    }
    p
}

fn next_word_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos;
    while p < s.len() {
        let next = next_char_boundary(s, p);
        let ch = s[p..next].chars().next().unwrap_or(' ');
        if !(ch.is_alphanumeric() || ch == '_') {
            break;
        }
        p = next;
    }
    while p < s.len() {
        let next = next_char_boundary(s, p);
        let ch = s[p..next].chars().next().unwrap_or(' ');
        if ch.is_alphanumeric() || ch == '_' {
            break;
        }
        p = next;
    }
    p
}

fn truncate_simple(s: &str, max: usize) -> String {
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

    fn sample_ctx() -> CompletionContext {
        CompletionContext {
            skills: vec![
                ("rust-craft".into(), "Clean Rust".into()),
                ("code-review".into(), "Code review".into()),
            ],
            models: vec![("Qwen3-1.7B-4bit".into(), "0.91 GB".into())],
            sessions: vec!["latest".into(), "refactor".into()],
            files: vec!["src/main.rs".into(), "src/agent.rs".into(), "README.md".into()],
        }
    }

    #[test]
    fn completes_at_file_mentions() {
        let ctx = sample_ctx();
        let buf = "inspect @src/ag";
        let (start, hits) = compute_at_completions(buf, buf.len(), &ctx).unwrap();
        assert_eq!(start, 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].insert, "@src/agent.rs");
    }

    #[test]
    fn root_slash_lists_all_commands() {
        let items = compute_completions("/", &sample_ctx());
        assert_eq!(items.len(), SLASH_COMMANDS.len());
        assert_eq!(items[0].insert, "/help");
    }

    #[test]
    fn prefix_ranks_before_substring() {
        let items = compute_completions("/sk", &sample_ctx());
        assert_eq!(items[0].insert, "/skills");
        assert_eq!(items[1].insert, "/skill");
        assert!(items[1].append_space);
        assert!(!items[0].append_space);
    }

    #[test]
    fn completes_skill_model_mode_and_session_args() {
        let ctx = sample_ctx();
        let sk = compute_completions("/skill ru", &ctx);
        assert_eq!(sk.len(), 1);
        assert_eq!(sk[0].insert, "/skill rust-craft");

        let md = compute_completions("/model qw", &ctx);
        assert_eq!(md.len(), 1);
        assert_eq!(md[0].insert, "/model Qwen3-1.7B-4bit");

        let mo = compute_completions("/mode y", &ctx);
        assert_eq!(mo.len(), 1);
        assert_eq!(mo[0].insert, "/mode yolo");

        let ld = compute_completions("/load ref", &ctx);
        assert_eq!(ld.len(), 1);
        assert_eq!(ld[0].insert, "/load refactor");

        let sw = compute_completions("/swarm bo", &ctx);
        assert_eq!(sw.len(), 1);
        assert_eq!(sw[0].insert, "/swarm board");

        let swp = compute_completions("/swarm au", &ctx);
        assert_eq!(swp.len(), 1);
        assert_eq!(swp[0].insert, "/swarm audit");
    }

    #[test]
    fn completes_profile_and_plan_args() {
        let ctx = sample_ctx();

        let all_profiles = compute_completions("/profile ", &ctx);
        let profile_cmds: Vec<&str> = all_profiles.iter().map(|i| i.insert.as_str()).collect();
        assert_eq!(profile_cmds, vec!["/profile minimal", "/profile coding", "/profile full"]);
        assert!(all_profiles.iter().all(|i| i.auto_submit && !i.append_space));

        let cod = compute_completions("/profile co", &ctx);
        assert_eq!(cod.len(), 1);
        assert_eq!(cod[0].insert, "/profile coding");

        let all_plans = compute_completions("/plan ", &ctx);
        let plan_cmds: Vec<&str> = all_plans.iter().map(|i| i.insert.as_str()).collect();
        assert_eq!(plan_cmds, vec!["/plan on", "/plan off", "/plan approve"]);
        assert!(all_plans.iter().all(|i| i.auto_submit && !i.append_space));

        let app = compute_completions("/plan ap", &ctx);
        assert_eq!(app.len(), 1);
        assert_eq!(app[0].insert, "/plan approve");

        assert_eq!(inline_arg_hint("/profile "), Some("<minimal|coding|full>"));
        assert_eq!(inline_arg_hint("/plan "), Some("[on|off|approve]"));
    }

    #[test]
    fn exit_prefix_matches_exit_not_help() {
        let items = compute_completions("/e", &sample_ctx());
        assert_eq!(items.first().map(|i| i.insert.as_str()), Some("/exit"));
    }

    #[test]
    fn non_slash_returns_empty() {
        assert!(compute_completions("hello /help", &sample_ctx()).is_empty());
    }

    #[test]
    fn inline_hints_appear_after_space() {
        assert_eq!(inline_arg_hint("/model "), Some("<name>"));
        assert_eq!(inline_arg_hint("/mode "), Some("<ask|auto|yolo>"));
        assert_eq!(inline_arg_hint("/model q"), None);
    }

    #[test]
    fn history_escaping_round_trips_multiline_and_strips_controls() {
        let s = "line 1\nline 2\\end\nline 3";
        let esc = escape_history_entry(s);
        assert!(!esc.contains('\n'));
        assert_eq!(unescape_history_entry(&esc), s);
        assert_eq!(unescape_history_entry("hi\x1b[31m!"), "hi[31m!");
    }

    #[test]
    fn utf8_mid_char_cursor_and_zero_width_layout_do_not_panic() {
        let ctx = sample_ctx();
        let buf = "héllo @src/ag";
        // Byte index 2 is mid-'é' (2-byte UTF-8 char).
        assert!(compute_at_completions(buf, 2, &ctx).is_none());
        let layout = compute_layout("éééééé", 3, 0, 2);
        assert!(layout.total_rows >= 1);
        assert_eq!(clamp_char_boundary("éa", 1), 0);
        assert_eq!(line_start("é\né", 1), 0);
        assert_eq!(line_end("é\né", 1), 2);
    }

    #[test]
    fn search_history_ranks_substring_over_fuzzy() {
        let hist = vec![
            "fix alpha bug".to_string(),
            "f_i_x_a".to_string(),
            "refactor parser".to_string(),
        ];
        // "fix" is an exact substring in idx 0 and only fuzzy in idx 1 (even though idx 1 is newer).
        let hits = search_history_matches(&hist, "fix");
        assert_eq!(hits, vec![0, 1]);
        // "f_i" matches only idx 1.
        let hits2 = search_history_matches(&hist, "f_i");
        assert_eq!(hits2, vec![1]);
    }

    #[test]
    fn wrapped_cursor_layout_tracks_newlines_and_wraps() {
        let layout = compute_layout("abcd\nef", 7, 12, 2);
        assert_eq!(layout.total_rows, 2);
        assert_eq!(layout.cursor_row, 1);
        assert_eq!(layout.cursor_col, 4);

        // Soft wrap test: width 12, prompt 2 => 9 chars fit before wrap at col 11.
        let wrapped = compute_layout("1234567890", 10, 12, 2);
        assert_eq!(wrapped.total_rows, 2);
        assert_eq!(wrapped.cursor_row, 1);
    }
}
