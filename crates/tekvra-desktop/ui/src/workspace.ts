// Workspace selection (design D5): a native folder pick plus a recent list persisted in
// the backend config (`desktop.recent_workspaces`). Choosing a folder restarts the
// backend in it — configuration, trust, and project instructions load once at startup —
// and new threads then run there. Trust is granted through `project/trust/set` before
// the backend starts in an untrusted folder; declining proceeds untrusted, and the
// backend's withheld-project warning shows up as a `configWarning` notification.

import { el } from "./dom";
import { openModal } from "./ui";
import type { RpcClient } from "./rpc";
import type { TrustStatus } from "./types";

interface Modal {
  body: HTMLElement;
  close: () => void;
}

export interface WorkspaceDeps {
  rpc: RpcClient;
  /**
   * Runs right before the backend respawns: the transcript resets here so the new
   * backend's startup notices (withheld untrusted-project assets) land in a clean
   * transcript and survive the switch.
   */
  onRestartStarted: () => void;
  /** Runs after the backend is connected in the chosen folder. */
  onWorkspaceActive: (cwd: string) => void;
  /** Resolves once a `connected` frame arrives; `false` on `disconnected` or timeout. */
  waitConnected: () => Promise<boolean>;
  onError: (message: string) => void;
}

const MAX_RECENT = 8;

export class Workspace {
  private recent: string[] = [];

  constructor(
    private readonly deps: WorkspaceDeps,
    private readonly overlay: HTMLElement,
  ) {}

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
      void this.choose(modal, () => this.renderPicker(modal, folder, ""), folder.trim());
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
      "Use this folder",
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
      el("p", { class: "modal-status" }, current ? `Current: ${current}` : "No workspace chosen yet."),
      pickButton,
      typedRow,
      typedButton,
      recentBlock,
      el("p", { class: "modal-status" }, error),
    );
    if (error) typedRow.classList.remove("hidden");
  }

  /** Trust check, in-place restart, recent-list persistence; the dialog shows progress. */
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
        // Declined: proceed untrusted; the backend's withheld-project warning arrives
        // as a `configWarning` notification and the transcript renders it.
      }
      showStatus(`Restarting the backend in ${trust.cwd}…`);
      this.deps.onRestartStarted();
      // Register the waiter before the restart fires so the fresh `connected` frame
      // cannot slip by (a restart from a connected backend changes nothing visible).
      const connected = this.deps.waitConnected();
      await this.deps.rpc.restart(trust.cwd);
      const ok = await connected;
      if (!ok) throw new Error("the backend did not connect in the chosen folder");
      await this.persistRecent(trust.cwd);
      modal.close();
      this.deps.onWorkspaceActive(trust.cwd);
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
      // Recents are a nicety; a failed write must not block the workspace switch.
    }
  }
}
