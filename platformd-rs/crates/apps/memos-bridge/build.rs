// Generate this bridge's OWN memos.v1 types + self-contained schema bytes
// from memos-v1.capnp, so the interface lives with its app rather than compiled into
// the shared darude_wire crate the platform links. The CGR is shipped as
// OpaqueCap.schema at handshake (SessionProvides::add_with_schema) and the
// platform learns it at runtime (register + persist + rehydrate).
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=memos-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("memos-v1.capnp")
        .crate_provides("darude_wire", [0xc4f1a3d5e7b9c2f4u64, 0x88958d009b0f5516u64])
        .import_path("../../../schemas")
        .raw_code_generator_request_path(std::path::Path::new(&out_dir).join("memos-v1.schema.bin"))
        .run()
        .expect("capnpc memos-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("memos-v1.schema.bin"),
        std::path::Path::new("memos-v1.capnp"),
    )
    .expect("inject schema docs");
}
