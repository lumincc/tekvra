// Side-by-side diff reader (phase 4): parses the unified diff the backend returns from
// `thread/snapshot/read` into paired pre-image/current rows with collapsible unchanged
// regions. Plain DOM and a hand-rolled parser keep the D7 zero-new-dependency budget for
// the UI bundle; the transcript keeps its single-column streaming card.

import { el } from "./dom";

/** Collapse an unchanged run longer than this into a toggle row. */
const COLLAPSE_CONTEXT_AFTER = 4;

export interface DiffRow {
  left: string | null;
  right: string | null;
  kind: "context" | "added" | "removed" | "changed";
}

export interface DiffHunk {
  header: string;
  rows: DiffRow[];
}

export interface ParsedDiff {
  files: Array<{ header: string; hunks: DiffHunk[] }>;
}

/** Counts the added and removed lines of a unified diff the way the transcript card does. */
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
 * Parses a unified diff into per-file hunks of side-by-side rows.
 *
 * Consecutive `-` and `+` runs pair up line by line (a changed row carries both sides);
 * a leftover line on either side renders against an empty cell.
 */
export function parseUnifiedDiff(diff: string): ParsedDiff {
  const files: ParsedDiff["files"] = [];
  let current: ParsedDiff["files"][number] | null = null;
  let hunk: DiffHunk | null = null;
  let oldRun: string[] = [];
  let newRun: string[] = [];

  const flushRuns = (): void => {
    if (!hunk) return;
    const pairs = Math.max(oldRun.length, newRun.length);
    for (let index = 0; index < pairs; index++) {
      const left = oldRun[index] ?? null;
      const right = newRun[index] ?? null;
      const kind: DiffRow["kind"] =
        left != null && right != null ? "changed" : left != null ? "removed" : "added";
      hunk.rows.push({ left, right, kind });
    }
    oldRun = [];
    newRun = [];
  };

  for (const line of diff.split("\n")) {
    if (line.startsWith("@@")) {
      flushRuns();
      hunk = { header: line, rows: [] };
      current?.hunks.push(hunk);
      continue;
    }
    if (line.startsWith("--- ") || line.startsWith("+++ ")) {
      flushRuns();
      if (line.startsWith("--- ")) {
        current = { header: line.replace(/^--- /, ""), hunks: [] };
        files.push(current);
        hunk = null;
      } else if (current) {
        current.header = `${current.header} → ${line.replace(/^--- /, "").replace(/^\+\+\+ /, "")}`;
      }
      continue;
    }
    if (!hunk) continue;
    if (line.startsWith("+")) newRun.push(line.slice(1));
    else if (line.startsWith("-")) oldRun.push(line.slice(1));
    else if (line.startsWith(" ")) {
      flushRuns();
      hunk.rows.push({ left: line.slice(1), right: line.slice(1), kind: "context" });
    }
    // A `\ No newline at end of file` marker carries no row.
  }
  flushRuns();
  return { files };
}

/** Renders the side-by-side reader for one path's unified diff. */
export function renderSideBySideDiff(
  diff: string,
  counts: { additions: number; deletions: number },
): HTMLElement {
  const parsed = parseUnifiedDiff(diff);
  const body = el("div", { class: "side-diff" });
  for (const file of parsed.files) {
    body.append(el("div", { class: "side-filehead" }, file.header));
    if (file.hunks.length === 0) {
      body.append(el("p", { class: "side-empty" }, "No textual change to show for this path."));
      continue;
    }
    for (const hunk of file.hunks) {
      body.append(renderHunk(hunk));
    }
  }
  if (parsed.files.length === 0) {
    body.append(el("p", { class: "side-empty" }, "No textual change to show for this path."));
  }
  return el(
    "div",
    { class: "diff-reader" },
    el(
      "div",
      { class: "diff-reader-head" },
      el("span", { class: "diff-reader-counts" }, `+${counts.additions} / −${counts.deletions}`),
      el("span", { class: "diff-reader-legend" }, "pre-image → current"),
    ),
    el("div", { class: "diff-reader-scroll" }, body),
  );
}

/** One hunk: long unchanged runs collapse behind a toggle. */
function renderHunk(hunk: DiffHunk): HTMLElement {
  const rows = el("div", { class: "side-hunk-rows" });
  const wrapper = el("div", { class: "side-hunk" }, el("div", { class: "diff-hunk" }, hunk.header), rows);

  const pushRow = (row: DiffRow): void => {
    rows.append(
      el(
        "div",
        { class: `side-row ${row.kind}` },
        el("span", { class: "side-cell" }, row.left ?? ""),
        el("span", { class: "side-cell" }, row.right ?? ""),
      ),
    );
  };

  let index = 0;
  while (index < hunk.rows.length) {
    if (hunk.rows[index].kind === "context") {
      let end = index;
      while (end < hunk.rows.length && hunk.rows[end].kind === "context") end += 1;
      const run = hunk.rows.slice(index, end);
      // Only collapse interior runs: the first and last hunk lines stay visible.
      const collapsible = run.length > COLLAPSE_CONTEXT_AFTER && index > 0 && end < hunk.rows.length;
      if (collapsible) {
        const hidden: DiffRow[] = run.slice(1, run.length - 1);
        const hiddenRows = el("div", { class: "side-collapsed hidden" });
        for (const row of hidden) pushRowInto(hiddenRows, row);
        const reveal = el("button", {
          class: "side-reveal",
          type: "button",
          onclick: () => {
            hiddenRows.classList.toggle("hidden");
            reveal.classList.toggle("open");
            reveal.textContent = hiddenRows.classList.contains("hidden")
              ? `⋯ ${hidden.length} unchanged lines`
              : "hide unchanged lines";
          },
        }, `⋯ ${hidden.length} unchanged lines`);
        pushRow(run[0]);
        rows.append(reveal, hiddenRows);
        pushRow(run[run.length - 1]);
      } else {
        for (const row of run) pushRow(row);
      }
      index = end;
      continue;
    }
    pushRow(hunk.rows[index]);
    index += 1;
  }
  return wrapper;
}

function pushRowInto(parent: HTMLElement, row: DiffRow): void {
  parent.append(
    el(
      "div",
      { class: `side-row ${row.kind}` },
      el("span", { class: "side-cell" }, row.left ?? ""),
      el("span", { class: "side-cell" }, row.right ?? ""),
    ),
  );
}