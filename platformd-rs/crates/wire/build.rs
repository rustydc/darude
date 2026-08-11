// capnpc runs at build time to turn ../../schemas/*.capnp into Rust
// modules under OUT_DIR. Each schema file produces:
//   1. A `<name>_capnp.rs` Rust module that lib.rs `include!`s,
//      giving the typed Reader/Builder/Client/Server APIs.
//   2. A `<name>.schema.bin` containing the serialized
//      capnp::schema::CodeGeneratorRequest for that file. Senders
//      drop this into OpaqueCap.schema so the receiver can parse
//      it with a runtime SchemaLoader (see the OpaqueCap protocol
//      in introspectable.capnp).
//
// Adding a new schema = adding it to this list.

use std::process::Command;

fn main() {
    let schemas_dir = std::path::Path::new("../../schemas");
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let files = [
        "accept-cap.capnp",
        "blob.capnp",
        "byte-writer.capnp",
        "cap-echo-v1.capnp",
        "change-listener.capnp",
        "code-exec-v1.capnp",
        "delegate-v1.capnp",
        "fs-v1.capnp",
        "llm-chat-v1.capnp",
        "introspectable.capnp",
        "observer-v1.capnp",
        "persistent.capnp",
        "principal.capnp",
        "restorable.capnp",
        "saver.capnp",
        "schedule-v1.capnp",
        "self-notify-v1.capnp",
        "self-v1.capnp",
        "session.capnp",
        "shelf.capnp",
        "powerbox-request.capnp",
        "spawn.capnp",
        "subagent.capnp",
        "taggable.capnp",
        "text-writer.capnp",
        "trigger-v1.capnp",
        "user-notify-v1.capnp",
        "web-fetch-v1.capnp",
        "web-search-v1.capnp",
        "workspace-v1.capnp",
    ];

    // 1. Generate Rust modules via capnpc (as before).
    let mut cmd = capnpc::CompilerCommand::new();
    cmd.src_prefix(schemas_dir);
    for f in files {
        let p = schemas_dir.join(f);
        println!("cargo:rerun-if-changed={}", p.display());
        cmd.file(p);
    }
    cmd.run().expect("capnpc failed");

    // 2. Also drop the raw CodeGeneratorRequest bytes for each file
    // into OUT_DIR. `capnp compile -o-` writes the binary
    // CodeGeneratorRequest to stdout — we capture it per-file so a
    // sender can ship just the relevant schema (not every interface
    // in the workspace) when packaging a cap as an OpaqueCap.
    for f in files {
        let p = schemas_dir.join(f);
        let stem = std::path::Path::new(f)
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("schema filename has a stem");
        let dest = std::path::Path::new(&out_dir)
            .join(format!("{stem}.schema.bin"));
        let output = Command::new("capnp")
            .args(["compile", "-o-"])
            .arg(format!("--src-prefix={}", schemas_dir.display()))
            .arg(&p)
            .output()
            .expect("invoke capnp compile -o-");
        if !output.status.success() {
            panic!(
                "capnp compile -o- on {}: {}",
                p.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::fs::write(&dest, output.stdout).expect("write schema bytes");
    }

    // 3. Extract doc comments from the schema SOURCE into a generated
    // lookup table (schema_docs.rs). capnp's own docComment channel
    // (Node.SourceInfo in the CGR) attaches comments that FOLLOW a
    // declaration — but this repo's schemas write comment blocks
    // BEFORE each declaration, which capnp attributes to the previous
    // member or drops (verified empirically: contiguous before-blocks
    // land on the preceding method — an off-by-one — and blocks
    // separated by a blank line vanish). So the source text is the
    // authority. Keys match the CGR's node display_name
    // ("<file>.capnp:<Iface>" / "...:<Outer>.<Inner>"), which a
    // runtime SchemaLoader hands back for any loaded id — that's the
    // join consumers (capscript's editor) use.
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(schemas_dir.join(f)).expect("read schema source");
        extract_docs(f, &src, &mut rows);
    }
    let mut gen = String::from(
        "/// (display_name, method, doc) — method \"\" is the interface's own doc.\n\
         pub static SCHEMA_DOCS: &[(&str, &str, &str)] = &[\n",
    );
    for (key, method, doc) in &rows {
        gen.push_str(&format!("    ({key:?}, {method:?}, {doc:?}),\n"));
    }
    gen.push_str("];\n");
    std::fs::write(std::path::Path::new(&out_dir).join("schema_docs.rs"), gen)
        .expect("write schema_docs.rs");
}

/// Walk one schema source, collecting the comment block immediately
/// preceding each `interface` declaration and each method declaration
/// (`name @N (` — a paren after the ordinal; fields carry `:` instead).
/// A blank or other non-comment line resets the pending block, so only
/// directly-attached comments count.
fn extract_docs(file: &str, src: &str, rows: &mut Vec<(String, String, String)>) {
    // (interface name, brace depth at which it opened)
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut block: Vec<String> = Vec::new();
    for raw in src.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix('#') {
            block.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("interface ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                let path: Vec<&str> =
                    stack.iter().map(|(n, _)| n.as_str()).chain([name.as_str()]).collect();
                if !block.is_empty() {
                    rows.push((format!("{file}:{}", path.join(".")), String::new(), block.join("\n")));
                }
                stack.push((name, depth));
            }
        } else if !stack.is_empty() {
            if let Some(method) = method_decl_name(line) {
                let path: Vec<&str> = stack.iter().map(|(n, _)| n.as_str()).collect();
                if !block.is_empty() {
                    rows.push((format!("{file}:{}", path.join(".")), method, block.join("\n")));
                }
            }
        }
        // Naive brace tracking (schema sources don't put braces in
        // string literals); pop interfaces whose block closed.
        depth += line.matches('{').count();
        for _ in 0..line.matches('}').count() {
            depth = depth.saturating_sub(1);
            while stack.last().is_some_and(|(_, d)| *d >= depth) {
                stack.pop();
            }
        }
        block.clear();
    }
}

/// `name @N (` → Some(name); `name @N :Type` (a field) or anything
/// else → None.
fn method_decl_name(line: &str) -> Option<String> {
    let mut chars = line.char_indices().peekable();
    let mut name = String::new();
    for (_, c) in chars.by_ref() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
        } else if c == ' ' && !name.is_empty() {
            break;
        } else {
            return None;
        }
    }
    if name.is_empty() || !name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let rest = line[name.len()..].trim_start();
    let rest = rest.strip_prefix('@')?;
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    rest[digits..].trim_start().starts_with('(').then_some(name)
}
