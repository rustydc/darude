// Generate forgejo.v1 types + self-contained schema bytes from
// forgejo-v1.capnp. forgejo-git-shim is the shared home for the interface:
// the bridge (provider) and workspace-init (consumer) both link it, so the
// platform's darude_wire doesn't compile forgejo.v1 in. forgejo-v1.capnp
// imports the SHARED blob.capnp (file contents); `crate_provides` maps it to
// darude_wire so the generated code uses the type the agent loop uses.
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=forgejo-v1.capnp");
    capnpc::CompilerCommand::new()
        .file("forgejo-v1.capnp")
        .import_path("../../../schemas") // shared blob.capnp
        .crate_provides("darude_wire", [0x88958d009b0f5516u64])
        .raw_code_generator_request_path(
            std::path::Path::new(&out_dir).join("forgejo-v1.schema.bin"),
        )
        .run()
        .expect("capnpc forgejo-v1.capnp");
    // Rewrite the CGR's sourceInfo with docs extracted from the schema
    // source (capnp's native rule can't represent comment-before-decl
    // style) — the shipped bytes then carry the docs everywhere the
    // schema travels: agent tool defs, capscript's editor, hover.
    darude_schema_docs::inject_into_file(
        &std::path::Path::new(&out_dir).join("forgejo-v1.schema.bin"),
        std::path::Path::new("forgejo-v1.capnp"),
    )
    .expect("inject schema docs");
}
