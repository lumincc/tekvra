// Pure state of the changes view (phase 4): merging live file-change items, deriving the
// per-session list from snapshot manifests, and the post-revert rules. No DOM and no RPC
// here, so the rules are unit-testable with `node --test` (ui/tests) and the pane module
// stays a thin renderer over this state.

export type RevertScopeChoice = "conversation" | "conversationAndFiles";

/** The scope the revert dialog starts on: conversation and files, matching `RevertScope`'s default. */
export const DEFAULT_REVERT_SCOPE: RevertScopeChoice = "conversationAndFiles";

/** The other selectable scope (the dialog offers exactly the two the protocol names). */
export function otherScope(scope: RevertScopeChoice): RevertScopeChoice {
  return scope === "conversationAndFiles" ? "conversation" : "conversationAndFiles";
}

/** Whether the scope restores workspace files, so the changes view drops the turn's paths. */
export function scopeTouchesFiles(scope: RevertScopeChoice): boolean {
  return scope === "conversationAndFiles";
}

/**
 * Why a revert cannot start right now, or `null` when it may.
 *
 * The session actor applies a revert at the next turn boundary, so reverting under a
 * running turn would rewind a turn the client still sees streaming; the client refuses
 * instead of queueing behind it.
 */
export function revertBlockedReason(running: boolean, turnId: string | null): string | null {
  if (running) return "a turn is running — let it finish before reverting";
  if (!turnId) return "no turn selected";
  return null;
}

/** One row of the changes view. */
export interface ChangeEntry {
  path: string;
  additions: number;
  deletions: number;
  /** The turn that last changed the path. */
  turnId: string;
  /** The manifest the reader reads the diff from; null until a store rebuild binds one. */
  snapshotId: string | null;
}

import type { SnapshotFileEntry, SnapshotManifestEntry } from "./types";

/** The wire shapes of `thread/snapshot/list` live in `types.ts`; the state module works on
 * the same definitions under its own names so the pane, the model, and the tests share one. */
export type { SnapshotFileEntry as ManifestFile, SnapshotManifestEntry };

/** Counts the added and removed lines of a unified diff, ignoring the file headers. */
export function countDiffLines(diff: string): { additions: number; deletions: number } {
  let additions = 0;
  let deletions = 0;
  for (const line of diff.split("\n")) {
    if (line.startsWith("+++") || line.startsWith("---")) continue;
    if (line.startsWith("+")) additions += 1;
    else if (line.startsWith("-")) deletions += 1;
  }
  return { additions, deletions };
}

/**
 * Folds a turn's file-change items into the live list.
 *
 * A path keeps one row per session. Items of the same turn accumulate, so a tool call that
 * touches the path twice inside one turn still shows that turn's whole effect. A later turn
 * that mutates the path re-attributes the row to itself with its own counts, which is what
 * the manifest rebuild reports for the same path: the newest turn's diff against the
 * pre-image it captured. The live view and the rebuilt view therefore agree on one number
 * per path, matching the reader's counts and the transcript card for that turn.
 */
export function mergeFileChanges(
  entries: ChangeEntry[],
  turnId: string,
  changes: Array<{ path: string; diff: string }>,
): ChangeEntry[] {
  const next = entries.map((entry) => ({ ...entry }));
  for (const change of changes) {
    const counts = countDiffLines(change.diff);
    const index = next.findIndex((entry) => entry.path === change.path);
    if (index === -1) {
      next.push({
        path: change.path,
        additions: counts.additions,
        deletions: counts.deletions,
        turnId,
        snapshotId: null,
      });
      continue;
    }
    const existing = next[index];
    const sameTurn = existing.turnId === turnId;
    next[index] = {
      ...existing,
      additions: sameTurn ? existing.additions + counts.additions : counts.additions,
      deletions: sameTurn ? existing.deletions + counts.deletions : counts.deletions,
      turnId,
    };
  }
  return next;
}

/**
 * Derives the list from snapshot manifests given oldest first (ascending `seq`), keeping only
 * manifests whose turn is still part of the conversation (`keptTurnIds`).
 *
 * The store is append-only, so a turn the conversation dropped keeps its manifest; the
 * client bounds the view to the turns that still hold.
 */
export function manifestsToEntries(
  manifests: SnapshotManifestEntry[],
  keptTurnIds: ReadonlySet<string>,
): ChangeEntry[] {
  const byPath = new Map<string, ChangeEntry>();
  for (const manifest of manifests) {
    if (!keptTurnIds.has(manifest.turnId)) continue;
    for (const file of manifest.files) {
      byPath.set(file.path, {
        path: file.path,
        additions: 0,
        deletions: 0,
        turnId: manifest.turnId,
        snapshotId: manifest.snapshotId,
      });
    }
  }
  return [...byPath.values()];
}

/** Drops the entries a files-scope revert restored, keeping the rest untouched. */
export function dropTurnEntries(entries: ChangeEntry[], turnId: string): ChangeEntry[] {
  return entries.filter((entry) => entry.turnId !== turnId);
}

/** A conversation-only revert leaves the workspace files mutated, so the list is unchanged. */
export function conversationRevertKeepsEntries(entries: ChangeEntry[]): ChangeEntry[] {
  return entries.slice();
}

/** Per-turn revert targets, newest turn first, each with the paths its manifest covers. */
export function turnRevertTargets(
  manifests: SnapshotManifestEntry[],
): Array<{ turnId: string; paths: string[] }> {
  const seen = new Map<string, string[]>();
  for (const manifest of manifests) {
    const paths = seen.get(manifest.turnId) ?? [];
    for (const file of manifest.files) {
      if (!paths.includes(file.path)) paths.push(file.path);
    }
    seen.set(manifest.turnId, paths);
  }
  return [...seen.entries()].reverse().map(([turnId, paths]) => ({ turnId, paths }));
}