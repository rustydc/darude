fn main() {
    let schema = "jot-v1.capnp";
    println!("cargo:rerun-if-changed={schema}");
    let bytes =
        std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("jot.schema.bin");
    capnpc::CompilerCommand::new()
        .file(schema)
        .raw_code_generator_request_path(&bytes)
        .run()
        .expect("compile jot schema");
    darude_schema_docs::inject_into_file(&bytes, std::path::Path::new(schema))
        .expect("inject jot method descriptions");
}
