//! Zero-dependency code navigation and test runner tools.
//!
//! Provides a compact symbol outline scanner (`symbol_outline`) and an
//! auto-detecting test/check runner (`run_tests`) tailored for small local LLM
//! context windows.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::json::Value;
use crate::tools::{ToolOutcome, resolve_confined_path, run_command_bounded};

const MAX_OUTPUT_CHARS: usize = 12_000;
const TEST_TIMEOUT_SECS: u64 = 120;
const MAX_TEST_STREAM_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIG_CHARS: usize = 96;
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_CONTEXT_LINES: usize = 8;

/// Extracted symbol with 1-based inclusive line range and nesting depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub start_line: usize,
    pub end_line: usize,
    pub depth: usize,
    pub signature: String,
}

/// Supported project test runners detected from workspace marker files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRunner {
    Cargo,
    Pytest,
    Npm,
    Go,
}

impl TestRunner {
    pub fn as_str(self) -> &'static str {
        match self {
            TestRunner::Cargo => "cargo",
            TestRunner::Pytest => "pytest",
            TestRunner::Npm => "npm",
            TestRunner::Go => "go",
        }
    }
}

fn outcome_ok(content: impl Into<String>, preview: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        content: content.into(),
        preview: preview.into(),
        is_error: false,
    }
}

fn fn_schema(name: &str, description: &str, params: Vec<(&str, &str, &str, bool)>) -> Value {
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

/// Returns the OpenAI-style function tool schema for `symbol_outline`.
pub fn symbol_outline_schema() -> Value {
    fn_schema(
        "symbol_outline",
        "List top-level and notable symbols (functions, structs, classes, impls, types) with line ranges. Supports .rs, .js, .ts, .jsx, .tsx, .py, and .go.",
        vec![(
            "path",
            "string",
            "Source file path (relative to cwd or absolute)",
            true,
        )],
    )
}

/// Returns the OpenAI-style function tool schema for `run_tests`.
pub fn run_tests_schema() -> Value {
    fn_schema(
        "run_tests",
        "Auto-detect and run the project's test suite or type/compile check (Cargo.toml, pyproject.toml/pytest.ini, package.json, go.mod) with compact failure output.",
        vec![
            (
                "filter",
                "string",
                "Optional test name filter/pattern",
                false,
            ),
            (
                "check_only",
                "boolean",
                "If true, run compile/type/collect check without executing tests",
                false,
            ),
            (
                "package",
                "string",
                "Optional package, crate, workspace, or test path selector",
                false,
            ),
        ],
    )
}

/// Executes the `symbol_outline` tool against a source file.
pub fn exec_symbol_outline(args: &Value, cwd: &Path) -> ToolOutcome {
    let Some(raw) = args.get_str("path") else {
        return ToolOutcome::err("missing required parameter 'path'");
    };
    let path = match resolve_confined_path(raw, cwd) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_supported_ext(&ext) {
        return ToolOutcome::err(format!(
            "Unsupported extension '.{ext}' for symbol_outline (supported: rs, js, ts, jsx, tsx, py, go)"
        ));
    }
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => return ToolOutcome::err(format!("Failed to stat {}: {e}", path.display())),
    };
    if !meta.is_file() {
        return ToolOutcome::err(format!("Not a file: {}", path.display()));
    }
    if meta.len() as usize > MAX_SOURCE_BYTES {
        return ToolOutcome::err(format!(
            "File too large for symbol_outline ({} bytes, max {MAX_SOURCE_BYTES})",
            meta.len()
        ));
    }
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => return ToolOutcome::err(format!("Failed to read {}: {e}", path.display())),
    };

    let symbols = extract_outline(&ext, &content);
    let total_lines = content.lines().count();
    if symbols.is_empty() {
        let msg = format!("{raw} ({total_lines} lines): no symbols found");
        return outcome_ok(msg, format!("0 symbols in {raw}"));
    }

    let body = format!("{raw} ({total_lines} lines)\n{}", format_outline(&symbols));
    let preview = format!("{} symbols in {raw}", symbols.len());
    outcome_ok(cap_output(body), preview)
}

fn validate_test_arg(value: &str, name: &str) -> Result<(), String> {
    if value.starts_with('-') {
        return Err(format!("Invalid {name} '{value}': must not start with '-'"));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(format!("Invalid {name}: must not contain control characters"));
    }
    Ok(())
}

/// Executes the `run_tests` tool with auto-detection, cancellation, and compact output.
pub fn exec_run_tests(
    args: &Value,
    cwd: &Path,
    cancel_flag: Option<&AtomicBool>,
) -> ToolOutcome {
    let Some(runner) = detect_test_runner(cwd) else {
        return ToolOutcome::err(
            "No supported project marker found in cwd (expected Cargo.toml, pyproject.toml, pytest.ini, package.json, or go.mod)",
        );
    };
    let filter = args
        .get_str("filter")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let check_only = args.get_bool("check_only").unwrap_or(false);
    let package = args
        .get_str("package")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(f) = filter
        && let Err(e) = validate_test_arg(f, "filter")
    {
        return ToolOutcome::err(e);
    }
    if let Some(p) = package
        && let Err(e) = validate_test_arg(p, "package")
    {
        return ToolOutcome::err(e);
    }

    let (program, cmd_args) = if runner == TestRunner::Npm && check_only {
        match npm_check_script(cwd) {
            Some(script) => ("npm", vec!["run".to_string(), script.to_string()]),
            None => {
                return ToolOutcome::err(
                    "check_only is not supported for npm projects without a 'typecheck' or 'check' script in package.json",
                );
            }
        }
    } else {
        build_test_command(runner, filter, check_only, package)
    };

    let label = if check_only {
        format!("{} check", runner.as_str())
    } else {
        format!("{} test", runner.as_str())
    };

    let mut cmd = Command::new(program);
    cmd.args(&cmd_args).current_dir(cwd);

    let out = match run_command_bounded(
        &mut cmd,
        Duration::from_secs(TEST_TIMEOUT_SECS),
        MAX_TEST_STREAM_BYTES,
        cancel_flag,
        &label,
    ) {
        Ok(o) => o,
        Err(e) => return ToolOutcome::err(e),
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(&stdout);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }

    let ok = out.status.success();
    let summary = summarize_test_output(runner, &combined, ok);
    let code = out.status.code().unwrap_or(-1);
    let preview = preview_line(&label, ok, code, &summary);

    if ok {
        outcome_ok(summary, preview)
    } else {
        let content = if summary.trim().is_empty() {
            format!("{label} failed (exit code {code})")
        } else {
            format!("{label} failed (exit code {code})\n{summary}")
        };
        ToolOutcome {
            content: cap_output(content),
            preview,
            is_error: true,
        }
    }
}

/// Detects the project's test runner from marker files in `cwd`.
pub fn detect_test_runner(cwd: &Path) -> Option<TestRunner> {
    if cwd.join("Cargo.toml").is_file() {
        Some(TestRunner::Cargo)
    } else if cwd.join("pyproject.toml").is_file() || cwd.join("pytest.ini").is_file() {
        Some(TestRunner::Pytest)
    } else if cwd.join("package.json").is_file() {
        Some(TestRunner::Npm)
    } else if cwd.join("go.mod").is_file() {
        Some(TestRunner::Go)
    } else {
        None
    }
}

fn npm_check_script(cwd: &Path) -> Option<&'static str> {
    let text = fs::read_to_string(cwd.join("package.json")).ok()?;
    let val = Value::parse(&text).ok()?;
    let scripts = val.get("scripts")?;
    if scripts.get_str("typecheck").is_some() {
        Some("typecheck")
    } else if scripts.get_str("check").is_some() {
        Some("check")
    } else {
        None
    }
}

/// Builds the command program and argument list for the given runner.
pub fn build_test_command(
    runner: TestRunner,
    filter: Option<&str>,
    check_only: bool,
    package: Option<&str>,
) -> (&'static str, Vec<String>) {
    let mut args = Vec::new();
    match runner {
        TestRunner::Cargo => {
            if check_only {
                args.push("check".to_string());
                if let Some(pkg) = package {
                    args.push("-p".to_string());
                    args.push(pkg.to_string());
                }
            } else {
                args.push("test".to_string());
                if let Some(pkg) = package {
                    args.push("-p".to_string());
                    args.push(pkg.to_string());
                }
                if let Some(flt) = filter {
                    args.push(flt.to_string());
                }
            }
            ("cargo", args)
        }
        TestRunner::Pytest => {
            if check_only {
                args.push("--collect-only".to_string());
                args.push("-q".to_string());
            } else {
                args.push("-q".to_string());
                args.push("--tb=short".to_string());
            }
            if let Some(pkg) = package {
                args.push(pkg.to_string());
            }
            if let Some(flt) = filter {
                args.push("-k".to_string());
                args.push(flt.to_string());
            }
            ("pytest", args)
        }
        TestRunner::Npm => {
            args.push("test".to_string());
            if let Some(pkg) = package {
                args.push("--workspace".to_string());
                args.push(pkg.to_string());
            }
            if let Some(flt) = filter {
                args.push("--".to_string());
                args.push(flt.to_string());
            }
            ("npm", args)
        }
        TestRunner::Go => {
            if check_only {
                args.push("vet".to_string());
            } else {
                args.push("test".to_string());
            }
            if let Some(pkg) = package {
                if pkg.starts_with("./") || pkg.starts_with('/') || pkg.contains("...") {
                    args.push(pkg.to_string());
                } else {
                    args.push(format!("./{pkg}/..."));
                }
            } else {
                args.push("./...".to_string());
            }
            if !check_only
                && let Some(flt) = filter
            {
                args.push("-run".to_string());
                args.push(flt.to_string());
            }
            ("go", args)
        }
    }
}

/// Dispatches output summarization for the given runner.
pub fn summarize_test_output(runner: TestRunner, raw: &str, ok: bool) -> String {
    match runner {
        TestRunner::Cargo => summarize_cargo_output(raw, ok),
        TestRunner::Pytest => summarize_pytest_output(raw, ok),
        TestRunner::Go => summarize_go_output(raw, ok),
        TestRunner::Npm => summarize_npm_output(raw, ok),
    }
}

/// Compacts `cargo check` / `cargo test` output for small LLM contexts.
pub fn summarize_cargo_output(raw: &str, ok: bool) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut warning_count = 0usize;
    let mut in_error = false;
    let mut error_ctx_left = 0usize;
    let mut in_failures_block = false;
    let mut all_test_results: Vec<String> = Vec::new();
    let mut nonzero_test_results: Vec<String> = Vec::new();
    let mut passed_count = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim_start();
        let plain = line.trim();

        if plain.is_empty() {
            if in_error && error_ctx_left > 0 {
                in_error = false;
                error_ctx_left = 0;
            }
            continue;
        }

        // Track cargo build noise.
        if is_cargo_noise(trimmed) {
            in_error = false;
            error_ctx_left = 0;
            continue;
        }

        // Test result summary lines.
        if trimmed.starts_with("test result:") {
            in_error = false;
            error_ctx_left = 0;
            in_failures_block = false;
            all_test_results.push(plain.to_string());
            if !is_empty_test_result(plain) {
                nonzero_test_results.push(plain.to_string());
            }
            continue;
        }

        // Individual passing/ignored test lines.
        if trimmed.starts_with("test ") {
            if plain.ends_with("... ok") {
                passed_count += 1;
                continue;
            }
            if plain.ends_with("... ignored") {
                continue;
            }
            if plain.ends_with("... FAILED") || plain.contains("... FAILED") {
                out.push(plain.to_string());
                continue;
            }
        }

        // Cargo failures stdout/list blocks.
        if trimmed == "failures:" {
            in_failures_block = true;
            in_error = false;
            error_ctx_left = 0;
            out.push(plain.to_string());
            continue;
        }
        if in_failures_block {
            if trimmed.starts_with("running ") || trimmed.starts_with("Doc-tests ") {
                in_failures_block = false;
                continue;
            }
            out.push(line.to_string());
            continue;
        }

        // Compiler warnings: count them instead of flooding context.
        if trimmed.starts_with("warning:") || trimmed.starts_with("warning[") {
            in_error = false;
            error_ctx_left = 0;
            if !trimmed.contains("generated ") && !trimmed.contains("emitted)") {
                warning_count += 1;
            }
            continue;
        }

        // Compiler error headers (standard and --message-format=short).
        if trimmed.starts_with("error:")
            || trimmed.starts_with("error[")
            || is_short_diag_error(trimmed)
        {
            in_error = true;
            error_ctx_left = MAX_ERROR_CONTEXT_LINES;
            out.push(plain.to_string());
            continue;
        }

        // File:line:col pointer and immediate context belonging to an active error.
        if in_error && error_ctx_left > 0 {
            let is_code_line = line
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ' ')
                .any(|c| c.is_ascii_digit())
                && line.contains('|');
            if trimmed.starts_with("--> ")
                || trimmed.starts_with("= note:")
                || trimmed.starts_with("= help:")
                || trimmed.starts_with('|')
                || is_code_line
            {
                out.push(line.trim_end().to_string());
                error_ctx_left -= 1;
                continue;
            }
        }

        // Capture panics / assertions even outside a recognized `failures:` header.
        if !ok
            && (trimmed.contains("panicked at")
                || trimmed.starts_with("assertion ")
                || trimmed.starts_with("left:")
                || trimmed.starts_with("right:")
                || trimmed.starts_with("--> ")
                || trimmed.starts_with("Caused by:"))
        {
            out.push(line.trim_end().to_string());
        }
    }

    let results = if !nonzero_test_results.is_empty() {
        nonzero_test_results
    } else if !all_test_results.is_empty() {
        vec![all_test_results[0].clone()]
    } else {
        Vec::new()
    };

    for r in results {
        if !out.iter().any(|l| l == &r) {
            out.push(r);
        }
    }

    if out.is_empty() {
        if ok {
            let mut msg = if passed_count > 0 {
                format!("OK ({passed_count} passed)")
            } else {
                "OK (no errors)".to_string()
            };
            if warning_count > 0 {
                msg.push_str(&format!(" ({warning_count} warnings)"));
            }
            return msg;
        }
        return cap_output(fallback_tail(raw, 40));
    }

    if warning_count > 0 {
        out.push(format!("warnings: {warning_count}"));
    }

    cap_output(out.join("\n"))
}

fn is_cargo_noise(trimmed: &str) -> bool {
    trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Blocking waiting for file lock")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Locking ")
        || trimmed.starts_with("Updating ")
        || trimmed.starts_with("Adding ")
        || trimmed.starts_with("Removing ")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Running unittests ")
        || trimmed.starts_with("Running tests/")
        || trimmed.starts_with("Running ")
        || trimmed.starts_with("Doc-tests ")
        || trimmed.starts_with("running ")
        || trimmed.starts_with("For more information about this error")
        || trimmed.starts_with("Some errors have detailed explanations")
        || trimmed.starts_with("note: run with `RUST_BACKTRACE")
}

fn is_empty_test_result(line: &str) -> bool {
    line.contains("0 passed; 0 failed") && line.contains("0 ignored")
}

fn is_short_diag_error(trimmed: &str) -> bool {
    // Matches e.g. `src/foo.rs:12:5: error[E0308]: ...` or `src/foo.rs:12:5: error: ...`
    (trimmed.contains(": error:") || trimmed.contains(": error[")) && trimmed.contains(':')
}

/// Compacts `pytest` output for small LLM contexts.
pub fn summarize_pytest_output(raw: &str, ok: bool) -> String {
    let mut out = Vec::new();
    let mut in_summary = false;
    let mut in_failure = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Drop progress dot lines like `.....  [100%]`.
        if is_pytest_progress_line(trimmed) {
            continue;
        }
        if trimmed.contains("short test summary info") || trimmed.contains("=== FAILURES ===") {
            in_summary = trimmed.contains("short test summary info");
            in_failure = trimmed.contains("=== FAILURES ===");
            out.push(trimmed.to_string());
            continue;
        }
        if in_summary || in_failure {
            out.push(line.trim_end().to_string());
            continue;
        }
        if trimmed.starts_with("FAILED ")
            || trimmed.starts_with("ERROR ")
            || trimmed.starts_with("E   ")
            || is_pytest_summary_line(trimmed)
            || (!ok && is_file_line_ref(trimmed))
        {
            out.push(line.trim_end().to_string());
        }
    }

    if out.is_empty() {
        if ok {
            "OK (no errors)".to_string()
        } else {
            cap_output(fallback_tail(raw, 40))
        }
    } else {
        cap_output(out.join("\n"))
    }
}

fn is_pytest_progress_line(trimmed: &str) -> bool {
    let mut has_dot = false;
    for ch in trimmed.chars() {
        if matches!(ch, '.' | 's' | 'x' | 'X' | 'F' | 'E') {
            has_dot = true;
        } else if ch.is_whitespace()
            || ch.is_ascii_digit()
            || matches!(ch, '[' | ']' | '%')
        {
            continue;
        } else {
            return false;
        }
    }
    has_dot && trimmed.chars().all(|c| matches!(c, '.' | 's' | 'x' | 'X' | ' ' | '[' | ']' | '%' | '0'..='9'))
}

fn is_pytest_summary_line(trimmed: &str) -> bool {
    (trimmed.contains(" passed")
        || trimmed.contains(" failed")
        || trimmed.contains(" error")
        || trimmed.contains(" collected")
        || trimmed.contains("no tests ran"))
        && (trimmed.contains(" in ") || trimmed.contains("==="))
}

/// Compacts `go test` / `go vet` output for small LLM contexts.
pub fn summarize_go_output(raw: &str, ok: bool) -> String {
    let mut out = Vec::new();
    let mut ok_pkgs = 0usize;
    let mut in_fail = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("ok\t") || trimmed.starts_with("ok ") {
            ok_pkgs += 1;
            continue;
        }
        if trimmed.starts_with("?\t") || trimmed.starts_with("? ") {
            continue;
        }
        if trimmed.starts_with("--- FAIL:") {
            in_fail = true;
            out.push(line.trim_end().to_string());
            continue;
        }
        if trimmed.starts_with("FAIL") || trimmed.starts_with('#') {
            in_fail = false;
            out.push(line.trim_end().to_string());
            continue;
        }
        if in_fail || !ok || is_file_line_ref(trimmed) {
            out.push(line.trim_end().to_string());
        }
    }

    if ok_pkgs > 0 {
        out.push(format!("ok: {ok_pkgs} package(s) passed"));
    }
    if out.is_empty() {
        if ok {
            "OK (no errors)".to_string()
        } else {
            cap_output(fallback_tail(raw, 40))
        }
    } else {
        cap_output(out.join("\n"))
    }
}

/// Compacts `npm test` / typecheck output for small LLM contexts.
pub fn summarize_npm_output(raw: &str, ok: bool) -> String {
    let mut out = Vec::new();
    let mut pass_lines = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("> ") && !trimmed.contains("error") {
            continue;
        }
        if trimmed.starts_with("PASS ") {
            pass_lines += 1;
            continue;
        }
        if trimmed.starts_with("FAIL ")
            || trimmed.starts_with("● ")
            || trimmed.contains("error TS")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("AssertionError")
            || trimmed.starts_with("Tests:")
            || trimmed.starts_with("Test Suites:")
            || trimmed.starts_with("ℹ tests ")
            || trimmed.starts_with("ℹ pass ")
            || trimmed.starts_with("ℹ fail ")
            || trimmed.starts_with("✖ ")
            || (!ok
                && (is_file_line_ref(trimmed)
                    || trimmed.starts_with("Expected")
                    || trimmed.starts_with("Received")))
        {
            out.push(line.trim_end().to_string());
        }
    }

    if out.is_empty() {
        if ok {
            if pass_lines > 0 {
                format!("OK ({pass_lines} suite(s) passed)")
            } else {
                "OK (no errors)".to_string()
            }
        } else {
            cap_output(fallback_tail(raw, 40))
        }
    } else {
        if ok && pass_lines > 0 {
            out.push(format!("passed suites: {pass_lines}"));
        }
        cap_output(out.join("\n"))
    }
}

fn is_file_line_ref(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' && i > 0 && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let prefix = &trimmed[..i];
            if prefix.contains('.') && !prefix.contains(' ') {
                return true;
            }
        }
    }
    false
}

fn fallback_tail(raw: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn preview_line(label: &str, ok: bool, code: i32, summary: &str) -> String {
    if ok {
        let first = summary.lines().last().unwrap_or("OK");
        format!("{label}: {}", truncate_chars(first, 80))
    } else {
        format!("{label}: failed (exit {code})")
    }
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars().take(max_chars.saturating_sub(1)) {
        out.push(ch);
    }
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Symbol outline scanner
// ---------------------------------------------------------------------------

fn is_supported_ext(ext: &str) -> bool {
    matches!(
        ext.trim_start_matches('.').to_ascii_lowercase().as_str(),
        "rs" | "js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "py" | "go"
    )
}

/// Extracts top-level and notable symbols with line ranges for the given file extension.
pub fn extract_outline(ext: &str, content: &str) -> Vec<SymbolEntry> {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "rs" => extract_rust_outline(content),
        "js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs" | "mts" | "cts" => {
            extract_js_ts_outline(content)
        }
        "py" => extract_python_outline(content),
        "go" => extract_go_outline(content),
        _ => Vec::new(),
    }
}

/// Formats extracted symbols compactly (e.g. `L12-L45  pub fn foo`).
pub fn format_outline(symbols: &[SymbolEntry]) -> String {
    let mut out = String::with_capacity(symbols.len() * 40);
    for (i, sym) in symbols.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let range = if sym.end_line > sym.start_line {
            format!("L{}-L{}", sym.start_line, sym.end_line)
        } else {
            format!("L{}", sym.start_line)
        };
        let indent = "  ".repeat(sym.depth);
        out.push_str(&format!("{range:<11} {indent}{}", sym.signature));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangStyle {
    Rust,
    JsTs,
    Go,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Root,
    Container, // impl, trait, mod, class, interface
    FnOrOther,
}

#[derive(Debug, Default)]
struct LexState {
    block_comment_depth: usize,
    in_string: Option<u8>,
    rust_raw_hashes: Option<usize>,
    in_backtick: bool,
}

#[derive(Debug)]
struct BraceEvent {
    kind: char, // '{' | '}' | ';'
    depth_before: usize,
    depth_after: usize,
}

fn scan_brace_events(
    line: &str,
    lang: LangStyle,
    state: &mut LexState,
    brace_depth: &mut usize,
) -> Vec<BraceEvent> {
    let bytes = line.as_bytes();
    let mut events = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        // Inside block comment.
        if state.block_comment_depth > 0 {
            if lang == LangStyle::Rust && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                state.block_comment_depth += 1;
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                state.block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        // Inside Rust raw string r#"..."#.
        if let Some(hashes) = state.rust_raw_hashes {
            if bytes[i] == b'"' {
                let mut h = 0usize;
                while h < hashes && i + 1 + h < bytes.len() && bytes[i + 1 + h] == b'#' {
                    h += 1;
                }
                if h == hashes {
                    state.rust_raw_hashes = None;
                    i += 1 + hashes;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Inside backtick raw string (JS/TS template or Go raw string).
        if state.in_backtick {
            if lang == LangStyle::JsTs && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'`' {
                state.in_backtick = false;
            }
            i += 1;
            continue;
        }

        // Inside quoted string.
        if let Some(q) = state.in_string {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                state.in_string = None;
            }
            i += 1;
            continue;
        }

        // Start of line comment.
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        // Start of block comment.
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            state.block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Start of Rust raw string: r"...", r#"..."#, br#"..."#.
        if lang == LangStyle::Rust && bytes[i] == b'r' {
            let prev_ok = i == 0
                || bytes[i - 1] == b'b'
                || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if prev_ok {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    state.rust_raw_hashes = Some(hashes);
                    i = j + 1;
                    continue;
                }
            }
        }

        match bytes[i] {
            b'"' => {
                state.in_string = Some(b'"');
                i += 1;
            }
            b'\'' => {
                if lang == LangStyle::Rust {
                    // Distinguish char literals ('a', '\n') from lifetimes ('a).
                    if let Some(skip) = rust_char_literal_len(&bytes[i..]) {
                        i += skip;
                    } else {
                        i += 1;
                    }
                } else {
                    state.in_string = Some(b'\'');
                    i += 1;
                }
            }
            b'`' if lang != LangStyle::Rust => {
                state.in_backtick = true;
                i += 1;
            }
            b'{' => {
                let before = *brace_depth;
                *brace_depth += 1;
                events.push(BraceEvent {
                    kind: '{',
                    depth_before: before,
                    depth_after: *brace_depth,
                });
                i += 1;
            }
            b'}' => {
                let before = *brace_depth;
                *brace_depth = brace_depth.saturating_sub(1);
                events.push(BraceEvent {
                    kind: '}',
                    depth_before: before,
                    depth_after: *brace_depth,
                });
                i += 1;
            }
            b';' => {
                events.push(BraceEvent {
                    kind: ';',
                    depth_before: *brace_depth,
                    depth_after: *brace_depth,
                });
                i += 1;
            }
            _ => i += 1,
        }
    }

    events
}

fn rust_char_literal_len(slice: &[u8]) -> Option<usize> {
    if slice.len() < 3 || slice[0] != b'\'' {
        return None;
    }
    if slice[1] == b'\\' {
        // Escaped char literal like '\n', '\'', '\x41', '\u{1f}'.
        for (idx, &b) in slice.iter().enumerate().take(slice.len().min(12)).skip(2) {
            if b == b'\'' {
                return Some(idx + 1);
            }
        }
        None
    } else if slice[2] == b'\'' {
        Some(3)
    } else {
        // Check UTF-8 multi-byte char followed by `'`.
        let s = std::str::from_utf8(&slice[1..]).ok()?;
        let ch = s.chars().next()?;
        let end = 1 + ch.len_utf8();
        if slice.get(end) == Some(&b'\'') {
            Some(end + 1)
        } else {
            None
        }
    }
}

struct PendingDecl {
    sym_idx: usize,
    decl_depth: usize,
    container: ContainerKind,
}

struct OpenBlock {
    sym_idx: Option<usize>,
    open_depth: usize, // brace depth before the opening '{'
    container: ContainerKind,
}

type SymbolMatcher = fn(&str, ContainerKind) -> Option<(String, ContainerKind, bool)>;

fn extract_braced_outline(
    content: &str,
    lang: LangStyle,
    matcher: SymbolMatcher,
) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = LexState::default();
    let mut brace_depth = 0usize;
    let mut block_stack: Vec<OpenBlock> = Vec::new();
    let mut pending: Option<PendingDecl> = None;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let line_no = line_idx + 1;
        let line_in_code =
            state.block_comment_depth == 0 && state.in_string.is_none() && state.rust_raw_hashes.is_none() && !state.in_backtick;

        let trimmed = raw_line.trim();
        let active_container = block_stack
            .last()
            .map(|b| b.container)
            .unwrap_or(ContainerKind::Root);
        let can_match_symbol = line_in_code
            && !trimmed.is_empty()
            && !trimmed.starts_with("//")
            && !trimmed.starts_with("/*")
            && !trimmed.starts_with('*')
            && !matches!(active_container, ContainerKind::FnOrOther)
            && pending.is_none();

        let matched = if can_match_symbol {
            matcher(trimmed, active_container)
        } else {
            None
        };

        if let Some((sig, container, expects_block)) = matched {
            let sym_depth = block_stack
                .iter()
                .filter(|b| b.container == ContainerKind::Container)
                .count();
            let idx = symbols.len();
            symbols.push(SymbolEntry {
                start_line: line_no,
                end_line: line_no,
                depth: sym_depth,
                signature: clean_signature(&sig),
            });
            if expects_block {
                pending = Some(PendingDecl {
                    sym_idx: idx,
                    decl_depth: brace_depth,
                    container,
                });
            }
        }

        let events = scan_brace_events(raw_line, lang, &mut state, &mut brace_depth);
        for ev in events {
            match ev.kind {
                '{' => {
                    if let Some(p) = pending.as_ref()
                        && ev.depth_before == p.decl_depth
                    {
                        let p = pending.take().unwrap();
                        block_stack.push(OpenBlock {
                            sym_idx: Some(p.sym_idx),
                            open_depth: ev.depth_before,
                            container: p.container,
                        });
                    } else {
                        block_stack.push(OpenBlock {
                            sym_idx: None,
                            open_depth: ev.depth_before,
                            container: ContainerKind::FnOrOther,
                        });
                    }
                }
                '}' => {
                    if let Some(closed) = block_stack.pop_if(|top| ev.depth_after <= top.open_depth)
                        && let Some(idx) = closed.sym_idx
                    {
                        symbols[idx].end_line = line_no;
                    }
                }
                ';' => {
                    if let Some(p) = pending.as_ref()
                        && ev.depth_before == p.decl_depth
                    {
                        let p = pending.take().unwrap();
                        symbols[p.sym_idx].end_line = line_no;
                    }
                }
                _ => {}
            }
        }
    }

    let last_line = content.lines().count().max(1);
    for block in block_stack {
        if let Some(idx) = block.sym_idx {
            symbols[idx].end_line = last_line;
        }
    }
    symbols
}

fn extract_rust_outline(content: &str) -> Vec<SymbolEntry> {
    extract_braced_outline(content, LangStyle::Rust, match_rust_symbol)
}

fn match_rust_symbol(trimmed: &str, _parent: ContainerKind) -> Option<(String, ContainerKind, bool)> {
    if trimmed.starts_with('#') || trimmed.starts_with("use ") || trimmed.starts_with("extern crate ") {
        return None;
    }

    let (vis, rest) = strip_rust_visibility(trimmed);
    let (mods, rest) = strip_rust_modifiers(rest);

    let (kw, after_kw, no_space, container, expects_block) = if let Some(r) = strip_keyword(rest, "fn") {
        ("fn", r, false, ContainerKind::FnOrOther, true)
    } else if let Some(r) = strip_keyword(rest, "struct") {
        ("struct", r, false, ContainerKind::FnOrOther, true)
    } else if let Some(r) = strip_keyword(rest, "enum") {
        ("enum", r, false, ContainerKind::FnOrOther, true)
    } else if let Some(r) = strip_keyword(rest, "trait") {
        ("trait", r, false, ContainerKind::Container, true)
    } else if let Some(r) = strip_keyword(rest, "impl") {
        ("impl", r, false, ContainerKind::Container, true)
    } else if rest.starts_with("impl<") {
        ("impl", &rest["impl".len()..], true, ContainerKind::Container, true)
    } else if let Some(r) = strip_keyword(rest, "mod") {
        ("mod", r, false, ContainerKind::Container, true)
    } else if let Some(r) = strip_keyword(rest, "const") {
        ("const", r, false, ContainerKind::FnOrOther, false)
    } else {
        let r = strip_keyword(rest, "type")?;
        ("type", r, false, ContainerKind::FnOrOther, false)
    };

    if after_kw.trim().is_empty() {
        return None;
    }

    // For `const` and `type`, require an identifier right after the keyword.
    if matches!(kw, "const" | "type") {
        let first = after_kw.trim_start().chars().next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
    }

    let mut sig = String::new();
    if !vis.is_empty() {
        sig.push_str(vis);
        sig.push(' ');
    }
    if !mods.is_empty() {
        sig.push_str(mods);
        sig.push(' ');
    }
    sig.push_str(kw);
    if !no_space {
        sig.push(' ');
    }
    let tail = trim_decl_tail(after_kw);
    if kw == "const" || kw == "type" {
        let head = tail.split('=').next().unwrap_or(tail).trim();
        sig.push_str(head);
    } else {
        sig.push_str(tail);
    }

    Some((sig, container, expects_block))
}

fn strip_rust_visibility(s: &str) -> (&str, &str) {
    if let Some(rest) = s.strip_prefix("pub(")
        && let Some(close) = rest.find(')')
    {
        let vis_end = "pub(".len() + close + 1;
        let vis = &s[..vis_end];
        let after = s[vis_end..].trim_start();
        return (vis, after);
    }
    if let Some(rest) = strip_keyword(s, "pub") {
        return ("pub", rest);
    }
    ("", s)
}

fn strip_rust_modifiers(s: &str) -> (&str, &str) {
    let mut cur = s;
    let mut consumed = 0usize;
    loop {
        let next = if let Some(r) = strip_keyword(cur, "default") {
            r
        } else if let Some(r) = strip_keyword(cur, "async") {
            r
        } else if let Some(r) = strip_keyword(cur, "const") {
            // Only treat `const` as a modifier when followed by `fn` or `unsafe`.
            let t = r.trim_start();
            if strip_keyword(t, "fn").is_some() || strip_keyword(t, "unsafe").is_some() {
                r
            } else {
                break;
            }
        } else if let Some(r) = strip_keyword(cur, "unsafe") {
            r
        } else if let Some(r) = strip_keyword(cur, "extern") {
            // Skip optional ABI string literal like `"C"`.
            let t = r.trim_start();
            if let Some(after_q) = t.strip_prefix('"')
                && let Some(end_q) = after_q.find('"')
            {
                after_q[end_q + 1..].trim_start()
            } else {
                t
            }
        } else {
            break;
        };
        consumed = s.len() - next.len();
        cur = next;
    }
    (s[..consumed].trim_end(), cur)
}

fn extract_js_ts_outline(content: &str) -> Vec<SymbolEntry> {
    extract_braced_outline(content, LangStyle::JsTs, match_js_ts_symbol)
}

fn match_js_ts_symbol(
    trimmed: &str,
    _parent: ContainerKind,
) -> Option<(String, ContainerKind, bool)> {
    let mut rest = trimmed;
    let mut prefix = String::new();

    if let Some(r) = strip_keyword(rest, "export") {
        prefix.push_str("export ");
        rest = r;
    }
    if let Some(r) = strip_keyword(rest, "default") {
        prefix.push_str("default ");
        rest = r;
    }
    if let Some(r) = strip_keyword(rest, "declare") {
        prefix.push_str("declare ");
        rest = r;
    }
    if let Some(r) = strip_keyword(rest, "abstract") {
        prefix.push_str("abstract ");
        rest = r;
    }
    if let Some(r) = strip_keyword(rest, "async") {
        prefix.push_str("async ");
        rest = r;
    }

    if let Some(r) = strip_keyword(rest, "function") {
        let sig = format!("{prefix}function {}", trim_decl_tail(r));
        return Some((sig, ContainerKind::FnOrOther, true));
    }
    if let Some(r) = strip_keyword(rest, "class") {
        let sig = format!("{prefix}class {}", trim_decl_tail(r));
        return Some((sig, ContainerKind::Container, true));
    }
    if let Some(r) = strip_keyword(rest, "interface") {
        let sig = format!("{prefix}interface {}", trim_decl_tail(r));
        return Some((sig, ContainerKind::Container, true));
    }
    if let Some(r) = strip_keyword(rest, "type") {
        let name = r.trim_start();
        let ident = leading_ident(name)?;
        let after_ident = name[ident.len()..].trim_start();
        if after_ident.starts_with('=') || after_ident.starts_with('<') {
            let head = trim_decl_tail(name);
            let head = head.split('=').next().unwrap_or(head).trim();
            let sig = format!("{prefix}type {head}");
            return Some((sig, ContainerKind::FnOrOther, false));
        }
    }
    if prefix.starts_with("export ")
        && let Some(r) = strip_keyword(rest, "const")
    {
        let name = r.trim_start();
        let ident = leading_ident(name)?;
        let has_block = r.contains('{') && r.contains("=>");
        let sig = format!("{prefix}const {ident}");
        return Some((sig, ContainerKind::FnOrOther, has_block));
    }

    None
}

fn extract_go_outline(content: &str) -> Vec<SymbolEntry> {
    extract_braced_outline(content, LangStyle::Go, match_go_symbol)
}

fn match_go_symbol(trimmed: &str, _parent: ContainerKind) -> Option<(String, ContainerKind, bool)> {
    if let Some(r) = strip_keyword(trimmed, "func") {
        let sig = format!("func {}", trim_decl_tail(r));
        return Some((sig, ContainerKind::FnOrOther, true));
    }
    if let Some(r) = strip_keyword(trimmed, "type") {
        let name = r.trim_start();
        let ident = leading_ident(name)?;
        let after = name[ident.len()..].trim_start();
        if strip_keyword(after, "struct").is_some() {
            return Some((format!("type {ident} struct"), ContainerKind::FnOrOther, true));
        }
        if strip_keyword(after, "interface").is_some() {
            return Some((
                format!("type {ident} interface"),
                ContainerKind::Container,
                true,
            ));
        }
    }
    None
}

fn extract_python_outline(content: &str) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (sym_idx, header_indent)
    let mut in_triple: Option<&'static str> = None;
    let mut last_code_line = 0usize;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let line_no = line_idx + 1;

        // Track triple-quoted strings/docstrings so lines inside them are ignored.
        if let Some(delim) = in_triple {
            if raw_line.contains(delim) {
                in_triple = None;
            }
            continue;
        }

        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let indent = raw_line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();

        // Close any stacked symbols whose header indent is >= current line indent.
        while let Some(&(_, header_indent)) = stack.last() {
            if indent <= header_indent {
                let (idx, _) = stack.pop().unwrap();
                symbols[idx].end_line = last_code_line.max(symbols[idx].start_line);
            } else {
                break;
            }
        }

        let sig = if let Some(r) = strip_keyword(trimmed, "async")
            && let Some(def_rest) = strip_keyword(r, "def")
        {
            Some(format!("async def {}", trim_python_tail(def_rest)))
        } else if let Some(r) = strip_keyword(trimmed, "def") {
            Some(format!("def {}", trim_python_tail(r)))
        } else {
            strip_keyword(trimmed, "class").map(|r| format!("class {}", trim_python_tail(r)))
        };

        if let Some(sig) = sig {
            let depth = stack.len();
            let idx = symbols.len();
            symbols.push(SymbolEntry {
                start_line: line_no,
                end_line: line_no,
                depth,
                signature: clean_signature(&sig),
            });
            // Single-line body like `def f(): pass` closes immediately.
            let has_inline_body = trimmed
                .find(':')
                .is_some_and(|colon| !trimmed[colon + 1..].trim().is_empty()
                    && !trimmed[colon + 1..].trim().starts_with('#'));
            if !has_inline_body {
                stack.push((idx, indent));
            }
        }

        // Update triple-quote state after inspecting the line header.
        if let Some(delim) = unmatched_triple_quote(trimmed) {
            in_triple = Some(delim);
        }
        last_code_line = line_no;
    }

    for (idx, _) in stack {
        symbols[idx].end_line = last_code_line.max(symbols[idx].start_line);
    }
    symbols
}

fn unmatched_triple_quote(line: &str) -> Option<&'static str> {
    for delim in ["\"\"\"", "'''"] {
        let count = line.matches(delim).count();
        if count % 2 == 1 {
            return Some(delim);
        }
    }
    None
}

fn strip_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    match rest.chars().next() {
        Some(c) if c.is_whitespace() => Some(rest.trim_start()),
        _ => None,
    }
}

fn leading_ident(s: &str) -> Option<&str> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    let mut end = first.len_utf8();
    for (i, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    Some(&s[..end])
}

fn trim_decl_tail(s: &str) -> &str {
    let s = s.split("//").next().unwrap_or(s);
    let s = s.split('{').next().unwrap_or(s);
    s.trim_end().trim_end_matches(';').trim_end()
}

fn trim_python_tail(s: &str) -> &str {
    let s = s.split('#').next().unwrap_or(s);
    let s = s.trim_end();
    if let Some(colon) = s.find(':') {
        let before = s[..colon].trim_end();
        if !before.is_empty() {
            return before;
        }
    }
    s
}

fn clean_signature(s: &str) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, MAX_SIG_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_have_expected_names_and_required_fields() {
        let so = symbol_outline_schema();
        let func = so.get("function").unwrap();
        assert_eq!(func.get_str("name"), Some("symbol_outline"));
        let req = func.get("parameters").unwrap().get("required").unwrap().as_array().unwrap();
        assert_eq!(req.len(), 1);
        assert_eq!(req[0].as_str(), Some("path"));

        let rt = run_tests_schema();
        let func = rt.get("function").unwrap();
        assert_eq!(func.get_str("name"), Some("run_tests"));
        assert!(func.get("parameters").unwrap().get("required").is_none());
    }

    #[test]
    fn rust_outline_extracts_symbols_with_brace_ranges_and_lifetimes() {
        let src = r##"
use std::fmt;

pub const VERSION: &str = "1";
pub type Alias = Vec<u8>;

pub struct Parser<'a> {
    src: &'a str,
}

impl<'a> Parser<'a> {
    pub fn new(src: &'a str) -> Self {
        let _template = "{not a real brace}";
        let _raw = r#"{"braces": {}}"#;
        Self { src }
    }

    fn helper(&self) -> char {
        '}'
    }
}

pub enum State {
    Idle,
    Busy,
}

mod inner {
    pub fn nested() {}
}
"##;
        let out = extract_outline("rs", src);
        let formatted = format_outline(&out);
        assert!(formatted.contains("pub const VERSION: &str"), "{formatted}");
        assert!(formatted.contains("pub type Alias"), "{formatted}");
        assert!(formatted.contains("L7-L9"), "{formatted}");
        assert!(formatted.contains("pub struct Parser<'a>"), "{formatted}");
        assert!(formatted.contains("L11-L21"), "{formatted}");
        assert!(formatted.contains("impl<'a> Parser<'a>"), "{formatted}");
        assert!(formatted.contains("L12-L16"), "{formatted}");
        assert!(formatted.contains("  pub fn new(src: &'a str) -> Self"), "{formatted}");
        assert!(formatted.contains("L18-L20"), "{formatted}");
        assert!(formatted.contains("  fn helper(&self) -> char"), "{formatted}");
        assert!(formatted.contains("pub enum State"), "{formatted}");
        assert!(formatted.contains("mod inner"), "{formatted}");
        assert!(formatted.contains("  pub fn nested()"), "{formatted}");
    }

    #[test]
    fn js_ts_outline_extracts_declarations() {
        let src = r#"
export interface Config {
  port: number;
}

export type Mode = "fast" | "slow";

export const DEFAULT_PORT = 8080;

export function startServer(cfg: Config) {
  return cfg.port;
}

export class Client {
  connect() {
    return true;
  }
}
"#;
        let out = extract_outline("ts", src);
        let formatted = format_outline(&out);
        assert!(formatted.contains("export interface Config"), "{formatted}");
        assert!(formatted.contains("export type Mode"), "{formatted}");
        assert!(formatted.contains("export const DEFAULT_PORT"), "{formatted}");
        assert!(formatted.contains("export function startServer(cfg: Config)"), "{formatted}");
        assert!(formatted.contains("export class Client"), "{formatted}");
    }

    #[test]
    fn python_outline_uses_indentation_ranges() {
        let src = r#"
class Worker:
    """
    def not_a_method():
        pass
    """
    def __init__(self, name):
        self.name = name

    async def run(self):
        return self.name

def top_level(x):
    return x + 1

def inline(): pass
"#;
        let out = extract_outline("py", src);
        let formatted = format_outline(&out);
        assert!(!formatted.contains("not_a_method"), "{formatted}");
        assert!(formatted.contains("L2-L11"), "{formatted}");
        assert!(formatted.contains("class Worker"), "{formatted}");
        assert!(formatted.contains("L7-L8"), "{formatted}");
        assert!(formatted.contains("  def __init__(self, name)"), "{formatted}");
        assert!(formatted.contains("L10-L11"), "{formatted}");
        assert!(formatted.contains("  async def run(self)"), "{formatted}");
        assert!(formatted.contains("L13-L14"), "{formatted}");
        assert!(formatted.contains("def top_level(x)"), "{formatted}");
        assert!(formatted.contains("L16"), "{formatted}");
        assert!(formatted.contains("def inline()"), "{formatted}");
    }

    #[test]
    fn go_outline_extracts_funcs_and_types() {
        let src = r#"
package main

type Server struct {
    Addr string
}

type Handler interface {
    Serve()
}

func (s *Server) Start() error {
    return nil
}

func main() {
    s := &Server{}
    _ = s.Start()
}
"#;
        let out = extract_outline("go", src);
        let formatted = format_outline(&out);
        assert!(formatted.contains("L4-L6"), "{formatted}");
        assert!(formatted.contains("type Server struct"), "{formatted}");
        assert!(formatted.contains("L8-L10"), "{formatted}");
        assert!(formatted.contains("type Handler interface"), "{formatted}");
        assert!(formatted.contains("L12-L14"), "{formatted}");
        assert!(formatted.contains("func (s *Server) Start() error"), "{formatted}");
        assert!(formatted.contains("L16-L19"), "{formatted}");
        assert!(formatted.contains("func main()"), "{formatted}");
    }

    #[test]
    fn summarize_cargo_strips_noise_and_keeps_errors_and_failures() {
        let raw = r#"
   Compiling velox v0.1.0 (/tmp/velox)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s
     Running unittests src/main.rs (target/debug/deps/velox-abc)

running 3 tests
test alpha::ok_one ... ok
test alpha::ok_two ... ok
test beta::boom ... FAILED

failures:

---- beta::boom stdout ----
thread 'beta::boom' panicked at src/beta.rs:42:9:
assertion `left == right` failed
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    beta::boom

test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"#;
        let s = summarize_cargo_output(raw, false);
        assert!(!s.contains("Compiling velox"), "{s}");
        assert!(!s.contains("alpha::ok_one"), "{s}");
        assert!(s.contains("test beta::boom ... FAILED"), "{s}");
        assert!(s.contains("src/beta.rs:42:9"), "{s}");
        assert!(s.contains("test result: FAILED. 2 passed; 1 failed"), "{s}");
    }

    #[test]
    fn summarize_cargo_keeps_compiler_error_with_pointer() {
        let raw = r#"
    Checking velox v0.1.0 (/tmp/velox)
error[E0308]: mismatched types
  --> src/code_nav.rs:10:5
   |
10 |     42
   |     ^^ expected `String`, found integer

warning: unused variable: `x`
  --> src/code_nav.rs:5:9

error: could not compile `velox` (bin "velox") due to 1 previous error; 1 warning emitted
"#;
        let s = summarize_cargo_output(raw, false);
        assert!(!s.contains("Checking velox"), "{s}");
        assert!(s.contains("error[E0308]: mismatched types"), "{s}");
        assert!(s.contains("--> src/code_nav.rs:10:5"), "{s}");
        assert!(s.contains("expected `String`, found integer"), "{s}");
        assert!(s.contains("warnings: 1"), "{s}");
    }

    #[test]
    fn summarize_pytest_and_go_and_npm() {
        let py = "..... [100%]\nFAILED tests/test_a.py::test_bad - AssertionError\n1 failed, 5 passed in 0.12s\n";
        let py_s = summarize_pytest_output(py, false);
        assert!(!py_s.contains("....."), "{py_s}");
        assert!(py_s.contains("FAILED tests/test_a.py::test_bad"), "{py_s}");
        assert!(py_s.contains("1 failed, 5 passed"), "{py_s}");

        let go = "?   \texample.com/no\t[no test files]\nok  \texample.com/ok\t0.01s\n--- FAIL: TestBad (0.00s)\n    bad_test.go:12: boom\nFAIL\texample.com/bad\t0.01s\n";
        let go_s = summarize_go_output(go, false);
        assert!(go_s.contains("--- FAIL: TestBad"), "{go_s}");
        assert!(go_s.contains("bad_test.go:12: boom"), "{go_s}");
        assert!(go_s.contains("ok: 1 package(s) passed"), "{go_s}");

        let npm = "> app@1.0.0 test\nPASS src/ok.test.ts\nFAIL src/bad.test.ts\n  ● breaks\nTest Suites: 1 failed, 1 passed\n";
        let npm_s = summarize_npm_output(npm, false);
        assert!(!npm_s.contains("PASS src/ok.test.ts"), "{npm_s}");
        assert!(npm_s.contains("FAIL src/bad.test.ts"), "{npm_s}");
        assert!(npm_s.contains("Test Suites: 1 failed, 1 passed"), "{npm_s}");
    }

    #[test]
    fn build_test_command_for_all_runners() {
        assert_eq!(
            build_test_command(TestRunner::Cargo, Some("foo"), false, Some("core")),
            ("cargo", vec!["test".into(), "-p".into(), "core".into(), "foo".into()])
        );
        assert_eq!(
            build_test_command(TestRunner::Cargo, None, true, None),
            ("cargo", vec!["check".into()])
        );
        assert_eq!(
            build_test_command(TestRunner::Pytest, Some("slow"), false, Some("tests/")),
            ("pytest", vec!["-q".into(), "--tb=short".into(), "tests/".into(), "-k".into(), "slow".into()])
        );
        assert_eq!(
            build_test_command(TestRunner::Go, Some("TestX"), false, Some("pkg")),
            ("go", vec!["test".into(), "./pkg/...".into(), "-run".into(), "TestX".into()])
        );
        assert_eq!(
            build_test_command(TestRunner::Npm, Some("auth"), false, None),
            ("npm", vec!["test".into(), "--".into(), "auth".into()])
        );
    }

    #[test]
    fn detect_runner_from_temp_dir() {
        let base = std::env::temp_dir().join("velox_code_nav_detect_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        assert_eq!(detect_test_runner(&base), None);

        fs::write(base.join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(detect_test_runner(&base), Some(TestRunner::Go));

        fs::write(base.join("package.json"), "{}").unwrap();
        assert_eq!(detect_test_runner(&base), Some(TestRunner::Npm));

        fs::write(base.join("pyproject.toml"), "").unwrap();
        assert_eq!(detect_test_runner(&base), Some(TestRunner::Pytest));

        fs::write(base.join("Cargo.toml"), "").unwrap();
        assert_eq!(detect_test_runner(&base), Some(TestRunner::Cargo));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn exec_symbol_outline_validates_extension_and_confinement() {
        let args = Value::parse(r#"{"path":"README.md"}"#).unwrap();
        let res = exec_symbol_outline(&args, Path::new("."));
        assert!(res.is_error);
        assert!(res.content.contains("Unsupported extension"));

        let esc = Value::parse(r#"{"path":"../outside.rs"}"#).unwrap();
        let res2 = exec_symbol_outline(&esc, Path::new("."));
        assert!(res2.is_error);
        assert!(res2.content.contains("escapes workspace root"));
    }

    #[test]
    fn exec_run_tests_rejects_flag_injection() {
        let dir = std::env::temp_dir().join(format!("velox_code_nav_inj_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\nversion=\"0.1.0\"\n").unwrap();

        let bad_filter = Value::parse(r#"{"filter":"--nocapture"}"#).unwrap();
        assert!(exec_run_tests(&bad_filter, &dir, None).is_error);
        let bad_pkg = Value::parse(r#"{"package":"--all-features"}"#).unwrap();
        assert!(exec_run_tests(&bad_pkg, &dir, None).is_error);
        let ctrl = Value::parse(r#"{"filter":"a\nb"}"#).unwrap();
        assert!(exec_run_tests(&ctrl, &dir, None).is_error);

        let _ = fs::remove_dir_all(&dir);
    }
}
