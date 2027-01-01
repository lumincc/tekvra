// DOM views for the conversational firmware agent: the confirmation card in
// the transcript, the run card with serial-log tail, and the Tests record
// view with its 340px detail column. Rendering is a pure function of the
// run store, so switching surfaces re-renders the same state.

import { el } from "./dom.ts";
import {
  deriveTestsState,
  failureInfo,
  spendLabel,
  type ConfirmationPlan,
  type FirmwareRun,
  type FirmwareRunStore,
  type GateEnv,
  type GateOutcome,
  type TestsEnv,
} from "./firmware_agent.ts";

export interface FirmwareCardActions {
  onFlash: (run: FirmwareRun) => void;
  onDryRun: (run: FirmwareRun) => void;
  onChange: (run: FirmwareRun) => void;
  onCancel: (run: FirmwareRun) => void;
  onStop: (run: FirmwareRun) => void;
  /** Failure next actions and card secondary actions (Retry, View log, ...). */
  onAction: (run: FirmwareRun, action: string) => void;
  onOpenInPlatform: (run: FirmwareRun) => void;
  onViewReport: (run: FirmwareRun) => void;
}

function row(label: string, value: string): HTMLElement {
  return el("div", { class: "fw-row" }, el("span", { class: "fw-row-label" }, label), el("span", { class: "fw-row-value" }, value));
}

function button(label: string, cls: string, onclick: () => void): HTMLButtonElement {
  return el("button", { class: cls, type: "button", onclick }, label) as HTMLButtonElement;
}

/** Confirmation card (design §4.3): shown before any write. The card is a
 *  transcript card, not the modal approval dialog; buttons are native so
 *  keyboard order is Flash, Dry run, Change, Cancel. */
export function renderConfirmationCard(
  plan: ConfirmationPlan,
  env: GateEnv,
  gate: GateOutcome,
  actions: FirmwareCardActions,
  run: FirmwareRun | null,
  finalState?: string,
): HTMLElement {
  const setup = plan.setup;
  const card = el("div", { class: "card fw-confirm", "data-testid": "firmware-confirmation" });
  const head = el(
    "div",
    { class: "fw-card-head" },
    el("span", { class: "fw-card-title" }, plan.kind === "flash" ? "Confirm flash" : "Confirm test"),
    finalState ? el("span", { class: "chip chip-completed" }, finalState) : null,
  );
  card.append(head);
  const firmware = [setup.firmwareName ?? "—", setup.size != null ? `${setup.size} bytes` : null, setup.source]
    .filter(Boolean)
    .join(" · ");
  card.append(
    row("Firmware", firmware),
    row("Device", setup.port ?? setup.device ?? "—"),
    row("Target", `${setup.driver}, ${setup.chip}, ${setup.address}`),
    el("div", { class: "fw-row" }, el("span", { class: "fw-row-label" }, "Command"), el("code", { class: "fw-command" }, plan.command)),
    row("Mode", env.mode),
  );
  const spend = plan.kind === "flash" ? spendLabel(env) : null;
  if (spend) card.append(row("Spend", spend));
  if (plan.kind === "flash") {
    card.append(el("p", { class: "fw-warning" }, "This writes to the device. Flash has no automatic undo. Re-flash with a known-good file to recover."));
  }
  if (finalState) return card;
  const buttons = el("div", { class: "fw-actions" });
  const target = run;
  if (!gate.allowed) {
    card.append(el("p", { class: "fw-blocked", role: "alert" }, gate.detail));
    if (gate.kind === "spend_cap_exceeded") {
      buttons.append(button("Change limit", "primary", () => actions.onAction(target!, "Change limit")));
    }
    if (gate.kind === "deny_rule") {
      buttons.append(button("Edit rules", "primary", () => actions.onAction(target!, "Edit rules")));
    }
    buttons.append(button("Change", "fw-btn", () => actions.onChange(target!)));
    card.append(buttons);
    return card;
  }
  if (plan.kind === "flash") {
    buttons.append(button("Flash", "primary", () => actions.onFlash(target!)));
    buttons.append(button("Dry run", "fw-btn", () => actions.onDryRun(target!)));
  } else {
    buttons.append(button("Run test", "primary", () => actions.onFlash(target!)));
  }
  buttons.append(button("Change", "fw-btn", () => actions.onChange(target!)));
  if (plan.kind === "flash") buttons.append(button("Cancel", "danger", () => actions.onCancel(target!)));
  card.append(buttons);
  return card;
}

const STATE_TEXT: Record<FirmwareRun["status"], string> = {
  "awaiting-confirmation": "Waiting for confirmation.",
  "dry-run-planned": "Dry run. Nothing ran.",
  flashing: "Flashing...",
  checking: "Checking the device...",
  passed: "Passed",
  failed: "Failed",
  stopped: "Stopped",
  cancelled: "Cancelled. Nothing was written.",
  blocked: "Blocked.",
};

/** Run card (design §6): state, steps, serial-log tail with pause/stop, and
 *  the first failing check expanded with cause and next actions. */
export class RunCard {
  private readonly root: HTMLElement;
  private readonly logEl: HTMLElement;
  private readonly stateEl: HTMLElement;
  private readonly bodyEl: HTMLElement;
  private frozenLog: string | null = null;
  private pinned = false;
  private readonly newOutput: HTMLButtonElement;

  private readonly actions: FirmwareCardActions;

  constructor(
    run: FirmwareRun,
    actions: FirmwareCardActions,
  ) {
    this.actions = actions;
    this.root = el("div", { class: "card fw-run", "data-testid": "firmware-run" });
    this.stateEl = el("div", { class: "fw-card-head" });
    this.bodyEl = el("div", { class: "fw-run-body" });
    this.logEl = el("pre", { class: "fw-log", tabindex: "0", "aria-label": "Serial log" });
    this.logEl.addEventListener("scroll", () => {
      const atBottom = this.logEl.scrollHeight - this.logEl.scrollTop - this.logEl.clientHeight < 24;
      this.pinned = !atBottom;
      this.newOutput.classList.toggle("hidden", !this.pinned);
    });
    this.newOutput = button("New output below", "fw-btn", () => {
      this.pinned = false;
      this.newOutput.classList.add("hidden");
      this.logEl.scrollTop = this.logEl.scrollHeight;
    });
    this.root.append(this.stateEl, this.bodyEl, this.logEl, this.newOutput);
    this.update(run);
  }

  element(): HTMLElement {
    return this.root;
  }

  update(run: FirmwareRun): void {
    this.stateEl.replaceChildren(
      el("span", { class: "fw-card-title" }, `Run ${run.id}`),
      el("span", { class: `chip chip-${run.status === "passed" ? "completed" : run.status === "failed" ? "failed" : "inProgress"}` }, STATE_TEXT[run.status]),
      ...(run.durationMs != null ? [el("span", { class: "fw-duration" }, `${(run.durationMs / 1000).toFixed(1)}s`)] : []),
    );
    const steps = el(
      "div",
      { class: "fw-steps" },
      ...run.steps.map((step) =>
        el(
          "div",
          { class: "fw-step" },
          el("span", { class: `chip chip-${step.status === "passed" ? "completed" : step.status === "failed" ? "failed" : step.status}` }, step.status),
          el("span", { class: "fw-step-name" }, step.name),
          step.detail ? el("span", { class: "fw-step-detail" }, step.detail) : null,
        ),
      ),
    );
    this.bodyEl.replaceChildren(steps);
    if (run.status === "failed" && run.firstFailure) {
      const info = failureInfo(run.firstFailure.kind, run.setup.driver);
      const failure = el(
        "div",
        { class: "fw-failure" },
        el("p", { class: "fw-cause" }, info.cause),
        el(
          "div",
          { class: "fw-actions" },
          ...info.actions.map((action) => button(action, "fw-btn", () => this.actions.onAction(run, action))),
        ),
        el(
          "details",
          { class: "fw-details" },
          el("summary", {}, "Details"),
          el("div", { class: "fw-detail-line" }, `First log line: ${run.log.split("\n")[0] ?? "—"}`),
          el("code", { class: "fw-command" }, run.plan.command),
        ),
      );
      this.bodyEl.append(failure);
    }
    const controls = el("div", { class: "fw-actions" });
    if (run.status === "flashing" || run.status === "checking") {
      controls.append(
        button(run.logPaused ? "Resume log" : "Pause log", "fw-btn", () => {
          if (run.logPaused) {
            this.frozenLog = null;
            this.actions.onAction(run, "Resume log");
          } else {
            this.frozenLog = run.log;
            this.actions.onAction(run, "Pause log");
          }
        }),
        button("Stop test", "danger", () => this.actions.onStop(run)),
      );
    }
    controls.append(
      button("Open in platform", "fw-btn", () => this.actions.onOpenInPlatform(run)),
      button("View report", "fw-btn", () => this.actions.onViewReport(run)),
    );
    this.bodyEl.append(controls);
    // Pause freezes the visible tail; the store keeps accruing output.
    const visible = this.frozenLog ?? run.log;
    if (this.logEl.textContent !== visible) this.logEl.textContent = visible;
    if (!this.pinned) this.logEl.scrollTop = this.logEl.scrollHeight;
  }
}

/** Tests view (design §8): the record. Same store as chat, so a run started
 *  in chat appears here with the same state, and vice versa. */
export class TestsView {
  private readonly root: HTMLElement;
  private readonly detailRoot: HTMLElement;
  private selected: FirmwareRun | null = null;

  private readonly store: FirmwareRunStore;
  private readonly env: () => TestsEnv;
  private readonly actions: FirmwareCardActions & {
    onPrimary: (state: string) => void;
    onCloseDetail: () => void;
    onDetailOpened: () => void;
  };

  constructor(
    store: FirmwareRunStore,
    env: () => TestsEnv,
    actions: FirmwareCardActions & {
      onPrimary: (state: string) => void;
      onCloseDetail: () => void;
      onDetailOpened: () => void;
    },
  ) {
    this.store = store;
    this.env = env;
    this.actions = actions;
    this.root = el("section", { class: "tests-view", "data-testid": "tests-view" });
    this.detailRoot = el("aside", { class: "tests-detail hidden", "data-testid": "tests-detail" });
  }

  element(): HTMLElement {
    return this.root;
  }

  detailElement(): HTMLElement {
    return this.detailRoot;
  }

  render(): void {
    const runs = this.store.list();
    const derived = deriveTestsState(runs, this.env());
    this.root.replaceChildren(
      el("div", { class: "tests-head" }, el("h2", {}, "Tests"), el("span", { class: "tests-state" }, derived.heading)),
      el(
        "div",
        { class: "tests-banner" },
        el("span", {}, derived.heading),
        button(derived.primaryAction, "primary", () => this.actions.onPrimary(derived.state)),
      ),
      runs.length === 0
        ? el("p", { class: "tests-empty" }, "No test runs yet.")
        : el(
            "div",
            { class: "tests-list" },
            ...runs.map((run) =>
              el(
                "div",
                {
                  class: `tests-row${this.selected?.id === run.id ? " selected" : ""}`,
                  role: "button",
                  tabindex: "0",
                  "data-testid": "tests-row",
                  onclick: () => this.open(run),
                  onkeydown: (event) => {
                    if ((event as KeyboardEvent).key === "Enter") this.open(run);
                  },
                },
                el("span", { class: `chip chip-${run.status === "passed" ? "completed" : run.status === "failed" ? "failed" : "inProgress"}` }, run.status),
                el("span", { class: "tests-run-title" }, `${run.setup.firmwareName ?? "—"} on ${run.setup.port ?? "—"}`),
                ...(run.durationMs != null ? [el("span", { class: "fw-duration" }, `${(run.durationMs / 1000).toFixed(1)}s`)] : []),
              ),
            ),
          ),
    );
  }

  open(run: FirmwareRun): void {
    this.selected = run;
    this.renderDetail(run);
    this.detailRoot.classList.remove("hidden");
    this.actions.onDetailOpened();
    this.render();
  }

  closeDetail(): void {
    this.selected = null;
    this.detailRoot.classList.add("hidden");
    this.render();
  }

  private renderDetail(run: FirmwareRun): void {
    this.detailRoot.replaceChildren(
      el(
        "div",
        { class: "tests-detail-head" },
        el("h3", {}, `Run ${run.id}`),
        button("Close", "fw-btn", () => {
          this.actions.onCloseDetail();
          this.closeDetail();
        }),
      ),
      el(
        "div",
        { class: "fw-steps" },
        ...run.steps.map((step) =>
          el(
            "div",
            { class: "fw-step" },
            el("span", { class: `chip chip-${step.status === "passed" ? "completed" : step.status === "failed" ? "failed" : step.status}` }, step.status),
            el("span", { class: "fw-step-name" }, step.name),
            step.argv ? el("code", { class: "fw-command" }, step.argv.join(" ")) : null,
            step.exitCode != null ? el("span", {}, `exit ${step.exitCode}`) : null,
          ),
        ),
      ),
      el("pre", { class: "fw-log" }, run.log || "No serial output yet."),
      ...(run.reportPath
        ? [
            el(
              "div",
              { class: "fw-row" },
              el("span", { class: "fw-row-label" }, "Report"),
              el("code", {}, run.reportPath),
              button("Copy path", "fw-btn", () => void navigator.clipboard?.writeText(run.reportPath ?? "")),
            ),
          ]
        : []),
    );
  }
}
