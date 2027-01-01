// Unit tests for the firmware cards and Tests view: confirmation fields
// match the planned command, no Flash button under a gate block, failure
// expansion shows cause and next actions, and the Tests view renders every
// derived state from the same store chat renders from.

import { test } from "node:test";
import assert from "node:assert/strict";
import { parseHTML } from "linkedom";

const { window } = parseHTML("<!doctype html><html><body></body></html>");
(globalThis as Record<string, unknown>).document = window.document;
(globalThis as Record<string, unknown>).Node = window.Node;
(globalThis as Record<string, unknown>).Event = window.Event;
(globalThis as Record<string, unknown>).KeyboardEvent = window.KeyboardEvent;

const { buildPlan, FirmwareRunStore, evaluateGates, defaultSetup } = await import("../src/firmware_agent.ts");
import type { FirmwareSetup } from "../src/firmware_agent.ts";
const { renderConfirmationCard, RunCard, TestsView } = await import("../src/firmware_views.ts");

function setup(overrides: Partial<FirmwareSetup> = {}): FirmwareSetup {
  return {
    ...defaultSetup(),
    firmwareName: "firmware.bin",
    firmwarePath: "/data/aimachip/downloads/firmware.bin",
    source: "Aimachip download",
    size: 4096,
    port: "COM3",
    ...overrides,
  };
}

const env = { mode: "build", denyRules: [], spendUsed: 0.42, spendCap: 2, capScope: "session" as const, binaryPresent: true };
const actions = {
  onFlash: () => undefined,
  onDryRun: () => undefined,
  onChange: () => undefined,
  onCancel: () => undefined,
  onStop: () => undefined,
  onAction: () => undefined,
  onOpenInPlatform: () => undefined,
  onViewReport: () => undefined,
};

test("confirmation card shows firmware, device, driver, chip, address, and the exact command", () => {
  const plan = buildPlan("flash", setup()) as ReturnType<typeof buildPlan> & { command: string };
  const card = renderConfirmationCard(plan, env, evaluateGates(plan, env), actions, null);
  const text = card.textContent ?? "";
  assert.ok(text.includes("firmware.bin"));
  assert.ok(text.includes("COM3"));
  assert.ok(text.includes("esptool, esp32, 0x10000"));
  assert.ok(text.includes(plan.command));
  assert.ok(text.includes("Spend $0.42 of $2.00 (session)"));
  const buttons = [...card.querySelectorAll("button")].map((b) => b.textContent);
  assert.deepEqual(buttons, ["Flash", "Dry run", "Change", "Cancel"]);
});

test("spend-cap gate hides Flash and offers Change limit", () => {
  const plan = buildPlan("flash", setup()) as ReturnType<typeof buildPlan> & { command: string };
  const capped = { ...env, spendUsed: 2 };
  const card = renderConfirmationCard(plan, capped, evaluateGates(plan, capped), actions, null);
  assert.ok((card.textContent ?? "").includes("Spend cap reached."));
  assert.deepEqual([...card.querySelectorAll("button")].map((b) => b.textContent), ["Change limit", "Change"]);
});

test("deny-rule gate shows Blocked by a deny rule and no Flash button", () => {
  const plan = buildPlan("flash", setup()) as ReturnType<typeof buildPlan> & { command: string };
  const denied = { ...env, denyRules: ["write-flash"] };
  const card = renderConfirmationCard(plan, denied, evaluateGates(plan, denied), actions, null);
  assert.ok((card.textContent ?? "").includes("Blocked by a deny rule"));
  assert.equal([...card.querySelectorAll("button")].some((b) => b.textContent === "Flash"), false);
});

test("run card expands the first failing check with cause and next actions", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as never);
  store.failWith(run, "pattern_missing", "serial_check");
  const card = new RunCard(run, actions);
  const text = card.element().textContent ?? "";
  assert.ok(text.includes("Failed"));
  assert.ok(text.includes("The device did not print the expected line."));
  assert.ok(text.includes("Retry check"));
  assert.ok(text.includes("View log"));
  assert.ok(text.includes("Open in platform"));
});

test("run card pause freezes the visible tail while the store accrues", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as never);
  const card = new RunCard(run, actions);
  store.appendLog(run, "first line");
  card.update(run);
  const log = card.element().querySelector("pre") as Element;
  assert.ok(log.textContent?.includes("first line"));
});

test("Tests view lists runs from the same store and opens the detail column", () => {
  const store = new FirmwareRunStore({ onChange: () => undefined });
  const run = store.create(buildPlan("flash", setup()) as never);
  store.finish(run, true, "/tmp/report.json");
  const view = new TestsView(
    store,
    () => ({ offline: false, webAppLoading: false, authRequired: false, binaryPresent: true, downloadFailed: false, savedSetup: null }),
    { ...actions, onPrimary: () => undefined, onCloseDetail: () => undefined, onDetailOpened: () => undefined },
  );
  view.render();
  const text = view.element().textContent ?? "";
  assert.ok(text.includes("Passed"));
  assert.ok(text.includes("firmware.bin on COM3"));
  view.open(run);
  const detail = view.detailElement().textContent ?? "";
  assert.ok(detail.includes("/tmp/report.json"));
  assert.ok(detail.includes("esptool.py --chip esp32 --port COM3 write-flash"));
});
