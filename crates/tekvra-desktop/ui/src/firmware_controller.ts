// Controller wiring the pure firmware agent to the transcript and the Tests
// view. Chat is the entry: a firmware intent in the composer opens the
// confirmation card here instead of a backend turn. Tests is the record:
// both surfaces render from one FirmwareRunStore, so progress survives
// switching. Execution goes through the injected runner; the launched app
// uses the simulated runner (design §10 calls for a fake runner in the
// walkthrough) until the host wires the backend tools in.

import { el } from "./dom.ts";
import {
  FirmwareRunStore,
  SimulatedFirmwareRunner,
  buildPlan,
  defaultSetup,
  evaluateGates,
  executeRun,
  loadRuns,
  loadSetup,
  missingQuestion,
  parseRequest,
  planDryRun,
  saveRuns,
  saveSetup,
  type ConfirmationPlan,
  type FirmwareRun,
  type FirmwareSetup,
  type GateEnv,
  type StorageLike,
} from "./firmware_agent.ts";
import { RunCard, TestsView, renderConfirmationCard, type FirmwareCardActions } from "./firmware_views.ts";
import type { Transcript } from "./transcript.ts";
import type { AimachipDownloadPayload } from "./aimachip_download.ts";

export interface FirmwareControllerDeps {
  /** The transcript that owns the current turn (active session or empty). */
  transcript: () => Transcript;
  /** Approval policy of the active thread; `plan` blocks flash writes. */
  approvalPolicy: () => string;
  /** Shows the Tests view; called when a run changes while Tests is open. */
  testsOpen: () => boolean;
  onTestsChange: () => void;
  /** Status-bar "Running test" indicator. */
  setRunningTest: (running: boolean) => void;
  /** Opens Settings (Change limit / Edit rules). */
  openSettings: () => void;
  /** Opens the Aimachip window at the product firmware view. */
  openPlatform: () => void;
  /** Switches to the Tests view with this run's detail column open. */
  openTests: (run: FirmwareRun) => void;
  /** The detail column closed; the shell drops its grid slot. */
  onDetailClosed: () => void;
  /** The detail column opened; the shell adds its grid slot. */
  onDetailOpened: () => void;
}

function storageOrNull(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export class FirmwareController {
  readonly store: FirmwareRunStore;
  private readonly tests: TestsView;
  private setup: FirmwareSetup;
  private lastDownload: FirmwareSetup | null = null;
  private readonly runner: SimulatedFirmwareRunner;
  private readonly storage: StorageLike | null;
  private denyRules: string[] = [];
  private spendUsed = 0.42;
  private readonly spendCap: number | null = 2;
  private binaryPresent = true;
  private downloadFailed = false;
  private readonly runCards = new Map<string, RunCard>();

  constructor(
    private readonly deps: FirmwareControllerDeps,
    testsRoot: HTMLElement,
    detailRoot: HTMLElement,
  ) {
    this.storage = storageOrNull();
    this.setup = this.storage ? (loadSetup(this.storage) ?? defaultSetup()) : defaultSetup();
    const params = new URLSearchParams(globalThis.location?.search ?? "");
    this.binaryPresent = params.get("fw-binary") !== "missing";
    this.runner = new SimulatedFirmwareRunner({
      probeLog: params.get("fw-probe") === "missing" ? "Chip id read\n" : undefined,
      flashExit: Number(params.get("fw-flash-exit") ?? 0) || 0,
      delayMs: Number(params.get("fw-delay") ?? 0) || 0,
    });
    this.store = new FirmwareRunStore({
      onChange: (run) => {
        this.persist();
        const card = this.runCards.get(run.id);
        if (card) card.update(run);
        if (this.deps.testsOpen()) this.deps.onTestsChange();
        this.deps.setRunningTest(run.status === "flashing" || run.status === "checking");
      },
    });
    if (this.storage) {
      const saved = loadRuns(this.storage);
      if (saved.length > 0) this.store.restore(saved);
    }
    const actions: FirmwareCardActions = {
      onFlash: (run) => void this.flash(run),
      onDryRun: (run) => this.dryRun(run),
      onChange: (run) => this.editSlots(run),
      onCancel: (run) => this.cancel(run),
      onStop: (run) => this.store.stop(run),
      onAction: (run, action) => this.handleAction(run, action),
      onOpenInPlatform: () => this.deps.openPlatform(),
      onViewReport: (run) => this.openReport(run),
    };
    this.tests = new TestsView(
      this.store,
      () => ({
        offline: !globalThis.navigator?.onLine,
        webAppLoading: false,
        authRequired: false,
        binaryPresent: this.binaryPresent,
        downloadFailed: this.downloadFailed,
        savedSetup: this.storage ? loadSetup(this.storage) : this.setup,
      }),
      { ...actions, onPrimary: () => undefined, onCloseDetail: () => this.deps.onDetailClosed(), onDetailOpened: () => this.deps.onDetailOpened() },
    );
    testsRoot.append(this.tests.element());
    detailRoot.append(this.tests.detailElement());
  }

  testsElement(): HTMLElement {
    return this.tests.element();
  }

  detailElement(): HTMLElement {
    return this.tests.detailElement();
  }

  renderTests(): void {
    this.tests.render();
  }

  /** Opens one run's detail column in the Tests view. */
  openDetail(run: FirmwareRun): void {
    this.tests.open(run);
  }

  /** Whether a message is a firmware intent the agent answers locally. */
  isFirmwareText(text: string): boolean {
    return parseRequest(text, { lastDownload: this.lastDownload, lastSetup: this.setup }).intent !== "none";
  }

  private env(): GateEnv {
    return {
      mode: this.deps.approvalPolicy(),
      denyRules: this.denyRules,
      spendUsed: this.spendUsed,
      spendCap: this.spendCap,
      capScope: "session",
      binaryPresent: this.binaryPresent,
    };
  }

  private persist(): void {
    if (!this.storage) return;
    saveSetup(this.storage, this.setup);
    saveRuns(this.storage, this.store.list().slice().reverse());
  }

  /** Handles one composer message; returns true when the agent answered. */
  handleText(text: string): boolean {
    const parsed = parseRequest(text, { lastDownload: this.lastDownload, lastSetup: this.setup });
    if (parsed.intent === "none") return false;
    this.setup = { ...this.setup, ...parsed.slots };
    if (parsed.missing) {
      this.renderQuestion(parsed.missing, text);
      return true;
    }
    if (parsed.intent === "status" || parsed.intent === "troubleshoot") {
      this.renderStatus(parsed.intent === "troubleshoot");
      return true;
    }
    const kind = parsed.intent === "test" ? "probe" : "flash";
    if (parsed.intent === "dry_run") {
      const plan = planDryRun("flash", this.setup);
      if ("error" in plan) {
        this.deps.transcript().appendNode(el("div", { class: "card note" }, `Dry run blocked: ${plan.error}`));
        return true;
      }
      const run = this.store.create(plan);
      this.store.markDryRun(run);
      this.renderRunCard(run);
      return true;
    }
    const plan = buildPlan(kind, this.setup);
    if ("error" in plan) {
      this.deps.transcript().appendNode(el("div", { class: "card note" }, plan.error));
      return true;
    }
    const run = this.store.create(plan);
    this.renderConfirmation(run, plan);
    return true;
  }

  private renderConfirmation(run: FirmwareRun, plan: ConfirmationPlan): void {
    const gate = evaluateGates(plan, this.env());
    const card = renderConfirmationCard(plan, this.env(), gate, this.cardActions(), run);
    this.deps.transcript().appendNode(card);
  }

  private cardActions(): FirmwareCardActions {
    return {
      onFlash: (run) => void this.flash(run),
      onDryRun: (run) => this.dryRun(run),
      onChange: (run) => this.editSlots(run),
      onCancel: (run) => this.cancel(run),
      onStop: (run) => this.store.stop(run),
      onAction: (run, action) => this.handleAction(run, action),
      onOpenInPlatform: () => this.deps.openPlatform(),
      onViewReport: (run) => this.openReport(run),
    };
  }

  private async flash(run: FirmwareRun): Promise<void> {
    const gate = evaluateGates(run.plan, this.env());
    if (!gate.allowed) {
      this.store.block(run, gate.kind === "spend_cap_exceeded" ? "spend_cap_exceeded" : "invalid_input");
      // Re-render the confirmation card so the block (and Change limit /
      // Edit rules) is visible where the user was reading.
      this.renderConfirmation(run, run.plan);
      return;
    }
    if (!this.binaryPresent) {
      this.store.failWith(run, "binary_missing", "flash");
      this.renderRunCard(run);
      return;
    }
    // The run card renders from the start so Flashing..., Pause log, and
    // Stop test are visible while the runner streams.
    this.renderRunCard(run);
    await executeRun(this.store, run, this.runner, {
      reportPath: `reports/${run.id}.json`,
      checkPattern: run.setup.expectedPattern,
    });
    if (this.deps.testsOpen()) this.deps.onTestsChange();
  }

  private dryRun(run: FirmwareRun): void {
    // Dry run re-plans from the current setup and runs nothing.
    const plan = planDryRun(run.kind, this.setup);
    if ("error" in plan) return;
    this.store.markDryRun(run);
    const card = renderConfirmationCard(plan, this.env(), { allowed: true }, this.cardActions(), run, "Dry run");
    this.deps.transcript().appendNode(el("div", { class: "card note" }, "Dry run. Nothing ran."));
    this.deps.transcript().appendNode(card);
  }

  private cancel(run: FirmwareRun): void {
    this.store.cancel(run);
    const card = renderConfirmationCard(run.plan, this.env(), { allowed: true }, this.cardActions(), run, "Cancelled. Nothing was written.");
    this.deps.transcript().appendNode(card);
    this.deps.transcript().appendNode(
      el(
        "div",
        { class: "card note" },
        el(
          "div",
          { class: "fw-actions" },
          el("button", { class: "fw-btn", type: "button", onclick: () => this.dryRun(run) }, "Dry run"),
          el("button", { class: "fw-btn", type: "button", onclick: () => this.editSlots(run) }, "Pick another device"),
          el("button", { class: "fw-btn", type: "button", onclick: () => this.renderConfirmation(run, run.plan) }, "Ask again"),
        ),
      ),
    );
  }

  private editSlots(run: FirmwareRun): void {
    const input = el("input", { class: "fw-slot-input", value: run.setup.port ?? "", placeholder: "Port, e.g. COM3" }) as HTMLInputElement;
    const card = el(
      "div",
      { class: "card fw-edit", "data-testid": "firmware-edit" },
      el("p", {}, "Change the device, then review the refreshed card."),
      input,
      el(
        "div",
        { class: "fw-actions" },
        el(
          "button",
          {
            class: "primary",
            type: "button",
            onclick: () => {
              const port = input.value.trim().toUpperCase();
              if (!port) return;
              this.setup = { ...this.setup, port };
              const plan = buildPlan(run.kind, this.setup);
              if ("error" in plan) return;
              const fresh = this.store.create(plan);
              this.renderConfirmation(fresh, plan);
            },
          },
          "Update card",
        ),
      ),
    );
    this.deps.transcript().appendNode(card);
  }

  private renderQuestion(missing: "firmware" | "port" | "config", original: string): void {
    const input = el("input", { class: "fw-slot-input", placeholder: missing === "port" ? "Port, e.g. COM3" : missing === "firmware" ? "Firmware file, e.g. firmware.bin" : "Board config file" }) as HTMLInputElement;
    this.deps.transcript().appendNode(
      el(
        "div",
        { class: "card fw-question", "data-testid": "firmware-question" },
        el("p", {}, missingQuestion(missing)),
        input,
        el(
          "button",
          {
            class: "primary",
            type: "button",
            onclick: () => {
              const value = input.value.trim();
              if (!value) return;
              this.handleText(`${original} ${value}`);
            },
          },
          "Continue",
        ),
      ),
    );
  }

  private renderStatus(troubleshoot: boolean): void {
    const latest = this.store.list()[0];
    if (!latest) {
      this.deps.transcript().appendNode(el("div", { class: "card note" }, "No test runs yet."));
      return;
    }
    this.deps.transcript().appendNode(
      el(
        "div",
        { class: "card note" },
        troubleshoot && latest.firstFailure
          ? `Last run failed at ${latest.firstFailure.step.name}. ${latest.firstFailure.kind}`
          : `Last run ${latest.id} is ${latest.status}.`,
      ),
    );
  }

  private renderRunCard(run: FirmwareRun): void {
    if (this.runCards.has(run.id)) {
      this.runCards.get(run.id)?.update(run);
      return;
    }
    const card = new RunCard(run, this.cardActions());
    this.runCards.set(run.id, card);
    this.deps.transcript().appendNode(card.element());
  }

  private handleAction(run: FirmwareRun, action: string): void {
    switch (action) {
      case "Pause log":
        this.store.setLogPaused(run, true);
        break;
      case "Resume log":
        this.store.setLogPaused(run, false);
        break;
      case "Change limit":
      case "Edit rules":
        this.deps.openSettings();
        break;
      case "View log":
      case "View report":
        this.openReport(run);
        break;
      case "Open in platform":
        this.deps.openPlatform();
        break;
      case "Retry":
      case "Retry check":
      case "Re-flash":
      case "Ask again":
        this.renderConfirmation(run, run.plan);
        break;
      case "Dry run":
        this.dryRun(run);
        break;
      case "Pick another device":
      case "Scan again":
      case "Pick a port":
        this.editSlots(run);
        break;
      case "Retry download":
        this.deps.openPlatform();
        break;
      default:
        break;
    }
  }

  private openReport(run: FirmwareRun): void {
    this.deps.openTests(run);
  }

  /** Aimachip download handoff: success seeds the firmware slot; failure
   *  surfaces as a chat note and a Tests download-failure state. */
  handleDownload(payload: AimachipDownloadPayload): void {
    if (!payload.success || !payload.path) {
      this.downloadFailed = true;
      this.deps.transcript().appendNode(el("div", { class: "card note" }, "Download failed."));
      if (this.deps.testsOpen()) this.deps.onTestsChange();
      return;
    }
    this.downloadFailed = false;
    const file = payload.path.split("/").pop() ?? payload.path;
    this.lastDownload = { ...this.setup, firmwareName: file, firmwarePath: payload.path, source: "Aimachip download" };
    this.setup = this.lastDownload;
    this.persist();
    if (this.deps.testsOpen()) this.deps.onTestsChange();
  }

  /** Seeded firmware for walkthroughs when the platform cannot produce one. */
  seedDownload(): void {
    this.handleDownload({
      kind: "aimachip-download",
      url: "https://agent.aimachip.com/firmware.bin",
      path: "/data/aimachip/downloads/firmware.bin",
      success: true,
    });
  }

  // Test hooks for the launched-app walkthrough.
  setDenyRules(rules: string[]): void {
    this.denyRules = rules;
  }
  setSpend(used: number): void {
    this.spendUsed = used;
  }
  setBinaryPresent(present: boolean): void {
    this.binaryPresent = present;
  }
}
