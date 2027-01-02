fn main() {
    println!("cargo:rerun-if-changed=../jot/jot-v1.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("../jot")
        .file("../jot/jot-v1.capnp")
        .run()
        .expect("compile Jot client");
    let schema = "skylight-v1.capnp";
    println!("cargo:rerun-if-changed={schema}");
    let bytes =
        std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("skylight.schema.bin");
    capnpc::CompilerCommand::new()
        .file(schema)
        .raw_code_generator_request_path(&bytes)
        .run()
        .expect("compile skylight schema");
    darude_schema_docs::inject_into_file(&bytes, std::path::Path::new(schema))
        .expect("inject skylight method descriptions");
}
