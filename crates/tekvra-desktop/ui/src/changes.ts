// Changes pane (phase 4): the per-session list of mutated workspace files, the side-by-side
// diff reader for the selected path, and the per-turn revert action with preview and
// confirmation. Live turns append from file-change items; the list is rebuilt from the
// session's snapshot manifests whenever a turn completes, a thread is resumed, or a files
// revert runs. The transcript keeps its own single-column streaming card.

import { el } from "./dom";
import { renderSideBySideDiff } from "./diffreader";
import {
  conversationRevertKeepsEntries,
  dropTurnEntries,
  manifestsToEntries,
  mergeFileChanges,
  revertBlockedReason,
  scopeTouchesFiles,
  turnRevertTargets,
  type ChangeEntry,
  type RevertScopeChoice,
  type SnapshotManifestEntry,
} from "./changes_model";
import { openModal, showErrorLine } from "./ui";
import type { RpcClient } from "./rpc";
import type { InboundMsg, RevertResult, SnapshotRead } from "./types";

export interface ChangesDeps {
  rpc: RpcClient;
  /** The client overlay the revert dialog stacks on (never clobbers a server request). */
  overlay: HTMLElement;
  activeThreadId: () => string | null;
  /** The session has a turn streaming right now (the composer mirrors it). */
  isRunning: () => boolean;
  /** Rendered in the transcript as the reverted boundary. */
  onRevertBoundary: (note: string) => void;
  onError: (message: string) => void;
}

interface ReadResult extends SnapshotRead {
  path: string;
}

export class ChangesPane {
  private readonly list: HTMLElement;
  private readonly turns: HTMLElement;
  private readonly reader: HTMLElement;
  private readonly count: HTMLElement;

  private threadId: string | null = null;
  /** Manifests as the store answered them: newest first. */
  private manifests: SnapshotManifestEntry[] = [];
  private entries: ChangeEntry[] = [];
  private selectedPath: string | null = null;
  private selectedRead: ReadResult | null = null;
  private loadSeq = 0;

  constructor(
    root: HTMLElement,
    private readonly deps: ChangesDeps,
  ) {

    this.count = el("span", { class: "changes-count" }, "0 files");
    const refresh = el("button", {
      class: "changes-refresh",
      type: "button",
      title: "Rebuild the list from the session's snapshot manifests",
      onclick: () => void this.rebuild(),
    }, "refresh");
    this.list = el("div", { class: "changes-list" });
    this.turns = el("div", { class: "changes-turns" });
    this.reader = el("div", { class: "changes-reader" });
    root.replaceChildren(
      el(
        "div",
        { class: "changes-head" },
        el("span", { class: "changes-title" }, "Changes"),
        this.count,
        refresh,
      ),
      el("div", { class: "changes-body" }, this.list, this.turns, this.reader),
    );
  }

  /**
   * Points the view at a session (a resume, a new thread, a reconnect, or reopening the pane).
   *
   * Re-pointing at the same session is a no-op, so the pane's rows never flash away while a
   * turn streams; changing sessions clears immediately rather than leaving the previous
   * session's rows on screen until the store answers.
   */
  setThread(threadId: string | null): void {
    if (this.threadId === threadId) return;
    this.threadId = threadId;
    this.manifests = [];
    this.entries = [];
    this.selectedPath = null;
    this.selectedRead = null;
    this.render();
    if (threadId) void this.rebuild();
  }

  /** Applies one inbound notification frame; the caller fans every frame out. */
  applyNotification(msg: InboundMsg): void {
    if (msg.kind !== "notification" || !msg.method) return;
    const params = (msg.params ?? {}) as Record<string, unknown>;
    const frameThread = params.threadId == null ? null : String(params.threadId);
    if (this.threadId && frameThread && frameThread !== this.threadId) return;
    if (msg.method === "item/completed" && params.item != null) {
      const item = params.item as { type?: string; changes?: Array<{ path: string; diff: string }> };
      if (item.type === "fileChange" && item.changes?.length) {
        this.entries = mergeFileChanges(this.entries, String(params.turnId ?? ""), item.changes);
        this.render();
      }
      return;
    }
    if (msg.method === "turn/completed") {
      // The store now holds the turn's manifests; rebind paths, turns, counts, and ids.
      void this.rebuild();
    }
  }

  /** Rebuilds the list from the store: manifests, the conversation's turns, then per-path diffs. */
  async rebuild(): Promise<void> {
    const threadId = this.threadId;
    if (!threadId) return;
    const seq = ++this.loadSeq;
    let list: { data?: SnapshotManifestEntry[] };
    let turns: Array<{ id: string }> = [];
    try {
      // `thread/read` answers `{ thread: { turns: [...] } }`, the same shape `thread/resume`
      // returns; the turn ids bound the view to the turns the conversation still holds.
      const [listed, read] = await Promise.all([
        this.deps.rpc.request("thread/snapshot/list", { threadId }) as Promise<{ data?: SnapshotManifestEntry[] }>,
        this.deps.rpc.request("thread/read", { threadId }) as Promise<{ thread?: { turns?: Array<{ id: string }> } }>,
      ]);
      list = listed;
      turns = read.thread?.turns ?? [];
    } catch (err) {
      this.deps.onError(String(err));
      return;
    }
    if (seq !== this.loadSeq) return;
    // The wire answers newest first; the model walks oldest first so a later turn wins.
    this.manifests = (list.data ?? []).slice().reverse();
    const keptTurnIds = new Set(turns.map((turn) => turn.id));
    const entries = manifestsToEntries(this.manifests, keptTurnIds);
    const reads = await Promise.all(
      entries.map(async (entry) => {
        if (!entry.snapshotId) return entry;
        try {
          const read = (await this.deps.rpc.request("thread/snapshot/read", {
            threadId,
            snapshotId: entry.snapshotId,
            path: entry.path,
          })) as ReadResult;
          return { ...entry, additions: read.additions, deletions: read.deletions };
        } catch {
          return entry;
        }
      }),
    );
    if (seq !== this.loadSeq) return;
    this.entries = reads;
    if (this.selectedPath && !reads.some((entry) => entry.path === this.selectedPath)) {
      this.selectedPath = null;
      this.selectedRead = null;
    } else if (this.selectedPath) {
      await this.openDiff(this.selectedPath);
    }
    this.render();
  }

  /** Opens the side-by-side reader for one path through `thread/snapshot/read`. */
  async openDiff(path: string): Promise<void> {
    const threadId = this.threadId;
    const entry = this.entries.find((candidate) => candidate.path === path);
    if (!threadId || !entry) {
      this.deps.onError(`${path} is not in this session's changes yet`);
      return;
    }
    // A live row carries no manifest yet (the store records it when the tool runs), so the
    // reader falls back to the newest manifest that covers the path.
    let snapshotId = entry.snapshotId;
    if (!snapshotId) {
      try {
        const listed = (await this.deps.rpc.request("thread/snapshot/list", { threadId })) as {
          data?: SnapshotManifestEntry[];
        };
        const newest = (listed.data ?? []).find((manifest) =>
          manifest.files.some((file) => file.path === path),
        );
        snapshotId = newest?.snapshotId ?? null;
      } catch {
        snapshotId = null;
      }
    }
    if (!snapshotId) {
      this.deps.onError(`no snapshot recorded for ${path} yet; finish the turn first`);
      return;
    }
    this.selectedPath = path;
    try {
      this.selectedRead = (await this.deps.rpc.request("thread/snapshot/read", {
        threadId,
        snapshotId,
        path,
      })) as ReadResult;
    } catch (err) {
      this.selectedRead = null;
      this.deps.onError(String(err));
    }
    this.render();
  }

  /** The revert preview and confirmation dialog for one turn. */
  openRevertDialog(turnId: string): void {
    const blocked = revertBlockedReason(this.deps.isRunning(), turnId);
    if (blocked) {
      this.deps.onError(blocked);
      return;
    }
    let scope: RevertScopeChoice = "conversationAndFiles";
    // The dialog's scope state is a pure reducer in changes_model; the radios only feed it.
    const modal = openModal(this.deps.overlay, "Revert turn", { class: "revert-dialog" });
    const paths = turnRevertTargets(this.manifests).find((target) => target.turnId === turnId)?.paths ?? [];
    const radios = new Map<RevertScopeChoice, HTMLInputElement>();
    const scopeRow = (choice: RevertScopeChoice, label: string, hint: string): HTMLElement => {
      const input = el("input", {
        type: "radio",
        name: `revert-scope-${turnId}`,
        value: choice,
        checked: choice === scope,
        onchange: () => {
          scope = choice;
        },
      }) as HTMLInputElement;
      radios.set(choice, input);
      return el(
        "label",
        { class: "revert-scope" },
        input,
        el("span", { class: "revert-scope-body" }, el("span", { class: "revert-scope-label" }, label), el("span", { class: "revert-scope-hint" }, hint)),
      );
    };
    const status = el("p", { class: "modal-status" });
    const confirm = el("button", { class: "primary", type: "submit" }, "Revert");
    const form = el("form", { class: "dialog-form" }) as HTMLFormElement;
    form.append(
      el("p", { class: "modal-text" }, `Revert the conversation to the state before turn ${turnId}.`),
      el(
        "div",
        { class: "revert-paths" },
        el("span", { class: "field-header" }, `Affected paths (${paths.length})`),
        paths.length
          ? el("ul", { class: "revert-path-list" }, ...paths.map((path) => el("li", {}, path)))
          : el("span", { class: "revert-scope-hint" }, "No snapshot covers this turn."),
      ),
      scopeRow("conversationAndFiles", "Conversation and files", "restores the pre-image files and rewinds the transcript"),
      scopeRow("conversation", "Conversation only", "keeps every workspace file as it is now"),
      status,
      el(
        "div",
        { class: "dialog-buttons" },
        el("button", { type: "button", onclick: () => modal.close() }, "Cancel"),
        confirm,
      ),
    );
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      void (async () => {
        confirm.disabled = true;
        try {
          const result = (await this.deps.rpc.request("thread/revert", {
            threadId: this.threadId,
            turnId,
            scope,
          })) as RevertResult;
          modal.close();
          this.applyRevertOutcome(result, turnId);
        } catch (err) {
          confirm.disabled = false;
          // The backend refused (unknown selector, storage failure): nothing changed.
          status.remove();
          showErrorLine(form, String(err));
        }
      })();
    });
    modal.body.append(form);
    radios.get(scope)?.focus();
  }

  /** Applies a reported revert outcome to the view and records the transcript boundary. */
  applyRevertOutcome(result: RevertResult, turnId: string): void {
    if (scopeTouchesFiles(result.scope)) {
      // A files revert restored the turn's paths, so the view drops them and refreshes the
      // surviving entries from the store.
      this.entries = dropTurnEntries(this.entries, turnId);
      this.deps.onRevertBoundary(
        `reverted to before ${turnId}: ${result.restoredPaths.length} path(s) restored, ${result.remainingRecords} records remain`,
      );
      void this.rebuild();
    } else {
      // A conversation-only revert leaves the workspace files mutated, so the listing stays.
      this.entries = conversationRevertKeepsEntries(this.entries);
      this.deps.onRevertBoundary(
        `conversation reverted to before ${turnId}: workspace files kept, ${result.remainingRecords} records remain`,
      );
      this.render();
    }
    if (this.selectedPath && !this.entries.some((entry) => entry.path === this.selectedPath)) {
      this.selectedPath = null;
      this.selectedRead = null;
    }
  }

  private render(): void {
    const entries = this.entries;
    this.count.textContent = `${entries.length} file${entries.length === 1 ? "" : "s"}`;
    if (!this.threadId) {
      this.list.replaceChildren(
        el("p", { class: "changes-empty" }, "No session open — send a message or resume a thread."),
      );
      this.turns.replaceChildren();
      this.reader.replaceChildren();
      return;
    }
    if (entries.length === 0) {
      this.list.replaceChildren(
        el("p", { class: "changes-empty" }, "This session has not changed any file yet."),
      );
    } else {
      this.list.replaceChildren(
        ...entries.map((entry) =>
          el(
            "div",
            {
              class: `change-row${entry.path === this.selectedPath ? " active" : ""}`,
              role: "button",
              tabindex: "0",
              "data-path": entry.path,
              "data-turn": entry.turnId,
              // Bound only once the store rebuild attributes the row to a manifest, so the
              // reader always opens from a snapshot instead of a live estimate.
              "data-snapshot": entry.snapshotId ?? "",
              onclick: () => void this.openDiff(entry.path),
              onkeydown: (event) => {
                if ((event as KeyboardEvent).key === "Enter") void this.openDiff(entry.path);
              },
            },
            el("span", { class: "change-path", title: entry.path }, entry.path),
            el("span", { class: "change-counts" }, `+${entry.additions} −${entry.deletions}`),
            el("span", { class: "change-turn", title: entry.turnId }, entry.turnId.replace(/^turn_/, "turn …")),
          ),
        ),
      );
    }

    const targets = turnRevertTargets(this.manifests);
    if (targets.length === 0) {
      this.turns.replaceChildren(
        el("p", { class: "changes-empty" }, "No snapshots to revert to yet."),
      );
    } else {
      this.turns.replaceChildren(
        el("span", { class: "changes-subhead" }, "Rewind"),
        ...targets.map((target) =>
          el(
            "div",
            { class: "revert-row" },
            el("span", { class: "revert-turn", title: target.turnId }, target.turnId.replace(/^turn_/, "turn …")),
            el("span", { class: "revert-paths-count" }, `${target.paths.length} path(s)`),
            el(
              "button",
                {
                  class: "revert-button",
                  type: "button",
                  disabled: this.deps.isRunning(),
                  title: this.deps.isRunning() ? "A turn is running" : "Preview a revert to before this turn",
                  onclick: () => this.openRevertDialog(target.turnId),
                },
                "Revert",
              ),
            ),
          ),
        );
    }

    if (!this.selectedPath || !this.selectedRead) {
      this.reader.replaceChildren(
        el("p", { class: "changes-empty" }, "Select a file to read its diff."),
      );
      return;
    }
    const read = this.selectedRead;
    this.reader.replaceChildren(
      el("div", { class: "changes-reader-head" }, el("span", { class: "changes-reader-path" }, read.path)),
      renderSideBySideDiff(read.unifiedDiff, { additions: read.additions, deletions: read.deletions }),
      el(
        "p",
        { class: "changes-reader-note" },
        read.existedBeforeTurn
          ? `pre-image captured before ${read.turnId} · ${read.existsInWorkspace ? "file exists now" : "file deleted since"}`
          : `the turn created this file · ${read.existsInWorkspace ? "file exists now" : "file deleted since"}`,
      ),
    );
  }
}