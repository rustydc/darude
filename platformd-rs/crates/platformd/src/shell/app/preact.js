// Central Preact + HTM hub. Every shell module imports from here so the
// vendored ESM builds (resolved via the import map in index.html) are
// referenced in exactly one place. `html` is the HTM tagged-template
// bound to Preact's `h`, giving JSX-like markup with no build step.
import { h } from "preact";
import htm from "htm";

export * from "preact";
export * from "preact/hooks";
export const html = htm.bind(h);
