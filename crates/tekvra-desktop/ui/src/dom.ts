// Minimal DOM builder helpers (plain DOM, no framework — design P-D6).

export type Attrs = Record<string, string | boolean | EventListenerOrEventListenerObject>;

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs: Attrs = {},
  ...children: Array<Node | string | null | undefined>
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === false) continue;
    if (key === "class") node.className = String(value);
    else if (key.startsWith("on") && typeof value === "function") {
      node.addEventListener(key.slice(2).toLowerCase(), value as EventListener);
    } else node.setAttribute(key, String(value));
  }
  for (const child of children) {
    if (child == null) continue;
    node.append(child instanceof Node ? child : document.createTextNode(child));
  }
  return node;
}

/**
 * Batches text appends through requestAnimationFrame so a rapid delta stream touches
 * the DOM once per frame (design P-D6).
 */
export class TextSink {
  private queued = "";
  private scheduled = false;
  private readonly target: Text;

  constructor(target: Text) {
    this.target = target;
  }

  push(text: string): void {
    this.queued += text;
    if (!this.scheduled) {
      this.scheduled = true;
      requestAnimationFrame(() => {
        this.scheduled = false;
        if (this.queued) {
          this.target.appendData(this.queued);
          this.queued = "";
        }
      });
    }
  }
}

/** Escapes nothing but renders text safely via textContent (never innerHTML). */
export function textNode(initial = ""): Text {
  return document.createTextNode(initial);
}
