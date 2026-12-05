// Workspace selection (design D5): a native folder pick plus a recent list persisted in
// the backend config (`desktop.recent_workspaces`). Choosing a folder starts a NEW session
// in it — each session carries its own workspace (phase 5), so no restart is involved and
// the running sessions keep streaming. Trust is granted through `project/trust/set` before
// the session opens in an untrusted folder; declining proceeds untrusted, and the
// backend's withheld-project warning shows up as a `configWarning` notification.
// Respawning the backend is a separate, explicit action: the status bar's reconnect button
// covers the failed-connection case, and the dialog's reload button covers the case where
// new startup configuration should apply process-wide.

import { el } from "./dom.ts";
import { openModal } from "./ui.ts";
import type { RpcClient } from "./rpc";
import type { TrustStatus } from "./types";

interface Modal {
  body: HTMLElement;
  close: () => void;
}

export interface WorkspaceDeps {
  rpc: RpcClient;
  /**
   * Starts a session in the chosen folder. The picker never restarts the backend, so the
   * sessions already open keep their threads and their turns.
   */
  onSessionStarted: (cwd: string) => void;
  /**
   * Runs right before the backend respawns (the explicit reload): the shell drops its
   * open sessions here, because a respawn unloads every thread the backend held.
   */
  onRestartStarted: () => void;
  /** Runs after the respawn connected again. */
  onWorkspaceActive: (cwd: string) => void;
  /** Resolves once a `connected` frame arrives; `false` on `disconnected` or timeout. */
  waitConnected: () => Promise<boolean>;
  onError: (message: string) => void;
}

const MAX_RECENT = 8;

export class Workspace {
  private recent: string[] = [];
  private readonly deps: WorkspaceDeps;
  private readonly overlay: HTMLElement;

  constructor(deps: WorkspaceDeps, overlay: HTMLElement) {
    this.deps = deps;
    this.overlay = overlay;
  }

  /** Reloads the recent list from the backend config (`config/read`). */
  async refresh(): Promise<void> {
    const cfg = (await this.deps.rpc.request("config/read").catch(() => null)) as {
      config?: { desktop?: { recent_workspaces?: string[] } };
    } | null;
    this.recent = cfg?.config?.desktop?.recent_workspaces ?? [];
  }

  /** Opens the workspace dialog: native picker, typed path (bridge), and recents. */
  open(current: string | null): void {
    const modal = openModal(this.overlay, "Workspace", { class: "workspace-dialog" });
    this.renderPicker(modal, current, "");
  }

  private renderPicker(modal: Modal, current: string | null, error: string): void {
    const typedRow = el(
      "div",
      { class: "workspace-typed hidden" },
      el("input", {
        class: "workspace-input",
        type: "text",
        placeholder: "/path/to/project",
        "aria-label": "Workspace folder path",
      }),
    ) as HTMLDivElement;
    const input = typedRow.querySelector("input") as HTMLInputElement;

    const choose = (folder: string): void => {
      void this.choose(modal, () => this.renderPicker(modal, folder.trim(), ""), folder.trim());
    };

    const pickButton = el(
      "button",
      {
        class: "primary",
        type: "button",
        onclick: () => {
          void this.deps.rpc.pickFolder().then((folder) => {
            if (typeof folder === "string" && folder) {
              choose(folder);
            } else if (folder === undefined) {
              // The bridge has no native dialog; fall back to a typed path.
              typedRow.classList.remove("hidden");
              input.focus();
            }
          });
        },
      },
      "Choose folder…",
    );

    const typedButton = el(
      "button",
      { type: "button", onclick: () => choose(input.value) },
      "Start a session here",
    );
    input.addEventListener("keydown", (event) => {
      if ((event as KeyboardEvent).key === "Enter") {
        event.preventDefault();
        choose(input.value);
      }
    });

    const recentBlock = el("div", { class: "workspace-recent" }, el("h3", {}, "Recent"));
    if (this.recent.length === 0) {
      recentBlock.append(el("p", { class: "modal-status" }, "No recent folders yet."));
    } else {
      const list = el("div", { class: "workspace-recent-list" });
      for (const path of this.recent) {
        list.append(
          el("button", { type: "button", title: path, onclick: () => choose(path) }, path),
        );
      }
      recentBlock.append(list);
    }

    modal.body.replaceChildren(
      el(
        "p",
        { class: "modal-status" },
        current ? `Current session folder: ${current}` : "No workspace chosen yet.",
      ),
      pickButton,
      typedRow,
      typedButton,
      recentBlock,
      el(
        "button",
        {
          class: "workspace-reload",
          type: "button",
          title: "Respawn the backend in its current folder, applying its startup configuration again",
          onclick: () => void this.reload(modal, current),
        },
        "Reload backend here",
      ),
      el("p", { class: "modal-status" }, error),
    );
    if (error) typedRow.classList.remove("hidden");
  }

  /** Trust check, then a new session in the folder; the dialog shows progress. */
  private async choose(modal: Modal, reopen: () => void, folder: string): Promise<void> {
    if (!folder) return;
    const showStatus = (text: string): void => {
      modal.body.replaceChildren(el("p", { class: "modal-status" }, text));
    };
    try {
      showStatus("Checking trust…");
      const trust = (await this.deps.rpc.request("project/trust/read", { cwd: folder })) as TrustStatus;
      if (!trust.trusted) {
        const grant = await this.askTrust(modal, trust);
        if (grant) {
          showStatus("Granting trust…");
          await this.deps.rpc.request("project/trust/set", { cwd: trust.cwd, trusted: true });
        }
        // Declined: proceed untrusted; the session's `configWarning` notification carries
        // the backend's withheld-project warning into that session's transcript.
      }
      await this.persistRecent(trust.cwd);
      modal.close();
      this.deps.onSessionStarted(trust.cwd);
    } catch (err) {
      const message = String(err);
      reopen();
      this.deps.onError(message);
    }
  }

  /** Replaces the dialog body with the trust question; resolves with the decision. */
  private askTrust(modal: Modal, trust: TrustStatus): Promise<boolean> {
    return new Promise((resolve) => {
      let done = false;
      const decide = (value: boolean): void => {
        if (!done) {
          done = true;
          resolve(value);
        }
      };
      const body = el(
        "div",
        { class: "workspace-trust" },
        el("p", {}, `Trust the folder ${trust.cwd}?`),
        el(
          "p",
          { class: "modal-status" },
          "Untrusted folders keep project skills, commands, and instructions withheld. You can run anyway; the backend will warn about withheld project assets.",
        ),
        el(
          "div",
          { class: "dialog-buttons" },
          el("button", { type: "button", onclick: () => decide(false) }, "Run untrusted"),
          el(
            "button",
            { class: "primary", type: "button", onclick: () => decide(true) },
            "Grant trust",
          ),
        ),
      );
      modal.body.replaceChildren(body);
    });
  }

  /**
   * The explicit respawn: the shell drops its open sessions first (a respawn unloads every
   * thread), the reconnect is awaited before the dialog closes, and the caller re-seeds the
   * lists from the fresh backend.
   */
  private async reload(modal: Modal, current: string | null): Promise<void> {
    const folder = current ?? undefined;
    modal.body.replaceChildren(
      el("p", { class: "modal-status" }, `Reloading the backend in ${folder ?? "its startup folder"}…`),
    );
    try {
      this.deps.onRestartStarted();
      // Register the waiter before the respawn fires so the fresh `connected` frame cannot
      // slip by (a respawn from a connected backend changes nothing visible).
      const connected = this.deps.waitConnected();
      await this.deps.rpc.restart(folder);
      const ok = await connected;
      if (!ok) throw new Error("the backend did not connect again");
      modal.close();
      if (folder) this.deps.onWorkspaceActive(folder);
    } catch (err) {
      modal.close();
      this.deps.onError(String(err));
    }
  }

  /** Persists the recents through the protocol; the client keeps no state of its own. */
  private async persistRecent(cwd: string): Promise<void> {
    const next = [cwd, ...this.recent.filter((p) => p !== cwd)].slice(0, MAX_RECENT);
    try {
      await this.deps.rpc.request("config/value/write", {
        keyPath: "desktop.recent_workspaces",
        value: next,
        mergeStrategy: "replace",
      });
      this.recent = next;
    } catch {
      // Recents are a nicety; a failed write must not block the session switch.
    }
  }
}