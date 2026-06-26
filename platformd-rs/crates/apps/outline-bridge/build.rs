// Generate this bridge's OWN outline.v1 types + self-contained schema bytes
// from outline-v1.capnp. The interface lives with its app rather than in the
// shared darude_wire crate; the CGR is shipped as OpaqueCap.schema at handshake
// (SessionProvides::add_with_schema) so the platform learns it at runtime.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=outline-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("outline-v1.capnp")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("outline-v1.schema.bin"),
        )
        .run()
        .expect("capnpc outline-v1.capnp");
}
