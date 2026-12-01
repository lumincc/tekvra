// Markdown rendering for assistant messages (task 6.7): marked for Markdown,
// highlight.js with a small language set (the full bundle is ~9 MB), and
// DOMPurify over the final HTML since the input comes from a model.
//
// Budget: marked + highlight.js core with nine languages + DOMPurify stays
// under the 150 KB gzipped transcript allowance (design D7).

import DOMPurify from "dompurify";
import hljs from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import css from "highlight.js/lib/languages/css";
import diff from "highlight.js/lib/languages/diff";
import go from "highlight.js/lib/languages/go";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import python from "highlight.js/lib/languages/python";
import rust from "highlight.js/lib/languages/rust";
import typescript from "highlight.js/lib/languages/typescript";
import { Marked } from "marked";

for (const [name, language] of Object.entries({
  bash,
  css,
  diff,
  go,
  javascript,
  json,
  python,
  rust,
  typescript,
})) {
  hljs.registerLanguage(name, language);
}
hljs.registerAliases(["sh", "shell", "zsh"], { languageName: "bash" });
hljs.registerAliases(["js", "jsx"], { languageName: "javascript" });
hljs.registerAliases(["ts", "tsx"], { languageName: "typescript" });
hljs.registerAliases(["py"], { languageName: "python" });
hljs.registerAliases(["golang"], { languageName: "go" });
hljs.registerAliases(["rs"], { languageName: "rust" });
hljs.registerAliases(["html", "xml", "svg"], { languageName: "css" });

const marked = new Marked({
  gfm: true,
  breaks: false,
  async: false,
});

/** Marks a fenced block with its language and the highlighted HTML. */
function highlight(code: string, lang: string | undefined): string | null {
  if (!lang) return null;
  const language = hljs.getLanguage(lang) ? lang : null;
  if (!language) return null;
  try {
    return hljs.highlight(code, { language, ignoreIllegals: true }).value;
  } catch {
    return null;
  }
}

/**
 * Renders Markdown to sanitized HTML. `marked.parse` returns a string for the
 * synchronous configuration; DOMPurify then removes anything script-like.
 */
export function renderMarkdown(text: string): string {
  const raw = marked.parse(text) as string;
  return DOMPurify.sanitize(raw, {
    USE_PROFILES: { html: true },
    ADD_ATTR: ["data-lang"],
  });
}

/** Renders a fenced code block's contents with syntax highlighting, or as plain text. */
export function renderCodeBlock(code: string, lang: string | undefined): HTMLElement {
  const pre = document.createElement("pre");
  pre.className = "codeblock";
  const codeEl = document.createElement("code");
  const highlighted = highlight(code.replace(/\n$/, ""), lang);
  if (highlighted !== null) {
    codeEl.innerHTML = highlighted;
    codeEl.className = `hljs language-${lang ?? ""}`;
  } else {
    codeEl.textContent = code.replace(/\n$/, "");
  }
  pre.append(codeEl);
  return pre;
}

/**
 * Splits a Markdown document into segments: prose (rendered by marked) and fenced
 * code blocks (highlighted by highlight.js). Keeping code blocks separate lets the
 * highlighter run on the exact fenced content rather than on re-parsed HTML.
 */
export function renderMarkdownDocument(text: string): DocumentFragment {
  const fragment = document.createDocumentFragment();
  const pattern = /```([a-zA-Z0-9_+-]*)\n([\s\S]*?)(?:```|$)/g;
  let cursor = 0;
  for (const match of text.matchAll(pattern)) {
    const start = match.index ?? 0;
    if (start > cursor) {
      fragment.append(renderProse(text.slice(cursor, start)));
    }
    fragment.append(renderCodeBlock(match[2] ?? "", match[1] || undefined));
    cursor = start + match[0].length;
  }
  if (cursor < text.length) fragment.append(renderProse(text.slice(cursor)));
  return fragment;
}

/** Prose segment → a container of sanitized Markdown HTML. */
function renderProse(text: string): HTMLElement {
  const container = document.createElement("div");
  container.className = "markdown";
  if (text.trim()) container.innerHTML = renderMarkdown(text);
  return container;
}
