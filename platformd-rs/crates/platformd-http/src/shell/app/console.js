// Console tab: pick a grain, an introspectable method, fill a form built
// from the capnp-derived JSON-Schema, and dispatch (or schedule) the call
// under your identity. The form fields are rendered by Preact but left
// uncontrolled; values are read back by walking the DOM on submit
// (collectField), which keeps the recursive object/array/cap handling
// straightforward without mirroring the whole tree into component state.
import { html, useState, useEffect, useRef } from "@app/preact.js";
import { short, getJson } from "@app/api.js";
import { useLoader } from "@app/ui.js";

// --- DOM → JSON collection (walks a rendered SchemaField subtree) ------

function collectField(node) {
  if (node.dataset.skip) return undefined;
  const kind = node.dataset.kind;
  if (kind === "object") {
    const fs = node.querySelector(":scope > fieldset[data-kind='object']") || node;
    const out = {};
    for (const child of fs.children) {
      if (child.tagName === "LEGEND") continue;
      if (!child.dataset || !child.dataset.path) continue;
      const key = child.dataset.path.split(".").pop();
      const v = collectField(child);
      if (v !== undefined) out[key] = v;
    }
    return out;
  }
  if (kind === "array") {
    const items = node.querySelector(".con-array-items");
    const out = [];
    if (items) {
      for (const row of items.children) {
        const f = row.querySelector(":scope > .con-field");
        if (f) {
          const v = collectField(f);
          if (v !== undefined) out.push(v);
        }
      }
    }
    return out;
  }
  const input = node.querySelector(":scope > .con-input");
  if (!input) return undefined;
  if (kind === "capref") return input.value === "" ? undefined : input.value;
  if (kind === "bool") return input.checked;
  if (kind === "integer") return input.value === "" ? 0 : parseInt(input.value, 10);
  if (kind === "number") return input.value === "" ? 0 : parseFloat(input.value);
  if (kind === "blob") {
    // BlobField stashes the picked file as JSON {mimeType, fileName,
    // data(base64)} in its hidden input; no file picked → leave unset.
    if (!input.value) return undefined;
    try { return JSON.parse(input.value); } catch { return undefined; }
  }
  return input.value; // string / enum
}

// --- recursive schema → form widget -----------------------------------

// Docs ride the schemas now (sourceInfo → per-param `description`, and
// the methods payload carries `doc` per method/interface). Params show
// the first sentence inline (full text on hover); the method's doc
// renders under the picker.
function firstPara(doc) {
  if (!doc) return "";
  return doc.split(/\n\s*\n/)[0].replace(/\s*\n\s*/g, " ").trim();
}
function docLabel(label, schema) {
  if (!label) return null;
  const d = schema && schema.description;
  return html`<label title=${d || undefined}>${label}</label>`;
}
function docHint(schema) {
  const d = schema && schema.description;
  if (!d) return null;
  return html`<div class="status" style="font-size:11px;white-space:normal;max-width:520px;" title=${d}>${d}</div>`;
}

let arrayKeySeq = 0;

function ScalarField({ label, schema, path }) {
  const type = schema.type;
  let input;
  if (Array.isArray(schema.enum)) {
    input = html`<select class="con-input">
      ${schema.enum.map((v) => html`<option key=${v} value=${v}>${v}</option>`)}
    </select>`;
    return html`<div class="con-field" data-path=${path} data-kind="enum">
      ${docLabel(label, schema)}${input}${docHint(schema)}
    </div>`;
  }
  let kind = "string";
  if (type === "boolean") {
    kind = "bool";
    input = html`<input class="con-input" type="checkbox" />`;
  } else if (type === "integer" || type === "number") {
    kind = type;
    input = html`<input class="con-input" type="number" step=${type === "integer" ? "1" : undefined} />`;
  } else {
    input = html`<input class="con-input" type="text" placeholder=${schema.contentEncoding === "base64" ? "base64" : undefined} />`;
  }
  return html`<div class="con-field" data-path=${path} data-kind=${kind}>
    ${docLabel(label, schema)}${input}${docHint(schema)}
  </div>`;
}

// A Blob param (`x-blob` on the lowered schema — the platform-shared
// blob.capnp): a file picker instead of three bare fields. The picked
// file is read to base64 and stashed as {mimeType, fileName, data}
// JSON in a hidden .con-input, which collectField parses back out.
function BlobField({ label, path }) {
  const [picked, setPicked] = useState(null);
  return html`<div class="con-field" data-path=${path} data-kind="blob">
    ${label ? html`<label>${label}</label>` : null}
    <input class="con-input" type="hidden" />
    <input
      type="file"
      onChange=${(e) => {
        const el = e.target;
        const hidden = el.parentNode.querySelector(":scope > .con-input");
        const f = el.files && el.files[0];
        if (!f) {
          hidden.value = "";
          setPicked(null);
          return;
        }
        const reader = new FileReader();
        reader.onload = () => {
          // result is "data:<mime>;base64,<data>" — keep the base64.
          const data = String(reader.result).split(",", 2)[1] || "";
          hidden.value = JSON.stringify({
            mimeType: f.type || "application/octet-stream",
            fileName: f.name || "",
            data,
          });
          setPicked({ name: f.name, size: f.size, type: f.type });
        };
        reader.readAsDataURL(f);
      }}
    />
    ${picked
      ? html`<div class="status" style="font-size:11px">${picked.name} · ${picked.type || "?"} · ${picked.size} bytes</div>`
      : null}
  </div>`;
}

// A Blob in a result: the server wraps it as {"$blob": {mimeType,
// fileName, data(base64)}}. Images render inline; everything else gets
// a download link. Used by renderResult below.
function BlobResult({ blob }) {
  const url = `data:${blob.mimeType || "application/octet-stream"};base64,${blob.data}`;
  const name = blob.fileName || "blob";
  const bytes = Math.ceil((blob.data.length * 3) / 4);
  if ((blob.mimeType || "").startsWith("image/")) {
    return html`<div style="margin:6px 0">
      <img src=${url} alt=${name} style="max-width:360px;max-height:280px;border:1px solid var(--border);border-radius:6px;display:block" />
      <div class="status" style="font-size:11px">
        <a href=${url} download=${name}>${name}</a> · ${blob.mimeType} · ~${bytes} bytes
      </div>
    </div>`;
  }
  return html`<div class="status" style="margin:6px 0">
    📄 <a href=${url} download=${name}>${name}</a> · ${blob.mimeType || "?"} · ~${bytes} bytes
  </div>`;
}

// Walk a result JSON tree: replace every {"$blob": …} node with a short
// placeholder string (so the JSON stays readable instead of a wall of
// base64) and collect the blobs for rendering below the JSON.
function extractBlobs(node, blobs) {
  if (Array.isArray(node)) return node.map((x) => extractBlobs(x, blobs));
  if (node && typeof node === "object") {
    if (node.$blob && typeof node.$blob === "object") {
      blobs.push(node.$blob);
      const b = node.$blob;
      return `<blob #${blobs.length}: ${b.fileName || "unnamed"} (${b.mimeType || "?"})>`;
    }
    const out = {};
    for (const k of Object.keys(node)) out[k] = extractBlobs(node[k], blobs);
    return out;
  }
  return node;
}

function CapRefField({ label, schema, path, grains, stashedCaps }) {
  const want = schema["x-cap-interface"];
  if (!want) {
    return html`<div class="con-field" data-path=${path} data-skip="1">
      ${label ? html`<label>${label}</label>` : null}
      <div class="status">(untyped capability param — not pickable; left unset)</div>
    </div>`;
  }
  return html`<div class="con-field" data-path=${path} data-kind="capref">
    ${docLabel(label, schema)}
    <select class="con-input">
      <option value="">(none)</option>
      ${grains
        .filter((g) => (g.provides || []).includes(want))
        .map((g) => html`<option key=${g.id} value=${`grain://${g.id}/${want}`}>${g.name} (${short(g.id)})</option>`)}
      ${stashedCaps
        .filter((c) => !c.interface || c.interface === want)
        .map((c, i) => html`<option key=${"cap" + i} value=${c.ref}>↩ returned cap (${c.ref.slice(0, 22)}…)</option>`)}
    </select>
    <div class="status" style="font-size:11px">cap → ${want}</div>
  </div>`;
}

function ArrayField({ label, schema, path, grains, stashedCaps }) {
  const [items, setItems] = useState([]);
  const itemSchema = schema.items || {};
  return html`<div class="con-field" data-path=${path} data-kind="array">
    ${docLabel(label, schema)}
    <div class="con-array-items">
      ${items.map(
        (key) => html`<div key=${key} style="display:flex;gap:6px;align-items:flex-start;margin:2px 0;">
          <${SchemaField} schema=${itemSchema} path=${path + "[]"} grains=${grains} stashedCaps=${stashedCaps} flex />
          <button type="button" style="padding:2px 8px;" onClick=${() => setItems((xs) => xs.filter((k) => k !== key))}>×</button>
        </div>`,
      )}
    </div>
    <button type="button" style="font-size:12px;padding:2px 8px;" onClick=${() => setItems((xs) => [...xs, ++arrayKeySeq])}>+ add item</button>
  </div>`;
}

export function SchemaField({ label, schema, path, grains, stashedCaps, flex }) {
  schema = schema || {};
  const style = flex ? "flex:1" : undefined;
  if (schema["x-cap-ref"]) {
    return html`<${CapRefWrap} style=${style}><${CapRefField} label=${label} schema=${schema} path=${path} grains=${grains} stashedCaps=${stashedCaps} /><//>`;
  }
  if (schema["x-blob"]) {
    return html`<div style=${style}><${BlobField} label=${label} path=${path} /></div>`;
  }
  if (schema.type === "object") {
    const props = schema.properties || {};
    return html`<div class="con-field" data-path=${path} data-kind="object" style=${style}>
      <fieldset data-kind="object" style="border:1px solid var(--border);border-radius:6px;padding:8px;margin:6px 0;">
        ${label ? html`<legend style="font-size:12px" title=${schema.description || undefined}>${label}</legend>` : null}
        ${docHint(schema)}
        ${Object.keys(props).map(
          (key) => html`<${SchemaField} key=${key} label=${key} schema=${props[key]} path=${path + "." + key} grains=${grains} stashedCaps=${stashedCaps} />`,
        )}
      </fieldset>
    </div>`;
  }
  if (schema.type === "array") {
    return html`<div style=${style}><${ArrayField} label=${label} schema=${schema} path=${path} grains=${grains} stashedCaps=${stashedCaps} /></div>`;
  }
  return html`<div style=${style}><${ScalarField} label=${label} schema=${schema} path=${path} /></div>`;
}

// CapRefField already emits the .con-field wrapper; this passthrough just
// lets us apply the optional flex style without double-wrapping.
function CapRefWrap({ style, children }) {
  return html`<div style=${style}>${children}</div>`;
}

// --- the tab -----------------------------------------------------------

export function ConsoleTab() {
  const { data: grainsData } = useLoader(
    async () => (await getJson("/api/instances")).filter((i) => !i.deleted && (i.provides || []).length > 0),
    [],
  );
  const grains = grainsData || [];
  const [grainId, setGrainId] = useState("");

  // Default to the first grain once the list arrives.
  useEffect(() => {
    if (grains.length && !grains.some((g) => g.id === grainId)) setGrainId(grains[0].id);
  }, [grains.length]);

  const { data: methodsData } = useLoader(async () => {
    if (!grainId) return [];
    const d = await getJson(`/api/grain/${encodeURIComponent(grainId)}/methods`);
    const out = [];
    for (const iface of d.interfaces || []) {
      for (const m of iface.methods || []) {
        out.push({ interface: iface.interface, name: m.name, params: m.params, doc: m.doc, signature: m.signature });
      }
    }
    return out;
  }, [grainId]);
  const methods = methodsData || [];

  const [methodIdx, setMethodIdx] = useState(0);
  useEffect(() => {
    setMethodIdx(0);
  }, [grainId, methods.length]);

  const [stashedCaps, setStashedCaps] = useState([]);
  const [result, setResult] = useState(null);
  const [when, setWhen] = useState("after");
  const [whenVal, setWhenVal] = useState("");
  const formRef = useRef(null);

  const method = methods[methodIdx];

  function collectParams() {
    const form = formRef.current;
    if (!form) return {};
    const top = form.querySelector(":scope > .con-field");
    return top ? collectField(top) : {};
  }

  async function sendNow() {
    if (!method) {
      setResult("pick a method first");
      return;
    }
    const params = collectParams();
    setResult("...");
    const r = await fetch(`/api/grain/${encodeURIComponent(grainId)}/invoke`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ interface: method.interface, method: method.name, params }),
    });
    const body = await r.json().catch(() => ({}));
    if (r.ok) {
      const caps = body.caps || [];
      if (caps.length) setStashedCaps((s) => [...s, ...caps]);
      // Pull returned blobs out of the JSON (placeholder strings keep
      // it readable) and render each as a preview / download below.
      const blobs = [];
      const display = extractBlobs(body.result, blobs);
      setResult(html`<div>
        <pre class="mono" style="white-space:pre-wrap;font-size:12px;">${JSON.stringify(display, null, 2)}</pre>
        ${blobs.map((b, i) => html`<${BlobResult} key=${i} blob=${b} />`)}
        ${caps.map(
          (c, i) => html`<div key=${i} class="status" style="font-size:11px">returned cap: <code>${c.ref}</code>${c.interface ? ` (${c.interface})` : ""}</div>`,
        )}
      </div>`);
    } else {
      setResult(`failed: ${body.error || r.statusText}`);
    }
  }

  const schedules = useLoader(async () => {
    if (!grainId) return [];
    return getJson(`/api/grain/${encodeURIComponent(grainId)}/schedules`);
  }, [grainId]);

  async function schedule() {
    if (!method) {
      setResult("pick a method first");
      return;
    }
    const n = parseFloat(whenVal);
    if (!(n > 0)) {
      setResult("enter a positive number");
      return;
    }
    const reqBody = { interface: method.interface, method: method.name, params: collectParams() };
    if (when === "after") reqBody.after_ms = Math.round(n * 1000);
    else if (when === "every") reqBody.every_ms = Math.round(n * 1000);
    else reqBody.at_epoch_ms = Math.round(n);
    setResult("...");
    const r = await fetch(`/api/grain/${encodeURIComponent(grainId)}/schedule`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(reqBody),
    });
    const body = await r.json().catch(() => ({}));
    if (r.ok) {
      setResult(`scheduled (${short(body.id)})`);
      schedules.reload();
    } else {
      setResult(`failed: ${body.error || r.statusText}`);
    }
  }

  let notice = null;
  if (grains.length === 0) notice = "no grains with provided interfaces";
  else if (grainId && methods.length === 0 && methodsData != null) notice = "this grain provides no introspectable methods";

  return html`<section>
    <h2>console — invoke a grain method</h2>
    <p class="status">
      Pick one of your grains, an interface it provides, and a method; the
      platform builds a form from the capnp schema and dispatches the call
      under your identity (audited like any caretaker call). Only interfaces
      the platform has a schema for appear. Capability-typed parameters offer
      your matching grains; binary (Blob) parameters take a file upload, and
      Blob results render as image previews / downloads.
    </p>
    <div class="powerbox-form">
      <label>grain</label>
      <select value=${grainId} onChange=${(e) => setGrainId(e.target.value)}>
        ${grains.map((i) => html`<option key=${i.id} value=${i.id}>${i.name} (${short(i.id)})</option>`)}
      </select>
      <label>method</label>
      <select value=${String(methodIdx)} onChange=${(e) => setMethodIdx(parseInt(e.target.value, 10))}>
        ${methods.map((m, idx) => html`<option key=${idx} value=${String(idx)}>${m.interface} · ${m.name}</option>`)}
      </select>
      ${method && method.signature
        ? html`<div class="status"><code>${method.signature}</code></div>`
        : ""}
      ${method && method.doc
        ? html`<div class="status" style="white-space:normal;max-width:640px;" title=${method.doc}>${firstPara(method.doc)}</div>`
        : null}

      <div ref=${formRef} key=${`${grainId}:${methodIdx}:${stashedCaps.length}`}>
        ${method
          ? html`<${SchemaField} label="" schema=${method.params} path="params" grains=${grains} stashedCaps=${stashedCaps} />`
          : null}
      </div>

      <div class="row" style="display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin-top:8px;">
        <button onClick=${sendNow}>send now</button>
        <span class="status">or schedule:</span>
        <select value=${when} onChange=${(e) => setWhen(e.target.value)}>
          <option value="after">in N seconds</option>
          <option value="every">every N seconds</option>
          <option value="at">at epoch ms</option>
        </select>
        <input type="number" step="1" placeholder="N" style="width:140px;" value=${whenVal} onInput=${(e) => setWhenVal(e.target.value)} />
        <button onClick=${schedule}>schedule</button>
      </div>
      <div class="status">${notice || result}</div>

      <h3 style="margin:16px 0 4px;font-size:13px;">scheduled</h3>
      <table>
        <thead><tr>
          <th>method</th><th>fire at</th><th>repeat</th><th>last fired</th><th></th>
        </tr></thead>
        <tbody>
          ${(schedules.data || []).map(
            (row) => html`<tr key=${row.id}>
              <td>${row.method || "trigger"}</td>
              <td>${new Date(row.fire_at).toLocaleString()}</td>
              <td>${row.repeat_ms ? `${Math.round(row.repeat_ms / 1000)}s` : "—"}</td>
              <td>${row.last_fired_at ? new Date(row.last_fired_at).toLocaleString() : "—"}</td>
              <td><button class="danger" onClick=${async () => {
                await fetch(`/api/grain/${encodeURIComponent(grainId)}/schedule/${row.id}/cancel`, { method: "POST" });
                schedules.reload();
              }}>cancel</button></td>
            </tr>`,
          )}
        </tbody>
      </table>
    </div>
  </section>`;
}
