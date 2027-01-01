// Unit tests for the conversational firmware agent core: intent and slot
// filling, argv parity with tekvra-tools, gate order, dry-run shape-only
// proof, run-store progress across surfaces, and Tests view states.

import { test } from "node:test";
import assert from "node:assert/strict";

import {
  FirmwareRunStore,
  SimulatedFirmwareRunner,
  buildPlan,
  defaultSetup,
  deriveTestsState,
  evaluateGates,
  executeRun,
  failureInfo,
  flashArgv,
  loadRuns,
  loadSetup,
  missingQuestion,
  parseRequest,
  planDryRun,
  saveDraft,
  saveRuns,
  saveSetup,
  testArgv,
  loadDraft,
  clearSetup,
  type ConfirmationPlan,
  type FirmwareSetup,
  type StorageLike,
} from "../src/firmware_agent.ts";

function setup(overrides: Partial<FirmwareSetup> = {}): FirmwareSetup {
  return {
    ...defaultSetup(),
    firmwareName: "firmware.bin",
    firmwarePath: "/data/aimachip/downloads/firmware.bin",
    source: "Aimachip download",
    port: "COM3",
    ...overrides,
  };
}

function memoryStorage(): StorageLike & { map: Map<string, string> } {
  const map = new Map<string, string>();
  return {
    map,
    getItem: (k) => map.get(k) ?? null,
    setItem: (k, v) => void map.set(k, v),
    removeItem: (k) => void map.delete(k),
  };
}

test("parseRequest fills firmware and port from the message", () => {
  const parsed = parseRequest("Flash firmware.bin on COM3.", {
    lastDownload: null,
    lastSetup: defaultSetup(),
  });
  assert.equal(parsed.intent, "flash");
  assert.equal(parsed.slots.firmwareName, "firmware.bin");
  assert.equal(parsed.slots.port, "COM3");
  assert.equal(parsed.missing, null);
});

test("parseRequest asks Which device? before any card when no port is known", () => {
  const parsed = parseRequest("Flash the firmware I just downloaded.", {
    lastDownload: setup({ port: null }),
    lastSetup: defaultSetup(),
  });
  assert.equal(parsed.missing, "port");
  assert.equal(missingQuestion("port"), "Which device?");
});

test("parseRequest defaults driver, chip, and address to esptool/esp32/0x10000", () => {
  const parsed = parseRequest("Test the board.", {
    lastDownload: null,
    lastSetup: setup({ port: "COM3" }),
  });
  assert.equal(parsed.intent, "test");
  assert.equal(parsed.slots.driver, "esptool");
  assert.equal(parsed.slots.chip, "esp32");
  assert.equal(parsed.slots.address, "0x10000");
});

test("flashArgv matches the Rust flash_argv shape and order", () => {
  assert.deepEqual(flashArgv(setup()), {
    ok: true,
    argv: [
      "esptool.py",
      "--chip",
      "esp32",
      "--port",
      "COM3",
      "write-flash",
      "0x10000",
      "/data/aimachip/downloads/firmware.bin",
    ],
  });
});

test("testArgv matches the Rust test_argv probe shape", () => {
  assert.deepEqual(testArgv(setup()), {
    ok: true,
    argv: ["esptool.py", "--chip", "esp32", "--port", "COM3", "flash-id"],
  });
});

test("buildPlan exposes the exact joined command shown on the card", () => {
  const plan = buildPlan("flash", setup());
  assert.equal(plan.ok === false ? "" : plan.command, "esptool.py --chip esp32 --port COM3 write-flash 0x10000 /data/aimachip/downloads/firmware.bin");
});

test("flash gate order: spend cap beats deny rule, deny beats plan mode", () => {
  const plan = buildPlan("flash", setup()) as ConfirmationPlan;
  const capped = evaluateGates(plan, { mode: "plan", denyRules: ["write-flash"], spendUsed: 2, spendCap: 2, capScope: "session", binaryPresent: true });
  assert.deepEqual(capped, { allowed: false, kind: "spend_cap_exceeded", detail: "Spend cap reached." });
  const denied = evaluateGates(plan, { mode: "plan", denyRules: ["write-flash"], spendUsed: 0, spendCap: 2, capScope: "session", binaryPresent: true });
  assert.equal(denied.allowed, false);
  assert.equal(!denied.allowed && denied.kind, "deny_rule");
  const planMode = evaluateGates(plan, { mode: "plan", denyRules: [], spendUsed: 0, spendCap: null, capScope: "session", binaryPresent: true });
  assert.equal(!planMode.allowed && planMode.kind, "plan_mode");
});

test("probe gate skips the spend cap and only checks deny rules", () => {
  const plan = buildPlan("probe", setup()) as ConfirmationPlan;
  const capped = evaluateGates(plan, { mode: "build", denyRules: [], spendUsed: 99, spendCap: 2, capScope: "session", binaryPresent: true });
  assert.deepEqual(capped, { allowed: true });
});

test("dry run returns the planned argv and takes no runner, so nothing can execute", () => {
  const plan = planDryRun("flash", setup()) as ConfirmationPlan;
  assert.deepEqual(plan.argv, flashArgv(setup()).ok ? (flashArgv(setup()) as { argv: string[] }).argv : []);
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(plan);
  store.markDryRun(run);
  assert.equal(run.status, "dry-run-planned");
  assert.equal(run.steps.every((s) => s.status === "planned" || s.status === "passed"), true);
  assert.equal(run.log, "");
});

test("no write command executes before confirmation: store starts awaiting-confirmation", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  assert.equal(run.status, "awaiting-confirmation");
  assert.equal(run.steps.find((s) => s.name === "flash")?.status, "pending");
});

test("executeRun streams log lines and ends passed with report path", async () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  await executeRun(store, run, new SimulatedFirmwareRunner(), { reportPath: "/tmp/report.json" });
  assert.equal(run.status, "passed");
  assert.ok(run.log.includes("Writing at"));
  assert.ok(run.log.includes("BOOT OK"));
  assert.equal(run.reportPath, "/tmp/report.json");
});

test("pattern missing expands the first failing check with cause and next actions", async () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  await executeRun(store, run, new SimulatedFirmwareRunner({ probeLog: "Chip id read\n" }), { reportPath: "/tmp/report.json" });
  assert.equal(run.status, "failed");
  assert.equal(run.firstFailure?.kind, "pattern_missing");
  assert.equal(run.firstFailure?.step.name, "serial_check");
  assert.deepEqual(failureInfo("pattern_missing"), {
    cause: "The device did not print the expected line.",
    actions: ["Retry check", "View log", "Open in platform"],
  });
});

test("progress state persists across surface switches: the store is the single source", async () => {
  const changes: string[] = [];
  const store = new FirmwareRunStore({ onChange: (run) => changes.push(run.status) });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  const before = store.get(run.id);
  store.appendLog(run, "Writing at 0x00010000...");
  // Switching surfaces re-renders from the same store object.
  assert.equal(store.get(run.id), before);
  assert.equal(before?.log, "Writing at 0x00010000...");
  assert.ok(changes.includes("awaiting-confirmation"));
});

test("log caps at 65536 bytes keeping the tail", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.appendLog(run, "x".repeat(70_000));
  assert.equal(run.log.length, 65_536);
});

test("stop keeps completed steps and stops the run", async () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.begin(run);
  store.completeStep(run, run.steps[1], 0, "ok");
  store.stop(run);
  assert.equal(run.status, "stopped");
  assert.equal(run.steps[1].status, "passed");
});

test("restore marks interrupted runs stopped and never resumes them", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  run.status = "flashing";
  const restored = new FirmwareRunStore({ onChange: () => undefined });
  restored.restore([run]);
  assert.equal(restored.get(run.id)?.status, "stopped");
});

test("setup and runs persist through storage and drafts restore per session", () => {
  const storage = memoryStorage();
  saveSetup(storage, setup());
  assert.equal(loadSetup(storage)?.firmwareName, "firmware.bin");
  clearSetup(storage);
  assert.equal(loadSetup(storage), null);
  saveDraft(storage, "thread-1", "Flash it again");
  assert.equal(loadDraft(storage, "thread-1"), "Flash it again");
  assert.equal(loadDraft(storage, "thread-2"), "");
  const store = new FirmwareRunStore({ onChange: () => undefined });
  saveRuns(storage, [store.create(buildPlan("flash", setup()) as ConfirmationPlan)]);
  assert.equal(loadRuns(storage).length, 1);
});

test("deriveTestsState covers every Tests view state", () => {
  const baseEnv = { offline: false, webAppLoading: false, authRequired: false, binaryPresent: true, downloadFailed: false, savedSetup: null };
  assert.equal(deriveTestsState([], baseEnv).state, "empty");
  assert.equal(deriveTestsState([], { ...baseEnv, savedSetup: setup() }).state, "restored-draft");
  assert.equal(deriveTestsState([], { ...baseEnv, offline: true }).state, "offline");
  assert.equal(deriveTestsState([], { ...baseEnv, webAppLoading: true }).state, "web-app-loading");
  assert.equal(deriveTestsState([], { ...baseEnv, authRequired: true }).state, "auth-required");
  assert.equal(deriveTestsState([], { ...baseEnv, downloadFailed: true }).state, "download-failure");
  assert.equal(deriveTestsState([], { ...baseEnv, binaryPresent: false }).state, "agent-not-installed");

  const store = new FirmwareRunStore({ onChange: () => undefined });
  const awaiting = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "awaiting-confirmation");
  store.markDryRun(awaiting);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "dry-run-planned");
  store.begin(awaiting);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "running");
  store.stop(awaiting);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "stopped");
  const cancelled = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.cancel(cancelled);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "permission-denied");
  const blocked = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.block(blocked, "spend_cap_exceeded");
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "spend-cap-reached");
  const failed = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.failWith(failed, "pattern_missing", "serial_check");
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "serial-error");
  const noDevice = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.failWith(noDevice, "device_not_found", "flash");
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "device-not-found");
  const reportFailed = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.finish(reportFailed, true, "/tmp/r.json", true);
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "report-write-failed");
  const passed = store.create(buildPlan("flash", setup()) as ConfirmationPlan);
  store.finish(passed, true, "/tmp/r.json");
  assert.equal(deriveTestsState(store.list(), baseEnv).state, "passed");
});

test("failureInfo covers the design table with one-sentence causes", () => {
  assert.equal(failureInfo("binary_missing", "esptool").cause, "Flash tool is missing.");
  assert.equal(failureInfo("download_failed").cause, "The download did not finish.");
  assert.equal(failureInfo("device_not_found").cause, "No device answered.");
  for (const kind of ["binary_missing", "invalid_input", "spend_cap_exceeded", "execution", "nonzero_exit", "pattern_missing", "download_failed", "device_not_found", "report_write_failed"] as const) {
    assert.ok(!failureInfo(kind).cause.includes("\n"));
    assert.ok(failureInfo(kind).actions.length <= 3);
  }
});
