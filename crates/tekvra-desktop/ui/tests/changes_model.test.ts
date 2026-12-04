// Unit tests for the changes view's pure state (phase 4): the live merge, the manifest
// rebuild, the per-turn rewind targets, and the revert dialog's scope state. They run on
// plain Node (`node --test tests/*.test.ts`) because the modules hold no DOM and no RPC,
// which keeps the pane module a thin renderer over this state.

import { test } from "node:test";
import assert from "node:assert/strict";

import {
  conversationRevertKeepsEntries,
  countDiffLines,
  DEFAULT_REVERT_SCOPE,
  dropTurnEntries,
  manifestsToEntries,
  mergeFileChanges,
  otherScope,
  revertBlockedReason,
  scopeTouchesFiles,
  turnRevertTargets,
  type ChangeEntry,
} from "../src/changes_model.ts";
import type { SnapshotManifestEntry } from "../src/types.ts";

const DIFF_TWO_ONE = [
  "--- a/src/demo.rs",
  "+++ b/src/demo.rs",
  "@@ -1,2 +1,4 @@",
  " context",
  "-removed",
  "+added one",
  "+added two",
].join("\n");

const DIFF_ONE_ZERO = ["--- a/src/two.rs", "+++ b/src/two.rs", "@@ -0,0 +1 @@", "+brand new"].join(
  "\n",
);

function manifest(snapshotId: string, turnId: string, seq: number, paths: string[]): SnapshotManifestEntry {
  return {
    snapshotId,
    sessionId: "thr_x",
    turnId,
    seq,
    workspaceRoot: "/ws",
    files: paths.map((path) => ({ path, existed: true })),
  };
}

test("countDiffLines ignores the file headers", () => {
  assert.deepEqual(countDiffLines(DIFF_TWO_ONE), { additions: 2, deletions: 1 });
  assert.deepEqual(countDiffLines(DIFF_ONE_ZERO), { additions: 1, deletions: 0 });
});

test("mergeFileChanges adds a new path under its turn with no snapshot yet", () => {
  const entries = mergeFileChanges([], "turn_1", [
    { path: "src/demo.rs", diff: DIFF_TWO_ONE },
    { path: "src/two.rs", diff: DIFF_ONE_ZERO },
  ]);
  assert.equal(entries.length, 2);
  assert.deepEqual(entries[0], {
    path: "src/demo.rs",
    additions: 2,
    deletions: 1,
    turnId: "turn_1",
    snapshotId: null,
  });
});

test("mergeFileChanges accumulates items of the same turn but replaces across turns", () => {
  let entries = mergeFileChanges([], "turn_1", [{ path: "src/demo.rs", diff: DIFF_TWO_ONE }]);
  entries = mergeFileChanges(entries, "turn_1", [{ path: "src/demo.rs", diff: DIFF_ONE_ZERO }]);
  assert.equal(entries.length, 1);
  assert.equal(entries[0].turnId, "turn_1");
  assert.equal(entries[0].additions, 3);
  assert.equal(entries[0].deletions, 1);

  // A later turn re-attributes the row with its own counts, exactly as the manifest
  // rebuild reports the newest turn's diff against the pre-image it captured.
  entries = mergeFileChanges(entries, "turn_2", [{ path: "src/demo.rs", diff: DIFF_ONE_ZERO }]);
  assert.equal(entries.length, 1);
  assert.deepEqual(
    { turnId: entries[0].turnId, additions: entries[0].additions, deletions: entries[0].deletions },
    { turnId: "turn_2", additions: 1, deletions: 0 },
  );
});

test("manifestsToEntries walks oldest first and binds the newest manifest per path", () => {
  const entries = manifestsToEntries(
    [
      manifest("snap_000001", "turn_1", 1, ["src/demo.rs"]),
      manifest("snap_000002", "turn_2", 2, ["src/demo.rs", "src/two.rs"]),
    ],
    new Set(["turn_1", "turn_2"]),
  );
  assert.deepEqual(
    entries.map((entry) => [entry.path, entry.turnId, entry.snapshotId]),
    [
      ["src/demo.rs", "turn_2", "snap_000002"],
      ["src/two.rs", "turn_2", "snap_000002"],
    ],
  );
});

test("manifestsToEntries drops manifests whose turn left the conversation", () => {
  const entries = manifestsToEntries(
    [
      manifest("snap_000001", "turn_1", 1, ["src/demo.rs"]),
      manifest("snap_000002", "turn_2", 2, ["src/demo.rs", "src/two.rs"]),
    ],
    new Set(["turn_1"]),
  );
  assert.deepEqual(
    entries.map((entry) => [entry.path, entry.turnId]),
    [["src/demo.rs", "turn_1"]],
  );
});

test("a files revert drops the reverted turn's rows and keeps the rest", () => {
  const entries: ChangeEntry[] = [
    { path: "src/old.rs", additions: 1, deletions: 0, turnId: "turn_1", snapshotId: "snap_000001" },
    { path: "src/new.rs", additions: 2, deletions: 1, turnId: "turn_2", snapshotId: "snap_000002" },
  ];
  assert.deepEqual(
    dropTurnEntries(entries, "turn_2").map((entry) => entry.path),
    ["src/old.rs"],
  );
});

test("a conversation-only revert keeps every row under its original turn", () => {
  const entries: ChangeEntry[] = [
    { path: "src/old.rs", additions: 1, deletions: 0, turnId: "turn_1", snapshotId: "snap_000001" },
    { path: "src/new.rs", additions: 2, deletions: 1, turnId: "turn_2", snapshotId: "snap_000002" },
  ];
  assert.deepEqual(conversationRevertKeepsEntries(entries), entries);
});

test("turnRevertTargets lists the newest turn first with its manifest paths", () => {
  const targets = turnRevertTargets([
    manifest("snap_000001", "turn_1", 1, ["src/demo.rs"]),
    manifest("snap_000002", "turn_2", 2, ["src/demo.rs", "src/two.rs"]),
    manifest("snap_000003", "turn_3", 3, ["src/three.rs"]),
  ]);
  assert.deepEqual(
    targets.map((target) => [target.turnId, target.paths]),
    [
      ["turn_3", ["src/three.rs"]],
      ["turn_2", ["src/demo.rs", "src/two.rs"]],
      ["turn_1", ["src/demo.rs"]],
    ],
  );
});

test("the revert dialog's scope state offers the two protocol scopes", () => {
  assert.equal(DEFAULT_REVERT_SCOPE, "conversationAndFiles");
  assert.equal(otherScope(DEFAULT_REVERT_SCOPE), "conversation");
  assert.equal(otherScope("conversation"), "conversationAndFiles");
  assert.equal(scopeTouchesFiles("conversationAndFiles"), true);
  assert.equal(scopeTouchesFiles("conversation"), false);
});

test("a revert is refused while a turn runs and when no turn is selected", () => {
  assert.equal(revertBlockedReason(true, "turn_1"), "a turn is running — let it finish before reverting");
  assert.equal(revertBlockedReason(false, null), "no turn selected");
  assert.equal(revertBlockedReason(false, "turn_1"), null);
});