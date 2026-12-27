//! Agentic ReAct loop, permissions, context compaction, session persistence, and Ctrl+C handling.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::time::Instant;

use crate::backend::{Backend, GenerateParams};
use crate::editor::{EditorShortcut, LiveKeyGuard, poll_live_toggle};
use crate::ffi::CancelHandle;
use crate::json::Value;
use crate::markdown::StreamingMarkdown;
use crate::skills::{Skill, discover_skills, format_skills_summary, load_project_context};
use crate::swarm::{SwarmConfig, SwarmReport, SwarmSpec, default_workers_for_goal, parse_swarm_spec, run_swarm};
use crate::tasks::{
    TaskRegistry, exec_task_kill, exec_task_logs, exec_task_start, exec_task_status,
};
use crate::tool_parser::{
    Message, StreamEvent, StreamParser, ToolCall, tool_names_from_schemas,
};
use crate::tools::{
    TodoItem, ToolProfile, execute_tool_with_cancel, is_mutating_tool, is_network_tool,
    is_test_tool, preview_tool_action, resolve_tool_path, tool_schemas_for_profile, tool_summary,
};
use crate::ui::{PermissionReply, Spinner, ThinkDisplay, ThinkMode, Ui};

const MAX_CANCEL_SLOTS: usize = 16;

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static IN_SIGNAL_HANDLER: AtomicUsize = AtomicUsize::new(0);
static CANCEL_PTRS: [AtomicUsize; MAX_CANCEL_SLOTS] =
    [const { AtomicUsize::new(0) }; MAX_CANCEL_SLOTS];
static CANCEL_FNS: [AtomicUsize; MAX_CANCEL_SLOTS] =
    [const { AtomicUsize::new(0) }; MAX_CANCEL_SLOTS];

#[cfg(unix)]
unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

const SIGINT: i32 = 2;

extern "C" fn on_sigint(_sig: i32) {
    IN_SIGNAL_HANDLER.fetch_add(1, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    for i in 0..MAX_CANCEL_SLOTS {
        let ptr = CANCEL_PTRS[i].load(Ordering::Acquire);
        let faddr = CANCEL_FNS[i].load(Ordering::Acquire);
        if ptr != 0 && faddr != 0 {
            let f: unsafe extern "C" fn(*mut std::ffi::c_void) =
                unsafe { std::mem::transmute(faddr) };
            unsafe {
                f(ptr as *mut std::ffi::c_void);
            }
        }
    }
    IN_SIGNAL_HANDLER.fetch_sub(1, Ordering::Release);
}

pub fn install_sigint_handler() {
    unsafe {
        signal(SIGINT, on_sigint);
    }
}

pub fn is_cancel_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::Relaxed)
}

pub fn cancel_flag() -> &'static AtomicBool {
    &CANCEL_REQUESTED
}

fn reset_cancel() {
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
}

/// Async-signal-safe RAII slot registering a native `metal-lm` cancel handle.
/// Safe for concurrent use by parent + swarm worker threads.
pub struct CancelGuard {
    slot: Option<usize>,
}

impl CancelGuard {
    pub fn enter(handle: Option<CancelHandle>) -> Self {
        let Some(h) = handle else {
            return Self { slot: None };
        };
        let (ptr, f) = h.as_raw_parts();
        let faddr = f as usize;
        for i in 0..MAX_CANCEL_SLOTS {
            if CANCEL_PTRS[i]
                .compare_exchange(0, ptr, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                CANCEL_FNS[i].store(faddr, Ordering::Release);
                return Self { slot: Some(i) };
            }
        }
        Self { slot: None }
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(i) = self.slot {
            CANCEL_FNS[i].store(0, Ordering::Release);
            CANCEL_PTRS[i].store(0, Ordering::Release);
            fence(Ordering::SeqCst);
            // Wait for any in-flight SIGINT handler on another thread to finish
            // reading slots before the caller can drop/free the native Session.
            while IN_SIGNAL_HANDLER.load(Ordering::Acquire) != 0 {
                std::hint::spin_loop();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAction {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Ask,
    Auto,
    Yolo,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Ask => "ask",
            PermissionMode::Auto => "auto",
            PermissionMode::Yolo => "yolo",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(PermissionMode::Ask),
            "auto" => Some(PermissionMode::Auto),
            "yolo" | "yes" | "all" => Some(PermissionMode::Yolo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub path: PathBuf,
    pub display_path: String,
    pub previous: Option<Vec<u8>>, // None means file was newly created by write_file
}

const MAX_UNDO_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;
const MAX_AT_MENTION_READ_BYTES: u64 = 256 * 1024;

fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp, data).map_err(|e| e.to_string())?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ToolTraceEntry {
    pub name: String,
    pub summary: String,
    pub content: String,
    pub preview: String,
    pub is_error: bool,
    pub elapsed_ms: u64,
}

pub struct AgentConfig {
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_k: u32,
    pub top_p: f32,
    pub repeat_penalty: f32,
    pub max_steps: usize,
    pub think_mode: ThinkMode,
    pub tools_expanded: bool,
    pub auto_compact_pct: u32,
    pub deny_tools: HashSet<String>,
    pub mode: PermissionMode,
    pub profile: ToolProfile,
    pub plan_mode: bool,
    pub system_override: Option<String>,
    pub show_stats: bool,
    pub swarm: SwarmConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_tokens: 1024,
            temperature: 0.3,
            top_k: 40,
            top_p: 0.9,
            repeat_penalty: 1.05,
            max_steps: 12,
            think_mode: ThinkMode::Compact,
            tools_expanded: false,
            auto_compact_pct: 82,
            deny_tools: HashSet::new(),
            mode: PermissionMode::Ask,
            profile: ToolProfile::Coding,
            plan_mode: false,
            system_override: None,
            show_stats: true,
            swarm: SwarmConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextBreakdown {
    pub system_tokens: usize,
    pub tools_tokens: usize,
    pub history_tokens: usize,
    pub total_tokens: usize,
    pub max_ctx: usize,
}

impl ContextBreakdown {
    pub fn pct(&self) -> f64 {
        if self.max_ctx == 0 {
            0.0
        } else {
            (self.total_tokens as f64 / self.max_ctx as f64) * 100.0
        }
    }
}

pub struct Agent {
    pub backend: Backend,
    pub config: AgentConfig,
    pub cwd: PathBuf,
    pub skills: Vec<Skill>,
    pub tools_json: Vec<Value>,
    pub messages: Vec<Message>,
    pub todos: Vec<TodoItem>,
    pub tasks: TaskRegistry,
    pub allowed_tools: HashSet<String>,
    pub last_swarm: Option<SwarmReport>,
    pub undo_stack: Vec<UndoEntry>,
    pub last_assistant_message: String,
    pub last_turn_thinking: Vec<String>,
    pub last_turn_tools: Vec<ToolTraceEntry>,
    pub total_turns: u64,
    pub next_call_num: usize,
    pub base_seed: u64,
}

impl Agent {
    pub fn new(backend: Backend, config: AgentConfig, cwd: PathBuf) -> Self {
        let skills = discover_skills(&cwd);
        let tools_json = tool_schemas_for_profile(config.profile, config.swarm.enabled);
        let sys = build_system_prompt(
            &cwd,
            &skills,
            config.system_override.as_deref(),
            &tools_json,
        );
        let messages = vec![Message::system(sys)];
        Self {
            backend,
            config,
            cwd,
            skills,
            tools_json,
            messages,
            todos: Vec::new(),
            tasks: TaskRegistry::new(),
            allowed_tools: HashSet::new(),
            last_swarm: None,
            undo_stack: Vec::new(),
            last_assistant_message: String::new(),
            last_turn_thinking: Vec::new(),
            last_turn_tools: Vec::new(),
            total_turns: 0,
            next_call_num: 1,
            base_seed: 42,
        }
    }

    pub fn toggle_think_shortcut(&mut self, ui: &Ui) {
        self.config.think_mode = match self.config.think_mode {
            ThinkMode::Full => ThinkMode::Compact,
            ThinkMode::Compact | ThinkMode::Off => ThinkMode::Full,
        };
        if self.config.think_mode == ThinkMode::Full {
            if self.last_turn_thinking.is_empty() {
                ui.print_info("Thinking display: full (no thinking recorded on last turn).");
            } else {
                ui.print_info("Thinking display: full (ctrl+t to collapse)");
                for block in &self.last_turn_thinking {
                    ui.print_think_block(block);
                }
            }
        } else {
            ui.print_info("Thinking display: compact (ctrl+t to expand)");
        }
    }

    pub fn toggle_tools_shortcut(&mut self, ui: &Ui) {
        self.config.tools_expanded = !self.config.tools_expanded;
        let state = if self.config.tools_expanded {
            "expanded"
        } else {
            "compact"
        };
        if self.last_turn_tools.is_empty() {
            ui.print_info(&format!("Tool output: {state} (no tool calls on last turn)."));
            return;
        }
        ui.print_info(&format!(
            "Tool output: {state} ({} call{} from last turn · ctrl+o to toggle)",
            self.last_turn_tools.len(),
            if self.last_turn_tools.len() == 1 { "" } else { "s" }
        ));
        for entry in &self.last_turn_tools {
            ui.print_tool_call(&entry.name, &entry.summary);
            ui.print_tool_result_ex(
                &entry.preview,
                Some(&entry.content),
                entry.is_error,
                Some(entry.elapsed_ms),
                self.config.tools_expanded,
            );
        }
        println!();
    }

    pub fn set_swarm_enabled(&mut self, enabled: bool) {
        self.config.swarm.enabled = enabled;
        self.tools_json = tool_schemas_for_profile(self.config.profile, enabled);
        self.reload_system_prompt();
    }

    pub fn set_profile(&mut self, profile: ToolProfile) {
        self.config.profile = profile;
        self.tools_json = tool_schemas_for_profile(profile, self.config.swarm.enabled);
        self.reload_system_prompt();
    }

    pub fn set_plan_mode(&mut self, enabled: bool) {
        self.config.plan_mode = enabled;
    }

    pub fn run_swarm_command(&mut self, goal: &str, ui: &Ui) -> SwarmReport {
        let spec = default_workers_for_goal(goal);
        self.run_swarm_spec(spec, ui)
    }

    pub fn run_swarm_spec(&mut self, spec: SwarmSpec, ui: &Ui) -> SwarmReport {
        reset_cancel();
        let goal_label = spec.goal.clone();
        let mut run_cfg = self.config.swarm.clone();
        run_cfg.allow_network = !self.config.plan_mode
            && matches!(self.config.mode, PermissionMode::Yolo);
        let report = run_swarm(
            &self.backend,
            &spec,
            &run_cfg,
            &self.cwd,
            &self.skills,
            self.config.temperature,
            self.config.top_k,
            self.config.top_p,
            self.config.repeat_penalty,
            self.base_seed.wrapping_add(self.total_turns.wrapping_mul(17)),
            false,
            Some(ui),
        );
        self.last_swarm = Some(report.clone());
        self.messages.push(Message::user(format!(
            "A read-only subagent swarm investigated: {goal_label}\n\n{}\n\n\
             Keep these findings in mind for my next instructions.",
            report.format_for_agent()
        )));
        report
    }

    pub fn undo_last_n(&mut self, count: usize) -> Result<Vec<String>, String> {
        if self.undo_stack.is_empty() {
            return Err("Nothing to undo from this session.".to_string());
        }
        let n = count.max(1).min(self.undo_stack.len());
        let mut results = Vec::new();
        for _ in 0..n {
            let Some(entry) = self.undo_stack.pop() else {
                break;
            };
            match entry.previous {
                Some(prev) => {
                    atomic_write_bytes(&entry.path, &prev)
                        .map_err(|e| format!("Failed to restore {}: {e}", entry.display_path))?;
                    results.push(format!("Reverted {}", entry.display_path));
                }
                None => {
                    if entry.path.exists() {
                        fs::remove_file(&entry.path)
                            .map_err(|e| format!("Failed to remove {}: {e}", entry.display_path))?;
                    }
                    results.push(format!("Removed newly created file {}", entry.display_path));
                }
            }
        }
        Ok(results)
    }

    /// Estimates token usage across system prompt, tool schemas, and conversation messages.
    pub fn context_breakdown(&self) -> ContextBreakdown {
        let approx = |chars: usize| chars.div_ceil(4);
        let system_tokens = self
            .messages
            .first()
            .filter(|m| m.role == "system")
            .map(|m| approx(m.content.len()))
            .unwrap_or(0);
        let tools_chars: usize = self
            .tools_json
            .iter()
            .map(|t| t.to_json_string().len())
            .sum();
        let tools_tokens = approx(tools_chars);
        let history_chars: usize = self
            .messages
            .iter()
            .skip(usize::from(
                self.messages.first().is_some_and(|m| m.role == "system"),
            ))
            .map(|m| m.content.len() + 16)
            .sum();
        let history_tokens = approx(history_chars);
        let total_tokens = system_tokens + tools_tokens + history_tokens;
        ContextBreakdown {
            system_tokens,
            tools_tokens,
            history_tokens,
            total_tokens,
            max_ctx: self.backend.meta().max_ctx as usize,
        }
    }

    /// Pops the most recent user turn (and any subsequent assistant/tool messages) and returns its prompt.
    pub fn pop_last_turn(&mut self) -> Option<String> {
        let user_pos = self.messages.iter().rposition(|m| m.role == "user")?;
        if user_pos == 0 {
            return None;
        }
        let prompt = self.messages[user_pos].content.clone();
        self.messages.truncate(user_pos);
        self.backend.reset();
        Some(prompt)
    }

    /// Exports the current conversation as clean Markdown.
    pub fn export_markdown(&self, target_path: Option<&str>) -> Result<PathBuf, String> {
        let path = if let Some(raw) = target_path {
            resolve_tool_path(raw, &self.cwd)
        } else {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            self.cwd
                .join(".velox")
                .join("exports")
                .join(format!("session-{ts}.md"))
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = format!(
            "# velox session export\n\n- Model: `{}`\n- Messages: {}\n\n---\n\n",
            self.backend.meta().model_name,
            self.messages.len()
        );
        for m in &self.messages {
            if m.role == "system" {
                continue;
            }
            let heading = match m.role.as_str() {
                "user" => "## User",
                "assistant" => "## Assistant",
                "tool" => "## Tool Result",
                other => other,
            };
            out.push_str(&format!("{heading}\n\n{}\n\n", m.content.trim()));
        }
        atomic_write_bytes(&path, out.as_bytes())?;
        Ok(path)
    }

    pub fn reload_system_prompt(&mut self) {
        self.skills = discover_skills(&self.cwd);
        let sys = build_system_prompt(
            &self.cwd,
            &self.skills,
            self.config.system_override.as_deref(),
            &self.tools_json,
        );
        if let Some(first) = self.messages.first_mut()
            && first.role == "system"
        {
            first.content = sys;
        } else {
            self.messages.insert(0, Message::system(sys));
        }
        self.backend.reset();
    }

    pub fn reset(&mut self) {
        let sys = build_system_prompt(
            &self.cwd,
            &self.skills,
            self.config.system_override.as_deref(),
            &self.tools_json,
        );
        self.messages = vec![Message::system(sys)];
        self.todos.clear();
        self.backend.reset();
    }

    /// Compacts older tool outputs and trims history so small local models stay within `max_ctx`.
    pub fn compact(&mut self) -> (usize, usize) {
        let before_chars: usize = self.messages.iter().map(|m| m.content.len()).sum();
        let keep_tail = 6usize;
        if self.messages.len() > keep_tail + 1 {
            let cut_end = self.messages.len() - keep_tail;
            for msg in &mut self.messages[1..cut_end] {
                if msg.role == "tool" && msg.content.len() > 240 {
                    let preview: String = msg.content.chars().take(180).collect();
                    msg.content = format!("{preview}\n[...compacted...]");
                } else if msg.role == "assistant" && msg.content.len() > 600 {
                    let preview: String = msg.content.chars().take(400).collect();
                    msg.content = format!("{preview}\n[...compacted...]");
                }
            }
        }
        self.backend.reset();
        let after_chars: usize = self.messages.iter().map(|m| m.content.len()).sum();
        (before_chars, after_chars)
    }

    pub fn activate_skill(&mut self, name: &str) -> Result<String, String> {
        let needle = name.trim().to_lowercase();
        let Some(skill) = self
            .skills
            .iter()
            .find(|s| s.name.to_lowercase() == needle)
            .cloned()
        else {
            return Err(format!("Skill '{name}' not found."));
        };
        self.messages.push(Message::user(format!(
            "Please activate and follow the `{}` skill instructions:\n\n# Skill: {}\n{}",
            skill.name, skill.name, skill.body
        )));
        Ok(skill.name)
    }

    pub fn run_turn(&mut self, user_input: &str, ui: &Ui) -> Result<String, String> {
        reset_cancel();
        self.last_turn_thinking.clear();
        self.last_turn_tools.clear();
        let (expanded_input, attached) = expand_at_mentions(user_input, &self.cwd);
        if !attached.is_empty() {
            ui.print_info(&format!("Attached context: {}", attached.join(", ")));
        }
        self.messages.push(Message::user(expanded_input));
        let mut final_text = String::new();
        let mut last_sig: Option<String> = None;
        let mut repeat_count: usize = 0;

        for step in 0..self.config.max_steps {
            // Auto-compact context before hitting the local model's KV ceiling.
            if self.config.auto_compact_pct > 0 {
                let threshold = self.config.auto_compact_pct as f64;
                let live_pct = self
                    .backend
                    .telemetry()
                    .map(|t| t.kv_pct())
                    .unwrap_or_else(|| self.context_breakdown().pct());
                if live_pct >= threshold && self.messages.len() > 8 {
                    let (before, after) = self.compact();
                    if after < before {
                        ui.print_info(&format!(
                            "Auto-compacted context ({live_pct:.0}% >= {}%): {before} -> {after} chars",
                            self.config.auto_compact_pct
                        ));
                    }
                }
            }
            self.total_turns += 1;
            let params = GenerateParams {
                max_tokens: self.config.max_tokens,
                temperature: self.config.temperature,
                top_k: self.config.top_k,
                top_p: self.config.top_p,
                repeat_penalty: self.config.repeat_penalty,
                seed: self.base_seed.wrapping_add(self.total_turns),
                stop_sequences: vec![
                    "<|im_end|>".to_string(),
                    "<|eot_id|>".to_string(),
                    "<end_of_turn>".to_string(),
                ],
            };

            let _guard = CancelGuard::enter(self.backend.native_cancel_handle());
            let mut parser = StreamParser::new(self.next_call_num)
                .with_known_tools(tool_names_from_schemas(&self.tools_json));
            let mut assistant_text = String::new();
            let mut step_thinking = String::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut in_think = false;
            let mut started_text = false;
            let mut spinner = Some(Spinner::start(ui, "thinking"));
            let mut think_display = ThinkDisplay::new(self.config.think_mode, ui);
            let mut md = StreamingMarkdown::new(ui.color, ui.current_width());
            let mut live_think_mode = self.config.think_mode;
            let mut live_tools_expanded = self.config.tools_expanded;

            let mut handle_events = |events: Vec<StreamEvent>,
                                     spinner: &mut Option<Spinner>,
                                     think_display: &mut ThinkDisplay,
                                     in_think: &mut bool| {
                for ev in events {
                    match ev {
                        StreamEvent::ThinkStart => {
                            if let Some(mut sp) = spinner.take() {
                                sp.stop();
                            }
                            *in_think = true;
                            think_display.start();
                        }
                        StreamEvent::Think(t) => {
                            step_thinking.push_str(&t);
                            think_display.delta(&t);
                        }
                        StreamEvent::ThinkEnd => {
                            if *in_think {
                                think_display.end();
                            }
                            *in_think = false;
                        }
                        StreamEvent::Text(t) => {
                            if !started_text && !t.trim().is_empty() {
                                if let Some(mut sp) = spinner.take() {
                                    sp.stop();
                                }
                                ui.print_assistant_start();
                                started_text = true;
                            }
                            if started_text {
                                md.set_width(ui.current_width());
                                let styled = md.push(&t);
                                if !styled.is_empty() {
                                    ui.print_assistant_raw(&styled);
                                }
                            }
                            assistant_text.push_str(&t);
                        }
                        StreamEvent::ToolCall(tc) => {
                            if let Some(mut sp) = spinner.take() {
                                sp.stop();
                            }
                            tool_calls.push(tc);
                        }
                    }
                }
            };

            let stats = {
                let _live_keys = LiveKeyGuard::enter(ui.is_tty);
                self.backend.generate(
                    &self.messages,
                    &self.tools_json,
                    &params,
                    &CANCEL_REQUESTED,
                    |chunk| {
                        if let Some(sc) = poll_live_toggle() {
                            match sc {
                                EditorShortcut::ToggleThink => {
                                    live_think_mode = match live_think_mode {
                                        ThinkMode::Full => ThinkMode::Compact,
                                        ThinkMode::Compact | ThinkMode::Off => ThinkMode::Full,
                                    };
                                    think_display.set_mode(live_think_mode, in_think);
                                }
                                EditorShortcut::ToggleTools => {
                                    live_tools_expanded = !live_tools_expanded;
                                }
                            }
                        }
                        let evs = parser.feed(chunk);
                        handle_events(evs, &mut spinner, &mut think_display, &mut in_think);
                        !CANCEL_REQUESTED.load(Ordering::Relaxed)
                    },
                )
            };
            self.config.think_mode = live_think_mode;
            self.config.tools_expanded = live_tools_expanded;
            if let Some(mut sp) = spinner.take() {
                sp.stop();
            }
            let stats = stats?;
            handle_events(parser.finalize(), &mut spinner, &mut think_display, &mut in_think);
            if !step_thinking.trim().is_empty() {
                self.last_turn_thinking.push(step_thinking.trim().to_string());
            }
            if started_text {
                let tail = md.finish();
                if !tail.is_empty() {
                    ui.print_assistant_raw(&tail);
                }
            }
            self.next_call_num += tool_calls.len();

            if self.config.show_stats && (started_text || !tool_calls.is_empty()) {
                let mut parts = Vec::new();
                if stats.decode_tok_per_s() > 0.0 {
                    parts.push(format!("{:.1} tok/s", stats.decode_tok_per_s()));
                }
                if stats.ttft_ms > 0.0 {
                    parts.push(format!("ttft {:.0} ms", stats.ttft_ms));
                }
                if stats.prompt_tokens > 0 {
                    parts.push(format!(
                        "cache {:.0}% ({}/{})",
                        stats.cache_hit_pct(),
                        stats.cached_prefix_tokens,
                        stats.prompt_tokens
                    ));
                }
                if step > 0 {
                    parts.push(format!("step {}/{}", step + 1, self.config.max_steps));
                }
                if stats.stop_reason == "cancelled" {
                    parts.push("cancelled".to_string());
                }
                if !parts.is_empty() {
                    ui.print_stats_footer(&parts.join(" · "));
                }
            } else if started_text {
                println!();
            }

            let trimmed_text = assistant_text.trim().to_string();
            self.messages
                .push(Message::assistant(trimmed_text.clone(), tool_calls.clone()));
            if !trimmed_text.is_empty() {
                self.last_assistant_message = trimmed_text.clone();
                final_text = trimmed_text;
            }

            if stats.stop_reason == "cancelled" || CANCEL_REQUESTED.load(Ordering::Relaxed) {
                ui.print_warn("Generation cancelled.");
                break;
            }

            if tool_calls.is_empty() {
                break;
            }

            for tc in tool_calls {
                if is_cancel_requested() {
                    ui.print_warn("Generation cancelled.");
                    break;
                }
                let summary = tool_summary(&tc.name, &tc.arguments);
                ui.print_tool_call(&tc.name, &summary);

                // Loop/stall guard for small local models repeating identical calls.
                let call_sig = format!("{}:{}", tc.name, tc.arguments.to_json_string());
                if last_sig.as_deref() == Some(&call_sig) {
                    repeat_count += 1;
                } else {
                    last_sig = Some(call_sig);
                    repeat_count = 1;
                }
                if repeat_count >= 3 {
                    let nudge = format!(
                        "Loop guard: you already called `{}` with identical arguments {} times in a row. \
                         Do NOT repeat this exact call; use the previous output above or choose a different approach.",
                        tc.name, repeat_count
                    );
                    ui.print_tool_result_timed(&nudge, true, None);
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, nudge));
                    continue;
                }

                // Config deny_tools enforcement.
                if self.config.deny_tools.contains(&tc.name) {
                    let msg = format!("Tool '{}' is blocked by deny_tools in config.", tc.name);
                    ui.print_tool_result_timed(&msg, true, None);
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, msg));
                    continue;
                }

                // Read-only Plan Mode blocks mutating and network tools (except `browser status`).
                if self.config.plan_mode
                    && (is_mutating_tool(&tc.name)
                        || (is_network_tool(&tc.name)
                            && !(tc.name == "browser" && summary.trim() == "status")))
                {
                    let msg = format!(
                        "Blocked '{}' because Plan Mode is active (read-only/offline). Propose a concise plan or call `ask_user` to clarify, then wait for the user to run `/plan approve`.",
                        tc.name
                    );
                    ui.print_tool_result_timed(&msg, true, None);
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, msg));
                    continue;
                }

                if tc.name == "swarm_run" {
                    let sw_start = Instant::now();
                    let content = self.exec_swarm_tool(&tc.arguments, ui);
                    let _ = sw_start.elapsed();
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, content));
                    continue;
                }

                if tc.name == "ask_user" {
                    let question = tc.arguments.get_str("question").unwrap_or("").trim();
                    let options: Vec<String> = tc
                        .arguments
                        .get("options")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let tool_start = Instant::now();
                    let (content, preview, is_err) = if question.is_empty() {
                        (
                            "ERROR: missing required parameter 'question'".to_string(),
                            "missing required parameter 'question'".to_string(),
                            true,
                        )
                    } else {
                        match ui.ask_user_prompt(question, &options) {
                            Some(ans) => (ans.clone(), format!("answered: {ans}"), false),
                            None => {
                                let msg = "User cancelled / skipped the question.".to_string();
                                (msg.clone(), msg, false)
                            }
                        }
                    };
                    let elapsed_ms = tool_start.elapsed().as_millis() as u64;
                    self.last_turn_tools.push(ToolTraceEntry {
                        name: tc.name.clone(),
                        summary: summary.clone(),
                        content: content.clone(),
                        preview: preview.clone(),
                        is_error: is_err,
                        elapsed_ms,
                    });
                    ui.print_tool_result_ex(
                        &preview,
                        Some(&content),
                        is_err,
                        Some(elapsed_ms),
                        self.config.tools_expanded,
                    );
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, content));
                    continue;
                }

                if matches!(
                    tc.name.as_str(),
                    "task_start" | "task_status" | "task_logs" | "task_kill"
                ) {
                    if matches!(tc.name.as_str(), "task_start" | "task_kill")
                        && !self.check_permission(&tc.name, &summary, None, ui)
                    {
                        let msg = "User denied permission to run this tool.".to_string();
                        ui.print_tool_result_timed(&msg, true, None);
                        self.messages
                            .push(Message::tool_result(&tc.id, &tc.name, msg));
                        continue;
                    }
                    let tool_start = Instant::now();
                    let outcome = match tc.name.as_str() {
                        "task_start" => exec_task_start(&self.tasks, &tc.arguments, &self.cwd),
                        "task_status" => exec_task_status(&self.tasks, &tc.arguments),
                        "task_logs" => exec_task_logs(&self.tasks, &tc.arguments),
                        "task_kill" => exec_task_kill(&self.tasks, &tc.arguments),
                        _ => unreachable!(),
                    };
                    let elapsed_ms = tool_start.elapsed().as_millis() as u64;
                    self.last_turn_tools.push(ToolTraceEntry {
                        name: tc.name.clone(),
                        summary: summary.clone(),
                        content: outcome.content.clone(),
                        preview: outcome.preview.clone(),
                        is_error: outcome.is_error,
                        elapsed_ms,
                    });
                    ui.print_tool_result_ex(
                        &outcome.preview,
                        Some(&outcome.content),
                        outcome.is_error,
                        Some(elapsed_ms),
                        self.config.tools_expanded,
                    );
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, outcome.content));
                    continue;
                }

                let preview = preview_tool_action(&tc.name, &tc.arguments, &self.cwd);
                let approved = self.check_permission(&tc.name, &summary, preview.as_deref(), ui);
                if !approved {
                    let msg = "User denied permission to run this tool.".to_string();
                    ui.print_tool_result_timed(&msg, true, None);
                    self.messages
                        .push(Message::tool_result(&tc.id, &tc.name, msg));
                    continue;
                }

                // Snapshot file contents before edit_file / multi_edit / write_file for /undo.
                let undo_candidate = if matches!(tc.name.as_str(), "edit_file" | "multi_edit" | "write_file") {
                    tc.arguments.get_str("path").and_then(|raw| {
                        let resolved = resolve_tool_path(raw, &self.cwd);
                        if !resolved.exists() {
                            Some(UndoEntry {
                                path: resolved,
                                display_path: raw.to_string(),
                                previous: None,
                            })
                        } else {
                            let meta = fs::metadata(&resolved).ok()?;
                            if !meta.is_file() || meta.len() > MAX_UNDO_SNAPSHOT_BYTES {
                                return None;
                            }
                            let prev = fs::read(&resolved).ok()?;
                            Some(UndoEntry {
                                path: resolved,
                                display_path: raw.to_string(),
                                previous: Some(prev),
                            })
                        }
                    })
                } else {
                    None
                };

                let tool_start = Instant::now();
                let outcome = execute_tool_with_cancel(
                    &tc.name,
                    &tc.arguments,
                    &self.cwd,
                    &self.skills,
                    &mut self.todos,
                    Some(&CANCEL_REQUESTED),
                );
                let elapsed_ms = tool_start.elapsed().as_millis() as u64;
                if !outcome.is_error
                    && let Some(entry) = undo_candidate
                {
                    self.undo_stack.push(entry);
                }
                self.last_turn_tools.push(ToolTraceEntry {
                    name: tc.name.clone(),
                    summary: summary.clone(),
                    content: outcome.content.clone(),
                    preview: outcome.preview.clone(),
                    is_error: outcome.is_error,
                    elapsed_ms,
                });
                ui.print_tool_result_ex(
                    &outcome.preview,
                    Some(&outcome.content),
                    outcome.is_error,
                    Some(elapsed_ms),
                    self.config.tools_expanded,
                );
                self.messages
                    .push(Message::tool_result(&tc.id, &tc.name, outcome.content));
            }
        }

        Ok(final_text)
    }

    fn exec_swarm_tool(&mut self, args: &Value, ui: &Ui) -> String {
        if !self.config.swarm.enabled {
            let msg = "Swarm mode is currently disabled (/swarm on to enable).".to_string();
            ui.print_tool_result(&msg, true);
            return format!("ERROR: {msg}");
        }

        let mut spec = match parse_swarm_spec(args, self.config.swarm.max_workers) {
            Ok(s) => s,
            Err(e) => {
                ui.print_tool_result(&e, true);
                return format!("ERROR: {e}");
            }
        };

        // Plan Mode is strictly read-only: downgrade any mutating swarm workers.
        if self.config.plan_mode && spec.workers.iter().any(|w| !w.read_only) {
            ui.print_warn(
                "Plan Mode is active (read-only); running swarm workers read-only until `/plan approve`.",
            );
            for w in &mut spec.workers {
                w.read_only = true;
            }
        }

        // Pre-authorize any mutating workers on the main thread before spawning threads
        // so stdin permission prompts never interleave.
        let mut allow_bash_for_mutating = false;
        let has_mutating = spec.workers.iter().any(|w| !w.read_only);
        if has_mutating {
            match self.config.mode {
                PermissionMode::Yolo => {
                    allow_bash_for_mutating = true;
                }
                PermissionMode::Auto => {
                    allow_bash_for_mutating = false;
                }
                PermissionMode::Ask => {
                    if self.allowed_tools.contains("swarm_write") {
                        allow_bash_for_mutating = true;
                    } else {
                        let names: Vec<&str> = spec
                            .workers
                            .iter()
                            .filter(|w| !w.read_only)
                            .map(|w| w.name.as_str())
                            .collect();
                        let detail = format!(
                            "Allow workspace edits for swarm worker(s): {}",
                            names.join(", ")
                        );
                        match ui.confirm_tool("swarm_run", &detail, None) {
                            PermissionReply::AllowOnce => {
                                allow_bash_for_mutating = true;
                            }
                            PermissionReply::AlwaysAllowTool => {
                                self.allowed_tools.insert("swarm_write".to_string());
                                allow_bash_for_mutating = true;
                            }
                            PermissionReply::SwitchYolo => {
                                self.config.mode = PermissionMode::Yolo;
                                ui.print_info("Switched to yolo mode for this session.");
                                allow_bash_for_mutating = true;
                            }
                            PermissionReply::Deny => {
                                ui.print_warn(
                                    "Denied workspace writes; running swarm workers read-only.",
                                );
                                for w in &mut spec.workers {
                                    w.read_only = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut run_cfg = self.config.swarm.clone();
        run_cfg.allow_network = !self.config.plan_mode
            && matches!(self.config.mode, PermissionMode::Yolo);
        let report = run_swarm(
            &self.backend,
            &spec,
            &run_cfg,
            &self.cwd,
            &self.skills,
            self.config.temperature,
            self.config.top_k,
            self.config.top_p,
            self.config.repeat_penalty,
            self.base_seed.wrapping_add(self.total_turns.wrapping_mul(31)),
            allow_bash_for_mutating,
            Some(ui),
        );
        self.last_swarm = Some(report.clone());
        let _ = report.has_errors();
        report.format_for_agent()
    }

    /// Pure permission policy decision used by `check_permission()` and unit tests.
    ///
    /// - `web_search` and `web_fetch` always require explicit user confirmation (`Ask`) in
    ///   `Ask` and `Auto` modes (never auto-allowed, and not bypassed by `allowed_tools`),
    ///   and are denied in read-only `plan_mode`. Only explicit `Yolo` mode (`-y`/`--yolo`)
    ///   skips the prompt.
    pub fn permission_decision(&self, tool_name: &str, detail: &str) -> PermissionAction {
        if self.config.deny_tools.contains(tool_name) {
            return PermissionAction::Deny;
        }
        let is_browser_status = tool_name == "browser" && detail.trim() == "status";
        if self.config.plan_mode
            && (is_mutating_tool(tool_name)
                || (is_network_tool(tool_name) && !is_browser_status))
        {
            return PermissionAction::Deny;
        }
        if !is_mutating_tool(tool_name) && !is_network_tool(tool_name) && !is_test_tool(tool_name) {
            return PermissionAction::Allow;
        }
        if is_browser_status {
            return PermissionAction::Allow;
        }
        let is_explicit_web_confirm = matches!(tool_name, "web_search" | "web_fetch");
        if !is_explicit_web_confirm && self.allowed_tools.contains(tool_name) {
            return PermissionAction::Allow;
        }
        match self.config.mode {
            PermissionMode::Yolo => PermissionAction::Allow,
            PermissionMode::Auto => {
                if is_network_tool(tool_name)
                    || matches!(tool_name, "bash" | "task_start" | "task_kill")
                {
                    PermissionAction::Ask
                } else {
                    PermissionAction::Allow
                }
            }
            PermissionMode::Ask => PermissionAction::Ask,
        }
    }

    fn check_permission(
        &mut self,
        tool_name: &str,
        detail: &str,
        preview: Option<&str>,
        ui: &Ui,
    ) -> bool {
        match self.permission_decision(tool_name, detail) {
            PermissionAction::Allow => true,
            PermissionAction::Deny => false,
            PermissionAction::Ask => {
                match ui.confirm_tool(tool_name, detail, preview) {
                    PermissionReply::AllowOnce => true,
                    PermissionReply::AlwaysAllowTool => {
                        if !matches!(tool_name, "web_search" | "web_fetch") {
                            self.allowed_tools.insert(tool_name.to_string());
                        }
                        true
                    }
                    PermissionReply::SwitchYolo => {
                        self.config.mode = PermissionMode::Yolo;
                        ui.print_info("Switched to yolo mode for this session.");
                        true
                    }
                    PermissionReply::Deny => false,
                }
            }
        }
    }

    pub fn sessions_dir() -> PathBuf {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".velox/sessions");
        }
        PathBuf::from(".velox/sessions")
    }

    pub fn save_session(&self, name: &str) -> Result<PathBuf, String> {
        let dir = Self::sessions_dir();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let clean = sanitize_session_name(name);
        let path = dir.join(format!("{clean}.json"));

        let mut root = Value::object();
        root.insert("model", Value::from(self.backend.meta().model_name.as_str()));
        root.insert("cwd", Value::from(self.cwd.display().to_string()));
        root.insert(
            "messages",
            Value::Array(self.messages.iter().map(|m| m.to_saved_value()).collect()),
        );
        atomic_write_bytes(&path, root.to_json_pretty().as_bytes())?;
        Ok(path)
    }

    pub fn load_session(&mut self, name: &str) -> Result<usize, String> {
        let clean = sanitize_session_name(name);
        let path = Self::sessions_dir().join(format!("{clean}.json"));
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        let v = Value::parse(&raw)?;
        let arr = v
            .get("messages")
            .and_then(|m| m.as_array())
            .ok_or_else(|| "session file missing messages array".to_string())?;
        let loaded: Vec<Message> = arr.iter().filter_map(Message::from_saved_value).collect();
        if loaded.is_empty() {
            return Err("session contains no messages".to_string());
        }
        let count = loaded.len();
        self.messages = loaded;
        self.backend.reset();
        Ok(count)
    }

    pub fn list_saved_sessions() -> Vec<String> {
        let Ok(entries) = fs::read_dir(Self::sessions_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("json") {
                    p.file_stem().map(|s| s.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        names
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.tasks.kill_all();
    }
}

fn sanitize_session_name(name: &str) -> String {
    let s: String = name
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_system_prompt(
    cwd: &Path,
    skills: &[Skill],
    override_text: Option<&str>,
    tools_json: &[Value],
) -> String {
    if let Some(custom) = override_text {
        return custom.to_string();
    }
    let available: HashSet<String> = tool_names_from_schemas(tools_json).into_iter().collect();
    let has = |name: &str| available.contains(name);

    let mut prompt = format!(
        "You are **velox**, a crisp, minimalist, high-craft local coding agent running on Apple Silicon via metal-lm.\n\
         Channel clarity, directness, and taste: inspect before editing, make surgical changes, verify your work, and keep answers concise.\n\n\
         Environment:\n\
         - Working directory: {}\n\
         - OS: {} ({})\n\n\
         # Accuracy & Honesty\n\
         - Prioritize accuracy over eagerness: if information cannot be found or verified from available context or tool output, say so plainly.\n\
         - Do NOT guess, assume, infer, extrapolate, or fabricate facts, numbers, dates, URLs, APIs, or live/current data.\n\
         - Never present an unverified guess as fact; clearly state what could not be found or verified.\n\
         - If a tool call fails or lacks the needed data, report the failure and what is missing instead of repeating the same call or inventing an answer.\n\n\
         # Gathering Context & Research\n\
         - Do not guess APIs, flags, versions, error causes, or external facts when you lack full context — look them up only with tools declared in `<tools>`.\n",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH
    );

    let local_tools: Vec<&str> = ["search_files", "read_file", "list_dir"]
        .into_iter()
        .filter(|t| has(t))
        .collect();
    if !local_tools.is_empty() {
        let joined = local_tools
            .iter()
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>()
            .join(" / ");
        prompt.push_str(&format!(
            "- Local first: use {joined} to inspect the workspace before assuming how code works.\n"
        ));
    }

    let mut nav_parts: Vec<String> = Vec::new();
    if has("symbol_outline") {
        nav_parts.push("`symbol_outline` to map files".to_string());
    }
    let git_tools: Vec<&str> = ["git_status", "git_diff", "git_log"]
        .into_iter()
        .filter(|t| has(t))
        .collect();
    if !git_tools.is_empty() {
        let joined = git_tools
            .iter()
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>()
            .join("/");
        nav_parts.push(format!("{joined} for repo state"));
    }
    if has("run_tests") {
        nav_parts.push("`run_tests` to verify edits".to_string());
    }
    if has("ask_user") {
        nav_parts.push("`ask_user` when requirements are ambiguous".to_string());
    }
    if !nav_parts.is_empty() {
        prompt.push_str(&format!(
            "- Code nav & verification: use {}.\n",
            nav_parts.join(", ")
        ));
    }

    let mut ext_parts: Vec<&str> = Vec::new();
    if has("web_search") {
        ext_parts.push("`web_search` to find docs, releases, specs, or current info");
    }
    if has("web_fetch") {
        ext_parts.push("`web_fetch` to read a specific URL directly");
    }
    if !ext_parts.is_empty() {
        prompt.push_str(&format!("- External info: use {}.\n", ext_parts.join("; ")));
    }
    if has("browser") {
        prompt.push_str(
            "- JS-heavy pages or visual checks: use `browser` with `action=\"snapshot\"` for rendered DOM + links (`\"screenshot\"` / `\"pdf\"` when visual output matters).\n",
        );
    }
    if has("web_search") || has("web_fetch") || has("browser") {
        prompt.push_str("- Cite source URLs/file paths for facts you retrieve, and keep queries focused.\n");
    } else {
        prompt.push_str(
            "- If a request requires live external/web data and no web tool is available in `<tools>`, say so plainly instead of inventing a tool call; note that `--profile full` enables web tools.\n",
        );
    }

    prompt.push_str(&format_skills_summary(skills));

    let ctx_files = load_project_context(cwd);
    if !ctx_files.is_empty() {
        prompt.push_str("\n\n# Project Context\n");
        for (name, content) in ctx_files {
            prompt.push_str(&format!("\n## {name}\n{content}\n"));
        }
    }

    prompt
}

/// Expands `@path` or `@path:start-end` workspace file mentions into attached context blocks.
///
/// Only files strictly within `cwd` (after canonicalization) are attached, and reads are capped
/// so mentioning huge or binary files cannot exhaust memory.
pub fn expand_at_mentions(input: &str, cwd: &Path) -> (String, Vec<String>) {
    const MAX_ATTACH_BYTES: usize = 10_000;
    let Ok(canon_cwd) = fs::canonicalize(cwd) else {
        return (input.to_string(), Vec::new());
    };
    let mut attached_labels = Vec::new();
    let mut blocks = Vec::new();

    for token in input.split_whitespace() {
        let Some(rest) = token.strip_prefix('@') else {
            continue;
        };
        let cleaned = rest.trim_end_matches([',', '.', ';', ')', ']', '"', '\'']);
        if cleaned.is_empty() || cleaned.contains('@') {
            continue;
        }
        let (raw_path, range) = match cleaned.split_once(':') {
            Some((p, r)) if r.chars().all(|c| c.is_ascii_digit() || c == '-') => (p, Some(r)),
            _ => (cleaned, None),
        };
        let path = resolve_tool_path(raw_path, cwd);
        let Ok(canon_path) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_path.starts_with(&canon_cwd) || !canon_path.is_file() {
            continue;
        }
        let Ok(file) = File::open(&canon_path) else {
            continue;
        };
        let mut raw_bytes = Vec::new();
        if file
            .take(MAX_AT_MENTION_READ_BYTES)
            .read_to_end(&mut raw_bytes)
            .is_err()
        {
            continue;
        }
        if raw_bytes[..raw_bytes.len().min(512)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&raw_bytes);
        let lines: Vec<&str> = text.lines().collect();
        let (start, end) = match range.and_then(parse_line_range) {
            Some((s, e)) => (s.clamp(1, lines.len().max(1)), e.clamp(1, lines.len().max(1))),
            None => (1, lines.len().max(1)),
        };
        let mut snippet = String::new();
        for idx in start..=end.max(start) {
            if let Some(line) = lines.get(idx - 1) {
                let row = format!("{idx:>5} | {line}\n");
                if snippet.len() + row.len() > MAX_ATTACH_BYTES {
                    snippet.push_str("[...truncated...]\n");
                    break;
                }
                snippet.push_str(&row);
            }
        }
        let label = if range.is_some() {
            format!("{raw_path}:{start}-{end}")
        } else {
            raw_path.to_string()
        };
        if !attached_labels.contains(&label) {
            attached_labels.push(label.clone());
            blocks.push(format!("### @{label}\n```\n{snippet}```"));
        }
    }

    if blocks.is_empty() {
        return (input.to_string(), Vec::new());
    }
    let combined = format!("{input}\n\n# Attached Files\n{}", blocks.join("\n\n"));
    (combined, attached_labels)
}

fn parse_line_range(raw: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = raw.split_once('-') {
        let s = a.parse::<usize>().ok()?;
        let e = b.parse::<usize>().ok()?;
        Some((s, e.max(s)))
    } else {
        let n = raw.parse::<usize>().ok()?;
        Some((n, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_at_file_and_line_range_mentions() {
        let tmp_dir = std::env::temp_dir();
        let file_path = tmp_dir.join("velox_at_mention_demo.rs");
        fs::write(&file_path, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        let prompt = "Explain @velox_at_mention_demo.rs:2-3 please";
        let (expanded, labels) = expand_at_mentions(prompt, &tmp_dir);
        assert_eq!(labels, vec!["velox_at_mention_demo.rs:2-3"]);
        assert!(expanded.contains("fn two() {}"));
        assert!(expanded.contains("fn three() {}"));
        assert!(!expanded.contains("fn one() {}"));
        let _ = fs::remove_file(&file_path);
    }

    #[test]
    fn skips_emails_and_missing_at_mentions() {
        let (expanded, labels) = expand_at_mentions("mail user@example.com or @nope.rs", Path::new("."));
        assert!(labels.is_empty());
        assert_eq!(expanded, "mail user@example.com or @nope.rs");
    }

    #[test]
    fn blocks_at_mention_path_traversal_outside_cwd() {
        let tmp_dir = std::env::temp_dir().join(format!("velox_at_jail_{}", std::process::id()));
        let sub = tmp_dir.join("workspace");
        fs::create_dir_all(&sub).unwrap();
        let secret = tmp_dir.join("secret.txt");
        fs::write(&secret, "top secret").unwrap();
        let prompt = format!("Read @../secret.txt and @{}", secret.display());
        let (expanded, labels) = expand_at_mentions(&prompt, &sub);
        assert!(labels.is_empty());
        assert!(!expanded.contains("top secret"));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn undo_restores_binary_bytes_instead_of_deleting() {
        let tmp_dir = std::env::temp_dir().join(format!("velox_undo_bin_{}", std::process::id()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let target = tmp_dir.join("blob.bin");
        let original = vec![0xFFu8, 0x00, 0xFE, 0x01];
        fs::write(&target, &original).unwrap();
        fs::write(&target, b"overwritten").unwrap();

        let backend = Backend::mock(
            std::sync::Arc::new(|_, _, _, _| {
                Err("unused".to_string())
            }),
            4096,
        );
        let mut agent = Agent::new(backend, AgentConfig::default(), tmp_dir.clone());
        agent.undo_stack.push(UndoEntry {
            path: target.clone(),
            display_path: "blob.bin".to_string(),
            previous: Some(original.clone()),
        });
        let msgs = agent.undo_last_n(1).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(fs::read(&target).unwrap(), original);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cancel_guard_enter_and_drop_is_safe() {
        let g = CancelGuard::enter(None);
        drop(g);
        assert_eq!(IN_SIGNAL_HANDLER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn sanitize_session_name_bounds_and_strips_traversal() {
        assert_eq!(sanitize_session_name("../../etc/passwd"), "etc-passwd");
        assert_eq!(sanitize_session_name("..."), "session");
        assert!(sanitize_session_name(&"a".repeat(200)).len() <= 64);
    }

    #[test]
    fn system_prompt_only_mentions_active_profile_tools_and_updates_on_switch() {
        let tmp_dir = std::env::temp_dir().join(format!("velox_sysprompt_{}", std::process::id()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let backend = Backend::mock(
            std::sync::Arc::new(|_, _, _, _| Err("unused".to_string())),
            4096,
        );
        let cfg = AgentConfig {
            profile: ToolProfile::Coding,
            ..AgentConfig::default()
        };
        let mut agent = Agent::new(backend, cfg, tmp_dir.clone());
        let coding_sys = &agent.messages[0].content;
        assert!(coding_sys.contains("# Accuracy & Honesty"));
        assert!(coding_sys.contains("Do NOT guess, assume, infer, extrapolate, or fabricate"));
        assert!(coding_sys.contains("say so plainly"));
        assert!(coding_sys.contains("`web_search`"));
        assert!(coding_sys.contains("`web_fetch`"));
        assert!(!coding_sys.contains("`browser`"));
        assert!(coding_sys.contains("`read_file`"));

        agent.set_profile(ToolProfile::Minimal);
        let min_sys = &agent.messages[0].content;
        assert!(min_sys.contains("# Accuracy & Honesty"));
        assert!(min_sys.contains("Do NOT guess, assume, infer, extrapolate, or fabricate"));
        assert!(!min_sys.contains("`web_search`"));
        assert!(!min_sys.contains("`web_fetch`"));
        assert!(!min_sys.contains("`browser`"));
        assert!(!min_sys.contains("`symbol_outline`"));
        assert!(!min_sys.contains("`git_status`"));
        assert!(min_sys.contains("--profile full"));

        agent.set_profile(ToolProfile::Full);
        let full_sys = &agent.messages[0].content;
        assert!(full_sys.contains("# Accuracy & Honesty"));
        assert!(full_sys.contains("Do NOT guess, assume, infer, extrapolate, or fabricate"));
        assert!(full_sys.contains("`web_search`"));
        assert!(full_sys.contains("`web_fetch`"));
        assert!(full_sys.contains("`browser`"));

        agent.set_plan_mode(true);
        assert!(agent.messages[0].content.contains("# Accuracy & Honesty"));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn permission_decision_guards_web_tools_across_all_modes() {
        let backend = Backend::mock(
            std::sync::Arc::new(|_, _, _, _| Err("unused".to_string())),
            4096,
        );
        let mut agent = Agent::new(backend, AgentConfig::default(), PathBuf::from("."));

        // Even if pre-listed in allowed_tools, web_search/web_fetch must still prompt.
        agent.allowed_tools.insert("web_search".to_string());
        agent.allowed_tools.insert("web_fetch".to_string());

        for mode in [PermissionMode::Ask, PermissionMode::Auto] {
            agent.config.mode = mode;
            agent.config.plan_mode = false;
            assert_eq!(
                agent.permission_decision("web_search", "weather"),
                PermissionAction::Ask
            );
            assert_eq!(
                agent.permission_decision("web_fetch", "https://example.com"),
                PermissionAction::Ask
            );
            assert_eq!(
                agent.permission_decision("browser", "snapshot https://example.com"),
                PermissionAction::Ask
            );
            assert_eq!(
                agent.permission_decision("browser", "status"),
                PermissionAction::Allow
            );
        }

        // Plan mode denies network tools (except `browser status`).
        agent.config.mode = PermissionMode::Auto;
        agent.config.plan_mode = true;
        assert_eq!(
            agent.permission_decision("web_search", "weather"),
            PermissionAction::Deny
        );
        assert_eq!(
            agent.permission_decision("web_fetch", "https://example.com"),
            PermissionAction::Deny
        );
        assert_eq!(
            agent.permission_decision("browser", "snapshot https://example.com"),
            PermissionAction::Deny
        );
        assert_eq!(
            agent.permission_decision("browser", "status"),
            PermissionAction::Allow
        );

        // Explicit Yolo mode allows unless blocked by deny_tools or plan_mode.
        agent.config.plan_mode = false;
        agent.config.mode = PermissionMode::Yolo;
        assert_eq!(
            agent.permission_decision("web_search", "weather"),
            PermissionAction::Allow
        );
        agent.config.deny_tools.insert("web_search".to_string());
        assert_eq!(
            agent.permission_decision("web_search", "weather"),
            PermissionAction::Deny
        );
    }
}
