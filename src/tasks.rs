//! Thread-safe background process / task registry with bounded ring-buffer logs.
//!
//! Zero external dependencies; spawns commands via `/bin/zsh -lc` inside their own
//! process group so `kill` / `kill_all` terminate child subprocesses cleanly.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::json::Value;
use crate::tools::ToolOutcome;

/// Per-task combined stdout/stderr ring buffer size (64 KB).
const MAX_LOG_BYTES: usize = 64 * 1024;
/// Default number of trailing log lines returned by `exec_task_logs`.
const DEFAULT_TAIL_LINES: usize = 80;
/// Maximum number of trailing log lines accepted by `exec_task_logs`.
const MAX_TAIL_LINES: usize = 500;
/// Bounded wait when draining reader threads after process exit.
const READER_DRAIN_WAIT: Duration = Duration::from_millis(100);
/// Grace period between SIGTERM and SIGKILL when stopping a task.
const TERM_GRACE: Duration = Duration::from_millis(200);
/// Grace period between SIGTERM and SIGKILL during `kill_all`.
const TERM_ALL_GRACE: Duration = Duration::from_millis(100);
/// Default label length when derived from the command string.
const AUTO_LABEL_MAX_CHARS: usize = 36;
/// Maximum number of concurrently running background tasks.
const MAX_RUNNING_TASKS: usize = 32;
/// Maximum total tracked task entries (oldest finished entries evicted).
const MAX_TRACKED_TASKS: usize = 256;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

/// Public summary snapshot of a tracked background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: u64,
    pub label: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
}

/// Thread-safe handle to the background task registry.
#[derive(Clone, Default)]
pub struct TaskRegistry {
    inner: Arc<Mutex<TaskRegistryInner>>,
}

struct TaskRegistryInner {
    next_id: u64,
    tasks: BTreeMap<u64, TaskEntry>,
}

impl Default for TaskRegistryInner {
    fn default() -> Self {
        Self {
            next_id: 1,
            tasks: BTreeMap::new(),
        }
    }
}

impl Drop for TaskRegistryInner {
    fn drop(&mut self) {
        self.kill_all_locked();
    }
}

struct TaskEntry {
    id: u64,
    label: String,
    command: String,
    pid: u32,
    child: Child,
    started_at: Instant,
    finished_at: Option<Instant>,
    running: bool,
    exit_code: Option<i32>,
    output: Arc<Mutex<RingBuffer>>,
    readers: Vec<JoinHandle<()>>,
}

/// Fixed-capacity byte ring buffer storing the most recent task output.
#[derive(Debug)]
struct RingBuffer {
    buf: VecDeque<u8>,
    cap: usize,
    truncated: bool,
}

impl RingBuffer {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(4096)),
            cap,
            truncated: false,
        }
    }

    fn push_bytes(&mut self, data: &[u8]) {
        if self.cap == 0 {
            if !data.is_empty() {
                self.truncated = true;
            }
            return;
        }
        if data.len() >= self.cap {
            self.buf.clear();
            let start = data.len() - self.cap;
            self.buf.extend(&data[start..]);
            self.truncated = true;
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.truncated = true;
        }
        self.buf.extend(data);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    fn is_truncated(&self) -> bool {
        self.truncated
    }

    fn to_lossy_string(&self) -> String {
        let (a, b) = self.buf.as_slices();
        let mut combined = Vec::with_capacity(a.len() + b.len());
        combined.extend_from_slice(a);
        combined.extend_from_slice(b);
        let mut start = 0usize;
        if self.truncated {
            // Skip up to 3 leading UTF-8 continuation bytes left by ring wraparound.
            while start < combined.len() && start < 3 && (combined[start] & 0xC0) == 0x80 {
                start += 1;
            }
        }
        String::from_utf8_lossy(&combined[start..]).into_owned()
    }

    fn tail_lines(&self, n: usize) -> String {
        let raw = self.to_lossy_string();
        if raw.is_empty() {
            return String::new();
        }
        let trimmed = raw.trim_end_matches('\n');
        let lines: Vec<&str> = trimmed.split('\n').collect();
        if n == 0 || lines.len() <= n {
            if self.truncated {
                format!(
                    "[...earlier output truncated (ring buffer {} bytes)...]\n{trimmed}",
                    self.cap
                )
            } else {
                trimmed.to_string()
            }
        } else {
            let start = lines.len() - n;
            lines[start..].join("\n")
        }
    }
}

impl TaskRegistry {
    /// Creates an empty background task registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawns `command` under `/bin/zsh -lc` in `cwd` and begins capturing stdout+stderr.
    pub fn start(&self, command: &str, label: Option<&str>, cwd: &Path) -> Result<(u64, String), String> {
        let cmd_trimmed = command.trim();
        if cmd_trimmed.is_empty() {
            return Err("Command must not be empty".to_string());
        }

        let task_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
            Some(l) => l.to_string(),
            None => auto_label(cmd_trimmed),
        };

        {
            let mut inner = self.lock_inner();
            inner.refresh_all();
            let running = inner.tasks.values().filter(|t| t.running).count();
            if running >= MAX_RUNNING_TASKS {
                return Err(format!(
                    "Too many concurrent background tasks (max {MAX_RUNNING_TASKS}). Stop one with `task_kill` first."
                ));
            }
            if inner.tasks.len() >= MAX_TRACKED_TASKS
                && let Some(oldest_done) = inner
                    .tasks
                    .iter()
                    .find(|(_, t)| !t.running)
                    .map(|(id, _)| *id)
            {
                inner.tasks.remove(&oldest_done);
            }
        }

        let mut child = Command::new("/bin/zsh")
            .arg("-lc")
            .arg(cmd_trimmed)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("Failed to spawn background task: {e}"))?;

        let pid = child.id();
        let output = Arc::new(Mutex::new(RingBuffer::new(MAX_LOG_BYTES)));
        let mut readers = Vec::with_capacity(2);

        if let Some(stdout) = child.stdout.take() {
            readers.push(spawn_reader(stdout, Arc::clone(&output)));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(spawn_reader(stderr, Arc::clone(&output)));
        }

        let mut inner = self.lock_inner();
        let id = inner.next_id;
        inner.next_id += 1;

        inner.tasks.insert(
            id,
            TaskEntry {
                id,
                label: task_label.clone(),
                command: cmd_trimmed.to_string(),
                pid,
                child,
                started_at: Instant::now(),
                finished_at: None,
                running: true,
                exit_code: None,
                output,
                readers,
            },
        );

        Ok((id, task_label))
    }

    /// Refreshes task states via `try_wait` and returns a snapshot list ordered by task ID.
    pub fn list_summary(&self) -> Vec<TaskInfo> {
        let mut inner = self.lock_inner();
        inner.refresh_all();
        inner.tasks.values().map(TaskEntry::info).collect()
    }

    /// Formats a human-readable status summary for one task (`Some(id)`) or all tasks (`None`).
    pub fn status_text(&self, id: Option<u64>) -> String {
        let mut inner = self.lock_inner();
        inner.refresh_all();

        match id {
            Some(target_id) => match inner.tasks.get(&target_id) {
                Some(entry) => format_task_detail(entry),
                None => format!("Task #{target_id} not found."),
            },
            None => {
                if inner.tasks.is_empty() {
                    return "No background tasks.".to_string();
                }
                inner
                    .tasks
                    .values()
                    .map(format_task_row)
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
    }

    /// Returns the last `tail_lines` lines captured from the task's combined stdout/stderr buffer.
    pub fn logs(&self, id: u64, tail_lines: usize) -> Result<String, String> {
        let mut inner = self.lock_inner();
        let entry = inner
            .tasks
            .get_mut(&id)
            .ok_or_else(|| format!("Task #{id} not found."))?;
        entry.refresh();
        let buf = entry.output.lock().unwrap_or_else(|e| e.into_inner());
        Ok(buf.tail_lines(tail_lines))
    }

    /// Terminates a running task (SIGTERM to its process group, then SIGKILL fallback).
    pub fn kill(&self, id: u64) -> Result<String, String> {
        let mut inner = self.lock_inner();
        let entry = inner
            .tasks
            .get_mut(&id)
            .ok_or_else(|| format!("Task #{id} not found."))?;
        entry.refresh();
        if !entry.running {
            let state = format_exit_state(entry.exit_code);
            return Ok(format!(
                "Task #{} ({}) already finished ({state}).",
                entry.id, entry.label
            ));
        }

        send_group_signal(entry.pid, SIGTERM);
        let deadline = Instant::now() + TERM_GRACE;
        while Instant::now() < deadline {
            entry.refresh();
            if !entry.running {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        if entry.running {
            send_group_signal(entry.pid, SIGKILL);
            let _ = entry.child.kill();
            let status = entry.child.wait().ok();
            entry.mark_finished(status);
        }

        let state = format_exit_state(entry.exit_code);
        Ok(format!(
            "Stopped task #{} ({}) [{state}].",
            entry.id, entry.label
        ))
    }

    /// Terminates all currently running background tasks for clean shutdown.
    pub fn kill_all(&self) {
        let mut inner = self.lock_inner();
        inner.kill_all_locked();
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, TaskRegistryInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TaskRegistryInner {
    fn refresh_all(&mut self) {
        for entry in self.tasks.values_mut() {
            entry.refresh();
        }
    }

    fn kill_all_locked(&mut self) {
        let mut any_running = false;
        for entry in self.tasks.values_mut() {
            entry.refresh();
            if entry.running {
                any_running = true;
                send_group_signal(entry.pid, SIGTERM);
            }
        }
        if !any_running {
            return;
        }

        let deadline = Instant::now() + TERM_ALL_GRACE;
        while Instant::now() < deadline {
            let mut still_running = false;
            for entry in self.tasks.values_mut() {
                if entry.running {
                    entry.refresh();
                    if entry.running {
                        still_running = true;
                    }
                }
            }
            if !still_running {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }

        for entry in self.tasks.values_mut() {
            if entry.running {
                send_group_signal(entry.pid, SIGKILL);
                let _ = entry.child.kill();
                let status = entry.child.wait().ok();
                entry.mark_finished(status);
            }
        }
    }
}

impl TaskEntry {
    fn refresh(&mut self) {
        if !self.running {
            if !self.readers.is_empty() {
                join_readers_bounded(&mut self.readers, READER_DRAIN_WAIT);
            }
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => self.mark_finished(Some(status)),
            Ok(None) => {}
            Err(_) => self.mark_finished(None),
        }
    }

    fn mark_finished(&mut self, status: Option<ExitStatus>) {
        if self.running {
            self.running = false;
            self.finished_at = Some(Instant::now());
            self.exit_code = status.map(exit_status_code);
        }
        if !self.readers.is_empty() {
            join_readers_bounded(&mut self.readers, READER_DRAIN_WAIT);
        }
    }

    fn elapsed_ms(&self) -> u64 {
        let end = self.finished_at.unwrap_or_else(Instant::now);
        end.duration_since(self.started_at).as_millis() as u64
    }

    fn info(&self) -> TaskInfo {
        TaskInfo {
            id: self.id,
            label: self.label.clone(),
            command: self.command.clone(),
            running: self.running,
            exit_code: self.exit_code,
            elapsed_ms: self.elapsed_ms(),
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut reader: R, output: Arc<Mutex<RingBuffer>>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut buf = output.lock().unwrap_or_else(|e| e.into_inner());
                    buf.push_bytes(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

fn join_readers_bounded(handles: &mut Vec<JoinHandle<()>>, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while !handles.is_empty() {
        let mut i = 0;
        while i < handles.len() {
            if handles[i].is_finished() {
                let handle = handles.remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
        if handles.is_empty() || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn send_group_signal(pid: u32, sig: i32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let _ = kill(-(pid as i32), sig);
    }
}

fn exit_status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(-1)
}

fn auto_label(command: &str) -> String {
    let first_line = command.lines().next().unwrap_or(command).trim();
    let mut chars = first_line.chars();
    let short: String = chars.by_ref().take(AUTO_LABEL_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn format_exit_state(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => format!("exit {code}"),
        None => "exited".to_string(),
    }
}

fn format_elapsed(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let secs = ms / 1_000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

fn format_task_row(entry: &TaskEntry) -> String {
    let state = if entry.running {
        "running".to_string()
    } else {
        format_exit_state(entry.exit_code)
    };
    let elapsed = format_elapsed(entry.elapsed_ms());
    format!(
        "#{}  {:<9}  {:>6}  pid={}  {} — {}",
        entry.id, state, elapsed, entry.pid, entry.label, entry.command
    )
}

fn format_task_detail(entry: &TaskEntry) -> String {
    let state = if entry.running {
        "running".to_string()
    } else {
        format_exit_state(entry.exit_code)
    };
    let elapsed = format_elapsed(entry.elapsed_ms());
    format!(
        "#{} [{state}] pid={} {elapsed}  {}\n  cmd: {}",
        entry.id, entry.pid, entry.label, entry.command
    )
}

// ---------------------------------------------------------------------------
// OpenAI-style tool schemas
// ---------------------------------------------------------------------------

pub fn task_start_schema() -> Value {
    fn_schema(
        "task_start",
        "Start a long-running shell command in the background (zsh -lc) and capture stdout/stderr in a 64 KB ring buffer. Returns a task ID for status, logs, and kill.",
        vec![
            ("command", "string", "Shell command to run in the background", true),
            ("label", "string", "Optional short human-readable label", false),
        ],
    )
}

pub fn task_status_schema() -> Value {
    fn_schema(
        "task_status",
        "List all background tasks or inspect the status of a specific task ID.",
        vec![
            ("id", "integer", "Optional task ID to inspect (omit to list all)", false),
        ],
    )
}

pub fn task_logs_schema() -> Value {
    fn_schema(
        "task_logs",
        "Read the trailing lines of captured stdout/stderr logs for a background task.",
        vec![
            ("id", "integer", "Background task ID", true),
            ("tail_lines", "integer", "Number of trailing lines to return (default: 80, max: 500)", false),
        ],
    )
}

pub fn task_kill_schema() -> Value {
    fn_schema(
        "task_kill",
        "Terminate a running background task and its process group.",
        vec![
            ("id", "integer", "Background task ID to terminate", true),
        ],
    )
}

fn fn_schema(
    name: &str,
    description: &str,
    params: Vec<(&str, &str, &str, bool)>,
) -> Value {
    let mut props = BTreeMap::new();
    let mut required = Vec::new();
    for (pname, ptype, pdesc, is_req) in params {
        let mut p = Value::object();
        p.insert("type", Value::from(ptype));
        p.insert("description", Value::from(pdesc));
        props.insert(pname.to_string(), p);
        if is_req {
            required.push(Value::from(pname));
        }
    }
    let mut schema = Value::object();
    schema.insert("type", Value::from("object"));
    schema.insert("properties", Value::Object(props));
    if !required.is_empty() {
        schema.insert("required", Value::Array(required));
    }
    let mut func = Value::object();
    func.insert("name", Value::from(name));
    func.insert("description", Value::from(description));
    func.insert("parameters", schema);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
}

// ---------------------------------------------------------------------------
// Tool executors
// ---------------------------------------------------------------------------

pub fn exec_task_start(reg: &TaskRegistry, args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(command) = args.get_str("command") else {
        return ToolOutcome::err("missing required parameter 'command'");
    };
    let label = args.get_str("label");
    match reg.start(command, label, cwd) {
        Ok((id, lbl)) => ToolOutcome {
            content: format!("Started background task #{id} ({lbl}): {command}"),
            preview: format!("task #{id} started ({lbl})"),
            is_error: false,
        },
        Err(e) => ToolOutcome::err(e),
    }
}

pub fn exec_task_status(reg: &TaskRegistry, args: &Value) -> ToolOutcome {
    let id = args.get_u64("id");
    let text = reg.status_text(id);
    let preview = match id {
        Some(_) => text.lines().next().unwrap_or("").to_string(),
        None => {
            if text == "No background tasks." {
                text.clone()
            } else {
                format!("{} task(s)", text.lines().count())
            }
        }
    };
    ToolOutcome {
        content: text,
        preview,
        is_error: false,
    }
}

pub fn exec_task_logs(reg: &TaskRegistry, args: &Value) -> ToolOutcome {
    let Some(id) = args.get_u64("id") else {
        return ToolOutcome::err("missing required integer parameter 'id'");
    };
    let tail_lines = args
        .get_usize("tail_lines")
        .unwrap_or(DEFAULT_TAIL_LINES)
        .clamp(1, MAX_TAIL_LINES);
    match reg.logs(id, tail_lines) {
        Ok(logs) if logs.is_empty() => ToolOutcome {
            content: format!("Task #{id} has no output yet."),
            preview: format!("task #{id}: (no output)"),
            is_error: false,
        },
        Ok(logs) => {
            let line_count = logs.lines().count();
            ToolOutcome {
                content: logs,
                preview: format!("task #{id}: {line_count} line(s)"),
                is_error: false,
            }
        }
        Err(e) => ToolOutcome::err(e),
    }
}

pub fn exec_task_kill(reg: &TaskRegistry, args: &Value) -> ToolOutcome {
    let Some(id) = args.get_u64("id") else {
        return ToolOutcome::err("missing required integer parameter 'id'");
    };
    match reg.kill(id) {
        Ok(msg) => ToolOutcome {
            content: msg.clone(),
            preview: msg,
            is_error: false,
        },
        Err(e) => ToolOutcome::err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_until_exited(reg: &TaskRegistry, id: u64, timeout: Duration) -> TaskInfo {
        let deadline = Instant::now() + timeout;
        loop {
            let items = reg.list_summary();
            let info = items
                .into_iter()
                .find(|t| t.id == id)
                .expect("task should exist in summary");
            if !info.running || Instant::now() >= deadline {
                return info;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn ring_buffer_bounds_and_tails() {
        let mut rb = RingBuffer::new(32);
        rb.push_bytes(b"line1\nline2\nline3\n");
        assert!(!rb.is_truncated());
        assert_eq!(rb.tail_lines(2), "line2\nline3");

        let big = "0123456789abcdef".repeat(6); // 96 bytes > 32
        rb.push_bytes(big.as_bytes());
        assert!(rb.is_truncated());
        assert_eq!(rb.len(), 32);
        assert_eq!(rb.to_lossy_string(), &big[big.len() - 32..]);

        let tailed = rb.tail_lines(5);
        assert!(tailed.contains("earlier output truncated"));
        assert!(tailed.ends_with(&big[big.len() - 32..]));
    }

    #[test]
    fn start_list_logs_stdout_and_stderr() {
        let reg = TaskRegistry::new();
        let (id, label) = reg
            .start("echo alpha; echo beta >&2; echo gamma", Some("echo-job"), Path::new("."))
            .expect("start should succeed");
        assert_eq!(label, "echo-job");

        let info = wait_until_exited(&reg, id, Duration::from_secs(5));
        assert!(!info.running);
        assert_eq!(info.exit_code, Some(0));
        assert_eq!(info.label, "echo-job");

        let logs = reg.logs(id, 20).expect("logs should succeed");
        assert!(logs.contains("alpha"), "missing stdout in logs: {logs:?}");
        assert!(logs.contains("beta"), "missing stderr in logs: {logs:?}");
        assert!(logs.contains("gamma"), "missing stdout in logs: {logs:?}");

        let status = reg.status_text(Some(id));
        assert!(status.contains("echo-job"));
        assert!(status.contains("exit 0"));

        let list_status = reg.status_text(None);
        assert!(list_status.contains(&format!("#{id}")));
    }

    #[test]
    fn kill_running_task_and_kill_all() {
        let reg = TaskRegistry::new();
        let (id1, _) = reg
            .start("sleep 60", Some("sleeper-1"), Path::new("."))
            .expect("start 1");
        let (id2, _) = reg
            .start("sleep 60", Some("sleeper-2"), Path::new("."))
            .expect("start 2");

        let list = reg.list_summary();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|t| t.running));

        let kill_msg = reg.kill(id1).expect("kill should succeed");
        assert!(kill_msg.contains("Stopped task"));
        let info1 = wait_until_exited(&reg, id1, Duration::from_secs(2));
        assert!(!info1.running);

        let again = reg.kill(id1).expect("second kill should be ok");
        assert!(again.contains("already finished"));

        reg.kill_all();
        let info2 = wait_until_exited(&reg, id2, Duration::from_secs(2));
        assert!(!info2.running);
    }

    #[test]
    fn task_output_is_bounded_to_64kb() {
        let reg = TaskRegistry::new();
        let (id, _) = reg
            .start(
                "yes '0123456789abcdef0123456789abcdef' | head -n 4000",
                Some("flood"),
                Path::new("."),
            )
            .expect("start flood");
        let info = wait_until_exited(&reg, id, Duration::from_secs(5));
        assert!(!info.running);

        let logs = reg.logs(id, MAX_TAIL_LINES).expect("logs should succeed");
        assert!(
            logs.len() <= MAX_LOG_BYTES + 256,
            "logs exceeded ring cap: {} bytes",
            logs.len()
        );
    }

    #[test]
    fn tool_executors_and_schemas_work() {
        for schema in [
            task_start_schema(),
            task_status_schema(),
            task_logs_schema(),
            task_kill_schema(),
        ] {
            assert_eq!(schema.get_str("type"), Some("function"));
            assert!(schema.get("function").and_then(|f| f.get_str("name")).is_some());
        }

        let reg = TaskRegistry::new();
        let bad_start = exec_task_start(&reg, &Value::object(), Path::new("."));
        assert!(bad_start.is_error);

        let start_args = Value::parse(r#"{"command":"echo hi","label":"demo"}"#).unwrap();
        let started = exec_task_start(&reg, &start_args, Path::new("."));
        assert!(!started.is_error);

        let status = exec_task_status(&reg, &Value::object());
        assert!(!status.is_error);
        assert!(status.content.contains("demo"));

        let _ = wait_until_exited(&reg, 1, Duration::from_secs(5));
        let logs = exec_task_logs(&reg, &Value::parse(r#"{"id":1,"tail_lines":10}"#).unwrap());
        assert!(!logs.is_error);
        assert!(logs.content.contains("hi"));

        let missing_logs = exec_task_logs(&reg, &Value::parse(r#"{"id":999}"#).unwrap());
        assert!(missing_logs.is_error);

        let kill_missing = exec_task_kill(&reg, &Value::parse(r#"{"id":999}"#).unwrap());
        assert!(kill_missing.is_error);
    }

    #[test]
    fn ring_buffer_skips_split_utf8_continuation_bytes() {
        let mut rb = RingBuffer::new(3);
        // 'é' is [0xC3, 0xA9]; cap 3 keeps [0xA9, b'o', b'k'], cutting 'é' in half at front.
        rb.push_bytes(&[b'a', 0xC3, 0xA9, b'o', b'k']);
        assert!(rb.is_truncated());
        let s = rb.to_lossy_string();
        assert_eq!(s, "ok");
    }

    #[test]
    fn send_group_signal_ignores_zero_pid() {
        // Must not kill our own process group.
        send_group_signal(0, SIGTERM);
    }
}
