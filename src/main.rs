//! `velox` — A sleek, zero-dependency local coding agent harness powered by `metal-lm`.

mod agent;
mod art;
mod backend;
mod code_nav;
mod config;
mod editor;
mod ffi;
mod git_tools;
mod json;
mod markdown;
mod skills;
mod swarm;
mod tasks;
mod tool_parser;
mod tools;
mod ui;
mod web;

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcCommand, Stdio};

use agent::{Agent, AgentConfig, PermissionMode, install_sigint_handler};
use art::{
    CREAM, DIM, MUTED, SAGE, TERRACOTTA, mini_avatar, render_art_gallery, render_mobile_banner,
    render_welcome_banner,
};
use backend::Backend;
use config::VeloxConfig;
use editor::{CompletionContext, EditorShortcut, SLASH_COMMANDS, load_history, read_line_interactive};
use ffi::{MetalLmLib, list_local_models, models_dir};
use skills::discover_skills;
use swarm::{
    MAX_SWARM_WORKERS_LIMIT, SwarmConfig, preset_audit_workers, preset_plan_workers,
    preset_review_workers,
};
use tools::ToolProfile;
use ui::{ThinkMode, Ui, detect_git_branch};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct CliArgs {
    command: Command,
    model: Option<String>,
    server: Option<String>,
    api_key: Option<String>,
    prompt: Option<String>,
    max_ctx: u32,
    max_tokens: u32,
    temperature: f32,
    max_steps: usize,
    think_mode: ThinkMode,
    mode: PermissionMode,
    profile: ToolProfile,
    plan_mode: bool,
    system: Option<String>,
    no_banner: bool,
    no_stats: bool,
    mobile: bool,
    swarm: SwarmConfig,
}

enum Command {
    Repl,
    Run,
    Models,
    Skills,
    Doctor,
    Art,
    Help,
    Version,
}

fn parse_args(defaults: &VeloxConfig) -> Result<CliArgs, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    parse_args_from(&raw, defaults)
}

fn parse_args_from(raw: &[String], defaults: &VeloxConfig) -> Result<CliArgs, String> {
    let mut args = CliArgs {
        command: Command::Repl,
        model: defaults.model.clone(),
        server: defaults.server.clone(),
        api_key: env::var("METAL_LM_API_KEY").ok(),
        prompt: None,
        max_ctx: defaults.max_ctx,
        max_tokens: defaults.max_tokens,
        temperature: defaults.temperature,
        max_steps: defaults.max_steps,
        think_mode: defaults.think_mode,
        mode: defaults.mode,
        profile: defaults.profile,
        plan_mode: false,
        system: defaults.system_prompt.clone(),
        no_banner: false,
        no_stats: !defaults.show_stats,
        mobile: defaults.mobile,
        swarm: SwarmConfig {
            enabled: defaults.swarm_enabled,
            max_workers: defaults.max_workers,
            subagent_steps: defaults.subagent_steps,
            subagent_ctx: defaults.subagent_ctx,
            ..SwarmConfig::default()
        },
    };

    let mut i = 0;
    let mut end_of_flags = false;
    while i < raw.len() {
        let a = raw[i].as_str();
        if !end_of_flags && a == "--" {
            end_of_flags = true;
            i += 1;
            continue;
        }
        if end_of_flags {
            if args.prompt.is_some() {
                return Err(format!("Unexpected argument '{a}'. Run `velox --help`."));
            }
            args.command = Command::Run;
            args.prompt = Some(a.to_string());
            i += 1;
            continue;
        }
        match a {
            "-h" | "--help" | "help" => {
                args.command = Command::Help;
                return Ok(args);
            }
            "-V" | "--version" | "version" => {
                args.command = Command::Version;
                return Ok(args);
            }
            "models" if i == 0 => {
                args.command = Command::Models;
            }
            "skills" if i == 0 => {
                args.command = Command::Skills;
            }
            "doctor" if i == 0 => {
                args.command = Command::Doctor;
            }
            "art" | "avatar" if i == 0 => {
                args.command = Command::Art;
            }
            "run" if i == 0 => {
                args.command = Command::Run;
            }
            "-m" | "--model" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --model")?;
                if v.trim().is_empty() {
                    return Err("--model must not be empty".to_string());
                }
                args.model = Some(v.clone());
            }
            "--server" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --server")?;
                if v.trim().is_empty() {
                    return Err("--server must not be empty".to_string());
                }
                args.server = Some(v.clone());
            }
            "--api-key" => {
                i += 1;
                args.api_key = Some(raw.get(i).ok_or("missing value for --api-key")?.clone());
            }
            "-p" | "--prompt" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --prompt")?;
                if args.prompt.is_some() {
                    return Err("prompt specified more than once".to_string());
                }
                args.prompt = Some(v.clone());
                args.command = Command::Run;
            }
            "--max-ctx" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --max-ctx")?;
                let n: u32 = s.parse().map_err(|_| format!("invalid --max-ctx '{s}'"))?;
                if !(1024..=131_072).contains(&n) {
                    return Err(format!("invalid --max-ctx '{s}' (must be 1024..=131072)"));
                }
                args.max_ctx = n;
            }
            "-n" | "--max-tokens" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --max-tokens")?;
                let n: u32 = s
                    .parse()
                    .map_err(|_| format!("invalid --max-tokens '{s}'"))?;
                if !(1..=16_384).contains(&n) {
                    return Err(format!("invalid --max-tokens '{s}' (must be 1..=16384)"));
                }
                args.max_tokens = n;
            }
            "--temp" | "--temperature" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --temp")?;
                let t: f32 = s.parse().map_err(|_| format!("invalid --temp '{s}'"))?;
                if !t.is_finite() || !(0.0..=2.0).contains(&t) {
                    return Err(format!("invalid --temp '{s}' (must be finite 0.0..=2.0)"));
                }
                args.temperature = t;
            }
            "--max-steps" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --max-steps")?;
                let n: usize = s
                    .parse()
                    .map_err(|_| format!("invalid --max-steps '{s}'"))?;
                if !(1..=64).contains(&n) {
                    return Err(format!("invalid --max-steps '{s}' (must be 1..=64)"));
                }
                args.max_steps = n;
            }
            "--mode" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --mode")?;
                args.mode =
                    PermissionMode::parse(s).ok_or_else(|| format!("invalid --mode '{s}' (use ask|auto|yolo)"))?;
            }
            "--profile" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --profile")?;
                args.profile = ToolProfile::parse(s)
                    .ok_or_else(|| format!("invalid --profile '{s}' (use minimal|coding|full)"))?;
            }
            "--plan" => {
                args.plan_mode = true;
            }
            "-y" | "--yes" | "--yolo" => {
                args.mode = PermissionMode::Yolo;
            }
            "--think" => args.think_mode = ThinkMode::Full,
            "--no-think" => args.think_mode = ThinkMode::Off,
            "--no-banner" => args.no_banner = true,
            "--no-stats" => args.no_stats = true,
            "--mobile" => args.mobile = true,
            "--no-swarm" => args.swarm.enabled = false,
            "--max-workers" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --max-workers")?;
                let n: usize = s
                    .parse()
                    .map_err(|_| format!("invalid --max-workers '{s}'"))?;
                args.swarm.max_workers = n.clamp(1, MAX_SWARM_WORKERS_LIMIT);
            }
            "--subagent-steps" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --subagent-steps")?;
                let n: usize = s
                    .parse()
                    .map_err(|_| format!("invalid --subagent-steps '{s}'"))?;
                args.swarm.subagent_steps = n.clamp(1, 20);
            }
            "--subagent-ctx" => {
                i += 1;
                let s = raw.get(i).ok_or("missing value for --subagent-ctx")?;
                let n: u32 = s
                    .parse()
                    .map_err(|_| format!("invalid --subagent-ctx '{s}'"))?;
                args.swarm.subagent_ctx = n.clamp(512, 131_072);
            }
            "-s" | "--system" => {
                i += 1;
                args.system = Some(raw.get(i).ok_or("missing value for --system")?.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag '{other}'. Run `velox --help`."));
            }
            positional => {
                if args.prompt.is_none() {
                    args.command = Command::Run;
                    args.prompt = Some(positional.to_string());
                } else {
                    return Err(format!("Unexpected argument '{positional}'. Run `velox --help`."));
                }
            }
        }
        i += 1;
    }

    Ok(args)
}

fn print_help(ui: &Ui) {
    print!("{}", render_art_gallery(ui.color));
    println!(
        "{}\n\n\
         USAGE:\n  \
           velox [OPTIONS]                    Start interactive agent REPL\n  \
           velox -p \"<prompt>\" [OPTIONS]      Run a single prompt and exit\n  \
           velox run \"<prompt>\" [OPTIONS]     Alias for single-shot run\n  \
           velox models                       List local models in ~/.metal-lm/models\n  \
           velox skills                       List discovered SKILL.md skills\n  \
           velox doctor                       Check metal-lm dylib, GPU, models, and skills\n  \
           velox art                          Show monogram state gallery\n\n\
         OPTIONS:\n  \
           -m, --model <name|path>            Model name in ~/.metal-lm/models or directory path\n  \
               --server <http://...>          Use OpenAI-compatible HTTP server (e.g. metal-lm serve)\n  \
               --api-key <key>                Bearer token for --server (or $METAL_LM_API_KEY)\n  \
               --max-ctx <n>                  KV cache context length (default: 8192)\n  \
           -n, --max-tokens <n>               Max tokens per step (default: 1024)\n  \
               --temp <float>                 Sampling temperature (default: 0.3)\n  \
               --max-steps <n>                Max agentic tool steps per turn (default: 12)\n  \
               --mode <ask|auto|yolo>         Tool permission mode (default: ask)\n  \
               --profile <minimal|coding|full> Tool schema profile (default: coding)\n  \
               --plan                         Start in read-only Plan Mode\n  \
           -y, --yes                          Shorthand for --mode yolo\n  \
               --think / --no-think           Show full or hide <think> blocks (default: compact)\n  \
           -s, --system <text>                Override system prompt\n  \
               --no-banner                    Suppress startup banner\n  \
               --no-stats                     Suppress per-turn telemetry footer\n  \
               --mobile                       Compact UI layout for narrow mobile SSH (e.g. Termius)\n  \
               --max-workers <n>              Max workers per swarm (default: 4, max: 8)\n  \
               --subagent-steps <n>           Max tool steps per swarm worker (default: 6)\n  \
               --subagent-ctx <n>             KV context per native swarm worker (default: 4096)\n  \
               --no-swarm                     Disable the swarm_run tool\n  \
           -h, --help                         Show this help\n  \
           -V, --version                      Show version\n",
        ui.bold_fg(CREAM, &format!("velox v{VERSION} — Local Coding Agent for Apple Silicon"))
    );
}

fn cmd_models(ui: &Ui) {
    let dir = models_dir();
    println!(
        "\n{} {}",
        ui.bold_fg(CREAM, "Local models"),
        ui.fg(MUTED, &format!("({})", dir.display()))
    );
    println!("{}", ui.rainbow(48));
    let models = list_local_models();
    if models.is_empty() {
        ui.print_warn("No local models found. Pull one with: metal-lm pull mlx-community/Qwen3-1.7B-4bit");
        return;
    }
    for (name, path, bytes) in models {
        let gb = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
        println!(
            "  {} {}  {}",
            ui.fg(TERRACOTTA, "●"),
            ui.bold_fg(CREAM, &format!("{name:<36}")),
            ui.fg(MUTED, &format!("{gb:.2} GB  {}", path.display()))
        );
    }
    println!();
}

fn cmd_skills(ui: &Ui, cwd: &Path) {
    let skills = discover_skills(cwd);
    println!("\n{}", ui.bold_fg(CREAM, "Discovered skills"));
    println!("{}", ui.rainbow(48));
    if skills.is_empty() {
        ui.print_info("No SKILL.md files found in .velox/skills, .steve/skills, skills/, .claude/skills, or ~/.velox/skills.");
        return;
    }
    for s in skills {
        println!(
            "  {} {}  {}",
            ui.fg(TERRACOTTA, "●"),
            ui.bold_fg(CREAM, &s.name),
            ui.fg(MUTED, &format!("({})", s.path.display()))
        );
        println!("      {}", ui.fg(DIM, &s.description));
    }
    println!();
}

fn cmd_doctor(ui: &Ui, cwd: &Path) {
    println!("\n{} {}", mini_avatar(art::Mood::Idle, ui.color), ui.bold_fg(CREAM, "velox doctor"));
    println!("{}", ui.rainbow(52));

    match MetalLmLib::load_default() {
        Ok(lib) => {
            ui.print_ok(&format!("libmetal_lm.dylib: {}", lib.lib_path.display()));
            match lib.device_info() {
                Ok(dev) => {
                    let ws_gb = (dev.working_set_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    ui.print_ok(&format!(
                        "Metal GPU: {} ({ws_gb:.1} GB working set, unified={}, bf16={}, apple9={})",
                        dev.device_name,
                        dev.has_unified_memory,
                        dev.supports_bfloat16,
                        dev.supports_apple9
                    ));
                }
                Err(e) => ui.print_error(&format!("Failed to query Metal device: {e}")),
            }
        }
        Err(e) => ui.print_error(&e),
    }

    let models = list_local_models();
    if models.is_empty() {
        ui.print_warn(&format!("Models store empty: {}", models_dir().display()));
    } else {
        ui.print_ok(&format!(
            "Local models: {} installed in {}",
            models.len(),
            models_dir().display()
        ));
    }

    let skills = discover_skills(cwd);
    ui.print_ok(&format!("Skills: {} discovered", skills.len()));
    let cfg = VeloxConfig::load_layered(cwd);
    ui.print_ok(&format!(
        "Tools: {} built-in (default profile: {})",
        tools::tool_schemas().len(),
        cfg.profile.as_str()
    ));
    if cfg.loaded_paths.is_empty() {
        ui.print_info("Config: built-in defaults (run `/config init` to create .velox/config.json)");
    } else {
        let paths: Vec<String> = cfg
            .loaded_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        ui.print_ok(&format!("Config: {}", paths.join(", ")));
    }
    for w in &cfg.warnings {
        ui.print_warn(&format!("Config warning: {w}"));
    }
    for line in web::browser_status_summary().lines() {
        ui.print_info(line);
    }
    println!();
}

fn open_backend(args: &CliArgs) -> Result<Backend, String> {
    if let Some(url) = &args.server {
        Backend::open_http(url, args.model.as_deref(), args.max_ctx, args.api_key.clone())
    } else {
        Backend::open_native(args.model.as_deref(), args.max_ctx)
    }
}

fn print_banner(agent: &Agent, ui: &Ui) {
    let meta = agent.backend.meta();
    if ui.mobile {
        print!(
            "{}",
            render_mobile_banner(
                VERSION,
                &meta.model_name,
                agent.config.mode.as_str(),
                agent.skills.len(),
                agent.tools_json.len(),
                ui.current_width(),
                ui.color,
            )
        );
        return;
    }
    let banner = render_welcome_banner(
        VERSION,
        &meta.model_name,
        &meta.device_name,
        &meta.quant_label,
        &agent.cwd.display().to_string(),
        agent.skills.len(),
        agent.tools_json.len(),
        agent.config.mode.as_str(),
        ui.color,
    );
    print!("{banner}");
}

fn handle_slash(input: &str, agent: &mut Agent, ui: &mut Ui) -> bool {
    let mut parts = input.splitn(2, ' ');
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    match cmd {
        "/quit" | "/exit" | "/q" => return true,
        "/help" | "/h" => {
            println!();
            for entry in SLASH_COMMANDS {
                println!(
                    "  {}  {}",
                    ui.bold_fg(TERRACOTTA, &format!("{:<16}", entry.usage)),
                    ui.fg(MUTED, entry.desc)
                );
            }
            println!(
                "\n  {}",
                ui.fg(
                    DIM,
                    "keys: Ctrl+T thinking · Ctrl+O tools · Ctrl+R history · Ctrl+L clear · @file attach · Option+←/→ word"
                )
            );
            println!();
        }
        "/context" => {
            let b = agent.context_breakdown();
            println!("\n{}", ui.bold_fg(CREAM, "Context budget"));
            println!("  system:       ~{} tok", b.system_tokens);
            println!("  tool schemas: ~{} tok", b.tools_tokens);
            println!("  conversation: ~{} tok ({} msgs)", b.history_tokens, agent.messages.len());
            println!(
                "  total:        ~{}/{} tok ({:.1}%)",
                b.total_tokens,
                b.max_ctx,
                b.pct()
            );
            println!("  auto-compact: {}%", agent.config.auto_compact_pct);
            println!();
        }
        "/config" => {
            if arg == "init" {
                match VeloxConfig::write_starter_project_config(&agent.cwd) {
                    Ok(p) => ui.print_ok(&format!("Wrote starter config to {}", p.display())),
                    Err(e) => ui.print_error(&e),
                }
            } else {
                let mut cfg = VeloxConfig::load_layered(&agent.cwd);
                cfg.model = Some(agent.backend.meta().model_name.clone());
                cfg.max_ctx = agent.backend.meta().max_ctx;
                cfg.max_tokens = agent.config.max_tokens;
                cfg.temperature = agent.config.temperature;
                cfg.max_steps = agent.config.max_steps;
                cfg.mode = agent.config.mode;
                cfg.profile = agent.config.profile;
                cfg.think_mode = agent.config.think_mode;
                cfg.mobile = ui.mobile;
                cfg.auto_compact_pct = agent.config.auto_compact_pct;
                println!("\n{}", ui.bold_fg(CREAM, "Effective config"));
                for line in cfg.format_summary().lines() {
                    println!("  {line}");
                }
                println!();
            }
        }
        "/init" => {
            let out_path = agent.cwd.join("VELOX.md");
            if out_path.exists() && arg != "force" {
                ui.print_warn("VELOX.md already exists. Run `/init force` to overwrite.");
            } else {
                let files = tools::list_workspace_files(&agent.cwd, 40);
                let top_list = files
                    .iter()
                    .take(15)
                    .map(|f| format!("- `{f}`"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let stack = if agent.cwd.join("Cargo.toml").exists() {
                    "Rust (Cargo)"
                } else if agent.cwd.join("package.json").exists() {
                    "Node / JavaScript / TypeScript"
                } else if agent.cwd.join("pyproject.toml").exists() {
                    "Python"
                } else if agent.cwd.join("go.mod").exists() {
                    "Go"
                } else {
                    "General"
                };
                let content = format!(
                    "# VELOX.md\n\n\
                     Project instructions for `velox`:\n\n\
                     - Primary stack: {stack}\n\
                     - Inspect existing code before editing and keep changes minimal.\n\
                     - Verify edits with the project's test/build command.\n\n\
                     ## Key Files\n\n{top_list}\n"
                );
                match fs::write(&out_path, content) {
                    Ok(()) => {
                        agent.reload_system_prompt();
                        ui.print_ok(&format!("Generated {} and reloaded context.", out_path.display()));
                    }
                    Err(e) => ui.print_error(&format!("Failed to write VELOX.md: {e}")),
                }
            }
        }
        "/export" => {
            let target = if arg.is_empty() { None } else { Some(arg) };
            match agent.export_markdown(target) {
                Ok(p) => ui.print_ok(&format!("Exported session to {}", p.display())),
                Err(e) => ui.print_error(&e),
            }
        }
        "/retry" => {
            if let Some(prev_prompt) = agent.pop_last_turn() {
                ui.print_info("Retrying last turn…");
                if let Err(e) = agent.run_turn(&prev_prompt, ui) {
                    ui.print_error(&e);
                }
                println!();
            } else {
                ui.print_warn("No previous user turn to retry.");
            }
        }
        "/avatar" | "/art" => print!("{}", render_art_gallery(ui.color)),
        "/mobile" => {
            ui.mobile = !ui.mobile;
            ui.refresh_width();
            ui.print_ok(&format!(
                "Mobile layout: {}",
                if ui.mobile { "on (compact)" } else { "off (desktop)" }
            ));
        }
        "/reset" | "/clear" => {
            agent.reset();
            ui.print_ok("Conversation cleared and KV cache reset.");
        }
        "/compact" => {
            let (before, after) = agent.compact();
            ui.print_ok(&format!(
                "Compacted context: {before} -> {after} chars (KV cache reset)."
            ));
        }
        "/stats" => {
            let meta = agent.backend.meta();
            println!("\n{}", ui.bold_fg(CREAM, "Session telemetry"));
            println!("  model:  {} ({})", meta.model_name, meta.engine_label);
            println!("  msgs:   {} ({} turns)", agent.messages.len(), agent.total_turns);
            if let Some(t) = agent.backend.telemetry() {
                let metal_mb = (t.metal_allocated_bytes as f64) / (1024.0 * 1024.0);
                let rss_mb = (t.process_footprint_bytes as f64) / (1024.0 * 1024.0);
                let w_mb = (t.weight_bytes as f64) / (1024.0 * 1024.0);
                let kv_mb = (t.kv_bytes as f64) / (1024.0 * 1024.0);
                println!(
                    "  kv:     {}/{} tokens ({:.1}%)",
                    t.kv_used_tokens,
                    t.kv_max_ctx,
                    t.kv_pct()
                );
                println!(
                    "  cache:  {:.1}% ({}/{} prompt tokens reused)",
                    t.cache_hit_pct(),
                    t.total_cached_prefix_tokens,
                    t.total_prompt_tokens
                );
                println!(
                    "  memory: weights {w_mb:.0} MB · kv {kv_mb:.1} MB · metal {metal_mb:.0} MB · rss {rss_mb:.0} MB"
                );
            }
            println!();
        }
        "/diff" => {
            let full = matches!(arg, "full" | "--full" | "-f");
            let mut cmd = ProcCommand::new("git");
            cmd.arg("diff").current_dir(&agent.cwd);
            if !full {
                cmd.arg("--stat");
            }
            match cmd.output() {
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stdout).to_string();
                    let err = String::from_utf8_lossy(&out.stderr).to_string();
                    if !out.status.success() {
                        ui.print_error(err.trim());
                    } else if text.trim().is_empty() {
                        ui.print_info("Working tree clean (no unstaged changes).");
                    } else {
                        println!();
                        ui.print_tool_result_timed(text.trim_end(), false, None);
                        println!();
                    }
                }
                Err(e) => ui.print_error(&format!("Failed to run git diff: {e}")),
            }
        }
        "/undo" => {
            if arg == "list" {
                if agent.undo_stack.is_empty() {
                    ui.print_info("Undo stack is empty.");
                } else {
                    println!("\n{}", ui.bold_fg(CREAM, "Session undo stack"));
                    for (i, entry) in agent.undo_stack.iter().rev().enumerate() {
                        let kind = if entry.previous.is_some() { "edit" } else { "create" };
                        println!("  {} [{kind}] {}", i + 1, entry.display_path);
                    }
                    println!();
                }
            } else {
                let n = if arg.is_empty() {
                    1usize
                } else {
                    match arg.parse::<usize>() {
                        Ok(k) if k > 0 => k,
                        _ => {
                            ui.print_error("Usage: /undo [count|list]");
                            return false;
                        }
                    }
                };
                match agent.undo_last_n(n) {
                    Ok(msgs) => {
                        for m in msgs {
                            ui.print_ok(&m);
                        }
                    }
                    Err(e) => ui.print_warn(&e),
                }
            }
        }
        "/copy" => {
            if agent.last_assistant_message.trim().is_empty() {
                ui.print_warn("No assistant message to copy yet.");
            } else {
                match ProcCommand::new("pbcopy")
                    .stdin(Stdio::piped())
                    .spawn()
                {
                    Ok(mut child) => {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(agent.last_assistant_message.as_bytes());
                        }
                        match child.wait() {
                            Ok(st) if st.success() => {
                                let lines = agent.last_assistant_message.lines().count();
                                let bytes = agent.last_assistant_message.len();
                                ui.print_ok(&format!(
                                    "Copied last assistant message ({lines} lines, {bytes} bytes) to clipboard."
                                ));
                            }
                            _ => ui.print_error("pbcopy failed."),
                        }
                    }
                    Err(e) => ui.print_error(&format!("Failed to launch pbcopy: {e}")),
                }
            }
        }
        "/models" => cmd_models(ui),
        "/model" => {
            if arg.is_empty() {
                ui.print_info(&format!("Current model: {}", agent.backend.meta().model_name));
            } else {
                ui.print_info(&format!("Loading {arg}…"));
                match Backend::open_native(Some(arg), agent.backend.meta().max_ctx) {
                    Ok(mut new_backend) => {
                        new_backend.set_model_name(arg.to_string());
                        agent.backend = new_backend;
                        agent.reset();
                        ui.print_ok(&format!("Switched to {arg}."));
                    }
                    Err(e) => ui.print_error(&e),
                }
            }
        }
        "/skills" => cmd_skills(ui, &agent.cwd),
        "/skill" => {
            if arg.is_empty() {
                ui.print_warn("Usage: /skill <name>");
            } else {
                match agent.activate_skill(arg) {
                    Ok(name) => ui.print_ok(&format!("Activated skill '{name}' (sent to context).")),
                    Err(e) => ui.print_error(&e),
                }
            }
        }
        "/tools" => {
            println!("\n{}", ui.bold_fg(CREAM, "Built-in tools"));
            for schema in &agent.tools_json {
                if let Some(f) = schema.get("function") {
                    let name = f.get_str("name").unwrap_or("");
                    let desc = f.get_str("description").unwrap_or("");
                    println!(
                        "  {} {}  {}",
                        ui.fg(TERRACOTTA, "●"),
                        ui.bold_fg(CREAM, &format!("{name:<14}")),
                        ui.fg(MUTED, desc)
                    );
                }
            }
            println!();
        }
        "/todos" => {
            if agent.todos.is_empty() {
                ui.print_info("No active todos.");
            } else {
                println!();
                for t in &agent.todos {
                    let (icon, rgb) = match t.status.as_str() {
                        "done" => ("✓", SAGE),
                        "in_progress" => ("◐", TERRACOTTA),
                        _ => ("○", MUTED),
                    };
                    println!("  {} {}", ui.fg(rgb, icon), ui.fg(CREAM, &t.content));
                }
                println!();
            }
        }
        "/swarm" => {
            let (sub, rest) = match arg.split_once(' ') {
                Some((a, b)) => (a, b.trim()),
                None => (arg, ""),
            };
            match sub {
                "" | "status" => {
                    let state = if agent.config.swarm.enabled {
                        format!(
                            "enabled (max {} workers, {} steps, {} ctx)",
                            agent.config.swarm.max_workers,
                            agent.config.swarm.subagent_steps,
                            agent.config.swarm.subagent_ctx
                        )
                    } else {
                        "disabled".to_string()
                    };
                    ui.print_info(&format!("Swarm: {state}"));
                    if let Some(report) = agent.last_swarm.clone() {
                        ui.print_swarm_report(&report);
                    } else {
                        ui.print_info("No swarm runs yet. Try: /swarm audit | plan | review | <goal>");
                    }
                }
                "board" => {
                    if let Some(report) = &agent.last_swarm {
                        if report.board.is_empty() {
                            ui.print_info("Last swarm posted no board notes.");
                        } else {
                            println!("\n{}", ui.bold_fg(CREAM, "Last swarm message board"));
                            for m in &report.board {
                                println!(
                                    "  {} {}  {}",
                                    ui.fg(TERRACOTTA, "◆"),
                                    ui.bold_fg(CREAM, &m.author),
                                    ui.fg(MUTED, &m.text)
                                );
                            }
                            println!();
                        }
                    } else {
                        ui.print_info("No swarm runs yet. Try: /swarm audit | plan | review | <goal>");
                    }
                }
                "on" => {
                    agent.set_swarm_enabled(true);
                    ui.print_ok("Swarm tool (swarm_run) enabled.");
                }
                "off" => {
                    agent.set_swarm_enabled(false);
                    ui.print_ok("Swarm tool (swarm_run) disabled.");
                }
                "audit" => {
                    let spec = preset_audit_workers(rest);
                    println!(
                        "\n{} {}({})",
                        ui.fg(TERRACOTTA, "●"),
                        ui.bold_fg(CREAM, "swarm"),
                        ui.fg(MUTED, &spec.goal)
                    );
                    let report = agent.run_swarm_spec(spec, ui);
                    ui.print_swarm_report(&report);
                    ui.print_ok("Swarm report added to conversation context.");
                }
                "plan" => {
                    let spec = preset_plan_workers(rest);
                    println!(
                        "\n{} {}({})",
                        ui.fg(TERRACOTTA, "●"),
                        ui.bold_fg(CREAM, "swarm"),
                        ui.fg(MUTED, &spec.goal)
                    );
                    let report = agent.run_swarm_spec(spec, ui);
                    ui.print_swarm_report(&report);
                    ui.print_ok("Swarm report added to conversation context.");
                }
                "review" => {
                    let spec = preset_review_workers(rest);
                    println!(
                        "\n{} {}({})",
                        ui.fg(TERRACOTTA, "●"),
                        ui.bold_fg(CREAM, "swarm"),
                        ui.fg(MUTED, &spec.goal)
                    );
                    let report = agent.run_swarm_spec(spec, ui);
                    ui.print_swarm_report(&report);
                    ui.print_ok("Swarm report added to conversation context.");
                }
                "custom" => {
                    ui.print_info("Enter a custom swarm goal (leave blank to cancel):");
                    if let Ok(Some(goal)) = ui.read_user_input() {
                        let g = goal.trim();
                        if !g.is_empty() {
                            println!(
                                "\n{} {}({})",
                                ui.fg(TERRACOTTA, "●"),
                                ui.bold_fg(CREAM, "swarm"),
                                ui.fg(MUTED, g)
                            );
                            let report = agent.run_swarm_command(g, ui);
                            ui.print_swarm_report(&report);
                            ui.print_ok("Swarm report added to conversation context.");
                        } else {
                            ui.print_info("Cancelled.");
                        }
                    }
                }
                _ => {
                    println!(
                        "\n{} {}({})",
                        ui.fg(TERRACOTTA, "●"),
                        ui.bold_fg(CREAM, "swarm"),
                        ui.fg(MUTED, arg)
                    );
                    let report = agent.run_swarm_command(arg, ui);
                    ui.print_swarm_report(&report);
                    ui.print_ok("Swarm report added to conversation context.");
                }
            }
        }
        "/mode" => {
            if arg.is_empty() {
                ui.print_info(&format!("Permission mode: {}", agent.config.mode.as_str()));
            } else if let Some(m) = PermissionMode::parse(arg) {
                agent.config.mode = m;
                ui.print_ok(&format!("Permission mode set to '{}'.", m.as_str()));
            } else {
                ui.print_error("Invalid mode. Choose: ask | auto | yolo");
            }
        }
        "/plan" => match arg {
            "" => {
                ui.print_info(&format!(
                    "Plan mode: {}",
                    if agent.config.plan_mode {
                        "on (read-only — `/plan approve` to execute)"
                    } else {
                        "off"
                    }
                ));
            }
            "on" => {
                agent.set_plan_mode(true);
                ui.print_ok("Plan mode enabled (read-only). Mutating tools are blocked until `/plan approve`.");
            }
            "off" => {
                agent.set_plan_mode(false);
                ui.print_ok("Plan mode disabled.");
            }
            "approve" => {
                agent.set_plan_mode(false);
                ui.print_ok("Plan approved — plan mode disabled. Ready to execute changes.");
            }
            _ => ui.print_error("Usage: /plan [on|off|approve]"),
        },
        "/profile" => {
            if arg.is_empty() {
                ui.print_info(&format!(
                    "Tool profile: {} ({} tools active)",
                    agent.config.profile.as_str(),
                    agent.tools_json.len()
                ));
            } else if let Some(p) = ToolProfile::parse(arg) {
                agent.set_profile(p);
                ui.print_ok(&format!(
                    "Tool profile set to '{}' ({} tools, KV cache reset).",
                    p.as_str(),
                    agent.tools_json.len()
                ));
            } else {
                ui.print_error("Invalid profile. Choose: minimal | coding | full");
            }
        }
        "/tasks" => {
            let tasks = agent.tasks.list_summary();
            let running = tasks.iter().filter(|t| t.running).count();
            let status = agent.tasks.status_text(None);
            println!(
                "\n{}",
                ui.bold_fg(
                    CREAM,
                    &if tasks.is_empty() {
                        "Background tasks".to_string()
                    } else {
                        format!("Background tasks ({running} running / {} total)", tasks.len())
                    }
                )
            );
            for line in status.lines() {
                println!("  {line}");
            }
            println!();
        }
        "/temp" => match arg.parse::<f32>() {
            Ok(v) if v.is_finite() && (0.0..=2.0).contains(&v) => {
                agent.config.temperature = v;
                ui.print_ok(&format!("Temperature set to {v:.2}"));
            }
            _ => ui.print_error("Usage: /temp <0.0..=2.0>"),
        },
        "/think" => {
            if arg.is_empty() {
                agent.config.think_mode = agent.config.think_mode.cycle();
            } else if let Some(m) = ThinkMode::parse(arg) {
                agent.config.think_mode = m;
            } else {
                ui.print_error("Invalid think mode. Choose: compact | full | off");
                return false;
            }
            ui.print_ok(&format!(
                "Thinking display: {}",
                agent.config.think_mode.as_str()
            ));
        }
        "/system" => {
            if arg.is_empty() {
                ui.print_warn("Usage: /system <prompt>");
            } else {
                agent.config.system_override = Some(arg.to_string());
                agent.reload_system_prompt();
                ui.print_ok("System prompt updated and conversation reset.");
            }
        }
        "/save" => {
            let name = if arg.is_empty() { "latest" } else { arg };
            match agent.save_session(name) {
                Ok(p) => ui.print_ok(&format!("Saved session to {}", p.display())),
                Err(e) => ui.print_error(&e),
            }
        }
        "/sessions" => {
            let list = Agent::list_saved_sessions();
            if list.is_empty() {
                ui.print_info("No saved sessions in ~/.velox/sessions/");
            } else {
                for s in list {
                    println!("  {} {s}", ui.fg(TERRACOTTA, "●"));
                }
            }
        }
        "/load" => {
            if arg.is_empty() {
                ui.print_warn("Usage: /load <name>");
            } else {
                match agent.load_session(arg) {
                    Ok(n) => ui.print_ok(&format!("Loaded session '{arg}' ({n} messages).")),
                    Err(e) => ui.print_error(&e),
                }
            }
        }
        other => {
            ui.print_warn(&format!("Unknown command '{other}'. Type /help."));
        }
    }
    false
}

fn main() {
    let mut ui = Ui::detect();
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let file_cfg = VeloxConfig::load_layered(&cwd);
    for w in &file_cfg.warnings {
        ui.print_warn(&format!("config: {w}"));
    }

    let args = match parse_args(&file_cfg) {
        Ok(a) => a,
        Err(e) => {
            ui.print_error(&e);
            std::process::exit(1);
        }
    };
    ui.mobile = args.mobile;
    ui.refresh_width();

    match args.command {
        Command::Help => {
            print_help(&ui);
            return;
        }
        Command::Version => {
            println!("velox {VERSION}");
            return;
        }
        Command::Models => {
            cmd_models(&ui);
            return;
        }
        Command::Skills => {
            cmd_skills(&ui, &cwd);
            return;
        }
        Command::Doctor => {
            cmd_doctor(&ui, &cwd);
            return;
        }
        Command::Art => {
            print!("{}", render_art_gallery(ui.color));
            return;
        }
        Command::Repl | Command::Run => {}
    }

    install_sigint_handler();

    let backend = match open_backend(&args) {
        Ok(b) => b,
        Err(e) => {
            ui.print_error(&e);
            std::process::exit(1);
        }
    };

    let config = AgentConfig {
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        max_steps: args.max_steps,
        think_mode: args.think_mode,
        auto_compact_pct: file_cfg.auto_compact_pct,
        deny_tools: file_cfg.deny_tools.iter().cloned().collect(),
        mode: args.mode,
        profile: args.profile,
        plan_mode: args.plan_mode,
        system_override: args.system,
        show_stats: !args.no_stats,
        swarm: args.swarm,
        ..AgentConfig::default()
    };

    let mut agent = Agent::new(backend, config, cwd);
    for t in &file_cfg.allow_tools {
        agent.allowed_tools.insert(t.clone());
    }

    if matches!(args.command, Command::Run) {
        let prompt = args.prompt.unwrap_or_default();
        if prompt.trim().is_empty() {
            ui.print_error("Provide a prompt with `velox -p \"...\"`");
            std::process::exit(1);
        }
        if !args.no_banner && ui.is_tty {
            print_banner(&agent, &ui);
        }
        if let Err(e) = agent.run_turn(&prompt, &ui) {
            agent.tasks.kill_all();
            ui.print_error(&e);
            std::process::exit(1);
        }
        agent.tasks.kill_all();
        return;
    }

    if !args.no_banner {
        print_banner(&agent, &ui);
    }

    let mut history: Vec<String> = load_history();
    loop {
        ui.refresh_width();
        let kv_pct = agent
            .backend
            .telemetry()
            .map(|t| t.kv_pct())
            .or_else(|| Some(agent.context_breakdown().pct()));
        let model_name = agent.backend.meta().model_name.clone();
        let mode_str = agent.config.mode.as_str().to_string();
        let git_branch = detect_git_branch(&agent.cwd);
        let swarm_badge = agent
            .last_swarm
            .as_ref()
            .map(|r| format!("swarm {}/{}", r.ok_count(), r.workers.len()));

        let plan_mode = agent.config.plan_mode;
        ui.print_prompt_bar_ex(
            &model_name,
            &mode_str,
            kv_pct,
            git_branch.as_deref(),
            swarm_badge.as_deref(),
            plan_mode,
        );
        let ctx = CompletionContext {
            skills: agent
                .skills
                .iter()
                .map(|s| (s.name.clone(), s.description.clone()))
                .collect(),
            models: list_local_models()
                .into_iter()
                .map(|(n, _, bytes)| {
                    let gb = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    (n, format!("{gb:.2} GB"))
                })
                .collect(),
            sessions: Agent::list_saved_sessions(),
            files: tools::list_workspace_files(&agent.cwd, 200),
        };
        let branch_ref = git_branch.as_deref();
        let swarm_ref = swarm_badge.as_deref();
        let input = match read_line_interactive(
            &ui,
            &mut history,
            &ctx,
            |u| {
                u.print_prompt_bar_ex(&model_name, &mode_str, kv_pct, branch_ref, swarm_ref, plan_mode);
            },
            |u, sc| match sc {
                EditorShortcut::ToggleThink => agent.toggle_think_shortcut(u),
                EditorShortcut::ToggleTools => agent.toggle_tools_shortcut(u),
            },
        ) {
            Ok(Some(line)) => line,
            Ok(None) => {
                if ui.is_tty {
                    println!("{}", ui.fg(MUTED, "\n  Goodbye."));
                }
                break;
            }
            Err(e) => {
                ui.print_error(&format!("stdin error: {e}"));
                break;
            }
        };
        let trimmed = input.trim();
        if trimmed.is_empty() {
            continue;
        }
        ui.print_prompt_close();
        if trimmed.starts_with('/') {
            if handle_slash(trimmed, &mut agent, &mut ui) {
                if ui.is_tty {
                    println!("{}", ui.fg(MUTED, "  Goodbye."));
                }
                break;
            }
            continue;
        }
        if let Err(e) = agent.run_turn(trimmed, &ui) {
            ui.print_error(&e);
        }
        println!();
    }
    agent.tasks.kill_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_args_validates_numeric_bounds_and_duplicates() {
        let cfg = VeloxConfig::default();
        assert!(parse_args_from(&s(&["--max-ctx", "0"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--max-tokens", "0"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--max-steps", "0"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--temp", "NaN"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--temp", "inf"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--temp", "-0.1"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--temp", "3.0"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["-p", "a", "b"]), &cfg).is_err());
        assert!(parse_args_from(&s(&["--model", ""]), &cfg).is_err());

        let ok = parse_args_from(&s(&["--temp", "0.7", "--", "-literal"]), &cfg).unwrap();
        assert!(matches!(ok.command, Command::Run));
        assert_eq!(ok.prompt.as_deref(), Some("-literal"));
        assert!((ok.temperature - 0.7).abs() < 1e-5);
    }
}
