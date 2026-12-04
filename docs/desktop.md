# Tekvra Desktop

Tekvra Desktop is a native client for the tekvra agent. It is a Tauri shell
(`crates/tekvra-desktop`) around the same `tekvra app-server --listen stdio://`
Codex v2 JSON-RPC protocol that `docs/app-server.md` documents, with the real agent
shipped as a bundled sidecar so the app works without any environment setup.

The shell speaks to exactly one backend process per window:

- A native window (dark theme) with a transcript, a composer, a thread sidebar, a
  status bar, and dialogs for the workspace picker, settings, the queue, and the
  inspectors.
- The backend is started by the shell on launch. The sidecar `tekvra` binary beside
  the shell is the default (`bundle.externalBin` in `tauri.conf.json`); the working
  directory of the shell process is the workspace, so launching the app from a
  project folder terminal starts that project's session.
- If the backend exits, the shell shows the cause in the status bar and an error
  card and can restart it in place; the composer is disabled while disconnected.

## 1. Install a prebuilt release

Release assets are named `tekvra-desktop-v<version>-<target>.<ext>` with a `.sha256`
sidecar next to each file; verify with `sha256sum -c tekvra-desktop-<file>.sha256`
before installing.

| Platform | Target | Installer |
| --- | --- | --- |
| Linux x64 | `x86_64-unknown-linux-gnu` | `.deb` |
| Linux arm64 | `aarch64-unknown-linux-gnu` | `.deb` |
| macOS Intel | `x86_64-apple-darwin` | `.dmg` |
| macOS Apple Silicon | `aarch64-apple-darwin` | `.dmg` |
| Windows x64 | `x86_64-pc-windows-msvc` | `.msi` or NSIS `-setup.exe` |
| Windows arm64 | `aarch64-pc-windows-msvc` | `.msi` or NSIS `-setup.exe` |

### Linux (deb)

```bash
sha256sum -c tekvra-desktop-v0.1.1-x86_64-unknown-linux-gnu.deb.sha256
sudo apt-get install -y ./tekvra-desktop-v0.1.1-x86_64-unknown-linux-gnu.deb
```

The deb declares `Depends: libwebkit2gtk-4.1-0, libgtk-3-0`, so `apt-get install`
pulls the WebKitGTK 4.1 runtime from your distribution. If your distribution has no
WebKitGTK 4.1 package (Debian 11, Ubuntu 20.04), install the 4.0 runtime
(`libwebkit2gtk-4.0-0`) or pick a newer distribution. Launch "Tekvra Desktop" from
the application menu, or run `tekvra-desktop`. On a machine with no GPU, set
`WEBKIT_DISABLE_COMPOSITING_MODE=1` if rendering stalls.

### macOS (dmg)

Open the `.dmg` and drag `Tekvra Desktop.app` to Applications. The bundle is not
notarized: on first launch, right-click the app and choose **Open** (or run
`xattr -d com.apple.quarantine "/Applications/Tekvra Desktop.app"` once).

### Windows (msi or nsis)

Double-click the `.msi` (or the `<name>-setup.exe` NSIS installer; use `/S` for a
silent install). The installers are unsigned, so SmartScreen may warn — choose
**More info → Run anyway**. Both install per-user (no UAC prompt) to
`%LOCALAPPDATA%\Tekvra Desktop\`, which holds `tekvra-desktop.exe` and the
`tekvra.exe` sidecar. Launch "Tekvra Desktop" from the Start menu; WebView2 ships
with Windows 11 and current Windows 10.

## 2. First launch and the bundled backend

No configuration is needed to open the app: the shell finds the sidecar beside
itself and starts it. Before a turn can do real work, the backend needs a provider
(see below); until then, the connection indicator stays `connected` but turns fail
with the backend's provider error.

Point the shell at a different backend binary with the `TEKVRA_BIN` environment
variable (a `tekvra app-server` binary, or the scripted `app-server-replay` demo
backend). The resolution order is:

1. `TEKVRA_BIN`, when it points at a file (a missing file is an error card, not a
   silent fallback).
2. `tekvra` (`.exe` on Windows) beside the running shell — the bundled sidecar.
3. `target/release/tekvra` for a `cargo` dev layout.
4. `tekvra` on `PATH`.

On Windows, `setx TEKVRA_BIN <path>` persists the override for future processes;
set it before the first launch, and re-check after an upgrade over the same
directory.

## 3. Workspaces and trust

- The workspace picker (native folder dialog, or a recent-folder list persisted
  through the backend's `config/value/write`) sets the working directory of new
  threads. The active workspace shows in the title bar and the status bar.
- A folder you have never trusted shows a trust prompt; the shell applies trust
  through `project/trust/set`, matching the CLI's `tekvra trust` rules. An
  untrusted project withholds its `.tekvra/` configuration exactly as the CLI does.

## 4. The window

| Surface | What it does |
| --- | --- |
| Sidebar | Thread list, new thread, resume (`thread/resume` restores history before new turns), rename (`thread/name/set`), archive (`thread/archive`). |
| Transcript | Streamed Markdown with syntax-highlighted code blocks, todo cards for `dynamicToolCall`, plan updates, and a windowed view that caps mounted turns (60) while keeping the composer responsive on long streams. |
| Composer | Send prompts and queue them mid-turn; the queue panel edits, reorders, holds, releases, and drains queued prompts at the turn boundary, mirroring the TUI's `/queue`. |
| Status bar | Connection state, active model and approval policy, live queue count, token/cost telemetry from `thread/usage/read`, and a Changes toggle that opens the review column. |
| Changes column | Every file the open session's turns mutated, with added/removed line counts and the turn that last changed it (`thread/snapshot/list`, rebuilt whenever a turn completes or a thread resumes), a side-by-side diff reader for the selected path (pre-image vs current content, `thread/snapshot/read`), and a per-turn rewind action with a preview of the affected paths and a scope choice (`thread/revert`). |
| Inspectors | Context frame, usage ledger, goal, memory, and skills overlays (`thread/context/read` and friends); thread-bound views prompt you to open a thread first. |
| Settings | Account state and OAuth sign-in, provider API keys, default model, and per-thread model and approval policy. |

Approvals appear in the transcript as cards; the legacy-elicit surfaces behave like
the TUI's modals.

### The changes column and its store

The review column reads the session's snapshot store through three app-server
methods: `thread/snapshot/list` (one manifest per mutating turn, with the per-path
pre-image digests), `thread/snapshot/read` (one path's unified diff against its
current workspace content), and `thread/revert` (selector plus `conversation` or
`conversationAndFiles`). The store is append-only, so a reverted turn keeps its
manifest; the client therefore bounds the listing to the turns the conversation
still holds, read through `thread/read`. A revert restores the pre-image files,
rewinds the conversation, and keeps the abandoned branch session id; the transcript
records the boundary. The rewind buttons are disabled while a turn runs, and the
dialog surfaces a refused revert (an unmatched selector, a storage failure) as error
text that changes nothing.

The UI's pure state keeps `npm run test:unit` (`node --test tests/*.test.ts` in
`crates/tekvra-desktop/ui`) covering those rules, and `tekvra-desktop --bridge`
runs the same surface headless for the checklists.

## 5. Settings, accounts, and providers

- Sign in per provider from Settings (browser loopback OAuth), or paste an API key
  there. The key is written to the providers config (`providers.toml`), and the
  OAuth credentials file is `~/.local/share/tekvra/credentials.json` with mode
  `0600`.
- Global config lives under `~/.config/tekvra/` (`tekvra.toml`, `providers.toml`)
  and follows the same rules as the CLI — see `docs/configuration.md` and
  `docs/providers.md` for the file formats.
- The app itself ships no model catalog: the model list comes from the backend
  (`model/list`), and the default model plus per-thread choices go through the
  settings surface.

## 6. Run and build from source

Prerequisites: the Rust toolchain pinned by `rust-toolchain.toml` (1.99.0), Node 22,
and on Linux the WebKitGTK development packages
(`libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev
patchelf`). macOS needs Xcode command-line tools; Windows needs the MSVC
build tools and the WebView2 runtime (preinstalled on current Windows).

```bash
# From the repository root, build and stage the bundled backend sidecar.
cargo build --locked --profile release-lto --bin tekvra --target <triple>
scripts/desktop_stage_sidecar.sh <triple>            # stages binaries/tekvra-<triple>

# From crates/tekvra-desktop, build the installers (requires the staged sidecar).
cargo tauri build --ci --target <triple> -- --features shell --locked

# Dev loop (frontend hot reload through vite on :5179).
cargo tauri dev --target <triple>
```

The staged sidecar is required before any `--features shell` build or test;
`tauri-build` refuses to run without it. `bundle.targets` covers `deb`, `dmg`,
`nsis`, and `msi`, so `cargo tauri build` produces every installer its host
platform supports.

The crate also builds `app-server-replay`, a scripted backend that replays one
fixed session over the same protocol (documented in `docs/desktop-poc.md` §2). It
is the demo partner for shell builds without a provider:

```bash
REPLAY_ELICIT=1 REPLAY_DELTA_DELAY_MS=60 \
  TEKVRA_BIN=<path-to>/app-server-replay tekvra-desktop
```

`tekvra-desktop --bridge [--port N]` runs the same protocol layer headless behind a
loopback WebSocket with a per-launch token, which is how the browser-driven
checklists exercise the shell without a display server.

## 7. Known limits

- The installers are unsigned: macOS Gatekeeper and Windows SmartScreen warnings
  are expected on first launch.
- On Linux the app depends on a WebKitGTK 4.1 runtime from your distribution; it
  runs software-rendered when no GPU is present.
- The window is single-instance by convention; the Rust side tolerates many
  backends but the UI drives one per window.
- macOS `.dmg` bundles carry no notarization ticket, so updates require the
  same first-launch exception as the initial install.