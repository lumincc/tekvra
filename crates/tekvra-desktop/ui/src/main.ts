// Bootstrap and wiring: layout, the inbound-frame fan-out, thread lifecycle
// (thread/start on first message, turn/start per message), and startup-error display.
// Connection state is host-owned (design D4): the boot query seeds it and every
// later `connection` frame updates the indicator, the composer gate, and the
// transcript's disconnected marker.

import { ChangesPane } from "./changes";
import { Composer } from "./composer";
import { Dialogs } from "./dialogs";
import { el } from "./dom";
import { Inspectors } from "./inspectors";
import { QueuePanel } from "./queue";
import { RpcClient } from "./rpc";
import { Settings } from "./settings";
import { Sidebar } from "./sidebar";
import { StatusBar } from "./statusbar";
import { Transcript } from "./transcript";
import { Workspace } from "./workspace";
import type { ConnectionEvent, InboundMsg, ThreadStartResult } from "./types";

const app = document.querySelector<HTMLDivElement>("#app");
if (!app) throw new Error("#app missing");

// Layout: sidebar | (transcript, status bar, composer) + dialog overlay.
const sidebarEl = el("aside", { class: "sidebar", id: "sidebar" });
const transcriptEl = el("div", { class: "transcript", id: "transcript" });
const statusEl = el("footer", { class: "statusbar", id: "statusbar" });
const composerEl = el("footer", { class: "composer", id: "composer" });
const overlay = el("div", { class: "dialog-overlay hidden", id: "dialog-overlay" });
// Client-initiated modals (settings, workspace) stack above the server-request dialogs
// so opening one never clobbers a pending approval or question.
const clientOverlay = el("div", { class: "dialog-overlay hidden", id: "client-overlay" });
const main = el("main", { class: "main" }, transcriptEl, statusEl, composerEl);
// Phase 4 review column: the changes view, the side-by-side diff reader, and the per-turn
// revert action for the open session. It toggles beside the transcript, never over it.
const changesEl = el("aside", { class: "changes hidden", id: "changes" });
app.replaceChildren(sidebarEl, main, changesEl, overlay, clientOverlay);

const rpc = new RpcClient();
const transcript = new Transcript(transcriptEl);
const status = new StatusBar(statusEl, rpc);
const dialogs = new Dialogs(overlay, rpc);

let activeThreadId: string | null = null;
let workspaceCwd: string | null = null;
let threadApprovalPolicy: string | Record<string, unknown> | null = null;
let threadModel: { model: string; provider: string } | null = null;

/** Status-bar model cell: the per-thread override over the thread's default model. */
function refreshModelCell(): void {
  status.setModel(threadModel?.model ?? "", threadModel?.provider ?? "");
  status.setModelOverride(composer.nextModelOverride());
}

/** Resolved by `applyConnection`; `waitConnected` awaits the next outcome. */
let connectedWaiters: Array<(ok: boolean) => void> = [];

/** One place applies a connection event so the boot query and frames stay consistent. */
function applyConnection(event: ConnectionEvent): void {
  status.setConnection(event);
  composer.setEnabled(event.state === "connected", event.cause);
  if (event.state === "connected") {
    for (const waiter of connectedWaiters.splice(0)) waiter(true);
  } else if (event.state === "disconnected") {
    for (const waiter of connectedWaiters.splice(0)) waiter(false);
    composer.setRunning(false);
    transcript.markDisconnected();
    dialogs.closeAll();
  }
}

/**
 * Resolves with the NEXT connection outcome (`false` on disconnect or timeout).
 * It never trusts the current state: a restart from a connected backend must wait
 * for the fresh `connected` frame, or follow-up requests race the respawn.
 */
function waitConnected(timeoutMs = 30000): Promise<boolean> {
  return new Promise((resolve) => {
    let settled = false;
    const waiter = (ok: boolean): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(ok);
    };
    const timer = setTimeout(() => waiter(false), timeoutMs);
    connectedWaiters.push(waiter);
  });
}

/** The active workspace shows in the status bar and both window titles (design D5). */
function showWorkspace(cwd: string): void {
  workspaceCwd = cwd;
  status.setWorkspace(cwd);
  const title = `Tekvra — ${cwd}`;
  document.title = title;
  void rpc.setTitle(title);
}

function showError(message: string): void {
  transcript.handle({
    kind: "notification",
    method: "turn/refused",
    params: { reason: message },
  });
}

const sidebar = new Sidebar(sidebarEl, rpc, clientOverlay, {
  onThreadResumed: (thread, result) => {
    activeThreadId = thread.id;
    transcript.restoreThread(thread);
    // A resumed session rebuilds its changes view from the snapshot manifests.
    changes.setThread(thread.id);
    showWorkspace(result.cwd);
    threadModel = { model: result.model, provider: result.modelProvider };
    threadApprovalPolicy = result.approvalPolicy;
    refreshModelCell();
    status.setMode(result.approvalPolicy);
    composer.focus();
  },
  onNewThreadSelected: () => {
    activeThreadId = null;
    // A fresh thread starts with a clean transcript; the old thread's items
    // must not bleed into the next send.
    transcript.reset();
    changes.setThread(null);
    threadApprovalPolicy = null;
    threadModel = null;
    status.setModel("—", "—");
    status.setMode("—");
    composer.focus();
  },
  onError: showError,
});

const composer = new Composer(composerEl, rpc, {
  activeThreadId: () => activeThreadId,
  onSend: (text) => void send(text),
  onError: showError,
});

// Changes pane (phase 4): live file-change items, a store-driven rebuild on turn completion
// and resume, and the revert preview/confirmation over `thread/revert`.
const changes = new ChangesPane(changesEl, {
  rpc,
  overlay: clientOverlay,
  activeThreadId: () => activeThreadId,
  isRunning: () => composer.isRunning,
  onRevertBoundary: (note) => transcript.boundaryNote(note),
  onError: showError,
});

// Workspace picking restarts the backend in the chosen folder (design D5); new threads
// then run there and stored threads resume in their stored workspace.
const workspace = new Workspace(
  {
    rpc,
    onRestartStarted: () => {
      activeThreadId = null;
      transcript.reset();
    },
    onWorkspaceActive: (cwd) => {
      activeThreadId = null;
      showWorkspace(cwd);
      status.setModel("—", "—");
      status.setMode("—");
      void sidebar.refresh();
      composer.focus();
    },
    waitConnected,
    onError: showError,
  },
  clientOverlay,
);
// Queue panel (task 6.4): live over turn/queue/*; the status bar mirrors the count.
const queuePanel = new QueuePanel({ rpc, onError: showError }, clientOverlay);
status.setQueueClickHandler(() => queuePanel.open());

// Inspectors (task 6.5): context, usage, goal, memory, and skills views.
const inspectors = new Inspectors({ rpc, activeThreadId: () => activeThreadId }, clientOverlay);
status.setInspectClickHandler(() => inspectors.open());

// Settings (design D5): every field writes through the protocol; per-thread overrides
// go straight to the composer (`turn/start { model }`) and the loaded thread.
const settings = new Settings(
  {
    rpc,
    activeThreadId: () => activeThreadId,
    currentModelOverride: () => composer.nextModelOverride(),
    currentApprovalPolicy: () => threadApprovalPolicy,
    onModelOverride: (model) => {
      composer.setNextModel(model);
      refreshModelCell();
    },
    onApprovalPolicy: (policy) => {
      threadApprovalPolicy = policy;
      status.setMode(policy);
    },
    onError: showError,
  },
  clientOverlay,
);
status.setWorkspaceClickHandler(() => workspace.open(workspaceCwd));
status.setSettingsClickHandler(() => void settings.open());
// The review column toggles beside the transcript; the status cell carries the live count.
status.setChangesClickHandler(() => {
  const open = changesEl.classList.toggle("hidden");
  app.classList.toggle("changes-open", !open);
  if (!open) changes.setThread(activeThreadId);
});

async function send(text: string): Promise<void> {
  if (!status.canSend()) {
    showError("backend is not connected; reconnect to send");
    return;
  }
  transcript.addUserMessage(text);
  try {
    if (!activeThreadId) {
      const params: Record<string, unknown> = { sandbox: "workspace-write" };
      if (workspaceCwd) params.cwd = workspaceCwd;
      const start = (await rpc.request("thread/start", params)) as ThreadStartResult;
      activeThreadId = start.thread.id;
      changes.setThread(start.thread.id);
      sidebar.setActiveThread(start.thread);
      showWorkspace(start.cwd);
      threadModel = { model: start.model, provider: start.modelProvider };
      threadApprovalPolicy = start.approvalPolicy;
      refreshModelCell();
      status.setMode(start.approvalPolicy);
    }
    const params: Record<string, unknown> = {
      threadId: activeThreadId,
      input: [{ type: "text", text }],
    };
    const override = composer.nextModelOverride();
    if (override) params.model = override;
    await rpc.request("turn/start", params);
  } catch (err) {
    showError(String(err));
  }
}

rpc.addListener((msg: InboundMsg) => {
  if (msg.kind === "serverRequest") {
    dialogs.handleServerRequest(msg);
    return;
  }
  if (msg.kind === "connection") {
    applyConnection({
      kind: "connection",
      state: msg.state ?? "disconnected",
      cause: msg.cause,
    });
    return;
  }

  // Notification frame: the transcript renders protocol order; the status bar
  // consumes usage separately and the changes pane watches file-change items.
  transcript.handle(msg);
  changes.applyNotification(msg);
  if (msg.method === "thread/tokenUsage/updated") {
    const params = (msg.params ?? {}) as { tokenUsage?: Parameters<StatusBar["setUsage"]>[0] };
    if (params.tokenUsage) status.setUsage(params.tokenUsage);
  }
  if (msg.method === "turn/started") {
    composer.setRunning(true);
  }
  if (msg.method === "turn/completed") {
    composer.setRunning(false);
  }
  if (msg.method === "turn/queue/updated") {
    const params = (msg.params ?? {}) as { items?: unknown[] };
    status.setQueueCount(params.items?.length ?? 0);
  }
});

void (async () => {
  await rpc.initialized();
  applyConnection(await rpc.connection());
  await sidebar.refresh();
  await workspace.refresh();
  composer.focus();
  // Headless checklist hook: the windowed-rendering scenario drives the same
  // notification path the backend uses.
  (window as unknown as Record<string, unknown>).__transcript = transcript;
  (window as unknown as Record<string, unknown>).__changes = changes;
  (window as unknown as Record<string, unknown>).__booted = true;
})();
