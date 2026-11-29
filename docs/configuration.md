# Tekvra Configuration Guide

Tekvra uses declarative, versioned TOML configuration files and starts **zero Lua virtual machines** by default.

## Configuration Hierarchy

Settings merge from lowest to highest precedence:

1. Built-in defaults (`model = "openai/gpt-5.4-codex"`, `default_mode = "build"`, `experimental.lua_plugins = false`)
2. Global user files under `~/.config/tekvra/` (or `~/.config/tekvra-<TEKVRA_NAMESPACE>/`):
   - `tekvra.toml`
   - `permissions.toml`
   - `providers.toml`
3. Trusted project files under `<repo>/.tekvra/` (gated by canonical folder trust, except `deny` rules in `.tekvra/permissions.toml`, which apply immediately even when untrusted)
4. Selected CLI `--profile <name>`
5. Process-local CLI `-c key=value` dotted overrides and `--enable` / `--no-plugins` flags

## Automatic Schema Migration

Global TOML files carry `version = 2`. When Tekvra encounters an older supported global version (such as `version = 1`), it writes a verbatim backup under `~/.local/share/tekvra/backups/` and atomically upgrades the global config file before parsing.

## Folder Trust Boundary

Opening an untrusted repository withholds `.tekvra/tekvra.toml` (including project MCP servers), `.tekvra/providers.toml`, `.env` variables, `.tekvra/init.lua`, and project `allow`/`ask` permission rules until the user explicitly grants trust for that canonical directory. Project `deny` rules in `.tekvra/permissions.toml` are enforced immediately.

Trust state lives in `~/.local/share/tekvra/trusted_folders.toml` and is managed with the `tekvra trust` subcommand (no session, plugin, or MCP startup):

```bash
tekvra trust status   # print whether the workspace root is trusted
tekvra trust allow    # grant trust for the canonical workspace root
tekvra trust revoke   # revoke trust for the canonical workspace root
```

Inside the TUI, `/trust <status|allow|revoke>` dispatches the same operations against the same store.

## Global-Only Experimental Flags

`[experimental]` flags—including `experimental.lua_plugins = true`—are honored **only** from global `~/.config/tekvra/tekvra.toml` (or CLI `--enable`), never from a project `.tekvra/tekvra.toml`. `--enable <flag>` turns on any `[experimental]` key for that process (`lua_plugins`, `mcp_sampling`); an unknown name fails startup with ``unknown experimental feature `<name>` (known: `lua_plugins`, `mcp_sampling`)``.

## Instruction and Skill Discovery

- `AGENTS.md` and `AGENTS.override.md` are discovered from `~/.config/tekvra/` first, then in deterministic root-to-leaf order from the Git repository root down to the current working directory.
- `SKILL.md` packages are discovered from `~/.config/tekvra/skills/`, `~/.agents/skills/`, `~/.claude/skills/`, `<repo>/.agents/skills/`, and `<repo>/.claude/skills/`.
- Project-scope packages (`<repo>/.agents/skills/`, `<repo>/.claude/skills/`) are withheld until the folder is trusted: the loader emits `untrusted_project_skills_withheld` ("Withheld {n} project skill(s) until folder trust is granted.") and `/skill`, `--skill`, the `<available_skills>` roster, TUI completion, `skills/list`, and the model's `skill` tool all see one trusted roster. `/trust allow` followed by `/reload` makes them available in-session without a restart; a global skill shadowed by a withheld project skill stays visible.
- The model loads a skill itself with the `skill { name }` tool (the exact `<skill_instructions>` block `/skill` injects, bounded at 64 KiB); `/reload` re-runs discovery, re-evaluates folder trust, and refreshes `/skill` completion (see `docs/tools-and-permissions.md`).

## Markdown Commands

Reusable prompts can live as Markdown files:

- `<repo>/.tekvra/commands/<name>.md` (project scope) and `~/.config/tekvra/commands/<name>.md` (global scope), where `<name>` matches `[a-z0-9_-]+`.
- Optional frontmatter sets `description` (shown in `/help` and completion) and `argument-hint`; everything after the frontmatter is the body, capped at 64 KiB.
- Typing `/<name> [args]` submits the body as a normal user prompt with `$ARGUMENTS` replaced by the raw argument text (empty when omitted).
- Precedence is built-in → plugin → Markdown; a Markdown command colliding with an earlier source is dropped with a `command_name_conflict` notice. Project-scope commands are withheld until the folder is trusted (`untrusted_project_commands_withheld`), like other project-controlled content.

## External MCP Servers (`[mcp_servers.<name>]`)

Trusted `tekvra.toml` files can configure child-process `stdio` or remote HTTP JSON-RPC 2.0 MCP servers:

```toml
version = 2

[mcp_servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
startup_timeout_sec = 10
tool_timeout_sec = 60

[mcp_servers.remote_docs]
url = "https://mcp.example.com/rpc"
bearer_token_env_var = "DOCS_MCP_TOKEN"
startup_timeout_sec = 10
tool_timeout_sec = 30
session = true        # Streamable-HTTP `Mcp-Session-Id` affinity (default true; 2025-era servers only)
http_header_timeout_sec = 120   # response-header budget (default 60 s)
http_idle_timeout_sec = 300     # SSE inter-chunk budget (default 10 s)

[mcp_servers.local_sampler]
command = "python3"
args = ["sampler_mcp.py"]
sampling = true       # per-server opt-in for sampling/createMessage

[experimental]
mcp_sampling = true   # global gate; sampling without it answers -32603
```

Server→client requests are routed: `sampling/createMessage` uses the session's `fast`-role model binding after an interactive approval prompt (usage lands in the ledger under `<rpc_id>_mcp_sampling`); `elicitation/create` becomes interactive questions — the form builder covers strings (with `email`/`uri`/`date` formats, length or pattern bounds), `number`/`integer`, `boolean`, and single- or multi-select enums with defaults, and a schema it cannot render declines with an `MCP … elicitation declined` notice naming the reason (URL-mode requests are refused with `-32602` and the same notice, never a silent drop); unknown methods answer `-32601`.

### Protocol Versions (`server/discover`)

Before any other traffic each connection sends one bounded `server/discover` probe (stdio: a
normal request, capped at 5 s within the startup budget; HTTP: a POST without
`Mcp-Session-Id`). A result whose `supportedVersions` contains `2026-07-28` selects the
2026-07-28 era; every other answer (`-32601`, an unrelated result, a `400` / `404` / `405` /
`415` / `422` without a modern error body, an unanswered stdio probe) falls back to the
2025-era `initialize` path. The verdict is fixed for the connection.

- **2026-07-28 connections** send no `initialize`. Every request carries
  `_meta["io.modelcontextprotocol/{protocolVersion,clientInfo,clientCapabilities}"]`;
  `clientCapabilities` is computed per request (`elicitation.form` while a question host is
  attached, `sampling` only under `[experimental] mcp_sampling` with a hook), so answering
  `-32021` needs no reconnect. HTTP requests add `MCP-Protocol-Version: 2026-07-28` and
  `Mcp-Method`, plus `Mcp-Name` for `tools/call` / `resources/read` / `prompts/get` (Base64
  sentinel when the value is not header-safe), and never `Mcp-Session-Id`, `GET`, or `DELETE`.
- `tools/call`, `resources/read`, and `prompts/get` may answer `resultType: "input_required"`:
  the client fulfils each `inputRequests` entry through the elicitation or sampling hooks and
  re-issues the request with `inputResponses` and the echoed `requestState` — at most 4 rounds
  inside one `tool_timeout_sec` window; `roots/list`, URL-mode elicitation, missing hooks, and
  task results fail explicitly.
- When a server declares any `listChanged` capability, one `subscriptions/listen` request
  receives list-change notifications; an ended stream re-opens with 1 s → 30 s backoff, and
  after 8 quick ends the client gives up with one notice (calls continue; no periodic re-list).
- Errors keep their JSON-RPC code: `-32020` (header mismatch), `-32021` (missing client
  capability, with a hint for attaching a question host or enabling `mcp_sampling`), `-32022`
  (unsupported protocol version, listing what each side supports), and `-32602` on
  `resources/read` (resource not found). Inline server→client requests are ignored on this era.
- 2025-era connections keep `initialize`, `Mcp-Session-Id` affinity, and inline
  `sampling/createMessage` / `elicitation/create` routing exactly as before.

### HTTP Streaming Timeouts (`http_header_timeout_sec` / `http_idle_timeout_sec`)

Per-server (HTTP `url` servers only) overrides of the streaming budget: `http_header_timeout_sec`
bounds waiting for the response headers (default 60 s), `http_idle_timeout_sec` bounds the gap
between SSE body chunks (default 10 s). Slow backends that stream long-running tool results raise
the idle budget instead of tripping the built-in one; the effective timeout is still clamped by
`tool_timeout_sec`/`reqwest`'s overall call budget. `0` is rejected at load time with an
`invalid_mcp_http_timeout` notice and the built-in default applies.

### Language Servers (`[lsp.<id>]` / `[lsp_servers.<id>]`)

Trusted `tekvra.toml` files configure the language servers behind `lsp_diagnostics`, `lsp_request`, and `lsp_apply`:

```toml
[lsp.rust-analyzer]
command = "rust-analyzer"
languages = ["rs"]
```

- Both spellings are accepted in global and trusted project files and through `-c` (`lsp.<id>.…` equals `lsp_servers.<id>.…`); `lsp_servers` is canonical, and a document that sets the same id under both resolves from `lsp_servers` with an `lsp_alias_conflict` notice.
- Project `.tekvra/tekvra.toml` `[lsp]` tables inherit the existing trust gate (withheld from untrusted projects together with the rest of the project config).
- Servers run as read-only guests over stdio (`initialize` → `didOpen`/`didChange` → `publishDiagnostics` and single feature requests such as hover, definition, references, completions, code actions), are reused across calls in a session, and are shut down on drop. Diagnostics settle inside a 500 ms quiet window bounded by 5 s; each feature request is bounded by 10 s. Servers only compute edits: `lsp_apply` writes what they return for `format`, `rename`, and `codeAction` through the normal workspace write path (write permission, locks, snapshots, diff), and commands attached to code actions never run.

### Web Search Endpoint (`agent.websearch_base_url`)

`web_search` posts one query to an HTML endpoint — default `https://html.duckduckgo.com/html/`. Override for self-hosted SearXNG/Whoogle-style HTML pages:

```toml
[agent]
websearch_base_url = "https://search.internal.corp/search"
```

The endpoint is authorized through the `webfetch` ladder class; results are capped at 1..=10 (default 8) with duplicate-host collapsing.

Enabled servers are connected at startup via `ConfiguredMcpGateway`: each connect first sends the `server/discover` probe above. A 2025-era server then negotiates the protocol version in `initialize` (`2025-11-25` offered, falling back to `2025-06-18` / `2025-03-26` / `2024-11-05`; a server answering anything else is refused individually), stores the negotiated version, and — for HTTP servers — sends it as the `MCP-Protocol-Version` header on every subsequent frame, then `notifications/initialized`; a 2026-07-28 server skips the handshake and takes its catalog from the discover result. Both paths then list `tools/list`, then `resources/list` / `resources/templates/list` / `prompts/list` for servers that advertise them. They are exposed inside Monty `code` (`mcp_list()` / `await mcp_call(...)`, plus `mcp_servers()`, `mcp_resources()` / `mcp_prompts()` and `await mcp_read(...)` / `await mcp_get_prompt(...)`) as well as `/mcp` and `mcpServerStatus/list` without mutating top-level LLM tool schemas.

### Managing MCP Servers from the CLI (`tekvra mcp`)

The `tekvra mcp` subcommand family manages `[mcp_servers.*]` entries **without starting a session, Lua VM, or gateway**:

```bash
tekvra mcp list                              # name  kind(stdio|http)  state(enabled|disabled)  auth(bearer|oauth|-)
tekvra mcp add filesystem --command npx -- -y @modelcontextprotocol/server-filesystem .
tekvra mcp add remote_docs --url https://mcp.example.com/rpc --bearer-env DOCS_MCP_TOKEN
tekvra mcp add fs2 --command uvx --scope user  # write to ~/.config/tekvra/tekvra.toml
tekvra mcp remove filesystem                 # removes from the scope that defines it
tekvra mcp test remote_docs                  # one-shot handshake; prints tools, then resources / prompts
```

`add`/`remove` edit `<repo>/.tekvra/tekvra.toml` (project scope, the default) or the user-global file via `toml_edit::DocumentMut`, so unrelated comments and formatting survive the mutation. `--command` (stdio) and `--url` (HTTP) are mutually exclusive; trailing arguments after `--` become the stdio argv. `test` performs a one-shot handshake (`server/discover`, then `initialize` on 2025-era servers) + `tools/list` (plus the resource / prompt lists when advertised) against a single server and prints `name/tool` pairs, followed by `resources:` and `prompts:` lines when the server has any (non-zero exit when the handshake fails).

### Remote MCP Servers with OAuth (`[mcp_servers.<name>.oauth]`)

HTTP servers that answer `401` with a `WWW-Authenticate: Bearer` challenge (RFC 9728 protected-resource metadata, then RFC 8414 authorization-server metadata) are logged into from inside a session or from the shell:

```bash
tekvra mcp login remote_docs                        # opens the browser, waits up to 300 s for the callback
tekvra mcp login remote_docs --no-browser           # prints the URL only (stderr), e.g. over SSH
tekvra mcp login remote_docs --scopes "mcp:read,mcp:write" --timeout-secs 120
tekvra mcp logout remote_docs
```

```text
/mcp login remote_docs                           # inside a session: connects the server live, no restart
/mcp logout remote_docs
```

`login` probes the server without credentials, follows the challenge's `resource_metadata` (falling back to the well-known locations), registers a public client dynamically (RFC 7591) unless one is configured or already stored, and runs the authorization-code + PKCE (`S256`) flow on a loopback redirect. Scopes come from `--scopes`, else the challenge's `scope`, else the protected-resource metadata, else none. `/mcp login <name>` (TUI) and `mcpServer/oauth/login` (app-server) run the same flow against the running session: the authorization URL is printed as a banner (and the browser is opened), and once the callback arrives the server's tools are connected immediately — no restart; a failed or denied sign-in changes nothing. `tekvra mcp login` run from another shell only stores the credentials, so a session that is already running still needs `/mcp login <name>` or a restart. `/mcp logout <name>` drops the stored credentials and disconnects the server (a `bearer_token_env_var` server keeps its transport).

```toml
[mcp_servers.remote_docs]
url = "https://mcp.example.com/rpc"

[mcp_servers.remote_docs.oauth]
client_id = "my-client"                        # optional: skips dynamic registration
client_secret_env_var = "DOCS_OAUTH_SECRET"    # optional: confidential-client secret, read from the environment
```

- Tokens live in `<state_dir>/mcp-oauth.json` (mode `0600`, written atomically, never logged), bound to the canonical server URI: they are sent only to that URI, refreshed 60 s before expiry and once after a `401`; a rejected refresh drops the tokens but keeps the client registration, so the next `login` needs no new registration.
- Every endpoint (server, authorization, token, registration) must use `https://`; plain `http://` is accepted only for loopback hosts (`127.0.0.1`, `[::1]`, `localhost`).
- Authorization responses are checked against RFC 9207 `iss` before the code is redeemed when the server metadata declares `authorization_response_iss_parameter_supported`; a present `iss` must match the issuer in every case, and a token-response `iss`, when present, must match too.
- Dynamic registration declares `application_type: "native"`.
- A `client_id` that parses as a URL is a Client ID Metadata Document: it must be `https` (or `http` on a loopback host) with a non-root path, is fetched at login (`Accept: application/json`, 10 s and 16 KiB caps) and must echo its URL with `client_name`, non-empty `redirect_uris`, and `token_endpoint_auth_method` absent or `none`; the first loopback `redirect_uris` entry with an explicit port is bound (a busy port fails naming `host:port`). Combining it with `client_secret_env_var` is rejected when logging in, before any network request. Stored credentials issued by a different issuer are refused with a logout/login remedy.
- Not supported: `403` step-up, `client_credentials`, and `stdio` servers.
- `mcp list` prints `auth` = `bearer` (`bearer_token_env_var`), `oauth` (stored login), or `-`. A server that answers `401` without a usable token is reported as `` <name>: sign-in required — run `/mcp login <name>` here or `tekvra mcp login <name>` `` by `/mcp`, and as `` <name>: sign-in required — run `tekvra mcp login <name>` `` by the startup warning and `mcp test` (which still exits `0`); a server whose token exists but is rejected by the server fails with the same hint after one refresh attempt.

## Spend Cap (`agent.spend_limit_usd`)

Set a hard ceiling on cumulative USD spend; the next turn after crossing it is refused with
`TurnRefused` (the in-flight turn that crosses the cap still completes):

```toml
[agent]
spend_limit_usd = 5.0                 # omit the key entirely to disable (default)
spend_limit_window = "session"        # "session" (default) or "day"
```

- `session`: spend accumulates across the whole session (all turns, all models).
- `day`: spend accumulates per UTC calendar day (the state ledger records UTC timestamps;
  the day boundary is UTC, not local time — documented deviation for zero new dependencies).
- Raising or removing `spend_limit_usd` unblocks a refused session immediately (checked at
  turn start, no restart needed). Surfaces: the TUI/app-server `thread/tokenUsage/updated`
  payload carries `remainingBudget { limitUsd, spentUsd, remainingUsd }`, and
  `account/rateLimits` reports `spendControlReached`.

## Usage Metrics Export (`[telemetry.otlp]`, global-only)

Presence of `[telemetry.otlp]` in the global `tekvra.toml` enables periodic OTLP/HTTP JSON export of
the spend ledger; a project-level `[telemetry]` table is ignored with a `project_telemetry_ignored`
notice so a repository can never redirect usage data. Only session-bearing hosts export (the TUI,
`exec`, `review`); `app-server` and `acp` do not. Trace spans (per turn and per tool call, attributed
by repository slug) ride the same export unless `traces = false`. See
[usage-and-cost.md](usage-and-cost.md#otlp-metrics-export-telemetryotlp) for the request shape.

```toml
[telemetry.otlp]
endpoint = "https://otel.example:4318/v1/metrics"  # http:// or https://; required to enable
interval_secs = 300                               # default 300; must be >= 1
timeout_secs = 10                                 # default 10; must be >= 1
headers = { "x-tenant" = "acme" }                 # optional extra headers
auth_token_env_var = "OTLP_TOKEN"                 # optional; sends Authorization: Bearer <value>
traces = true                                    # default true; per-turn / per-tool-call spans
traces_endpoint = "https://otel.example:4318/v1/traces"  # optional; derived from `endpoint` when unset
```

## Agent Behaviour Switches (`agent.tool_json_repair` / `stale_read_check` / `resume_interrupted`)

```toml
[agent]
tool_json_repair = true      # default true
stale_read_check = true      # default true
resume_interrupted = false   # default false
```

- `tool_json_repair`: when a tool call's argument JSON does not parse, one bounded mechanical repair is tried (strip a Markdown fence, strip trailing commas, convert single-quoted strings, close unbalanced brackets/quotes for a truncated payload) and, if the repaired text parses, the call proceeds with one `ConfigWarning` naming the tool and repair. `false` keeps today's `{}` fallback. Repairs never touch the content of a `code` tool's `source`.
- `stale_read_check`: every successful `file_read` records a size + content-hash stamp; `file_write` / `file_edit` / `apply_patch` refuse a stamped path whose bytes changed since, before anything is applied, with a message telling the model to re-read (paths never read this session and new files are allowed; `apply_patch` checks every target before applying any hunk). `false` skips the check.
- `resume_interrupted`: `tekvra resume` and the TUI `/resume` switch into a session whose last turn ended `interrupted` run one bounded continuation turn, preceded by a `[resume]` banner and a `<system-reminder>` note; never in `fork`, `exec`/`resume --prompt`, app-server, or `acp`, and never a second time (per spawn).

## Task Auto-Merge Gate (`agent.allow_task_auto_merge`)

```toml
[agent]
allow_task_auto_merge = true   # default: false (merge-back stays explicit)
```

Opt-in gate for `task { task_id, merge: "auto" }`: when enabled, `"auto"` runs a real merge
probe (immediately aborted, tree restored), then merges for real if clean — identical to
`merge: "merge"` — and otherwise reports the conflict (worktree and branch preserved,
conflicting paths named) without prompting or mutating the parent tree. `"auto"` never
resolves to `"discard"`; explicit `"merge"` / `"discard"` keep their exact semantics with
the flag on or off. Permission authorization runs for the resolved verb only (the conflict
path authorizes nothing), and explicit `deny` rules still win.

## Model Fallback Chains (`models.fallback`)

```toml
[models]
fallback = ["anthropic/claude-sonnet-4-5", "gemini/gemini-3-pro"]
```

When the primary `Main` model fails HARD — provider accounts exhausted, transport down, or a
non-retryable HTTP status (anything outside 429/502/503/504/529) — the turn loop advances down
the chain with a steering-note announcement (`model_fallback`) naming the failed and taken
specs. Retryable statuses keep using the same-model retry path. The chain is depth-capped at 3
(incl. primary), deduped against the primary, and `Main`-role only: every other job role
(`plan`, `compact`, …) fails loudly instead of silently degrading. Usage is attributed to the
model that actually served the turn; exhausting the whole chain fails the turn with every
attempt named.

## Project Memory (state_dir memory)

Tekvra keeps a per-project scratch file at `<state_dir>/memory/<project-slug>/MEMORY.md`
(dated `- YYYY-MM-DD:` lines, 8 KiB per entry / 256 KiB per file). It is injected as a
`## Project memory` section after the workspace instructions (stable position → prompt-cache
friendly). The model appends entries through the `memory_save` tool (Build/Auto/Yolo prompt,
ReadOnly/Plan deny, `allow`/`deny` rules honored — see
[tools-and-permissions](./tools-and-permissions.md)). Interactive surfaces: `/memory` prints
path + content, `/memory edit` prints the path for manual editing, and `tekvra memory`
(`--append TEXT`) reads/appends statelessly outside any session.
