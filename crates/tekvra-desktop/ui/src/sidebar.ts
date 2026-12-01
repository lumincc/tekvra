// Thread sidebar: `thread/list` population, `thread/resume` on click, rename through
// `thread/name/set`, and archive through `thread/archive` (task 6.6; design P-D6).

import { el } from "./dom";
import type { RpcClient } from "./rpc";
import { confirmModal, promptModal } from "./ui";
import type { CodexThread, ThreadStartResult } from "./types";

export class Sidebar {
  private activeId: string | null = null;

  constructor(
    private readonly root: HTMLElement,
    private readonly rpc: RpcClient,
    private readonly overlay: HTMLElement,
    private readonly deps: {
      onThreadResumed: (thread: CodexThread, result: ThreadStartResult) => void;
      onNewThreadSelected: () => void;
      onError: (message: string) => void;
    },
  ) {}

  /** Reloads the thread list from `thread/list`. */
  async refresh(): Promise<void> {
    const payload = (await this.rpc.request("thread/list", {}).catch((err: string) => {
      this.deps.onError(err);
      return null;
    })) as { data?: Array<CodexThread> } | null;
    this.render(payload?.data ?? []);
  }

  /** The thread the composer targets, or null for a fresh thread. */
  activeThreadId(): string | null {
    return this.activeId;
  }

  /** Selects a brand-new thread (no resume). */
  startNewThread(): void {
    this.activeId = null;
    this.highlight();
    this.deps.onNewThreadSelected();
  }

  /** Marks a thread active after a `thread/start` created it. */
  setActiveThread(thread: CodexThread): void {
    this.activeId = thread.id;
    this.highlight();
    if (!Array.from(this.root.querySelectorAll<HTMLElement>(".thread-item[data-thread-id]")).some((n) => n.dataset.threadId === thread.id)) {
      this.root
        .querySelector(".thread-list")
        ?.append(this.threadNode(thread, true));
    }
  }

  private render(threads: Array<CodexThread>): void {
    const list = el("div", { class: "thread-list" });
    for (const thread of threads) {
      list.append(this.threadNode(thread, thread.id === this.activeId));
    }
    this.root.replaceChildren(
      el(
        "div",
        { class: "sidebar-head" },
        el("span", { class: "sidebar-title" }, "Threads"),
        el(
          "button",
          {
            class: "new-thread",
            type: "button",
            onclick: () => this.startNewThread(),
          },
          "+ New",
        ),
      ),
      list,
    );
  }

  private threadNode(thread: CodexThread, active: boolean): HTMLElement {
    const title = thread.name || thread.preview || thread.id;
    const item = el(
      "div",
      {
        class: `thread-item${active ? " active" : ""}`,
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
    return item;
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
    this.deps.onThreadResumed(result.thread, result);
  }

  private highlight(): void {
    for (const node of this.root.querySelectorAll<HTMLElement>(".thread-item")) {
      node.classList.toggle("active", node.dataset.threadId === this.activeId);
    }
  }
}
