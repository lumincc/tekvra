// Composer: Enter submits, Shift+Enter inserts a newline; an interrupt button appears
// while a turn runs (design P-D6).

import { el } from "./dom";
import type { RpcClient } from "./rpc";

export class Composer {
  private readonly textarea: HTMLTextAreaElement;
  private readonly send: HTMLButtonElement;
  private readonly interrupt: HTMLButtonElement;
  private running = false;
  private nextModel: string | null = null;

  constructor(
    root: HTMLElement,
    private readonly rpc: RpcClient,
    private readonly deps: {
      activeThreadId: () => string | null;
      onSend: (text: string) => void;
      onError: (message: string) => void;
      /** Fires on every edit so the owning session keeps its draft across a switch. */
      onDraftChanged?: (text: string) => void;
    },
  ) {
    this.textarea = el("textarea", {
      class: "composer-input",
      placeholder: "Message Tekvra… (Enter to send, Shift+Enter for a newline)",
      rows: "2",
    }) as HTMLTextAreaElement;
    this.send = el("button", { class: "primary", type: "button", onclick: () => this.submit() }, "Send");
    this.interrupt = el(
      "button",
      {
        class: "danger",
        type: "button",
        onclick: () => void this.doInterrupt(),
      },
      "Interrupt",
    );
    this.interrupt.classList.add("hidden");

    this.textarea.addEventListener("keydown", (event) => {
      const keyEvent = event as KeyboardEvent;
      if (keyEvent.key === "Enter" && !keyEvent.shiftKey) {
        keyEvent.preventDefault();
        this.submit();
      }
    });
    // The draft belongs to the session the composer is showing, so every keystroke is
    // mirrored into that session's record while a switch can still swap the text.
    this.textarea.addEventListener("input", () => {
      this.deps.onDraftChanged?.(this.textarea.value);
    });

    root.replaceChildren(
      el("div", { class: "composer-row" }, this.textarea, el("div", { class: "composer-buttons" }, this.interrupt, this.send)),
    );
  }

  /** Enables/disables the interrupt button while a turn runs. */
  /** Whether a turn is streaming right now (the changes pane gates its revert action on it). */
  get isRunning(): boolean {
    return this.running;
  }

  setRunning(running: boolean): void {
    this.running = running;
    this.interrupt.classList.toggle("hidden", !running);
  }

  /** Gates the composer on the backend connection (design D4): no backend, no send. */
  setEnabled(enabled: boolean, reason?: string): void {
    this.textarea.disabled = !enabled;
    this.send.disabled = !enabled;
    this.textarea.placeholder = enabled
      ? "Message Tekvra… (Enter to send, Shift+Enter for a newline)"
      : `Backend ${reason ?? "disconnected"} — reconnect to send`;
  }

  /** Puts a model id on the next turn (per-thread override; `turn/start { model }`). */
  setNextModel(model: string | null): void {
    this.nextModel = model;
  }

  nextModelOverride(): string | null {
    return this.nextModel;
  }

  focus(): void {
    this.textarea.focus();
  }

  /** Adopts a session's stored draft when that session becomes active. */
  setDraft(draft: string): void {
    if (this.textarea.value === draft) return;
    this.textarea.value = draft;
    this.deps.onDraftChanged?.(draft);
  }

  /** The draft the active session would keep. */
  draft(): string {
    return this.textarea.value;
  }

  private submit(): void {
    const text = this.textarea.value.trim();
    if (!text) return;
    this.textarea.value = "";
    this.deps.onDraftChanged?.("");
    this.deps.onSend(text);
  }

  private async doInterrupt(): Promise<void> {
    const threadId = this.deps.activeThreadId();
    if (!threadId || !this.running) return;
    await this.rpc.request("turn/interrupt", { threadId }).catch((err: string) => {
      this.deps.onError(err);
    });
  }
}
