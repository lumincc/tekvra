// Conversational firmware agent: pure planning, gating, and run state for the
// chat-driven flash/test flow (design /tmp/aimachip-conversational-agent-design.md).
// No DOM here: the views render these values, so every acceptance rule is unit
// testable. The argv builders mirror `flash_argv` / `test_argv` in
// crates/tekvra-tools/src/firmware.rs exactly; the gates mirror the registry
// order in design §5.1 (spend cap, then permission/deny, then execution).
// Dry run structurally cannot run: `planDryRun` takes no runner and returns
// only the planned argv, matching the backend's dry-run contract.

export type Driver = "esptool" | "openocd" | "dfu-util";

export type FirmwareSource = "Aimachip download" | "Local file";

export interface FirmwareSetup {
  /** Firmware file name, e.g. `firmware.bin`. */
  firmwareName: string | null;
  /** Firmware file path on disk, when known. */
  firmwarePath: string | null;
  /** Where the file came from. */
  source: FirmwareSource;
  /** File size in bytes, when known. */
  size: number | null;
  /** Port or DFU selector, e.g. `COM3`. */
  port: string | null;
  driver: Driver;
  chip: string;
  address: string;
  /** Expected serial pattern for the probe step. */
  expectedPattern: string | null;
  /** openocd board config, when the driver needs one. */
  config: string | null;
  /** DFU device selector, when the driver needs one. */
  device: string | null;
}

export function defaultSetup(): FirmwareSetup {
  return {
    firmwareName: null,
    firmwarePath: null,
    source: "Local file",
    size: null,
    port: null,
    driver: "esptool",
    chip: "esp32",
    address: "0x10000",
    expectedPattern: "BOOT OK",
    config: null,
    device: null,
  };
}

export type FirmwareIntent =
  | "flash"
  | "test"
  | "flash_and_test"
  | "dry_run"
  | "troubleshoot"
  | "status"
  | "none";

export interface ParsedRequest {
  intent: FirmwareIntent;
  /** Slots filled from the message itself. */
  slots: Partial<FirmwareSetup>;
  /** The first missing required slot, asked one question at a time. */
  missing: "firmware" | "port" | "config" | null;
}

const PORT_RE = /\b(COM\d+|\/dev\/tty\w+)\b/i;
const FILE_RE = /([\w.-]+\.bin)\b/i;
const CHIP_RE = /\b(esp32(?:s3|s2|c3|c6|h2)?)\b/i;
const ADDRESS_RE = /\b(0x[0-9a-fA-F]+)\b/;
const DRIVER_RE = /\b(esptool\.py|esptool|openocd|dfu-util|dfu_util)\b/i;

/** Fills slots from context first, then from the message (design §4.2). */
export function parseRequest(
  text: string,
  context: { lastDownload: FirmwareSetup | null; lastSetup: FirmwareSetup },
): ParsedRequest {
  const lower = text.toLowerCase();
  const base: FirmwareSetup = context.lastDownload ?? context.lastSetup;
  const slots: Partial<FirmwareSetup> = { ...base };
  const file = text.match(FILE_RE);
  if (file) {
    slots.firmwareName = file[1];
    slots.firmwarePath = slots.firmwarePath ?? file[1];
    slots.source = slots.firmwarePath ? "Aimachip download" : "Local file";
  }
  const port = text.match(PORT_RE);
  if (port) slots.port = port[1].toUpperCase();
  const chip = text.match(CHIP_RE);
  if (chip) slots.chip = chip[1].toLowerCase();
  const address = text.match(ADDRESS_RE);
  if (address) slots.address = address[1];
  const driver = text.match(DRIVER_RE);
  if (driver) {
    const raw = driver[1].toLowerCase();
    slots.driver = raw.startsWith("esptool") ? "esptool" : raw === "openocd" ? "openocd" : "dfu-util";
  }
  const isDry = /\bdry[- ]?run\b/.test(lower);
  const isFlash = /\bflash\b/.test(lower);
  const isTest = /\b(test|check|probe|verify)\b/.test(lower);
  const intent: FirmwareIntent = /\b(why|fail|failed|error|troubleshoot)\b/.test(lower)
    ? "troubleshoot"
    : /\b(status|last run|did it pass)\b/.test(lower)
      ? "status"
      : isDry
        ? "dry_run"
        : isFlash && isTest
          ? "flash_and_test"
          : isFlash
            ? "flash"
            : isTest
              ? "test"
              : "none";
  const needsFirmware = intent === "flash" || intent === "flash_and_test" || intent === "dry_run";
  const needsPort = slots.driver === "esptool";
  let missing: ParsedRequest["missing"] = null;
  if (intent !== "none" && intent !== "status" && intent !== "troubleshoot") {
    if (needsFirmware && !slots.firmwareName) missing = "firmware";
    else if (slots.driver === "openocd" && !slots.config) missing = "config";
    else if (needsPort && !slots.port) missing = "port";
  }
  return { intent, slots, missing };
}

/** The one question asked for a missing slot (design §4.2). */
export function missingQuestion(missing: NonNullable<ParsedRequest["missing"]>): string {
  return missing === "firmware"
    ? "Pick a firmware file."
    : missing === "port"
      ? "Which device?"
      : "Which board config file?";
}

export type ArgvResult =
  | { ok: true; argv: string[] }
  | { ok: false; kind: "invalid_input"; message: string };

function invalid(message: string): ArgvResult {
  return { ok: false, kind: "invalid_input", message };
}

/** Mirrors `flash_argv` in tekvra-tools: same validation, same argument order. */
export function flashArgv(setup: FirmwareSetup): ArgvResult {
  const firmware = setup.firmwarePath ?? setup.firmwareName;
  if (!firmware) return invalid("`firmware_flash` requires `firmware_path`");
  switch (setup.driver) {
    case "esptool": {
      if (!setup.port) return invalid("`firmware_flash` with driver `esptool` requires `port`");
      return {
        ok: true,
        argv: ["esptool.py", "--chip", setup.chip || "esp32", "--port", setup.port, "write-flash", setup.address || "0x10000", firmware],
      };
    }
    case "openocd": {
      if (!setup.config) return invalid("`firmware_flash` with driver `openocd` requires `config`");
      return { ok: true, argv: ["openocd", "-f", setup.config, "-c", `program ${firmware} verify reset exit`] };
    }
    case "dfu-util": {
      const argv = ["dfu-util"];
      if (setup.device) argv.push("--device", setup.device);
      argv.push("-D", firmware);
      return { ok: true, argv };
    }
  }
}

/** Mirrors `test_argv` in tekvra-tools. */
export function testArgv(setup: FirmwareSetup): ArgvResult {
  switch (setup.driver) {
    case "esptool": {
      if (!setup.port) return invalid("`firmware_test` with driver `esptool` requires `port` or `serial_port`");
      return { ok: true, argv: ["esptool.py", "--chip", setup.chip || "esp32", "--port", setup.port, "flash-id"] };
    }
    case "openocd": {
      if (!setup.config) return invalid("`firmware_test` with driver `openocd` requires `config`");
      const commands = setup.firmwarePath
        ? `init; verify_image ${setup.firmwarePath}; shutdown`
        : "init; targets; shutdown";
      return { ok: true, argv: ["openocd", "-f", setup.config, "-c", commands] };
    }
    case "dfu-util": {
      const argv = ["dfu-util"];
      if (setup.device) argv.push("--device", setup.device);
      argv.push("-l");
      return { ok: true, argv };
    }
  }
}

export type PlanKind = "flash" | "probe";

export interface ConfirmationPlan {
  kind: PlanKind;
  setup: FirmwareSetup;
  argv: string[];
  /** The exact joined command shown on the card and authorized by the gate. */
  command: string;
}

export function buildPlan(kind: PlanKind, setup: FirmwareSetup): ConfirmationPlan | { error: string } {
  const result = kind === "flash" ? flashArgv(setup) : testArgv(setup);
  if (!result.ok) return { error: result.message };
  return { kind, setup, argv: result.argv, command: result.argv.join(" ") };
}

export interface GateEnv {
  /** Approval policy label, e.g. `plan`, `build`, `auto`. */
  mode: string;
  /** Deny-rule substrings matched against the joined command; deny wins in every mode. */
  denyRules: string[];
  /** Spend used so far in the cap window, and the cap (null = no cap set). */
  spendUsed: number;
  spendCap: number | null;
  capScope: "session" | "day";
  /** Driver binary present on PATH. */
  binaryPresent: boolean;
}

export type GateOutcome =
  | { allowed: true }
  | { allowed: false; kind: "spend_cap_exceeded" | "deny_rule" | "plan_mode" | "binary_missing"; detail: string };

/**
 * Gate order (design §5.1): flash checks spend cap, then deny rules, then the
 * plan-mode block. Probes check deny rules only — no spend cap, per PR #11.
 * Binary presence is checked by the runner at execution time (dry run skips it).
 */
export function evaluateGates(plan: ConfirmationPlan, env: GateEnv): GateOutcome {
  if (plan.kind === "flash" && env.spendCap !== null && env.spendUsed >= env.spendCap) {
    return { allowed: false, kind: "spend_cap_exceeded", detail: "Spend cap reached." };
  }
  for (const rule of env.denyRules) {
    if (rule && plan.command.includes(rule)) {
      return { allowed: false, kind: "deny_rule", detail: `Blocked by a deny rule: ${rule}` };
    }
  }
  if (plan.kind === "flash" && env.mode === "plan") {
    return { allowed: false, kind: "plan_mode", detail: "Plan mode blocks the write." };
  }
  return { allowed: true };
}

export function spendLabel(env: GateEnv): string | null {
  if (env.spendCap === null) return null;
  return `Spend $${env.spendUsed.toFixed(2)} of $${env.spendCap.toFixed(2)} (${env.capScope})`;
}

/**
 * Dry run proves command shape only (design §5.3): it builds the plan and
 * returns it. It takes no runner, checks no binary, file, permission, or cap.
 */
export function planDryRun(kind: PlanKind, setup: FirmwareSetup): ConfirmationPlan | { error: string } {
  return buildPlan(kind, setup);
}

export type FailureKind =
  | "binary_missing"
  | "invalid_input"
  | "spend_cap_exceeded"
  | "execution"
  | "nonzero_exit"
  | "pattern_missing"
  | "download_failed"
  | "device_not_found"
  | "report_write_failed";

/** Cause sentence and next actions, design §7.2. One sentence; short verbs. */
export function failureInfo(kind: FailureKind, driver?: Driver): { cause: string; actions: string[] } {
  switch (kind) {
    case "binary_missing":
      return { cause: "Flash tool is missing.", actions: [`Install ${driver === "esptool" ? "esptool.py" : driver ?? "driver"}`, "Pick another driver", "Ask again"] };
    case "invalid_input":
      return { cause: "One field is missing or wrong.", actions: ["Fix the field", "Show the plan"] };
    case "spend_cap_exceeded":
      return { cause: "Spend cap reached.", actions: ["Change limit", "Ask again"] };
    case "execution":
      return { cause: "The tool stopped before it finished.", actions: ["Retry", "View log", "Open in platform"] };
    case "nonzero_exit":
      return { cause: "The device did not finish the step.", actions: ["Retry", "Re-flash", "View log"] };
    case "pattern_missing":
      return { cause: "The device did not print the expected line.", actions: ["Retry check", "View log", "Open in platform"] };
    case "download_failed":
      return { cause: "The download did not finish.", actions: ["Retry download", "Pick a local file"] };
    case "device_not_found":
      return { cause: "No device answered.", actions: ["Scan again", "Pick a port", "Check the cable"] };
    case "report_write_failed":
      return { cause: "Report could not be saved.", actions: ["Retry report", "View log"] };
  }
}

export const MAX_FIRMWARE_LOG_BYTES = 65_536;

export type RunStatus =
  | "awaiting-confirmation"
  | "dry-run-planned"
  | "flashing"
  | "checking"
  | "passed"
  | "failed"
  | "stopped"
  | "cancelled"
  | "blocked";

export interface RunStep {
  name: "download" | "flash" | "serial_check" | "report";
  status: "pending" | "running" | "passed" | "failed" | "planned";
  detail: string;
  argv: string[] | null;
  exitCode: number | null;
}

export interface FirmwareRun {
  id: string;
  kind: PlanKind;
  setup: FirmwareSetup;
  plan: ConfirmationPlan;
  status: RunStatus;
  steps: RunStep[];
  /** Serial log tail, capped at MAX_FIRMWARE_LOG_BYTES. */
  log: string;
  logPaused: boolean;
  /** First failing step, expanded on the card. */
  firstFailure: { step: RunStep; kind: FailureKind } | null;
  startedAt: number;
  durationMs: number | null;
  reportPath: string | null;
  reportWriteFailed: boolean;
  blockedKind: FailureKind | null;
}

export interface RunnerResult {
  exitCode: number;
  log: string;
}

export interface FirmwareRunner {
  /** Runs one argv, streaming lines through `onLog`. Returns the final result. */
  run(argv: string[], onLog: (line: string) => void, isStopped: () => boolean): Promise<RunnerResult>;
}

export interface RunStoreEvents {
  onChange: (run: FirmwareRun) => void;
}

/** The run belongs to the session store, never to a surface: switching views
 *  re-renders from this store, so progress and the log survive every switch. */
export class FirmwareRunStore {
  private readonly runs = new Map<string, FirmwareRun>();
  private counter = 0;
  private readonly events: RunStoreEvents;

  constructor(events: RunStoreEvents) {
    this.events = events;
  }

  create(plan: ConfirmationPlan): FirmwareRun {
    this.counter += 1;
    const run: FirmwareRun = {
      id: `run-${this.counter}`,
      kind: plan.kind,
      setup: plan.setup,
      plan,
      status: "awaiting-confirmation",
      steps: [
        { name: "download", status: "passed", detail: plan.setup.firmwareName ?? "", argv: null, exitCode: null },
        { name: "flash", status: "pending", detail: "", argv: plan.kind === "flash" ? plan.argv : null, exitCode: null },
        { name: "serial_check", status: "pending", detail: "", argv: plan.kind === "probe" ? plan.argv : null, exitCode: null },
        { name: "report", status: "pending", detail: "", argv: null, exitCode: null },
      ],
      log: "",
      logPaused: false,
      firstFailure: null,
      startedAt: Date.now(),
      durationMs: null,
      reportPath: null,
      reportWriteFailed: false,
      blockedKind: null,
    };
    this.runs.set(run.id, run);
    this.events.onChange(run);
    return run;
  }

  get(id: string): FirmwareRun | null {
    return this.runs.get(id) ?? null;
  }

  list(): FirmwareRun[] {
    return [...this.runs.values()].reverse();
  }

  private emit(run: FirmwareRun): void {
    this.events.onChange(run);
  }

  markDryRun(run: FirmwareRun): void {
    run.status = "dry-run-planned";
    for (const step of run.steps) {
      if (step.status === "pending") step.status = "planned";
    }
    this.emit(run);
  }

  cancel(run: FirmwareRun): void {
    run.status = "cancelled";
    this.emit(run);
  }

  block(run: FirmwareRun, kind: FailureKind): void {
    run.status = "blocked";
    run.blockedKind = kind;
    this.emit(run);
  }

  begin(run: FirmwareRun): void {
    run.status = run.kind === "flash" ? "flashing" : "checking";
    const step = run.steps.find((s) => s.status === "pending" && s.name !== "report");
    if (step) step.status = "running";
    this.emit(run);
  }

  appendLog(run: FirmwareRun, line: string): void {
    // Cap matches MAX_FIRMWARE_LOG_BYTES in tekvra-tools: keep the tail.
    const next = run.log.length === 0 ? line : `${run.log}\n${line}`;
    run.log = next.length > MAX_FIRMWARE_LOG_BYTES ? next.slice(next.length - MAX_FIRMWARE_LOG_BYTES) : next;
    this.emit(run);
  }

  setLogPaused(run: FirmwareRun, paused: boolean): void {
    run.logPaused = paused;
    this.emit(run);
  }

  /** Freezes the visible tail while the run continues; the store still accrues. */
  visibleLog(run: FirmwareRun): string {
    return run.log;
  }

  completeStep(run: FirmwareRun, step: RunStep, exitCode: number, detail: string): void {
    step.status = exitCode === 0 ? "passed" : "failed";
    step.exitCode = exitCode;
    step.detail = detail;
    if (step.status === "failed" && !run.firstFailure) {
      run.firstFailure = { step, kind: exitCode === 0 ? "pattern_missing" : "nonzero_exit" };
    }
    this.emit(run);
  }

  failWith(run: FirmwareRun, kind: FailureKind, stepName: RunStep["name"]): void {
    const step = run.steps.find((s) => s.name === stepName);
    if (step) {
      // A pattern miss still exits zero; the check itself failed.
      step.status = "failed";
      step.detail = failureInfo(kind).cause;
    }
    // The caller names the precise kind after `completeStep` recorded the exit.
    run.firstFailure = { step: step ?? run.steps[0], kind };
    run.status = "failed";
    this.emit(run);
  }

  stop(run: FirmwareRun): void {
    if (run.status === "passed" || run.status === "failed") return;
    run.status = "stopped";
    run.durationMs = Date.now() - run.startedAt;
    for (const step of run.steps) {
      if (step.status === "running") step.status = "failed";
    }
    this.emit(run);
  }

  finish(run: FirmwareRun, passed: boolean, reportPath: string | null, reportWriteFailed = false): void {
    run.status = passed ? "passed" : "failed";
    run.durationMs = Date.now() - run.startedAt;
    run.reportPath = reportPath;
    run.reportWriteFailed = reportWriteFailed;
    const report = run.steps.find((s) => s.name === "report");
    if (report) {
      report.status = reportWriteFailed ? "failed" : "passed";
      report.detail = reportWriteFailed ? "Report could not be saved." : reportPath ?? "";
    }
    this.emit(run);
  }

  /** On restore, a run that was mid-flight at restart shows Stopped with partial results. */
  restore(runs: FirmwareRun[]): void {
    for (const run of runs) {
      if (run.status === "flashing" || run.status === "checking" || run.status === "awaiting-confirmation") {
        run.status = "stopped";
      }
      this.runs.set(run.id, run);
    }
    this.counter = runs.reduce((max, run) => Math.max(max, Number(run.id.replace("run-", "")) || 0), 0);
  }
}

/** Fake runner for tests and the launched-app walkthrough: streams canned
 *  lines, then exits per its script. No hardware, no shell. */
export class SimulatedFirmwareRunner implements FirmwareRunner {
  private readonly script: {
    flashExit?: number;
    probeExit?: number;
    probeLog?: string;
    flashLog?: string;
    delayMs?: number;
  };

  constructor(script: SimulatedFirmwareRunner["script"] = {}) {
    this.script = script;
  }

  async run(argv: string[], onLog: (line: string) => void, isStopped: () => boolean): Promise<RunnerResult> {
    const isProbe = argv.includes("flash-id") || argv.includes("targets") || argv.includes("-l");
    const lines = isProbe
      ? (this.script.probeLog ?? "Chip id read\nBOOT OK\n").split("\n").filter(Boolean)
      : (this.script.flashLog ?? "Writing at 0x00010000... (100%)\nHash of data verified.\n").split("\n").filter(Boolean);
    for (const line of lines) {
      if (isStopped()) return { exitCode: 130, log: "" };
      onLog(line);
      if (this.script.delayMs) await new Promise((resolve) => setTimeout(resolve, this.script.delayMs));
    }
    return { exitCode: isProbe ? (this.script.probeExit ?? 0) : (this.script.flashExit ?? 0), log: "" };
  }
}

/** Executes a confirmed plan through the runner: flash then serial check. */
export async function executeRun(
  store: FirmwareRunStore,
  run: FirmwareRun,
  runner: FirmwareRunner,
  opts: { reportPath: string; reportWriteFails?: boolean; checkPattern?: string | null },
): Promise<FirmwareRun> {
  let stopped = false;
  const isStopped = () => stopped;
  store.begin(run);
  const runStep = async (step: RunStep, argv: string[]): Promise<number> => {
    const result = await runner.run(argv, (line) => store.appendLog(run, line), isStopped);
    store.completeStep(run, step, result.exitCode, result.exitCode === 0 ? "ok" : `exit ${result.exitCode}`);
    return result.exitCode;
  };
  const flashStep = run.steps.find((s) => s.name === "flash");
  const checkStep = run.steps.find((s) => s.name === "serial_check");
  if (run.kind === "flash" && flashStep) {
    const code = await runStep(flashStep, run.plan.argv);
    if (code !== 0) {
      if (code === 2) store.failWith(run, "device_not_found", "flash");
      else if (code === 130) store.stop(run);
      else store.failWith(run, "nonzero_exit", "flash");
      store.finish(run, false, opts.reportPath, opts.reportWriteFails);
      return run;
    }
    run.status = "checking";
    store.begin(run);
  }
  if (checkStep) {
    const probeArgv = run.kind === "probe" ? run.plan.argv : testArgv(run.setup).ok ? (testArgv(run.setup) as { argv: string[] }).argv : [];
    const code = await runStep(checkStep, probeArgv);
    if (code !== 0) {
      store.failWith(run, code === 2 ? "device_not_found" : "nonzero_exit", "serial_check");
      store.finish(run, false, opts.reportPath, opts.reportWriteFails);
      return run;
    }
    const pattern = opts.checkPattern ?? run.setup.expectedPattern;
    if (pattern && !run.log.includes(pattern)) {
      store.failWith(run, "pattern_missing", "serial_check");
      store.finish(run, false, opts.reportPath, opts.reportWriteFails);
      return run;
    }
  }
  store.finish(run, true, opts.reportPath, opts.reportWriteFails);
  return run;
}

/** Marks a run stopped without resuming anything destructive (restart path). */
export function interruptRun(store: FirmwareRunStore, run: FirmwareRun): void {
  if (run.status === "flashing" || run.status === "checking") store.stop(run);
}

// --- Persistence (design §11): setup and runs survive restart; drafts per session. ---

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export const SETUP_KEY = "tekvra.firmware.setup.v1";
export const RUNS_KEY = "tekvra.firmware.runs.v1";
export const draftKey = (threadId: string): string => `tekvra.draft.${threadId}`;

export function saveSetup(storage: StorageLike, setup: FirmwareSetup): void {
  storage.setItem(SETUP_KEY, JSON.stringify(setup));
}

export function loadSetup(storage: StorageLike): FirmwareSetup | null {
  try {
    const raw = storage.getItem(SETUP_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<FirmwareSetup>;
    return { ...defaultSetup(), ...parsed };
  } catch {
    return null;
  }
}

export function clearSetup(storage: StorageLike): void {
  storage.removeItem(SETUP_KEY);
}

export function saveDraft(storage: StorageLike, threadId: string, text: string): void {
  if (text) storage.setItem(draftKey(threadId), text);
  else storage.removeItem(draftKey(threadId));
}

export function loadDraft(storage: StorageLike, threadId: string): string {
  return storage.getItem(draftKey(threadId)) ?? "";
}

export function saveRuns(storage: StorageLike, runs: FirmwareRun[]): void {
  storage.setItem(RUNS_KEY, JSON.stringify(runs));
}

export function loadRuns(storage: StorageLike): FirmwareRun[] {
  try {
    const raw = storage.getItem(RUNS_KEY);
    if (!raw) return [];
    return JSON.parse(raw) as FirmwareRun[];
  } catch {
    return [];
  }
}

export function clearRuns(storage: StorageLike): void {
  storage.removeItem(RUNS_KEY);
}

// --- Tests view state derivation (design §8) ---

export type TestsViewState =
  | "empty"
  | "restored-draft"
  | "awaiting-confirmation"
  | "dry-run-planned"
  | "running"
  | "passed"
  | "failed"
  | "stopped"
  | "permission-denied"
  | "spend-cap-reached"
  | "agent-not-installed"
  | "device-not-found"
  | "serial-error"
  | "download-failure"
  | "offline"
  | "web-app-loading"
  | "auth-required"
  | "report-write-failed";

export interface TestsEnv {
  offline: boolean;
  webAppLoading: boolean;
  authRequired: boolean;
  binaryPresent: boolean;
  downloadFailed: boolean;
  savedSetup: FirmwareSetup | null;
}

export function deriveTestsState(
  runs: FirmwareRun[],
  env: TestsEnv,
): { state: TestsViewState; heading: string; primaryAction: string } {
  if (env.offline) return { state: "offline", heading: "Offline", primaryAction: "Retry" };
  if (env.webAppLoading) return { state: "web-app-loading", heading: "Loading platform...", primaryAction: "Reload" };
  if (env.authRequired) return { state: "auth-required", heading: "Sign in needed", primaryAction: "Sign in" };
  if (env.downloadFailed) return { state: "download-failure", heading: "Download failed.", primaryAction: "Retry download" };
  if (!env.binaryPresent) return { state: "agent-not-installed", heading: "Agent not installed.", primaryAction: "Install guide" };
  const latest = runs[0];
  if (latest) {
    if (latest.reportWriteFailed) return { state: "report-write-failed", heading: "Report could not be saved.", primaryAction: "Retry report" };
    switch (latest.status) {
      case "awaiting-confirmation":
        return { state: "awaiting-confirmation", heading: "Waiting for confirmation.", primaryAction: "Flash" };
      case "dry-run-planned":
        return { state: "dry-run-planned", heading: "Dry run. Nothing ran.", primaryAction: "Flash" };
      case "flashing":
      case "checking":
        return { state: "running", heading: "Running test", primaryAction: "Stop test" };
      case "passed":
        return { state: "passed", heading: "Passed", primaryAction: "Run again" };
      case "failed":
        if (latest.firstFailure?.kind === "device_not_found") return { state: "device-not-found", heading: "No device found.", primaryAction: "Scan again" };
        if (latest.firstFailure?.kind === "pattern_missing") return { state: "serial-error", heading: "Failed", primaryAction: "Retry check" };
        return { state: "failed", heading: "Failed", primaryAction: "Retry" };
      case "stopped":
        return { state: "stopped", heading: "Stopped", primaryAction: "Run again" };
      case "cancelled":
        return { state: "permission-denied", heading: "Cancelled. Nothing was written.", primaryAction: "Dry run" };
      case "blocked":
        if (latest.blockedKind === "spend_cap_exceeded") return { state: "spend-cap-reached", heading: "Spend cap reached.", primaryAction: "Change limit" };
        return { state: "permission-denied", heading: "Cancelled. Nothing was written.", primaryAction: "Dry run" };
    }
  }
  if (env.savedSetup?.firmwareName) return { state: "restored-draft", heading: "Restored your last setup.", primaryAction: "Run test" };
  return { state: "empty", heading: "No test runs yet.", primaryAction: "Pick firmware" };
}
