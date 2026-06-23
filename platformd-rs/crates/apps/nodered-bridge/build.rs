// Generate this bridge's OWN nodered.v1 types + self-contained schema bytes
// from nodered-v1.capnp, so the interface lives with its app rather than compiled into
// the shared darude_wire crate the platform links. The CGR is shipped as
// OpaqueCap.schema at handshake (SessionProvides::add_with_schema) and the
// platform learns it at runtime (register + persist + rehydrate).
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=nodered-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("nodered-v1.capnp")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("nodered-v1.schema.bin"),
        )
        .run()
        .expect("capnpc nodered-v1.capnp");
}
