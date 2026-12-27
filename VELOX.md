# VELOX.md

Project instructions for `velox`:

- `velox` is a sleek, zero-dependency Rust (edition 2024) coding agent harness powered by `metal-lm`.
- Native inference loads `libmetal_lm.dylib` dynamically via `dlopen` in `src/ffi.rs`.
- Optional HTTP/SSE mode (`--server http://127.0.0.1:8080`) lives in `src/backend.rs`.
- Subagent swarm orchestration, presets (`audit`/`plan`/`review`), and shared message board live in `src/swarm.rs`.
- Layered config (`~/.velox/config.json` < `.velox/config.json` < CLI flags) lives in `src/config.rs`; modular rules live in `.velox/rules/*.md`.
- Raw-mode line editing, persistent history (`~/.velox/history`), bracketed paste, `@file` autocomplete, `Ctrl+R`/`Ctrl+L`/`Ctrl+T`/`Ctrl+O`, and `LiveKeyGuard` live in `src/editor.rs`.
- Agent loop, auto-compaction, loop guard, `@file` expansion, and multi-step `/undo` live in `src/agent.rs`.
- Zero-dependency streaming Markdown rendering lives in `src/markdown.rs`.
- Terminal monogram art, obsidian/titanium/cyan palette, spinner, `ThinkDisplay`, tool cards, `SwarmLiveBoard`, and `SwarmReport` card rendering live in `src/art.rs` and `src/ui.rs`.
- Built-in file/search/shell tools (`src/tools.rs`) enforce workspace confinement, atomic writes, bounded subprocess pipe capture, and process-group timeouts/cancellation.
- Zero-dependency web (`web_fetch`, `web_search` via Brave/SearXNG/DuckDuckGo) and headless Chromium `browser` tools (`src/web.rs`) enforce per-hop SSRF/redirect validation and response/timeout caps.
- Read-only git tools (`git_status`, `git_diff`, `git_log`) live in `src/git_tools.rs`.
- Code navigation (`symbol_outline`) and auto-detected test runner (`run_tests`) live in `src/code_nav.rs`.
- Background process registry (`task_start`, `task_status`, `task_logs`, `task_kill`) lives in `src/tasks.rs`.
- Tool schema profiles (`--profile minimal|coding|full`, `/profile`) and read-only Plan Mode (`--plan`, `/plan [on|off|approve]`, `/tasks`, `ask_user`) keep local KV budgets tight and edits safe. Default `coding` includes `web_search` and `web_fetch` (always prompting for confirmation before running); `browser` and `task_*` are `full`-only.
- Keep changes minimal and zero-dependency; run `cargo test` and `cargo build --release` after making edits.
