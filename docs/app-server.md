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

- **Lifecycle**: `thread/start`, `thread/resume`, `thread/fork`, `thread/list`, `thread/loaded/list`, `thread/read`, `thread/archive`, `thread/unarchive`, `thread/rollback`, `thread/compact/start` (queues `SessionCommand::Compact` on the loaded thread; forwarded compaction events report completion), `thread/name/set`
- **Forking at a turn**: `thread/fork { threadId, lastTurnId? }` copies the conversation through `lastTurnId` (a turn id or its 1-based number; omitted = the whole session) into a new parent-linked thread with the kept turns' snapshots; an unknown turn, an out-of-range number, or an unknown `threadId` is `-32602` with the cause in the message, never an empty thread.
- **Turns & Review**: `turn/start`, `turn/steer` (mapped onto non-destructive `Guide` delivery), `turn/interrupt`, `review/start`; a `turn/start` sent while a turn runs is queued (bounded 32 prompts × 16 KiB), runs one prompt per turn boundary after the current turn, and is held after `turn/interrupt` until the host sends it again
- **Interactive PTY**: `command/exec`, `command/exec/write`, `command/exec/resize`, `command/exec/terminate`
- **Discovery & Config**: `model/list`, `modelProvider/list`, `skills/list`, `mcpServerStatus/list` (per server: `authStatus` — `unsupported` for `stdio` servers, `bearerToken` for `bearer_token_env_var` servers, `oAuth` when `tekvra mcp login` credentials are stored, `notLoggedIn` when the server answered `401` without credentials; `tools` as a name-keyed map (each entry carries the server-declared, size-bounded `title`, `annotations`, and `outputSchema` when the server sent them; hints are display data only) plus `resources`, `resourceTemplates`, and `prompts` arrays filled from the live catalogs — `resources[]` = `{uri, name, description, mimeType, size}`, `resourceTemplates[]` = `{uriTemplate, name, description, mimeType}`, `prompts[]` = `{name, description, arguments}`; `[]` for tools-only servers), `config/read`, `config/value/write`, `config/batchWrite`, `account/read`, `account/login/start`, `account/logout`, `account/rateLimits/read` (live multi-account quota snapshot from the active driver: `rateLimits.primaryWindow.remainingRatio`/`usedPercent`, `spendControlReached`, and per-account `accounts[]` rows without tokens; deterministic test drivers report an empty pool), `fuzzyFileSearch`
- **MCP sign-in**: `mcpServer/oauth/login` (params `{ name, scopes?, timeoutSecs? }`, default timeout 300 s) runs the OAuth flow against the running server and answers `{ authorizationUrl, loginId }` as soon as the URL exists — the connection keeps serving while the browser is open — then emits `mcpServer/oauthLogin/completed` `{ name, success, error, loginId }` on the calling connection; after `success: true`, `mcpServerStatus/list` reports `oAuth` with the server's tools. An unknown server, a failing discovery, or malformed params (`-32602`) fail the request with no notification; a denied sign-in reports `success: false` with `error` and changes nothing.

## Headless Runs

The run-limit and tool-scope flags (`--max-turns`, `--allowed-tools`, `--disallowed-tools`) belong to `tekvra exec` and `resume`/`fork --prompt` (`--print` does not gain them); the app-server and `acp` protocol servers do not expose them — their clients bound turns themselves. The final `{"type":"result",…}` record is likewise a CLI-runner feature (see `docs/usage-and-cost.md`), not a protocol message.

## Account Semantics

`account/login/start` runs the same browser loopback PKCE (`S256`) flow as `tekvra auth login openai`: once the loopback listener is bound it answers `{ type: "chatgpt", loginId, authUrl }`, and the connection keeps serving while the browser is open (the server never opens a browser itself). When the redirect completes, the credential is stored as `openai:default` and the calling connection receives `account/login/completed` `{ loginId, success, error }` — `success: false` with a non-empty `error` for a denied redirect, a mismatched `state`, or no callback within `timeoutSecs` (default 300, a positive integer). A request that cannot produce an authorization URL fails with a JSON-RPC error and sends no notification. `type: "apiKey"` (or a bare `apiKey`) stores the key synchronously and answers `{ type: "apiKey" }` with no notification. Any other provider, `type: "chatgptDeviceCode"`, or contradictory parameters returns `-32602` naming the CLI command to run (`tekvra auth login <provider>` / `--device-code`).

`account/read` reports only facts the credential store holds: `account: null` when there is no OpenAI credential and no `OPENAI_API_KEY`; `{ type: "apiKey" }` for an environment key or a stored bare API key; and `{ type: "chatgpt", email: null, planType }` for a stored OAuth credential, where `planType` is the plan recorded at login and `"unknown"` otherwise. It never invents an email or a plan.

`account/logout` reports a credential-store write failure as `-32603` carrying the I/O message instead of returning success; removing an account that is not stored stays an idempotent `{}`.

## Config Write Semantics

`config/value/write` and `config/batchWrite` persist every TOML value type: JSON strings, booleans, integers, floats, arrays, and objects (written as inline tables, recursively). A batch applies all edits to one `tekvra.toml` document, validates the result through the config loader, and then replaces the file through a sibling temporary file and `rename`, so its comments and ordering survive and it keeps its permissions (`0600` for a newly created file). A `null`/unsupported value, a value the loader rejects, a batch item without `keyPath`, or an unknown `mergeStrategy` returns `-32602` naming the key and leaves the file unchanged; I/O failures return `-32603`, and `status` is never `"ok"` for a failed write. `mergeStrategy: "replace"` (the default when omitted) sets the value at `keyPath`; `"upsert"` merges an object value into the table already at `keyPath` (new keys win, existing keys stay) and otherwise behaves like `replace`.

Only `model` is applied live: after a successful write, `config/read` reports the new model and threads started afterwards use it unless the request names a model. Every other key is persisted only and takes effect after `tekvra app-server` restarts.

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
