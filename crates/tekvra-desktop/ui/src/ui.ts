// Modal helpers for client-initiated dialogs (settings, queue, inspectors, prompts).
// Server-initiated requests keep their own queue in dialogs.ts so a turn never waits
// behind a client dialog.

import { el } from "./dom.ts";

export interface Modal {
  root: HTMLElement;
  body: HTMLElement;
  close: () => void;
}

/** Opens a modal on the shared overlay; `onClose` runs when it is dismissed. */
export function openModal(
  overlay: HTMLElement,
  title: string,
  options: { class?: string; onClose?: () => void } = {},
): Modal {
  const body = el("div", { class: "modal-body" });
  const close = (): void => {
    overlay.replaceChildren();
    overlay.classList.add("hidden");
    options.onClose?.();
  };
  const root = el(
    "div",
    { class: `dialog modal ${options.class ?? ""}`, role: "dialog", "aria-label": title },
    el(
      "div",
      { class: "modal-head" },
      el("h2", {}, title),
      el("button", { class: "modal-close", type: "button", "aria-label": "Close", onclick: close }, "×"),
    ),
    body,
  );
  overlay.replaceChildren(root);
  overlay.classList.remove("hidden");
  return { root, body, close };
}

/** A yes/no question; resolves with the decision. */
export function confirmModal(overlay: HTMLElement, title: string, message: string, yes = "Continue"): Promise<boolean> {
  return new Promise((resolve) => {
    const modal = openModal(overlay, title, { onClose: () => resolve(false) });
    const done = (value: boolean) => {
      // Clear the overlay directly: `modal.close()` runs `onClose`, which would
      // resolve `false` before the answer is recorded.
      overlay.replaceChildren();
      overlay.classList.add("hidden");
      resolve(value);
    };
    modal.body.append(
      el("p", { class: "modal-text" }, message),
      el(
        "div",
        { class: "dialog-buttons" },
        el("button", { type: "button", onclick: () => done(false) }, "Cancel"),
        el("button", { class: "primary", type: "button", onclick: () => done(true) }, yes),
      ),
    );
  });
}

/** A single text field; resolves with the trimmed value or null when cancelled. */
export function promptModal(
  overlay: HTMLElement,
  title: string,
  fields: Array<{ label: string; value?: string; placeholder?: string; secret?: boolean; hint?: string }>,
  submit = "Save",
): Promise<Array<string> | null> {
  return new Promise((resolve) => {
    const modal = openModal(overlay, title, { onClose: () => resolve(null) });
    const form = el("form", { class: "dialog-form" }) as HTMLFormElement;
    const inputs: HTMLInputElement[] = [];
    for (const field of fields) {
      const input = el("input", {
        type: field.secret ? "password" : "text",
        placeholder: field.placeholder ?? "",
        value: field.value ?? "",
        autocomplete: "off",
      }) as HTMLInputElement;
      inputs.push(input);
      form.append(
        el(
          "label",
          { class: "dialog-field" },
          el("span", { class: "field-header" }, field.label),
          field.hint ? el("span", { class: "field-question" }, field.hint) : null,
          input,
        ),
      );
    }
    const submitValue = (): void => {
      const values = inputs.map((input) => input.value.trim());
      // Close through the overlay directly: `modal.close()` runs `onClose`, which
      // would settle the promise with null before the values land.
      overlay.replaceChildren();
      overlay.classList.add("hidden");
      resolve(values);
    };
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      submitValue();
    });
    form.append(
      el(
        "div",
        { class: "dialog-buttons" },
        el("button", { type: "button", onclick: () => { modal.close(); resolve(null); } }, "Cancel"),
        el("button", { class: "primary", type: "submit" }, submit),
      ),
    );
    modal.body.append(form);
    inputs[0]?.focus();
  });
}

/** Shows an error line inside a modal body (replaces the previous one). */
export function showErrorLine(body: HTMLElement, message: string): void {
  body.querySelector(".modal-error")?.remove();
  body.append(el("div", { class: "modal-error", role: "alert" }, message));
}
