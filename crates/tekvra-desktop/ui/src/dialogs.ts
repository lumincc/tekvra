// Server-initiated request dialogs (design P-D3): command/file-change approvals,
// the blocking user-input form, and MCP elicitation. One dialog at a time; extras
// queue. Every dialog answers via `app_server_respond` before the turn continues.

import { el } from "./dom";
import type { RpcClient } from "./rpc";
import type {
  ApprovalDecision,
  CommandApprovalParams,
  ElicitationParams,
  FileChangeApprovalParams,
  InboundMsg,
  UserInputParams,
} from "./types";

const DECISIONS: Array<{ decision: ApprovalDecision; label: string; primary?: boolean }> = [
  { decision: "accept", label: "Accept", primary: true },
  { decision: "acceptForSession", label: "Accept for session" },
  { decision: "decline", label: "Decline" },
  { decision: "cancel", label: "Cancel" },
];

export class Dialogs {
  private queue: Array<() => void> = [];
  private active = false;

  constructor(
    private readonly overlay: HTMLElement,
    private readonly rpc: RpcClient,
  ) {}

  /** Routes one server-initiated request frame to its dialog. */
  handleServerRequest(msg: InboundMsg): void {
    if (msg.kind !== "serverRequest" || !msg.method || msg.id == null) return;
    const id = msg.id;
    const params = (msg.params ?? {}) as Record<string, unknown>;
    const respond = (result: unknown) => this.rpc.respond(id, result).catch(() => undefined);
    this.rpc.trackServerRequest(id, () => this.closeActive());

    switch (msg.method) {
      case "item/commandExecution/requestApproval": {
        const p = params as unknown as CommandApprovalParams;
        this.enqueue(() => this.openApproval("Command approval", p.command, p.cwd, p.reason, respond));
        break;
      }
      case "item/fileChange/requestApproval": {
        const p = params as unknown as FileChangeApprovalParams;
        this.enqueue(() =>
          this.openApproval("File change approval", p.grantRoot, p.grantRoot, p.reason, respond),
        );
        break;
      }
      case "item/tool/requestUserInput": {
        this.enqueue(() => this.openUserInput(params as unknown as UserInputParams, respond));
        break;
      }
      case "mcpServer/elicitation/request": {
        this.enqueue(() => this.openElicitation(params as unknown as ElicitationParams, respond));
        break;
      }
      default:
        // Unknown server request: answer empty so the turn is not suspended forever.
        respond({});
        break;
    }
  }

  /** Closes the active dialog (used when the backend exits). */
  closeAll(): void {
    this.closeActive();
    this.queue = [];
  }

  private enqueue(open: () => void): void {
    this.queue.push(open);
    if (!this.active) this.next();
  }

  private next(): void {
    const open = this.queue.shift();
    if (!open) return;
    this.active = true;
    open();
  }

  private closeActive(): void {
    this.overlay.replaceChildren();
    this.overlay.classList.add("hidden");
    this.active = false;
    this.next();
  }

  private show(content: HTMLElement): void {
    this.overlay.replaceChildren(content);
    this.overlay.classList.remove("hidden");
  }

  private openApproval(
    title: string,
    subject: string | undefined,
    cwd: string | undefined,
    reason: string | undefined,
    respond: (result: unknown) => void,
  ): void {
    const rows = el("div", { class: "dialog-rows" });
    if (subject) rows.append(this.row("subject", subject));
    if (cwd) rows.append(this.row("cwd", cwd));
    if (reason) rows.append(this.row("reason", reason));

    const buttons = el("div", { class: "dialog-buttons" });
    for (const { decision, label, primary } of DECISIONS) {
      buttons.append(
        el(
          "button",
          {
            class: primary ? "primary" : "",
            type: "button",
            onclick: () => {
              respond({ decision });
              this.closeActive();
            },
          },
          label,
        ),
      );
    }

    this.show(
      el(
        "div",
        { class: "dialog" },
        el("h2", {}, title),
        rows,
        el("p", { class: "dialog-hint" }, "The tool call is suspended until you answer."),
        buttons,
      ),
    );
  }

  private openUserInput(p: UserInputParams, respond: (result: unknown) => void): void {
    const form = el("form", { class: "dialog-form" });
    const inputs: Array<HTMLInputElement> = [];
    for (const question of p.questions) {
      const input = el("input", { type: "text", placeholder: "your answer" }) as HTMLInputElement;
      inputs.push(input);
      form.append(
        el(
          "label",
          { class: "dialog-field" },
          el("span", { class: "field-header" }, question.header),
          el("span", { class: "field-question" }, question.question),
          input,
        ),
      );
    }
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const answers: Record<string, { answers: string[] }> = {};
      p.questions.forEach((question, index) => {
        const value = inputs[index]?.value.trim();
        answers[question.id] = { answers: value ? [value] : [] };
      });
      respond({ answers });
      this.closeActive();
    });
    form.append(
      el(
        "div",
        { class: "dialog-buttons" },
        el(
          "button",
          {
            class: "",
            type: "button",
            onclick: () => {
              respond({ answers: {} });
              this.closeActive();
            },
          },
          "Skip (no answers)",
        ),
        el("button", { class: "primary", type: "submit" }, "Submit"),
      ),
    );

    this.show(
      el(
        "div",
        { class: "dialog" },
        el("h2", {}, "The agent asks for input"),
        form,
        el("p", { class: "dialog-hint" }, "The turn is blocked until you answer."),
      ),
    );
    inputs[0]?.focus();
  }

  private openElicitation(p: ElicitationParams, respond: (result: unknown) => void): void {
    const textarea = el("textarea", {
      class: "dialog-textarea",
      placeholder: 'Response JSON (optional, e.g. {"confirm": true})',
    }) as HTMLTextAreaElement;
    const submit = () => {
      const raw = textarea.value.trim();
      let parsed: unknown = {};
      if (raw) {
        try {
          parsed = JSON.parse(raw) as unknown;
        } catch {
          parsed = { text: raw };
        }
      }
      respond(parsed);
      this.closeActive();
    };
    this.show(
      el(
        "div",
        { class: "dialog" },
        el("h2", {}, `MCP server "${p.serverName}" requests input`),
        textarea,
        el("p", { class: "dialog-hint" }, "The turn is blocked until you answer."),
        el(
          "div",
          { class: "dialog-buttons" },
          el(
            "button",
            {
              class: "",
              type: "button",
              onclick: () => {
                respond({});
                this.closeActive();
              },
            },
            "Skip",
          ),
          el("button", { class: "primary", type: "button", onclick: submit }, "Submit"),
        ),
      ),
    );
    textarea.focus();
  }

  private row(label: string, value: string): HTMLElement {
    return el(
      "div",
      { class: "dialog-row" },
      el("span", { class: "row-label" }, label),
      el("span", { class: "row-value" }, value),
    );
  }
}
