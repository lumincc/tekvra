# Tekvra App-Server (`codex app-server` v2 Wire Compatibility)

`tekvra app-server` exposes a bidirectional JSON-RPC 2.0 daemon wire-compatible with OpenAI Codex `app-server` v2 so IDEs, desktop shells, and automation harnesses can drive Tekvra threads without custom forks.

## Transports & Capability Authentication

```bash
# Newline-delimited JSON-RPC over stdin/stdout (default)
tekvra app-server --listen stdio://

# Unix domain socket
tekvra app-server --listen unix:///tmp/tekvra.sock

# WebSocket server with mandatory Bearer capability token
tekvra app-server --listen ws://127.0.0.1:4500 --auth-token "$TEKVRA_WS_TOKEN"
```

When `--auth-token` is set on `ws://`, HTTP upgrade requests lacking `Authorization: Bearer <token>` are rejected with `401 Unauthorized`.

## Handshake & Methods

Clients MUST send `initialize` (followed by `initialized`) before invoking domain methods:

- **Lifecycle**: `thread/start`, `thread/resume`, `thread/fork`, `thread/list`, `thread/loaded/list`, `thread/loaded/read`, `thread/loaded/unload`, `thread/read`, `thread/archive`, `thread/unarchive`, `thread/rollback`, `thread/compact/start` (queues `SessionCommand::Compact` on the loaded thread; forwarded compaction events report completion), `thread/name/set`, `thread/context/read` (the `/context` overlay's inputs), `thread/usage/read` (cumulative tokens and cost), `thread/approvalPolicy/set` (the thread's stored policy), `thread/goal/set`, `thread/goal/read` (the evidence-gated goal) — see [Live queue, context, memory, goal, skills reload](#live-queue-context-memory-goal-skills-reload), [Thread usage, approval policy, folder trust](#thread-usage-approval-policy-folder-trust), and [Snapshot review](#snapshot-review-threadsnapshotlist-threadsnapshotread-threadrevert) (`thread/snapshot/list`, `thread/snapshot/read`, `thread/revert`), [Loaded sessions](#loaded-sessions-threadloadedread-threadloadedunload) (`thread/loaded/read`, `thread/loaded/unload`)
- **Forking at a turn**: `thread/fork { threadId, lastTurnId? }` copies the conversation through `lastTurnId` (a turn id or its 1-based number; omitted = the whole session) into a new parent-linked thread with the kept turns' snapshots; an unknown turn, an out-of-range number, or an unknown `threadId` is `-32602` with the cause in the message, never an empty thread.
- **Turns & Review**: `turn/start`, `turn/steer` (mapped onto non-destructive `Guide` delivery), `turn/interrupt`, `turn/queue/list`, `turn/queue/edit` (the live message queue), `review/start`; a `turn/start` sent while a turn runs is queued (bounded 32 prompts × 16 KiB), runs one prompt per turn boundary after the current turn, and is held after `turn/interrupt` until the host sends it again
- **Interactive PTY**: `command/exec`, `command/exec/write`, `command/exec/resize`, `command/exec/terminate`
- **Discovery & Config**: `model/list`, `modelProvider/list`, `skills/list`, `skills/reload` (rediscovers a loaded thread's skill roster), `memory/read`, `memory/write` (the project `MEMORY.md`), `mcpServerStatus/list` (per server: `authStatus` — `unsupported` for `stdio` servers, `bearerToken` for `bearer_token_env_var` servers, `oAuth` when `tekvra mcp login` credentials are stored, `notLoggedIn` when the server answered `401` without credentials; `tools` as a name-keyed map (each entry carries the server-declared, size-bounded `title`, `annotations`, and `outputSchema` when the server sent them; hints are display data only) plus `resources`, `resourceTemplates`, and `prompts` arrays filled from the live catalogs — `resources[]` = `{uri, name, description, mimeType, size}`, `resourceTemplates[]` = `{uriTemplate, name, description, mimeType}`, `prompts[]` = `{name, description, arguments}`; `[]` for tools-only servers), `config/read`, `config/value/write`, `config/batchWrite` (both accept `file: "providers"` for `providers.toml`), `project/trust/read`, `project/trust/set` (folder trust), `account/read`, `account/login/start`, `account/logout`, `account/rateLimits/read` (live multi-account quota snapshot from the active driver: `rateLimits.primaryWindow.remainingRatio`/`usedPercent`, `spendControlReached`, and per-account `accounts[]` rows without tokens; deterministic test drivers report an empty pool), `fuzzyFileSearch`
- **MCP sign-in**: `mcpServer/oauth/login` (params `{ name, scopes?, timeoutSecs? }`, default timeout 300 s) runs the OAuth flow against the running server and answers `{ authorizationUrl, loginId }` as soon as the URL exists — the connection keeps serving while the browser is open — then emits `mcpServer/oauthLogin/completed` `{ name, success, error, loginId }` on the calling connection; after `success: true`, `mcpServerStatus/list` reports `oAuth` with the server's tools. An unknown server, a failing discovery, or malformed params (`-32602`) fail the request with no notification; a denied sign-in reports `success: false` with `error` and changes nothing.

## Headless Runs

The run-limit and tool-scope flags (`--max-turns`, `--allowed-tools`, `--disallowed-tools`) belong to `tekvra exec` and `resume`/`fork --prompt` (`--print` does not gain them); the app-server and `acp` protocol servers do not expose them — their clients bound turns themselves. The final `{"type":"result",…}` record is likewise a CLI-runner feature (see `docs/usage-and-cost.md`), not a protocol message.

## Live queue, context, memory, goal, skills reload

These methods give a desktop or IDE client the capabilities the terminal UI exposes through `/queue`, `/context`, `/memory`, `/goal`, and `/reload`. Every `threadId` parameter must name a loaded thread; otherwise the request fails with `-32602` (`thread `…` is not loaded`) and changes nothing.

**Live message queue.** `turn/queue/list { threadId }` returns the session's queue in order:

```json
{ "data": [ { "id": "q_0193…", "text": "run the tests", "mode": "build", "held": false } ] }
```

`turn/queue/edit { threadId, edit }` applies exactly one mutation — the `tekvra_protocol::QueueEdit` shape: `{ "action": "edit", "id", "text" }`, `{ "action": "move", "id", "position" }` (zero-based, clamped to the bounds), `{ "action": "remove", "id" }`, `{ "action": "set_held", "id", "held" }`, `{ "action": "release_held" }`, or `{ "action": "send_now", "id" }` — and answers `{}`. A missing or malformed `edit`, an edit that targets a prompt id that is not queued, or an unloaded thread is `-32602` naming the problem; the handler checks the target id against the live queue before forwarding, so an unknown id never reaches the session. Every mutation, every enqueue, and every drain (a prompt leaving to run as the next turn) emits:

```json
{ "method": "turn/queue/updated", "params": { "threadId": "thr_…", "items": [ … ], "change": "changed" } }
```

`items` is always the full ordered queue after the change (`[]` once drained); `change` is `"changed"`, `"held"`, or `{ "sent": { "text": "…" } }` when a prompt started running.

**Context-window composition.** `thread/context/read { threadId }` reports the three inputs of the `/context` overlay:

```json
{ "contextWindowTokens": 200000, "frame": { "generation": 0, "developerPrefixBytes": 171, "toolsBytes": 10105, "messageCount": 4 }, "compactionMaxTokens": null }
```

`contextWindowTokens` is the provider catalog's context window for the thread's active model (`null` when the provider is unknown); `frame` is the session's latest frame snapshot (`messageCount` is `0` until the first turn appends messages; `generation` increases on compaction/revert); `compactionMaxTokens` is the loaded session's compaction override (`null` means the window-fraction default applies).

**Project memory.** `memory/read { cwd? }` and `memory/write { cwd?, content }` operate on the same `<state_dir>/memory/<project-slug>/MEMORY.md` file as `tekvra memory`; `cwd` defaults to the server's configured workspace exactly as `thread/start` does.

```json
{ "path": "/home/me/.tekvra/state/memory/home_me_proj/MEMORY.md", "content": "- 2026-11-30: prefers tabs\n" }
```

`memory/write` replaces the whole file under the 256 KiB cap that `--append` enforces and answers `{ "path", "bytes" }` (`bytes` counts what was written; a missing trailing newline is added so a later `--append` starts on its own line). Content over the cap is `-32602` and an unwritable target is `-32603`; in both cases the existing file is left unchanged. A missing file reads as `""`.

**Evidence-gated goal.** `thread/goal/set { threadId, condition? }` forwards `SetGoal` to the session and answers `{ "goal": "all tests green" }` with the requested (trimmed) condition; omitting `condition` or sending `null` clears it. `thread/goal/read { threadId }` answers `{ "goal": null | "…" }` from the live session state — the runner applies the set asynchronously, so a read immediately after a set may briefly report the previous value. A non-string, non-null `condition` is `-32602`. The goal is per-process and not persisted across restarts, as in the TUI.

**Skills reload.** `skills/reload { threadId }` is `/reload` for one thread: the session rediscovers skills against the current folder trust and injects the refreshed roster into its next turn, and the server's own roster copy is refreshed too, so a following `skills/list` reports a package added after the server started. It answers `{}`.

**`todo_write` results.** A completed `todo_write` call is emitted as a Codex-native `dynamicToolCall` item (the v2 `ThreadItem` schema has no `todoList` variant, so a custom tag would break strict Codex clients):

```json
{ "method": "item/completed", "params": { "threadId": "thr_…", "turnId": "turn_…", "item": { "type": "dynamicToolCall", "id": "item_…", "tool": "todo_write", "arguments": { "todos": [ { "content": "Wire the queue", "status": "in_progress", "activeForm": "Wiring the queue" }, { "content": "Document it", "status": "pending" } ] }, "status": "completed", "success": true }, "completedAtMs": 1760000000000 } }
```

`arguments.todos` is the complete stored list (`status` is `pending`, `in_progress`, or `completed`; `activeForm` is present only while set). `item/started` for the same `id` is still the generic tool-call stub (`commandExecution` with an empty command and `status: "inProgress"`) because the core start event reports only `tool_call`; the item type flips at completion the way `fileChange` already does. No plain `agentMessage` is emitted for the call.

## Account Semantics

`account/login/start` runs the same browser loopback PKCE (`S256`) flow as `tekvra auth login openai`: once the loopback listener is bound it answers `{ type: "chatgpt", loginId, authUrl }`, and the connection keeps serving while the browser is open (the server never opens a browser itself). When the redirect completes, the credential is stored as `openai:default` and the calling connection receives `account/login/completed` `{ loginId, success, error }` — `success: false` with a non-empty `error` for a denied redirect, a mismatched `state`, or no callback within `timeoutSecs` (default 300, a positive integer). A request that cannot produce an authorization URL fails with a JSON-RPC error and sends no notification. `type: "apiKey"` (or a bare `apiKey`) stores the key synchronously and answers `{ type: "apiKey" }` with no notification. Any other provider, `type: "chatgptDeviceCode"`, or contradictory parameters returns `-32602` naming the CLI command to run (`tekvra auth login <provider>` / `--device-code`).

`account/read` reports only facts the credential store holds: `account: null` when there is no OpenAI credential and no `OPENAI_API_KEY`; `{ type: "apiKey" }` for an environment key or a stored bare API key; and `{ type: "chatgpt", email: null, planType }` for a stored OAuth credential, where `planType` is the plan recorded at login and `"unknown"` otherwise. It never invents an email or a plan.

`account/logout` reports a credential-store write failure as `-32603` carrying the I/O message instead of returning success; removing an account that is not stored stays an idempotent `{}`.

## Config Write Semantics

`config/value/write` and `config/batchWrite` persist every TOML value type: JSON strings, booleans, integers, floats, arrays, and objects (written as inline tables, recursively). Each edit may carry `file`: `"tekvra"` (the default when omitted) targets `tekvra.toml` and `"providers"` targets `providers.toml`, both in the global configuration directory; any other value is `-32602` and neither file is read. A `keyPath` is dotted table keys with optional `[n]` array indices — `providers.openai.accounts[0]` appends a `[[providers.openai.accounts]]` entry when the array is missing or holds fewer elements, `providers.openai.accounts[0].api_key` sets a key inside the entry at that index, and an index past the end is `-32602` (arrays written inline as `accounts = [{ … }]` are indexed the same way). A batch applies the edits for each file to that file's document, validates every result (`tekvra.toml` as `TekvraToml`, `providers.toml` as `ProvidersToml`) before the first write, and then replaces each file through a sibling temporary file and `rename`, so comments and ordering survive and the file keeps its permissions (`0600` for a newly created file). A `null`/unsupported value, a value the loader rejects, a batch item without `keyPath`, or an unknown `mergeStrategy` returns `-32602` naming the key and leaves every file unchanged; I/O failures return `-32603`, and `status` is never `"ok"` for a failed write. `mergeStrategy: "replace"` (the default when omitted) sets the value at `keyPath`; `"upsert"` merges an object value into the table already at `keyPath` (new keys win, existing keys stay) and otherwise behaves like `replace`.

The reply names what was written:

```json
{ "filePath": "/home/me/.config/tekvra/providers.toml", "status": "ok", "version": "2" }
```

`filePath` is the first written file (`tekvra.toml` for an empty batch); a batch that touched both documents adds `files`, the list of every written path in that order.

Only `model` is applied live: after a successful write, `config/read` reports the new model and threads started afterwards use it unless the request names a model. Every other key is persisted only and takes effect after `tekvra app-server` restarts — in particular the provider driver reads `providers.toml` accounts at startup, so a saved API key reaches the account pool through a restart, and `modelProvider/list` (the static catalog) never changes.

## Thread usage, approval policy, folder trust

**Cumulative usage.** `thread/usage/read { threadId }` returns the loaded session's cumulative figures with the active model's context window:

```json
{ "usage": { "inputTokens": 150, "cachedInputTokens": 75, "outputTokens": 30, "reasoningOutputTokens": 0, "totalTokens": 180, "costUsd": 0.0015 }, "contextWindowTokens": 200000 }
```

`usage` uses the `thread/tokenUsage/updated` breakdown names plus `costUsd`, so a client renders the live notification and the read surface the same way; the counters are all zero until the first turn completes. An unloaded thread is `-32602`.

**Approval policy.** `thread/approvalPolicy/set { threadId, approvalPolicy }` stores the policy on the loaded thread, maps it to a permission mode together with the thread's remembered sandbox and reviewer (the table under [Policy Mapping](#policy-mapping-configwarning-disclosure)), pushes that mode to the session before the next turn, emits the same `configWarning` a `turn/start` with that policy would, and answers:

```json
{ "approvalPolicy": "never" }
```

The policy is any Codex `AskForApproval` value (`"untrusted"`, `"on-request"`, `"never"`, or a granular object); a missing or unknown value and an unloaded thread are `-32602`. Later `turn/start`s without their own `approvalPolicy` keep the stored policy, and every `turn/start` reply reports the policy the turn runs under next to the turn:

```json
{ "turn": { "id": "turn_…", "items": [ … ], "status": "inProgress", "error": null }, "approvalPolicy": "never" }
```

A `turn/start` that does pass `approvalPolicy` (or `approvalsReviewer`/`sandboxPolicy`) overrides the stored value for that turn and the turns after it; `thread/resume` of an already loaded thread applies an explicit policy the same way and reports the thread's stored policy and reviewer.

**Folder trust.** `project/trust/read { cwd }` reports whether the configuration loader would honour that directory's project files, and `project/trust/set { cwd, trusted }` grants or revokes it in the trust store the loader reads (`<state_dir>/trusted_folders.toml`), canonicalizing the path first:

```json
{ "trusted": false, "status": "untrusted", "cwd": "/home/me/code/tekvra" }
```

A directory is trusted when it or an ancestor is in the store, so revoking a nested directory whose ancestor is trusted answers `trusted: true`. The decision takes effect at the next configuration load: because the app-server loads configuration once at startup, a client that changes trust restarts the backend in that directory (as the desktop shell does) and then `thread/start` sees the project's `.tekvra/`, skills, and commands honoured or withheld. A missing `cwd` or a missing/non-boolean `trusted` is `-32602`; an unloadable or unwritable trust store is `-32603` and changes nothing on disk.

## Snapshot review: `thread/snapshot/list`, `thread/snapshot/read`, `thread/revert`

These three methods give a desktop or IDE client the review loop the TUI exposes through its revert overlay: which workspace files a session mutated, what a turn's mutation changed, and rewinding the loaded thread to a chosen turn. They read the same content-addressed snapshot store (`<state_dir>/snapshots/blobs/<sha256>`, manifests under `<state_dir>/snapshots/manifests/<session_id>`) and run the same revert pipeline; every `threadId` must name a loaded thread or the request fails with `-32602` (`thread `…` is not loaded`) and changes nothing.

**Listing a thread's snapshots.** `thread/snapshot/list { threadId }` answers the loaded session's manifests, newest first:

```json
{ "data": [ {
    "snapshotId": "snap_000002_0198…",
    "sessionId": "thr_0198…",
    "turnId": "turn_0198…",
    "seq": 2,
    "workspaceRoot": "/home/me/code/proj",
    "files": [ { "path": "src/auth_handler.rs", "existed": true, "sha256": "9f2c…", "mode": 420 } ]
} ] }
```

Each manifest describes the state captured *before* that turn's mutations: `seq` is the monotonic per-session sequence (`1` for the first mutating turn), and every `files[]` entry reports the workspace-relative `path`, whether the file `existed` before the turn, and, when it existed, its pre-image `sha256` digest and Unix `mode` (`null` on Windows). A session that has not mutated a file yet answers `{ "data": [] }`. A store read failure is `-32603`.

**Reading one path's diff.** `thread/snapshot/read { threadId, snapshotId, path }` diffs the stored pre-image against the file's current workspace content and answers:

```json
{ "threadId": "thr_0198…", "snapshotId": "snap_000002_0198…", "turnId": "turn_0198…", "seq": 2,
  "path": "src/auth_handler.rs", "existsInWorkspace": true, "existedBeforeTurn": true,
  "sha256": "9f2c…", "mode": 420,
  "unifiedDiff": "--- a/src/auth_handler.rs\n+++ b/src/auth_handler.rs\n@@ -1 +1 @@\n-pub fn verify() {}\n+pub fn verify() { /* trusted */ }\n",
  "additions": 1, "deletions": 1 }
```

The diff is computed server side from the snapshot blob and the current file, in the same hunk format the transcript's `fileChange` cards use (`build_unified_diff`, `a/`/`b/` headers, `additions`/`deletions` counted per changed line), so a client renders both identically. A file the turn deleted after its snapshot answers `existsInWorkspace: false` with the pre-image content shown as removed lines; a file the turn created answers `existedBeforeTurn: false` with added lines. The read never touches anything outside the manifest's `workspaceRoot`: an absolute path, a `..` escape, a symlink out of the workspace, a path the manifest never captured, or an unknown `snapshotId` is `-32602` naming the problem; an unreadable blob or file is `-32603`.

**Reverting to a turn.** `thread/revert { threadId, turnId, scope }` rewinds the loaded thread and reports the executed outcome:

```json
{ "threadId": "thr_0198…", "turnId": "turn_0198…", "scope": "conversationAndFiles",
  "restoredPaths": [ "src/auth_handler.rs" ], "remainingRecords": 3,
  "preservedBranchSessionId": "thr_abandoned_0199…" }
```

`turnId` is resolved exactly as the interactive clients resolve it: an ASCII-digit selector is the 1-based turn number, anything else must match a turn id, and an unmatched selector answers `-32602` before the revert is sent (nothing changes). `scope` is `"conversation"` (transcript rewinds, workspace files untouched, `restoredPaths` empty) or `"conversationAndFiles"` (both, with the pre-image files restored or deleted); any other value is `-32602`. The response reports the workspace-relative `restoredPaths` (`[]` for the conversation-only scope), the records `remainingRecords` left in the rollout, and the `preservedBranchSessionId` that archived the abandoned conversation branch (`null` only when the transcript did not rewind). A storage failure during the revert is `-32603`.

The revert runs on the session actor at the next turn boundary, exactly as the TUI's overlay does: a `thread/revert` sent while a turn is running is answered after that turn finishes, and the thread stays loaded at its new boundary, so a following `thread/snapshot/list` still answers and a later `turn/start` continues on the rewound conversation. `thread/revert` supersedes the older fire-and-forget `thread/rollback { threadId, turnId? }`, which stays supported and applies the `conversationAndFiles` scope without reporting an outcome.

## Loaded sessions: `thread/loaded/read`, `thread/loaded/unload`

The server keeps one `SessionHandle` per loaded thread (`state.loaded`), each with its own workspace, queue, permission state, and turn state. Two methods expose that map to clients that run several sessions at once; both take a `threadId` that must name a loaded thread, or the request fails with `-32602` (`thread `…` is not loaded`).

**Reading a loaded session's live state.** `thread/loaded/read { threadId }` answers the metadata a session list renders:

```json
{ "threadId": "thr_0198…", "sessionId": "thr_0198…", "workspaceRoot": "/home/me/code/proj",
  "status": "running", "queuedPromptCount": 2, "model": "gpt-5.4-codex",
  "turnInProgress": true }
```

`workspaceRoot` is the session's canonical workspace directory (from the session's runtime state, not the startup folder), `status` is `"running"` while a turn is in progress and `"idle"` otherwise, `queuedPromptCount` counts the session's live message queue ("Up next"), and `model` is the thread's `provider/model` spec. `thread/loaded/list { }` stays the bare id list; `thread/read { threadId }` stays the stored thread and re-attaches to it.

**Unloading a loaded session.** `thread/loaded/unload { threadId }` interrupts a running turn, releases the session, and answers `{ "threadId": "thr_0198…", "unloaded": true }`. The rollout log and the state index stay on disk, so a later `thread/resume` restores the session in its stored workspace with its history; the method waits for the session's writer lease to clear, so a resume issued right after an unload cannot race it. A second unload of the same thread is `-32602`.

**Per-thread semantics of the existing methods.** `turn/start`, `turn/steer`, `turn/interrupt`, `turn/queue/list`, `turn/queue/edit`, `thread/revert`, `thread/snapshot/*`, `thread/context/read`, `thread/usage/read`, `thread/goal/*`, `thread/approvalPolicy/set`, `skills/reload`, and `thread/name/set` all resolve their `threadId` through the loaded map, so they act on that session alone; event frames carry the owning `threadId` in `params`, which a multi-session client routes on. A session's configuration comes from its own workspace: when a thread starts in a folder other than the backend's startup folder, the session adopts that folder's trust-gated `.tekvra/` settings, permission rules, instructions, skills, and commands, while the request's own mode and model still win.

## Policy Mapping & `configWarning` Disclosure

Tekvra intentionally omits local OS kernel process sandboxing (Landlock/seccomp/Seatbelt) and instead enforces safety via tree-sitter Bash AST command decomposition, permission modes (`Plan`, `Build`, `Auto`, `Yolo`), and folder trust:

| Codex `sandbox` / `sandboxPolicy` | Codex `approvalPolicy` / `approvalsReviewer` | Tekvra `PermissionMode` | Emits `configWarning` |
|---|---|---|---|
| `read-only` | Any | `Plan` | Yes |
| `workspace-write` | `untrusted` / `on-request` | `Build` | Yes |
| `workspace-write` | `never` or `auto_review` | `Auto` | Yes |
| `danger-full-access` | `never` | `Yolo` | No |

## Bidirectional Server Requests

During active turns, the server sends correlated JSON-RPC requests to the client and suspends tool execution until resolved:

- `item/commandExecution/requestApproval` (`accept` | `acceptForSession` | `decline` | `cancel`)
- `item/fileChange/requestApproval`
- `item/tool/requestUserInput`
- `mcpServer/elicitation/request`

### ACP `session/request_permission`

On every `SessionEvent::ApprovalRequested`, the ACP bridge sends a correlated `session/request_permission` request offering `allow_once`, `allow_always`, and `reject_once` options. Pending requests are tracked per JSON-RPC id; inbound client *response* frames (`{"id": ..., "result": ...}` with no `method`) resolve them:

- `{"outcome": {"outcome": "selected", "optionId": "allow_once"}}` approves once.
- `optionId: "allow_always"` approves with a project-lifetime grant.
- Any other outcome, a malformed result, `session/cancel`, or EOF **fails closed** with `Deny` (the approval task observes a dropped oneshot channel).

### Structured `diff` blocks

`ItemCompleted` events carrying `ToolOutput::Diff` emit `tool_call_update` notifications with `content: [{ "type": "diff", "path", "oldText", "newText" }]` (one per file, `kind: "edit"|"delete"`), driven by the `old_text`/`new_text` fields retained on `FileDiffEntry`.

### MCP progress

`notifications/progress` frames a server sends for an in-flight `tools/call` (matched by that call's `_meta.progressToken`) are forwarded as id-less `mcp/progress` notifications:

```json
{ "method": "mcp/progress", "params": { "threadId": "thr_…", "turnId": "turn_…", "server": "docs", "tool": "long_job", "progress": 2, "total": 3, "message": "indexing" } }
```

`progress` and `total` are numbers (`total` and `message` may be `null`). Updates are coalesced to at most one per 100 ms per call (the final value always arrives), the latest wins, and nothing is forwarded once the call or its turn completes; progress is never written to the rollout.
