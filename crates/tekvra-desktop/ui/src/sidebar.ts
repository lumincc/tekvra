// Sidebar: the session list plus the stored-thread history. Open sessions render live
// state (turn status, workspace, model, queue depth) and open/close through this list;
// the history rows below them resume a stored thread or archive it (phase 5).

import { el } from "./dom";
import type { RpcClient } from "./rpc";
import type { SessionSurfaces } from "./sessionstore";
import { confirmModal, promptModal } from "./ui";
import type { CodexThread, ThreadStartResult } from "./types";

export interface SidebarDeps {
  /** Resumes a stored thread from the history rows. */
  onThreadResumed: (thread: CodexThread, result: ThreadStartResult) => void;
  /** Selects the empty "new session" state. */
  onNewThreadSelected: () => void;
  /** Activates one of the open sessions. */
  onSessionActivated: (session: SessionSurfaces) => void;
  /** Closes one of the open sessions (interrupt, unload, keep history). */
  onSessionClosed: (threadId: string) => void;
  onError: (message: string) => void;
  /** Chat is the primary entry; Tests is the record. */
  onShowChat: () => void;
  onShowTests: () => void;
  /** The sessions the shell currently holds, in open order. */
  sessions: () => Array<SessionSurfaces>;
}

export class Sidebar {
  private activeId: string | null = null;
  private threads: Array<CodexThread> = [];
  private rendered = false;
  /** The live row for an open session, kept so live updates never re-render the list. */
  private readonly rows = new Map<string, HTMLElement>();

  constructor(
    private readonly root: HTMLElement,
    private readonly rpc: RpcClient,
    private readonly overlay: HTMLElement,
    private readonly deps: SidebarDeps,
  ) {}

  /** Reloads the stored-thread history from `thread/list`. */
  async refresh(): Promise<void> {
    const payload = (await this.rpc.request("thread/list", {}).catch((err: string) => {
      this.deps.onError(err);
      return null;
    })) as { data?: Array<CodexThread> } | null;
    this.threads = payload?.data ?? [];
    this.render();
  }

  /** The thread the composer targets, or null for the empty state. */
  activeThreadId(): string | null {
    return this.activeId;
  }

  /** Selects the empty "new session" state. */
  startNewSession(): void {
    this.activeId = null;
    this.highlight();
    this.deps.onNewThreadSelected();
  }

  /** Marks a session active after its thread started or resumed. */
  setActiveThread(thread: CodexThread): void {
    this.setActiveSession(thread.id);
  }

  /** Marks an open session active and highlights its row. */
  setActiveSession(threadId: string): void {
    this.activeId = threadId;
    this.highlight();
  }

  /** Rebuilds the session group (open, close, resume all change membership). */
  renderSessions(): void {
    this.render();
  }

  /** Applies one live update to the session's row without rebuilding the list. */
  updateSessionRow(session: SessionSurfaces): void {
    const row = this.rows.get(session.threadId as string);
    if (!row) {
      this.render();
      return;
    }
    const status = row.querySelector<HTMLElement>(".session-status");
    if (status) {
      status.textContent = session.status === "running" ? "running" : "idle";
      status.classList.toggle("running", session.status === "running");
    }
    const queue = row.querySelector<HTMLElement>(".session-queue");
    if (queue) queue.classList.toggle("hidden", session.queuedCount === 0);
    if (queue) queue.textContent = `${session.queuedCount} queued`;
  }

  private render(): void {
    this.rows.clear();
    const sessions = this.deps.sessions();
    this.root.replaceChildren(
      el(
        "nav",
        { class: "sidebar-nav", "aria-label": "Views" },
        el("button", { class: "nav-button", type: "button", onclick: () => this.deps.onShowChat() }, "Chat"),
        el("button", { class: "nav-button", type: "button", onclick: () => this.deps.onShowTests() }, "Tests"),
      ),
      el(
        "div",
        { class: "sidebar-head" },
        el("span", { class: "sidebar-title" }, "Sessions"),
        el(
          "button",
          {
            class: "new-thread",
            type: "button",
            title: "Start a new session",
            onclick: () => this.startNewSession(),
          },
          "+ New",
        ),
      ),
      sessions.length === 0
        ? el("p", { class: "sidebar-empty" }, "No open sessions.")
        : el("div", { class: "session-list" }, ...sessions.map((session) => this.sessionNode(session))),
      el("div", { class: "sidebar-head threads-head" }, el("span", { class: "sidebar-title" }, "Threads")),
      this.threads.length === 0
        ? el("p", { class: "sidebar-empty" }, "No stored threads yet.")
        : el("div", { class: "thread-list" }, ...this.threads.map((thread) => this.threadNode(thread))),
    );
    this.rendered = true;
  }

  /** One open session: status, workspace, model, queue depth, and the close action. */
  private sessionNode(session: SessionSurfaces): HTMLElement {
    const threadId = session.threadId as string;
    const title = basename(session.cwd) || threadId;
    const row = el(
      "div",
      {
        class: `session-item${threadId === this.activeId ? " active" : ""}`,
        "data-thread-id": threadId,
        role: "button",
        tabindex: "0",
        title: `${session.cwd}\n${session.modelProvider}/${session.model}`,
        onclick: () => {
          this.setActiveSession(threadId);
          this.deps.onSessionActivated(session);
        },
        onkeydown: (event) => {
          if ((event as KeyboardEvent).key === "Enter") {
            this.setActiveSession(threadId);
            this.deps.onSessionActivated(session);
          }
        },
      },
      el(
        "div",
        { class: "session-line" },
        el(
          "span",
          {
            class: `session-status${session.status === "running" ? " running" : ""}`,
            title: session.status === "running" ? "turn running" : "idle",
          },
          session.status === "running" ? "running" : "idle",
        ),
        el("div", { class: "session-title" }, title),
        el(
          "div",
          { class: "session-actions" },
          el(
            "span",
            { class: `session-queue${session.queuedCount === 0 ? " hidden" : ""}` },
            `${session.queuedCount} queued`,
          ),
          el(
            "button",
            {
              class: "thread-action danger",
              type: "button",
              title: `Close the session in ${session.cwd}`,
              "aria-label": `Close session in ${session.cwd}`,
              onclick: (event) => {
                event.stopPropagation();
                void this.closeSession(session);
              },
            },
            "✕",
          ),
        ),
      ),
      el(
        "div",
        { class: "session-meta" },
        `${session.cwd} · ${session.modelProvider}/${session.model}`,
      ),
    );
    this.rows.set(threadId, row);
    return row;
  }

  /** Confirms, then hands the session to the shell for interrupt, unload, and teardown. */
  private async closeSession(session: SessionSurfaces): Promise<void> {
    const title = basename(session.cwd) || (session.threadId as string);
    const confirmed = await confirmModal(
      this.overlay,
      "Close session",
      `Close the session in "${title}"? A running turn is interrupted and the thread is unloaded; its history stays available below.`,
      "Close",
    );
    if (!confirmed) return;
    this.deps.onSessionClosed(session.threadId as string);
  }

  private threadNode(thread: CodexThread): HTMLElement {
    const title = thread.name || thread.preview || thread.id;
    return el(
      "div",
      {
        class: `thread-item${thread.id === this.activeId ? " active" : ""}`,
        "data-thread-id": thread.id,
        role: "button",
        tabindex: "0",
        onclick: () => void this.resume(thread),
        onkeydown: (event) => {
          if ((event as KeyboardEvent).key === "Enter") void this.resume(thread);
        },
      },
      el(
        "div",
        { class: "thread-line" },
        el("div", { class: "thread-title" }, title),
        el(
          "div",
          { class: "thread-actions" },
          el(
            "button",
            {
              class: "thread-action",
              type: "button",
              title: "Rename thread",
              "aria-label": `Rename ${thread.id}`,
              onclick: (event) => {
                event.stopPropagation();
                void this.rename(thread);
              },
            },
            "✎",
          ),
          el(
            "button",
            {
              class: "thread-action danger",
              type: "button",
              title: "Archive thread",
              "aria-label": `Archive ${thread.id}`,
              onclick: (event) => {
                event.stopPropagation();
                void this.archive(thread);
              },
            },
            "🗄",
          ),
        ),
      ),
      el(
        "div",
        { class: "thread-meta" },
        `${thread.modelProvider} · ${new Date(thread.updatedAt * 1000).toLocaleString()}`,
      ),
    );
  }

  /** Renames through `thread/name/set`; the row updates after the backend confirms. */
  private async rename(thread: CodexThread): Promise<void> {
    const values = await promptModal(
      this.overlay,
      "Rename thread",
      [{ label: "Name", value: thread.name || thread.preview || "" }],
      "Rename",
    );
    if (values === null) return;
    const name = values[0]?.trim();
    if (!name) return;
    const done = await this.rpc
      .request("thread/name/set", { threadId: thread.id, name })
      .catch((err: string) => {
        this.deps.onError(err);
        return null;
      });
    if (done === null) return;
    thread.name = name;
    await this.refresh();
  }

  /** Archives through `thread/archive`; the row drops out of `thread/list`. */
  private async archive(thread: CodexThread): Promise<void> {
    const title = thread.name || thread.preview || thread.id;
    const confirmed = await confirmModal(
      this.overlay,
      "Archive thread",
      `Archive "${title}"? It leaves the sidebar until it is unarchived.`,
      "Archive",
    );
    if (!confirmed) return;
    const done = await this.rpc
      .request("thread/archive", { threadId: thread.id })
      .catch((err: string) => {
        this.deps.onError(err);
        return null;
      });
    if (done === null) return;
    if (this.activeId === thread.id) {
      this.activeId = null;
      this.highlight();
      this.deps.onNewThreadSelected();
    }
    await this.refresh();
  }

  private async resume(thread: CodexThread): Promise<void> {
    const result = (await this.rpc
      .request("thread/resume", { threadId: thread.id })
      .catch((err: string) => {
        this.deps.onError(err);
        return null;
      })) as ThreadStartResult | null;
    if (!result) return;
    this.activeId = thread.id;
    this.highlight();
    this.renderSessions();
    this.deps.onThreadResumed(result.thread, result);
  }

  private highlight(): void {
    if (!this.rendered) return;
    for (const node of this.root.querySelectorAll<HTMLElement>(".session-item, .thread-item")) {
      node.classList.toggle("active", node.dataset.threadId === this.activeId);
    }
  }
}

/** The last path segment, or the whole path when there is none. */
function basename(path: string): string {
  const trimmed = path.replace(/\/+$/, "");
  const slash = trimmed.lastIndexOf("/");
  return slash === -1 ? trimmed : trimmed.slice(slash + 1);
}