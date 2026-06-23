// Generate this bridge's OWN miniflux.v1 types + self-contained schema bytes
// from miniflux-v1.capnp, so the interface lives with its app rather than compiled into
// the shared darude_wire crate the platform links. The CGR is shipped as
// OpaqueCap.schema at handshake (SessionProvides::add_with_schema) and the
// platform learns it at runtime (register + persist + rehydrate).
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=miniflux-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("miniflux-v1.capnp")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("miniflux-v1.schema.bin"),
        )
        .run()
        .expect("capnpc miniflux-v1.capnp");
}
