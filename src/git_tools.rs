//! Zero-dependency git inspection tools (`git_status`, `git_diff`, `git_log`).
//!
//! Invokes system `git` directly via `Command::arg` (never through a shell) and
//! caps output cleanly for small local LLM context windows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use crate::json::Value;
use crate::tools::{ToolOutcome, resolve_confined_path, run_command_bounded};

const MAX_OUTPUT_CHARS: usize = 12_000;
const GIT_TIMEOUT_SECS: u64 = 30;
const MAX_GIT_BYTES: usize = 2 * 1024 * 1024;
const MAX_REF_LEN: usize = 256;
const DEFAULT_LOG_LIMIT: usize = 10;
const MIN_LOG_LIMIT: usize = 1;
const MAX_LOG_LIMIT: usize = 50;

struct GitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
}

fn ok(content: impl Into<String>, preview: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        content: content.into(),
        preview: preview.into(),
        is_error: false,
    }
}

fn make_fn_schema(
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

/// OpenAI JSON schema for `git_status`.
pub fn git_status_schema() -> Value {
    make_fn_schema(
        "git_status",
        "Show a compact summary of the current git branch and working tree status.",
        vec![],
    )
}

/// OpenAI JSON schema for `git_diff`.
pub fn git_diff_schema() -> Value {
    make_fn_schema(
        "git_diff",
        "Inspect git diff output without invoking a shell. Supports staged changes, ref comparisons, --stat, and path scoping.",
        vec![
            (
                "path",
                "string",
                "Optional file or directory path to scope the diff",
                false,
            ),
            (
                "staged",
                "boolean",
                "If true, diff staged index changes (--cached)",
                false,
            ),
            (
                "ref_spec",
                "string",
                "Optional git revision or range (e.g. 'HEAD~1', 'main', 'main..HEAD')",
                false,
            ),
            (
                "stat",
                "boolean",
                "If true, show diffstat summary only (--stat)",
                false,
            ),
        ],
    )
}

/// OpenAI JSON schema for `git_log`.
pub fn git_log_schema() -> Value {
    make_fn_schema(
        "git_log",
        "Show recent git commits in compact format (short hash, date, author, subject, decorations).",
        vec![
            (
                "limit",
                "integer",
                "Maximum number of commits to show (default: 10, max: 50)",
                false,
            ),
            (
                "path",
                "string",
                "Optional file or directory path to filter commit history",
                false,
            ),
        ],
    )
}

/// Execute `git_status`: compact branch and porcelain status summary.
pub fn exec_git_status(_args: &Value, cwd: &Path) -> ToolOutcome {
    let args = build_git_status_args();
    let output = match run_git(&args, cwd) {
        Ok(out) => out,
        Err(msg) => return ToolOutcome::err(msg),
    };
    if !output.status.success() {
        return ToolOutcome::err(format_git_failure(&output, cwd));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body, preview) = format_git_status(&stdout);
    ok(cap_output(body, None), preview)
}

/// Execute `git_diff`: direct `Command::arg` invocation with capped output.
pub fn exec_git_diff(args: &Value, cwd: &Path) -> ToolOutcome {
    let staged = args.get_bool("staged").unwrap_or(false);
    let stat = args.get_bool("stat").unwrap_or(false);
    let ref_spec = match sanitize_ref_spec(args.get_str("ref_spec")) {
        Ok(r) => r,
        Err(e) => return ToolOutcome::err(e),
    };
    let path = match resolve_optional_path(args.get_str("path"), cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };

    let mut git_args = build_git_diff_args(staged, stat, ref_spec.as_deref(), path.as_deref());
    // Never invoke repo-configured external diff drivers or textconv filters.
    git_args.insert(2, "--no-ext-diff".to_string());
    git_args.insert(3, "--no-textconv".to_string());
    let output = match run_git(&git_args, cwd) {
        Ok(out) => out,
        Err(msg) => return ToolOutcome::err(msg),
    };
    if !output.status.success() {
        return ToolOutcome::err(format_git_failure(&output, cwd));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        let msg = if staged {
            "No staged changes."
        } else if ref_spec.is_some() {
            "No differences for ref_spec."
        } else {
            "No unstaged changes."
        };
        return ok(msg, msg);
    }

    let preview = diff_preview(&stdout, staged, stat, ref_spec.as_deref());
    let hint = if stat {
        None
    } else {
        Some("use stat=true or path=... to narrow")
    };
    let mut body = cap_output(stdout.into_owned(), hint);
    if output.stdout_truncated && !body.contains("[...truncated") {
        body.push_str("\n\n[...output truncated at 2 MB...]");
    }
    ok(body, preview)
}

/// Execute `git_log`: compact recent commit history.
pub fn exec_git_log(args: &Value, cwd: &Path) -> ToolOutcome {
    let limit = clamp_log_limit(args.get("limit").and_then(|v| v.as_i64()));
    let path = match resolve_optional_path(args.get_str("path"), cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };

    let git_args = build_git_log_args(limit, path.as_deref());
    let output = match run_git(&git_args, cwd) {
        Ok(out) => out,
        Err(msg) => return ToolOutcome::err(msg),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_ascii_lowercase().contains("does not have any commits yet") {
            return ok("No commits yet.", "0 commits");
        }
        return ToolOutcome::err(format_git_failure(&output, cwd));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim_end();
    if trimmed.is_empty() {
        return ok("No commits found.", "0 commits");
    }

    let count = trimmed.lines().count();
    let preview = if count == 1 {
        "1 commit".to_string()
    } else {
        format!("{count} commits")
    };
    ok(cap_output(trimmed.to_string(), None), preview)
}

fn run_git(args: &[String], cwd: &Path) -> Result<GitOutput, String> {
    if !cwd.is_dir() {
        return Err(format!("Working directory does not exist: {}", cwd.display()));
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.pager=cat",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "diff.external=",
    ])
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_PAGER", "cat")
    .current_dir(cwd);

    let out = run_command_bounded(
        &mut cmd,
        Duration::from_secs(GIT_TIMEOUT_SECS),
        MAX_GIT_BYTES,
        None,
        "git",
    )?;
    Ok(GitOutput {
        status: out.status,
        stdout: out.stdout,
        stderr: out.stderr,
        stdout_truncated: out.stdout_truncated,
    })
}

fn format_git_failure(output: &GitOutput, cwd: &Path) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    if trimmed.to_ascii_lowercase().contains("not a git repository") {
        return format!("Not a git repository: {}", cwd.display());
    }
    if trimmed.is_empty() {
        let code = output.status.code().unwrap_or(-1);
        format!("git exited with code {code}")
    } else {
        format!("git error: {}", cap_output(trimmed.to_string(), None))
    }
}

fn resolve_optional_path(raw: Option<&str>, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    resolve_confined_path(trimmed, cwd).map(Some)
}

fn sanitize_ref_spec(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_REF_LEN {
        return Err(format!(
            "Invalid ref_spec: exceeds maximum length of {MAX_REF_LEN} chars"
        ));
    }
    if trimmed.starts_with('-') || trimmed.starts_with(':') {
        return Err(format!(
            "Invalid ref_spec '{trimmed}': must not start with '-' or ':'"
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "Invalid ref_spec '{trimmed}': must not contain whitespace or control characters"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn clamp_log_limit(raw: Option<i64>) -> usize {
    match raw {
        None => DEFAULT_LOG_LIMIT,
        Some(n) => {
            if n < MIN_LOG_LIMIT as i64 {
                MIN_LOG_LIMIT
            } else if n > MAX_LOG_LIMIT as i64 {
                MAX_LOG_LIMIT
            } else {
                n as usize
            }
        }
    }
}

fn build_git_status_args() -> Vec<String> {
    vec![
        "--no-pager".to_string(),
        "status".to_string(),
        "--porcelain=v1".to_string(),
        "-b".to_string(),
        "--untracked-files=normal".to_string(),
    ]
}

fn build_git_diff_args(
    staged: bool,
    stat: bool,
    ref_spec: Option<&str>,
    path: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "--no-pager".to_string(),
        "diff".to_string(),
        "--no-color".to_string(),
    ];
    if staged {
        args.push("--cached".to_string());
    }
    if stat {
        args.push("--stat".to_string());
    }
    if let Some(r) = ref_spec {
        args.push(r.to_string());
    }
    if let Some(p) = path {
        args.push("--".to_string());
        args.push(p.to_string_lossy().into_owned());
    }
    args
}

fn build_git_log_args(limit: usize, path: Option<&Path>) -> Vec<String> {
    let clamped = limit.clamp(MIN_LOG_LIMIT, MAX_LOG_LIMIT);
    let mut args = vec![
        "--no-pager".to_string(),
        "log".to_string(),
        "--no-color".to_string(),
        "-n".to_string(),
        clamped.to_string(),
        "--date=short".to_string(),
        "--pretty=format:%h %ad %an: %s%d".to_string(),
    ];
    if let Some(p) = path {
        args.push("--".to_string());
        args.push(p.to_string_lossy().into_owned());
    }
    args
}

fn format_git_status(porcelain: &str) -> (String, String) {
    let mut branch_display = "unknown".to_string();
    let mut branch_short = "unknown".to_string();
    let mut conflicts = Vec::new();
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();

    for line in porcelain.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            if let Some(b) = rest.strip_prefix("No commits yet on ") {
                branch_short = b.trim().to_string();
                branch_display = format!("{branch_short} (no commits yet)");
            } else if let Some(b) = rest.strip_prefix("Initial commit on ") {
                branch_short = b.trim().to_string();
                branch_display = format!("{branch_short} (no commits yet)");
            } else if rest.starts_with("HEAD (no branch)") {
                branch_short = "HEAD (detached)".to_string();
                branch_display = branch_short.clone();
            } else {
                branch_display = rest.trim().to_string();
                branch_short = rest
                    .split("...")
                    .next()
                    .unwrap_or(rest)
                    .split_whitespace()
                    .next()
                    .unwrap_or(rest)
                    .to_string();
            }
            continue;
        }
        if line.len() < 4 || !line.is_char_boundary(2) || !line.is_char_boundary(3) {
            continue;
        }
        let xy = &line[..2];
        let entry = &line[3..];
        let mut chars = xy.chars();
        let x = chars.next().unwrap_or(' ');
        let y = chars.next().unwrap_or(' ');

        if xy == "??" {
            untracked.push(entry.to_string());
        } else if xy == "!!" {
            continue;
        } else if matches!(xy, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU") {
            conflicts.push(format!("{xy} {entry}"));
        } else {
            if x != ' ' {
                staged.push(format!("{x}  {entry}"));
            }
            if y != ' ' {
                unstaged.push(format!(" {y} {entry}"));
            }
        }
    }

    let mut counts = Vec::new();
    if !conflicts.is_empty() {
        counts.push(format!("{} conflicts", conflicts.len()));
    }
    if !staged.is_empty() {
        counts.push(format!("{} staged", staged.len()));
    }
    if !unstaged.is_empty() {
        counts.push(format!("{} unstaged", unstaged.len()));
    }
    if !untracked.is_empty() {
        counts.push(format!("{} untracked", untracked.len()));
    }

    let mut out = format!("Branch: {branch_display}");
    if counts.is_empty() {
        out.push_str("\nClean working tree.");
        return (out, format!("{branch_short} · clean"));
    }

    let summary = counts.join(", ");
    out.push_str(&format!("\nStatus: {summary}"));

    if !conflicts.is_empty() {
        out.push_str("\n\nConflicts:");
        for item in &conflicts {
            out.push_str(&format!("\n  {item}"));
        }
    }
    if !staged.is_empty() {
        out.push_str("\n\nStaged:");
        for item in &staged {
            out.push_str(&format!("\n  {item}"));
        }
    }
    if !unstaged.is_empty() {
        out.push_str("\n\nUnstaged:");
        for item in &unstaged {
            out.push_str(&format!("\n  {item}"));
        }
    }
    if !untracked.is_empty() {
        out.push_str("\n\nUntracked:");
        for item in &untracked {
            out.push_str(&format!("\n  ?? {item}"));
        }
    }

    (out, format!("{branch_short} · {summary}"))
}

fn diff_preview(stdout: &str, staged: bool, stat: bool, ref_spec: Option<&str>) -> String {
    if stat
        && let Some(last) = stdout.lines().rev().find(|l| !l.trim().is_empty())
    {
        return last.trim().to_string();
    }
    let files = stdout
        .lines()
        .filter(|l| l.starts_with("diff --git "))
        .count();
    let added = stdout
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .count();
    let removed = stdout
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .count();
    let label = match (staged, ref_spec) {
        (true, Some(r)) => format!("staged vs {r}"),
        (true, None) => "staged".to_string(),
        (false, Some(r)) => format!("vs {r}"),
        (false, None) => "working tree".to_string(),
    };
    if files > 0 {
        let noun = if files == 1 { "file" } else { "files" };
        format!("{label} · {files} {noun} (+{added} -{removed})")
    } else {
        format!("{label} · {} lines", stdout.lines().count())
    }
}

fn cap_output(s: String, hint: Option<&str>) -> String {
    let total_chars = s.chars().count();
    if total_chars <= MAX_OUTPUT_CHARS {
        return s;
    }
    let cut = s
        .char_indices()
        .nth(MAX_OUTPUT_CHARS)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    let omitted = total_chars - MAX_OUTPUT_CHARS;
    match hint {
        Some(h) => format!(
            "{}\n\n[...truncated {omitted} chars ({h})...]",
            &s[..cut]
        ),
        None => format!("{}\n\n[...truncated {omitted} chars...]", &s[..cut]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "velox_git_tools_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn schemas_expose_expected_names_and_properties() {
        let status = git_status_schema();
        assert_eq!(
            status.get("function").and_then(|f| f.get_str("name")),
            Some("git_status")
        );

        let diff = git_diff_schema();
        let diff_props = diff
            .get("function")
            .and_then(|f| f.get("parameters"))
            .and_then(|p| p.get("properties"))
            .and_then(|p| p.as_object())
            .unwrap();
        assert_eq!(
            diff.get("function").and_then(|f| f.get_str("name")),
            Some("git_diff")
        );
        for key in ["path", "staged", "ref_spec", "stat"] {
            assert!(diff_props.contains_key(key), "missing diff prop {key}");
        }
        assert_eq!(diff_props["staged"].get_str("type"), Some("boolean"));
        assert_eq!(diff_props["stat"].get_str("type"), Some("boolean"));
        assert_eq!(diff_props["ref_spec"].get_str("type"), Some("string"));

        let log = git_log_schema();
        let log_props = log
            .get("function")
            .and_then(|f| f.get("parameters"))
            .and_then(|p| p.get("properties"))
            .and_then(|p| p.as_object())
            .unwrap();
        assert_eq!(
            log.get("function").and_then(|f| f.get_str("name")),
            Some("git_log")
        );
        assert_eq!(log_props["limit"].get_str("type"), Some("integer"));
        assert_eq!(log_props["path"].get_str("type"), Some("string"));
    }

    #[test]
    fn format_git_status_clean_and_dirty_and_unborn() {
        let (clean, preview) = format_git_status("## main...origin/main\n");
        assert!(clean.contains("Branch: main...origin/main"));
        assert!(clean.contains("Clean working tree."));
        assert_eq!(preview, "main · clean");

        let (unborn, unborn_prev) = format_git_status("## No commits yet on main\n?? a.rs\n");
        assert!(unborn.contains("Branch: main (no commits yet)"));
        assert!(unborn.contains("1 untracked"));
        assert!(unborn.contains("?? a.rs"));
        assert_eq!(unborn_prev, "main · 1 untracked");

        let sample = "## feat/x...origin/feat/x [ahead 2]\nM  src/a.rs\n M src/b.rs\nMM src/c.rs\nUU src/d.rs\n?? new.txt\n!! ignored.log\n";
        let (body, prev) = format_git_status(sample);
        assert!(body.contains("1 conflicts, 2 staged, 2 unstaged, 1 untracked"));
        assert!(body.contains("UU src/d.rs"));
        assert!(body.contains("M  src/a.rs"));
        assert!(body.contains(" M src/b.rs"));
        assert!(body.contains("M  src/c.rs"));
        assert!(body.contains(" M src/c.rs"));
        assert!(body.contains("?? new.txt"));
        assert!(!body.contains("ignored.log"));
        assert_eq!(
            prev,
            "feat/x · 1 conflicts, 2 staged, 2 unstaged, 1 untracked"
        );
    }

    #[test]
    fn build_diff_and_log_args_and_ref_sanitization() {
        let p = Path::new("/repo/src/lib.rs");
        assert_eq!(
            build_git_diff_args(true, true, Some("HEAD~1"), Some(p)),
            vec![
                "--no-pager",
                "diff",
                "--no-color",
                "--cached",
                "--stat",
                "HEAD~1",
                "--",
                "/repo/src/lib.rs",
            ]
        );
        assert_eq!(
            build_git_diff_args(false, false, None, None),
            vec!["--no-pager", "diff", "--no-color"]
        );

        assert!(sanitize_ref_spec(Some("--output=/tmp/evil")).is_err());
        assert!(sanitize_ref_spec(Some(":src/main.rs")).is_err());
        assert!(sanitize_ref_spec(Some("HEAD --stat")).is_err());
        assert!(sanitize_ref_spec(Some("HEAD\0bad")).is_err());
        assert!(sanitize_ref_spec(Some(&"a".repeat(MAX_REF_LEN + 1))).is_err());
        assert_eq!(sanitize_ref_spec(Some("  ")).unwrap(), None);
        assert_eq!(
            sanitize_ref_spec(Some("main..HEAD")).unwrap().as_deref(),
            Some("main..HEAD")
        );

        let dir = make_temp_dir("path_guard");
        assert!(resolve_optional_path(Some("../escape"), &dir).is_err());
        assert!(resolve_optional_path(Some("bad\0path"), &dir).is_err());
        assert!(resolve_optional_path(Some("ok.rs"), &dir).unwrap().is_some());
        let _ = fs::remove_dir_all(&dir);

        // Malformed non-ASCII porcelain status line must not panic.
        let (body, _) = format_git_status("## main\n\u{00e9}\u{00e9} weird\n");
        assert!(body.contains("Branch: main"));

        assert_eq!(clamp_log_limit(None), 10);
        assert_eq!(clamp_log_limit(Some(0)), 1);
        assert_eq!(clamp_log_limit(Some(-5)), 1);
        assert_eq!(clamp_log_limit(Some(25)), 25);
        assert_eq!(clamp_log_limit(Some(999)), 50);

        assert_eq!(
            build_git_log_args(120, Some(p)),
            vec![
                "--no-pager",
                "log",
                "--no-color",
                "-n",
                "50",
                "--date=short",
                "--pretty=format:%h %ad %an: %s%d",
                "--",
                "/repo/src/lib.rs",
            ]
        );
    }

    #[test]
    fn cap_output_respects_utf8_boundaries() {
        let s: String = "é".repeat(MAX_OUTPUT_CHARS + 50);
        let capped = cap_output(s, Some("narrow with path"));
        assert!(capped.contains("[...truncated 50 chars (narrow with path)...]"));
        let prefix = capped.split("\n\n[...truncated").next().unwrap();
        assert_eq!(prefix.chars().count(), MAX_OUTPUT_CHARS);
    }

    #[test]
    fn non_git_dir_returns_friendly_error() {
        let dir = make_temp_dir("not_repo");
        let empty = Value::object();
        let res = exec_git_status(&empty, &dir);
        assert!(res.is_error);
        assert!(res.content.contains("Not a git repository"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_repo_status_diff_and_log_round_trip() {
        let dir = make_temp_dir("repo");
        git_cmd(&dir, &["init", "-b", "main"]);
        git_cmd(&dir, &["config", "user.email", "test@example.com"]);
        git_cmd(&dir, &["config", "user.name", "Test User"]);

        let empty = Value::object();
        let unborn_log = exec_git_log(&empty, &dir);
        assert!(!unborn_log.is_error);
        assert_eq!(unborn_log.content, "No commits yet.");

        fs::write(dir.join("hello.txt"), "one\ntwo\n").unwrap();
        let st_untracked = exec_git_status(&empty, &dir);
        assert!(!st_untracked.is_error);
        assert!(st_untracked.content.contains("hello.txt"));

        git_cmd(&dir, &["add", "hello.txt"]);
        git_cmd(&dir, &["commit", "-m", "initial commit"]);

        let st_clean = exec_git_status(&empty, &dir);
        assert!(!st_clean.is_error);
        assert!(st_clean.content.contains("Clean working tree."));

        fs::write(dir.join("hello.txt"), "one\ntwo\nthree\n").unwrap();
        let unstaged = exec_git_diff(&empty, &dir);
        assert!(!unstaged.is_error);
        assert!(unstaged.content.contains("+three"));
        assert!(unstaged.preview.contains("+1 -0"));

        let stat_args = Value::parse(r#"{"stat":true,"path":"hello.txt"}"#).unwrap();
        let stat = exec_git_diff(&stat_args, &dir);
        assert!(!stat.is_error);
        assert!(stat.content.contains("hello.txt"));

        git_cmd(&dir, &["add", "hello.txt"]);
        let staged_args = Value::parse(r#"{"staged":true}"#).unwrap();
        let staged = exec_git_diff(&staged_args, &dir);
        assert!(!staged.is_error);
        assert!(staged.content.contains("+three"));

        let bad_ref = Value::parse(r#"{"ref_spec":"--no-index"}"#).unwrap();
        assert!(exec_git_diff(&bad_ref, &dir).is_error);

        let log_args = Value::parse(r#"{"limit":5,"path":"hello.txt"}"#).unwrap();
        let log = exec_git_log(&log_args, &dir);
        assert!(!log.is_error);
        assert!(log.content.contains("initial commit"));
        assert!(log.content.contains("Test User"));
        assert_eq!(log.preview, "1 commit");

        let _ = fs::remove_dir_all(&dir);
    }
}
