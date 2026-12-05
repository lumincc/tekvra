// Unit tests for the workspace picker's restart rule (phase 5). Choosing a folder starts a
// SESSION in it and leaves the backend running, so the sessions already open keep their
// turns; the respawn belongs to the explicit reload and to the failed-connection reconnect.
// They run on plain Node (`node --test tests/*.test.ts`) with `linkedom` standing in for the
// document, which keeps the picker's rules testable without a browser.

import { test, beforeEach } from "node:test";
import assert from "node:assert/strict";
import { parseHTML } from "linkedom";

const { window } = parseHTML("<!doctype html><html><body></body></html>");
(globalThis as Record<string, unknown>).document = window.document;
(globalThis as Record<string, unknown>).Node = window.Node;
(globalThis as Record<string, unknown>).Event = window.Event;

const { Workspace } = await import("../src/workspace.ts");

interface Recorded {
  sessions: string[];
  restarts: number;
  /** Cwd each restart was asked for (`null` = the startup folder). */
  restartedWith: Array<string | null>;
  errors: string[];
}

let rpcCalls: Array<{ method: string; params: Record<string, unknown> }>;
let overlays: Element;
let recorded: Recorded;

/** Answers every request the picker makes and records it. */
function fakeRpc() {
  return {
    request: (method: string, params: Record<string, unknown> = {}) => {
      rpcCalls.push({ method, params });
      if (method === "project/trust/read") {
        return Promise.resolve({ trusted: true, status: "trusted", cwd: String(params.cwd ?? "") });
      }
      if (method === "project/trust/set") {
        return Promise.resolve({ trusted: true, status: "trusted", cwd: String(params.cwd ?? "") });
      }
      if (method === "config/value/write") {
        return Promise.resolve({ status: "ok" });
      }
      if (method === "config/read") {
        return Promise.resolve({ config: { desktop: { recent_workspaces: [] } } });
      }
      return Promise.resolve({});
    },
    restart: (cwd?: string) => {
      // The respawn itself is recorded here; the shell's own counter runs in
      // `onRestartStarted`, so the two are counted separately.
      recorded.restartedWith.push(cwd ?? null);
      return Promise.resolve();
    },
    pickFolder: () => Promise.resolve(undefined),
  };
}

function workspace() {
  recorded = { sessions: [], restarts: 0, restartedWith: [], errors: [] };
  rpcCalls = [];
  const overlay = overlays;
  return new Workspace(
    {
      rpc: fakeRpc() as unknown as import("../src/rpc.ts").RpcClient,
      onSessionStarted: (cwd) => recorded.sessions.push(cwd),
      onRestartStarted: () => {
        recorded.restarts += 1;
      },
      onWorkspaceActive: () => undefined,
      waitConnected: () => Promise.resolve(true),
      onError: (message) => {
        recorded.errors.push(message);
      },
    },
    overlay as HTMLElement,
  );
}

/** Finds a button by its label and clicks it. */
function clickButton(label: RegExp): void {
  const buttons = Array.from(
    document.querySelectorAll<HTMLElement>(".workspace-dialog button"),
  );
  const button = buttons.find((b) => label.test(b.textContent ?? ""));
  if (!button) throw new Error(`no button matching ${label} in ${buttons.map((b) => b.textContent).join(" | ")}`);
  button.dispatchEvent(new window.Event("click", { bubbles: true }));
}

/** Sets the typed folder path and starts a session in it. */
function chooseFolder(path: string): void {
  const input = document.querySelector<HTMLInputElement>(".workspace-input");
  if (!input) throw new Error("no typed-path input");
  input.value = path;
  clickButton(/start a session here/i);
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

beforeEach(() => {
  overlays = document.createElement("div");
  document.body.replaceChildren(overlays);
});

test("choosing a folder starts a session and never respawns the backend", async () => {
  const picker = workspace();
  picker.open("/current/folder");
  chooseFolder("/second/folder");
  await sleep(50);

  assert.deepEqual(recorded.errors, [], "no error was reported");
  assert.deepEqual(recorded.sessions, ["/second/folder"], "a session starts in the chosen folder");
  assert.equal(recorded.restarts, 0, "no backend respawn");
  // Trust is asked first, and the decision is offered before the folder is used.
  const methods = rpcCalls.map((c) => c.method);
  // A trusted folder needs no trust grant: the read is the only trust call before the recents.
  assert.deepEqual(
    methods.filter((m) => m !== "config/value/write"),
    ["project/trust/read"],
  );
  assert.equal(rpcCalls[0].params.cwd, "/second/folder");
});

test("declining trust still starts the session, with no restart", async () => {
  const picker = workspace();
  // Trust read answers untrusted for this folder, so the picker asks first.
  const reader = {
    request: (method: string, params: Record<string, unknown> = {}) => {
      rpcCalls.push({ method, params });
      if (method === "project/trust/read") {
        return Promise.resolve({ trusted: false, status: "untrusted", cwd: "/declined/folder" });
      }
      if (method === "config/value/write") return Promise.resolve({ status: "ok" });
      return Promise.resolve({});
    },
    restart: (cwd?: string) => {
      recorded.restartedWith.push(cwd ?? null);
      return Promise.resolve();
    },
  };
  const picker2 = new Workspace(
    {
      rpc: reader as unknown as import("../src/rpc.ts").RpcClient,
      onSessionStarted: (cwd) => recorded.sessions.push(cwd),
      onRestartStarted: () => {
        recorded.restarts += 1;
      },
      onWorkspaceActive: () => undefined,
      waitConnected: () => Promise.resolve(true),
      onError: (message) => {
        recorded.errors.push(message);
      },
    },
    overlays as HTMLElement,
  );
  picker2.open(null);
  chooseFolder("/declined/folder");
  await sleep(20);
  // The trust question shows; "Run untrusted" proceeds without granting anything.
  const untrusted = Array.from(document.querySelectorAll<HTMLElement>(".workspace-trust button"))
    .find((b) => /run untrusted/i.test(b.textContent ?? ""));
  assert.ok(untrusted, "the trust question is offered");
  untrusted.dispatchEvent(new window.Event("click", { bubbles: true }));
  await sleep(50);
  assert.deepEqual(recorded.sessions, ["/declined/folder"], "the session still starts");
  assert.equal(recorded.restarts, 0, "no backend respawn");
  assert.deepEqual(recorded.errors, []);
  const trustSets = rpcCalls.filter((c) => c.method === "project/trust/set");
  assert.equal(trustSets.length, 0, "declining trust does not grant it");
});

test("the explicit reload respawns the backend in the current folder", async () => {
  const picker = workspace();
  picker.open("/current/folder");
  clickButton(/reload backend here/i);
  await sleep(50);

  assert.equal(recorded.restarts, 1, "the reload respawns the backend");
  assert.deepEqual(recorded.restartedWith, ["/current/folder"], "the respawn keeps the current folder");
  assert.deepEqual(recorded.sessions, [], "a reload starts no session");
});

test("a folder choice after a restart still starts only a session", async () => {
  const picker = workspace();
  picker.open("/current/folder");
  clickButton(/reload backend here/i);
  await sleep(50);
  assert.equal(recorded.restarts, 1);

  // The dialog closed with the respawn; reopening it and choosing another folder still
  // starts only a session.
  picker.open("/current/folder");
  chooseFolder("/another/folder");
  await sleep(50);
  assert.deepEqual(recorded.sessions, ["/another/folder"]);
  assert.equal(recorded.restarts, 1, "the folder choice added no second respawn");
});