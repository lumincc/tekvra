# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A Rust-side Aimachip proxy syncs platform info into the local agent: `aimachip_products` and `aimachip_firmware` read-only tools serve products and firmware metadata from a TTL file cache under the app data dir, fetching server-side with the `x-auth-token` header when the cache is stale. The token comes from the Aimachip webview's `localStorage` (via a desktop `aimachip_sync` command) or, as fallback, the `TEKVRA_AIMACHIP_API_KEY` environment variable; when neither yields a token the tools report a distinct `no_token` error, and token values are never logged. Upstream failures map to structured errors (`auth_required`, `upstream_error`, `network`, `invalid_response`). Results stay local-only; no upload or write-back to the platform.

- The desktop client became a session center (phase 5): one window holds many sessions at once, each with its own thread, workspace, transcript, approval dialogs, queued prompts, review column, and inspector state, while the status bar, composer, and queue panel render the active session. Inbound frames route by their `threadId`, a frame naming an unloaded thread is dropped with one warning, and a server request whose session is gone is declined so the backend's suspended tool call is released. The sidebar lists the open sessions with live turn status, workspace, model, and queue depth, plus the stored threads below them; each session keeps its own composer draft across a switch. Choosing a workspace now starts a session in that folder instead of restarting the backend, so a turn streaming in one folder is untouched by a session opening in another; the respawn moved to the status bar's reconnect action and an explicit "Reload backend here". Closing a session interrupts its turn, releases it through `thread/loaded/unload`, and keeps its history resumable, and closing the last session returns the window to the empty state. The server exposes the loaded-session map through `thread/loaded/read` and `thread/loaded/unload`, and a session's configuration (rules, skills, instructions, commands) comes from its own workspace. See `docs/desktop.md` and `docs/app-server.md`.

- The desktop client gained a review column (phase 4): the status bar's Changes button opens every file the open session's turns mutated, with added/removed line counts and the turn that last changed each path, a side-by-side diff reader (pre-image against current workspace content, unchanged regions collapsed, hunk scrolling without truncation), and a per-turn rewind action that previews the affected paths and the scope before confirming. The listing is reconstructed from the session's snapshot manifests (`thread/snapshot/list`, `thread/snapshot/read`, `thread/revert` — the three new app-server methods) after a completed turn or a `thread/resume`, a files-scope revert refreshes it from the store, a conversation-only revert leaves the workspace files in place, and a refused revert surfaces the backend error without changing anything. The transcript keeps its single-column streaming card and records each reverted boundary. See `docs/desktop.md`.

- Tekvra Desktop, a native client (`crates/tekvra-desktop`): a Tauri window driving the agent through the Codex v2 `app-server` protocol over stdio, with the real backend shipped as a bundled sidecar so the app launches with no environment setup. The window pairs a streamed Markdown transcript (syntax-highlighted code, `dynamicToolCall` todo cards, plan updates, windowed rendering) with a composer, a thread sidebar (list, resume, rename, archive), a queue panel for mid-turn submissions, context/usage/goal/memory/skills inspectors, and a settings surface for accounts, OAuth sign-in, provider API keys, and per-thread model and approval policy. A folder picker with recent workspaces feeds `thread/start { cwd }`, and untrusted projects raise the same trust prompt as the CLI. The release pipeline publishes `tekvra-desktop-v<version>-<target>.{deb,dmg,msi,exe}` installers with `.sha256` sidecars for all six release targets, each building the sidecar from the tagged commit; `TEKVRA_BIN` overrides the backend. See `docs/desktop.md`.
- `cargo tauri build --ci --target <triple> -- --features shell --locked` builds every installer for its host platform after `scripts/desktop_stage_sidecar.sh <triple>` stages the bundled backend; the installed-app smoke (`.github/workflows/desktop.yml`) installs each installer silently and asserts the window, the webview processes, and the sidecar child with no `TEKVRA_BIN` set.
- The scripted `app-server-replay` backend (`REPLAY_ELICIT=1`, `REPLAY_DELAY_DELAY_MS=60`) replays one fixed session over the same protocol for shell demos and checklists, and `tekvra-desktop --bridge` runs the protocol layer headless behind a loopback WebSocket with a per-launch token.

## [0.1.1] - 2026-11-30

Patch release: the Linux archives now run on glibc 2.28 and newer, and the checksum files verify with every `sha256sum`.

### Fixed

- The `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` archives are built inside `manylinux_2_28` containers (glibc 2.28), so `tekvra` starts on RHEL 8, Debian 11, Ubuntu 20.04, and newer. The `v0.1.0` Linux archives were compiled on Ubuntu 24.04 (glibc 2.39) and failed on older distributions with `version 'GLIBC_2.38' not found`; affected users install `v0.1.1` or build from source.
- Every `.sha256` sidecar and the unified `SHA256SUMS.txt` end in LF on every platform. The two Windows entries of the `v0.1.0` manifest carried CRLF (the Windows build wrote them in text mode), so `sha256sum -c SHA256SUMS.txt` reported `No such file or directory` for the Windows archives on coreutils older than 9; `tr -d '\r' < SHA256SUMS.txt | sha256sum -c -` verifies the `v0.1.0` manifest, and both installers were unaffected.

## [0.1.0] - 2026-11-30

First tagged release: a checksum-verified prebuilt `tekvra` binary with a fullscreen TUI, a native tool suite, multi-provider routing, an MCP client for the 2025-era and 2026-07-28 protocol revisions, headless `exec`, and the Codex v2 `app-server` and `acp` protocols.

> [!WARNING]
> **BREAKING:** `tekvra.keymap.set(mode, lhs, command)` now takes the slash command to dispatch as its third argument. A plugin that passes anything else fails to load with a notice naming the plugin and the reason (previously the call was accepted and inert). See the first entry under `### Changed`.

### Added

- Prebuilt, checksum-verified `tekvra` for Linux x64/arm64, macOS Intel/Apple Silicon, and Windows x64/ARM64 as `tekvra-v0.1.0-<target>.tar.gz` or `.zip`, with a per-archive `.sha256` and a unified `SHA256SUMS.txt`; install with `install.sh` or `install.ps1` (`TEKVRA_VERSION`, `TEKVRA_INSTALL_PREFIX`, `TEKVRA_FORCE_TARGET`) or build with `cargo build --release`. Each archive bundles `CHANGELOG.md`, `README.md`, `LICENSE`, `NOTICE.md`, and `THIRD_PARTY_LICENSES/`.
- Fullscreen Alt-Screen TUI: live streaming Markdown, syntax highlighting, inline diff hunks, Raw/Filtered tool-output toggle (`r` with an empty composer, or `Ctrl-O` anywhere), permission and question modals, mouse-wheel transcript scrolling, and status-bar context-window/cache-hit/cost telemetry.
- Fuzzy `/` slash-command and `@file` workspace completion, including `@path#Lstart-Lend` ranges and `@image.{png,jpg,jpeg,webp,gif}` attachments; UTF-8/CJK cursor editing with arrows, `Home`/`End`, `Backspace`/`Delete`, `Ctrl-J` newline, and bracketed paste.
- TUI slash commands: `/help`, `/model` (bare opens the fuzzy picker), `/mode <plan|readonly|build|auto|yolo>`, `/sessions` (`/resume`), `/search`, `/copy` (OSC-52), `/compact`, `/undo`, `/revert`, `/review`, `/mcp login <server>`, `/mcp logout <server>`, `/skill`, `/trust`, `/goal`, `/memory`, `/tasks` (`Ctrl-X`), and `/reload`.
- `/fork <id> [turn]` in the TUI and `tekvra fork <session> [--turn <turn-id|N>] [--prompt …] [--json] [-i …]` on the CLI: fork a session at a chosen turn, with cut rollouts and inherited file snapshots; the `/sessions` fork action keeps forking at the last turn.
- `/queue [text]` and `Ctrl-N` "Up next": submit a draft while a turn runs into an editable, persisted, bounded (32-prompt) per-session queue that drains one prompt per turn boundary; the `/queue` overlay edits, reorders, removes, holds, releases, and sends queued prompts, and queued prompts are held after an interrupt, failure, or spend-cap refusal.
- Read-only TUI inspectors: `/context` (frame composition and estimated tokens), `/usage` (session token/cost ledger plus per-model rollup), and `/permissions` (effective mode, active rules, remembered grants, trust state).
- Custom Markdown commands from `.tekvra/commands/<name>.md` and `~/.config/tekvra/commands/<name>.md`, with `description`/`argument-hint` frontmatter, `$ARGUMENTS` substitution, precedence built-in > plugin > Markdown, and project commands withheld until the folder is trusted.
- `!<command>` shell commands from the TUI composer, run through the normal shell permission ladder and authorization decomposition, streamed into a transcript block, cancellable with `Ctrl-C`, and never inserted into the model frame.
- `tekvra exec` with `--json`, `--output-schema`, `-o`, `--input-format stream-json`, and `--output-format json|stream-json`; `--max-turns`, `--allowed-tools`, and `--disallowed-tools` also apply to `tekvra resume --prompt` and `tekvra fork --prompt`, with subagents inheriting both tool limits.
- Every JSON-emitting headless mode ends with one `{"type":"result", …}` line carrying `text`, `stop_reason` (`completed`, `interrupted`, `max_turns`, `schema_violation`, `error`), `num_turns`, `duration_ms`, `total_cost_usd`, `usage`, and `error`; exit codes are `0` for a completed run, `1` for error/interrupted/max-turns, and `2` for schema violations and usage errors.
- `tekvra auth login [PROVIDER]` with browser loopback PKCE and RFC 8628 `--device-code` polling, automatic refresh-token renewal, and a `0600` `credentials.json` store.
- `tekvra mcp <list|add|remove|test|login|logout>`, `tekvra trust <status|allow|revoke>`, `tekvra completion <bash|zsh|fish|powershell>`, `tekvra usage [--days N] [--by model|day|session] [--json|--csv <path>]`, `tekvra doctor [--json] [--net]`, `tekvra memory`, `tekvra worktree <list|create|remove>`, and `tekvra review [uncommitted|base <branch>|commit <sha>]`.
- Top-level `--worktree [NAME]` session isolation, `--skill <name>`, and `-i/--image` multimodal input on the root command, `exec`, `resume`, and `fork`.
- `tekvra app-server` over `stdio://` and `ws://`: `thread/*`, `turn/*`, `review/start`, `command/exec*`, `model/*`, `config/*`, `account/*`, `mcpServerStatus/list`, `mcp/progress`, `thread/compact/start`, `account/rateLimits/read`, `thread/fork` with `lastTurnId`, `mcpServer/oauth/login`, streaming `item/*` notifications, and server-initiated approval and input requests.
- `tekvra acp` with `session/request_permission` forwarded to the editor, structured `tool_call` lifecycle updates, and file-diff content instead of auto-approval.
- Native tools: model-routed `apply_patch` (GPT-5/o-series/Codex) or `file_edit` + `file_write`, plus `file_read`, `file_glob`, `file_grep`, `file_index`, PTY `exec_command` + `write_stdin`, `tool_output`, `webfetch`, `web_search`, `batch`, `view_image`, `plan`, `question`, `task`, `memory_save`, `todo_write`, and `skill`.
- Language-server tools `lsp_diagnostics`, `lsp_request` (`hover`, `definition`, `declaration`, `typeDefinition`, `implementation`, `references`, `documentSymbol`, `workspaceSymbol`, `completion`, `resolveCompletion`, `codeAction`, `callHierarchy`), and `lsp_apply` (`codeAction`, `rename`, `format`) that writes server-computed edits through the normal snapshot, diff, and permission path.
- Isolated Python `code` sandbox with the MCP gateway: `mcp_list()`, `mcp_servers()`, `mcp_call()`, `mcp_resources()`, `mcp_prompts()`, `mcp_read()`, and `mcp_get_prompt()`.
- Session todo list through `todo_write`: a replace-all list with `pending`/`in_progress`/`completed` states, persisted as rollout tool cards so resume, fork, and `/undo` restore it, a bounded turn-end reminder for open items, and a TUI todo card plus `⦿ <activeForm>` status segment.
- A model-callable `skill` tool that loads a discovered skill body into the frame by name, with an unknown-name error listing available skills, a 64 KiB cap, and an "already loaded" refusal.
- Evidence-gated `/goal`, automatic session titles, hard spend caps through `agent.spend_limit_usd` and `agent.spend_limit_window`, and model fallback chains through `models.fallback`.
- Depth-bounded subagents through the `task` tool (`agent.subagent_max_depth`), optional Git worktree isolation with explicit merge-back, and `merge: "auto"` when `agent.allow_task_auto_merge = true`.
- MCP servers over `stdio` and Streamable HTTP under `[mcp_servers.<name>]`, with `Mcp-Session-Id` affinity, OAuth 2.1 login (`tekvra mcp login`, `/mcp login`, `mcpServer/oauth/login`), RFC 9728/8414/7591/8707 discovery and registration, PKCE loopback login, a `0600` token store bound to server URI and issuer, opt-in sampling and elicitation routing, resource and prompt catalogs, progress notifications, and `tools/list_changed` refresh.
- MCP 2025-era negotiation: request `2025-11-25` and accept `2024-11-05`, `2025-03-26`, `2025-06-18`, or `2025-11-25` per server, send `MCP-Protocol-Version` on every later HTTP call, advertise only the server-to-client capabilities the host actually serves, map form-mode elicitation to interactive questions, and pass structured tool results through to `code`.
- MCP 2026-07-28 compatibility: one `server/discover` probe selects the era without a handshake, requests carry `_meta` plus `Mcp-Method`/`Mcp-Name`, `tools/call`, `resources/read`, and `prompts/get` perform multi-round-trip `input_required` exchanges, list changes arrive through `subscriptions/listen`, retired methods are handled without breaking the connection, and OAuth validates RFC 9207 `iss` and resolves Client ID Metadata Documents.
- Provider support for OpenAI Responses, OpenAI Chat Completions, Anthropic Messages, and Gemini, with built-in routing for `openai`, `anthropic`, `gemini`, `github-copilot`, `xai`, `deepseek`, `mistral`, `zai`, `openrouter`, `ollama`, and `llamacpp`, role bindings, account pools, incremental SSE streaming, a token/cost usage ledger, and `Retry-After`-aware backoff for transient HTTP errors.
- Multimodal image input (`MessagePart::Image`) across every provider, with `view_image` returning a real image attachment to vision-capable models and bounded metadata text otherwise.
- Permission modes `plan`, `readonly`, `build`, `auto`, and `yolo`; `permissions.toml` `deny` rules that no mode bypasses; `Once`/`Conversation`/`Project`/`Global` scopes; Bash AST and native PowerShell statement decomposition; SSRF-safe `webfetch`; and canonical folder trust.
- Opt-in Luau plugins (`experimental.lua_plugins`): plugin tools, slash commands, lifecycle hooks (`pre_tool_use` can deny a call), keymaps, `tekvra.net.get`, and per-plugin load isolation with `/reload`.
- Opt-in OTLP/HTTP JSON export under `[telemetry.otlp]` (`endpoint`, `interval_secs`, `headers`, `auth_token_env_var`, `timeout_secs`, `traces`, `traces_endpoint`): cumulative `tekvra.llm.tokens`, `tekvra.llm.cost`, and `tekvra.llm.turns` metrics plus per-turn and per-tool-call trace spans attributed by repository slug and session.
- Agent behaviour switches `agent.tool_json_repair` (default `true`), `agent.stale_read_check` (default `true`), and `agent.resume_interrupted` (default `false`).
- `[lsp.<id>]` and `[lsp_servers.<id>]` language-server tables in global and trusted project configuration, and per-server MCP `http_header_timeout_sec` / `http_idle_timeout_sec` overrides.

### Changed

- **BREAKING** — `tekvra.keymap.set(mode, lhs, command)`: the third argument is now the slash command to dispatch, `mode` must be `n`, `i`, or `*`, and `lhs` must be a single `Ctrl`/`Alt` chord or `F1`–`F12` outside the reserved `Ctrl-C`, `Ctrl-X`, and `Ctrl-J`; a registration that breaks any rule fails that plugin's load with a notice naming the plugin and the reason, where the call was previously accepted and inert.
- `Ctrl-O` is an alias of the `r` Raw/Filtered tool-output toggle and is reserved for the TUI, so a plugin binding `<C-o>` is rejected at load.
- `--enable <flag>` now turns on any `[experimental]` flag (`lua_plugins`, `mcp_sampling`) and fails startup on an unknown name instead of silently ignoring it.
- `tekvra auth login <provider>` accepts the provider positionally while keeping `--provider`; `--mode` help and error text now list `readonly`.
- `/help` and `/` completion render from one built-in roster, so `/help` lists every built-in (including `/undo`, `/compact`, `/skill`, `/trust`, `/copy`, `/memory`) and completion offers `/memory`.
- app-server `account/login/start` performs the real OpenAI loopback PKCE login and reports `account/login/completed`; `account/read` reports only known facts (no invented email or plan type); `account/logout` surfaces store failures as JSON-RPC errors.
- app-server `config/value/write` and `config/batchWrite` persist every TOML value type, honor `mergeStrategy`, validate before writing, write atomically with preserved permissions, and report failures instead of `ok`; live application stays limited to `model`.
- ACP `session/set_mode` rejects an unknown `modeId`, malformed params, or an unknown session with `-32602` instead of silently selecting `Build`.
- `tekvra usage --by day` groups by the local calendar day.
- `batch` accepts exactly `file_read`, `file_glob`, `file_grep`, `file_index`, `tool_output`, and `web_search`; `view_image` and `lsp_diagnostics` are not batch-eligible.
- The `code` sandbox now advertises `mcp_servers()` in its static tool description, and server `instructions` (capped at 4096 characters) plus the negotiated protocol version are visible from `code`, `/mcp`, and `tekvra mcp test`.
- Headless runs: a capped run ends with `stop_reason: "max_turns"` and exit `1`; consumers that deserialize every stream line as a session event must skip the trailing `result` record.

### Fixed

- `tekvra fork` and `thread/fork` now write a correct child rollout header with `forked_from_turn_id`, preserve `lastTurnId`, and give forks of untitled parents a fork-marked title.
- `tekvra exec` no longer hangs when a spend cap refuses a turn: the run ends with `stop_reason: "error"` and exit `1`, and the `result` line is now emitted in `stream-json` mode instead of being unreachable.
- Windows PTY programs that probe the cursor position through ConPTY now receive the DSR reply instead of stalling the interactive session.
- Windows `lsp_request` resolves locations returned as `file:///C:/…` URIs instead of dropping them.
- An LSP server that exits before acknowledging `initialize` is reported as the bounded "initialize failed or timed out" startup error instead of a broken-pipe failure.
- MCP startup reports now surface failed `resources/list` and `prompts/list` calls instead of showing empty catalogs.
- MCP notifications are never answered with `-32601`, and batched response frames from older servers are routed per element on stdio, HTTP JSON, and SSE.
- `mcp_read` renders multi-content reads under one total budget with omitted contents counted, and summarizes binary contents by decoded size instead of returning truncated base64.
- OTLP metrics use the corrected export envelope; only session-bearing hosts (`exec`, `review`, the TUI, `resume`, `fork`) export, and `exec` exports at startup so short runs are counted.
- Project-scope skills are withheld until the folder is trusted (with an `untrusted_project_skills_withheld` notice), so `/skill`, `--skill`, the skill roster, `skills/list`, and the `skill` tool all see one consented roster.
- Documentation now matches behavior for `[lsp.<id>]`, `tekvra auth login`, `Ctrl-O`, `batch`, `usage --by day`, `/mode readonly`, `--enable`, and the app-server account/config semantics, including the wording fixes in `docs/tools-and-permissions.md`.

### Security

- Updated the bundled SQLite dependency to clear RUSTSEC-2026-0459.
- `tekvra.net.get` performs a real SSRF-safe fetch, enforces the plugin's `net` grant on the requested host and on every redirect hop, caps bodies at 64 KiB and the call at 15 seconds, and surfaces denials as Luau runtime errors without crashing the host.

[Unreleased]: https://github.com/lumincc/tekvra/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/lumincc/tekvra/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/lumincc/tekvra/releases/tag/v0.1.0
