fn main() {
    let schema = "whiteboard-v1.capnp";
    println!("cargo:rerun-if-changed={schema}");
    let bytes = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap())
        .join("whiteboard.schema.bin");
    capnpc::CompilerCommand::new()
        .file(schema)
        .import_path("../../../schemas")
        .crate_provides("darude_wire", [0x88958d009b0f5516u64])
        .raw_code_generator_request_path(&bytes)
        .run()
        .expect("compile whiteboard schema");
    darude_schema_docs::inject_into_file(&bytes, std::path::Path::new(schema))
        .expect("inject whiteboard method descriptions");
}
