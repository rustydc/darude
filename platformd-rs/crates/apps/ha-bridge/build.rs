// Generate this bridge's OWN homeassistant.v1 types + self-contained
// schema bytes from homeassistant-v1.capnp, so the interface lives with
// its app rather than compiled into the shared darude_wire crate the
// platform links. The CGR is shipped as OpaqueCap.schema at handshake
// (SessionProvides::add_with_schema) and the platform learns it at
// runtime (register + persist + rehydrate).
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=homeassistant-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("homeassistant-v1.capnp")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("homeassistant-v1.schema.bin"),
        )
        .run()
        .expect("capnpc homeassistant-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("homeassistant-v1.schema.bin"),
        std::path::Path::new("homeassistant-v1.capnp"),
    )
    .expect("inject schema docs");
}
