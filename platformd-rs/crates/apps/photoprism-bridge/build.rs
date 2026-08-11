// Generate this bridge's OWN photoprism.v1 types + self-contained schema bytes
// from photoprism-v1.capnp, so the interface lives with its app rather than compiled into
// the shared darude_wire crate the platform links. The CGR is shipped as
// OpaqueCap.schema at handshake (SessionProvides::add_with_schema) and the
// platform learns it at runtime (register + persist + rehydrate).
//
// photoprism-v1.capnp imports the SHARED blob.capnp (binary payloads); that
// stays in darude_wire, so `crate_provides` maps its file id there and the
// generated code references `darude_wire::blob_capnp` (the exact type the
// runtime + agent loop use) instead of regenerating a distinct one. The CGR
// stays self-contained (imports included) for the OpaqueCap handshake.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=photoprism-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("photoprism-v1.capnp")
        .import_path("../../../schemas") // shared blob.capnp
        .crate_provides("darude_wire", [0x88958d009b0f5516u64])
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("photoprism-v1.schema.bin"),
        )
        .run()
        .expect("capnpc photoprism-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("photoprism-v1.schema.bin"),
        std::path::Path::new("photoprism-v1.capnp"),
    )
    .expect("inject schema docs");
}
