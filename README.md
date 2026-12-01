# Tekvra

**Tekvra** is a pure-Rust, Codex-compatible coding agent CLI, fullscreen Alt-Screen TUI, and protocol server (`app-server` JSON-RPC 2.0 + `acp` Agent Client Protocol) licensed under **Apache-2.0**.

Built on a unified `tokio` + `reqwest` (`rustls` + `aws-lc-rs`) async foundation with `#![forbid(unsafe_code)]` across every workspace crate, Tekvra combines Maki's ergonomic terminal workflow and RTK-style tool output compression with Caudra's declarative TOML configuration, zero-Lua-by-default native tool suite, consent-driven permission boundaries, and Codex-grade multi-turn execution.

---

## Key Capabilities

- **Zero-Lua-by-Default Native Tool Suite (`tekvra-tools`)**:
  - Model-family-aligned editing: GPT-5+, o-series, and Codex models receive `apply_patch` (`*** Begin Patch` ... `*** End Patch`); Claude/Gemini/other models receive `file_edit` + `file_write` with deterministic per-path locks and automatic pre-mutation file snapshots (`tekvra-storage`).
  - Fast workspace discovery (`file_read`, `file_glob`, `file_grep`) that automatically skips `.git` and sensitive secret files (`.env*`, `*.pem`, `*.key`, `id_rsa`, `id_ed25519`), plus `tree-sitter` structural symbol outlines (`file_index` for Rust, Python, Go, JS, TS/TSX, Bash).
  - Persistent interactive PTY sessions (`exec_command` + `write_stdin`) via `portable-pty` with sanitized environments and background completion notifications.
  - RTK-derived terminal `\r` decoding, ANSI stripping, and build/test output compression—with raw logs persisted on disk and searchable via `tool_output`.
  - Isolated Monty Python `code` interpreter (`monty`) paired with a **prompt-cache-stable MCP gateway** (`ConfiguredMcpGateway` over child-process `stdio` JSON-RPC 2.0 and streamed HTTP JSON-RPC 2.0/SSE `POST` with `Mcp-Session-Id` affinity) exposed via `mcp_list()`, `mcp_servers()`, and `await mcp_call(...)` without mutating top-level LLM tool schemas; each connection probes `server/discover` once: a 2026-07-28 server is driven without a handshake (`_meta` per request, `Mcp-Method`/`Mcp-Name`, multi round-trip `input_required` calls, `subscriptions/listen`), while older servers negotiate `2025-11-25` falling back to `2025-06-18`, `2025-03-26`, or `2024-11-05` per server; both eras advertise only the server→client capabilities the host serves, and server-initiated `sampling/createMessage` (opt-in), `elicitation/create`, and `tools/list_changed` refreshes are routed, never dropped.
- **Consent-Driven Safety Without Kernel Sandboxes (`tekvra-tools::permissions`)**:
  - `tree-sitter-bash` AST decomposition evaluates every subcommand across `&&`, `||`, `;`, `|`, subshells, `$()`, and redirections independently (`Once`-only fallback on dynamic `eval` / `bash -c "$VAR"`); native Windows PowerShell invocations (`pwsh` / `powershell -Command`) get the same per-statement treatment via a hand-written lexical decomposer (`tekvra_tools::powershell_syntax`) with case-insensitive read-only allowlisting (`Get-ChildItem`, `Select-String`, `git status`, …) and destructive script-block detection.
  - Explicit modes (`Plan`, `ReadOnly`, `Build`, `Auto`, `Yolo`) where `deny` rules in `permissions.toml` are **never** bypassed—even in `Yolo` mode or untrusted repositories.
  - Canonical folder trust boundary withholding `.tekvra/tekvra.toml`, `.tekvra/providers.toml`, `.env`, `.tekvra/init.lua`, and project `allow`/`ask` rules until trusted.
  - SSRF-safe `webfetch` blocking loopback, link-local/cloud metadata (`169.254.169.254`), and RFC1918/ULA addresses across DNS resolution and every redirect hop.
  - `web_search` (defensive HTML endpoint parsing, host-collapsed, capped) and `lsp_diagnostics` / `lsp_request` / `lsp_apply` (language servers over framed stdio JSON-RPC: bounded diagnostic windows, hover, definitions, references, document and workspace symbols, completions with lazy resolution, call hierarchy, code actions; server-computed format / rename / code-action edits applied through the write path).
- **Multi-Provider LLM Routing & End-to-End OAuth (`tekvra-providers`)**:
  - Stateless OpenAI `/v1/responses` (`store: false`, `include: ["reasoning.encrypted_content"]`, `prompt_cache_key`, `session-id`, `prompt_cache_breakpoint`), OpenAI Chat Completions, Anthropic `/v1/messages` (`cache_control: {"type": "ephemeral"}`), and Google Gemini `streamGenerateContent`.
  - Built-in routing across `openai`, `anthropic`, `gemini`, `github-copilot`, `xai`, `deepseek`, `mistral`, `zai`, `openrouter`, `ollama`, and `llamacpp`, with role bindings (`main`, `plan`, `subagent`, `compact`, `review`, `goal`, `title`, `fast`) and multi-account quota failover (`AccountPool`).
  - End-to-end `tekvra auth login` supporting browser loopback PKCE callback exchange, headless RFC 8628 `--device-code` polling (`authorization_pending` / `slow_down`), and automatic `refresh_token` renewal (`0600` `credentials.json`).
- **Session Durability, Context Compaction, Subagents & Code Review (`tekvra-core`, `tekvra-storage`)**:
  - Append-only JSONL rollouts (`<state_dir>/rollouts/<session_id>.jsonl`, flat; `state_dir` defaults to `~/.local/share/tekvra`) + SQLite WAL metadata index (`state.db`), supporting `resume`, `fork`, and reversible `/undo` across file mutations.
  - Reverse token-budget compaction preserving recent turns and active `plan` state while summarizing older history, plus pruned large tool outputs recoverable via `tool_output`.
  - Session todo list (`todo_write`): a replace-all list with `pending`/`in_progress`/`completed` states, persisted as rollout tool cards so `resume`, forks, and `/undo` restore it, a bounded turn-end reminder for open items, and a TUI todo card plus `⦿` status segment.
  - Depth-bounded (`agent.subagent_max_depth`, default `1`) subagent orchestration via the `task` tool and `SubagentManager` (`spawn`/`steer`/`list`, foreground or background, optional worktree isolation with explicit merge-back) and dedicated read-only `/review` (`tekvra review`).
- **Ops Resilience & Observability**:
  - Hard spend ceiling (`agent.spend_limit_usd`, `session`/`day` windows) refusing the next turn with `TurnRefused` + `remainingBudget` surfaces, configurable model fallback chains (`models.fallback`, depth-capped, steering-note announced on hard provider failures), and a per-project `MEMORY.md` (`memory_save` tool, `/memory`, `tekvra memory`) injected prompt-cache-stably.
  - Stateless CLI observability: `tekvra usage` (table/JSON/CSV spend ledger views), `tekvra memory`, and `tekvra doctor` (`--json`, `--net`) diagnosing config, trust, providers, MCP PATH resolution, `state.db` integrity, and tool presence; opt-in OTLP/HTTP JSON export via global `[telemetry.otlp]` (`tekvra.llm.tokens|cost|turns` cumulative totals plus per-turn / per-tool-call trace spans attributed by repository slug, no SDK); hermetic golden-task eval + perf-smoke gate via `cargo test -p tekvra-eval`.
- **Fullscreen Alt-Screen TUI, Headless `exec`, Codex v2 `app-server` & `acp`**:
  - `ratatui` + `crossterm` Alt-Screen TUI (`tekvra-tui`) with live streaming Markdown, `syntect` syntax highlighting, inline diff hunks, Raw/Filtered tool output toggle (`r` with an empty composer, or `Ctrl-O` anywhere), interactive permission approval modal, UTF-8/CJK cursor-aware composer, `Enter` (Guide), `Alt-Enter` (Replace), and `Ctrl-N` (Up next: an editable, persisted queue that runs one prompt per turn boundary) mid-turn submission, read-only inspectors (`/context`, `/usage`, `/permissions`), slash commands (`/help`, `/model`, `/mode`, `/mcp`, `/review`, `/undo`, `/compact`, `/queue [text]`), Markdown commands from `.tekvra/commands/*.md` and `~/.config/tekvra/commands/*.md`, shell commands typed as `!command` (through the normal shell permission ladder), and opt-in Luau (`mlua` 0.12) custom commands (`experimental.lua_plugins = true`).
  - Non-interactive `tekvra exec` (`text`, `--json` JSONL events, `--output-schema`, `-o`).
  - Codex v2 bidirectional `tekvra app-server` (`stdio://` JSONL and `ws://IP:PORT` with loopback/bearer-token enforcement and bounded outbound backpressure) plus `tekvra acp`.
  - Desktop client (`crates/tekvra-desktop`, opt-in `shell` feature): a native Tauri window (WebKitGTK / WebView2 / WKWebView) that drives the agent only through `app-server` and ships the backend as a sidecar; the crate is a workspace member with no webview runtime by default, and its installers are built by the dedicated `desktop.yml` workflow (see [desktop.md](docs/desktop.md)).

---

## Workspace Architecture

| Crate | Responsibility |
| --- | --- |
| `crates/tekvra-protocol` | Canonical message, tool, rollout, permission, and Codex v2 JSON-RPC wire types |
| `crates/tekvra-config` | Versioned TOML loader, automatic v1->v2 backup & migration, folder trust, `AGENTS.md` & `SKILL.md` discovery |
| `crates/tekvra-storage` | Append-only JSONL rollout writer/reader, SQLite WAL state index, raw tool logs, atomic file snapshots |
| `crates/tekvra-providers` | OpenAI Responses/Chat, Anthropic, Gemini streaming adapters, PKCE/device-code OAuth + refresh, `AccountPool` |
| `crates/tekvra-tools` | Native file/patch/search/`tree-sitter` index tools, `tree-sitter-bash` permission & SSRF engine, `portable-pty`, RTK filter, Monty `code`, stdio/HTTP MCP client |
| `crates/tekvra-core` | Turn loop, mid-turn `Guide`/`Replace` plus an editable, persisted 32-prompt `Next` queue (held after interruption/failure), reverse compaction, `/undo`, depth-bounded subagents, read-only code review |
| `crates/tekvra-lua` | Strictly opt-in Luau 0.12 (`mlua`) sandboxed plugin host with memory & instruction quotas (`--no-plugins` bypass) |
| `crates/tekvra-tui` | Fullscreen Alt-Screen `ratatui` interface, composer cursor editing, permission modal, slash commands |
| `crates/tekvra-app-server` | Codex v2 JSON-RPC 2.0 server (`stdio://` & `ws://`) with bearer-token auth and backpressure |
| `crates/tekvra-acp` | Agent Client Protocol (`acp`) stdio bridge |
| `crates/tekvra-cli` | Unified `tekvra` binary (`exec`, `resume`, `fork`, `review`, `auth`, `mcp`, `app-server`, `acp`, `completion`) |

---

## Quick Start

### Install a prebuilt release

Every `v*` tag publishes checksum-verified archives for six platforms under `https://github.com/lumincc/tekvra/releases/download/<tag>/`. Replace `v0.1.1` in the names below with the tag you want:

| Platform | Archive |
| --- | --- |
| Linux x64 | `tekvra-v0.1.1-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `tekvra-v0.1.1-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Intel | `tekvra-v0.1.1-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon | `tekvra-v0.1.1-aarch64-apple-darwin.tar.gz` |
| Windows x64 | `tekvra-v0.1.1-x86_64-pc-windows-msvc.zip` |
| Windows ARM64 | `tekvra-v0.1.1-aarch64-pc-windows-msvc.zip` |

The Linux archives are built against glibc 2.28, so they run on RHEL 8, Debian 11, Ubuntu 20.04, and newer. (The `v0.1.0` Linux archives needed glibc 2.38.)

Each archive has a `<archive>.sha256` sidecar, and every release also carries one unified `SHA256SUMS.txt`. An archive unpacks to `tekvra-<tag>-<target>/` containing the `tekvra` binary (`tekvra.exe` on Windows), `README.md`, `CHANGELOG.md`, `LICENSE`, `NOTICE.md`, `THIRD_PARTY_LICENSES/`, and `docs/`.

**Install with the installer scripts.** They are fetched from the repository at the tag (not shipped as release assets); `install.sh` and `install.ps1` verify the archive digest against `SHA256SUMS.txt` before placing any binary:

```bash
# Linux / macOS (installs to ~/.local/bin/tekvra)
curl -fsSL https://raw.githubusercontent.com/lumincc/tekvra/v0.1.1/install.sh | bash
```

```powershell
# Windows (installs to %LOCALAPPDATA%\Programs\tekvra\bin)
Invoke-WebRequest https://raw.githubusercontent.com/lumincc/tekvra/v0.1.1/install.ps1 -OutFile install.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
```

Both scripts accept `TEKVRA_VERSION` (default `v0.1.1`), `TEKVRA_INSTALL_PREFIX` (the binary lands in `PREFIX/bin`), and — on Windows — `TEKVRA_FORCE_TARGET` (override the detected Rust target triple). For another release, fetch the scripts at that tag and set `TEKVRA_VERSION`, e.g. `TEKVRA_VERSION=v0.2.0 bash install.sh`.

**Or download and verify by hand.** Pick the archive and triple for your platform from the table, then:

```bash
tag=v0.1.1
target=x86_64-unknown-linux-gnu   # or another triple from the table
archive=tekvra-$tag-$target.tar.gz
base=https://github.com/lumincc/tekvra/releases/download/$tag
curl -fsSLO "$base/$archive" "$base/SHA256SUMS.txt"
grep " $archive\$" SHA256SUMS.txt | sha256sum -c -   # macOS: shasum -a 256 -c -
tar -xzf "$archive"
mkdir -p ~/.local/bin && install -m 0755 "tekvra-$tag-$target/tekvra" ~/.local/bin/tekvra
```

On Windows, download the `.zip` and `SHA256SUMS.txt`, compare with `Get-FileHash -Algorithm SHA256`, and extract with `Expand-Archive`.

### Build from Source

```bash
cargo build --release
./target/release/tekvra --version
```

### Interactive TUI & Session Lifecycle

```bash
# Launch fullscreen Alt-Screen TUI in the current repository
tekvra

# Launch with a specific model and permission mode
tekvra -m anthropic/claude-sonnet-4-5 --mode plan "Analyze the workspace architecture"

# Resume the most recent session or fork from an existing session ID
tekvra resume --last
tekvra fork <SESSION_UUID> [--turn <TURN_ID|N>] [--prompt …] [--json]
```

`--turn` forks the conversation through that turn (id or 1-based number) without touching the parent; omitted, the whole session is copied. `--json` without `--prompt` prints one `{"type":"fork", …}` line and exits instead of opening the TUI.

### Headless Automation, Code Review & Protocol Servers

```bash
# Headless execution with structured JSONL event output
tekvra exec --json -o summary.txt "Summarize recent changes"

# Bound the run and restrict what it may call
tekvra exec --max-turns 5 --json "Try fixing the failing tests"
tekvra exec --allowed-tools read_file,grep,exec_command --json "Inspect the build"
tekvra exec --disallowed-tools exec_command,batch --json "Review only"

# Dedicated read-only code review against uncommitted changes or a base branch
tekvra review
tekvra review --base main

# Authenticate via OAuth PKCE loopback or headless RFC 8628 device code
tekvra auth login openai
tekvra auth login openai --device-code
tekvra auth status

# Manage MCP servers, workspace trust, and shell completions without a session
tekvra mcp list
tekvra mcp add filesystem --command npx -- -y @modelcontextprotocol/server-filesystem .
tekvra mcp add remote_docs --url https://mcp.example.com/rpc --bearer-env DOCS_MCP_TOKEN
tekvra mcp remove filesystem
tekvra mcp test remote_docs
tekvra mcp login remote_docs                     # OAuth (PKCE) for servers that answer 401; --no-browser prints the URL only
tekvra mcp logout remote_docs
tekvra trust status && tekvra trust allow && tekvra trust revoke
tekvra completion bash | source /dev/stdin   # zsh | fish | powershell also supported

# Isolated Git worktrees (`tekvra/<name>` branches under <state_dir>/worktrees/)
tekvra worktree list
tekvra worktree create feat-refactor
tekvra worktree remove feat-refactor
tekvra --worktree feat-refactor exec "refactor the parser"

# Behaviour switches: repair malformed tool-call JSON, guard stale reads, continue interrupted resumes
[agent] tool_json_repair = true | stale_read_check = true | resume_interrupted = false

# Multimodal prompts: attach images (repeatable) and inject SKILL.md instructions
tekvra exec -i screenshot.png -i diagram.jpg "Find the misaligned button"
tekvra exec --skill review-api "Audit the HTTP handlers"

# Every --json run ends with one {"type":"result",…} line: stop reason, turns, duration, cost
tekvra exec --json "Explain this repo" | tail -1

# Start Codex v2 app-server (stdio or authenticated WebSocket) or ACP bridge
tekvra app-server --listen stdio://
tekvra app-server --listen ws://127.0.0.1:8765
tekvra acp
```

### TUI Keyboard Shortcuts & Slash Commands

- **Composer & Autocomplete**: Type `/` for fuzzy slash-command completion, `@` for non-sensitive workspace file completion, or a `/skill <prefix>` argument for fuzzy SKILL.md completion (`Up`/`Down` navigate, `Tab`/`Enter` accept, `Esc` dismiss); `Enter` submit (`Guide` while streaming), `Alt-Enter` steer (`Replace`) while streaming (or insert newline when idle), `Ctrl-N` queue the draft as the next turn (`/queue` overlay lists, edits, reorders, removes, holds, releases, or sends queued prompts), `Ctrl-J` insert newline, `Left`/`Right`/`Home`/`End`/`Backspace`/`Delete` UTF-8 cursor editing, `Shift-Tab` cycle permission mode, `r` toggle Filtered/Raw tool output, mouse wheel scrolls the transcript, `Ctrl-C` interrupt active turn (or exit when idle).
- **Built-In Slash Commands**: `/help`, `/context` (frame composition), `/usage` (session ledger and per-model rollup), `/permissions` (effective mode, rules, grants, trust), `/model [<provider/model>]` (bare `/model` opens the fuzzy model picker modal), `/mode <plan|readonly|build|auto|yolo>`, `/sessions` (`/resume [id]`), `/fork <id>`, `/mcp [status|login <server>|logout <server>]` (`/mcp login` signs in to an OAuth server from inside the session and connects it live), `/review [uncommitted|base <branch>|commit <sha>]`, `/tasks` (`Ctrl-X`), `/search <query>`, `/revert <turn_id>`, `/undo` (revert the latest turn), `/compact` (manual context compaction with a token-delta banner), `/skill <name> [prompt]` (the model can also load skills itself with the `skill` tool), `/trust <status|allow|revoke>`, `/copy [code|all]` (OSC-52 clipboard export), `/goal <cond|clear>`, `/memory` (print the project memory path and content), `/reload` (hot-reload Luau plugins and rediscover skills), `/quit`.
- **Plugin Keys**: Opt-in Luau plugins may bind `Ctrl`/`Alt` chords or `F1`–`F12` to slash commands with `tekvra.keymap.set(mode, lhs, command)` (see [plugins.md](docs/plugins.md#keymaps)); the chord dispatches without touching the composer draft and `/help` lists active bindings under `Plugin keys:`.
- **Shell from the Composer**: `!command` runs through the same decomposition and permission ladder as the model's `exec_command` (Plan/ReadOnly refuse, Build may prompt, deny rules always win), streams bounded output into a transcript block, is cancellable with `Ctrl-C`, and never enters the model frame.
- **Prompt Attachments**: `@path/to/file` inlines a bounded file block, `@path#L10-L25` limits the range, sensitive credential paths are withheld with a warning, and `@@` escapes a literal `@`.

---

## Documentation

- [Configuration & Folder Trust Guide](docs/configuration.md)
- [Providers, OAuth & Role Routing](docs/providers.md)
- [Native Tools, PTY, MCP & Permission Model](docs/tools-and-permissions.md)
- [Usage, Cost & Health (`tekvra usage` / `doctor` / `memory`)](docs/usage-and-cost.md)
- [Codex v2 `app-server` & `acp` Protocol Guide](docs/app-server.md)
- [Opt-In Sandboxed Luau Plugins](docs/plugins.md)
- [CI/CD & Multi-Platform Release Pipeline](docs/ci-cd.md)
- [Changelog](CHANGELOG.md)

---

## Verification & Quality Gates

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --offline check licenses bans sources
python3 scripts/ci_verify_packaging.py --check-workflows
# Eval gate: hermetic golden-task evals + perf smokes (also runs under `cargo test --workspace`).
cargo test --locked -p tekvra-eval

# Real-implementation contract suites (the tools are optional locally; missing ones skip explicitly).
python3 scripts/contract_tests.py --check      # list rust-analyzer / node / npx / otelcol-contrib
python3 scripts/contract_tests.py --only lsp   # one suite, filtered by name substring
python3 scripts/contract_tests.py --all        # every suite, as the CI `contract` job runs them
```

One command runs the gates that can run locally, in CI order: `python3 scripts/ci_gate.py local` (add `--fast` to skip the workspace tests).

`#[cfg(windows)]` code cannot be compiled locally, so when a change touches `cfg(windows)` / `cfg(not(windows))` / `target_os = "windows"` lines, gate the push on a probe: `python3 scripts/ci_gate.py probe --push-main` pushes `HEAD` to `ci/probe/<branch>`, waits for the full `CI` gate including Windows, prints failed jobs, steps, and tests, and pushes `main` only after a green run; `python3 scripts/ci_gate.py watch --sha <sha>` waits for the run of an already-pushed commit. A nightly flake watch runs the tests five times per OS and summarizes intermittent failures. See [CI/CD & Multi-Platform Release Pipeline](docs/ci-cd.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE) (`Apache-2.0`).
