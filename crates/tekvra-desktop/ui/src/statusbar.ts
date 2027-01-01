// Status bar: connection state (from host events, design D4), workspace, model, approval
// policy, and token usage. The reconnect action is the host's in-place restart.

import { el } from "./dom";
import type { RpcClient } from "./rpc";
import type { ConnectionEvent, TokenUsage, UsageRead } from "./types";

export type UsageLike = TokenUsage | UsageRead["usage"];

/** A policy string, or a compact label for the granular object form. */
export function policyLabel(policy: string | Record<string, unknown>): string {
  return typeof policy === "string" ? policy : "granular";
}

export class StatusBar {
  private readonly conn: HTMLElement;
  private readonly connText: HTMLElement;
  private readonly reconnect: HTMLButtonElement;
  private readonly model: HTMLElement;
  private readonly mode: HTMLElement;
  private readonly workspace: HTMLElement;
  private readonly usage: HTMLElement;
  private readonly gear: HTMLButtonElement;
  private readonly queueButton: HTMLButtonElement;
  private readonly inspectButton: HTMLButtonElement;
  private readonly changesButton: HTMLButtonElement;
  private readonly aimachipButton: HTMLButtonElement;
  private readonly aimachipStatus: HTMLElement;
  private readonly testStatus: HTMLElement;
  private state: ConnectionEvent["state"] = "connecting";
  private modelProvider = "";
  private modelOverride: string | null = null;
  private onWorkspaceClick: () => void = () => undefined;
  private onSettingsClick: () => void = () => undefined;
  private onQueueClick: () => void = () => undefined;
  private onInspectClick: () => void = () => undefined;
  private onChangesClick: () => void = () => undefined;
  private onAimachipClick: () => void = () => undefined;

  constructor(root: HTMLElement, rpc: RpcClient) {
    this.connText = el("span", { class: "conn-text" }, "connecting");
    this.reconnect = el("button", {
      class: "reconnect hidden",
      type: "button",
      title: "Respawn the backend in place",
      onclick: () => void rpc.restart().catch(() => undefined),
    }, "Reconnect") as HTMLButtonElement;
    this.conn = el("span", { class: "status-cell conn connecting" }, this.connText, this.reconnect);
    this.model = el("span", { class: "status-cell model", title: "active model (settings: gear)" }, "model —");
    this.mode = el("span", { class: "status-cell", title: "approval policy of the active thread" }, "mode —");
    this.workspace = el("span", {
      class: "status-cell workspace clickable",
      role: "button",
      tabindex: "0",
      title: "backend working directory (click to choose)",
      onclick: () => this.onWorkspaceClick(),
      onkeydown: (event) => {
        if ((event as KeyboardEvent).key === "Enter") this.onWorkspaceClick();
      },
    }, "workspace —");
    this.usage = el("span", { class: "status-cell usage" }, "usage —");
    this.gear = el("button", {
      class: "settings-gear",
      type: "button",
      title: "Settings",
      "aria-label": "Settings",
      onclick: () => this.onSettingsClick(),
    }, "⚙") as HTMLButtonElement;
    this.queueButton = el("button", {
      class: "queue-button",
      type: "button",
      title: "Queued prompts (sent while a turn runs)",
      "aria-label": "Queue",
      onclick: () => this.onQueueClick(),
    }, "queue 0") as HTMLButtonElement;
    this.changesButton = el("button", {
      class: "changes-button",
      type: "button",
      title: "Changes: every file this session mutated, its diff, and per-turn rewind",
      "aria-label": "Changes",
      onclick: () => this.onChangesClick(),
    }, "changes") as HTMLButtonElement;
    this.inspectButton = el("button", {
      class: "inspect-button",
      type: "button",
      title: "Inspectors: context, usage, goal, memory, skills",
      "aria-label": "Inspectors",
      onclick: () => this.onInspectClick(),
    }, "inspect") as HTMLButtonElement;
    this.aimachipButton = el("button", {
      class: "aimachip-button",
      type: "button",
      title: "Open the Aimachip platform in its own window",
      "aria-label": "Aimachip",
      onclick: () => this.onAimachipClick(),
    }, "aimachip") as HTMLButtonElement;
    this.aimachipStatus = el("span", { class: "status-cell aimachip-status" }, "aimachip —");
    this.testStatus = el("span", { class: "status-cell test-status hidden" }, "Running test");
    root.replaceChildren(this.conn, this.workspace, this.model, this.mode, this.usage, this.queueButton, this.changesButton, this.inspectButton, this.aimachipButton, this.aimachipStatus, this.testStatus, this.gear);
  }

  /** Reflects the live queue size from `turn/queue/updated` snapshots. */
  setQueueCount(count: number): void {
    this.queueButton.textContent = `queue ${count}`;
  }

  /** Registers the handler that opens the queue panel (set by main once built). */
  setQueueClickHandler(handler: () => void): void {
    this.onQueueClick = handler;
  }

  /** Registers the handler that opens the inspectors dialog (set by main once built). */
  setInspectClickHandler(handler: () => void): void {
    this.onInspectClick = handler;
  }

  /** Registers the handler that toggles the phase-4 changes column (set by main once built). */
  setChangesClickHandler(handler: () => void): void {
    this.onChangesClick = handler;
  }

  /** Registers the handler that opens the remote Aimachip window (set by main once built). */
  setAimachipClickHandler(handler: () => void): void {
    this.onAimachipClick = handler;
  }

  /** Shows the latest Aimachip download outcome (Phase 3 handoff prep). */
  setAimachipDownload(text: string): void {
    this.aimachipStatus.textContent = text;
  }

  /** Shows `Running test` while a firmware flash or check is active. */
  setRunningTest(running: boolean): void {
    this.testStatus.classList.toggle("hidden", !running);
  }

  /** The composer may send only while a backend is connected. */
  canSend(): boolean {
    return this.state === "connected";
  }

  /** Registers the handler that opens the workspace dialog (set by main once built). */
  setWorkspaceClickHandler(handler: () => void): void {
    this.onWorkspaceClick = handler;
  }

  /** Registers the handler that opens the settings dialog (set by main once built). */
  setSettingsClickHandler(handler: () => void): void {
    this.onSettingsClick = handler;
  }

  isDisconnected(): boolean {
    return this.state === "disconnected";
  }

  setConnection(event: ConnectionEvent): void {
    this.state = event.state;
    this.connText.textContent = event.state;
    this.conn.className = `status-cell conn ${event.state}`;
    this.conn.title = event.cause ?? "";
    if (event.state === "disconnected" && event.cause) {
      this.connText.textContent = `disconnected: ${event.cause}`;
    }
    this.reconnect.classList.toggle("hidden", event.state !== "disconnected");
  }

  setModel(model: string, provider: string): void {
    this.modelProvider = `${provider}/${model}`;
    this.refreshModelCell();
  }

  /**
   * Shows the per-thread override over the thread's default model; the override rides
   * the next `turn/start { model }`.
   */
  setModelOverride(override: string | null): void {
    this.modelOverride = override;
    this.refreshModelCell();
  }

  private refreshModelCell(): void {
    const active = this.modelOverride ?? this.modelProvider;
    this.model.textContent = active === "" ? "model —" : `model ${active}`;
    this.model.title = this.modelOverride
      ? `active model ${this.modelOverride} (per-thread override; settings: gear)`
      : "active model (settings: gear)";
  }

  setMode(policy: string | Record<string, unknown>): void {
    this.mode.textContent = `mode ${policyLabel(policy)}`;
  }

  setWorkspace(path: string | null): void {
    this.workspace.textContent = path ? `workspace ${path}` : "workspace —";
    this.workspace.title = path ?? "backend working directory";
  }

  setUsage(usage: UsageLike): void {
    const total = "total" in usage ? usage.total : usage;
    const budget = "remainingBudget" in usage && usage.remainingBudget
      ? ` · budget $${usage.remainingBudget.remainingUsd.toFixed(2)}`
      : "costUsd" in usage
        ? ` · $${usage.costUsd.toFixed(4)}`
        : "";
    this.usage.textContent =
      `tok ${total.totalTokens} (in ${total.inputTokens}, cached ${total.cachedInputTokens}, ` +
      `out ${total.outputTokens}, reasoning ${total.reasoningOutputTokens})${budget}`;
  }
}
