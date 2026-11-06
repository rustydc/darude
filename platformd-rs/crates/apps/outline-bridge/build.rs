// Generate this bridge's OWN outline.v1 types + self-contained schema bytes
// from outline-v1.capnp. The interface lives with its app rather than in the
// shared darude_wire crate; the CGR is shipped as OpaqueCap.schema at handshake
// (SessionProvides::add_with_schema) so the platform learns it at runtime.
//
// outline-v1.capnp imports the SHARED blob.capnp (attachments); that stays
// in darude_wire, so `crate_provides` maps its file id there and the
// generated code uses `darude_wire::blob_capnp` (the type the runtime and
// agent loop use). The CGR stays self-contained for the handshake.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=outline-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("outline-v1.capnp")
        .import_path("../../../schemas") // shared blob.capnp
        .crate_provides("darude_wire", [0x88958d009b0f5516u64])
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("outline-v1.schema.bin"),
        )
        .run()
        .expect("capnpc outline-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("outline-v1.schema.bin"),
        std::path::Path::new("outline-v1.capnp"),
    )
    .expect("inject schema docs");
}
