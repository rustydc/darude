// Generate forgejo.v1 types + self-contained schema bytes from
// forgejo-v1.capnp. forgejo-git-shim is the shared home for the interface:
// the bridge (provider) and workspace-init (consumer) both link it, so the
// platform's darude_wire doesn't compile forgejo.v1 in. forgejo-v1.capnp has
// no imports, so no crate_provides is needed.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=forgejo-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("forgejo-v1.capnp")
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("forgejo-v1.schema.bin"),
        )
        .run()
        .expect("capnpc forgejo-v1.capnp");
}
