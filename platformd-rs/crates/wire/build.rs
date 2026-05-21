// capnpc runs at build time to turn ../../schemas/*.capnp into Rust
// modules under OUT_DIR. Each schema file produces one `*_capnp` module
// that lib.rs `include!`s. Adding a new schema = adding it to this list.

fn main() {
    let schemas_dir = std::path::Path::new("../../schemas");
    let files = [
        "bootstrap.capnp",
        "llm-chat-v1.capnp",
        "introspectable.capnp",
        "shelf.capnp",
        "wave-v1.capnp",
    ];

    let mut cmd = capnpc::CompilerCommand::new();
    cmd.src_prefix(schemas_dir);
    for f in files {
        let p = schemas_dir.join(f);
        println!("cargo:rerun-if-changed={}", p.display());
        cmd.file(p);
    }
    cmd.run().expect("capnpc failed");
}
