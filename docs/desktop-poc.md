# Desktop Shell PoC Report (`tekvra-desktop`)

Throwaway-quality proof of concept behind openspec change `desktop-shell-poc-tauri-app-server`.
The code lives in `crates/tekvra-desktop/` (its own Cargo workspace, excluded from the root
workspace); this report is the deliverable that outlives the code.

## §1 Pinned versions and build prerequisites

Read from the registries when the PoC started (2026-11-30); this machine cannot reach
crates.io directly (TLS-level 403), so cargo resolves through the `rsproxy.cn` sparse
mirror configured in `~/.cargo/config.toml`. npm (`registry.npmjs.org`) is reachable.

| Component | Version | Source |
| --- | --- | --- |
| `tauri` (Rust) | 2.13.0 | rsproxy sparse index (`ta/ur/tauri`) |
| `tauri-build` (Rust) | 2.8.0 | rsproxy sparse index |
| `tauri-cli` (cargo) | 2.13.0 | `cargo install tauri-cli --locked` |
| `@tauri-apps/cli` (npm) | 2.13.0 | npm registry |
| `@tauri-apps/api` (npm) | ^2.13.0 | npm registry |
| `vite` | ^8.4.0 | npm registry |
| `typescript` | ^7.0.2 | npm registry |

Build prerequisites installed on this dev machine (Ubuntu 22.04):

- `libwebkit2gtk-4.1-dev` — pkg-config `webkit2gtk-4.1` reports **2.50.4**
- `libgtk-3-dev` — pkg-config `gtk+-3.0` reports **3.24.33**
- `libayatana-appindicator3-dev`, `librsvg2-dev`, `patchelf` — installed with the two above
- Node **v22.23.2**, npm present; `tauri-cli` 2.13.0 built via `cargo install --locked`

Crate layout note: the Tauri window code sits behind the crate's `shell` feature
(`default = ["shell"]`). The replay binary and the host protocol layer build with
`--no-default-features`, so headless tests run on a machine without WebKitGTK and the
P-D8 contingency (browser over loopback `ws://`) remains available without a rebuild
of the protocol layer.

## §2 The scripted replay sequence (`app-server-replay`)

`app-server-replay` is a second binary in the PoC crate. It speaks the same
newline-delimited JSON-RPC 2.0 surface as `tekvra app-server --listen stdio://` and
replays one fixed recorded session. It is the fixed input for the UI checklist (§3),
the headless tests (`cargo test`), and the latency measurement (§4).

Handshake and queries answered like the real server:

1. `initialize` → `{ codexHome, platformFamily, platformOs, userAgent }`; `initialized` marks the handshake done (domain methods before it fail with `-32600`).
2. `thread/start` → full CodexThread result plus `thread/started`, and a `configWarning` when the sandbox is not `danger-full-access` (mirrors the real policy mapping).
3. `thread/list` → `{ data: [thread] }`; `thread/resume { threadId }` → thread/start-shaped result; `model/list` → one `replay/tekvra-sim` entry.
4. `turn/interrupt { threadId }` → `{}`, and the running turn stops at its next step boundary with an interrupted `turn/completed`.
5. A second `turn/start` while a turn runs fails with `-32602` (the real server queues; the replay rejects — recorded as a deliberate model simplification).

Fixed turn sequence on `turn/start { threadId, input }` (ids use the turn number `N`,
`turn_replay_N` / `item_xN`):

1. `turn/started { threadId, turn { id, items: [], status: "inProgress" } }`
2. reasoning: `item/started` (`reasoning`, empty summary) → 3 × `item/reasoning/summaryTextDelta` → `item/completed` (summary filled)
3. assistant message: `item/started` (`agentMessage`, empty text) → 12 × `item/agentMessage/delta` → `item/completed` (full text)
4. command: `item/started` (`commandExecution`, empty command) → **`item/commandExecution/requestApproval` (suspends)** → on `accept`/`acceptForSession`: 8 × `item/commandExecution/outputDelta` + `item/completed` (`status: "completed"`, `aggregatedOutput`, `exitCode: 0`); on `decline`/`cancel`: `item/completed` with `status: "declined"` and no output
5. file change: `item/started` (`fileChange`) → **`item/fileChange/requestApproval` (suspends)** → on accept: `turn/diff/updated` (unified diff for `src/replay_demo.rs`) + `item/completed` (`changes[]` with `path`/`diff`/`kind`); on decline: `item/completed` `status: "declined"`, no diff
6. user input: **`item/tool/requestUserInput` (suspends)**, two questions (`q1`, `q2`) → answer `{ answers: { q1: { answers: ["…"] } } }` → confirmation card as an `item/completed` (`agentMessage`, "Replay answers: q1=…")
7. optional with `REPLAY_ELICIT=1`: `mcp/progress` (1/2) → **`mcpServer/elicitation/request` (suspends)** → `mcp/progress` (2/2) → `item/completed` ("Elicitation answered.")
8. `thread/tokenUsage/updated` × 2 (mid-turn, final)
9. `turn/completed { status: "completed" }`

Environment knobs (all optional):

| Variable | Default | Effect |
| --- | --- | --- |
| `REPLAY_DELAY_MS` | 25 | delay before the first delta of a turn (makes first-delta latency measurable) |
| `REPLAY_DELTA_DELAY_MS` | 5 | delay between consecutive deltas |
| `REPLAY_LONG=1` | — | long-run mode: 500 assistant deltas, 40 command output deltas (used for the host RSS measurement in §4) |
| `REPLAY_ELICIT=1` | — | adds the scripted elicitation step |

Acceptance decisions understood at both gates: `accept`, `acceptForSession`,
`decline`, `cancel`; anything else declines.

Replay simplifications versus the real server (deliberate, recorded here): a second
`turn/start` while a turn runs is rejected with `-32602` (the real server queues it);
completed turns are archived into the stored thread so `thread/resume` restores them
(the real server reads the rollout log); `item/started` for a command carries the
real server's empty-command stub, with the command text arriving in the approval
request and the completed item.

## §3 Acceptance checklists

### Pass 1 — replay backend (P-D5a)

**How it ran (deviation from the native window, see §7):** the same `app_server` host
module and the same frontend were served through the P-D8 loopback browser bridge
(`tekvra-desktop --bridge`, random token per launch) and driven end to end with Chrome
133 headless over the DevTools protocol (`/tmp/cdp-pass1.mjs`: real DOM clicks, real
key events, assertions on rendered state, screenshots). Parameters: `REPLAY_ELICIT=1`,
`REPLAY_DELTA_DELAY_MS=60` (so the interrupt lands mid-stream), `REPLAY_DELAY_MS=25`.

| # | Checklist item | Result |
| --- | --- | --- |
| 1 | Boot: sidebar lists the replay thread (`thread/list`) | PASS |
| 2 | Boot: status bar shows `connected` | PASS |
| 3 | First message starts a thread and renders the user bubble | PASS |
| 4 | `configWarning` card renders for the Build-mode sandbox mapping | PASS |
| 5 | Command approval dialog appears with the command, cwd, and reason | PASS |
| 6 | Approve (`accept`) → output deltas stream, card completes | PASS |
| 7 | File-change approval dialog appears | PASS |
| 8 | Approve (`acceptForSession`) → `turn/diff/updated` renders as a colored diff; completed item carries `src/replay_demo.rs` | PASS |
| 9 | User-input form appears | PASS |
| 10 | Form answer routed back; answer card echoes `q1=vanilla` | PASS |
| 11 | Status bar shows the thread model after `thread/start` | PASS |
| 12 | `mcp/progress` note renders (`1/2 indexing`) | PASS |
| 13 | Elicitation dialog appears for `replay-mcp` | PASS |
| 14 | Elicitation skip → "Elicitation answered." card | PASS |
| 15 | Status bar shows token usage (`tok 1700`) | PASS |
| 16 | Turn completion chip `completed` | PASS |
| 17 | Interrupt mid-turn → chip `interrupted`, nothing streams after | PASS |
| 18 | Decline path: command card `declined` | PASS |
| 19 | Decline path: no turn diff rendered for the declined turn | PASS |
| 20 | Decline path: no output stream for the declined command | PASS |
| 21 | Cancel on the file-change gate behaves like decline | PASS |
| 22 | Sidebar `thread/resume` restores the archived history | PASS |
| 23 | Every item kind renders in protocol order (reasoning → agent → command → file → input → elicitation → usage → completed) | PASS |
| 24 | Composer: Enter sends, Shift+Enter inserts a newline (key-event path exercised for Enter; Shift+Enter is the same handler's inverse branch) | PASS |

Result: **24/24**. Evidence: `docs/desktop-poc-shots/pass1-results.json`,
`pass1-command-approval.png` (dialog with all four decisions),
`pass1-completed-turn.png` (command card with output, file-change diff, status bar).

Two UI defects found and fixed during pass 1 (both real, both would have shipped):
`Sidebar.refresh` iterated the JSON-RPC *result object* instead of its `data` array
(`for…of` on `{data:[…]}` threw and the sidebar stayed empty), and the bridge's first
implementation consumed the HTTP upgrade request before handing the socket to
`tungstenite::accept`, so every WebSocket hung (fixed by routing on `peek`).

### Native window attempt (recorded for phase 2)

`cargo tauri dev`/direct launch on this dev machine: the window opens (1120×760), the
backend child is spawned, the three commands are registered, the event loop runs —
but the WebKitGTK view never paints (uniform white; the page's JS never executes;
no document request in the clean-cache case). A **zero-code minimal Tauri app**
(`/tmp/wry-min`: one window loading a static `http://127.0.0.1` page) is white in the
same way, so this is the environment (WebKitGTK 2.50.4 + this remote X session on
`:1`), not the PoC. Workarounds tried without effect: `WEBKIT_DISABLE_DMABUF_RENDERER=1`,
`WEBKIT_DISABLE_COMPOSITING_MODE=1`, `LIBGL_ALWAYS_SOFTWARE=1`,
`WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1`, `NO_AT_BRIDGE=1`, cache wipe. One
environment fix *was* needed and kept: the app must be given the session bus
(`DBUS_SESSION_BUS_ADDRESS`) or GTK stalls ~20 s before the window appears.
**Phase 2 must re-validate WebKitGTK rendering on real target hardware before
trusting the native path.**

Phase 2 resolved the white screen (details in §7 "Native window validation"): `:1` is
a GNOME session whose VT is inactive (`loginctl` reports `Active=no`; the GDM greeter
holds `tty1`), so Mutter pauses painting — the environment, not WebKitGTK or the PoC.
The same release binary paints end to end under a software-rendered X server.

### Pass 2 — real `tekvra` 0.1.1 binary (partial, via the same bridge)

Protocol level (`TEKVRA_BIN=<repo>/target/release/tekvra`): handshake ✓, `thread/list`
✓ (0 stored sessions, then 1 after the test), `thread/started` + `configWarning`
(read-only sandbox mapping) ✓, `thread/start` ✓ (`provider: openai`, `model:
gpt-5.4-codex`, `approvalPolicy: on-request`), `turn/start` accepted in 19 ms ✓,
`turn/started` → `turn/completed` ✓.

UI level: connected ✓, sidebar lists the real stored thread ✓, message sent → user
bubble ✓, turn chip `failed` (the binary has no provider credentials configured on
this machine, so the model turn fails fast) ✓, model/`configWarning` rendered ✓
(`docs/desktop-poc-shots/pass2-real-backend.png`).

**Blocked:** a real model turn needs a Tekvra provider configuration (none under
`~/.config/tekvra`; the shell env keys belong to other tools and were not repurposed).
The maintainer can run it in a browser after configuring Tekvra:
`TEKVRA_BIN=<repo>/target/release/tekvra crates/tekvra-desktop/target/release/tekvra-desktop --bridge`
and open the printed URL. Every gate/dialog path is already covered by pass 1 against
the scripted wire shapes, which mirror `tekvra-protocol`'s DTOs.

## §4 Measurements (P-D5a)

| Measurement | Method | Result |
| --- | --- | --- |
| First-delta latency, replay pass | 10 turns through the bridge; host-side `turn/start` send → first `item/agentMessage/delta` received by the shell; `REPLAY_DELAY_MS=25`, `REPLAY_DELTA_DELAY_MS=60` | p50 **283 ms** (275–287 ms). Scripted floor is 265 ms (25 + 3×60 reasoning deltas + 60 first agent delta), so the pipeline overhead is **≈18 ms** (UI → bridge → host → replay → host → bridge → UI, two process hops). |
| First-delta latency, real pass | — | **not measured** (no provider configured; `turn/start` itself was accepted in 19 ms). |
| Notification parity | One full scripted turn (elicitation on, all gates auto-answered) counted by the shell path and by a plain stdio client (`/tmp/stdio-parity.py`) | **40 == 40** notifications, same order (the replay test pins the order). |
| Host RSS after a long turn | `REPLAY_LONG=1` (500 assistant + 40 command-output deltas, 2 ms apart), `VmRSS` of the bridge process before/after | 44,032 kB → 45,056 kB (**+1,024 kB**; `VmHWM` 45,056 kB). The host is a pass-through relay; the transcript's memory lives in the browser (not measured). |
| Frontend bundle | `vite build` (`ui/dist`) | 28,252 B total: 20.6 KB JS (gzip 6.8 KB), 6.7 KB CSS (gzip 1.9 KB), 1.0 KB HTML. |
| Linux bundle | `cargo tauri build` | release binary **12.3 MB**; `.deb` **3.54 MiB**; AppImage failed in this environment (`linuxdeploy` error) — phase 2 should retry on a target machine. |

Not measured (would need the native window or a real model turn): WebKitGTK paint
latency, real-provider first-token latency.

## §5 Protocol gap audit (TUI-only capabilities)

Method surface read from `crates/tekvra-app-server/src/server.rs` (`dispatch_method`)
and the DTOs in `crates/tekvra-protocol/src/codex_v2.rs`.

| TUI capability | Protocol status | Covering method / proposed addition |
| --- | --- | --- |
| `todo_write` cards | **GAP (degraded)** — `ToolOutput::TodoList` exists in `tekvra-protocol`, but the forwarder's `completed_thread_item` maps it to the `_` arm and emits a plain `agentMessage`; `item/started` stubs it as a generic `commandExecution` tool call. No structured todo item reaches a client. | Carry it as a Codex-native `type: "dynamicToolCall"` item (`{ id, tool: "todo_write", arguments: { todos: [{ content, status, activeForm }] }, status, success }`) on `item/completed` — the v2 `ThreadItem` schema has no `todoList`, so a custom tag would break strict Codex clients; `item/started` keeps the generic stub (core reports only `tool_call`). Closed in phase 2. |
| `/queue` (mid-turn message queue: list, edit, reorder, cancel) | **GAP** — `turn/steer` injects a `Guide` input mid-turn but there is no way to list or manage `tekvra_core::queue::MessageQueue` from a client. (`turn/start` during a running turn is queued server-side.) | `turn/queue/list { threadId }` → `{ data: [{ id, text, enqueuedAt, state }] }`, `turn/queue/edit { threadId, edits: [{ id, op: "update"\|"remove"\|"move", … }] }`, plus a `turn/queue/updated` notification so a shell renders the queue live. |
| `!` shell blocks in the composer | Covered — `command/exec` (+ `write`/`resize`/`terminate`) gives an interactive PTY session; a one-shot block maps to a short session with the output rendered in the transcript. | `command/exec*` |
| `/context` (context-window composition overlay) | **GAP** — `thread/tokenUsage/updated` carries token counts, not the overlay's breakdown (`context_window`, frame snapshot, compaction threshold). | `thread/context/read { threadId }` → `{ windowTokens, used: { systemPrompt, tools, history, files, mcp }, compactionThreshold, remaining }`. |
| `/usage` (per-model token and cost totals) | Partial — tokens per thread arrive via `thread/tokenUsage/updated`; limits via `account/rateLimits/read`; no per-thread historical cost query. | `thread/usage/read { threadId }` → per-model totals and cost (the overlay's table). |
| `/permissions` (mode, approvals, grants; live toggle) | Partial — read via `config/read`, change via `config/value/write` and `thread/start` params; no mid-thread toggle. | `thread/approvalPolicy/set { threadId, approvalPolicy, sandbox }` for the live toggle. |
| `/memory` (view/edit the memory file) | **GAP** — no memory read/write method. | `memory/read { cwd }` → `{ path, content }`, `memory/write { path, content }` (workspace-scoped). |
| `/goal` (set a goal condition) | **GAP** — the TUI sends `SessionCommand::SetGoal`; no protocol method. | `thread/goal/set { threadId, condition }` + `turn/goal/updated` notification. |
| `/skill` (list/open skills) | Covered for listing — `skills/list` returns `name`, `description`, `path`; opening means reading the file at `path` (outside the protocol). | `skills/list` (a `skills/read { name }` would keep file access inside the protocol). |
| `/trust <status\|allow\|revoke>` (project trust) | Covered (config-backed) — writable through `config/value/write`; no dedicated method. | `config/read` / `config/value/write` |
| `/reload` (reload config, skills, MCP servers at runtime) | **GAP** — no reload method; a new `thread/start` picks up changes, running threads keep the old config. | `config/reload` → re-resolve config, reconnect MCP, refresh skills; emit `configWarning` / `skills/updated`. |
| `/mcp login` | Covered. | `mcpServer/oauth/login` |

Summary: 4 covered, 2 partial, 6 gaps (`todoList` item, queue management, context
breakdown, memory, goal, reload).

## §6 Dependency and license findings

- The PoC crate's `Cargo.lock` pins **410 packages** (Tauri 2.13 stack + the host/replay
  code's `serde`/`serde_json`/`tungstenite`). Root workspace lockfile untouched.
- `cargo deny check` in the crate with the root `deny.toml` copied to
  `crates/tekvra-desktop/deny.toml`: **advisories ok, bans ok** (`wildcards = "deny"`
  passes — no wildcard dependencies), **sources ok** (everything resolves through the
  crates.io mirror), **licenses FAILED** on five crates, all **MPL-2.0**:
  `cssparser 0.38.0`, `cssparser-macros 0.7.1`, `selectors 0.41.0`, `dtoa-short 0.3.5`,
  `option-ext 0.2.0`.
- Where they come from: `tauri-utils`' optional `html-manipulation` feature →
  `dom_query` → `selectors`/`cssparser`. That feature is enabled by `tauri-build`
  (build dependency) and by `tauri-codegen`/`tauri-macros` (proc-macro, compile time).
  The runtime `tauri` crate depends on `tauri-utils` with only `resources`; with the
  2024 edition's resolver these host-side features do not unify into the target build,
  so the MPL crates are compiled for the host (build script and proc-macro) and are
  **not linked into the shipped binary**. `cargo-deny` still reports them because it
  evaluates the whole lockfile graph.
  **Correction (phase 3, verified with `cargo tree -e no-dev,no-build,no-proc-macro`):**
  this holds for `cssparser`, `cssparser-macros`, `selectors`, and `dtoa-short`, but
  `option-ext 0.2.0` is reached at runtime through `tauri → dirs → dirs-sys` **and is
  linked**. The policy therefore admits it as a declared runtime exception (NOTICE.md).
- No feature flag removes them: `tauri-build` cannot work without `build-2`/`html-manipulation`.
- Phase-2 decision: add `MPL-2.0` to the allowlist (weak, file-level copyleft; the
  crates are unmodified build-time tools, compatible with the Apache-2.0 distribution)
  or keep the permissive-only policy and document a build-time exemption. Recommended:
  add it — any web-rendered shell stack carries the Servo HTML/CSS crates.

## §7 Deviations, open issues, and phase-2 recommendations

Deviations from the plan (all recorded above):

1. **Pass 1 ran through the P-D8 browser bridge, not the native window.** The native
   WebKitGTK view does not paint in this dev machine's X environment (verified with a
   zero-code minimal Tauri app). The bridge is the designed contingency: same host
   module, same UI, same protocol — only the transport differs (`WebSocket` to
   `127.0.0.1` with a per-launch token instead of Tauri IPC). The UI detects the
   transport automatically.
2. **The `shell` feature is gated** (`default = ["shell"]`), so the replay binary, the
   host layer, and the bridge build without WebKitGTK (`--no-default-features`); the
   headless tests run on a machine without the system packages.
3. **Replay simplifications** (rejects concurrent turns; archives turns for resume;
   empty command in `item/started`), listed in §2.
4. **`main.rs` takes `--bridge [--port]`** in addition to the native window.

Open issues:

- WebKitGTK rendering: **paint gate passed on software X11** (below); the GPU-backed
  session on this box is VT-inactive and could not be exercised, and the pass-1 dialogs
  still need a hand walk with real input on target hardware.
- A real model turn (pass 2's core) is unverified: no Tekvra provider configured here.
  The protocol-level and UI-level paths against the real binary work up to the
  provider call.
- `turn/start` sent immediately after `turn/completed` can hit the replay's
  `-32602 already running` teardown race; the UI shows the error. The real server
  queues, so this is replay-only, but the shell should disable the composer until the
  completion notification settles (phase-2 polish).

### Native window validation (phase-2 gate, 2026-11-30)

**Environment.** Ubuntu 22.04 (kernel 6.8.0-52), X11 via `Xvfb` 21.1 (software,
no GPU on the path; Mesa 23.2.1 llvmpipe, `LIBGL_ALWAYS_SOFTWARE=1`), `openbox` 3.6.1
as the window manager, GTK 3.24.33, WebKitGTK 4.1 (`libwebkit2gtk-4.1-0` 2.50.4),
`WEBKIT_DISABLE_DMABUF_RENDERER=1`, `GDK_BACKEND=x11`, the session bus exported.
Build: the archived crate's `target/release/tekvra-desktop` (assets embedded from
`ui/dist`) with `TEKVRA_BIN=target/debug/app-server-replay`, `REPLAY_ELICIT=1`,
`REPLAY_DELTA_DELAY_MS=60`, `REPLAY_DELAY_MS=25`. The machine has two NVIDIA RTX 4090 D
(driver 570.181) driving two real GNOME/Xorg sessions, none of which is active for this
user: `:1` (user `ubuntu`, `tty2`) is `Active=no` because the GDM greeter holds `tty1`.

**Procedure.** `Xvfb :77 -screen 0 1280x800x24 +extension GLX +render -ac`, `openbox`
on it, launch the binary, wait for the window, capture the root window with `xwd`.

**Result — paint: GO.** The native WebKitGTK view paints completely
(`docs/desktop-poc-shots/native-window-boot-xvfb.png`): dark theme, sidebar, status
bar `connected`, composer with the Send button. The page's JavaScript runs (the status
reaches `connected` only after the `initialize` handshake and `thread/list`), and the
replay child is spawned. The `:1` white screen recorded in §3 is therefore the inactive
VT, not a WebKitGTK or PoC defect.

**Findings.**

1. **Startup blocks ~25 s without a responding portal.** `tao` 0.38 builds a window
   without an explicit theme by asking `org.freedesktop.portal.Settings` for
   `color-scheme` (`platform_impl/linux/window.rs` → `portal::theme()`), a *blocking*
   D-Bus call (`dbus_pending_call_block`, 25 s default timeout). On this session bus
   no portal answers, so the window appears only after the timeout; this is the "~20 s
   GTK stall" noted in §3, misattributed there to the bus address. A desktop with a
   running `xdg-desktop-portal` returns instantly. Phase 3 should build the window with
   an explicit theme (`WebviewWindowBuilder::theme(Some(..))`), which short-circuits the
   lookup.
2. **WebKitGTK 2.50.4 ignores synthetic input under Xvfb.** Neither `xdotool` XTEST
   events nor `XSendEvent`-targeted keys/clicks reach a WebKit view (no caret, no text,
   no `:hover`), while the same events drive plain GTK widgets (`zenity --forms`) on the
   same server. Reproduced with a zero-Tauri `zenity --html` WebKit view
   (`native-webkit-input-probe-zenity.png`), so it is the environment's input path, not
   the PoC. `WEBKIT_DISABLE_COMPOSITING_MODE=1` changes nothing; `XInputExtension`
   cannot be disabled on `Xvfb`.
3. Consequently the pass-1 dialog walk (approve/decline, user-input form, elicitation)
   was **not** exercised by hand on this box; those paths remain covered by the bridge
   run in §3.

**Gate status.** Native rendering is a go on software X11; the GPU path (NVIDIA + real
Xorg) and the hand-walked dialog pass are still open. Task 8.1 of
`desktop-shell-phase2-protocol-gaps` stays open for a machine with an active desktop
session, where a human types into the window (or `WebKitWebDriver`/`tauri-driver` drives
it). The phase-3 proposal must cite this section.

Phase-2 recommendations (answers to design's open questions):

- **Keep the child process** for phase 2: process isolation, the ability to drive the
  shipped `tekvra` binary, and a measured ≈18 ms pipeline overhead are all in its
  favour; embedding `tekvra-app-server` as a library buys binary size and nothing the
  PoC measured needs.
- **Protocol additions before the shell is daily-usable**: the six gaps in §5, in
  priority order: `todoList` item, queue management, `/context` breakdown, `reload`,
  `memory`, `goal`.
- **Frontend**: the plain-DOM TS UI handled the scripted stream well (rAF batching
  kept deltas cheap); choose a framework in phase 2 only when rich Markdown,
  virtualization, and syntax highlighting arrive — the `types.ts` wire layer carries
  over unchanged.
- **Workspace and pipeline**: keep the crate out of the root workspace until the
  MPL-2.0 decision is made and the native webview is validated on target hardware;
  then either add it to the release pipeline or ship it on its own.
  **Status (phase 3, `desktop-shell-phase3-desktop-client`):** admitted as a root
  workspace member with empty default features (the root gates stay headless); the
  `shell` build, the bundled backend sidecar, and the per-platform smoke live in
  `desktop.yml`; MPL-2.0 is admitted through named `deny.toml` exceptions plus the
  runtime-graph check (`scripts/ci_check_mpl_runtime.py`).
- **Packaging**: `deb` bundles at 3.54 MiB; AppImage tooling (`linuxdeploy`) failed
  here and needs a target-machine retry; WebKitGTK 4.1 remains a runtime dependency
  (deb/rpm/Flatpak are the realistic Linux routes, as the design predicted).
- **Licenses**: add `MPL-2.0` to the allowlist (§6).

