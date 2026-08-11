// Generate this bridge's OWN interface types + schema bytes from
// hedgedoc-v1.capnp — so the hedgedoc.v1 interface lives with its app, not
// compiled into the shared darude_wire crate (which the platform links).
//
// hedgedoc-v1.capnp imports the SHARED text-writer / change-listener schemas;
// those stay in darude_wire, so `crate_provides` maps their file ids to it and
// the generated code references `darude_wire::{text_writer_capnp,
// change_listener_capnp}` (the exact types the platform + runtime use) instead
// of regenerating distinct ones. The raw CodeGeneratorRequest (self-contained,
// imports included) is emitted for the bridge to ship as OpaqueCap.schema at
// handshake.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=hedgedoc-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("hedgedoc-v1.capnp")
        .import_path("../../../schemas") // shared text-writer.capnp + change-listener.capnp
        .crate_provides("darude_wire", [0x9d7f3b2c4e5a6f81u64, 0xc4f1a3d5e7b9c2f4u64])
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("hedgedoc-v1.schema.bin"),
        )
        .run()
        .expect("capnpc hedgedoc-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("hedgedoc-v1.schema.bin"),
        std::path::Path::new("hedgedoc-v1.capnp"),
    )
    .expect("inject schema docs");
}
