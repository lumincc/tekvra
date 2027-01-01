// Bootstrap and wiring: layout, the inbound-frame fan-out, and the multi-session shell
// (phase 5). Each session owns its transcript, its dialog overlay, and its changes column;
// the status bar, composer, and queue inspector render whichever session is active.
// Connection state is host-owned (design D4): the boot query seeds it and every later
// `connection` frame updates the indicator, the composer gate, and the active
// transcript's disconnected marker.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { aimachipDownloadStatus, type AimachipDownloadPayload } from "./aimachip_download";
import { ChangesPane } from "./changes";
import { Composer } from "./composer";
import { Dialogs } from "./dialogs";
import { el } from "./dom";
import { FirmwareController } from "./firmware_controller";
import { loadDraft, saveDraft } from "./firmware_agent";
import { Inspectors } from "./inspectors";
import { QueuePanel } from "./queue";
import { RpcClient } from "./rpc";
import { SessionStore, type SessionSurfaces } from "./sessionstore";
import { Settings } from "./settings";
import { Sidebar } from "./sidebar";
import { StatusBar } from "./statusbar";
import { Transcript } from "./transcript";
import { Workspace } from "./workspace";
import type { CodexThread, ConnectionEvent, InboundMsg, ThreadStartResult } from "./types";

const found = document.querySelector<HTMLDivElement>("#app");
if (!found) throw new Error("#app missing");
const app: HTMLDivElement = found;

// Layout: sidebar | per-session transcripts, status bar, composer + per-session column and
// dialog hosts (`.session-hosts` is `display: contents`, so a session's changes column
// takes the third grid slot and its overlays float above everything).
const sidebarEl = el("aside", { class: "sidebar", id: "sidebar" });
const mainEl = el("main", { class: "main" });
const statusEl = el("footer", { class: "statusbar", id: "statusbar" });
const composerEl = el("footer", { class: "composer", id: "composer" });
const mainColumn = el("div", { class: "main-column" }, mainEl, statusEl, composerEl);
const sessionHosts = el("div", { class: "session-hosts" });
// Client-initiated modals (settings, workspace) stack above the server-request dialogs
// so opening one never clobbers a pending approval or question.
const clientOverlay = el("div", { class: "dialog-overlay hidden", id: "client-overlay" });
// The empty "new session" transcript: the state between closing the last session and the
// next send, so the composer always has somewhere to speak.
const emptyTranscriptHost = el("div", { class: "transcript", id: "transcript" });
// Tests is the record: one panel beside the transcripts, rendered from the
// same run store chat drives. `tests-open` on #app swaps the transcript
// area for it; `tests-detail-open` adds the 340px detail slot.
const testsHost = el("div", { class: "tests-host hidden", id: "tests" });
const testsDetailHost = el("aside", { class: "tests-detail-host hidden", id: "tests-detail" });
mainEl.replaceChildren(emptyTranscriptHost, testsHost);
sessionHosts.append(testsDetailHost);
let testsViewActive = false;
function showView(view: "chat" | "tests"): void {
  testsViewActive = view === "tests";
  app.classList.toggle("tests-open", testsViewActive);
  testsHost.classList.toggle("hidden", !testsViewActive);
  if (testsViewActive) firmware?.renderTests();
}
app.replaceChildren(sidebarEl, mainColumn, sessionHosts, clientOverlay);

const rpc = new RpcClient();
const emptyTranscript = new Transcript(emptyTranscriptHost);
const status = new StatusBar(statusEl, rpc);
const composer = new Composer(composerEl, rpc, {
  activeThreadId: () => sessions.activeThreadId(),
  onSend: (text) => void send(text),
  onError: (message) => showError(message),
  onDraftChanged: (text) => {
    // The composer shows the active session, so every keystroke is that session's draft.
    const session = sessions.active();
    if (session) {
      session.draft = text;
      try {
        saveDraft(localStorage, session.threadId as string, text);
      } catch {
        // Storage unavailable: the in-memory draft still survives session switches.
      }
    }
  },
});

/** The surfaces the active session owns, kept beside the store so routing can reach them. */
interface SessionParts {
  surfaces: SessionSurfaces;
  transcript: Transcript;
  dialogs: Dialogs;
  changes: ChangesPane;
}
const parts = new Map<string, SessionParts>();

let inspectorKind: string | null = null;
const inspectors = new Inspectors(
  {
    rpc,
    activeThreadId: () => sessions.activeThreadId(),
    onOpen: (kind) => {
      inspectorKind = kind;
      const session = sessions.active();
      if (session) session.inspector = kind;
    },
  },
  clientOverlay,
);

const queuePanel = new QueuePanel({ rpc, onError: (message) => showError(message) }, clientOverlay);

const sessions = new SessionStore({
  onActivated: (session) => {
    if (!session) {
      // The empty state: the composer starts a new thread and no surface is shown.
      emptyTranscriptHost.classList.remove("hidden");
      emptyTranscript.reset();
      status.setModel("—", "—");
      status.setModelOverride(null);
      status.setMode("—");
      status.setQueueCount(0);
      composer.setRunning(false);
      inspectorKind = null;
      app.classList.remove("changes-open");
      return;
    }
    emptyTranscriptHost.classList.add("hidden");
    const part = parts.get(session.threadId as string);
    if (!part) return;
    composer.setDraft(session.draft);
    composer.setRunning(session.status === "running");
    status.setModel(session.model, session.modelProvider);
    status.setModelOverride(session.nextModelOverride);
    status.setMode(session.approvalPolicy ?? "—");
    status.setQueueCount(session.queuedCount);
    showWorkspace(session.cwd);
    composer.focus();
    // A session's changes column and inspector travel with it: switching back restores
    // what the session had open instead of resetting the shared surfaces.
    setChangesOpen(session, session.changesOpen);
    if (session.inspector) void inspectors.open(session.inspector);
  },
  onClosed: (removed) => {
    parts.delete(removed.threadId as string);
    showWorkspace(sessions.active()?.cwd ?? "");
  },
  onUnknownThread: (threadId) => {
    showError(`ignored frames for thread ${threadId}: it is no longer loaded`);
  },
  onOrphanServerRequest: (id) => {
    // The session that owed this answer is gone; decline so the backend's suspended
    // tool call is released instead of waiting on a client that no longer listens.
    void rpc.respond(id, { decision: "decline" });
  },
});

/** Shows or hides a session's changes column, keeping the third grid slot in step. */
function setChangesOpen(session: SessionSurfaces, open: boolean): void {
  session.changesOpen = open;
  session.changesHost.classList.toggle("hidden", !open);
  app.classList.toggle("changes-open", open);
  if (open) parts.get(session.threadId as string)?.changes.setThread(session.threadId);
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
    for (const part of parts.values()) {
      part.transcript.markDisconnected();
      part.dialogs.closeAll();
    }
    emptyTranscript.markDisconnected();
  }
}

/**
 * Resolves with the NEXT connection outcome (`false` on disconnect or timeout).
 * It never trusts the current state: a reconnect must wait for the fresh `connected`
 * frame, or follow-up requests race the respawn.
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
  status.setWorkspace(cwd);
  if (!cwd) {
    document.title = "Tekvra";
    void rpc.setTitle("Tekvra");
    return;
  }
  const title = `Tekvra — ${cwd}`;
  document.title = title;
  void rpc.setTitle(title);
}

/** The transcript of the session a message belongs to (falling back to the empty one). */
function activeTranscript(): Transcript {
  const session = sessions.active();
  if (!session) return emptyTranscript;
  return parts.get(session.threadId as string)?.transcript ?? emptyTranscript;
}

function showError(message: string): void {
  activeTranscript().handle({
    kind: "notification",
    method: "turn/refused",
    params: { reason: message },
  });
}

/**
 * Builds a session's surfaces and registers it. A resumed session restores its stored
 * thread first, so the transcript shows the rollout history before any new turn.
 */
function createSession(
  thread: CodexThread,
  options: { cwd: string; model: string; modelProvider: string; approvalPolicy: unknown },
): SessionSurfaces {
  const threadId = thread.id;
  const transcriptHost = el("div", { class: "transcript hidden", "data-thread-id": threadId });
  const overlay = el("div", { class: "dialog-overlay hidden", "data-thread-id": threadId });
  const changesHost = el("aside", { class: "changes hidden", "data-thread-id": threadId });
  mainEl.append(transcriptHost);
  sessionHosts.append(overlay, changesHost);

  const transcript = new Transcript(transcriptHost);
  transcript.restoreThread(thread);
  const dialogs = new Dialogs(overlay, rpc);
  const surfaces: SessionSurfaces = {
    threadId,
    cwd: options.cwd,
    model: options.model,
    modelProvider: options.modelProvider,
    approvalPolicy: options.approvalPolicy as string | Record<string, unknown> | null,
    status: "idle",
    queuedCount: 0,
    draft: "",
    nextModelOverride: null,
    transcriptHost,
    overlay,
    changesHost,
    changesOpen: false,
    inspector: null,
  };
  const changes = new ChangesPane(changesHost, {
    rpc,
    overlay,
    activeThreadId: () => threadId,
    isRunning: () => surfaces.status === "running",
    onRevertBoundary: (note) => transcript.boundaryNote(note),
    onError: (message) => showError(message),
  });
  // A stored draft from before a restart returns above the composer.
  try {
    surfaces.draft = loadDraft(localStorage, threadId);
  } catch {
    surfaces.draft = "";
  }
  parts.set(threadId, { surfaces, transcript, dialogs, changes });
  sessions.add(surfaces);
  void changes.setThread(threadId);
  sidebar.renderSessions();
  sidebar.setActiveThread(thread);
  return surfaces;
}

/** Drops a session: interrupt a running turn, unload the thread, clear its surfaces. */
async function closeSession(threadId: string): Promise<void> {
  const session = sessions.get(threadId);
  if (!session) return;
  if (session.status === "running") {
    try {
      await rpc.request("turn/interrupt", { threadId });
    } catch (err) {
      showError(String(err));
      return;
    }
  }
  try {
    await rpc.request("thread/loaded/unload", { threadId });
  } catch (err) {
    showError(String(err));
    return;
  }
  sessions.remove(threadId);
  sidebar.renderSessions();
  // The closed thread leaves the open-session list and joins the stored history, where it
  // stays resumable; reload that list so the row is there to click.
  void sidebar.refresh();
}

const sidebar = new Sidebar(sidebarEl, rpc, clientOverlay, {
  sessions: () => sessions.list(),
  onThreadResumed: (thread, result) => {
    createSession(thread, {
      cwd: result.cwd,
      model: result.model,
      modelProvider: result.modelProvider,
      approvalPolicy: result.approvalPolicy,
    });
  },
  onNewThreadSelected: () => {
    sessions.clearActive();
  },
  onSessionActivated: (session) => {
    // Switching is a pointer move: the store swaps the hosts, this restores the row.
    showView("chat");
    sessions.activate(session.threadId as string);
    sidebar.setActiveSession(session.threadId as string);
  },
  onSessionClosed: (threadId) => void closeSession(threadId),
  onShowChat: () => showView("chat"),
  onShowTests: () => showView("tests"),
  onError: (message) => showError(message),
});
// Initial sidebar state (nav, empty lists) before the backend answers, so
// the Chat/Tests entry points exist even while connecting.
sidebar.renderSessions();

// Settings (design D5): every field writes through the protocol; per-thread overrides
// go straight to the composer (`turn/start { model }`) and the loaded thread.
const settings = new Settings(
  {
    rpc,
    activeThreadId: () => sessions.activeThreadId(),
    currentModelOverride: () => sessions.active()?.nextModelOverride ?? null,
    currentApprovalPolicy: () => sessions.active()?.approvalPolicy ?? null,
    onModelOverride: (model) => {
      const session = sessions.active();
      if (!session) return;
      session.nextModelOverride = model;
      status.setModelOverride(model);
    },
    onApprovalPolicy: (policy) => {
      const session = sessions.active();
      if (!session) return;
      session.approvalPolicy = policy;
      status.setMode(policy);
    },
    onError: (message) => showError(message),
  },
  clientOverlay,
);

// Workspace picking starts a NEW session in the chosen folder (no backend restart). The
// respawn is explicit: the status bar's reconnect button on a failed connection, and the
// dialog's "Reload backend here" everywhere else.
const workspace = new Workspace(
  {
    rpc,
    onSessionStarted: (cwd) => void startSessionInFolder(cwd),
    onRestartStarted: () => {
      // A respawn unloads every thread the backend held, so the open sessions go away;
      // their stored history stays resumable in the sidebar.
      sessions.clearAll();
      sidebar.renderSessions();
      app.classList.remove("changes-open");
    },
    onWorkspaceActive: (cwd) => {
      showWorkspace(cwd);
    },
    waitConnected,
    onError: (message) => showError(message),
  },
  clientOverlay,
);
status.setWorkspaceClickHandler(() => workspace.open(sessions.active()?.cwd ?? null));
status.setSettingsClickHandler(() => void settings.open());
status.setQueueClickHandler(() => queuePanel.open());
status.setInspectClickHandler(() => void inspectors.open(inspectorKind ?? undefined));

// The review column toggles beside the transcript; the status cell carries the live count.
status.setChangesClickHandler(() => {
  const session = sessions.active();
  if (!session) return;
  setChangesOpen(session, !session.changesOpen);
});

status.setAimachipClickHandler(() => {
  void invoke("open_aimachip").catch((err: unknown) => showError(String(err)));
});

// Conversational firmware agent: chat intents open confirmation cards, the
// Tests view records the same runs. The controller owns the shared store.
let firmware: FirmwareController | null = null;
firmware = new FirmwareController(
  {
    transcript: () => activeTranscript(),
    approvalPolicy: () => {
      const policy = sessions.active()?.approvalPolicy;
      return typeof policy === "string" ? policy : "build";
    },
    testsOpen: () => testsViewActive,
    onTestsChange: () => firmware?.renderTests(),
    setRunningTest: (running) => status.setRunningTest(running),
    openSettings: () => void settings.open(),
    openPlatform: () => void invoke("open_aimachip").catch((err: unknown) => showError(String(err))),
    openTests: (run) => {
      showView("tests");
      firmware?.openDetail(run);
      testsDetailHost.classList.remove("hidden");
      app.classList.add("tests-detail-open");
    },
    onDetailClosed: () => {
      testsDetailHost.classList.add("hidden");
      app.classList.remove("tests-detail-open");
    },
    onDetailOpened: () => {
      testsDetailHost.classList.remove("hidden");
      app.classList.add("tests-detail-open");
    },
  },
  testsHost,
  testsDetailHost,
);
(window as unknown as Record<string, unknown>).__firmware = firmware;

// Aimachip download handoff (Phase 3 prep): the host emits one event per finished
// download; the status bar carries the outcome and failures also surface as errors.
void listen<AimachipDownloadPayload>("aimachip-download", (event) => {
  const { status: text, error } = aimachipDownloadStatus(event.payload);
  status.setAimachipDownload(text);
  firmware?.handleDownload(event.payload);
  if (error) showError(error);
});

/** Starts a session in `cwd` with a fresh thread (the workspace picker's action). */
async function startSessionInFolder(cwd: string): Promise<void> {
  try {
    const start = (await rpc.request("thread/start", {
      cwd,
      sandbox: "workspace-write",
    })) as ThreadStartResult;
    const created = createSession(start.thread, {
      cwd: start.cwd,
      model: start.model,
      modelProvider: start.modelProvider,
      approvalPolicy: start.approvalPolicy,
    });
    sidebar.setActiveThread(start.thread);
    composer.setDraft(created.draft);
  } catch (err) {
    showError(String(err));
  }
}

async function send(text: string): Promise<void> {
  // Chat is the entry: firmware intents are answered by the local agent
  // (confirmation card, dry run, run card) without a backend turn.
  if (firmware?.isFirmwareText(text)) {
    activeTranscript().addUserMessage(text);
    firmware.handleText(text);
    return;
  }
  if (!status.canSend()) {
    showError("backend is not connected; reconnect to send");
    return;
  }
  const session = sessions.active();
  if (!session) {
    try {
      const start = (await rpc.request("thread/start", {
        sandbox: "workspace-write",
      })) as ThreadStartResult;
      const created = createSession(start.thread, {
        cwd: start.cwd,
        model: start.model,
        modelProvider: start.modelProvider,
        approvalPolicy: start.approvalPolicy,
      });
      sidebar.setActiveThread(start.thread);
      created.transcriptHost.classList.remove("hidden");
      activeTranscript().addUserMessage(text);
      await startTurnIn(created, text);
    } catch (err) {
      showError(String(err));
    }
    return;
  }
  activeTranscript().addUserMessage(text);
  try {
    await startTurnIn(session, text);
  } catch (err) {
    showError(String(err));
  }
}

async function startTurnIn(session: SessionSurfaces, text: string): Promise<void> {
  const params: Record<string, unknown> = {
    threadId: session.threadId,
    input: [{ type: "text", text }],
  };
  if (session.nextModelOverride) params.model = session.nextModelOverride;
  await rpc.request("turn/start", params);
  session.status = "running";
  composer.setRunning(true);
}

rpc.addListener((msg: InboundMsg) => {
  if (msg.kind === "serverRequest") {
    const owner = sessions.route(msg);
    if (owner) parts.get(owner.threadId as string)?.dialogs.handleServerRequest(msg);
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

  // Notification frame: the owning session renders protocol order; only the active session
  // drives the shared status bar, the composer, and the sidebar's live rows.
  const owner = sessions.route(msg);
  const isActive = owner !== null && sessions.active()?.threadId === owner.threadId;
  if (owner) {
    parts.get(owner.threadId as string)?.transcript.handle(msg);
    parts.get(owner.threadId as string)?.changes.applyNotification(msg);
  } else if (!owner) {
    emptyTranscript.handle(msg);
  }
  const params = (msg.params ?? {}) as Record<string, unknown>;
  if (msg.method === "turn/started" && owner) {
    owner.status = "running";
    if (isActive) composer.setRunning(true);
  }
  if (msg.method === "turn/completed" && owner) {
    owner.status = "idle";
    if (isActive) composer.setRunning(false);
  }
  if (msg.method === "turn/queue/updated" && owner) {
    const items = params.items as unknown[] | undefined;
    owner.queuedCount = items?.length ?? 0;
    if (isActive) status.setQueueCount(owner.queuedCount);
  }
  if (msg.method === "thread/tokenUsage/updated" && isActive) {
    const tokenUsage = params.tokenUsage as Parameters<StatusBar["setUsage"]>[0] | undefined;
    if (tokenUsage) status.setUsage(tokenUsage);
  }
  if (isActive) sidebar.updateSessionRow(owner);
});

void (async () => {
  await rpc.initialized();
  applyConnection(await rpc.connection());
  await sidebar.refresh();
  await workspace.refresh();
  composer.focus();
  // Headless checklist hooks: the windowed-rendering scenario drives the same
  // notification path the backend uses.
  (window as unknown as Record<string, unknown>).__transcript = emptyTranscript;
  (window as unknown as Record<string, unknown>).__sessions = sessions;
  (window as unknown as Record<string, unknown>).__changes = (threadId: string) =>
    parts.get(threadId)?.changes;
  (window as unknown as Record<string, unknown>).__booted = true;
})();