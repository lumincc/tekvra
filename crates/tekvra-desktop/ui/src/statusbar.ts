// Status bar: connection state, model, approval mode, and token usage
// (`thread/tokenUsage/updated` feeds `setUsage`).

import { el } from "./dom";
import type { TokenUsage } from "./types";

export class StatusBar {
  private readonly conn: HTMLElement;
  private readonly model: HTMLElement;
  private readonly mode: HTMLElement;
  private readonly usage: HTMLElement;
  private connection: "connected" | "disconnected" = "connected";

  constructor(root: HTMLElement) {
    this.conn = el("span", { class: "status-cell conn connected" }, "connected");
    this.model = el("span", { class: "status-cell" }, "model —");
    this.mode = el("span", { class: "status-cell" }, "mode —");
    this.usage = el("span", { class: "status-cell usage" }, "usage —");
    root.replaceChildren(this.conn, this.model, this.mode, this.usage);
  }

  isDisconnected(): boolean {
    return this.connection === "disconnected";
  }

  setConnection(state: "connected" | "disconnected"): void {
    this.connection = state;
    this.conn.textContent = state;
    this.conn.className = `status-cell conn ${state}`;
  }

  setModel(model: string, provider: string): void {
    this.model.textContent = `${provider}/${model}`;
  }

  setMode(approvalPolicy: string): void {
    this.mode.textContent = `mode ${approvalPolicy}`;
  }

  setUsage(usage: TokenUsage): void {
    const total = usage.total;
    const budget = usage.remainingBudget
      ? ` · budget $${usage.remainingBudget.remainingUsd.toFixed(2)}`
      : "";
    this.usage.textContent =
      `tok ${total.totalTokens} (in ${total.inputTokens}, cached ${total.cachedInputTokens}, ` +
      `out ${total.outputTokens}, reasoning ${total.reasoningOutputTokens})${budget}`;
  }
}
