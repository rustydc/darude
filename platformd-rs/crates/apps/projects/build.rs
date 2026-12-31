fn main() {
    let schema = "projects-v1.capnp";
    println!("cargo:rerun-if-changed={schema}");
    let bytes =
        std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("projects.schema.bin");
    capnpc::CompilerCommand::new()
        .file(schema)
        .raw_code_generator_request_path(&bytes)
        .run()
        .expect("compile projects schema");
    darude_schema_docs::inject_into_file(&bytes, std::path::Path::new(schema))
        .expect("inject projects method descriptions");
}
