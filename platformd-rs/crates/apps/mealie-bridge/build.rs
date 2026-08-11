// Generate this bridge's OWN mealie.v1 types + self-contained schema bytes
// from mealie-v1.capnp, so the interface lives with its app rather than compiled
// into the shared darude_wire crate the platform links. The CGR is shipped as
// OpaqueCap.schema at handshake (SessionProvides::add_with_schema) and the
// platform learns it at runtime (register + persist + rehydrate).
//
// mealie-v1.capnp imports the SHARED change-listener schema (for subscribe);
// that stays in darude_wire, so `crate_provides` maps its file id to it and the
// generated code references `darude_wire::change_listener_capnp` instead of
// regenerating a distinct copy. (Same shape as the memos bridge.)
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=mealie-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("mealie-v1.capnp")
        .crate_provides("darude_wire", [0xc4f1a3d5e7b9c2f4u64])
        .import_path("../../../schemas")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("mealie-v1.schema.bin"),
        )
        .run()
        .expect("capnpc mealie-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("mealie-v1.schema.bin"),
        std::path::Path::new("mealie-v1.capnp"),
    )
    .expect("inject schema docs");
}
