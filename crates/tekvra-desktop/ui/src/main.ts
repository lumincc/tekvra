// Bootstrap and wiring: layout, the inbound-frame fan-out, thread lifecycle
// (thread/start on first message, turn/start per message), and startup-error display.

import { Composer } from "./composer";
import { Dialogs } from "./dialogs";
import { el } from "./dom";
import { RpcClient } from "./rpc";
import { Sidebar } from "./sidebar";
import { StatusBar } from "./statusbar";
import { Transcript } from "./transcript";
import type { InboundMsg, ThreadStartResult } from "./types";

const app = document.querySelector<HTMLDivElement>("#app");
if (!app) throw new Error("#app missing");

// Layout: sidebar | (transcript, status bar, composer) + dialog overlay.
const sidebarEl = el("aside", { class: "sidebar", id: "sidebar" });
const transcriptEl = el("div", { class: "transcript", id: "transcript" });
const statusEl = el("footer", { class: "statusbar", id: "statusbar" });
const composerEl = el("footer", { class: "composer", id: "composer" });
const overlay = el("div", { class: "dialog-overlay hidden", id: "dialog-overlay" });
const main = el("main", { class: "main" }, transcriptEl, statusEl, composerEl);
app.replaceChildren(sidebarEl, main, overlay);

const rpc = new RpcClient();
const transcript = new Transcript(transcriptEl);
const status = new StatusBar(statusEl);
const dialogs = new Dialogs(overlay, rpc);

let activeThreadId: string | null = null;

function showError(message: string): void {
  status.setConnection("disconnected");
  transcript.handle({
    kind: "notification",
    method: "turn/refused",
    params: { reason: message },
  });
}

const sidebar = new Sidebar(sidebarEl, rpc, {
  onThreadResumed: (thread, result) => {
    activeThreadId = thread.id;
    transcriptEl.replaceChildren();
    transcript.restoreThread(thread);
    status.setConnection("connected");
    status.setModel(result.model, result.modelProvider);
    status.setMode(result.approvalPolicy);
    composer.focus();
  },
  onNewThreadSelected: () => {
    activeThreadId = null;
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

async function send(text: string): Promise<void> {
  if (status.isDisconnected()) {
    showError("backend is disconnected; restart the app");
    return;
  }
  transcript.addUserMessage(text);
  try {
    if (!activeThreadId) {
      const start = (await rpc.request("thread/start", {
        sandbox: "workspace-write",
      })) as ThreadStartResult;
      activeThreadId = start.thread.id;
      sidebar.setActiveThread(start.thread);
      status.setConnection("connected");
      status.setModel(start.model, start.modelProvider);
      status.setMode(start.approvalPolicy);
    }
    await rpc.request("turn/start", {
      threadId: activeThreadId,
      input: [{ type: "text", text }],
    });
  } catch (err) {
    showError(String(err));
  }
}

rpc.addListener((msg: InboundMsg) => {
  if (msg.kind === "serverRequest") {
    dialogs.handleServerRequest(msg);
    return;
  }
  if (msg.kind === "exited") {
    composer.setRunning(false);
    status.setConnection("disconnected");
    transcript.markDisconnected();
    dialogs.closeAll();
    return;
  }

  // Notification frame: the transcript renders protocol order; the status bar
  // consumes usage separately.
  transcript.handle(msg);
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
});

void (async () => {
  await rpc.initialized();
  await sidebar.refresh();
  status.setConnection("connected");
  composer.focus();
  (window as unknown as Record<string, unknown>).__booted = true;
})();
