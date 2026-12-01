// Queue panel (task 6.4): the mid-turn submission queue over `turn/queue/list|edit` and
// live `turn/queue/updated` snapshots. Rows support edit, move, hold/release, send now,
// and remove; an unknown prompt id surfaces the backend's `-32602` message and leaves
// the queue unchanged.

import { el } from "./dom";
import { openModal } from "./ui";
import type { RpcClient } from "./rpc";
import type { QueueEdit, QueuedPrompt } from "./types";

interface Modal {
  body: HTMLElement;
  close: () => void;
}

export interface QueueDeps {
  rpc: RpcClient;
  onError: (message: string) => void;
}

export class QueuePanel {
  private unregister: (() => void) | null = null;
  private modal: Modal | null = null;

  constructor(
    private readonly deps: QueueDeps,
    private readonly overlay: HTMLElement,
  ) {}

  open(): void {
    this.modal = openModal(this.overlay, "Queue", { class: "queue-dialog" });
    this.unregister?.();
    // Live snapshots: every mutation anywhere re-renders the open panel.
    this.unregister = this.deps.rpc.addListener((msg) => {
      if (msg.kind !== "notification" || msg.method !== "turn/queue/updated") return;
      if (!this.modal) return;
      void this.render();
    });
    void this.render();
  }

  close(): void {
    this.unregister?.();
    this.unregister = null;
    this.modal = null;
  }

  /** The panel stays live while open; main closes it on disconnect. */
  get isOpen(): boolean {
    return this.modal !== null;
  }

  private async render(): Promise<void> {
    const modal = this.modal;
    if (!modal) return;
    modal.body.replaceChildren(el("p", { class: "modal-status" }, "Loading…"));
    const res = (await this.deps.rpc.request("turn/queue/list").catch((err: string) => {
      this.deps.onError(err);
      return null;
    })) as { data?: QueuedPrompt[] } | null;
    if (!this.modal) return;
    const items = res?.data ?? [];

    if (items.length === 0) {
      modal.body.replaceChildren(
        el("p", { class: "modal-status" }, "Queue is empty. Messages sent while a turn runs wait here."),
      );
      return;
    }

    const rows = items.map((item, index) => this.row(item, index, items.length));
    modal.body.replaceChildren(el("div", { class: "queue-list" }, ...rows));
  }

  private row(item: QueuedPrompt, index: number, total: number): HTMLElement {
    const edit = async (patch: QueueEdit): Promise<void> => {
      await this.deps.rpc
        .request("turn/queue/edit", { edit: patch })
        .then(() => this.render())
        .catch((err: string) => {
          // Unknown prompt ids and validation errors surface without changing the queue.
          this.deps.onError(err);
        });
    };

    const textSpan = el("span", { class: "queue-text" }, item.text);
    if (item.held) textSpan.classList.add("held");

    const buttons: HTMLElement[] = [
      el(
        "button",
        {
          type: "button",
          title: "Edit text",
          "aria-label": `Edit ${item.id}`,
          onclick: () => {
            // Inline editor: window.prompt is unavailable in the native webview.
            const input = el("input", { class: "queue-edit-input", type: "text" }) as HTMLInputElement;
            input.value = item.text;
            const save = el(
              "button",
              {
                class: "primary",
                type: "button",
                onclick: () => {
                  const next = input.value.trim();
                  if (next && next !== item.text) void edit({ action: "edit", id: item.id, text: next });
                },
              },
              "Save",
            );
            const cancel = el(
              "button",
              { type: "button", onclick: () => void this.render() },
              "Cancel",
            );
            textSpan.replaceWith(el("div", { class: "queue-edit" }, input, save, cancel));
            input.focus();
          },
        },
        "✎",
      ),
    ];
    if (index > 0) {
      buttons.push(
        el(
          "button",
          {
            type: "button",
            title: "Move up",
            "aria-label": `Move up ${item.id}`,
            onclick: () => void edit({ action: "move", id: item.id, position: index - 1 }),
          },
          "↑",
        ),
      );
    }
    if (index < total - 1) {
      buttons.push(
        el(
          "button",
          {
            type: "button",
            title: "Move down",
            "aria-label": "Move down",
            onclick: () => void edit({ action: "move", id: item.id, position: index + 1 }),
          },
          "↓",
        ),
      );
    }
    buttons.push(
      el(
        "button",
        {
          type: "button",
          title: item.held ? "Release hold" : "Hold (never drains on its own)",
          "aria-label": item.held ? `Release ${item.id}` : `Hold ${item.id}`,
          onclick: () =>
            void edit(
              item.held
                ? { action: "release_held" }
                : { action: "set_held", id: item.id, held: true },
            ),
        },
        item.held ? "▶" : "⏸",
      ),
      el(
        "button",
        {
          type: "button",
          title: "Send now",
          "aria-label": `Send now ${item.id}`,
          onclick: () => void edit({ action: "send_now", id: item.id }),
        },
        "⏩",
      ),
      el(
        "button",
        {
          class: "danger",
          type: "button",
          title: "Remove",
          "aria-label": `Remove ${item.id}`,
          onclick: () => void edit({ action: "remove", id: item.id }),
        },
        "×",
      ),
    );

    return el(
      "div",
      { class: `queue-row${item.held ? " held" : ""}`, "data-id": item.id },
      el(
        "div",
        { class: "queue-head" },
        el("span", { class: "queue-mode" }, `${item.mode}${item.held ? " · held" : ""}`),
        el("span", { class: "queue-id" }, item.id),
      ),
      textSpan,
      el("div", { class: "queue-actions" }, ...buttons),
    );
  }
}
