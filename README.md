<p align="center">
  <img src="assets/velox-banner.png" alt="velox — Local coding agent · Apple Silicon" width="100%" />
</p>

<p align="center">
  <img src="assets/velox-avatar.png" alt="velox avatar" width="112" />
  <br />
  <strong>velox</strong> — A sleek, zero-dependency local coding agent harness for Apple Silicon, powered by <a href="../metal-lm"><code>metal-lm</code></a>.
</p>

---

## Highlights

- **Built for local LLMs** — Auto-compaction at configurable context thresholds (`auto_compact_pct`, default 82%), loop/stall guard for repeated identical tool calls, tolerant tool-call JSON parser (fenced blocks, trailing commas, `tool`/`args`/`parameters` aliases), chunked OpenAI `delta.tool_calls` reassembly, and `reasoning_content` streaming support.
- **Layered config & rules** — Defaults < `~/.velox/config.json` < `.velox/config.json` < CLI flags, with `allow_tools`/`deny_tools` policies, plus `.velox/rules/*.md` and `VELOX.md` / `STEVE.md` / `CLAUDE.md` / `AGENTS.md` context loading.
- **`@file` context mentions & autocomplete** — Reference `@src/main.rs` or `@src/agent.rs:10-50` right in prompts with live dropdown completion to attach exact code slices in a single turn (saving round-trips on smaller models).
- **Zero-dependency Rust (edition 2024)** — Compiles quickly into a single small native binary with zero external crates.
- **Direct `metal-lm` C-ABI integration** — Dynamically loads `libmetal_lm.dylib` via `dlopen` for unified-memory inference, automatic **LCP KV-cache prefix reuse**, live GPU/RSS telemetry, and async-signal-safe `Ctrl+C` cooperative cancellation.
- **Optional OpenAI HTTP/SSE mode** — Pass `--server http://127.0.0.1:8080` to attach to `metal-lm serve` or any OpenAI-compatible loopback server (with cancellable read timeouts).
- **Subagent swarms with live status board** — Fan out parallel workers or run sequential pipelines sharing a thread-safe `SwarmBoard` (`swarm_run` tool and `/swarm audit | plan | review | custom | <goal>`). Updates a compact in-place ANSI status board during execution and finishes with a styled `SwarmReport` card.
- **Sleek streaming terminal UX** —
  - TTFT spinner (`⠋⠙⠹… thinking · 1.2s`) that clears on the first streamed chunk.
  - Zero-dep **streaming Markdown** renderer (`src/markdown.rs`) styling headings, `**bold**`, `` `inline code` `` pills, lists, blockquotes, rules, and fenced code blocks with language labels.
  - **Collapsible `<think>` blocks** (`compact` default, `full`, `off`) toggleable with **`Ctrl+T`** both at the prompt and mid-stream.
  - **Expandable tool cards** with right-aligned elapsed time, unified line-numbered diffs (`@@ -l,c +l,c @@` + `+N -M`), and **`Ctrl+O`** expand/collapse toggle.
- **Raw-mode multi-line editor** — Persistent history (`~/.velox/history`, last 500 entries), bracketed paste (`\x1b[?2004h`), trailing `\` continuation, wrapped-line cursor math, **`Ctrl+R`** substring+fuzzy history search, **`Ctrl+L`** clear-and-redraw, `Option+←/→` word navigation, mouse-scroll escape safety, inline dim argument hints, and live terminal resize awareness.
- **Single-keypress permissions & session undo** — `ask` (default), `auto`, and `yolo` (`--yes`) modes with raw single-key prompts (`y`/`Enter` allow, `n`/`Esc` deny, `a` always, `Y` yolo) showing live diff previews, plus `/undo` to revert recent `edit_file` / `write_file` changes.
- **Skills & project context** — Progressive-disclosure `SKILL.md` discovery (`.velox/skills`, `.steve/skills`, `skills/`, `.claude/skills`, `~/.velox/skills`) plus automatic `VELOX.md`, `STEVE.md`, `CLAUDE.md`, and `AGENTS.md` loading.
- **Sleek monogram art** — Geometric beveled `V` monogram rendered with Unicode half-blocks & truecolor ANSI (`velox art`), plus PNG & SVG assets in [`assets/`](assets/).

## Quick Start

```bash
# Build velox
cargo build --release

# Run unit tests
cargo test

# Verify metal-lm dylib, Metal GPU, local models, and skills
./target/release/velox doctor

# Preview the monogram state sheet
./target/release/velox art

# Start the interactive agent REPL (auto-selects first model in ~/.metal-lm/models)
./target/release/velox

# Pick a specific model or run single-shot
./target/release/velox -m Qwen3-1.7B-4bit -p "Inspect Cargo.toml and summarize this project."

# Or connect to a running `metal-lm serve` instance
./target/release/velox --server http://127.0.0.1:8080
```

### Notable CLI Flags

| Flag | Default | Description |
| :--- | :--- | :--- |
| `-m, --model <name\|path>` | auto | Model name in `~/.metal-lm/models` or directory path |
| `--server <http://...>` | native FFI | Use an OpenAI-compatible HTTP/SSE server |
| `--api-key <key>` | `$METAL_LM_API_KEY` | Bearer token for `--server` |
| `--max-ctx <n>` | `8192` | KV cache context length |
| `-n, --max-tokens <n>` | `1024` | Max generated tokens per step |
| `--temp <float>` | `0.3` | Sampling temperature |
| `--max-steps <n>` | `12` | Max agentic tool steps per turn |
| `--mode <ask\|auto\|yolo>` | `ask` | Tool permission mode (`-y`/`--yes` for `yolo`) |
| `--profile <minimal\|coding\|full>` | `coding` | Tool schema profile (`minimal`: 5 tools, `coding`: 18+swarm incl. `web_search`/`web_fetch`, `full`: 23+swarm incl. `browser` & `task_*`) |
| `--plan` | off | Start in read-only Plan Mode (blocks mutating tools until `/plan approve`) |
| `--think` / `--no-think` | `compact` | Start with full or hidden `<think>` blocks |
| `--max-workers <n>` | `4` (max `8`) | Max workers per swarm run |
| `--subagent-steps <n>` | `6` | Max tool steps per swarm worker |
| `--subagent-ctx <n>` | `4096` | KV context per native swarm worker |
| `--no-swarm` | off | Disable the `swarm_run` tool |
| `--no-banner` / `--no-stats` | off | Suppress startup banner or telemetry footer |
| `--mobile` | off | Compact layout for narrow mobile SSH clients (e.g. Termius on iPhone) |

### Optional Environment Variables

| Variable | Purpose |
| :--- | :--- |
| `METAL_LM_API_KEY` | Bearer token for `--server` HTTP/SSE mode |
| `METAL_LM_LIB_PATH` | Override path to `libmetal_lm.dylib` |
| `METAL_LM_MODELS_DIR` | Override model directory (default `~/.metal-lm/models`) |
| `METAL_LM_HOME` | Base directory containing `models/` when `METAL_LM_MODELS_DIR` is unset |
| `BRAVE_API_KEY` | Enables Brave Search API backend for `web_search` |
| `SEARXNG_URL` | Enables self-hosted SearXNG JSON backend for `web_search` (falls back to DuckDuckGo HTML/Lite) |
| `VELOX_ALLOW_LOCAL_FETCH` | Set to `1` to allow `web_fetch` / `browser` access to localhost/private IPs (metadata/link-local remain blocked) |

## Keyboard Shortcuts

| Keybind | Context | Action |
| :--- | :--- | :--- |
| `Ctrl+T` | Prompt & streaming | Toggle `<think>` blocks between `compact` and `full` (also replays last turn's reasoning) |
| `Ctrl+O` | Prompt & streaming | Toggle tool call output between `compact` (6 lines) and `expanded` (up to 120 lines) |
| `Ctrl+R` | Prompt | Reverse incremental history search (substring first, fuzzy fallback; `Ctrl+R` cycles older matches) |
| `Ctrl+L` | Prompt | Clear screen while preserving session and prompt bar |
| `Option+←` / `Option+→` | Prompt | Jump backward/forward by word (`ESC b`/`f`, `\x1b[1;3D`/`C`, `Ctrl+←/→`) |
| `Alt+Enter` / trailing `\` | Prompt | Insert a literal newline without submitting |
| `Tab` / `↑` / `↓` / `Esc` | Slash palette | Complete, navigate, or dismiss the slash-command dropdown |
| `Ctrl+C` | Prompt / Streaming | Clear current input line (or exit if empty) / cancel active generation via `SIGINT` |
| `y` / `n` / `a` / `Y` / `Esc` | Permission prompt | Single-key allow once, deny, always allow tool, switch to `yolo`, or cancel |

## Built-in Tools

| Tool | Description | Mutating |
| :--- | :--- | :---: |
| `read_file` | Read workspace text files with line numbers (`start_line`/`end_line`, binary-safe, 16 MB cap, pagination hints) | No |
| `glob_files` | Find files matching `*`, `?`, `**` globs (sorted, skips `.git`/`target`/`node_modules`) | No |
| `list_dir` | List directory entries with types and sizes | No |
| `search_files` | Recursive literal search with optional `glob` filter and `case_insensitive` mode | No |
| `symbol_outline` | Extract top-level functions, types, impls, and methods with line ranges (Rust, Python, JS/TS, Go) | No |
| `git_status` | Grouped git working-tree status (staged, unstaged, untracked, conflicts) | No |
| `git_diff` | Git diff for working tree, staged changes, or validated ref spec (`stat`/`path` optional) | No |
| `git_log` | Compact commit log (`limit` 1..=50, optional `path`) | No |
| `run_tests` | Auto-detect and run Cargo/pytest/npm/go tests (or check-only) with compact summaries | Runner\* |
| `ask_user` | Interactive clarification card with numbered choices or custom answer | No |
| `load_skill` | Dynamically load a `SKILL.md` skill by name | No |
| `todo_write` | Maintain a live structured task checklist | No |
| `web_fetch` | Fetch `http://`/`https://` URLs via `curl` with SSRF/redirect checks, 2 MB cap, and HTML-to-text cleanup | Network\* |
| `web_search` | Search the web via Brave (`$BRAVE_API_KEY`), SearXNG (`$SEARXNG_URL`), or DuckDuckGo | Network\* |
| `browser` | Headless Chrome/Chromium/Brave (`snapshot`, `screenshot`, `pdf`), system `open`, or `status` (timeout + workspace output confinement) | Network\* |
| `task_start` | Start a background shell command (`full` profile) with process-group tracking | Yes |
| `task_status` | List background tasks or inspect one task ID (`full` profile) | No |
| `task_logs` | Tail captured stdout/stderr ring-buffer logs for a background task (`full` profile) | No |
| `task_kill` | Terminate a background task process group (`full` profile) | Yes |
| `swarm_run` | Delegate work to parallel or sequential subagent workers sharing a board | No\* |
| `write_file` | Create or overwrite workspace files atomically (auto-creates parent dirs; tracked for `/undo`) | Yes |
| `edit_file` | Atomic unique snippet replacement with line-numbered unified diff (tracked for `/undo`) | Yes |
| `multi_edit` | Atomic multi-hunk replacements on one file (all-or-nothing; tracked for `/undo`) | Yes |
| `bash` | Run shell commands via `/bin/zsh -lc` (process-group kill on `Ctrl+C`/60s timeout, bounded 2 MB pipe capture) | Yes |

\*`run_tests` prompts in `ask` mode and is allowed in `auto`/`yolo`. `web_fetch` and `web_search` are included in the default `coding` profile (while `browser` remains `full`-only) and **always prompt for user confirmation** before executing (safe-denied in non-interactive mode); `browser status` is local and always allowed. Swarm workers with `read_only: false` trigger a pre-spawn permission prompt in `ask` mode.

## Slash Commands

| Command | Action |
| :--- | :--- |
| `/help` | List all slash commands and keyboard shortcuts |
| `/reset` | Clear history and reset the GPU KV cache |
| `/compact` | Compact older tool outputs to free context |
| `/stats` | Show KV utilization, prefix-reuse hit rate, Metal & RSS memory |
| `/context` | Show context token budget breakdown (system, tools, conversation) & auto-compact % |
| `/config [init]` | Show effective layered config or write starter `.velox/config.json` |
| `/init` | Generate a starter `VELOX.md` project instruction file |
| `/export [path]` | Export the current conversation as Markdown |
| `/retry` | Pop and re-run the last user turn |
| `/diff [full]` | Show `git diff --stat` (or full unstaged diff) |
| `/undo [n\|list]` | Revert the last `n` edits or list the session undo stack |
| `/copy` | Copy the last assistant message to the macOS clipboard (`pbcopy`) |
| `/models` / `/model <name>` | List or switch installed `~/.metal-lm/models` |
| `/skills` / `/skill <name>` | List or activate discovered `SKILL.md` skills |
| `/tools` | List built-in agent tools |
| `/todos` | Show active task checklist |
| `/swarm <preset\|goal>` | Run `audit`, `plan`, `review`, `custom`, or a custom 3-worker goal; also `status`, `board`, `on`, `off` |
| `/mode [ask\|auto\|yolo]` | Switch tool permission mode |
| `/plan [on\|off\|approve]` | Toggle read-only Plan Mode (`approve` disables plan mode to execute changes) |
| `/profile [minimal\|coding\|full]` | Switch active tool schema profile (resets KV cache) |
| `/tasks` | Show status of managed background tasks |
| `/temp <float>` | Update sampling temperature |
| `/think [compact\|full\|off]` | Cycle or set `<think>` block display mode |
| `/system <text>` | Override system prompt |
| `/save [name]` / `/sessions` / `/load <name>` | Persist & restore sessions in `~/.velox/sessions/` |
| `/avatar` | Display the `velox` monogram state sheet |
| `/mobile` | Toggle compact narrow-screen mobile layout (Termius) |
| `/quit` / `/exit` | Exit `velox` |

## Architecture

### System Overview

```mermaid
flowchart TD
    User["User Terminal (TTY / raw mode)"] --> Editor["src/editor.rs\nLine editor · Paste · Ctrl+R · Autocomplete · History"]
    Editor --> Main["src/main.rs\nCLI · REPL · Slash commands · Prompt bar"]
    Main --> Agent["src/agent.rs\nReAct loop · Permissions · Undo stack · Compaction"]
    Main --> UI["src/ui.rs + src/markdown.rs + src/art.rs\nSpinner · ThinkDisplay · StreamingMarkdown · Tool cards · SwarmLiveBoard"]

    Agent --> Parser["src/tool_parser.rs\nChat templates · XML & Mistral stream parser"]
    Agent --> Skills["src/skills.rs\nSKILL.md discovery · Project context"]
    Agent --> Tools["src/tools.rs + src/code_nav.rs + src/git_tools.rs\nFile/search/bash · Symbol outline · run_tests · git_*"]
    Agent --> Web["src/web.rs + src/tasks.rs\nweb_fetch/search · browser · Background tasks"]
    Agent --> Swarm["src/swarm.rs\nSwarmSpec · Presets · SwarmBoard"]
    Agent --> Backend["src/backend.rs\nBackend abstraction · Telemetry"]

    Swarm -->|"fork_session()"| Backend
    Swarm --> UI
    Tools --> UI
    Web --> UI
    Parser --> UI

    Backend -->|"native (default)"| FFI["src/ffi.rs\ndlopen libmetal_lm.dylib · Metal GPU · CancelHandle"]
    Backend -->|"--server http://..."| HTTP["OpenAI HTTP/SSE Server\n(e.g. metal-lm serve)"]
```

### Turn Execution & Live Keybinds

```mermaid
sequenceDiagram
    participant U as User
    participant E as editor.rs
    participant A as agent.rs
    participant B as backend.rs
    participant P as tool_parser.rs
    participant T as tools.rs
    participant V as ui.rs / markdown.rs

    U->>E: Type prompt (multi-line / paste / /cmd)
    E->>A: Submit(prompt) + save ~/.velox/history
    A->>V: Start TTFT Spinner
    A->>B: generate(messages, schemas) + LiveKeyGuard
    loop Streamed chunks
        B-->>A: token chunk (polls Ctrl+T / Ctrl+O non-blocking)
        A->>P: feed(chunk)
        P-->>A: Think / Text / ToolCall events
        A->>V: Stop spinner on first event; update ThinkDisplay or StreamingMarkdown
    end
    alt Tool calls emitted
        A->>V: preview_tool_action() + single-key confirm_tool()
        U-->>V: y / n / a / Y / Esc
        A->>T: Snapshot UndoEntry + execute_tool()
        T-->>A: ToolOutcome + elapsed_ms
        A->>V: print_tool_result_ex(compact or expanded)
    end
    A->>V: Print telemetry footer (tok/s · ttft · cache%)
```

### Swarm Orchestration

```mermaid
flowchart LR
    Trigger["/swarm audit|plan|review|custom|goal\nor swarm_run tool call"] --> Spec["SwarmSpec\n(Parallel or Sequential)"]
    Spec --> Fork["Parent Backend\nfork_session(subagent_ctx)"]
    Fork --> W1["Worker 1\n(read-only default)"]
    Fork --> W2["Worker 2\n(read-only default)"]
    Fork --> W3["Worker 3\n(read-only default)"]

    W1 <-->|"board_post / board_read"| Board["SwarmBoard\n(Arc<Mutex<Vec<BoardMessage>>>)"]
    W2 <-->|"board_post / board_read"| Board
    W3 <-->|"board_post / board_read"| Board

    W1 -->|"SwarmEvent mpsc"| Live["SwarmLiveBoard\n(in-place ANSI rows)"]
    W2 -->|"SwarmEvent mpsc"| Live
    W3 -->|"SwarmEvent mpsc"| Live

    Live --> Report["SwarmReport Card\n(board notes + Markdown worker tabs)"]
    Report --> Ctx["Appended to Agent context"]
```

### Repository Layout

```text
src/
├── main.rs         # CLI args, subcommands, REPL, slash commands (/context, /config, /init, /export, /retry, /diff, /undo, /copy, /swarm)
├── config.rs       # Layered ~/.velox/config.json + .velox/config.json loader & allow/deny policies
├── editor.rs       # Raw-mode editor, bracketed paste, @file & slash autocomplete, Ctrl+R/L/T/O, history persistence, LiveKeyGuard
├── agent.rs        # ReAct loop, auto-compaction, loop guard, @file expansion, permissions, undo stack, SIGINT
├── swarm.rs        # Subagent swarm orchestrator, presets (audit/plan/review), shared message board
├── backend.rs      # Native metal-lm C-ABI & OpenAI HTTP/SSE backends
├── ffi.rs          # Dynamic dlopen bindings to libmetal_lm.dylib
├── tool_parser.rs  # Chat template formatters & <think>-safe streaming parser
├── tools.rs        # Built-in tools, ToolProfile filtering, OpenAI JSON schemas, unified diff builder & previews
├── code_nav.rs     # Zero-dep symbol_outline (Rust/Python/JS/TS/Go) & auto-detected run_tests tool
├── git_tools.rs    # Zero-dep read-only git_status, git_diff, git_log tools
├── tasks.rs        # Background process registry (task_start/status/logs/kill) with 64 KB ring buffer
├── web.rs          # Zero-dep web_fetch, web_search (Brave/SearXNG/DDG), headless browser tool
├── skills.rs       # SKILL.md discovery & VELOX.md/STEVE.md/CLAUDE.md/AGENTS.md loader
├── markdown.rs     # Zero-dependency streaming Markdown terminal renderer
├── json.rs         # Zero-dependency RFC 8259 JSON parser & serializer
├── art.rs          # Truecolor Unicode half-block velox monogram & obsidian/titanium/cyan palette
└── ui.rs           # Prompt bar, spinner, ThinkDisplay, tool cards, SwarmLiveBoard, SwarmReport card
assets/
├── velox-avatar.png
├── velox-avatar.svg
└── velox-banner.png
skills/
├── rust-craft/SKILL.md
├── code-review/SKILL.md
└── metal-lm-tuning/SKILL.md
```

### Local State & Persistence

| Path | Purpose |
| :--- | :--- |
| `~/.velox/config.json` / `.velox/config.json` | Layered global & project configuration (`allow_tools`, `deny_tools`, `auto_compact_pct`, defaults) |
| `.velox/rules/*.md` | Optional modular project rules appended to the system prompt |
| `~/.velox/history` | Persistent prompt history (last 500 entries, escaped for multi-line prompts) |
| `~/.velox/sessions/<name>.json` | Saved conversation transcripts (`/save`, `/sessions`, `/load`) |
| `~/.metal-lm/models/` | Local MLX/metal-lm model directories (`velox models`) |

## License

MIT
