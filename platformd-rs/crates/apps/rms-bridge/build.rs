// Generate this bridge's OWN rms.v1 types + self-contained
// schema bytes from rms-v1.capnp, so the interface lives with
// its app rather than compiled into the shared darude_wire crate the
// platform links. The CGR is shipped as OpaqueCap.schema at handshake
// (SessionProvides::add_with_schema) and the platform learns it at
// runtime (register + persist + rehydrate).
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=rms-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("rms-v1.capnp")
        // the SHARED blob.capnp (announce's clip): generated code uses
        // darude_wire's type, as photoprism-bridge does
        .import_path("../../../schemas")
        .crate_provides("darude_wire", [0x88958d009b0f5516u64])
        .raw_code_generator_request_path(std::path::Path::new(&out_dir).join("rms-v1.schema.bin"))
        .run()
        .expect("capnpc rms-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("rms-v1.schema.bin"),
        std::path::Path::new("rms-v1.capnp"),
    )
    .expect("inject schema docs");
}
