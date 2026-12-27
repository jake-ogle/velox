//! Subagent swarm orchestration, shared message board, and structured reporting.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Instant;

use crate::agent::{CancelGuard, is_cancel_requested, cancel_flag};
use crate::backend::{Backend, GenerateParams};
use crate::json::Value;
use crate::skills::{Skill, format_skills_summary};
use crate::tool_parser::{
    Message, StreamEvent, StreamParser, ToolCall, tool_names_from_schemas,
};
use crate::tools::{
    TodoItem, ToolOutcome, execute_tool_with_cancel, is_mutating_tool, is_network_tool,
    tool_schemas_for_worker, tool_summary,
};
use crate::ui::{SwarmLiveBoard, Ui};

pub const MAX_SWARM_WORKERS_LIMIT: usize = 8;
const MAX_BOARD_MESSAGES: usize = 64;
const MAX_BOARD_MSG_CHARS: usize = 600;
const MAX_WORKER_OUTPUT_CHARS: usize = 3_500;

#[derive(Debug, Clone)]
pub struct SwarmConfig {
    pub enabled: bool,
    pub max_workers: usize,
    pub subagent_steps: usize,
    pub subagent_ctx: u32,
    pub subagent_max_tokens: u32,
    pub allow_network: bool,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_workers: 4,
            subagent_steps: 6,
            subagent_ctx: 4096,
            subagent_max_tokens: 768,
            allow_network: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmMode {
    Parallel,
    Sequential,
}

impl SwarmMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SwarmMode::Parallel => "parallel",
            SwarmMode::Sequential => "sequential",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "parallel" | "par" | "fanout" => Some(SwarmMode::Parallel),
            "sequential" | "seq" | "pipeline" => Some(SwarmMode::Sequential),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkerSpec {
    pub name: String,
    pub role: String,
    pub task: String,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct SwarmSpec {
    pub goal: String,
    pub mode: SwarmMode,
    pub workers: Vec<WorkerSpec>,
}

#[derive(Debug, Clone)]
pub struct BoardMessage {
    pub author: String,
    pub text: String,
}

/// Thread-safe shared message board for sibling workers in a swarm run.
#[derive(Clone, Default)]
pub struct SwarmBoard {
    inner: Arc<Mutex<Vec<BoardMessage>>>,
}

impl SwarmBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn post(&self, author: &str, text: &str) -> Result<usize, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("board message must not be empty".to_string());
        }
        let capped = truncate_chars(trimmed, MAX_BOARD_MSG_CHARS);
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "swarm board lock poisoned".to_string())?;
        if guard.len() >= MAX_BOARD_MESSAGES {
            guard.remove(0);
        }
        guard.push(BoardMessage {
            author: author.to_string(),
            text: capped,
        });
        Ok(guard.len())
    }

    pub fn snapshot(&self) -> Vec<BoardMessage> {
        self.inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn read_formatted(&self) -> String {
        let msgs = self.snapshot();
        if msgs.is_empty() {
            return "(board is empty)".to_string();
        }
        msgs.iter()
            .enumerate()
            .map(|(i, m)| format!("[{}] {}: {}", i + 1, m.author, m.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone)]
pub enum SwarmEvent {
    WorkerStarted {
        idx: usize,
        name: String,
        role: String,
        read_only: bool,
    },
    WorkerTool {
        idx: usize,
        name: String,
        tool: String,
        summary: String,
    },
    BoardPost {
        idx: usize,
        name: String,
        text: String,
    },
    WorkerFinished {
        idx: usize,
        name: String,
        ok: bool,
        cancelled: bool,
        steps: usize,
        elapsed_ms: u64,
        tokens: u64,
        summary: String,
    },
}

#[derive(Debug, Clone)]
pub struct WorkerResult {
    pub name: String,
    pub role: String,
    pub read_only: bool,
    pub ok: bool,
    pub cancelled: bool,
    pub steps: usize,
    pub elapsed_ms: u64,
    pub tokens: u64,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct SwarmReport {
    pub goal: String,
    pub mode: SwarmMode,
    pub wall_ms: u64,
    pub workers: Vec<WorkerResult>,
    pub board: Vec<BoardMessage>,
}

impl SwarmReport {
    pub fn ok_count(&self) -> usize {
        self.workers.iter().filter(|w| w.ok).count()
    }

    pub fn has_errors(&self) -> bool {
        self.workers.iter().any(|w| !w.ok && !w.cancelled)
    }

    pub fn format_for_agent(&self) -> String {
        let mut out = format!(
            "# Swarm Report ({}, {}/{} ok, {:.1}s wall)\n",
            self.mode.as_str(),
            self.ok_count(),
            self.workers.len(),
            self.wall_ms as f64 / 1000.0
        );
        if !self.goal.is_empty() {
            out.push_str(&format!("Goal: {}\n", self.goal));
        }

        if !self.board.is_empty() {
            out.push_str("\n## Shared Board\n");
            for m in &self.board {
                out.push_str(&format!("- **{}**: {}\n", m.author, m.text));
            }
        }

        out.push_str("\n## Worker Results\n");
        for w in &self.workers {
            let status = if w.cancelled {
                "cancelled"
            } else if w.ok {
                "ok"
            } else {
                "error"
            };
            let access = if w.read_only { "read-only" } else { "workspace" };
            out.push_str(&format!(
                "\n### {} — {} [{status}, {access}, {} steps, {:.1}s]\n{}\n",
                w.name,
                w.role,
                w.steps,
                w.elapsed_ms as f64 / 1000.0,
                w.output.trim()
            ));
        }
        out
    }

    #[allow(dead_code)]
    pub fn format_preview(&self) -> String {
        let mut lines = vec![format!(
            "{}/{} workers ok · {} · {:.1}s wall",
            self.ok_count(),
            self.workers.len(),
            self.mode.as_str(),
            self.wall_ms as f64 / 1000.0
        )];
        for w in &self.workers {
            let mark = if w.cancelled {
                "!"
            } else if w.ok {
                "✓"
            } else {
                "✗"
            };
            lines.push(format!(
                "{mark} {} ({} steps, {:.1}s, {} tok): {}",
                w.name,
                w.steps,
                w.elapsed_ms as f64 / 1000.0,
                w.tokens,
                one_line_preview(&w.output, 88)
            ));
        }
        if !self.board.is_empty() {
            lines.push(format!("◆ {} board notes shared", self.board.len()));
        }
        lines.join("\n")
    }
}

/// Default 3-worker read-only decomposition used by `/swarm <goal>`.
pub fn default_workers_for_goal(goal: &str) -> SwarmSpec {
    SwarmSpec {
        goal: goal.to_string(),
        mode: SwarmMode::Parallel,
        workers: vec![
            WorkerSpec {
                name: "explorer".to_string(),
                role: "Codebase Explorer".to_string(),
                task: format!(
                    "Locate the exact files, symbols, and data flow relevant to: {goal}. \
                     Post key file locations to the board and return a concise factual map."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "reviewer".to_string(),
                role: "Risk & Edge-Case Reviewer".to_string(),
                task: format!(
                    "Analyze potential bugs, edge cases, race conditions, and failure modes related to: {goal}. \
                     Post high-signal findings to the board and return prioritized notes."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "architect".to_string(),
                role: "Design Architect".to_string(),
                task: format!(
                    "Propose the cleanest, smallest surgical design to accomplish: {goal}. \
                     Read the board if sibling workers posted context, and return a concrete step-by-step plan."
                ),
                read_only: true,
            },
        ],
    }
}

/// Preset 3-worker security, bug, and quality audit swarm (`/swarm audit [focus]`).
pub fn preset_audit_workers(focus: &str) -> SwarmSpec {
    let target = if focus.trim().is_empty() {
        "the entire repository".to_string()
    } else {
        focus.trim().to_string()
    };
    SwarmSpec {
        goal: format!("Audit {target}"),
        mode: SwarmMode::Parallel,
        workers: vec![
            WorkerSpec {
                name: "security".to_string(),
                role: "Security Auditor".to_string(),
                task: format!(
                    "Audit {target} for safety, injection, panic/unwrap hazards, path handling, and permission flaws. \
                     Post critical findings to the board and return prioritized issues with file:line references."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "bugs".to_string(),
                role: "Bug Hunter".to_string(),
                task: format!(
                    "Inspect {target} for logic bugs, race conditions, off-by-one errors, and broken edge cases. \
                     Post verified findings to the board and return concise repro/impact notes."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "quality".to_string(),
                role: "Quality Reviewer".to_string(),
                task: format!(
                    "Review {target} for dead code, fragile error handling, UX friction, and maintainability wins. \
                     Post top recommendations to the board and return a ranked summary."
                ),
                read_only: true,
            },
        ],
    }
}

/// Preset 3-worker architecture and implementation planning swarm (`/swarm plan [goal]`).
pub fn preset_plan_workers(goal: &str) -> SwarmSpec {
    let topic = if goal.trim().is_empty() {
        "the next highest-impact improvement in this repository".to_string()
    } else {
        goal.trim().to_string()
    };
    SwarmSpec {
        goal: format!("Plan: {topic}"),
        mode: SwarmMode::Parallel,
        workers: vec![
            WorkerSpec {
                name: "scout".to_string(),
                role: "Codebase Scout".to_string(),
                task: format!(
                    "Map all files, structs, traits, and tests touched by: {topic}. \
                     Post exact paths and line ranges to the board."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "architect".to_string(),
                role: "System Architect".to_string(),
                task: format!(
                    "Design the cleanest, minimal, idiomatic approach for: {topic}. \
                     Read board notes if available and return a concrete step-by-step plan."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "verifier".to_string(),
                role: "Risk & Test Planner".to_string(),
                task: format!(
                    "Identify risks, regression hotspots, and exact unit/manual tests needed for: {topic}. \
                     Return a concise verification checklist."
                ),
                read_only: true,
            },
        ],
    }
}

/// Preset 3-worker code review swarm (`/swarm review [focus]`).
pub fn preset_review_workers(focus: &str) -> SwarmSpec {
    let target = if focus.trim().is_empty() {
        "recent changes and core modules".to_string()
    } else {
        focus.trim().to_string()
    };
    SwarmSpec {
        goal: format!("Review {target}"),
        mode: SwarmMode::Parallel,
        workers: vec![
            WorkerSpec {
                name: "correctness".to_string(),
                role: "Correctness Reviewer".to_string(),
                task: format!(
                    "Review {target} for correctness, invariants, state handling, and edge-case bugs. \
                     Cite exact file paths and lines."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "ergonomics".to_string(),
                role: "API & UX Reviewer".to_string(),
                task: format!(
                    "Review {target} for readability, clarity, ergonomics, naming, and unnecessary complexity. \
                     Post key themes to the board."
                ),
                read_only: true,
            },
            WorkerSpec {
                name: "perf".to_string(),
                role: "Performance Reviewer".to_string(),
                task: format!(
                    "Review {target} for allocations, latency, lock contention, and hot-path inefficiencies. \
                     Return actionable, high-ROI improvements."
                ),
                read_only: true,
            },
        ],
    }
}

/// Parses arguments for the `swarm_run` tool call.
pub fn parse_swarm_spec(args: &Value, max_workers: usize) -> Result<SwarmSpec, String> {
    let goal = args.get_str("goal").unwrap_or("").trim().to_string();
    let mode = match args.get_str("mode") {
        Some(raw) => SwarmMode::parse(raw)
            .ok_or_else(|| format!("invalid swarm mode '{raw}' (use 'parallel' or 'sequential')"))?,
        None => SwarmMode::Parallel,
    };
    let arr = args
        .get("workers")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing required array parameter 'workers'".to_string())?;
    if arr.is_empty() {
        return Err("'workers' must contain at least one worker".to_string());
    }
    let limit = max_workers.clamp(1, MAX_SWARM_WORKERS_LIMIT);
    if arr.len() > limit {
        return Err(format!(
            "requested {} workers, which exceeds max_workers ({limit})",
            arr.len()
        ));
    }

    let mut workers = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let raw_name = item
            .get_str("name")
            .unwrap_or("")
            .trim();
        let name = if raw_name.is_empty() {
            format!("worker-{}", i + 1)
        } else {
            sanitize_worker_name(raw_name)
        };
        let task = item
            .get_str("task")
            .unwrap_or("")
            .trim()
            .to_string();
        if task.is_empty() {
            return Err(format!("worker '{name}' is missing required 'task'"));
        }
        let role = item
            .get_str("role")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Specialist")
            .to_string();
        let read_only = item.get_bool("read_only").unwrap_or(true);
        workers.push(WorkerSpec {
            name,
            role,
            task,
            read_only,
        });
    }

    // Deduplicate identical worker names so board authorship stays unambiguous,
    // including collisions with generated suffixes (e.g. ["a", "a", "a-2"]).
    let mut used: HashSet<String> = HashSet::new();
    for w in &mut workers {
        let base = w.name.clone();
        if used.insert(base.clone()) {
            continue;
        }
        let mut n = 2usize;
        loop {
            let cand = format!("{base}-{n}");
            if used.insert(cand.clone()) {
                w.name = cand;
                break;
            }
            n += 1;
        }
    }

    Ok(SwarmSpec {
        goal,
        mode,
        workers,
    })
}

/// Runs a swarm of subagent workers against a shared `Backend`, `SwarmBoard`, and workspace.
#[allow(clippy::too_many_arguments)]
pub fn run_swarm(
    parent_backend: &Backend,
    spec: &SwarmSpec,
    swarm_cfg: &SwarmConfig,
    cwd: &Path,
    skills: &[Skill],
    temperature: f32,
    top_k: u32,
    top_p: f32,
    repeat_penalty: f32,
    base_seed: u64,
    allow_bash_for_mutating: bool,
    ui: Option<&Ui>,
) -> SwarmReport {
    let wall_start = Instant::now();
    let board = SwarmBoard::new();
    let write_lock = Arc::new(Mutex::new(()));

    let mut live_board = ui.map(|u| {
        let detail = if spec.goal.is_empty() {
            format!("{} workers · {}", spec.workers.len(), spec.mode.as_str())
        } else {
            format!(
                "{} workers · {} · \"{}\"",
                spec.workers.len(),
                spec.mode.as_str(),
                one_line_preview(&spec.goal, 60)
            )
        };
        SwarmLiveBoard::new(u, &detail, parent_backend.is_native())
    });

    let results = match spec.mode {
        SwarmMode::Parallel => {
            let (tx, rx) = mpsc::channel::<SwarmEvent>();
            let mut results: Vec<Option<WorkerResult>> = vec![None; spec.workers.len()];

            thread::scope(|scope| {
                let mut handles = Vec::with_capacity(spec.workers.len());
                for (idx, worker) in spec.workers.iter().enumerate() {
                    let forked = parent_backend.fork_session(swarm_cfg.subagent_ctx);
                    let tx_w = tx.clone();
                    let board_w = board.clone();
                    let write_lock_w = Arc::clone(&write_lock);
                    let worker_goal = spec.goal.clone();
                    let worker_spec = worker.clone();
                    let seed = base_seed.wrapping_add(((idx as u64) + 1) * 1000);

                    let handle = scope.spawn(move || {
                        run_single_worker(
                            idx,
                            forked,
                            &worker_spec,
                            &worker_goal,
                            None,
                            swarm_cfg,
                            cwd,
                            skills,
                            &board_w,
                            &write_lock_w,
                            temperature,
                            top_k,
                            top_p,
                            repeat_penalty,
                            seed,
                            allow_bash_for_mutating,
                            &tx_w,
                        )
                    });
                    handles.push((idx, handle));
                }
                drop(tx);

                while let Ok(ev) = rx.recv() {
                    if let Some(board_ui) = live_board.as_mut() {
                        board_ui.on_event(&ev);
                    }
                }

                for (idx, h) in handles {
                    let res = h.join().unwrap_or_else(|_| WorkerResult {
                        name: spec.workers[idx].name.clone(),
                        role: spec.workers[idx].role.clone(),
                        read_only: spec.workers[idx].read_only,
                        ok: false,
                        cancelled: false,
                        steps: 0,
                        elapsed_ms: 0,
                        tokens: 0,
                        output: "Worker thread panicked.".to_string(),
                    });
                    results[idx] = Some(res);
                }
            });

            results.into_iter().flatten().collect()
        }
        SwarmMode::Sequential => {
            let mut results = Vec::with_capacity(spec.workers.len());
            let mut prior_outputs = String::new();

            for (idx, worker) in spec.workers.iter().enumerate() {
                let (tx, rx) = mpsc::channel::<SwarmEvent>();
                let forked = parent_backend.fork_session(swarm_cfg.subagent_ctx);
                let seed = base_seed.wrapping_add(((idx as u64) + 1) * 1000);
                let prior = if prior_outputs.is_empty() {
                    None
                } else {
                    Some(prior_outputs.as_str())
                };
                let res = thread::scope(|scope| {
                    let board_w = board.clone();
                    let write_lock_w = Arc::clone(&write_lock);
                    let tx_w = tx.clone();
                    let h = scope.spawn(move || {
                        run_single_worker(
                            idx,
                            forked,
                            worker,
                            &spec.goal,
                            prior,
                            swarm_cfg,
                            cwd,
                            skills,
                            &board_w,
                            &write_lock_w,
                            temperature,
                            top_k,
                            top_p,
                            repeat_penalty,
                            seed,
                            allow_bash_for_mutating,
                            &tx_w,
                        )
                    });
                    drop(tx);
                    while let Ok(ev) = rx.recv() {
                        if let Some(board_ui) = live_board.as_mut() {
                            board_ui.on_event(&ev);
                        }
                    }
                    h.join().unwrap_or_else(|_| WorkerResult {
                        name: worker.name.clone(),
                        role: worker.role.clone(),
                        read_only: worker.read_only,
                        ok: false,
                        cancelled: false,
                        steps: 0,
                        elapsed_ms: 0,
                        tokens: 0,
                        output: "Worker thread panicked.".to_string(),
                    })
                });
                prior_outputs.push_str(&format!(
                    "\n### {} ({})\n{}\n",
                    res.name,
                    res.role,
                    truncate_chars(res.output.trim(), 1200)
                ));
                let was_cancelled = res.cancelled;
                results.push(res);
                if was_cancelled || is_cancel_requested() {
                    break;
                }
            }
            results
        }
    };

    let report = SwarmReport {
        goal: spec.goal.clone(),
        mode: spec.mode,
        wall_ms: wall_start.elapsed().as_millis() as u64,
        workers: results,
        board: board.snapshot(),
    };

    if let Some(board_ui) = live_board.as_mut() {
        board_ui.finish(report.ok_count(), report.workers.len(), report.wall_ms);
    }

    report
}

#[allow(clippy::too_many_arguments)]
fn run_single_worker(
    idx: usize,
    forked_backend: Result<Backend, String>,
    spec: &WorkerSpec,
    goal: &str,
    prior_context: Option<&str>,
    cfg: &SwarmConfig,
    cwd: &Path,
    skills: &[Skill],
    board: &SwarmBoard,
    write_lock: &Arc<Mutex<()>>,
    temperature: f32,
    top_k: u32,
    top_p: f32,
    repeat_penalty: f32,
    base_seed: u64,
    allow_bash_for_mutating: bool,
    tx: &mpsc::Sender<SwarmEvent>,
) -> WorkerResult {
    let started = Instant::now();
    let _ = tx.send(SwarmEvent::WorkerStarted {
        idx,
        name: spec.name.clone(),
        role: spec.role.clone(),
        read_only: spec.read_only,
    });

    if is_cancel_requested() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let _ = tx.send(SwarmEvent::WorkerFinished {
            idx,
            name: spec.name.clone(),
            ok: false,
            cancelled: true,
            steps: 0,
            elapsed_ms,
            tokens: 0,
            summary: "cancelled before start".to_string(),
        });
        return WorkerResult {
            name: spec.name.clone(),
            role: spec.role.clone(),
            read_only: spec.read_only,
            ok: false,
            cancelled: true,
            steps: 0,
            elapsed_ms,
            tokens: 0,
            output: "Cancelled before starting.".to_string(),
        };
    }

    let backend = match forked_backend {
        Ok(b) => b,
        Err(e) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let _ = tx.send(SwarmEvent::WorkerFinished {
                idx,
                name: spec.name.clone(),
                ok: false,
                cancelled: false,
                steps: 0,
                elapsed_ms,
                tokens: 0,
                summary: one_line_preview(&e, 72),
            });
            return WorkerResult {
                name: spec.name.clone(),
                role: spec.role.clone(),
                read_only: spec.read_only,
                ok: false,
                cancelled: false,
                steps: 0,
                elapsed_ms,
                tokens: 0,
                output: format!("Failed to fork worker session: {e}"),
            };
        }
    };

    let sys = build_worker_system_prompt(spec, goal, cwd, skills, cfg.allow_network);
    let tools = tool_schemas_for_worker(spec.read_only);
    let mut messages = vec![Message::system(sys)];
    let mut user_prompt = format!("Assigned task:\n{}", spec.task);
    if let Some(prior) = prior_context {
        user_prompt.push_str("\n\nPrior worker outputs:\n");
        user_prompt.push_str(prior);
    }
    messages.push(Message::user(user_prompt));

    let mut todos: Vec<TodoItem> = Vec::new();
    let mut next_call_num = 1usize;
    let mut total_tokens = 0u64;
    let mut steps_done = 0usize;
    let mut final_text = String::new();
    let mut cancelled = false;
    let mut error_msg: Option<String> = None;

    for step in 0..cfg.subagent_steps {
        if is_cancel_requested() {
            cancelled = true;
            break;
        }
        steps_done = step + 1;

        let params = GenerateParams {
            max_tokens: cfg.subagent_max_tokens,
            temperature,
            top_k,
            top_p,
            repeat_penalty,
            seed: base_seed.wrapping_add(step as u64),
            stop_sequences: vec![
                "<|im_end|>".to_string(),
                "<|eot_id|>".to_string(),
                "<end_of_turn>".to_string(),
            ],
        };

        let _guard = CancelGuard::enter(backend.native_cancel_handle());
        let mut parser = StreamParser::new(next_call_num)
            .with_known_tools(tool_names_from_schemas(&tools));
        let mut assistant_text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        let mut collect = |events: Vec<StreamEvent>| {
            for ev in events {
                match ev {
                    StreamEvent::Text(t) => assistant_text.push_str(&t),
                    StreamEvent::ToolCall(tc) => tool_calls.push(tc),
                    StreamEvent::ThinkStart | StreamEvent::Think(_) | StreamEvent::ThinkEnd => {}
                }
            }
        };

        let stats = match backend.generate(
            &messages,
            &tools,
            &params,
            cancel_flag(),
            |chunk| {
                collect(parser.feed(chunk));
                !is_cancel_requested()
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                error_msg = Some(e);
                break;
            }
        };
        collect(parser.finalize());
        next_call_num += tool_calls.len();
        total_tokens += stats.generated_tokens as u64;

        let trimmed = assistant_text.trim().to_string();
        if !trimmed.is_empty() {
            final_text = trimmed.clone();
        }
        messages.push(Message::assistant(trimmed, tool_calls.clone()));

        if stats.stop_reason == "cancelled" || is_cancel_requested() {
            cancelled = true;
            break;
        }
        if tool_calls.is_empty() {
            break;
        }

        for tc in tool_calls {
            let summary = tool_summary(&tc.name, &tc.arguments);
            let _ = tx.send(SwarmEvent::WorkerTool {
                idx,
                name: spec.name.clone(),
                tool: tc.name.clone(),
                summary: one_line_preview(&summary, 64),
            });

            let outcome = match tc.name.as_str() {
                "board_post" => {
                    let msg = tc.arguments.get_str("message").unwrap_or("");
                    match board.post(&spec.name, msg) {
                        Ok(n) => {
                            let _ = tx.send(SwarmEvent::BoardPost {
                                idx,
                                name: spec.name.clone(),
                                text: one_line_preview(msg, 72),
                            });
                            ToolOutcome {
                                content: format!("Posted note #{n} to the shared swarm board."),
                                preview: format!("posted #{n}"),
                                is_error: false,
                            }
                        }
                        Err(e) => ToolOutcome {
                            content: format!("ERROR: {e}"),
                            preview: e,
                            is_error: true,
                        },
                    }
                }
                "board_read" => {
                    let text = board.read_formatted();
                    ToolOutcome {
                        preview: "read board".to_string(),
                        content: text,
                        is_error: false,
                    }
                }
                "swarm_run" => ToolOutcome {
                    content: "ERROR: Nested swarm_run is disabled inside subagent workers."
                        .to_string(),
                    preview: "nested swarm blocked".to_string(),
                    is_error: true,
                },
                "ask_user" | "task_start" | "task_status" | "task_logs" | "task_kill" => {
                    ToolOutcome {
                        content: format!(
                            "ERROR: '{}' is not available inside subagent workers.",
                            tc.name
                        ),
                        preview: "worker tool disabled".to_string(),
                        is_error: true,
                    }
                }
                other if spec.read_only && matches!(other, "run_tests" | "browser") => ToolOutcome {
                    content: format!(
                        "ERROR: Worker '{}' is read-only; '{other}' is not allowed.",
                        spec.name
                    ),
                    preview: "read-only worker".to_string(),
                    is_error: true,
                },
                other if is_network_tool(other) && !cfg.allow_network => ToolOutcome {
                    content: format!(
                        "ERROR: '{other}' requires explicit user confirmation and cannot run silently inside a swarm worker. Report back so the parent agent can ask the user."
                    ),
                    preview: "network requires approval".to_string(),
                    is_error: true,
                },
                other if is_mutating_tool(other) => {
                    if spec.read_only {
                        ToolOutcome {
                            content: format!(
                                "ERROR: Worker '{}' is read-only; '{other}' is not allowed.",
                                spec.name
                            ),
                            preview: "read-only worker".to_string(),
                            is_error: true,
                        }
                    } else if other == "bash" && !allow_bash_for_mutating {
                        ToolOutcome {
                            content: "ERROR: 'bash' is disabled for subagents in current permission mode."
                                .to_string(),
                            preview: "bash denied".to_string(),
                            is_error: true,
                        }
                    } else {
                        let _wguard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
                        execute_tool_with_cancel(
                            other,
                            &tc.arguments,
                            cwd,
                            skills,
                            &mut todos,
                            Some(cancel_flag()),
                        )
                    }
                }
                other => execute_tool_with_cancel(
                    other,
                    &tc.arguments,
                    cwd,
                    skills,
                    &mut todos,
                    Some(cancel_flag()),
                ),
            };

            messages.push(Message::tool_result(&tc.id, &tc.name, outcome.content));
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (ok, output) = if let Some(err) = error_msg {
        (false, format!("ERROR: {err}"))
    } else if cancelled {
        let partial = if final_text.is_empty() {
            "Cancelled.".to_string()
        } else {
            format!("{}\n[cancelled]", truncate_chars(&final_text, MAX_WORKER_OUTPUT_CHARS))
        };
        (false, partial)
    } else if final_text.is_empty() {
        (true, "(completed with no text summary)".to_string())
    } else {
        (true, truncate_chars(&final_text, MAX_WORKER_OUTPUT_CHARS))
    };

    let _ = tx.send(SwarmEvent::WorkerFinished {
        idx,
        name: spec.name.clone(),
        ok,
        cancelled,
        steps: steps_done,
        elapsed_ms,
        tokens: total_tokens,
        summary: one_line_preview(&output, 72),
    });

    WorkerResult {
        name: spec.name.clone(),
        role: spec.role.clone(),
        read_only: spec.read_only,
        ok,
        cancelled,
        steps: steps_done,
        elapsed_ms,
        tokens: total_tokens,
        output,
    }
}

fn build_worker_system_prompt(
    spec: &WorkerSpec,
    goal: &str,
    cwd: &Path,
    skills: &[Skill],
    allow_network: bool,
) -> String {
    let access_note = if spec.read_only {
        "You have read-only workspace access. Do not attempt to modify files or run shell commands."
    } else {
        "You have workspace access and may edit files when your task requires it. Keep edits minimal and surgical."
    };
    let network_note = if allow_network {
        "If you lack context or need external docs/APIs/facts, inspect local files first, then use `web_search` / `web_fetch` and cite your sources."
    } else {
        "Inspect local files first; web/network tools require user confirmation and are disabled inside swarm workers (report back if external lookup is needed)."
    };
    let mut prompt = format!(
        "You are **{}**, a focused subagent worker ({}) in a `velox` swarm.\n\
         {access_note}\n\
         Working directory: {}\n\
         Accuracy rule: prioritize accuracy over eagerness. If information cannot be found or verified from available context or tool output, say so plainly — do NOT guess, assume, infer, extrapolate, or fabricate facts, numbers, dates, URLs, or live data. If a tool fails, report the failure and what is missing instead of repeating it.\n\
         {network_note}\n\
         You may use `board_post` to share concise discoveries with sibling workers and `board_read` to inspect their notes.\n\
         When finished, return a crisp, factual summary with exact file paths and concrete findings.",
        spec.name,
        spec.role,
        cwd.display()
    );
    if !goal.is_empty() {
        prompt.push_str(&format!("\n\nOverall swarm goal: {goal}"));
    }
    prompt.push_str(&format_skills_summary(skills));
    prompt
}

fn sanitize_worker_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "worker".to_string()
    } else {
        truncate_chars(trimmed, 24)
    }
}

fn one_line_preview(s: &str, max: usize) -> String {
    let flat = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&flat, max)
}

fn truncate_chars(s: &str, max: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::GenStats;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ok_stats(tokens: u32) -> GenStats {
        GenStats {
            prompt_tokens: 10,
            cached_prefix_tokens: 0,
            prefill_tokens: 10,
            generated_tokens: tokens,
            prefill_ms: 1.0,
            decode_ms: 5.0,
            ttft_ms: 1.0,
            stop_reason: "stop".to_string(),
        }
    }

    #[test]
    fn parses_swarm_spec_and_dedupes_names() {
        let args = Value::parse(
            r#"{
                "goal": "Audit repo",
                "mode": "parallel",
                "workers": [
                    {"name": "Scout", "role": "Explorer", "task": "Inspect src/"},
                    {"name": "Scout", "task": "Inspect tests/", "read_only": false},
                    {"name": "scout-2", "task": "Inspect docs/"}
                ]
            }"#,
        )
        .unwrap();
        let spec = parse_swarm_spec(&args, 4).unwrap();
        assert_eq!(spec.mode, SwarmMode::Parallel);
        assert_eq!(spec.workers.len(), 3);
        assert_eq!(spec.workers[0].name, "scout");
        assert!(spec.workers[0].read_only);
        assert_eq!(spec.workers[1].name, "scout-2");
        assert!(!spec.workers[1].read_only);
        assert_eq!(spec.workers[2].name, "scout-2-2");
        assert_eq!(truncate_chars("hello", 0), "");
    }

    #[test]
    fn rejects_excess_workers() {
        let args = Value::parse(
            r#"{"workers":[{"name":"a","task":"1"},{"name":"b","task":"2"},{"name":"c","task":"3"}]}"#,
        )
        .unwrap();
        assert!(parse_swarm_spec(&args, 2).is_err());
    }

    #[test]
    fn parallel_swarm_shares_board_and_aggregates_results() {
        let step_map = Arc::new(Mutex::new(std::collections::BTreeMap::<String, usize>::new()));
        let counter = Arc::new(AtomicUsize::new(0));
        let step_map_c = Arc::clone(&step_map);
        let counter_c = Arc::clone(&counter);

        let backend = Backend::mock(
            Arc::new(move |messages, tools, _params, _cancel| {
                // Verify subagents never receive `swarm_run`.
                assert!(
                    !tools.iter().any(|t| {
                        t.get("function").and_then(|f| f.get_str("name")) == Some("swarm_run")
                    }),
                    "subagent must not receive swarm_run tool"
                );
                let sys = &messages[0].content;
                let worker = if sys.contains("**alpha**") {
                    "alpha"
                } else {
                    "beta"
                };
                let turn = {
                    let mut m = step_map_c.lock().unwrap();
                    let e = m.entry(worker.to_string()).or_insert(0);
                    *e += 1;
                    *e
                };
                counter_c.fetch_add(1, Ordering::Relaxed);
                if turn == 1 {
                    let msg = format!("finding from {worker}");
                    Ok((
                        format!(
                            "<tool_call>\n{{\"name\":\"board_post\",\"arguments\":{{\"message\":\"{msg}\"}}}}\n</tool_call>"
                        ),
                        ok_stats(12),
                    ))
                } else {
                    Ok((format!("Summary from {worker}"), ok_stats(8)))
                }
            }),
            4096,
        );

        let spec = SwarmSpec {
            goal: "Check board".to_string(),
            mode: SwarmMode::Parallel,
            workers: vec![
                WorkerSpec {
                    name: "alpha".to_string(),
                    role: "Scout".to_string(),
                    task: "Post finding".to_string(),
                    read_only: true,
                },
                WorkerSpec {
                    name: "beta".to_string(),
                    role: "Reviewer".to_string(),
                    task: "Post finding".to_string(),
                    read_only: true,
                },
            ],
        };
        let cfg = SwarmConfig::default();
        let report = run_swarm(
            &backend,
            &spec,
            &cfg,
            Path::new("."),
            &[],
            0.2,
            40,
            0.9,
            1.05,
            42,
            false,
            None,
        );
        assert_eq!(report.ok_count(), 2);
        assert_eq!(report.board.len(), 2);
        let text = report.format_for_agent();
        assert!(text.contains("Summary from alpha"));
        assert!(text.contains("Summary from beta"));
        assert!(text.contains("finding from alpha"));
        assert!(text.contains("finding from beta"));
    }

    #[test]
    fn sequential_swarm_chains_prior_output() {
        let saw_prior = Arc::new(Mutex::new(false));
        let saw_prior_c = Arc::clone(&saw_prior);
        let backend = Backend::mock(
            Arc::new(move |messages, _tools, _params, _cancel| {
                let sys = &messages[0].content;
                if sys.contains("**first**") {
                    Ok(("stage one insight".to_string(), ok_stats(6)))
                } else {
                    let user = &messages[1].content;
                    if user.contains("stage one insight") {
                        *saw_prior_c.lock().unwrap() = true;
                    }
                    Ok(("stage two synthesis".to_string(), ok_stats(6)))
                }
            }),
            4096,
        );

        let spec = SwarmSpec {
            goal: "Pipeline".to_string(),
            mode: SwarmMode::Sequential,
            workers: vec![
                WorkerSpec {
                    name: "first".to_string(),
                    role: "Planner".to_string(),
                    task: "Plan".to_string(),
                    read_only: true,
                },
                WorkerSpec {
                    name: "second".to_string(),
                    role: "Reviewer".to_string(),
                    task: "Review plan".to_string(),
                    read_only: true,
                },
            ],
        };
        let report = run_swarm(
            &backend,
            &spec,
            &SwarmConfig::default(),
            Path::new("."),
            &[],
            0.2,
            40,
            0.9,
            1.05,
            1,
            false,
            None,
        );
        assert_eq!(report.ok_count(), 2);
        assert!(*saw_prior.lock().unwrap());
    }

    #[test]
    fn read_only_worker_blocks_mutating_tools() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_c = Arc::clone(&step);
        let backend = Backend::mock(
            Arc::new(move |messages, _tools, _params, _cancel| {
                let n = step_c.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    Ok((
                        r#"<tool_call>
{"name":"write_file","arguments":{"path":"should_not_exist.txt","content":"nope"}}
</tool_call>"#
                            .to_string(),
                        ok_stats(10),
                    ))
                } else {
                    let saw_err = messages.iter().any(|m| m.content.contains("read-only"));
                    assert!(saw_err, "expected read-only error in tool result");
                    Ok(("blocked as expected".to_string(), ok_stats(5)))
                }
            }),
            4096,
        );

        let spec = SwarmSpec {
            goal: "Safety".to_string(),
            mode: SwarmMode::Parallel,
            workers: vec![WorkerSpec {
                name: "guard".to_string(),
                role: "Tester".to_string(),
                task: "Try writing".to_string(),
                read_only: true,
            }],
        };
        let report = run_swarm(
            &backend,
            &spec,
            &SwarmConfig::default(),
            Path::new("."),
            &[],
            0.2,
            40,
            0.9,
            1.05,
            7,
            false,
            None,
        );
        assert_eq!(report.ok_count(), 1);
        assert_eq!(report.workers[0].output, "blocked as expected");
    }

    #[test]
    fn swarm_worker_blocks_web_tools_without_explicit_approval() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_c = Arc::clone(&step);
        let backend = Backend::mock(
            Arc::new(move |messages, _tools, _params, _cancel| {
                let n = step_c.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    Ok((
                        r#"<tool_call>
{"name":"web_search","arguments":{"query":"Ottawa Lake Michigan weather"}}
</tool_call>"#
                            .to_string(),
                        ok_stats(10),
                    ))
                } else {
                    let saw_err = messages
                        .iter()
                        .any(|m| m.content.contains("requires explicit user confirmation"));
                    assert!(saw_err, "expected network approval error in tool result");
                    Ok(("network blocked".to_string(), ok_stats(5)))
                }
            }),
            4096,
        );

        let spec = SwarmSpec {
            goal: "Safety".to_string(),
            mode: SwarmMode::Parallel,
            workers: vec![WorkerSpec {
                name: "netguard".to_string(),
                role: "Tester".to_string(),
                task: "Try web_search".to_string(),
                read_only: true,
            }],
        };
        let report = run_swarm(
            &backend,
            &spec,
            &SwarmConfig::default(),
            Path::new("."),
            &[],
            0.2,
            40,
            0.9,
            1.05,
            7,
            false,
            None,
        );
        assert_eq!(report.ok_count(), 1);
        assert_eq!(report.workers[0].output, "network blocked");
    }

    #[test]
    fn worker_system_prompt_includes_accuracy_grounding_rule() {
        let spec = WorkerSpec {
            name: "scout".to_string(),
            role: "Explorer".to_string(),
            task: "Inspect".to_string(),
            read_only: true,
        };
        let p_off = build_worker_system_prompt(&spec, "goal", Path::new("."), &[], false);
        assert!(p_off.contains("prioritize accuracy over eagerness"));
        assert!(p_off.contains("do NOT guess, assume, infer, extrapolate, or fabricate"));
        assert!(p_off.contains("require user confirmation"));

        let p_on = build_worker_system_prompt(&spec, "goal", Path::new("."), &[], true);
        assert!(p_on.contains("prioritize accuracy over eagerness"));
        assert!(p_on.contains("do NOT guess, assume, infer, extrapolate, or fabricate"));
        assert!(p_on.contains("`web_search`"));
    }
}