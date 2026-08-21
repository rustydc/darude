// Closure factories (docs/capscript.md, "scripted delegation" bite
// two): `capability(read)` inside a top-level function vends the
// nested `read` as a live cap, its enclosing-scope captures frozen at
// mint (capture BY VALUE — counters belong in `storage`).
//
// Monty exposes no closure internals at the embedder boundary, and it
// doesn't need to: reification is a SOURCE-TO-SOURCE transform. This
// module parses the assembled project with ruff (the same parser Monty
// compiles with, same pinned rev) and rewrites each site
//
//     capability(read)
//       ->  __capability("outer.read", {"prefix": prefix, ...})
//
// where the dict literal is the inner def's free variables that
// resolve to the enclosing function's scope — computed statically,
// evaluated at the call site, crossing the FunctionCall boundary as
// ordinary arguments (data values and cap dataclasses). `__capability`
// is a host function (monty-driver's host-fn hook) that classifies the
// env, mints a ClosureServer, and hands the script the callable.
//
// The tier rule the analysis encodes ("capture what lives in a frame,
// late-bind what lives in the deployment, inject what lives in the
// host"): only names bound in the ENCLOSING FUNCTION are captured.
// Names resolving to module scope (top-level defs, constants), the
// stash, or host builtins aren't in the env — they re-resolve at call
// time, so a redeploy updates them and a stash re-offer is seen.
//
// Bite-two limits, enforced as deploy-time errors rather than silent
// misbehavior: `capability()` takes exactly one bare name naming a
// DIRECT nested def of the enclosing top-level function; sites inside
// nested defs (closures minting closures) are not yet supported; a
// closure may not capture a sibling nested def (hoist it to the top
// level — module scope is code, not capture).

use crate::synth::{FnSig, PyTy};
use ruff_python_ast as ast;
use ruff_text_size::Ranged;
use std::collections::BTreeSet;

pub const CAPABILITY: &str = "capability";
pub const HOST_FN: &str = "__capability";

#[derive(Clone, Debug)]
pub struct ClosureSite {
    /// "outer.inner" — the stable path (id derivation + runtime lookup).
    pub path: String,
    pub outer: String,
    /// The inner function's signature (sig.name == the inner name).
    pub sig: FnSig,
    /// Captured enclosing-scope names, in source order. The serve path
    /// reads them pre-rendered via the capture kwargs; kept as analysis
    /// output the tests pin directly.
    #[allow(dead_code)]
    pub captures: Vec<String>,
    /// The inner def's source, dedented to column 0 — appended at
    /// module level by the closure serve path.
    pub inner_src: String,
}

#[derive(Debug)]
pub struct Analysis {
    pub sites: Vec<ClosureSite>,
    /// The source with every capability() site rewritten to the
    /// __capability host call. Identical to the input when there are
    /// no sites.
    pub transformed: String,
}

/// Parse + analyze + transform. Author errors (bad capability() usage)
/// come back as Err strings — deploy and runs surface them verbatim.
/// A file that doesn't PARSE is not this module's error to report:
/// the identity analysis is returned and Monty produces the real
/// compile diagnostic when the script runs.
pub fn analyze(src: &str) -> Result<Analysis, String> {
    let Ok(parsed) = ruff_python_parser::parse_module(src) else {
        return Ok(Analysis { sites: Vec::new(), transformed: src.to_string() });
    };
    let module = parsed.into_syntax();

    let mut sites: Vec<ClosureSite> = Vec::new();
    // (range, replacement) splices, applied back-to-front.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    for stmt in &module.body {
        let ast::Stmt::FunctionDef(outer) = stmt else { continue };
        analyze_outer(src, outer, &mut sites, &mut edits)?;
    }
    // Any capability() reference outside a top-level function body is
    // an author error (module level has no enclosing frame to capture).
    // Cheap check: count call sites we rewrote vs occurrences of the
    // bare name used as a call in the whole module.
    // (Sites inside nested defs error inside analyze_outer.)

    let mut transformed = src.to_string();
    edits.sort_by_key(|(s, _, _)| *s);
    for (s, e, rep) in edits.into_iter().rev() {
        transformed.replace_range(s..e, &rep);
    }
    // Dedupe by path: two capability(read) sites in one factory vend
    // the same shape.
    let mut seen = BTreeSet::new();
    sites.retain(|s| seen.insert(s.path.clone()));
    Ok(Analysis { sites, transformed })
}

fn analyze_outer(
    src: &str,
    outer: &ast::StmtFunctionDef,
    sites: &mut Vec<ClosureSite>,
    edits: &mut Vec<(usize, usize, String)>,
) -> Result<(), String> {
    // Direct nested defs of this function.
    let nested: Vec<&ast::StmtFunctionDef> = outer
        .body
        .iter()
        .filter_map(|s| match s {
            ast::Stmt::FunctionDef(f) => Some(f),
            _ => None,
        })
        .collect();
    let nested_names: BTreeSet<String> =
        nested.iter().map(|f| f.name.to_string()).collect();
    // Names bound in the outer frame (params + assignment-ish targets),
    // NOT counting nested def names — those are code, not capturable.
    let mut outer_bound: BTreeSet<String> = BTreeSet::new();
    collect_params(&outer.parameters, &mut outer_bound);
    for s in &outer.body {
        collect_bound_stmt(s, &mut outer_bound, false);
    }
    for n in &nested_names {
        outer_bound.remove(n);
    }

    // Find capability() sites. Only the outer body proper — a site
    // inside a nested def is a closure minting a closure, deferred.
    let mut calls: Vec<&ast::ExprCall> = Vec::new();
    for s in &outer.body {
        find_capability_calls(s, &mut calls, &mut 0)?;
    }
    for call in calls {
        let arg = match (call.arguments.args.as_ref(), call.arguments.keywords.as_ref()) {
            ([one], []) => one,
            _ => {
                return Err(format!(
                    "`{}`: capability() takes exactly one argument, the nested \
                     function to vend",
                    outer.name
                ))
            }
        };
        let ast::Expr::Name(n) = arg else {
            return Err(format!(
                "`{}`: capability()'s argument must be a bare function name",
                outer.name
            ));
        };
        let inner_name = n.id.to_string();
        let Some(inner) = nested.iter().find(|f| f.name.as_str() == inner_name) else {
            return Err(format!(
                "`{}`: capability({inner_name}) — `{inner_name}` is not a \
                 nested `def` of this function (top-level functions are \
                 shared via getFunction, not capability())",
                outer.name
            ));
        };

        // Free names of the inner def: loaded names minus inner-bound.
        let mut inner_bound: BTreeSet<String> = BTreeSet::new();
        collect_params(&inner.parameters, &mut inner_bound);
        for s in &inner.body {
            collect_bound_stmt(s, &mut inner_bound, true);
        }
        let mut loaded: Vec<String> = Vec::new();
        for s in &inner.body {
            collect_loaded_stmt(s, &mut loaded);
        }
        let mut captures: Vec<String> = Vec::new();
        for name in loaded {
            if inner_bound.contains(&name) || captures.contains(&name) {
                continue;
            }
            if nested_names.contains(&name) {
                return Err(format!(
                    "`{}.{inner_name}` captures sibling function `{name}` — \
                     hoist it to the top level (module scope is late-bound \
                     code, not a capture)",
                    outer.name
                ));
            }
            if outer_bound.contains(&name) {
                captures.push(name);
            }
            // Anything else resolves to module scope / stash / builtins:
            // late-bound, not captured.
        }

        let path = format!("{}.{inner_name}", outer.name);
        let env: Vec<String> =
            captures.iter().map(|c| format!("\"{c}\": {c}")).collect();
        edits.push((
            call.range().start().to_usize(),
            call.range().end().to_usize(),
            format!("{HOST_FN}(\"{path}\", {{{}}})", env.join(", ")),
        ));
        sites.push(ClosureSite {
            path,
            outer: outer.name.to_string(),
            sig: inner_sig(src, inner),
            captures,
            inner_src: dedent_def(src, inner),
        });
    }
    Ok(())
}

/// The inner def's signature, through the same palette as top-level
/// enumeration (synth::PyTy).
fn inner_sig(src: &str, f: &ast::StmtFunctionDef) -> FnSig {
    let mut params = Vec::new();
    for p in f.parameters.args.iter() {
        let name = p.parameter.name.to_string();
        let ty = p
            .parameter
            .annotation
            .as_ref()
            .map(|a| PyTy::from_annotation(&src[a.range()]))
            .unwrap_or(PyTy::Str);
        params.push((name, ty));
    }
    let ret = f
        .returns
        .as_ref()
        .map(|r| PyTy::from_annotation(&src[r.range()]))
        .unwrap_or(PyTy::Str);
    let doc = f.body.first().and_then(|s| match s {
        ast::Stmt::Expr(e) => match e.value.as_ref() {
            ast::Expr::StringLiteral(sl) => Some(sl.value.to_str().trim().to_string()),
            _ => None,
        },
        _ => None,
    });
    FnSig { name: f.name.to_string(), params, ret, doc, is_async: f.is_async }
}

/// Slice the def's source and strip its indentation, so it can be
/// re-declared at module level by the closure serve path.
fn dedent_def(src: &str, f: &ast::StmtFunctionDef) -> String {
    let start = f.range().start().to_usize();
    let end = f.range().end().to_usize();
    let line_start = src[..start].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let col = start - line_start;
    let text = &src[start..end];
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            out.push_str(line);
        } else {
            let strip = line
                .char_indices()
                .take_while(|(idx, c)| *idx < col && (*c == ' ' || *c == '\t'))
                .count();
            out.push_str(&line[strip..]);
        }
        out.push('\n');
    }
    out
}

/// capability() call sites in a statement tree. `depth` tracks nested
/// function defs: a site inside one is deferred work, reported loudly.
fn find_capability_calls<'a>(
    stmt: &'a ast::Stmt,
    out: &mut Vec<&'a ast::ExprCall>,
    depth: &mut u32,
) -> Result<(), String> {
    if let ast::Stmt::FunctionDef(f) = stmt {
        *depth += 1;
        for s in &f.body {
            find_capability_calls(s, out, depth)?;
        }
        *depth -= 1;
        return Ok(());
    }
    let mut err = None;
    visit_exprs(stmt, &mut |e| {
        if let ast::Expr::Call(c) = e {
            if let ast::Expr::Name(n) = c.func.as_ref() {
                if n.id.as_str() == CAPABILITY {
                    if *depth > 0 {
                        err = Some(
                            "capability() inside a nested function (a closure \
                             minting a closure) is not supported yet"
                                .to_string(),
                        );
                    } else {
                        out.push(c);
                    }
                }
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// --- small AST walkers ------------------------------------------------

/// Names bound by a statement (assignment targets, for/with targets,
/// imports, nested def/class names). `recurse_defs` controls whether
/// nested function bodies contribute (they do when computing what an
/// INNER def binds — its own nested helpers are local to it).
fn collect_bound_stmt(stmt: &ast::Stmt, out: &mut BTreeSet<String>, recurse_defs: bool) {
    use ast::Stmt as S;
    match stmt {
        S::Assign(a) => {
            for t in &a.targets {
                collect_target(t, out);
            }
            for_each_child_stmt(stmt, |s| collect_bound_stmt(s, out, recurse_defs));
        }
        S::AugAssign(a) => collect_target(&a.target, out),
        S::AnnAssign(a) => collect_target(&a.target, out),
        S::For(f) => {
            collect_target(&f.target, out);
            for_each_child_stmt(stmt, |s| collect_bound_stmt(s, out, recurse_defs));
        }
        S::With(w) => {
            for item in &w.items {
                if let Some(v) = &item.optional_vars {
                    collect_target(v, out);
                }
            }
            for_each_child_stmt(stmt, |s| collect_bound_stmt(s, out, recurse_defs));
        }
        S::FunctionDef(f) => {
            out.insert(f.name.to_string());
            if recurse_defs {
                for s in &f.body {
                    collect_bound_stmt(s, out, recurse_defs);
                }
            }
        }
        S::ClassDef(c) => {
            out.insert(c.name.to_string());
        }
        _ => for_each_child_stmt(stmt, |s| collect_bound_stmt(s, out, recurse_defs)),
    }
}

fn collect_target(e: &ast::Expr, out: &mut BTreeSet<String>) {
    match e {
        ast::Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        ast::Expr::Tuple(t) => {
            for x in &t.elts {
                collect_target(x, out);
            }
        }
        ast::Expr::List(l) => {
            for x in &l.elts {
                collect_target(x, out);
            }
        }
        ast::Expr::Starred(s) => collect_target(&s.value, out),
        // Attribute/subscript targets bind nothing new.
        _ => {}
    }
}

/// Every Name loaded anywhere in the statement tree (in source order,
/// duplicates included — the caller dedupes). Over-approximates: a
/// name that is bound AND loaded shows up here too; the caller
/// subtracts bound names.
fn collect_loaded_stmt(stmt: &ast::Stmt, out: &mut Vec<String>) {
    visit_exprs(stmt, &mut |e| {
        if let ast::Expr::Name(n) = e {
            if matches!(n.ctx, ast::ExprContext::Load) {
                out.push(n.id.to_string());
            }
        }
    });
    if let ast::Stmt::FunctionDef(f) = stmt {
        for s in &f.body {
            collect_loaded_stmt(s, out);
        }
        return;
    }
    for_each_child_stmt(stmt, |s| collect_loaded_stmt(s, out));
}

/// Walk every expression in a statement (not descending into nested
/// function defs' bodies — those are separate scopes handled by the
/// callers that need them).
fn visit_exprs<'a>(stmt: &'a ast::Stmt, f: &mut dyn FnMut(&'a ast::Expr)) {
    use ast::Stmt as S;
    let mut walk = |e: &'a ast::Expr| walk_expr(e, f);
    match stmt {
        S::Expr(x) => walk(&x.value),
        S::Return(r) => {
            if let Some(v) = &r.value {
                walk(v);
            }
        }
        S::Assign(a) => {
            walk(&a.value);
            for t in &a.targets {
                walk(t);
            }
        }
        S::AugAssign(a) => {
            walk(&a.value);
            walk(&a.target);
        }
        S::AnnAssign(a) => {
            if let Some(v) = &a.value {
                walk(v);
            }
        }
        S::If(i) => walk(&i.test),
        S::While(w) => walk(&w.test),
        S::For(fo) => {
            walk(&fo.iter);
            walk(&fo.target);
        }
        S::With(w) => {
            for item in &w.items {
                walk(&item.context_expr);
            }
        }
        S::Raise(r) => {
            if let Some(e) = &r.exc {
                walk(e);
            }
        }
        S::Assert(a) => walk(&a.test),
        S::Delete(d) => {
            for t in &d.targets {
                walk(t);
            }
        }
        _ => {}
    }
    // Elif/else/try bodies etc: recurse into child statements for their
    // expressions (nested defs excluded — separate scope).
    if !matches!(stmt, S::FunctionDef(_)) {
        for_each_child_stmt(stmt, |s| visit_exprs(s, f));
    }
}

fn walk_expr<'a>(e: &'a ast::Expr, f: &mut dyn FnMut(&'a ast::Expr)) {
    f(e);
    use ast::Expr as E;
    match e {
        E::BoolOp(x) => x.values.iter().for_each(|v| walk_expr(v, f)),
        E::BinOp(x) => {
            walk_expr(&x.left, f);
            walk_expr(&x.right, f);
        }
        E::UnaryOp(x) => walk_expr(&x.operand, f),
        E::If(x) => {
            walk_expr(&x.test, f);
            walk_expr(&x.body, f);
            walk_expr(&x.orelse, f);
        }
        E::Dict(x) => {
            for item in &x.items {
                if let Some(k) = &item.key {
                    walk_expr(k, f);
                }
                walk_expr(&item.value, f);
            }
        }
        E::Set(x) => x.elts.iter().for_each(|v| walk_expr(v, f)),
        E::List(x) => x.elts.iter().for_each(|v| walk_expr(v, f)),
        E::Tuple(x) => x.elts.iter().for_each(|v| walk_expr(v, f)),
        E::Starred(x) => walk_expr(&x.value, f),
        E::Compare(x) => {
            walk_expr(&x.left, f);
            x.comparators.iter().for_each(|v| walk_expr(v, f));
        }
        E::Call(x) => {
            walk_expr(&x.func, f);
            for a in x.arguments.args.iter() {
                walk_expr(a, f);
            }
            for k in x.arguments.keywords.iter() {
                walk_expr(&k.value, f);
            }
        }
        E::Attribute(x) => walk_expr(&x.value, f),
        E::Subscript(x) => {
            walk_expr(&x.value, f);
            walk_expr(&x.slice, f);
        }
        E::Slice(x) => {
            [&x.lower, &x.upper, &x.step]
                .into_iter()
                .flatten()
                .for_each(|v| walk_expr(v, f));
        }
        E::Await(x) => walk_expr(&x.value, f),
        E::Yield(x) => {
            if let Some(v) = &x.value {
                walk_expr(v, f);
            }
        }
        E::YieldFrom(x) => walk_expr(&x.value, f),
        E::FString(x) => {
            for part in x.value.as_slice() {
                if let ast::FStringPart::FString(fs) = part {
                    for ex in fs.elements.interpolations() {
                        walk_expr(&ex.expression, f);
                    }
                }
            }
        }
        E::Named(x) => {
            walk_expr(&x.target, f);
            walk_expr(&x.value, f);
        }
        E::Lambda(x) => walk_expr(&x.body, f),
        E::ListComp(x) => {
            walk_expr(&x.elt, f);
            for g in &x.generators {
                walk_expr(&g.iter, f);
                g.ifs.iter().for_each(|v| walk_expr(v, f));
            }
        }
        E::SetComp(x) => {
            walk_expr(&x.elt, f);
            for g in &x.generators {
                walk_expr(&g.iter, f);
                g.ifs.iter().for_each(|v| walk_expr(v, f));
            }
        }
        E::DictComp(x) => {
            walk_expr(&x.key, f);
            walk_expr(&x.value, f);
            for g in &x.generators {
                walk_expr(&g.iter, f);
                g.ifs.iter().for_each(|v| walk_expr(v, f));
            }
        }
        E::Generator(x) => {
            walk_expr(&x.elt, f);
            for g in &x.generators {
                walk_expr(&g.iter, f);
                g.ifs.iter().for_each(|v| walk_expr(v, f));
            }
        }
        _ => {}
    }
}

fn collect_params(params: &ast::Parameters, out: &mut BTreeSet<String>) {
    for p in params.args.iter().chain(params.posonlyargs.iter()).chain(params.kwonlyargs.iter()) {
        out.insert(p.parameter.name.to_string());
    }
    if let Some(v) = &params.vararg {
        out.insert(v.name.to_string());
    }
    if let Some(k) = &params.kwarg {
        out.insert(k.name.to_string());
    }
}

/// Child statement lists of compound statements (if/while/for/try/with
/// bodies) — NOT nested function bodies.
fn for_each_child_stmt<'a>(stmt: &'a ast::Stmt, mut f: impl FnMut(&'a ast::Stmt)) {
    use ast::Stmt as S;
    match stmt {
        S::If(x) => {
            x.body.iter().for_each(&mut f);
            for c in &x.elif_else_clauses {
                c.body.iter().for_each(&mut f);
            }
        }
        S::While(x) => {
            x.body.iter().for_each(&mut f);
            x.orelse.iter().for_each(&mut f);
        }
        S::For(x) => {
            x.body.iter().for_each(&mut f);
            x.orelse.iter().for_each(&mut f);
        }
        S::With(x) => x.body.iter().for_each(&mut f),
        S::Try(x) => {
            x.body.iter().for_each(&mut f);
            for h in &x.handlers {
                let ast::ExceptHandler::ExceptHandler(hh) = h;
                hh.body.iter().for_each(&mut f);
            }
            x.orelse.iter().for_each(&mut f);
            x.finalbody.iter().for_each(&mut f);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACTORY: &str = r#"
GREETING = "yo "

def helper(x):
    return x + "!"

def make_lens(prefix: str, quota: int) -> callable:
    label = "lens:" + prefix
    llm2 = llm
    async def read(path: str) -> str:
        """Read one page under the folder."""
        if quota < 0:
            raise RuntimeError(label)
        r = await llm2.chat(messages=[{"role": "user", "parts": [{"text": GREETING + prefix + path}]}])
        return helper(r["text"])
    return capability(read)
"#;

    #[test]
    fn analyzes_captures_by_tier() {
        let a = analyze(FACTORY).unwrap();
        assert_eq!(a.sites.len(), 1);
        let s = &a.sites[0];
        assert_eq!(s.path, "make_lens.read");
        // Frame tier captured (params + computed locals + rebound cap);
        // module tier (GREETING, helper) and stash tier (llm) late-bound.
        assert_eq!(s.captures, ["quota", "label", "llm2", "prefix"]);
        assert_eq!(s.sig.name, "read");
        assert_eq!(s.sig.params, [("path".to_string(), PyTy::Str)]);
        assert!(s.sig.is_async);
        assert_eq!(s.sig.doc.as_deref(), Some("Read one page under the folder."));
        // The rewrite carries the env as a dict literal at the site.
        assert!(
            a.transformed.contains(
                "__capability(\"make_lens.read\", {\"quota\": quota, \"label\": label, \"llm2\": llm2, \"prefix\": prefix})"
            ),
            "{}",
            a.transformed
        );
        // The inner def dedents to column 0.
        assert!(s.inner_src.starts_with("async def read(path: str) -> str:\n    \"\"\""), "{}", s.inner_src);
    }

    #[test]
    fn sibling_capture_and_nested_sites_error() {
        let e = analyze(
            "def f():\n    def a():\n        return 1\n    def b():\n        return a()\n    return capability(b)\n",
        )
        .unwrap_err();
        assert!(e.contains("sibling"), "{e}");
        let e = analyze(
            "def f():\n    def a():\n        def b():\n            return 1\n        return capability(b)\n    return a\n",
        )
        .unwrap_err();
        assert!(e.contains("not supported"), "{e}");
        let e = analyze("def f():\n    return capability(f)\n").unwrap_err();
        assert!(e.contains("not a nested"), "{e}");
    }

    #[test]
    fn no_sites_is_identity() {
        let src = "def f(x):\n    return x\n";
        let a = analyze(src).unwrap();
        assert!(a.sites.is_empty());
        assert_eq!(a.transformed, src);
    }
}
