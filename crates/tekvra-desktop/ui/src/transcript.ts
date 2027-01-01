// Transcript rendering: appends content in notification arrival order — reasoning
// deltas, agent message deltas, command cards with output, file-change diff cards,
// plan cards, warnings, progress lines — batched through requestAnimationFrame.

import { TextSink, el, textNode } from "./dom";
import { renderMarkdownDocument } from "./markdown";
import type {
  CommandExecutionItem,
  DynamicToolCallItem,
  FileChangeItem,
  InboundMsg,
  ThreadItem,
} from "./types";

const SCROLL_NEAR_BOTTOM = 90;
/** Turns kept mounted; older turns sit in `detached` and remount on scroll-up. */
const WINDOW_TURNS = 60;

interface Card {
  root: HTMLElement;
  kind: ThreadItem["type"];
  commandText?: HTMLElement;
  output?: HTMLElement;
  diffBody?: HTMLElement;
  messageText?: HTMLElement;
  reasoningText?: HTMLElement;
  sink?: TextSink;
}

interface TurnView {
  root: HTMLElement;
  body: HTMLElement;
  statusChip: HTMLElement;
  cards: Map<string, Card>;
  diffCard?: HTMLElement;
  diffBody?: HTMLElement;
}

/** Renders a unified diff as colored lines (single column, +/- coloring). */
export function renderUnifiedDiff(diff: string): HTMLElement {
  const body = el("div", { class: "diff" });
  for (const line of diff.split("\n")) {
    if (line === "") continue;
    let cls = "diff-ctx";
    if (line.startsWith("+++") || line.startsWith("---")) cls = "diff-file";
    else if (line.startsWith("@@")) cls = "diff-hunk";
    else if (line.startsWith("+")) cls = "diff-add";
    else if (line.startsWith("-")) cls = "diff-del";
    body.append(el("div", { class: `diff-line ${cls}` }, line));
  }
  return body;
}

function statusChip(status: string): HTMLElement {
  return el("span", { class: `chip chip-${status}` }, status);
}

export class Transcript {
  private turns = new Map<string, TurnView>();
  private currentTurn: TurnView | null = null;
  private turnCounter = 0;
  /** Turns scrolled out of the mounted window, oldest first, with their heights. */
  private detached: Array<{ view: TurnView; height: number }> = [];
  private spacerTop: HTMLElement | null = null;

  constructor(private readonly root: HTMLElement) {
    this.root.addEventListener("scroll", () => this.onScroll());
  }

  /** Appends a client-side card (firmware confirmation/run cards) to the current turn. */
  appendNode(node: HTMLElement): void {
    this.ensureTurn("");
    this.currentTurn?.body.append(node);
    this.autoscroll();
  }

  /** Adds the locally composed user message (the turn/start result is not re-rendered). */
  addUserMessage(text: string): void {
    this.ensureTurn("pending");
    this.currentTurn?.body.append(
      el("div", { class: "card message user" }, el("div", { class: "bubble" }, text)),
    );
    this.autoscroll();
  }

  /** Applies one notification frame to the transcript. */
  handle(msg: InboundMsg): void {
    if (msg.kind !== "notification" || !msg.method) return;
    const params = (msg.params ?? {}) as Record<string, unknown>;
    switch (msg.method) {
      case "turn/started":
        this.onTurnStarted(params);
        break;
      case "turn/completed":
        this.onTurnCompleted(params);
        break;
      case "turn/refused":
        this.ensureTurn(String(params.threadId ?? ""));
        this.note(`turn refused: ${String(params.reason ?? "")}`);
        break;
      case "item/started":
        this.onItemStarted(params);
        break;
      case "item/reasoning/summaryTextDelta":
        this.appendDelta(params);
        break;
      case "item/agentMessage/delta":
        this.appendDelta(params);
        break;
      case "item/commandExecution/outputDelta":
        this.appendCommandOutput(params);
        break;
      case "item/completed":
        this.onItemCompleted(params);
        break;
      case "turn/diff/updated":
        this.onDiffUpdated(params);
        break;
      case "turn/plan/updated":
        this.onPlanUpdated(params);
        break;
      case "configWarning":
        this.ensureTurn("");
        this.warning(String(params.summary ?? "config warning"), String(params.details ?? ""));
        break;
      case "thread/tokenUsage/updated":
        // Consumed by the status bar (main.ts subscribes separately).
        break;
      case "mcp/progress": {
        const total = params.total == null ? "?" : String(params.total);
        this.note(
          `mcp ${String(params.server ?? "")}/${String(params.tool ?? "")}: ${String(params.progress ?? "")}/${total} ${params.message == null ? "" : String(params.message)}`,
        );
        break;
      }
      default:
        break;
    }
    this.autoscroll();
  }

  /** Marks every open turn as ended when the backend goes away. */
  markDisconnected(): void {
    for (const view of this.turns.values()) {
      view.statusChip.textContent = "disconnected";
      view.statusChip.className = "chip chip-failed";
    }
  }

  private onTurnStarted(params: Record<string, unknown>): void {
    const turn = params.turn as { id?: string } | undefined;
    const view = this.ensureTurn(String(params.threadId ?? ""), turn?.id);
    view.statusChip.textContent = "running";
    view.statusChip.className = "chip chip-inProgress";
  }

  private onTurnCompleted(params: Record<string, unknown>): void {
    const turn = params.turn as { id?: string; status?: string } | undefined;
    if (!turn?.id) return;
    const view = this.turns.get(turn.id);
    if (!view) return;
    view.statusChip.textContent = turn.status ?? "completed";
    view.statusChip.className = `chip chip-${turn.status ?? "completed"}`;
  }

  private onItemStarted(params: Record<string, unknown>): void {
    const item = params.item as ThreadItem | undefined;
    if (!item) return;
    const view = this.currentTurn;
    if (!view) return;
    const card = this.createCard(item);
    view.cards.set(item.id, card);
    view.body.append(card.root);
  }

  private onItemCompleted(params: Record<string, unknown>): void {
    const item = params.item as ThreadItem | undefined;
    if (!item) return;
    const view = this.currentTurn;
    if (!view) return;
    const card = view.cards.get(item.id) ?? this.createCard(item);
    view.cards.set(item.id, card);
    if (card.root.parentElement !== view.body) view.body.append(card.root);
    this.finalizeCard(card, item);
  }

  /** Clears the transcript and forgets its turn views (fresh thread, backend restart). */
  reset(): void {
    this.turns.clear();
    this.currentTurn = null;
    this.turnCounter = 0;
    this.detached = [];
    this.spacerTop = null;
    this.root.replaceChildren();
  }

  /** Renders a restored (historical) thread: completed items only, in protocol order. */
  restoreThread(thread: {
    id: string;
    turns: Array<{ id: string; items: ThreadItem[]; status: string }>;
  }): void {
    this.reset();
    for (const turn of thread.turns) {
      const view = this.ensureTurn(thread.id, turn.id);
      view.statusChip.textContent = turn.status;
      view.statusChip.className = `chip chip-${turn.status}`;
      for (const item of turn.items) {
        if (item.type === "userMessage") {
          const text = item.content.find((c) => c.type === "text");
          if (text && "text" in text) {
            view.body.append(
              el("div", { class: "card message user" }, el("div", { class: "bubble" }, text.text)),
            );
          }
          continue;
        }
        const card = this.createCard(item);
        view.cards.set(item.id, card);
        view.body.append(card.root);
        this.finalizeCard(card, item);
      }
    }
    this.trimWindow();
    this.autoscroll();
  }

  private finalizeCard(card: Card, item: ThreadItem): void {
    switch (item.type) {
      case "reasoning": {
        if (card.reasoningText) card.reasoningText.textContent = item.summary.join("\n");
        break;
      }
      case "agentMessage": {
        // Replace the streaming text node with rendered Markdown in place.
        const rendered = el("div", { class: "markdown" });
        rendered.append(renderMarkdownDocument(item.text));
        card.messageText?.replaceWith(rendered);
        card.messageText = rendered;
        break;
      }
      case "commandExecution": {
        const cmd = item as CommandExecutionItem;
        if (card.commandText) card.commandText.textContent = cmd.command;
        if (cmd.aggregatedOutput && card.output) card.output.textContent = cmd.aggregatedOutput;
        card.root
          .querySelectorAll(".chip")
          .forEach((chip) => chip.replaceWith(statusChip(cmd.status)));
        break;
      }
      case "fileChange": {
        const file = item as FileChangeItem;
        card.diffBody?.replaceChildren();
        for (const change of file.changes) {
          card.diffBody?.append(
            el("div", { class: "diff-filehead" }, change.path),
            renderUnifiedDiff(change.diff),
          );
        }
        card.root
          .querySelectorAll(".chip")
          .forEach((chip) => chip.replaceWith(statusChip(file.status)));
        break;
      }
      case "plan": {
        if (card.messageText) card.messageText.textContent = item.text;
        break;
      }
      case "dynamicToolCall": {
        this.finalizeTodoCard(card, item as DynamicToolCallItem);
        break;
      }
      default:
        break;
    }
  }

  /** Renders `todo_write`'s list with a status chip per entry, replacing any prior list. */
  private finalizeTodoCard(card: Card, item: DynamicToolCallItem): void {
    if (!card.messageText) return;
    const todos = item.arguments?.todos ?? [];
    card.messageText.replaceChildren(
      ...todos.map((todo) =>
        el(
          "div",
          { class: "todo-row" },
          el("span", { class: `chip chip-${todo.status}` }, todo.status),
          el("span", { class: "todo-text" }, todo.content),
        ),
      ),
    );
  }

  private createCard(item: ThreadItem): Card {
    switch (item.type) {
      case "reasoning": {
        const text = textNode();
        const reasoningText = el("div", { class: "reasoning-body" }, text);
        const root = el(
          "div",
          { class: "card reasoning" },
          el("div", { class: "card-label" }, "reasoning"),
          reasoningText,
        );
        return { root, kind: item.type, reasoningText, sink: new TextSink(text) };
      }
      case "agentMessage": {
        const text = textNode();
        const messageText = el("div", { class: "bubble streaming" }, text);
        const root = el(
          "div",
          { class: "card message agent" },
          messageText,
        );
        return { root, kind: item.type, messageText, sink: new TextSink(text) };
      }
      case "commandExecution": {
        const commandText = el("code", {}, item.command === "" ? "(command pending…)" : item.command);
        const output = el("pre", { class: "command-output" });
        const root = el(
          "div",
          { class: "card command" },
          el("div", { class: "card-head" }, statusChip(item.status), commandText),
          output,
        );
        return { root, kind: item.type, commandText, output };
      }
      case "fileChange": {
        const diffBody = el("div", { class: "filechange-body" });
        const root = el(
          "div",
          { class: "card filechange" },
          el("div", { class: "card-head" }, statusChip(item.status), "file change"),
          diffBody,
        );
        return { root, kind: item.type, diffBody };
      }
      case "plan": {
        const planBody = el("div", { class: "plan-body" });
        const root = el(
          "div",
          { class: "card plan" },
          el("div", { class: "card-label" }, "plan"),
          planBody,
        );
        return { root, kind: item.type, messageText: planBody };
      }
      case "dynamicToolCall": {
        // `todo_write` results arrive as a Codex dynamicToolCall whose arguments
        // carry the whole list (task 6.7).
        const body = el("div", { class: "todo-body" });
        const root = el(
          "div",
          { class: "card todo" },
          el("div", { class: "card-label" }, (item as DynamicToolCallItem).tool),
          body,
        );
        return { root, kind: item.type, messageText: body };
      }
      case "userMessage":
      default: {
        const root = el("div", { class: "card message user" }, el("div", { class: "bubble" }));
        return { root, kind: "userMessage" };
      }
    }
  }

  private appendDelta(params: Record<string, unknown>): void {
    const view = this.currentTurn;
    if (!view) return;
    const card = view.cards.get(String(params.itemId ?? ""));
    if (!card?.sink) return;
    const delta = params.delta;
    if (typeof delta === "string" && delta) card.sink.push(delta);
  }

  private appendCommandOutput(params: Record<string, unknown>): void {
    const view = this.currentTurn;
    if (!view) return;
    const card = view.cards.get(String(params.itemId ?? ""));
    const delta = params.delta;
    if (card?.output && typeof delta === "string" && delta) {
      card.output.append(delta);
      card.output.scrollTop = card.output.scrollHeight;
    }
  }

  private onDiffUpdated(params: Record<string, unknown>): void {
    const view = this.currentTurn;
    const diff = params.diff;
    if (!view || typeof diff !== "string") return;
    let body = view.diffBody;
    if (!body) {
      body = el("div");
      view.diffCard = el(
        "div",
        { class: "card turn-diff" },
        el("div", { class: "card-label" }, "turn diff"),
        body,
      );
      view.diffBody = body;
      view.body.append(view.diffCard);
    }
    body.replaceChildren(renderUnifiedDiff(diff));
  }

  private onPlanUpdated(params: Record<string, unknown>): void {
    const view = this.currentTurn;
    if (!view) return;
    const explanation = String(params.explanation ?? "");
    const card = view.cards.get("plan") ?? this.createCard({ type: "plan", id: "plan", text: explanation });
    if (!view.cards.has("plan")) {
      view.cards.set("plan", card);
      view.body.append(card.root);
    }
    if (card.messageText) card.messageText.textContent = explanation;
    const steps = Array.isArray(params.plan) ? (params.plan as Array<{ step?: string; status?: string }>) : [];
    card.root.querySelectorAll(".plan-step").forEach((node) => node.remove());
    for (const step of steps) {
      card.root.append(
        el(
          "div",
          { class: "plan-step" },
          el("span", { class: `chip chip-${step.status ?? "inProgress"}` }, step.status ?? ""),
          String(step.step ?? ""),
        ),
      );
    }
  }

  /**
   * Renders a client-side boundary note: the phase-4 revert outcome (which turn the
   * conversation rewound to, how many paths were restored). It is not a protocol frame,
   * so it never replays from the rollout.
   */
  boundaryNote(text: string): void {
    this.note(text);
  }

  private note(text: string): void {
    const view = this.currentTurn;
    if (!view) return;
    view.body.append(el("div", { class: "card note" }, text));
  }

  private warning(summary: string, details: string): void {
    const view = this.currentTurn;
    if (!view) return;
    view.body.append(
      el(
        "div",
        { class: "card warning" },
        el("strong", {}, summary),
        details ? el("div", { class: "warning-details" }, details) : null,
      ),
    );
  }

  private ensureTurn(threadId: string, turnId?: string): TurnView {
    if (turnId && this.turns.has(turnId)) {
      this.currentTurn = this.turns.get(turnId) as TurnView;
      return this.currentTurn;
    }
    if (this.currentTurn && !turnId && this.currentTurn.statusChip.textContent === "running") {
      return this.currentTurn;
    }
    this.turnCounter += 1;
    const id = turnId ?? `local-${this.turnCounter}`;
    const statusChipNode = el("span", { class: "chip" }, "");
    const body = el("div", { class: "turn-body" });
    const root = el(
      "section",
      { class: "turn", "data-thread": threadId, "data-turn": id },
      el(
        "div",
        { class: "turn-head" },
        el("span", { class: "turn-title" }, `turn ${this.turnCounter}`),
        statusChipNode,
      ),
      body,
    );
    const view: TurnView = { root, body, statusChip: statusChipNode, cards: new Map() };
    this.turns.set(id, view);
    this.currentTurn = view;
    this.root.append(root);
    // Cheap guard: only measure when the mounted count actually exceeds the window.
    if (this.root.childElementCount > WINDOW_TURNS + 2) this.trimWindow();
    return view;
  }

  private autoscroll(): void {
    const distance = this.root.scrollHeight - this.root.scrollTop - this.root.clientHeight;
    if (distance < SCROLL_NEAR_BOTTOM) {
      this.root.scrollTop = this.root.scrollHeight;
    }
  }

  /**
   * Keeps at most [`WINDOW_TURNS`] turns mounted (task 6.7): older turns move to
   * `detached` with their measured height behind a top spacer, so scroll position and
   * the composer stay responsive on long threads. Scrolling back to the top remounts
   * them in reverse order.
   */
  private trimWindow(): void {
    const mounted = Array.from(this.turns.values()).filter((view) => view.root.isConnected);
    const excess = mounted.length - WINDOW_TURNS;
    if (excess <= 0) return;
    for (const view of mounted.slice(0, excess)) {
      const height = view.root.offsetHeight;
      view.root.remove();
      this.detached.unshift({ view, height });
    }
    this.ensureSpacer();
  }

  private ensureSpacer(): void {
    const total = this.detached.reduce((sum, entry) => sum + entry.height, 0);
    if (total === 0) {
      this.spacerTop?.remove();
      this.spacerTop = null;
      return;
    }
    if (!this.spacerTop) {
      this.spacerTop = el("div", { class: "transcript-spacer" });
      this.root.prepend(this.spacerTop);
    }
    this.spacerTop.style.height = `${total}px`;
  }

  /** Remounts one detached turn (oldest first, as the user scrolls up). */
  private popDetached(): void {
    const entry = this.detached.shift();
    if (!entry) return;
    const previousTop = this.root.scrollTop;
    const spacerHeight = entry.height;
    // Newest detached turn goes first among the restored ones.
    const firstMounted = this.spacerTop?.nextElementSibling;
    if (firstMounted) this.root.insertBefore(entry.view.root, firstMounted);
    else this.root.append(entry.view.root);
    this.root.scrollTop = previousTop + spacerHeight - entry.height;
    this.ensureSpacer();
  }

  private onScroll(): void {
    if (!this.spacerTop) return;
    if (this.root.scrollTop > 40) return;
    // Near the top: remount a batch so the user can keep scrolling into history.
    for (let index = 0; index < 10 && this.detached.length > 0; index++) {
      this.popDetached();
    }
  }
}
