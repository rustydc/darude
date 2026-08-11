// CapsScript editor: CodeMirror 6 + schema-driven autocomplete.
//
// The completion source is the stash — the caps shared into this grain,
// with their methods introspected server-side from the same schemas the
// dispatch path uses (/api/stash carries them). Completions are one more
// lowering of the cap surface (docs/tool-calling-conventions.md):
//   - a bare identifier completes to a stash label (or `blobs`)
//   - `label.` completes to that cap's methods, signature in the detail,
//     result fields in the info popup
//
// Bundled by build.sh into editor.bundle.js (committed; served by the
// grain itself — no CDN inside the sandbox). Exposes window.CapsEditor.

import { basicSetup, EditorView } from "codemirror";
import { python } from "@codemirror/lang-python";
import { autocompletion } from "@codemirror/autocomplete";

// Latest stash snapshot: [{label, interface, rights, methods:
// [{name, params: [{name, ty}], results: [{name, ty}]}]}]
let stash = [];

function sig(m) {
  return "(" + m.params.map((p) => p.name + ": " + p.ty).join(", ") + ")";
}

function resultInfo(m) {
  if (!m.results.length) return null;
  return "→ {" + m.results.map((r) => r.name + ": " + r.ty).join(", ") + "}";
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
        info: resultInfo(m),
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
  }));
  opts.push({ label: "blobs", type: "variable", detail: "run attachments" });
  return { from: word ? word.from : context.pos, options: opts };
}

window.CapsEditor = {
  mount(parent, doc) {
    const view = new EditorView({
      doc,
      parent,
      extensions: [
        basicSetup,
        python(),
        autocompletion({ override: [completions] }),
        EditorView.theme({
          "&": { height: "100%", fontSize: "0.9rem" },
          ".cm-scroller": { fontFamily: "ui-monospace, monospace" },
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
