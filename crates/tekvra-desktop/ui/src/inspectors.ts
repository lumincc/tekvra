// Inspectors (task 6.5): the context overlay, usage view, goal editor, memory
// editor, and skills roster, each over its protocol method. Context, usage, goal,
// and skills reload need a loaded thread and say so when none is open; memory
// follows the backend's configured workspace and works without a thread.

import { el } from "./dom";
import { openModal, showErrorLine } from "./ui";
import type { RpcClient } from "./rpc";
import type { ContextRead, GoalState, MemoryRead, MemoryWrite, SkillsList, UsageRead } from "./types";

interface Modal {
  body: HTMLElement;
  close: () => void;
}

export interface InspectorDeps {
  rpc: RpcClient;
  activeThreadId: () => string | null;
  /** Reports the tab an `open` call selected, so the session can restore it on a switch. */
  onOpen?: (kind: string) => void;
}

type TabId = "context" | "usage" | "goal" | "memory" | "skills";

/** The tab ids `open` accepts; anything else falls back to the last one shown. */
const TAB_IDS = new Set<string>(["context", "usage", "goal", "memory", "skills"]);

const TABS: Array<{ id: TabId; label: string }> = [
  { id: "context", label: "Context" },
  { id: "usage", label: "Usage" },
  { id: "goal", label: "Goal" },
  { id: "memory", label: "Memory" },
  { id: "skills", label: "Skills" },
];

const NO_THREAD =
  "Open a thread first: send a message or resume one in the sidebar.";

const fmt = (n: number): string => n.toLocaleString("en-US");

export class Inspectors {
  private modal: Modal | null = null;
  private active: TabId = "context";
  private renderSeq = 0;
  private readonly tabs: HTMLButtonElement[] = [];
  private readonly view: HTMLElement;

  constructor(
    private readonly deps: InspectorDeps,
    private readonly overlay: HTMLElement,
  ) {
    this.view = el("div", { class: "inspector-view" });
  }

  /** Opens the dialog on `kind` (defaults to the tab last shown). */
  open(kind?: string): void {
    if (kind && TAB_IDS.has(kind)) this.active = kind as TabId;
    this.deps.onOpen?.(this.active);
    this.modal = openModal(this.overlay, "Inspectors", { class: "inspector-dialog" });
    const bar = el("div", { class: "inspector-tabs", role: "tablist" });
    for (const tab of TABS) {
      bar.append(
        el(
          "button",
          {
            type: "button",
            role: "tab",
            class: `inspector-tab${tab.id === this.active ? " active" : ""}`,
            onclick: () => this.select(tab.id),
          },
          tab.label,
        ),
      );
    }
    this.tabs.length = 0;
    this.tabs.push(...Array.from(bar.children) as HTMLButtonElement[]);
    this.modal.body.replaceChildren(bar, this.view);
    void this.render();
  }

  private select(tab: TabId): void {
    this.active = tab;
    for (const [index, button] of this.tabs.entries()) {
      button.classList.toggle("active", TABS[index].id === tab);
    }
    void this.render();
  }

  /** The view a render finishing after close or a newer render must not touch. */
  private stale(seq: number): boolean {
    return this.modal === null || seq !== this.renderSeq;
  }

  private async render(): Promise<void> {
    if (!this.modal) return;
    this.view.replaceChildren(el("p", { class: "modal-status" }, "Loading…"));
    switch (this.active) {
      case "context":
        await this.renderContext();
        break;
      case "usage":
        await this.renderUsage();
        break;
      case "goal":
        await this.renderGoal();
        break;
      case "memory":
        await this.renderMemory();
        break;
      case "skills":
        await this.renderSkills();
        break;
    }
  }

  private async call<T>(method: string, params: Record<string, unknown> = {}): Promise<T | null> {
    try {
      return (await this.deps.rpc.request(method, params)) as T;
    } catch (err) {
      this.fail(String(err));
      return null;
    }
  }

  /** Shows a backend error (oversize memory, unloaded thread) without clearing the view. */
  private fail(message: string): void {
    if (!this.modal) return;
    this.view.querySelector(".modal-status")?.remove();
    showErrorLine(this.view, message);
  }

  /** Returns the loaded thread id, or renders the no-thread note and returns null. */
  private threadGate(): string | null {
    const id = this.deps.activeThreadId();
    if (id) return id;
    this.view.replaceChildren(el("p", { class: "modal-status" }, NO_THREAD));
    return null;
  }

  private async renderContext(): Promise<void> {
    const seq = ++this.renderSeq;
    const threadId = this.threadGate();
    if (!threadId) return;
    const res = await this.call<ContextRead>("thread/context/read", { threadId });
    if (this.stale(seq) || !res) return;
    const frame = res.frame;
    // One el() wrapper: optional children ride el's null-tolerant rest parameter
    // (replaceChildren itself rejects nulls).
    this.view.replaceChildren(
      el(
        "div",
        { class: "inspector-stack" },
        el(
          "div",
          { class: "inspector-rows" },
          this.row(
            "Context window",
            res.contextWindowTokens == null ? "unknown for this provider" : `${fmt(res.contextWindowTokens)} tokens`,
          ),
          this.row(
            "Compaction threshold",
            res.compactionMaxTokens == null ? "default" : `${fmt(res.compactionMaxTokens)} tokens`,
          ),
          frame
            ? this.row(
                "Latest frame",
                `generation ${frame.generation} · developer prefix ${fmt(frame.developerPrefixBytes)} B · ` +
                  `tools ${fmt(frame.toolsBytes)} B · ${fmt(frame.messageCount)} messages`,
              )
            : null,
        ),
        frame ? null : el("p", { class: "modal-status" }, "No frames yet — the first turn builds one."),
      ),
    );
  }

  private async renderUsage(): Promise<void> {
    const seq = ++this.renderSeq;
    const threadId = this.threadGate();
    if (!threadId) return;
    const res = await this.call<UsageRead>("thread/usage/read", { threadId });
    if (this.stale(seq) || !res) return;
    const u = res.usage;
    this.view.replaceChildren(
      el(
        "div",
        { class: "inspector-rows" },
        this.row("Input tokens", fmt(u.inputTokens)),
        this.row("Cached input", fmt(u.cachedInputTokens)),
        this.row("Output tokens", fmt(u.outputTokens)),
        this.row("Reasoning output", fmt(u.reasoningOutputTokens)),
        this.row("Total tokens", fmt(u.totalTokens)),
        this.row("Cost", typeof u.costUsd === "number" ? `$${u.costUsd.toFixed(4)}` : "—"),
        this.row(
          "Context window",
          res.contextWindowTokens == null ? "—" : `${fmt(res.contextWindowTokens)} tokens`,
        ),
      ),
    );
  }

  private async renderGoal(): Promise<void> {
    const seq = ++this.renderSeq;
    const threadId = this.threadGate();
    if (!threadId) return;
    const state = await this.call<GoalState>("thread/goal/read", { threadId });
    if (this.stale(seq) || !state) return;
    const input = el("input", {
      type: "text",
      placeholder: "e.g. all tests green",
      value: state.goal ?? "",
    }) as HTMLInputElement;
    const form = el(
      "form",
      { class: "dialog-form" },
      el(
        "label",
        { class: "dialog-field" },
        el("span", { class: "field-header" }, state.goal ? "Active goal" : "No goal set"),
        el("span", { class: "field-question" }, "The agent keeps the goal in frame until you clear it."),
        input,
      ),
      el(
        "div",
        { class: "dialog-buttons" },
        el(
          "button",
          {
            type: "button",
            onclick: () => void this.setGoal(threadId, null),
          },
          "Clear",
        ),
        el("button", { class: "primary", type: "submit" }, "Set goal"),
      ),
    );
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.setGoal(threadId, input.value.trim() || null);
    });
    this.view.replaceChildren(form);
    input.focus();
  }

  private async setGoal(threadId: string, condition: string | null): Promise<void> {
    const res = await this.call<GoalState>("thread/goal/set", { threadId, condition });
    if (res === null) return;
    // The runner applies the goal on its work loop, so a read right behind the
    // echo can still be pre-apply; poll briefly before rendering the form.
    for (let attempt = 0; attempt < 8; attempt++) {
      const read = await this.call<GoalState>("thread/goal/read", { threadId });
      if (read === null) return;
      if (read.goal === res.goal) break;
      await new Promise((resolve) => setTimeout(resolve, 150));
    }
    await this.render();
  }

  private async renderMemory(): Promise<void> {
    const seq = ++this.renderSeq;
    const res = await this.call<MemoryRead>("memory/read");
    if (this.stale(seq) || !res) return;
    const textarea = el("textarea", {
      class: "inspector-textarea",
      placeholder: "Long-term notes for this project (MEMORY.md)",
      spellcheck: "false",
    }) as HTMLTextAreaElement;
    textarea.value = res.content;
    const status = el("p", { class: "modal-status" });
    const save = el(
      "button",
      {
        class: "primary",
        type: "button",
        onclick: () => {
          void (async () => {
            // A cap violation answers -32602 and call() shows it here; the file
            // on disk and the textarea content both stay as they were.
            const writeSeq = ++this.renderSeq;
            const written = await this.call<MemoryWrite>("memory/write", { content: textarea.value });
            if (this.stale(writeSeq) || !written) return;
            status.textContent = `saved ${fmt(written.bytes)} bytes to ${written.path}`;
          })();
        },
      },
      "Save",
    );
    this.view.replaceChildren(
      el("div", { class: "inspector-rows" }, this.row("File", res.path)),
      textarea,
      el("div", { class: "dialog-buttons" }, save),
      status,
    );
  }

  private async renderSkills(): Promise<void> {
    const seq = ++this.renderSeq;
    const res = await this.call<SkillsList>("skills/list");
    if (this.stale(seq) || !res) return;
    const entry = res.data[0];
    const skills = entry?.skills ?? [];
    const errors = entry?.errors ?? [];
    const rows = skills.map((skill) =>
      el(
        "div",
        { class: "skill-row" },
        el("span", { class: `skill-scope ${skill.scope}` }, skill.scope),
        el("span", { class: "skill-name" }, skill.name),
        el("span", { class: "skill-desc" }, skill.description),
      ),
    );
    this.view.replaceChildren(
      el(
        "div",
        { class: "inspector-stack" },
        el(
          "div",
          { class: "inspector-head" },
          el("span", { class: "modal-status" }, `${skills.length} skill${skills.length === 1 ? "" : "s"}`),
          el("button", { class: "primary", type: "button", onclick: () => void this.reloadSkills() }, "Reload"),
        ),
        errors.length ? el("p", { class: "modal-error" }, errors.join("; ")) : null,
        rows.length
          ? el("div", { class: "skill-list" }, ...rows)
          : el("p", { class: "modal-status" }, "No skills discovered."),
        this.deps.activeThreadId()
          ? null
          : el("p", { class: "modal-status" }, `Reload ${NO_THREAD.charAt(0).toLowerCase()}${NO_THREAD.slice(1)}`),
      ),
    );
  }

  private async reloadSkills(): Promise<void> {
    const threadId = this.deps.activeThreadId();
    if (!threadId) {
      this.fail(NO_THREAD);
      return;
    }
    const done = await this.call<unknown>("skills/reload", { threadId });
    if (done === null) return;
    await this.renderSkills();
  }

  private row(label: string, value: string): HTMLElement {
    return el(
      "div",
      { class: "inspector-row" },
      el("span", { class: "row-label" }, label),
      el("span", { class: "row-value" }, value),
    );
  }
}
