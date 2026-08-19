// Schema synthesis: a capscript project's declared functions become a
// real capnp interface (docs/capscript.md, "entry points are a
// capability interface").
//
// `enumerate_functions` parses the assembled project source for
// top-level `def`s (name, annotated params, return annotation,
// docstring). `synthesize` builds a serialized CodeGeneratorRequest
// from them at deploy time: an interface node whose methods are the
// functions, param/result struct nodes with hand-computed layout, and
// sourceInfo carrying the docstrings — so a deployed script registers
// at handshake like any bridge, the powerbox can offer it, the agent
// lowering gives its functions real schemas and descriptions, and the
// editor autocompletes it, all through the standard machinery.
//
// Stability rules (the consumer contract):
//   - The interface id derives from the project KEY, not the content:
//     stable across deploys.
//   - Method ordinals come from a persisted LEDGER (name → ordinal),
//     append-only. A deleted function keeps its slot as a placeholder
//     (same name, empty params) so later ordinals never shift; serving
//     answers it "unimplemented".
//   - Param/result struct ids derive from (project, method): stable.
//     Param layout is append-stable: existing params keep their
//     offsets as long as declaration order is preserved (the deploy
//     lint warns on reorders/removals).
//
// Type palette (annotation → capnp): str→Text, int→Int64,
// float→Float64, bool→Bool, bytes→Data; anything else (or no
// annotation) degrades to Text — models pass strings, and the script
// side is dynamic anyway. Returns map the same way into a single
// `result` field.

use capnp::message::ReaderOptions;
use capnp::schema_capnp::{code_generator_request, node, type_, value};
use capnp::serialize;
use std::collections::BTreeMap;

/// The reserved delegation method every synthesized interface carries
/// (docs/capscript.md, "scripted delegation"): `getFunction(name)`
/// vends a single-function cap. Reserved in the LEDGER like a normal
/// method (ordinal 0 on a fresh project) so its ordinal is stable
/// forever; a user function may not take this name.
pub const GET_FUNCTION: &str = "getFunction";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PyTy {
    Str,
    Int,
    Float,
    Bool,
    Bytes,
    /// `-> callable`: the function returns a closure cap (a factory).
    /// Only meaningful as a RETURN type — the result struct becomes
    /// the OpaqueCap triple. As a param annotation it degrades to Text.
    Fn,
}

impl PyTy {
    pub fn from_annotation(ann: &str) -> PyTy {
        match ann.trim() {
            "int" => PyTy::Int,
            "float" => PyTy::Float,
            "bool" => PyTy::Bool,
            "bytes" => PyTy::Bytes,
            "callable" | "Callable" => PyTy::Fn,
            // str, unannotated, and anything exotic: Text.
            _ => PyTy::Str,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FnSig {
    pub name: String,
    /// (param name, mapped type) in declaration order.
    pub params: Vec<(String, PyTy)>,
    pub ret: PyTy,
    /// The function's docstring, if its body opens with one.
    pub doc: Option<String>,
    /// `async def` vs `def` — the serving call site awaits or not.
    pub is_async: bool,
}

/// Parse top-level `def` / `async def` declarations out of Python
/// source: column-0 definitions only (nested helpers stay private),
/// names starting with `_` skipped (the underscore is the "not an
/// entry point" convention). Best-effort by design — the executor is
/// the real authority on what runs; this feeds the schema.
pub fn enumerate_functions(src: &str) -> Vec<FnSig> {
    let mut out = Vec::new();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let (rest, is_async) = match line.strip_prefix("async def ") {
            Some(r) => (Some(r), true),
            None => (line.strip_prefix("def "), false),
        };
        let Some(rest) = rest else {
            i += 1;
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() || name.starts_with('_') {
            i += 1;
            continue;
        }
        // Accumulate the signature until parens balance and a ':' ends it.
        let mut sig = String::new();
        let mut depth = 0i32;
        let mut end_line = i;
        'sig: for (j, l) in lines.iter().enumerate().skip(i) {
            for c in l.chars() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    ':' if depth == 0 && !sig.is_empty() => {
                        end_line = j;
                        break 'sig;
                    }
                    _ => {}
                }
                if depth > 0 || c == '(' {
                    sig.push(c);
                }
            }
            sig.push(' ');
            end_line = j;
        }
        let params = parse_params(&sig);
        // Return annotation: text between the closing paren and the ':'.
        let ret = lines[i..=end_line]
            .join(" ")
            .rsplit_once("->")
            .map(|(_, r)| PyTy::from_annotation(r.trim_end_matches(':').trim()))
            .unwrap_or(PyTy::Str);
        let doc = parse_docstring(&lines, end_line + 1);
        out.push(FnSig { name, params, ret, doc, is_async });
        i = end_line + 1;
    }
    out
}

/// Split the accumulated `( ... )` signature body into params.
fn parse_params(sig: &str) -> Vec<(String, PyTy)> {
    let inner = sig.trim_start_matches('(');
    let inner = match inner.rfind(')') {
        Some(p) => &inner[..p],
        None => inner,
    };
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut parts = Vec::new();
    for c in inner.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    for p in parts {
        let p = p.trim();
        // *args / **kwargs / bare `*` and `/` markers aren't lowerable.
        if p.is_empty() || p.starts_with('*') || p == "/" {
            continue;
        }
        // name[: annotation][= default]
        let no_default = p.split('=').next().unwrap_or(p);
        let (name, ann) = match no_default.split_once(':') {
            Some((n, a)) => (n.trim(), a.trim()),
            None => (no_default.trim(), ""),
        };
        if name.is_empty() || !name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_') {
            continue;
        }
        params.push((name.to_string(), PyTy::from_annotation(ann)));
    }
    params
}

/// A docstring opening the body at `start`: a (possibly multi-line)
/// triple-quoted string as the first non-empty line.
fn parse_docstring(lines: &[&str], start: usize) -> Option<String> {
    let mut i = start;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    let first = lines.get(i)?.trim();
    let quote = ["\"\"\"", "'''"].iter().find(|q| first.starts_with(**q))?;
    let after = &first[3..];
    if let Some(end) = after.find(quote) {
        let doc = after[..end].trim();
        return (!doc.is_empty()).then(|| doc.to_string());
    }
    let mut doc = vec![after.trim_end().to_string()];
    for l in &lines[i + 1..] {
        if let Some(end) = l.find(quote) {
            let last = l[..end].trim_end();
            if !last.trim().is_empty() {
                doc.push(last.trim().to_string());
            }
            let joined = doc.join("\n").trim().to_string();
            return (!joined.is_empty()).then_some(joined);
        }
        doc.push(l.trim().to_string());
    }
    None
}

/// Stable 64-bit capnp id derived from strings (top bit set, as capnp
/// requires for declared ids).
fn derive_id(parts: &[&str]) -> u64 {
    // FNV-1a over the joined parts — no crypto needed, just stable
    // spread; collisions across a single project's methods are
    // effectively impossible at these counts.
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in p.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0x1f;
        h = h.wrapping_mul(0x100000001b3);
    }
    h | (1u64 << 63)
}

pub struct Synthesized {
    pub interface_id: u64,
    /// Serialized CodeGeneratorRequest: the interface + its
    /// param/result structs + one single-method interface per live
    /// function (the getFunction vend targets) + sourceInfo docs.
    /// What `SessionProvides::add_with_schema` ships.
    pub cgr: Vec<u8>,
    /// The updated ordinal ledger to persist (append-only).
    pub ordinals: BTreeMap<String, u16>,
    /// Live function name → its single-method interface id. The same
    /// CGR carries these nodes, so a consumer that loaded the project
    /// schema can already introspect a vended function cap.
    pub fn_ifaces: BTreeMap<String, u64>,
    /// Closure path ("outer.inner") → its single-method interface id
    /// (capability() sites, closures.rs). In the project CGR so the
    /// MEMBRANE can introspect closure caps crossing grain boundaries;
    /// the mint-time mini-CGR (synthesize_closure) carries the same
    /// ids for the consumer-side inline load.
    pub closure_ifaces: BTreeMap<String, u64>,
}

/// One method's field layout, shared by param and result structs.
struct Layout {
    data_words: u16,
    pointers: u16,
    /// (name, ty, slot offset) — offset units per capnp: pointer
    /// index for Text/Data, 64-bit word index for Int/Float, BIT for
    /// Bool.
    slots: Vec<(String, PyTy, u32)>,
}

fn layout(fields: &[(String, PyTy)]) -> Layout {
    let mut data_words: u16 = 0;
    let mut pointers: u16 = 0;
    let mut bools = 0u32;
    let mut slots = Vec::new();
    // Two passes so bools share one trailing word: scalars first.
    for (n, t) in fields {
        match t {
            // Fn only means "closure cap" as a RETURN type; in a
            // field position (a param annotated callable) it degrades
            // to Text like any exotic annotation.
            PyTy::Str | PyTy::Bytes | PyTy::Fn => {
                slots.push((n.clone(), *t, pointers as u32));
                pointers += 1;
            }
            PyTy::Int | PyTy::Float => {
                slots.push((n.clone(), *t, data_words as u32));
                data_words += 1;
            }
            PyTy::Bool => {}
        }
    }
    let bool_word = data_words;
    for (n, t) in fields {
        if matches!(t, PyTy::Bool) {
            slots.push((n.clone(), *t, bool_word as u32 * 64 + bools));
            bools += 1;
        }
    }
    if bools > 0 {
        data_words += 1;
    }
    // Slot order is irrelevant — build_struct walks `fields` in
    // declaration order and looks slots up by name.
    Layout { data_words, pointers, slots }
}

fn slot_for<'a>(l: &'a Layout, name: &str) -> &'a (String, PyTy, u32) {
    l.slots.iter().find(|(n, ..)| n == name).expect("slot")
}

/// Build one struct node (param or result) into `nb`.
fn build_struct(mut nb: node::Builder, id: u64, scope: u64, display: &str, fields: &[(String, PyTy)]) {
    nb.set_id(id);
    nb.set_display_name(display);
    nb.set_scope_id(scope);
    let l = layout(fields);
    let mut st = nb.init_struct();
    st.set_data_word_count(l.data_words);
    st.set_pointer_count(l.pointers);
    st.set_is_group(false);
    st.set_discriminant_count(0);
    let mut fl = st.init_fields(fields.len() as u32);
    for (i, (name, ty)) in fields.iter().enumerate() {
        let mut f = fl.reborrow().get(i as u32);
        f.set_name(name);
        f.set_code_order(i as u16);
        f.reborrow().init_ordinal().set_explicit(i as u16);
        let (_, _, off) = slot_for(&l, name);
        let mut slot = f.init_slot();
        slot.set_offset(*off);
        {
            let mut tb = slot.reborrow().init_type();
            match ty {
                PyTy::Str | PyTy::Fn => tb.set_text(()),
                PyTy::Bytes => tb.set_data(()),
                PyTy::Int => tb.set_int64(()),
                PyTy::Float => tb.set_float64(()),
                PyTy::Bool => tb.set_bool(()),
            }
        }
        let mut dv = slot.init_default_value();
        match ty {
            PyTy::Str | PyTy::Fn => dv.set_text(""),
            PyTy::Bytes => dv.set_data(b""),
            PyTy::Int => dv.set_int64(0),
            PyTy::Float => dv.set_float64(0.0),
            PyTy::Bool => dv.set_bool(false),
        }
    }
}

/// Synthesize the project's served interface. `key` is the stable
/// project key (the id-derivation root — pick once, keep forever);
/// `ledger` is the persisted name→ordinal map from prior deploys
/// (empty on first deploy); `fns` the enumerated functions; `closures`
/// the capability() sites (closures.rs) whose interfaces ride along.
pub fn synthesize(
    key: &str,
    ledger: &BTreeMap<String, u16>,
    fns: &[FnSig],
    closures: &[crate::closures::ClosureSite],
) -> capnp::Result<Synthesized> {
    if fns.iter().any(|f| f.name == GET_FUNCTION) {
        return Err(capnp::Error::failed(format!(
            "`{GET_FUNCTION}` is a reserved method name (the delegation vend) — \
             rename the function"
        )));
    }
    // Assign ordinals: existing names keep theirs; new names append in
    // declaration order. Names in the ledger but no longer defined
    // stay — placeholders keep later ordinals stable. The reserved
    // getFunction vend claims its slot first (ordinal 0 on a fresh
    // project; appended like any new method on a pre-reservation
    // ledger).
    let mut ordinals = ledger.clone();
    let mut next = ordinals.values().copied().max().map(|m| m + 1).unwrap_or(0);
    if !ordinals.contains_key(GET_FUNCTION) {
        ordinals.insert(GET_FUNCTION.to_string(), next);
        next += 1;
    }
    for f in fns {
        if !ordinals.contains_key(&f.name) {
            ordinals.insert(f.name.clone(), next);
            next += 1;
        }
    }
    let count = next as usize;
    // methods[ordinal] = Some(sig) | None (placeholder).
    let mut by_ordinal: Vec<Option<&FnSig>> = vec![None; count];
    for f in fns {
        by_ordinal[ordinals[&f.name] as usize] = Some(f);
    }
    let name_by_ordinal: Vec<String> = (0..count as u16)
        .map(|o| {
            ordinals
                .iter()
                .find(|(_, v)| **v == o)
                .map(|(k, _)| k.clone())
                .expect("dense ordinals")
        })
        .collect();

    let iface_id = derive_id(&[key, "interface"]);
    let file_id = derive_id(&[key, "file"]);
    let file_display = format!("capscript:{key}");
    let iface_display = format!("{file_display}:Main");
    // One single-method interface per LIVE function — what getFunction
    // vends. Ids derive from (key, name), so a function keeps its
    // interface id across redeploys; a deleted function's id simply
    // drops out of the CGR (outstanding caps answer the placeholder).
    let fn_ifaces: BTreeMap<String, u64> =
        fns.iter().map(|f| (f.name.clone(), derive_id(&[key, &f.name, "fn"]))).collect();
    let closure_ifaces: BTreeMap<String, u64> = closures
        .iter()
        .map(|s| (s.path.clone(), derive_id(&[key, &s.path, "closure"])))
        .collect();

    let mut msg = capnp::message::Builder::new_default();
    let mut cgr: code_generator_request::Builder = msg.init_root();
    // Nodes: file + interface + 2 structs per method + 1 interface per
    // live function + 3 (interface + 2 structs) per closure site.
    let n_nodes = 2 + 2 * count + fn_ifaces.len() + 3 * closures.len();
    {
        let mut nodes = cgr.reborrow().init_nodes(n_nodes as u32);
        // File node with the interface nested under it.
        {
            let mut fnode = nodes.reborrow().get(0);
            fnode.set_id(file_id);
            fnode.set_display_name(&file_display);
            fnode.set_file(());
            let mut nested = fnode.init_nested_nodes(1);
            let mut nn = nested.reborrow().get(0);
            nn.set_name("Main");
            nn.set_id(iface_id);
        }
        // Interface node.
        {
            let mut inode = nodes.reborrow().get(1);
            inode.set_id(iface_id);
            inode.set_display_name(&iface_display);
            inode.set_scope_id(file_id);
            let iface = inode.init_interface();
            let mut methods = iface.init_methods(count as u32);
            for (o, name) in name_by_ordinal.iter().enumerate() {
                let mut m = methods.reborrow().get(o as u32);
                m.set_name(name);
                m.set_code_order(o as u16);
                m.set_param_struct_type(derive_id(&[key, name, "params"]));
                m.set_result_struct_type(derive_id(&[key, name, "results"]));
            }
        }
        // Param/result structs.
        for (o, name) in name_by_ordinal.iter().enumerate() {
            if name == GET_FUNCTION {
                // The vend's structs carry types beyond the PyTy
                // palette (a cap + the OpaqueCap triple): hand-built.
                build_struct(
                    nodes.reborrow().get((2 + 2 * o) as u32),
                    derive_id(&[key, name, "params"]),
                    iface_id,
                    &format!("{iface_display}.{name}$params"),
                    &[("name".to_string(), PyTy::Str)],
                );
                build_get_function_results(
                    nodes.reborrow().get((2 + 2 * o + 1) as u32),
                    derive_id(&[key, name, "results"]),
                    iface_id,
                    &format!("{iface_display}.{name}$results"),
                    // getFunction is dynamic by name: the vended
                    // interface varies per call, so the field stays a
                    // bare Capability.
                    None,
                );
                continue;
            }
            let (params, ret): (Vec<(String, PyTy)>, Vec<(String, PyTy)>) = match by_ordinal[o] {
                Some(f) => (
                    f.params.clone(),
                    vec![("result".to_string(), f.ret)],
                ),
                // Placeholder for a deleted function: empty structs.
                None => (Vec::new(), Vec::new()),
            };
            build_struct(
                nodes.reborrow().get((2 + 2 * o) as u32),
                derive_id(&[key, name, "params"]),
                iface_id,
                &format!("{iface_display}.{name}$params"),
                &params,
            );
            // A factory (`-> callable`) answers the OpaqueCap triple —
            // the vended closure cap rides the result like getFunction's.
            // With exactly one capability() site, the `fn` field is
            // TYPED as that closure's interface: the membrane then
            // attributes the crossing cap by its own (announced) name
            // instead of falling back to the project's.
            if matches!(by_ordinal[o], Some(f) if f.ret == PyTy::Fn) {
                let sites: Vec<&crate::closures::ClosureSite> =
                    closures.iter().filter(|s| &s.outer == name).collect();
                let typed = match sites.as_slice() {
                    [one] => Some(closure_ifaces[&one.path]),
                    _ => None,
                };
                build_get_function_results(
                    nodes.reborrow().get((2 + 2 * o + 1) as u32),
                    derive_id(&[key, name, "results"]),
                    iface_id,
                    &format!("{iface_display}.{name}$results"),
                    typed,
                );
            } else {
                build_struct(
                    nodes.reborrow().get((2 + 2 * o + 1) as u32),
                    derive_id(&[key, name, "results"]),
                    iface_id,
                    &format!("{iface_display}.{name}$results"),
                    &ret,
                );
            }
        }
        // Single-method interfaces, one per live function: the honest
        // "you may call exactly this" schema a vended function cap
        // serves. The method reuses the project method's param/result
        // struct ids — one layout, two views.
        for (i, (name, fid)) in fn_ifaces.iter().enumerate() {
            let mut inode = nodes.reborrow().get((2 + 2 * count + i) as u32);
            inode.set_id(*fid);
            inode.set_display_name(&format!("{file_display}:Fn.{name}"));
            inode.set_scope_id(file_id);
            let iface = inode.init_interface();
            let mut methods = iface.init_methods(1);
            let mut m = methods.reborrow().get(0);
            m.set_name(name);
            m.set_code_order(0);
            m.set_param_struct_type(derive_id(&[key, name, "params"]));
            m.set_result_struct_type(derive_id(&[key, name, "results"]));
        }
        // Closure interfaces (capability() sites): same single-method
        // shape, ids derived from the site path.
        for (i, site) in closures.iter().enumerate() {
            build_closure_nodes(
                &mut nodes,
                (2 + 2 * count + fn_ifaces.len() + 3 * i) as u32,
                key,
                file_id,
                &file_display,
                site,
            );
        }
    }
    // sourceInfo: docstrings as method member docs (the same channel
    // schema-docs injects for .capnp sources — one consumer surface).
    // The project interface gets one entry; each function/closure
    // interface repeats its docstring on its single method.
    {
        let mut si =
            cgr.init_source_info((1 + fn_ifaces.len() + closures.len()) as u32);
        {
            let mut e = si.reborrow().get(0);
            e.set_id(iface_id);
            let mut members = e.init_members(count as u32);
            for (o, name) in name_by_ordinal.iter().enumerate() {
                if name == GET_FUNCTION {
                    members.reborrow().get(o as u32).set_doc_comment(
                        "Vend a live cap for the single deployed function `name` — \
                         delegation without sharing the whole project. `found` is \
                         false when no live function carries that name; \
                         `interfaceId` + `schema` package the cap for lowering.",
                    );
                } else if let Some(doc) = by_ordinal[o].and_then(|f| f.doc.as_deref()) {
                    members.reborrow().get(o as u32).set_doc_comment(doc);
                }
            }
        }
        for (i, (name, fid)) in fn_ifaces.iter().enumerate() {
            let mut e = si.reborrow().get(1 + i as u32);
            e.set_id(*fid);
            if let Some(doc) =
                fns.iter().find(|f| &f.name == name).and_then(|f| f.doc.as_deref())
            {
                e.init_members(1).get(0).set_doc_comment(doc);
            }
        }
        for (i, site) in closures.iter().enumerate() {
            let mut e = si.reborrow().get((1 + fn_ifaces.len() + i) as u32);
            e.set_id(closure_ifaces[&site.path]);
            if let Some(doc) = site.sig.doc.as_deref() {
                e.init_members(1).get(0).set_doc_comment(doc);
            }
        }
    }

    let mut bytes = Vec::new();
    serialize::write_message(&mut bytes, &msg)?;
    Ok(Synthesized { interface_id: iface_id, cgr: bytes, ordinals, fn_ifaces, closure_ifaces })
}

/// Fill 3 consecutive nodes (interface + param struct + result struct)
/// for one closure site. Ids derive from (key, path): stable across
/// deploys and identical between the project CGR and the mint-time
/// mini-CGR.
fn build_closure_nodes(
    nodes: &mut capnp::struct_list::Builder<'_, node::Owned>,
    at: u32,
    key: &str,
    file_id: u64,
    file_display: &str,
    site: &crate::closures::ClosureSite,
) {
    let iface_id = derive_id(&[key, &site.path, "closure"]);
    let params_id = derive_id(&[key, &site.path, "cparams"]);
    let results_id = derive_id(&[key, &site.path, "cresults"]);
    {
        let mut inode = nodes.reborrow().get(at);
        inode.set_id(iface_id);
        inode.set_display_name(&format!("{file_display}:Closure.{}", site.path));
        inode.set_scope_id(file_id);
        let iface = inode.init_interface();
        let mut methods = iface.init_methods(1);
        let mut m = methods.reborrow().get(0);
        m.set_name(&site.sig.name);
        m.set_code_order(0);
        m.set_param_struct_type(params_id);
        m.set_result_struct_type(results_id);
    }
    build_struct(
        nodes.reborrow().get(at + 1),
        params_id,
        iface_id,
        &format!("{file_display}:Closure.{}$params", site.path),
        &site.sig.params,
    );
    build_struct(
        nodes.reborrow().get(at + 2),
        results_id,
        iface_id,
        &format!("{file_display}:Closure.{}$results", site.path),
        &[("result".to_string(), site.sig.ret)],
    );
}

/// The mint-time mini-CGR for one closure cap: file node + the same 3
/// nodes the project CGR carries for this site (identical ids). This
/// is what rides the OpaqueCap triple's `schema` field, so a consumer
/// can introspect the closure even when its project schema predates
/// the site (a head run) or never reached it.
pub fn synthesize_closure(
    key: &str,
    site: &crate::closures::ClosureSite,
) -> capnp::Result<(u64, Vec<u8>)> {
    let iface_id = derive_id(&[key, &site.path, "closure"]);
    let file_id = derive_id(&[key, &site.path, "closure-file"]);
    let file_display = format!("capscript:{key}");
    let mut msg = capnp::message::Builder::new_default();
    let mut cgr: code_generator_request::Builder = msg.init_root();
    {
        let mut nodes = cgr.reborrow().init_nodes(4);
        {
            let mut fnode = nodes.reborrow().get(0);
            fnode.set_id(file_id);
            fnode.set_display_name(&file_display);
            fnode.set_file(());
            let mut nested = fnode.init_nested_nodes(1);
            let mut nn = nested.reborrow().get(0);
            nn.set_name(&site.sig.name);
            nn.set_id(iface_id);
        }
        build_closure_nodes(&mut nodes, 1, key, file_id, &file_display, site);
    }
    {
        let mut si = cgr.init_source_info(1);
        let mut e = si.reborrow().get(0);
        e.set_id(iface_id);
        if let Some(doc) = site.sig.doc.as_deref() {
            e.init_members(1).get(0).set_doc_comment(doc);
        }
    }
    let mut bytes = Vec::new();
    serialize::write_message(&mut bytes, &msg)?;
    Ok((iface_id, bytes))
}

/// The getFunction/factory result struct: the OpaqueCap triple plus
/// `found` — the same shape `Self.get` returns, which the Monty
/// driver recognizes and reifies into a callable object. Layout,
/// hand-computed like build_struct's: pointers `fn`@0, `schema`@1;
/// data `interfaceId` word 0, `found` bit 64 (word 1). `fn_iface`
/// types the `fn` field as a specific interface when the vended shape
/// is statically known (a single-site factory); None = bare
/// Capability (getFunction, multi-site factories).
fn build_get_function_results(
    mut nb: node::Builder,
    id: u64,
    scope: u64,
    display: &str,
    fn_iface: Option<u64>,
) {
    nb.set_id(id);
    nb.set_display_name(display);
    nb.set_scope_id(scope);
    let mut st = nb.init_struct();
    st.set_data_word_count(2);
    st.set_pointer_count(2);
    st.set_is_group(false);
    st.set_discriminant_count(0);
    let mut fl = st.init_fields(4);
    // fn: a typed interface when statically known, else a bare
    // Capability (anyPointer/unconstrained/capability on the wire).
    {
        let mut f = fl.reborrow().get(0);
        f.set_name("fn");
        f.set_code_order(0);
        f.reborrow().init_ordinal().set_explicit(0);
        let mut slot = f.init_slot();
        slot.set_offset(0);
        {
            let tb = slot.reborrow().init_type();
            match fn_iface {
                Some(fid) => {
                    let mut ib = tb.init_interface();
                    ib.set_type_id(fid);
                }
                None => tb.init_any_pointer().init_unconstrained().set_capability(()),
            }
        }
        slot.init_default_value().init_any_pointer();
    }
    {
        let mut f = fl.reborrow().get(1);
        f.set_name("interfaceId");
        f.set_code_order(1);
        f.reborrow().init_ordinal().set_explicit(1);
        let mut slot = f.init_slot();
        slot.set_offset(0);
        slot.reborrow().init_type().set_uint64(());
        slot.init_default_value().set_uint64(0);
    }
    {
        let mut f = fl.reborrow().get(2);
        f.set_name("schema");
        f.set_code_order(2);
        f.reborrow().init_ordinal().set_explicit(2);
        let mut slot = f.init_slot();
        slot.set_offset(1);
        slot.reborrow().init_type().set_data(());
        slot.init_default_value().set_data(b"");
    }
    {
        let mut f = fl.reborrow().get(3);
        f.set_name("found");
        f.set_code_order(3);
        f.reborrow().init_ordinal().set_explicit(3);
        let mut slot = f.init_slot();
        slot.set_offset(64);
        slot.reborrow().init_type().set_bool(());
        slot.init_default_value().set_bool(false);
    }
}

/// Deploy-time evolution lint: warnings for changes that break
/// existing consumers of the synthesized interface. Advisory — the
/// deploy proceeds; the UI shows them.
pub fn evolution_lint(
    ledger: &BTreeMap<String, u16>,
    old_fns: &[FnSig],
    new_fns: &[FnSig],
) -> Vec<String> {
    let mut out = Vec::new();
    for f in old_fns {
        let Some(nf) = new_fns.iter().find(|n| n.name == f.name) else {
            if ledger.contains_key(&f.name) {
                out.push(format!(
                    "`{}` was deployed and is now gone — its slot stays as an \
                     'unimplemented' placeholder; consumers calling it will error",
                    f.name
                ));
            }
            continue;
        };
        for (i, (pn, pt)) in f.params.iter().enumerate() {
            match nf.params.get(i) {
                Some((nn, nt)) if nn == pn => {
                    if nt != pt {
                        out.push(format!(
                            "`{}`: param `{pn}` changed type — existing callers' \
                             values may coerce differently",
                            f.name
                        ));
                    }
                }
                _ => out.push(format!(
                    "`{}`: param `{pn}` moved or was removed — existing callers \
                     break (params are append-only, order preserved)",
                    f.name
                )),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_runtime::introspect::{self, SchemaCache, Value};

    const SRC: &str = r#"
def greet(name: str, count: int, loud: bool) -> str:
    """Say hello `count` times."""
    return "hi " * count

async def fetch_all(url, max_bytes: int = 1024):
    """Fetch a URL.

    Longer detail paragraph here.
    """
    return url

def _private_helper(x):
    return x

def no_doc(data: bytes, ratio: float):
    return None
"#;

    #[test]
    fn enumerates_top_level_functions() {
        let fns = enumerate_functions(SRC);
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["greet", "fetch_all", "no_doc"], "underscore skipped");
        let greet = &fns[0];
        assert_eq!(
            greet.params,
            vec![
                ("name".to_string(), PyTy::Str),
                ("count".to_string(), PyTy::Int),
                ("loud".to_string(), PyTy::Bool)
            ]
        );
        assert_eq!(greet.ret, PyTy::Str);
        assert_eq!(greet.doc.as_deref(), Some("Say hello `count` times."));
        let fetch = &fns[1];
        assert_eq!(
            fetch.params,
            vec![("url".to_string(), PyTy::Str), ("max_bytes".to_string(), PyTy::Int)]
        );
        assert!(fetch.doc.as_deref().unwrap().starts_with("Fetch a URL."));
        assert_eq!(fns[2].params[0].1, PyTy::Bytes);
        assert_eq!(fns[2].params[1].1, PyTy::Float);
    }

    #[test]
    fn synthesized_schema_loads_lowls_and_marshals() {
        let fns = enumerate_functions(SRC);
        let s = synthesize("proj-1", &BTreeMap::new(), &fns, &[]).unwrap();

        // Loads into the standard cache; methods come back with docs.
        // The reserved getFunction vend claims ordinal 0.
        let cache = SchemaCache::new();
        cache.load(&s.cgr).unwrap();
        let iface = cache.interface(s.interface_id).unwrap();
        assert_eq!(iface.methods.len(), 4);
        assert_eq!(iface.methods[0].name, GET_FUNCTION);
        assert!(iface.method(GET_FUNCTION).unwrap().doc.as_deref().unwrap().contains("delegation"));
        let greet = iface.method("greet").expect("greet");
        assert_eq!(greet.doc.as_deref(), Some("Say hello `count` times."));

        // Each live function got its single-method interface in the
        // SAME CGR, method docs riding along.
        assert_eq!(s.fn_ifaces.len(), 3);
        let fn_iface = cache.interface(s.fn_ifaces["greet"]).unwrap();
        assert_eq!(fn_iface.methods.len(), 1);
        assert_eq!(fn_iface.methods[0].name, "greet");
        assert_eq!(fn_iface.methods[0].doc.as_deref(), Some("Say hello `count` times."));
        assert_eq!(
            fn_iface.methods[0].param_type_id,
            greet.param_type_id,
            "one layout, two views"
        );

        // Lowers to a tool def through the shared path.
        let param_schema = cache.struct_schema(greet.param_type_id).unwrap();
        let json = darude_runtime::tool_schema::lower_struct(param_schema, Some(&cache)).unwrap();
        assert_eq!(json["properties"]["name"]["type"], "string");
        assert_eq!(json["properties"]["count"]["type"], "integer");
        assert_eq!(json["properties"]["loud"]["type"], "boolean");

        // The critical bit: values marshal INTO the synthesized layout
        // and read back out identical (proves offsets/word counts).
        let v = Value::struct_of([
            ("name".to_string(), Value::Text("world".into())),
            ("count".to_string(), Value::Int(7)),
            ("loud".to_string(), Value::Bool(true)),
        ]);
        let mut msg = capnp::message::Builder::new_default();
        let mut b = msg
            .init_root::<capnp::any_pointer::Builder>()
            .init_dynamic(param_schema)
            .unwrap();
        introspect::value_to_struct(&mut b, &v).unwrap();
        let r = msg
            .get_root_as_reader::<capnp::any_pointer::Reader>()
            .unwrap()
            .get_dynamic(param_schema)
            .unwrap();
        let back = introspect::struct_to_value(r).unwrap();
        assert_eq!(back.get("name").and_then(|x| x.as_str()), Some("world"));
        assert_eq!(back.get("count"), Some(&Value::Int(7)));
        assert_eq!(back.get("loud"), Some(&Value::Bool(true)));
    }

    #[test]
    fn ordinals_are_append_only_and_placeholders_hold_slots() {
        let v1 = enumerate_functions("def a():\n    return 1\n\ndef b():\n    return 2\n");
        let s1 = synthesize("p", &BTreeMap::new(), &v1, &[]).unwrap();
        assert_eq!(s1.ordinals[GET_FUNCTION], 0, "the vend reserves ordinal 0");
        assert_eq!(s1.ordinals["a"], 1);
        assert_eq!(s1.ordinals["b"], 2);
        // v2 deletes `a`, adds `c`: b keeps ordinal 2, a's slot survives
        // as a placeholder, c appends at 3.
        let v2 = enumerate_functions("def b():\n    return 2\n\ndef c():\n    return 3\n");
        let s2 = synthesize("p", &s1.ordinals, &v2, &[]).unwrap();
        assert_eq!(s2.ordinals["b"], 2);
        assert_eq!(s2.ordinals["c"], 3);
        assert_eq!(s2.interface_id, s1.interface_id, "id stable across deploys");
        let cache = SchemaCache::new();
        cache.load(&s2.cgr).unwrap();
        let iface = cache.interface(s2.interface_id).unwrap();
        assert_eq!(iface.methods.len(), 4);
        assert_eq!(iface.methods[0].name, GET_FUNCTION);
        assert_eq!(iface.methods[1].name, "a", "placeholder holds its ordinal");
        assert_eq!(iface.methods[2].name, "b");
        assert_eq!(iface.methods[3].name, "c");
        // Deleted `a` vends no function interface; live b/c do.
        assert!(!s2.fn_ifaces.contains_key("a"));
        assert!(s2.fn_ifaces.contains_key("b") && s2.fn_ifaces.contains_key("c"));
        // Evolution lint calls out the deletion.
        let warnings = evolution_lint(&s1.ordinals, &v1, &v2);
        assert!(warnings.iter().any(|w| w.contains("`a`")), "{warnings:?}");
    }

    #[test]
    fn get_function_is_a_reserved_name() {
        let fns = enumerate_functions("def getFunction(name: str):\n    return name\n");
        let err = match synthesize("p", &BTreeMap::new(), &fns, &[]) {
            Err(e) => e,
            Ok(_) => panic!("reserved name must be rejected"),
        };
        assert!(err.to_string().contains("reserved"), "{err}");
    }
}
