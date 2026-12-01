// Settings surface (design D5): account state, OAuth sign-in with progress and cancel,
// sign-out, provider API keys and endpoints in providers.toml, the default model and
// permission mode in tekvra.toml, and per-thread model/approval-policy overrides. The
// client stores nothing itself: every field writes through the protocol, and provider or
// account changes are read by the driver at startup, so the dialog says they apply after
// a backend restart and offers the restart action.

import { el } from "./dom";
import { openModal } from "./ui";
import type { RpcClient } from "./rpc";
import type { AccountState, ModelOption, ProviderOption } from "./types";

interface Modal {
  body: HTMLElement;
  close: () => void;
}

export interface SettingsDeps {
  rpc: RpcClient;
  /** The active thread for per-thread controls, or null before the first message. */
  activeThreadId: () => string | null;
  /** The per-thread model override in effect (select initial value). */
  currentModelOverride: () => string | null;
  /** The active thread's approval policy (select initial value), when known. */
  currentApprovalPolicy: () => string | Record<string, unknown> | null;
  /** Applies the per-thread model override the user picked. */
  onModelOverride: (model: string | null) => void;
  /** Applies the per-thread approval policy the user picked. */
  onApprovalPolicy: (policy: string) => void;
  onError: (message: string) => void;
}

const APPROVAL_POLICIES = ["untrusted", "on-request", "never"] as const;
const PERMISSION_MODES = ["plan", "read_only", "build", "auto", "yolo"] as const;

export class Settings {
  /** Unregisters the `account/login/completed` listener while a sign-in runs. */
  private unregisterLogin: (() => void) | null = null;

  constructor(
    private readonly deps: SettingsDeps,
    private readonly overlay: HTMLElement,
  ) {}

  async open(): Promise<void> {
    const modal = openModal(this.overlay, "Settings", { class: "settings-dialog" });
    await this.render(modal);
  }

  private async render(modal: Modal): Promise<void> {
    modal.body.replaceChildren(el("p", { class: "modal-status" }, "Loading…"));
    const [account, modelsRes, providersRes, configRes] = await Promise.all([
      this.deps.rpc.request("account/read").catch(() => null),
      this.deps.rpc.request("model/list").catch(() => null),
      this.deps.rpc.request("modelProvider/list").catch(() => null),
      this.deps.rpc.request("config/read").catch(() => null),
    ]);
    const models = ((modelsRes as { data?: ModelOption[] } | null)?.data ?? []) as ModelOption[];
    const providers = ((providersRes as { data?: ProviderOption[] } | null)?.data ??
      []) as ProviderOption[];
    const config = (configRes as {
      config?: { model?: string; agent?: { default_mode?: string } };
    } | null)?.config;

    const sections: HTMLElement[] = [
      this.accountSection(modal, account as AccountState | null),
      this.providersSection(providers),
      this.defaultsSection(models, config?.model, config?.agent?.default_mode),
    ];
    const thread = this.threadSection(models);
    if (thread) sections.push(thread);
    modal.body.replaceChildren(...sections);
  }

  // ---- Account ----------------------------------------------------------------

  private accountSection(modal: Modal, account: AccountState | null): HTMLElement {
    const state = el("p", { class: "modal-status settings-account-state" });
    if (!account) {
      state.textContent = "Account state unavailable.";
    } else if (account.account?.type === "chatgpt") {
      state.textContent = `Signed in with ChatGPT${account.account.planType ? ` (${account.account.planType})` : ""}.`;
    } else if (account.account?.type === "apiKey") {
      state.textContent = "Using an OpenAI API key.";
    } else {
      state.textContent = "No OpenAI account configured.";
    }

    const apiKeyInput = el("input", {
      class: "settings-input",
      type: "password",
      placeholder: "OpenAI API key (sk-…)",
      "aria-label": "OpenAI API key",
    }) as HTMLInputElement;
    const saveKey = async (): Promise<void> => {
      const key = apiKeyInput.value.trim();
      if (!key) return;
      await this.deps.rpc
        .request("account/login/start", { type: "apiKey", apiKey: key })
        .then(() => this.render(modal))
        .catch((err: string) => this.deps.onError(err));
    };
    apiKeyInput.addEventListener("keydown", (event) => {
      if ((event as KeyboardEvent).key === "Enter") void saveKey();
    });

    const buttons = el(
      "div",
      { class: "settings-row" },
      el(
        "button",
        {
          class: "primary",
          type: "button",
          onclick: () => void this.startChatgptLogin(modal),
        },
        "Sign in with ChatGPT",
      ),
      apiKeyInput,
      el("button", { type: "button", onclick: () => void saveKey() }, "Save key"),
    );
    if (account?.account) {
      buttons.append(
        el(
          "button",
          {
            type: "button",
            onclick: () => {
              void this.deps.rpc
                .request("account/logout", {})
                .then(() => this.render(modal))
                .catch((err: string) => this.deps.onError(err));
            },
          },
          "Sign out",
        ),
      );
    }

    return el(
      "section",
      { class: "settings-section" },
      el("h3", {}, "Account"),
      state,
      buttons,
    );
  }

  /** Starts the ChatGPT OAuth flow and shows progress until it completes or is cancelled. */
  private async startChatgptLogin(modal: Modal): Promise<void> {
    let started: { loginId?: string; authUrl?: string } | null = null;
    try {
      started = (await this.deps.rpc.request("account/login/start", {
        type: "chatgpt",
      })) as { loginId?: string; authUrl?: string };
    } catch (err) {
      this.deps.onError(String(err));
      return;
    }
    const loginId = started.loginId ?? "";
    this.unregisterLogin?.();
    this.unregisterLogin = this.deps.rpc.addListener((msg) => {
      if (msg.kind !== "notification" || msg.method !== "account/login/completed") return;
      const params = (msg.params ?? {}) as { loginId?: string };
      if (loginId && params.loginId !== loginId) return;
      this.unregisterLogin?.();
      this.unregisterLogin = null;
      if (modal.body.isConnected) void this.render(modal);
    });

    const body = el(
      "div",
      { class: "settings-login" },
      el("p", {}, "Waiting for the browser sign-in to complete…"),
      started.authUrl
        ? el(
            "p",
            { class: "modal-status" },
            "Open ",
            el("a", { href: started.authUrl, target: "_blank", rel: "noreferrer" }, started.authUrl),
          )
        : el("p", { class: "modal-status" }, "No authorization URL was returned."),
      el(
        "div",
        { class: "dialog-buttons" },
        el(
          "button",
          {
            type: "button",
            onclick: () => {
              // Cancelling abandons the pending login; the loopback listener times out
              // on its own and a late completion only refreshes the account view.
              this.unregisterLogin?.();
              this.unregisterLogin = null;
              void this.render(modal);
            },
          },
          "Cancel",
        ),
      ),
    );
    modal.body.querySelector(".settings-section")?.replaceWith(body);
  }

  // ---- Providers ---------------------------------------------------------------

  private providersSection(providers: ProviderOption[]): HTMLElement {
    const select = el(
      "select",
      { class: "settings-input", "aria-label": "Provider" },
      ...providers.map((p) => {
        const option = el("option", { value: p.id }, p.displayName || p.id) as HTMLOptionElement;
        option.dataset.baseUrl = p.baseUrl ?? "";
        return option;
      }),
    ) as HTMLSelectElement;
    const apiKey = el("input", {
      class: "settings-input",
      type: "password",
      placeholder: "API key for the chosen provider",
      "aria-label": "Provider API key",
    }) as HTMLInputElement;
    const endpoint = el("input", {
      class: "settings-input",
      type: "text",
      placeholder: "Custom base URL (optional)",
      "aria-label": "Provider base URL",
    }) as HTMLInputElement;
    const status = el("p", { class: "modal-status" }, "");

    const save = async (): Promise<void> => {
      const id = select.value;
      if (!id) return;
      const edits: Array<Record<string, unknown>> = [];
      if (apiKey.value.trim()) {
        // The account element must exist before deeper paths: create accounts[0],
        // then set the key (a deep write on a missing array fails validation).
        edits.push({
          file: "providers",
          mergeStrategy: "replace",
          keyPath: `providers.${id}.accounts[0]`,
          value: { name: "default" },
        });
        edits.push({
          file: "providers",
          mergeStrategy: "replace",
          keyPath: `providers.${id}.accounts[0].api_key`,
          value: apiKey.value.trim(),
        });
      }
      if (endpoint.value.trim()) {
        edits.push({
          file: "providers",
          mergeStrategy: "replace",
          keyPath: `providers.${id}.base_url`,
          value: endpoint.value.trim(),
        });
      }
      if (edits.length === 0) {
        status.textContent = "Nothing to save.";
        return;
      }
      try {
        await this.deps.rpc.request("config/batchWrite", {
          edits: edits.map((edit) => ({ file: "providers", mergeStrategy: "replace", ...edit })),
        });
        status.textContent = "Saved. Provider changes apply after a backend restart.";
      } catch (err) {
        status.textContent = String(err);
        this.deps.onError(String(err));
      }
    };

    return el(
      "section",
      { class: "settings-section" },
      el("h3", {}, "Providers"),
      el("p", { class: "modal-status" }, "Stored in providers.toml through the backend."),
      select,
      apiKey,
      endpoint,
      el("div", { class: "settings-row" }, el("button", { type: "button", onclick: () => void save() }, "Save provider")),
      status,
      el(
        "button",
        {
          type: "button",
          onclick: () => {
            void this.deps.rpc.restart().catch((err: string) => this.deps.onError(err));
          },
        },
        "Restart backend now",
      ),
    );
  }

  // ---- Defaults ----------------------------------------------------------------

  private defaultsSection(models: ModelOption[], currentModel: string | undefined, currentMode: string | undefined): HTMLElement {
    const modelSelect = this.modelSelect(models, currentModel, "Default model", false);
    const modeSelect = el(
      "select",
      { class: "settings-input", "aria-label": "Default permission mode" },
      ...PERMISSION_MODES.map((mode) => {
        const option = el("option", { value: mode }, mode) as HTMLOptionElement;
        if (mode === currentMode) option.selected = true;
        return option;
      }),
    ) as HTMLSelectElement;
    const status = el("p", { class: "modal-status" }, "");

    const write = async (keyPath: string, value: string): Promise<void> => {
      try {
        await this.deps.rpc.request("config/value/write", {
          keyPath,
          value,
          mergeStrategy: "replace",
        });
        status.textContent = `Saved ${keyPath}.`;
      } catch (err) {
        status.textContent = String(err);
        this.deps.onError(String(err));
      }
    };
    modelSelect.addEventListener("change", () => void write("model", modelSelect.value));
    modeSelect.addEventListener("change", () => void write("agent.default_mode", modeSelect.value));

    return el(
      "section",
      { class: "settings-section" },
      el("h3", {}, "Defaults"),
      el("p", { class: "modal-status" }, "Stored in tekvra.toml; the model applies live."),
      modelSelect,
      modeSelect,
      status,
    );
  }

  // ---- Per-thread overrides ------------------------------------------------------

  private threadSection(models: ModelOption[]): HTMLElement | null {
    const threadId = this.deps.activeThreadId();
    if (!threadId) return null;
    const override = this.deps.currentModelOverride();
    const modelSelect = this.modelSelect(models, override, "Model for this thread", true);
    if (override === null) {
      const first = modelSelect.querySelector("option") as HTMLOptionElement | null;
      if (first) first.selected = true;
    }
    modelSelect.addEventListener("change", () => {
      const value = modelSelect.value === "" ? null : modelSelect.value;
      this.deps.onModelOverride(value);
    });

    const policy = this.deps.currentApprovalPolicy();
    const policyLabel =
      typeof policy === "string" ? policy : policy === null || policy === undefined ? "" : "granular";
    const policySelect = el(
      "select",
      { class: "settings-input", "aria-label": "Approval policy for this thread" },
      ...APPROVAL_POLICIES.map((value) => {
        const option = el("option", { value }, value) as HTMLOptionElement;
        if (value === policyLabel) option.selected = true;
        return option;
      }),
    ) as HTMLSelectElement;
    policySelect.addEventListener("change", () => {
      void this.deps.rpc
        .request("thread/approvalPolicy/set", { threadId, approvalPolicy: policySelect.value })
        .then(() => this.deps.onApprovalPolicy(policySelect.value))
        .catch((err: string) => this.deps.onError(err));
    });

    return el(
      "section",
      { class: "settings-section" },
      el("h3", {}, "This thread"),
      modelSelect,
      policySelect,
    );
  }

  /** A model `<select>`; `withDefaultOption` leads with the empty "thread default" choice. */
  private modelSelect(
    models: ModelOption[],
    selected: string | null | undefined,
    label: string,
    withDefaultOption: boolean,
  ): HTMLSelectElement {
    const options: HTMLElement[] = withDefaultOption
      ? [el("option", { value: "" }, "thread default")]
      : [];
    options.push(
      ...models.map((m) => {
        const option = el("option", { value: m.id }, m.displayName || m.id) as HTMLOptionElement;
        if (m.id === selected) option.selected = true;
        return option;
      }),
    );
    return el("select", { class: "settings-input", "aria-label": label }, ...options) as HTMLSelectElement;
  }
}
