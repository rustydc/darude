// CapsScript editor: CodeMirror 6 + schema-driven autocomplete + hover.
//
// The completion source is the stash — the caps shared into this grain,
// with their methods introspected server-side from the same schemas the
// dispatch path uses (/api/stash carries them, doc comments included:
// extracted from the .capnp sources at wire build time and joined by
// node display_name). Completions are one more lowering of the cap
// surface (docs/tool-calling-conventions.md):
//   - a bare identifier completes to a stash label (or `blobs`)
//   - `label.` completes to that cap's methods — signature in the
//     detail, doc comment + result fields in the info panel
//   - hovering `label` or `label.method` in written code shows the
//     same docs without retyping
//
// Bundled by build.sh into editor.bundle.js (committed; served by the
// grain itself — no CDN inside the sandbox). Exposes window.CapsEditor.

import { basicSetup, EditorView } from "codemirror";
import { python } from "@codemirror/lang-python";
import { autocompletion } from "@codemirror/autocomplete";
import { hoverTooltip } from "@codemirror/view";

// Latest stash snapshot: [{label, interface, rights, doc, methods:
// [{name, params: [{name, ty}], results: [{name, ty}], doc}]}]
let stash = [];

function sig(m) {
  return "(" + m.params.map((p) => p.name + ": " + p.ty).join(", ") + ")";
}

function el(tag, style, text) {
  const e = document.createElement(tag);
  if (style) e.style.cssText = style;
  if (text) e.textContent = text;
  return e;
}

// Shared doc card: doc comment (if any) + result shape (if any).
// Schema comments arrive hard-wrapped at source width; reflow them —
// blank lines are paragraph breaks, single newlines are soft.
function docCard(title, doc, m) {
  const box = el("div", "max-width: 26rem; padding: .4rem .5rem; font-size: .8rem; line-height: 1.35;");
  if (title) box.appendChild(el("div", "font-family: ui-monospace, monospace; font-weight: 600; margin-bottom: .25rem;", title));
  if (doc) {
    for (const para of doc.split(/\n\s*\n/)) {
      const text = para.replace(/\s*\n\s*/g, " ").trim();
      if (text) box.appendChild(el("div", "color: #333; margin: 0 0 .35rem;", text));
    }
  }
  if (m && m.results.length) {
    box.appendChild(el("div",
      "font-family: ui-monospace, monospace; color: #5f6368; margin-top: .3rem;",
      "→ {" + m.results.map((r) => r.name + ": " + r.ty).join(", ") + "}"));
  }
  return box;
}

function completions(context) {
  // Member access: `label.<partial>` → the cap's methods.
  const member = context.matchBefore(/[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z0-9_]*$/);
  if (member) {
    const dot = member.text.lastIndexOf(".");
    const obj = member.text.slice(0, dot);
    const entry = stash.find((e) => e.label === obj);
    if (!entry) return null;
    return {
      from: member.from + dot + 1,
      options: entry.methods.map((m) => ({
        label: m.name,
        type: "method",
        detail: sig(m),
        info: m.doc || m.results.length ? () => docCard(null, m.doc, m) : null,
        apply: m.name + "(",
        boost: 1,
      })),
    };
  }
  // Bare identifier → stash labels (the script's cap globals) + blobs.
  const word = context.matchBefore(/[A-Za-z_][A-Za-z0-9_]*$/);
  if (!word && !context.explicit) return null;
  const opts = stash.map((e) => ({
    label: e.label,
    type: "variable",
    detail: e.interface,
    info: e.doc ? () => docCard(null, e.doc, null) : null,
  }));
  opts.push({ label: "blobs", type: "variable", detail: "run attachments" });
  return { from: word ? word.from : context.pos, options: opts };
}

// Hover on written code: `label` shows the interface doc, `label.method`
// the method's signature + doc + result shape.
const stashHover = hoverTooltip((view, pos) => {
  const line = view.state.doc.lineAt(pos);
  const text = line.text;
  const off = pos - line.from;
  // The identifier under the cursor.
  let start = off, end = off;
  const idc = (c) => /[A-Za-z0-9_]/.test(c);
  while (start > 0 && idc(text[start - 1])) start--;
  while (end < text.length && idc(text[end])) end++;
  if (start === end) return null;
  const word = text.slice(start, end);

  let dom = null;
  if (start > 0 && text[start - 1] === ".") {
    // Method position: identifier before the dot names the cap.
    let os = start - 1;
    while (os > 0 && idc(text[os - 1])) os--;
    const obj = text.slice(os, start - 1);
    const entry = stash.find((e) => e.label === obj);
    const m = entry && entry.methods.find((mm) => mm.name === word);
    if (m) dom = docCard(obj + "." + m.name + sig(m), m.doc, m);
  } else {
    const entry = stash.find((e) => e.label === word);
    if (entry) dom = docCard(word + ": " + entry.interface, entry.doc, null);
  }
  if (!dom) return null;
  return {
    pos: line.from + start,
    end: line.from + end,
    above: true,
    create: () => ({ dom }),
  };
});

window.CapsEditor = {
  mount(parent, doc) {
    const view = new EditorView({
      doc,
      parent,
      extensions: [
        basicSetup,
        python(),
        autocompletion({ override: [completions] }),
        stashHover,
        EditorView.theme({
          "&": { height: "100%", fontSize: "0.9rem" },
          ".cm-scroller": { fontFamily: "ui-monospace, monospace" },
          ".cm-tooltip": { backgroundColor: "#fff", border: "1px solid #ddd" },
        }),
      ],
    });
    return {
      getValue: () => view.state.doc.toString(),
      setValue: (text) =>
        view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } }),
      focus: () => view.focus(),
    };
  },
  setStash(entries) {
    stash = entries || [];
  },
};
