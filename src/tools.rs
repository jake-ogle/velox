//! Built-in coding agent tools with OpenAI JSON schemas, diff previews, and safety checks.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::code_nav::{exec_run_tests, exec_symbol_outline, run_tests_schema, symbol_outline_schema};
use crate::git_tools::{
    exec_git_diff, exec_git_log, exec_git_status, git_diff_schema, git_log_schema, git_status_schema,
};
use crate::json::Value;
use crate::skills::Skill;
use crate::tasks::{task_kill_schema, task_logs_schema, task_start_schema, task_status_schema};
use crate::web::{exec_browser, exec_web_fetch, exec_web_search};

const MAX_OUTPUT_CHARS: usize = 12_000;
const BASH_TIMEOUT_SECS: u64 = 60;
const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SUBPROCESS_BYTES: usize = 2 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 64;
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
const SIGKILL: i32 = 9;

/// Output captured from a bounded, timeout- and cancellation-aware subprocess.
pub(crate) struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            unsafe {
                // Signal the entire process group (negative PID) so spawned children also die.
                kill(-pid, SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn drain_pipe_bounded<R: Read>(mut pipe: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < max_bytes {
                    let take = (max_bytes - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (kept, truncated)
}

/// Runs a command in its own process group with concurrent bounded pipe drains,
/// timeout enforcement, and optional cooperative cancellation.
pub(crate) fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
    label: &str,
) -> Result<BoundedOutput, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn {label}: {e}"))?;

    let (out_tx, out_rx) = mpsc::channel();
    if let Some(pipe) = child.stdout.take() {
        thread::spawn(move || {
            let _ = out_tx.send(drain_pipe_bounded(pipe, max_stream_bytes));
        });
    } else {
        let _ = out_tx.send((Vec::new(), false));
    }

    let (err_tx, err_rx) = mpsc::channel();
    if let Some(pipe) = child.stderr.take() {
        thread::spawn(move || {
            let _ = err_tx.send(drain_pipe_bounded(pipe, max_stream_bytes));
        });
    } else {
        let _ = err_tx.send((Vec::new(), false));
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    kill_process_tree(&mut child);
                    return Err(format!("{label} cancelled by user (Ctrl+C)"));
                }
                if Instant::now() >= deadline {
                    kill_process_tree(&mut child);
                    return Err(format!("{label} timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(format!("Failed waiting on {label}: {e}"));
            }
        }
    };

    // Bounded recv avoids hanging forever if a detached grandchild inherited stdout/stderr.
    let (stdout, stdout_truncated) = out_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|_| (Vec::new(), false));
    let (stderr, stderr_truncated) = err_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|_| (Vec::new(), false));

    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

/// Atomically writes `content` to `path` via a unique sibling temp file + rename.
/// Preserves existing file permissions on overwrite when `mode` is `None`.
pub(crate) fn atomic_write(path: &Path, content: &str, mode: Option<u32>) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    let existing_mode = if mode.is_none() {
        #[cfg(unix)]
        {
            fs::metadata(path).ok().map(|m| m.permissions().mode())
        }
        #[cfg(not(unix))]
        {
            None
        }
    } else {
        mode
    };

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.velox-tmp-{pid}-{seq}"));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;

    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        if let Some(m) = existing_mode {
            file.set_permissions(fs::Permissions::from_mode(m))?;
        }
        file.write_all(content.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Lexically normalizes a path (resolving `.` and `..` without touching the filesystem).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// Resolves `raw` relative to `cwd` and guarantees the canonical target stays within `cwd`.
/// Blocks NUL bytes, `..` traversal, outside absolute paths, and escaping symlinks.
pub(crate) fn resolve_confined_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("Path must not be empty".to_string());
    }
    if raw.contains('\0') {
        return Err("Path must not contain NUL bytes".to_string());
    }
    let cwd_canon = fs::canonicalize(cwd)
        .map_err(|e| format!("Failed to resolve workspace root {}: {e}", cwd.display()))?;

    let candidate = {
        let p = Path::new(raw);
        if p.is_absolute() {
            normalize_lexical(p)
        } else {
            normalize_lexical(&cwd_canon.join(p))
        }
    };

    if !candidate.starts_with(&cwd_canon) {
        return Err(format!(
            "Path '{raw}' escapes workspace root {}",
            cwd_canon.display()
        ));
    }

    if let Ok(target_canon) = fs::canonicalize(&candidate) {
        if !target_canon.starts_with(&cwd_canon) {
            return Err(format!(
                "Path '{raw}' resolves via symlink outside workspace root {}",
                cwd_canon.display()
            ));
        }
        return Ok(target_canon);
    }

    // Target does not exist yet: canonicalize its deepest existing ancestor and
    // verify there are no escaping symlinks along the prefix.
    let mut existing = candidate.as_path();
    let mut suffix_parts = Vec::new();
    while !existing.exists() {
        // Also catch dangling symlinks at the leaf or intermediate segments.
        if let Ok(meta) = fs::symlink_metadata(existing)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "Path '{raw}' traverses a dangling symlink ({})",
                existing.display()
            ));
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                suffix_parts.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }

    let ancestor_canon = fs::canonicalize(existing).map_err(|e| {
        format!(
            "Failed to resolve ancestor directory for '{raw}': {e}"
        )
    })?;
    if !ancestor_canon.starts_with(&cwd_canon) {
        return Err(format!(
            "Path '{raw}' resolves via symlink outside workspace root {}",
            cwd_canon.display()
        ));
    }

    let mut resolved = ancestor_canon;
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    if !resolved.starts_with(&cwd_canon) {
        return Err(format!(
            "Path '{raw}' escapes workspace root {}",
            cwd_canon.display()
        ));
    }
    Ok(resolved)
}

fn read_text_file_bounded(path: &Path, raw_label: &str) -> Result<String, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a regular file: {raw_label}"));
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return Err(format!(
            "File too large: {raw_label} ({} bytes, max {MAX_READ_FILE_BYTES})",
            meta.len()
        ));
    }
    let bytes = read_bytes_bounded(path, MAX_READ_FILE_BYTES as usize)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    String::from_utf8(bytes)
        .map_err(|_| format!("File is not valid UTF-8: {raw_label}"))
}

fn read_bytes_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes as u64 + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

#[derive(Debug, Clone)]
pub struct TodoItem {
    pub content: String,
    pub status: String, // "pending" | "in_progress" | "done"
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub content: String,
    pub preview: String,
    pub is_error: bool,
}

impl ToolOutcome {
    fn ok(content: impl Into<String>, preview: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            preview: preview.into(),
            is_error: false,
        }
    }

    pub(crate) fn err(msg: impl Into<String>) -> Self {
        let s = msg.into();
        Self {
            preview: s.clone(),
            content: format!("ERROR: {s}"),
            is_error: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    Minimal,
    #[default]
    Coding,
    Full,
}

impl ToolProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolProfile::Minimal => "minimal",
            ToolProfile::Coding => "coding",
            ToolProfile::Full => "full",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "minimal" | "min" => Some(ToolProfile::Minimal),
            "coding" | "code" | "default" => Some(ToolProfile::Coding),
            "full" | "all" => Some(ToolProfile::Full),
            _ => None,
        }
    }
}

pub fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file" | "edit_file" | "multi_edit" | "bash" | "task_start" | "task_kill"
    )
}

pub fn is_test_tool(name: &str) -> bool {
    name == "run_tests"
}

pub fn is_network_tool(name: &str) -> bool {
    matches!(name, "web_fetch" | "web_search" | "browser")
}

/// Formats tool arguments into concise human-readable `key=value` pairs (never raw JSON).
pub fn format_tool_args_human(args: &Value) -> String {
    match args {
        Value::Object(map) => {
            if map.is_empty() {
                return String::new();
            }
            let mut parts = Vec::new();
            for (i, (k, v)) in map.iter().enumerate() {
                if i >= 4 {
                    parts.push(format!("+{} more", map.len() - 4));
                    break;
                }
                let formatted = format_human_value(v, 0);
                parts.push(format!("{k}={formatted}"));
            }
            parts.join(", ")
        }
        other => format_human_value(other, 0),
    }
}

fn format_human_value(v: &Value, depth: usize) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if n.fract() == 0.0 && n.is_finite() {
                format!("{n:.0}")
            } else {
                n.to_string()
            }
        }
        Value::String(s) => {
            let one_line = collapse_single_line(s);
            let clipped = clip_chars(&one_line, 48);
            if clipped.contains(' ') || clipped.contains(',') || clipped.contains('=') {
                format!("\"{clipped}\"")
            } else {
                clipped
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else if depth == 0
                && arr.len() <= 2
                && arr.iter().all(|x| matches!(x, Value::String(_) | Value::Number(_) | Value::Bool(_)))
            {
                let items: Vec<String> = arr.iter().map(|x| format_human_value(x, 1)).collect();
                items.join(", ")
            } else if arr.len() == 1 {
                "1 item".to_string()
            } else {
                format!("{} items", arr.len())
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                "empty".to_string()
            } else if depth == 0 && map.len() <= 2 {
                let pairs: Vec<String> = map
                    .iter()
                    .map(|(k, val)| format!("{k}={}", format_human_value(val, 1)))
                    .collect();
                pairs.join(", ")
            } else if map.len() == 1 {
                "1 field".to_string()
            } else {
                format!("{} fields", map.len())
            }
        }
    }
}

fn collapse_single_line(s: &str) -> String {
    s.replace("\r\n", "\n")
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ↵ ")
}

fn clip_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn tool_summary(name: &str, args: &Value) -> String {
    match name {
        "read_file" => {
            let Some(path) = args
                .get_str("path")
                .or_else(|| args.get_str("file_path"))
                .or_else(|| args.get_str("file"))
            else {
                return format_tool_args_human(args);
            };
            let start = args.get_usize("start_line");
            let end = args.get_usize("end_line");
            match (start, end) {
                (Some(s), Some(e)) => format!("{path} ({s}..{e})"),
                (Some(s), None) => format!("{path} ({s}..)"),
                (None, Some(e)) => format!("{path} (..{e})"),
                (None, None) => path.to_string(),
            }
        }
        "multi_edit" => {
            let path = args
                .get_str("path")
                .or_else(|| args.get_str("file_path"))
                .or_else(|| args.get_str("file"))
                .unwrap_or(".");
            let count = args
                .get("edits")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            if count > 0 {
                let noun = if count == 1 { "edit" } else { "edits" };
                format!("{path} ({count} {noun})")
            } else {
                path.to_string()
            }
        }
        "write_file" | "edit_file" | "list_dir" | "symbol_outline" => args
            .get_str("path")
            .or_else(|| args.get_str("file_path"))
            .or_else(|| args.get_str("file"))
            .map(str::to_string)
            .unwrap_or_else(|| {
                let h = format_tool_args_human(args);
                if h.is_empty() { ".".to_string() } else { h }
            }),
        "git_status" => "git status".to_string(),
        "git_diff" => {
            let mut parts = Vec::new();
            if args.get_bool("staged").unwrap_or(false) {
                parts.push("--staged".to_string());
            }
            if args.get_bool("stat").unwrap_or(false) {
                parts.push("--stat".to_string());
            }
            if let Some(r) = args.get_str("ref_spec").filter(|s| !s.trim().is_empty()) {
                parts.push(r.trim().to_string());
            }
            if let Some(p) = args.get_str("path").filter(|s| !s.trim().is_empty()) {
                parts.push(p.trim().to_string());
            }
            if parts.is_empty() {
                "working tree".to_string()
            } else {
                parts.join(" ")
            }
        }
        "git_log" => {
            let limit = args.get_usize("limit").unwrap_or(10).clamp(1, 50);
            match args.get_str("path").filter(|s| !s.trim().is_empty()) {
                Some(p) => format!("-n {limit} {p}"),
                None => format!("-n {limit}"),
            }
        }
        "run_tests" => {
            let mut parts = Vec::new();
            if args.get_bool("check_only").unwrap_or(false) {
                parts.push("check".to_string());
            } else {
                parts.push("test".to_string());
            }
            if let Some(pkg) = args.get_str("package").filter(|s| !s.trim().is_empty()) {
                parts.push(format!("-p {pkg}"));
            }
            if let Some(filter) = args.get_str("filter").filter(|s| !s.trim().is_empty()) {
                parts.push(format!("\"{filter}\""));
            }
            parts.join(" ")
        }
        "ask_user" => {
            let q = args.get_str("question").unwrap_or("").trim();
            format!("\"{q}\"")
        }
        "task_start" => {
            if let Some(label) = args.get_str("label").filter(|s| !s.trim().is_empty()) {
                format!("{label}: {}", args.get_str("command").unwrap_or(""))
            } else {
                args.get_str("command").unwrap_or("").to_string()
            }
        }
        "task_status" => match args.get_u64("id") {
            Some(id) => format!("task #{id}"),
            None => "all tasks".to_string(),
        },
        "task_logs" => {
            let id = args.get_u64("id").unwrap_or(0);
            let tail = args.get_usize("tail_lines").unwrap_or(80);
            format!("task #{id} (tail {tail})")
        }
        "task_kill" => {
            let id = args.get_u64("id").unwrap_or(0);
            format!("task #{id}")
        }
        "glob_files" => {
            let pat = args.get_str("pattern").unwrap_or("*");
            let path = args.get_str("path").unwrap_or(".");
            format!("\"{pat}\" in {path}")
        }
        "search_files" => {
            let pat = args.get_str("pattern").unwrap_or("");
            let path = args.get_str("path").unwrap_or(".");
            match args.get_str("glob") {
                Some(g) => format!("\"{pat}\" in {path} ({g})"),
                None => format!("\"{pat}\" in {path}"),
            }
        }
        "bash" => args.get_str("command").unwrap_or("").to_string(),
        "load_skill" => args.get_str("name").unwrap_or("").to_string(),
        "todo_write" => {
            let n = args
                .get("todos")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            format!("{n} items")
        }
        "swarm_run" => {
            let n = args
                .get("workers")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            let mode = args.get_str("mode").unwrap_or("parallel");
            let goal = args.get_str("goal").unwrap_or("");
            if goal.is_empty() {
                format!("{n} workers · {mode}")
            } else {
                format!("{n} workers · {mode} · \"{goal}\"")
            }
        }
        "board_post" => {
            let msg = args.get_str("message").unwrap_or("");
            format!("\"{msg}\"")
        }
        "board_read" => "shared board".to_string(),
        "web_fetch" => args.get_str("url").unwrap_or("").to_string(),
        "web_search" => {
            let q = args.get_str("query").unwrap_or("");
            format!("\"{q}\"")
        }
        "browser" => {
            let action = args.get_str("action").unwrap_or("snapshot");
            let url = args.get_str("url").unwrap_or("");
            if url.is_empty() {
                action.to_string()
            } else {
                format!("{action} {url}")
            }
        }
        _ => format_tool_args_human(args),
    }
}

/// Returns OpenAI-style function tool schemas for all built-in `velox` tools.
pub fn tool_schemas() -> Vec<Value> {
    tool_schemas_for_profile(ToolProfile::Full, true)
}

/// Returns top-level agent tool schemas for the given profile, optionally including `swarm_run`.
pub fn tool_schemas_for_profile(profile: ToolProfile, enable_swarm: bool) -> Vec<Value> {
    let mut tools = match profile {
        ToolProfile::Minimal => vec![
            read_file_schema(),
            edit_file_schema(),
            glob_files_schema(),
            search_files_schema(),
            bash_schema(),
        ],
        ToolProfile::Coding | ToolProfile::Full => vec![
            read_file_schema(),
            write_file_schema(),
            edit_file_schema(),
            multi_edit_schema(),
            glob_files_schema(),
            list_dir_schema(),
            search_files_schema(),
            symbol_outline_schema(),
            git_status_schema(),
            git_diff_schema(),
            git_log_schema(),
            run_tests_schema(),
            ask_user_schema(),
            bash_schema(),
            load_skill_schema(),
            todo_schema(),
            web_fetch_schema(),
            web_search_schema(),
        ],
    };

    if matches!(profile, ToolProfile::Full) {
        tools.push(browser_schema());
        tools.push(task_start_schema());
        tools.push(task_status_schema());
        tools.push(task_logs_schema());
        tools.push(task_kill_schema());
    }

    if enable_swarm && !matches!(profile, ToolProfile::Minimal) {
        tools.push(swarm_run_schema());
    }
    tools
}

/// Returns top-level agent tool schemas (full built-in set), optionally including `swarm_run`.
#[allow(dead_code)]
pub fn tool_schemas_with_swarm(enable_swarm: bool) -> Vec<Value> {
    tool_schemas_for_profile(ToolProfile::Full, enable_swarm)
}

/// Returns tool schemas exposed to a swarm subagent worker (never includes `swarm_run`, `ask_user`, or `task_*`).
pub fn tool_schemas_for_worker(read_only: bool) -> Vec<Value> {
    let mut tools = tool_schemas_for_profile(ToolProfile::Full, false);
    tools.retain(|schema| {
        let name = schema
            .get("function")
            .and_then(|f| f.get_str("name"))
            .unwrap_or("");
        if matches!(
            name,
            "swarm_run" | "ask_user" | "task_start" | "task_status" | "task_logs" | "task_kill"
        ) {
            return false;
        }
        if read_only && (is_mutating_tool(name) || is_test_tool(name) || name == "browser") {
            return false;
        }
        true
    });
    tools.push(fn_schema(
        "board_post",
        "Post a concise discovery or coordination note to the shared swarm message board.",
        vec![("message", "string", "Short note for sibling workers", true)],
    ));
    tools.push(fn_schema(
        "board_read",
        "Read all notes posted so far on the shared swarm message board.",
        vec![],
    ));
    tools
}

fn read_file_schema() -> Value {
    fn_schema(
        "read_file",
        "Read a text file within the workspace with line numbers. Use start_line and end_line for large files.",
        vec![
            ("path", "string", "File path within workspace (relative to cwd)", true),
            ("start_line", "integer", "1-based starting line (optional)", false),
            ("end_line", "integer", "1-based ending line inclusive (optional)", false),
        ],
    )
}

fn write_file_schema() -> Value {
    fn_schema(
        "write_file",
        "Create a new file or overwrite an existing file with content.",
        vec![
            ("path", "string", "File path to write", true),
            ("content", "string", "Full file content", true),
        ],
    )
}

fn edit_file_schema() -> Value {
    fn_schema(
        "edit_file",
        "Replace an exact target snippet inside an existing file with replacement text.",
        vec![
            ("path", "string", "File path to edit", true),
            ("target", "string", "Exact existing text to replace", true),
            ("replacement", "string", "Replacement text", true),
        ],
    )
}

fn glob_files_schema() -> Value {
    fn_schema(
        "glob_files",
        "Find files matching a glob pattern (supports *, ?, **; skips .git, target, node_modules, build).",
        vec![
            ("pattern", "string", "Glob pattern such as '**/*.rs', 'src/*.toml', or '*test*'", true),
            ("path", "string", "Base directory to search (defaults to '.')", false),
        ],
    )
}

fn list_dir_schema() -> Value {
    fn_schema(
        "list_dir",
        "List entries in a directory with types and file sizes.",
        vec![("path", "string", "Directory path (defaults to '.')", false)],
    )
}

fn search_files_schema() -> Value {
    fn_schema(
        "search_files",
        "Recursively search for a literal substring across text files (skips .git, target, node_modules).",
        vec![
            ("pattern", "string", "Substring to search for", true),
            ("path", "string", "Directory to search in (defaults to '.')", false),
            ("glob", "string", "Optional filename glob filter (e.g. '*.rs', '*.ts')", false),
            ("case_insensitive", "boolean", "If true, match case-insensitively", false),
        ],
    )
}

fn bash_schema() -> Value {
    fn_schema(
        "bash",
        "Execute a shell command in the current working directory (zsh -lc).",
        vec![("command", "string", "Shell command to execute", true)],
    )
}

fn load_skill_schema() -> Value {
    fn_schema(
        "load_skill",
        "Load full instructions for a discovered SKILL.md skill by name.",
        vec![("name", "string", "Skill name from the Skills list", true)],
    )
}

fn web_fetch_schema() -> Value {
    fn_schema(
        "web_fetch",
        "Fetch an http:// or https:// URL via curl and convert HTML to clean readable text (or raw body with raw=true).",
        vec![
            ("url", "string", "Full http:// or https:// URL to fetch", true),
            ("raw", "boolean", "If true, return raw response body without HTML stripping", false),
            ("max_chars", "integer", "Max characters to return (default: 12000)", false),
        ],
    )
}

fn web_search_schema() -> Value {
    fn_schema(
        "web_search",
        "Search the web and return titled URLs with snippets. Uses Brave ($BRAVE_API_KEY), SearXNG ($SEARXNG_URL), or DuckDuckGo fallback.",
        vec![
            ("query", "string", "Search query string", true),
            ("max_results", "integer", "Max results to return (default: 8, max: 20)", false),
        ],
    )
}

pub fn ask_user_schema() -> Value {
    let mut question_prop = Value::object();
    question_prop.insert("type", Value::from("string"));
    question_prop.insert(
        "description",
        Value::from("Short, specific clarifying question to ask the user"),
    );

    let mut items = Value::object();
    items.insert("type", Value::from("string"));

    let mut options_prop = Value::object();
    options_prop.insert("type", Value::from("array"));
    options_prop.insert("items", items);
    options_prop.insert(
        "description",
        Value::from("Optional concise choice labels shown as numbered options"),
    );

    let mut props = BTreeMap::new();
    props.insert("question".to_string(), question_prop);
    props.insert("options".to_string(), options_prop);

    let mut params = Value::object();
    params.insert("type", Value::from("object"));
    params.insert("properties", Value::Object(props));
    params.insert("required", Value::Array(vec![Value::from("question")]));

    let mut func = Value::object();
    func.insert("name", Value::from("ask_user"));
    func.insert(
        "description",
        Value::from(
            "Ask the user a clarifying question when requirements are ambiguous or a decision is needed before proceeding.",
        ),
    );
    func.insert("parameters", params);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
}

fn swarm_run_schema() -> Value {
    let mut w_props = BTreeMap::new();
    for (k, t, d) in [
        ("name", "string", "Short unique worker name (e.g. 'explorer', 'reviewer')"),
        ("role", "string", "Focused job title or perspective"),
        ("task", "string", "Concrete task assignment for this worker"),
        ("read_only", "boolean", "If true (default), worker can only inspect files and post to board"),
    ] {
        let mut p = Value::object();
        p.insert("type", Value::from(t));
        p.insert("description", Value::from(d));
        w_props.insert(k.to_string(), p);
    }

    let mut worker_schema = Value::object();
    worker_schema.insert("type", Value::from("object"));
    worker_schema.insert("properties", Value::Object(w_props));
    worker_schema.insert(
        "required",
        Value::Array(vec![Value::from("name"), Value::from("task")]),
    );

    let mut workers_prop = Value::object();
    workers_prop.insert("type", Value::from("array"));
    workers_prop.insert("description", Value::from("List of subagent workers to run"));
    workers_prop.insert("items", worker_schema);

    let mut mode_prop = Value::object();
    mode_prop.insert("type", Value::from("string"));
    mode_prop.insert(
        "enum",
        Value::Array(vec![Value::from("parallel"), Value::from("sequential")]),
    );
    mode_prop.insert(
        "description",
        Value::from("'parallel' (default) runs workers concurrently; 'sequential' chains outputs"),
    );

    let mut goal_prop = Value::object();
    goal_prop.insert("type", Value::from("string"));
    goal_prop.insert("description", Value::from("Shared high-level objective for the swarm"));

    let mut props = BTreeMap::new();
    props.insert("goal".to_string(), goal_prop);
    props.insert("mode".to_string(), mode_prop);
    props.insert("workers".to_string(), workers_prop);

    let mut params = Value::object();
    params.insert("type", Value::from("object"));
    params.insert("properties", Value::Object(props));
    params.insert("required", Value::Array(vec![Value::from("workers")]));

    let mut func = Value::object();
    func.insert("name", Value::from("swarm_run"));
    func.insert(
        "description",
        Value::from(
            "Delegate work to a swarm of 1 or more specialized subagent workers sharing a message board. \
             Use 'parallel' to fan out independent research/review tasks, or 'sequential' for a staged pipeline.",
        ),
    );
    func.insert("parameters", params);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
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

fn browser_schema() -> Value {
    let mut props = BTreeMap::new();

    let mut action = Value::object();
    action.insert("type", Value::from("string"));
    action.insert(
        "enum",
        Value::Array(vec![
            Value::from("status"),
            Value::from("open"),
            Value::from("snapshot"),
            Value::from("screenshot"),
            Value::from("pdf"),
        ]),
    );
    action.insert(
        "description",
        Value::from("Action: status (check installed browsers), open (system browser), snapshot (headless JS-rendered text + links), screenshot (PNG), pdf"),
    );
    props.insert("action".to_string(), action);

    for (k, t, d) in [
        ("url", "string", "http:// or https:// URL (required except for action='status')"),
        ("path", "string", "Output file path for screenshot/pdf (optional)"),
        ("wait_ms", "integer", "Headless JS render budget in ms (default: 4000)"),
        ("width", "integer", "Screenshot viewport width (default: 1280)"),
        ("height", "integer", "Screenshot viewport height (default: 800)"),
        ("include_links", "boolean", "Include indexed link list in snapshot (default: true)"),
    ] {
        let mut p = Value::object();
        p.insert("type", Value::from(t));
        p.insert("description", Value::from(d));
        props.insert(k.to_string(), p);
    }

    let mut params = Value::object();
    params.insert("type", Value::from("object"));
    params.insert("properties", Value::Object(props));
    params.insert("required", Value::Array(vec![Value::from("action")]));

    let mut func = Value::object();
    func.insert("name", Value::from("browser"));
    func.insert(
        "description",
        Value::from(
            "Interact with web pages via headless Chromium/Chrome (JS-rendered DOM snapshot + links, PNG screenshot, PDF) or open URLs in the default macOS browser.",
        ),
    );
    func.insert("parameters", params);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
}

fn multi_edit_schema() -> Value {
    let mut edit_props = BTreeMap::new();
    for (k, d) in [
        ("target", "Exact existing text to replace"),
        ("replacement", "Replacement text"),
    ] {
        let mut p = Value::object();
        p.insert("type", Value::from("string"));
        p.insert("description", Value::from(d));
        edit_props.insert(k.to_string(), p);
    }
    let mut edit_item = Value::object();
    edit_item.insert("type", Value::from("object"));
    edit_item.insert("properties", Value::Object(edit_props));
    edit_item.insert(
        "required",
        Value::Array(vec![Value::from("target"), Value::from("replacement")]),
    );

    let mut edits_prop = Value::object();
    edits_prop.insert("type", Value::from("array"));
    edits_prop.insert("description", Value::from("Ordered list of exact replacements applied atomically"));
    edits_prop.insert("items", edit_item);

    let mut path_prop = Value::object();
    path_prop.insert("type", Value::from("string"));
    path_prop.insert("description", Value::from("File path to edit"));

    let mut props = BTreeMap::new();
    props.insert("path".to_string(), path_prop);
    props.insert("edits".to_string(), edits_prop);

    let mut params = Value::object();
    params.insert("type", Value::from("object"));
    params.insert("properties", Value::Object(props));
    params.insert(
        "required",
        Value::Array(vec![Value::from("path"), Value::from("edits")]),
    );

    let mut func = Value::object();
    func.insert("name", Value::from("multi_edit"));
    func.insert(
        "description",
        Value::from("Apply multiple exact target->replacement edits to a single file atomically (all succeed or none are written)."),
    );
    func.insert("parameters", params);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
}

fn todo_schema() -> Value {
    let mut item_props = BTreeMap::new();
    let mut content = Value::object();
    content.insert("type", Value::from("string"));
    content.insert("description", Value::from("Short task title"));
    item_props.insert("content".to_string(), content);

    let mut status = Value::object();
    status.insert("type", Value::from("string"));
    status.insert(
        "enum",
        Value::Array(vec![
            Value::from("pending"),
            Value::from("in_progress"),
            Value::from("done"),
        ]),
    );
    item_props.insert("status".to_string(), status);

    let mut item_schema = Value::object();
    item_schema.insert("type", Value::from("object"));
    item_schema.insert("properties", Value::Object(item_props));
    item_schema.insert(
        "required",
        Value::Array(vec![Value::from("content"), Value::from("status")]),
    );

    let mut todos_prop = Value::object();
    todos_prop.insert("type", Value::from("array"));
    todos_prop.insert("items", item_schema);

    let mut props = BTreeMap::new();
    props.insert("todos".to_string(), todos_prop);

    let mut params = Value::object();
    params.insert("type", Value::from("object"));
    params.insert("properties", Value::Object(props));
    params.insert("required", Value::Array(vec![Value::from("todos")]));

    let mut func = Value::object();
    func.insert("name", Value::from("todo_write"));
    func.insert(
        "description",
        Value::from("Replace the current structured task checklist to track multi-step work."),
    );
    func.insert("parameters", params);

    let mut wrapper = Value::object();
    wrapper.insert("type", Value::from("function"));
    wrapper.insert("function", func);
    wrapper
}

pub fn execute_tool_with_cancel(
    name: &str,
    args: &Value,
    cwd: &Path,
    skills: &[Skill],
    todos: &mut Vec<TodoItem>,
    cancel_flag: Option<&AtomicBool>,
) -> ToolOutcome {
    match name {
        "read_file" => exec_read_file(args, cwd),
        "write_file" => exec_write_file(args, cwd),
        "edit_file" => exec_edit_file(args, cwd),
        "multi_edit" => exec_multi_edit(args, cwd),
        "glob_files" => exec_glob_files(args, cwd),
        "list_dir" => exec_list_dir(args, cwd),
        "search_files" => exec_search_files(args, cwd),
        "symbol_outline" => exec_symbol_outline(args, cwd),
        "git_status" => exec_git_status(args, cwd),
        "git_diff" => exec_git_diff(args, cwd),
        "git_log" => exec_git_log(args, cwd),
        "run_tests" => exec_run_tests(args, cwd, cancel_flag),
        "bash" => exec_bash(args, cwd, cancel_flag),
        "load_skill" => exec_load_skill(args, skills),
        "web_fetch" => exec_web_fetch(args),
        "web_search" => exec_web_search(args),
        "browser" => exec_browser(args, cwd),
        "todo_write" => exec_todo_write(args, todos),
        other => ToolOutcome::err(format!(
            "Unknown tool '{other}'. Valid tools: read_file, write_file, edit_file, multi_edit, glob_files, list_dir, search_files, symbol_outline, git_status, git_diff, git_log, run_tests, ask_user, bash, load_skill, todo_write, web_fetch, web_search, browser, task_start, task_status, task_logs, task_kill, swarm_run."
        )),
    }
}

fn resolve_path(raw: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn exec_read_file(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(raw) = args.get_str("path") else {
        return ToolOutcome::err("missing required parameter 'path'");
    };
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => return ToolOutcome::err(format!("Failed to stat {}: {e}", path.display())),
    };
    if !meta.is_file() {
        return ToolOutcome::err(format!("Not a regular file: {raw}"));
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return ToolOutcome::err(format!(
            "File too large to read: {raw} ({} bytes, max {MAX_READ_FILE_BYTES})",
            meta.len()
        ));
    }
    let raw_bytes = match read_bytes_bounded(&path, MAX_READ_FILE_BYTES as usize) {
        Ok(b) => b,
        Err(e) => return ToolOutcome::err(format!("Failed to read {}: {e}", path.display())),
    };
    let sample_len = raw_bytes.len().min(1024);
    if raw_bytes[..sample_len].contains(&0) {
        return ToolOutcome::err(format!(
            "Refusing to read binary file {} ({} bytes)",
            raw,
            raw_bytes.len()
        ));
    }
    let content = String::from_utf8_lossy(&raw_bytes).into_owned();
    let all_lines: Vec<&str> = content.lines().collect();
    let total = all_lines.len();
    let start = args.get_usize("start_line").unwrap_or(1).max(1);
    let end = args.get_usize("end_line").unwrap_or(total).min(total);
    if start > total && total > 0 {
        return ToolOutcome::err(format!("start_line {start} exceeds file length {total}"));
    }

    let mut out = String::new();
    let mut last_included = start.saturating_sub(1);
    if total > 0 {
        for idx in start..=end.max(start) {
            if let Some(line) = all_lines.get(idx - 1) {
                let entry = format!("{idx:>5} | {line}\n");
                if out.len() + entry.len() > MAX_OUTPUT_CHARS && !out.is_empty() {
                    out.push_str(&format!(
                        "\n[...truncated at line {idx}; call read_file with start_line={idx} end_line={end} to continue...]"
                    ));
                    break;
                }
                out.push_str(&entry);
                last_included = idx;
            }
        }
    }
    let shown = if total == 0 {
        0
    } else {
        last_included.saturating_sub(start) + 1
    };
    let preview = format!("Read {shown} lines ({start}..={last_included} of {total})");
    ToolOutcome::ok(out, preview)
}

fn exec_write_file(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(raw) = args.get_str("path") else {
        return ToolOutcome::err("missing required parameter 'path'");
    };
    let Some(content) = args.get_str("content") else {
        return ToolOutcome::err("missing required parameter 'content'");
    };
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    if let Ok(meta) = fs::metadata(&path)
        && meta.is_dir()
    {
        return ToolOutcome::err(format!("Cannot overwrite directory: {raw}"));
    }
    if let Err(e) = atomic_write(&path, content, None) {
        return ToolOutcome::err(format!("Failed to write {}: {e}", path.display()));
    }
    let lines = content.lines().count();
    let bytes = content.len();
    let msg = format!("Wrote {bytes} bytes ({lines} lines) to {raw}");
    ToolOutcome::ok(msg.clone(), msg)
}

fn exec_edit_file(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(raw) = args.get_str("path") else {
        return ToolOutcome::err("missing required parameter 'path'");
    };
    let Some(target) = args.get_str("target") else {
        return ToolOutcome::err("missing required parameter 'target'");
    };
    let Some(replacement) = args.get_str("replacement") else {
        return ToolOutcome::err("missing required parameter 'replacement'");
    };
    if target.is_empty() {
        return ToolOutcome::err("'target' must not be empty");
    }
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let original = match read_text_file_bounded(&path, raw) {
        Ok(c) => c,
        Err(e) => return ToolOutcome::err(e),
    };
    let count = original.matches(target).count();
    if count == 0 {
        return ToolOutcome::err(format!("Target snippet not found in {raw}"));
    }
    if count > 1 {
        return ToolOutcome::err(format!(
            "Target snippet matched {count} times in {raw}; provide more surrounding context"
        ));
    }
    let updated = original.replacen(target, replacement, 1);
    if let Err(e) = atomic_write(&path, &updated, None) {
        return ToolOutcome::err(format!("Failed to write {}: {e}", path.display()));
    }

    let diff = format_unified_diff(raw, &original, target, replacement);
    ToolOutcome::ok(format!("Edited {raw}\n{diff}"), diff)
}

fn exec_multi_edit(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(raw) = args.get_str("path") else {
        return ToolOutcome::err("missing required parameter 'path'");
    };
    let Some(edits) = args.get("edits").and_then(|v| v.as_array()) else {
        return ToolOutcome::err("missing required array parameter 'edits'");
    };
    if edits.is_empty() {
        return ToolOutcome::err("'edits' must contain at least one edit");
    }
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let original = match read_text_file_bounded(&path, raw) {
        Ok(c) => c,
        Err(e) => return ToolOutcome::err(e),
    };

    let mut working = original;
    let mut diffs = Vec::new();
    for (i, item) in edits.iter().enumerate() {
        let Some(target) = item.get_str("target") else {
            return ToolOutcome::err(format!("edit #{}: missing 'target'", i + 1));
        };
        let Some(replacement) = item.get_str("replacement") else {
            return ToolOutcome::err(format!("edit #{}: missing 'replacement'", i + 1));
        };
        if target.is_empty() {
            return ToolOutcome::err(format!("edit #{}: 'target' must not be empty", i + 1));
        }
        let count = working.matches(target).count();
        if count == 0 {
            return ToolOutcome::err(format!(
                "edit #{}: target snippet not found in {raw} (no changes written)",
                i + 1
            ));
        }
        if count > 1 {
            return ToolOutcome::err(format!(
                "edit #{}: target snippet matched {count} times in {raw}; provide more context (no changes written)",
                i + 1
            ));
        }
        diffs.push(format_unified_diff(raw, &working, target, replacement));
        working = working.replacen(target, replacement, 1);
    }

    if let Err(e) = atomic_write(&path, &working, None) {
        return ToolOutcome::err(format!("Failed to write {}: {e}", path.display()));
    }
    let combined = diffs.join("\n");
    ToolOutcome::ok(
        format!("Applied {} edits to {raw}\n{combined}", edits.len()),
        combined,
    )
}

/// Builds a compact unified diff with 1-based line numbers, context lines, and `+N -M` summary.
pub fn format_unified_diff(path: &str, original: &str, target: &str, replacement: &str) -> String {
    let orig_lines: Vec<&str> = original.lines().collect();
    let byte_pos = original.find(target).unwrap_or(0);
    let start_line_0 = original[..byte_pos]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        .min(orig_lines.len());
    let target_lines: Vec<&str> = target.lines().collect();
    let repl_lines: Vec<&str> = replacement.lines().collect();

    let added = repl_lines.len();
    let removed = target_lines.len();

    let ctx = 2usize;
    let ctx_before_start = start_line_0.saturating_sub(ctx);
    let ctx_after_start = (start_line_0 + target_lines.len()).min(orig_lines.len());
    let ctx_after_end = (ctx_after_start + ctx).min(orig_lines.len());

    let before_count = start_line_0 - ctx_before_start;
    let after_count = ctx_after_end - ctx_after_start;
    let old_start = ctx_before_start + 1;
    let old_count = before_count + removed + after_count;
    let new_count = before_count + added + after_count;

    let mut diff = String::new();
    diff.push_str(&format!(
        "--- {path}  (+{added} -{removed})\n@@ -{old_start},{old_count} +{old_start},{new_count} @@\n"
    ));

    for line in &orig_lines[ctx_before_start..start_line_0] {
        diff.push_str(&format!(" {line}\n"));
    }
    let max_body = 10usize;
    for l in target_lines.iter().take(max_body) {
        diff.push_str(&format!("-{l}\n"));
    }
    if target_lines.len() > max_body {
        diff.push_str(&format!("  … ({} more removed lines)\n", target_lines.len() - max_body));
    }
    for l in repl_lines.iter().take(max_body) {
        diff.push_str(&format!("+{l}\n"));
    }
    if repl_lines.len() > max_body {
        diff.push_str(&format!("  … ({} more added lines)\n", repl_lines.len() - max_body));
    }
    for line in &orig_lines[ctx_after_start..ctx_after_end] {
        diff.push_str(&format!(" {line}\n"));
    }
    diff.trim_end().to_string()
}

/// Computes a preview for confirmation prompts before running mutating tools.
pub fn preview_tool_action(name: &str, args: &Value, cwd: &Path) -> Option<String> {
    match name {
        "edit_file" => {
            let raw = args.get_str("path")?;
            let target = args.get_str("target")?;
            let replacement = args.get_str("replacement")?;
            if target.is_empty() {
                return None;
            }
            let path = resolve_confined_path(raw, cwd).ok()?;
            let original = read_text_file_bounded(&path, raw).ok()?;
            if original.matches(target).count() != 1 {
                return None;
            }
            Some(format_unified_diff(raw, &original, target, replacement))
        }
        "multi_edit" => {
            let raw = args.get_str("path")?;
            let edits = args.get("edits")?.as_array()?;
            let path = resolve_confined_path(raw, cwd).ok()?;
            let mut working = read_text_file_bounded(&path, raw).ok()?;
            let mut diffs = Vec::new();
            for item in edits {
                let target = item.get_str("target")?;
                let replacement = item.get_str("replacement")?;
                if target.is_empty() || working.matches(target).count() != 1 {
                    return None;
                }
                diffs.push(format_unified_diff(raw, &working, target, replacement));
                working = working.replacen(target, replacement, 1);
            }
            Some(diffs.join("\n"))
        }
        "write_file" => {
            let raw = args.get_str("path")?;
            let content = args.get_str("content")?;
            let path = resolve_confined_path(raw, cwd).ok()?;
            let exists = path.exists();
            let lines = content.lines().count();
            let bytes = content.len();
            let verb = if exists { "overwrite" } else { "create" };
            let mut out = format!("{verb} {raw} (+{lines} lines, {bytes} bytes)");
            for line in content.lines().take(6) {
                out.push_str(&format!("\n+{line}"));
            }
            if lines > 6 {
                out.push_str(&format!("\n  … ({} more lines)", lines - 6));
            }
            Some(out)
        }
        _ => None,
    }
}

/// Public helper for resolving tool paths against `cwd`.
pub fn resolve_tool_path(raw: &str, cwd: &Path) -> PathBuf {
    resolve_path(raw, cwd)
}

fn exec_list_dir(args: &Value, cwd: &Path) -> ToolOutcome {
    let raw = args.get_str("path").unwrap_or(".");
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let entries = match fs::read_dir(&path) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(format!("Failed to list {}: {e}", path.display())),
    };
    let mut rows: Vec<(bool, String, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(entry.path()).ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        rows.push((is_dir, name, size));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out = String::new();
    for (is_dir, name, size) in &rows {
        if *is_dir {
            out.push_str(&format!("dir   {name}/\n"));
        } else {
            out.push_str(&format!("{size:>5} {name}\n"));
        }
    }
    let preview = format!("{} entries in {raw}", rows.len());
    ToolOutcome::ok(cap_output(out), preview)
}

fn exec_glob_files(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(pattern) = args.get_str("pattern") else {
        return ToolOutcome::err("missing required parameter 'pattern'");
    };
    let raw_path = args.get_str("path").unwrap_or(".");
    let root = match resolve_confined_path(raw_path, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let base = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut hits = Vec::new();
    walk_glob(&root, &base, pattern, &mut hits, 300, 0);
    hits.sort();
    if hits.is_empty() {
        return ToolOutcome::ok("No files matched.", "0 matches");
    }
    let preview = format!("{} files match \"{pattern}\"", hits.len());
    ToolOutcome::ok(cap_output(hits.join("\n")), preview)
}

fn walk_glob(
    dir: &Path,
    base: &Path,
    pattern: &str,
    out: &mut Vec<String>,
    limit: usize,
    depth: usize,
) {
    if out.len() >= limit || depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        // Never follow symlinks during traversal to avoid cycles and workspace escapes.
        if ft.is_symlink() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if ft.is_dir() {
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | "build" | ".venv" | "__pycache__"
            ) {
                continue;
            }
            walk_glob(&path, base, pattern, out, limit, depth + 1);
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let candidate = if pattern.contains('/') {
                rel.as_str()
            } else {
                name.as_str()
            };
            if glob_match(pattern, candidate) || glob_match(pattern, &rel) {
                out.push(rel);
            }
        }
    }
}

/// Zero-dependency iterative DP glob matcher supporting `*`, `?`, and `**`.
/// Runs in O(pattern_len * text_len) worst-case time without recursion or backtracking blowup.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Collapse consecutive `**` / `*` tokens into compact match ops.
    #[derive(Clone, Copy)]
    enum Tok {
        DoubleStar,
        Star,
        AnyNonSlash,
        Lit(char),
    }
    let mut toks = Vec::with_capacity(p.len());
    let mut i = 0usize;
    while i < p.len() {
        if p[i] == '*' {
            if i + 1 < p.len() && p[i + 1] == '*' {
                i += 2;
                while i < p.len() && p[i] == '*' {
                    i += 1;
                }
                if i < p.len() && p[i] == '/' {
                    i += 1;
                }
                if !matches!(toks.last(), Some(Tok::DoubleStar)) {
                    toks.push(Tok::DoubleStar);
                }
            } else {
                if !matches!(toks.last(), Some(Tok::Star | Tok::DoubleStar)) {
                    toks.push(Tok::Star);
                }
                i += 1;
            }
        } else if p[i] == '?' {
            toks.push(Tok::AnyNonSlash);
            i += 1;
        } else {
            toks.push(Tok::Lit(p[i]));
            i += 1;
        }
    }

    let n = t.len();
    let mut prev = vec![false; n + 1];
    let mut curr = vec![false; n + 1];
    prev[0] = true;

    for tok in toks {
        curr.fill(false);
        match tok {
            Tok::DoubleStar => {
                let mut seen = false;
                for j in 0..=n {
                    seen |= prev[j];
                    curr[j] = seen;
                }
            }
            Tok::Star => {
                for j in 0..=n {
                    if prev[j] || (j > 0 && curr[j - 1] && t[j - 1] != '/') {
                        curr[j] = true;
                    }
                }
            }
            Tok::AnyNonSlash => {
                for j in 0..n {
                    if prev[j] && t[j] != '/' {
                        curr[j + 1] = true;
                    }
                }
            }
            Tok::Lit(c) => {
                for j in 0..n {
                    if prev[j] && t[j] == c {
                        curr[j + 1] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Lists workspace files (skipping build/VCS dirs) for `@file` completion.
pub fn list_workspace_files(cwd: &Path, limit: usize) -> Vec<String> {
    let base = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut out = Vec::new();
    walk_glob(&base, &base, "**/*", &mut out, limit, 0);
    out.sort();
    out
}

fn exec_search_files(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(pattern) = args.get_str("pattern") else {
        return ToolOutcome::err("missing required parameter 'pattern'");
    };
    if pattern.is_empty() {
        return ToolOutcome::err("'pattern' must not be empty");
    }
    let raw_path = args.get_str("path").unwrap_or(".");
    let file_glob = args.get_str("glob");
    let case_insensitive = args.get_bool("case_insensitive").unwrap_or(false);
    let root = match resolve_confined_path(raw_path, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let base = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let needle_low = if case_insensitive {
        pattern.to_ascii_lowercase()
    } else {
        String::new()
    };
    let mut matches = Vec::new();
    walk_search(
        &root,
        &base,
        pattern,
        if case_insensitive {
            Some(needle_low.as_str())
        } else {
            None
        },
        file_glob,
        &mut matches,
        120,
        0,
    );
    if matches.is_empty() {
        return ToolOutcome::ok("No matches found.", "0 matches");
    }
    let preview = format!("{} matches for \"{pattern}\"", matches.len());
    ToolOutcome::ok(cap_output(matches.join("\n")), preview)
}

#[allow(clippy::too_many_arguments)]
fn walk_search(
    dir: &Path,
    base: &Path,
    pattern: &str,
    needle_low: Option<&str>,
    file_glob: Option<&str>,
    out: &mut Vec<String>,
    limit: usize,
    depth: usize,
) {
    if out.len() >= limit || depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if ft.is_dir() {
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | "build" | ".venv" | "__pycache__"
            ) {
                continue;
            }
            walk_search(
                &path,
                base,
                pattern,
                needle_low,
                file_glob,
                out,
                limit,
                depth + 1,
            );
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if let Some(g) = file_glob
                && !glob_match(g, &name)
                && !glob_match(g, &rel)
            {
                continue;
            }
            if meta.len() <= 1_000_000
                && let Ok(bytes) = read_bytes_bounded(&path, 1_000_000)
                && !bytes[..bytes.len().min(1024)].contains(&0)
                && let Ok(text) = String::from_utf8(bytes)
            {
                for (idx, line) in text.lines().enumerate() {
                    let hit = match needle_low {
                        Some(low) => line.to_ascii_lowercase().contains(low),
                        None => line.contains(pattern),
                    };
                    if hit {
                        out.push(format!("{rel}:{}: {}", idx + 1, line.trim()));
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn exec_bash(args: &Value, cwd: &Path, cancel_flag: Option<&AtomicBool>) -> ToolOutcome {
    let Some(cmd_str) = args.get_str("command") else {
        return ToolOutcome::err("missing required parameter 'command'");
    };
    if !cwd.is_dir() {
        return ToolOutcome::err(format!("Working directory does not exist: {}", cwd.display()));
    }
    let mut cmd = Command::new("/bin/zsh");
    cmd.arg("-lc").arg(cmd_str).current_dir(cwd);

    let out = match run_command_bounded(
        &mut cmd,
        Duration::from_secs(BASH_TIMEOUT_SECS),
        MAX_SUBPROCESS_BYTES,
        cancel_flag,
        "Command",
    ) {
        Ok(o) => o,
        Err(e) => return ToolOutcome::err(e),
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(&stdout);
        if out.stdout_truncated {
            combined.push_str("\n[...stdout truncated at 2 MB...]");
        }
    }
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("[stderr]\n");
        combined.push_str(&stderr);
        if out.stderr_truncated {
            combined.push_str("\n[...stderr truncated at 2 MB...]");
        }
    }
    let code = out.status.code().unwrap_or(-1);
    if !out.status.success() {
        let body = if combined.trim().is_empty() {
            format!("exit code {code}")
        } else {
            format!("exit code {code}\n{}", cap_output(combined))
        };
        return ToolOutcome {
            preview: body.clone(),
            content: body,
            is_error: true,
        };
    }
    let body = if combined.trim().is_empty() {
        "(no output)".to_string()
    } else {
        cap_output(combined)
    };
    ToolOutcome::ok(body.clone(), body)
}

fn exec_load_skill(args: &Value, skills: &[Skill]) -> ToolOutcome {
    let Some(name) = args.get_str("name") else {
        return ToolOutcome::err("missing required parameter 'name'");
    };
    let needle = name.trim().to_lowercase();
    if let Some(skill) = skills.iter().find(|s| s.name.to_lowercase() == needle) {
        let msg = format!(
            "# Skill: {}\n{}\n\n{}",
            skill.name, skill.description, skill.body
        );
        ToolOutcome::ok(msg, format!("Loaded skill '{}'", skill.name))
    } else {
        let avail: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        ToolOutcome::err(format!(
            "Skill '{name}' not found. Available: {}",
            if avail.is_empty() {
                "none".to_string()
            } else {
                avail.join(", ")
            }
        ))
    }
}

fn exec_todo_write(args: &Value, todos: &mut Vec<TodoItem>) -> ToolOutcome {
    let Some(arr) = args.get("todos").and_then(|v| v.as_array()) else {
        return ToolOutcome::err("missing required array parameter 'todos'");
    };
    todos.clear();
    let mut lines = Vec::new();
    for item in arr {
        let content = item.get_str("content").unwrap_or("").trim().to_string();
        let status = item.get_str("status").unwrap_or("pending").to_string();
        if !content.is_empty() {
            let icon = match status.as_str() {
                "done" => "✓",
                "in_progress" => "◐",
                _ => "○",
            };
            lines.push(format!("{icon} {content}"));
            todos.push(TodoItem { content, status });
        }
    }
    let summary = if lines.is_empty() {
        "Cleared todo list".to_string()
    } else {
        lines.join("\n")
    };
    ToolOutcome::ok(summary.clone(), summary)
}

fn cap_output(s: String) -> String {
    if s.len() <= MAX_OUTPUT_CHARS {
        return s;
    }
    let mut end = MAX_OUTPUT_CHARS;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n[...truncated {} bytes...]",
        &s[..end],
        s.len() - end
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_includes_line_numbers_context_and_counts() {
        let orig = "line 1\nline 2\nold a\nold b\nline 5\nline 6\n";
        let diff = format_unified_diff("demo.rs", orig, "old a\nold b", "new a\nnew b\nnew c");
        assert!(diff.contains("--- demo.rs  (+3 -2)"));
        assert!(diff.contains("@@ -1,6 +1,7 @@"));
        assert!(diff.contains(" line 1"));
        assert!(diff.contains(" line 2"));
        assert!(diff.contains("-old a"));
        assert!(diff.contains("+new c"));
        assert!(diff.contains(" line 5"));
    }

    #[test]
    fn glob_match_supports_single_double_star_and_qmark() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "main.rs"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
    }

    #[test]
    fn multi_edit_is_atomic_on_error() {
        let dir = std::env::temp_dir().join(format!("velox_multi_edit_dir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("sample.txt");
        fs::write(&tmp, "alpha\nbeta\ngamma\n").unwrap();
        let bad = Value::parse(
            r#"{"path":"sample.txt","edits":[{"target":"alpha","replacement":"ALPHA"},{"target":"MISSING","replacement":"X"}]}"#,
        )
        .unwrap();
        let res = exec_multi_edit(&bad, &dir);
        assert!(res.is_error);
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "alpha\nbeta\ngamma\n");

        let ok = Value::parse(
            r#"{"path":"sample.txt","edits":[{"target":"alpha","replacement":"ALPHA"},{"target":"gamma","replacement":"GAMMA"}]}"#,
        )
        .unwrap();
        let res2 = exec_multi_edit(&ok, &dir);
        assert!(!res2.is_error);
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "ALPHA\nbeta\nGAMMA\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_confinement_blocks_traversal_absolute_nul_and_symlink_escape() {
        let base = std::env::temp_dir().join(format!("velox_confine_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(ws.join("ok.txt"), "hi").unwrap();
        fs::write(outside.join("secret.txt"), "nope").unwrap();

        assert!(resolve_confined_path("ok.txt", &ws).is_ok());
        assert!(resolve_confined_path("new/sub/file.txt", &ws).is_ok());
        assert!(resolve_confined_path("", &ws).is_err());
        assert!(resolve_confined_path("ok\0.txt", &ws).is_err());
        assert!(resolve_confined_path("../outside/secret.txt", &ws).is_err());
        assert!(resolve_confined_path(&outside.join("secret.txt").to_string_lossy(), &ws).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("link_secret")).unwrap();
            assert!(resolve_confined_path("link_secret", &ws).is_err());
            std::os::unix::fs::symlink(&outside, ws.join("link_dir")).unwrap();
            assert!(resolve_confined_path("link_dir/new_file.txt", &ws).is_err());
            std::os::unix::fs::symlink(outside.join("missing.txt"), ws.join("dangling")).unwrap();
            assert!(resolve_confined_path("dangling", &ws).is_err());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn walk_glob_and_search_do_not_loop_on_cyclic_symlinks() {
        let base = std::env::temp_dir().join(format!("velox_symlink_loop_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.rs"), "needle_here").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&base, sub.join("loop")).unwrap();

        let glob_res = exec_glob_files(&Value::parse(r#"{"pattern":"**/*.rs"}"#).unwrap(), &base);
        assert!(!glob_res.is_error);
        assert_eq!(glob_res.content.trim(), "sub/a.rs");

        let search_res =
            exec_search_files(&Value::parse(r#"{"pattern":"needle_here"}"#).unwrap(), &base);
        assert!(!search_res.is_error);
        assert!(search_res.content.contains("sub/a.rs:1:"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn glob_match_handles_adversarial_stars_without_backtracking() {
        let pat = "a*a*a*a*a*a*a*a*a*a*b";
        let txt = "a".repeat(60);
        assert!(!glob_match(pat, &txt));
        let pat2 = "**/**/**/**/foo.rs";
        assert!(glob_match(pat2, "x/y/z/foo.rs"));
    }

    #[test]
    fn exec_bash_handles_large_stdout_without_deadlock() {
        let args = Value::parse(r#"{"command":"seq 1 20000"}"#).unwrap();
        let res = exec_bash(&args, Path::new("."), None);
        assert!(!res.is_error, "{}", res.content);
        assert!(res.content.contains("1\n"));
        assert!(res.content.contains("[...truncated"));
    }

    #[test]
    fn read_file_rejects_binary_and_directory() {
        let dir = std::env::temp_dir().join(format!("velox_read_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("subdir")).unwrap();
        fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let r_dir = exec_read_file(&Value::parse(r#"{"path":"subdir"}"#).unwrap(), &dir);
        assert!(r_dir.is_error);
        let r_bin = exec_read_file(&Value::parse(r#"{"path":"bin.dat"}"#).unwrap(), &dir);
        assert!(r_bin.is_error);
        assert!(r_bin.content.contains("binary"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_diff_does_not_panic_on_non_matching_target() {
        let diff = format_unified_diff("x.rs", "a\nb\n", "missing", "repl");
        assert!(diff.contains("--- x.rs"));
    }

    #[test]
    fn cap_output_respects_utf8_boundaries() {
        let s = "é".repeat(MAX_OUTPUT_CHARS);
        let capped = cap_output(s);
        assert!(capped.contains("[...truncated"));
    }

    #[test]
    fn tool_summary_formats_unknown_and_complex_args_without_raw_json() {
        let unknown = Value::parse(r#"{"command":"ls -la","timeout":30}"#).unwrap();
        let s = tool_summary("custom_shell", &unknown);
        assert_eq!(s, "command=\"ls -la\", timeout=30");
        assert!(!s.contains('{') && !s.contains('}'));

        let empty = Value::object();
        assert_eq!(tool_summary("custom_noop", &empty), "");

        let nested = Value::parse(r#"{"items":["a","b","c"],"meta":{"a":1,"b":2,"c":3}}"#).unwrap();
        let ns = tool_summary("custom_batch", &nested);
        assert_eq!(ns, "items=3 items, meta=3 fields");

        let read_range =
            Value::parse(r#"{"path":"src/main.rs","start_line":10,"end_line":40}"#).unwrap();
        assert_eq!(tool_summary("read_file", &read_range), "src/main.rs (10..40)");

        let multi = Value::parse(
            r#"{"path":"src/lib.rs","edits":[{"target":"a","replacement":"b"},{"target":"c","replacement":"d"}]}"#,
        )
        .unwrap();
        assert_eq!(tool_summary("multi_edit", &multi), "src/lib.rs (2 edits)");

        let alias = Value::parse(r#"{"file_path":"README.md"}"#).unwrap();
        assert_eq!(tool_summary("read_file", &alias), "README.md");

        let many = Value::parse(r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6}"#).unwrap();
        let ms = format_tool_args_human(&many);
        assert!(ms.contains("+2 more"));
        assert!(!ms.contains('{'));
    }

    #[test]
    fn tool_profile_parse_and_counts() {
        assert_eq!(ToolProfile::default(), ToolProfile::Coding);
        assert_eq!(ToolProfile::parse("minimal"), Some(ToolProfile::Minimal));
        assert_eq!(ToolProfile::parse("CODING"), Some(ToolProfile::Coding));
        assert_eq!(ToolProfile::parse("full"), Some(ToolProfile::Full));
        assert_eq!(ToolProfile::parse("bogus"), None);

        assert_eq!(tool_schemas_for_profile(ToolProfile::Minimal, true).len(), 5);
        assert_eq!(tool_schemas_for_profile(ToolProfile::Coding, false).len(), 18);
        assert_eq!(tool_schemas_for_profile(ToolProfile::Coding, true).len(), 19);
        assert_eq!(tool_schemas_for_profile(ToolProfile::Full, false).len(), 23);
        assert_eq!(tool_schemas_for_profile(ToolProfile::Full, true).len(), 24);
        assert_eq!(tool_schemas().len(), 24);

        let schema_names = |schemas: Vec<Value>| -> Vec<String> {
            schemas
                .into_iter()
                .filter_map(|s| s.get("function")?.get_str("name").map(str::to_string))
                .collect()
        };
        let coding = schema_names(tool_schemas_for_profile(ToolProfile::Coding, false));
        assert!(coding.contains(&"web_search".to_string()));
        assert!(coding.contains(&"web_fetch".to_string()));
        assert!(!coding.contains(&"browser".to_string()));

        let minimal = schema_names(tool_schemas_for_profile(ToolProfile::Minimal, false));
        assert!(!minimal.contains(&"web_search".to_string()));
        assert!(!minimal.contains(&"web_fetch".to_string()));
        assert!(!minimal.contains(&"browser".to_string()));

        let full = schema_names(tool_schemas_for_profile(ToolProfile::Full, false));
        assert!(full.contains(&"web_search".to_string()));
        assert!(full.contains(&"web_fetch".to_string()));
        assert!(full.contains(&"browser".to_string()));
    }

    #[test]
    fn worker_schemas_filter_ui_task_and_mutating_tools() {
        let names = |schemas: Vec<Value>| -> Vec<String> {
            schemas
                .into_iter()
                .filter_map(|s| s.get("function")?.get_str("name").map(str::to_string))
                .collect()
        };
        let ro = names(tool_schemas_for_worker(true));
        assert!(ro.contains(&"git_status".to_string()));
        assert!(ro.contains(&"git_diff".to_string()));
        assert!(ro.contains(&"git_log".to_string()));
        assert!(ro.contains(&"symbol_outline".to_string()));
        assert!(ro.contains(&"board_post".to_string()));
        assert!(ro.contains(&"board_read".to_string()));
        for forbidden in [
            "swarm_run",
            "ask_user",
            "task_start",
            "task_status",
            "task_logs",
            "task_kill",
            "run_tests",
            "write_file",
            "edit_file",
            "bash",
            "browser",
        ] {
            assert!(!ro.contains(&forbidden.to_string()), "read-only worker leaked {forbidden}");
        }

        let rw = names(tool_schemas_for_worker(false));
        assert!(rw.contains(&"edit_file".to_string()));
        assert!(rw.contains(&"run_tests".to_string()));
        assert!(!rw.contains(&"ask_user".to_string()));
        assert!(!rw.contains(&"task_start".to_string()));
        assert!(!rw.contains(&"swarm_run".to_string()));
    }
}
