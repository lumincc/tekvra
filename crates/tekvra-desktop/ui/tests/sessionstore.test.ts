// Unit tests for the session store's routing rules (phase 5). They run on plain Node
// (`node --test tests/*.test.ts`) because the store touches no protocol and no renderer —
// only the surfaces a session owns — so a fake class list stands in for the DOM.

import { test } from "node:test";
import assert from "node:assert/strict";

import { SessionStore, type SessionSurfaces, type ToggleHost } from "../src/sessionstore.ts";
import type { InboundMsg } from "../src/types.ts";

/** A stand-in element: the store only toggles `.hidden` and detaches. */
function fakeHost(): ToggleHost & { classes: Set<string>; detached: boolean } {
  const classes = new Set<string>();
  return {
    classes,
    detached: false,
    classList: {
      toggle(name: string, force?: boolean) {
        const on = force ?? !classes.has(name);
        if (on) classes.add(name);
        else classes.delete(name);
        return on;
      },
      add(name: string) {
        classes.add(name);
      },
      remove(name: string) {
        classes.delete(name);
      },
    },
    remove() {
      this.detached = true;
    },
  };
}

function surfaces(threadId: string, patch: Partial<SessionSurfaces> = {}): SessionSurfaces {
  return {
    threadId,
    cwd: `/ws/${threadId}`,
    model: "gpt-test",
    modelProvider: "openai",
    approvalPolicy: "auto",
    status: "idle",
    queuedCount: 0,
    draft: "",
    nextModelOverride: null,
    transcriptHost: fakeHost(),
    overlay: fakeHost(),
    changesHost: fakeHost(),
    changesOpen: false,
    inspector: null,
    ...patch,
  };
}

/** Records every event the store fires so assertions can name them. */
function recorder() {
  return {
    activated: [] as Array<SessionSurfaces | null>,
    closed: [] as Array<SessionSurfaces>,
    unknown: [] as string[],
    orphans: [] as Array<string | number>,
  };
}

function makeStore(events = recorder()) {
  const seen = {
    onActivated: (session: SessionSurfaces | null) => events.activated.push(session),
    onClosed: (session: SessionSurfaces) => events.closed.push(session),
    onUnknownThread: (threadId: string) => events.unknown.push(threadId),
    onOrphanServerRequest: (id: string | number) => events.orphans.push(id),
  };
  return { store: new SessionStore(seen), events };
}

function frame(threadId: string | null, method = "turn/completed"): InboundMsg {
  return {
    kind: "notification",
    method,
    params: threadId === null ? {} : { threadId },
  };
}

test("a frame naming a thread routes to that session", () => {
  const { store } = makeStore();
  const a = surfaces("t-a");
  const b = surfaces("t-b");
  store.add(a);
  store.add(b);
  assert.equal(store.route(frame("t-a")), a);
  assert.equal(store.route(frame("t-b")), b);
});

test("a frame with no thread id routes to the active session", () => {
  const { store } = makeStore();
  const a = surfaces("t-a");
  const b = surfaces("t-b");
  store.add(a);
  store.add(b);
  // Startup notices and config warnings carry no thread: the visible session owns them.
  assert.equal(store.route(frame(null, "configWarning")), b);
  store.activate("t-a");
  assert.equal(store.route(frame(null, "configWarning")), a);
});

test("a frame for an unloaded thread warns once and is dismissed", () => {
  const { store, events } = makeStore();
  const a = surfaces("t-a");
  store.add(a);
  assert.equal(store.route(frame("t-gone")), null);
  assert.deepEqual(events.unknown, ["t-gone"]);
  // Repeats stay quiet: the user already knows that thread is gone.
  assert.equal(store.route(frame("t-gone")), null);
  assert.equal(store.route({ kind: "notification", method: "turn/completed", params: { threadId: "t-gone" } }), null);
  assert.deepEqual(events.unknown, ["t-gone"]);
});

test("each session keeps its own draft and only the active session's surfaces show", () => {
  const { store } = makeStore();
  const a = surfaces("t-a", { draft: "first draft" });
  const b = surfaces("t-b", { draft: "second draft" });
  store.add(a);
  store.add(b);
  store.activate("t-a");
  // Activation is exclusive: only the active session's hosts are visible.
  assert.equal(a.transcriptHost.classes.has("hidden"), false);
  assert.equal(b.transcriptHost.classes.has("hidden"), true);
  // The composer shows `a`, so an edit lands on `a` and `b` keeps its own text.
  a.draft = "first draft, extended";
  assert.equal(b.draft, "second draft");
  // Switching back restores each session's own draft rather than the shared one.
  store.activate("t-b");
  assert.equal(b.draft, "second draft");
  assert.equal(a.draft, "first draft, extended");
  store.activate("t-a");
  assert.equal(a.draft, "first draft, extended");
  assert.equal(b.draft, "second draft");
});

test("a server request routes to the owning session, and an orphan is declined", () => {
  const { store, events } = makeStore();
  const a = surfaces("t-a");
  store.add(a);
  const request: InboundMsg = {
    kind: "serverRequest",
    method: "item/commandExecution/requestApproval",
    params: { threadId: "t-a" },
    id: 7,
  };
  assert.equal(store.route(request), a);
  const orphan: InboundMsg = {
    kind: "serverRequest",
    method: "item/commandExecution/requestApproval",
    params: { threadId: "t-closed" },
    id: "req-9",
  };
  assert.equal(store.route(orphan), null);
  assert.deepEqual(events.unknown, ["t-closed"]);
  // The id is reported so the host can answer it and release the backend's tool call.
  assert.deepEqual(events.orphans, ["req-9"]);
  // A request with no thread belongs to the active session.
  const bare: InboundMsg = { kind: "serverRequest", method: "mcpServer/elicitation/request", params: {}, id: 8 };
  assert.equal(store.route(bare), a);
});

test("closing a session detaches its surfaces and activates the next one", () => {
  const { store, events } = makeStore();
  const a = surfaces("t-a");
  const b = surfaces("t-b");
  store.add(a);
  store.add(b);
  store.remove("t-b");
  assert.equal(b.transcriptHost.detached, true);
  assert.equal(b.overlay.detached, true);
  assert.equal(b.changesHost.detached, true);
  assert.deepEqual(events.closed, [b]);
  assert.equal(store.active(), a);
  assert.equal(store.activeThreadId(), "t-a");
  // Closing the last session returns to the empty state.
  store.remove("t-a");
  assert.equal(store.active(), null);
  assert.equal(store.list().length, 0);
  assert.equal(a.transcriptHost.detached, true);
});

test("clearing every session detaches them all and reports the empty state", () => {
  const { store, events } = makeStore();
  const a = surfaces("t-a");
  const b = surfaces("t-b");
  store.add(a);
  store.add(b);
  store.clearAll();
  assert.equal(a.transcriptHost.detached, true);
  assert.equal(b.transcriptHost.detached, true);
  assert.equal(store.list().length, 0);
  assert.equal(store.active(), null);
  assert.equal(events.activated.at(-1), null);
});