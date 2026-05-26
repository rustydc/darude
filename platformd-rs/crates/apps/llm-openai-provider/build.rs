// Test-only schema codegen. The agent-dispatch tests need both the
// generated Rust bindings for the test interfaces (Hello/Greeter/Bureau)
// and the serialized CodeGeneratorRequest bytes for the same file —
// the bytes stand in for the `OpaqueCap.schema` payload that arrives on
// the wire in production. We produce both at build time, mirroring how
// the wire crate generates its own `*.schema.bin` blobs.

use std::process::Command;

fn main() {
    let schema = std::path::Path::new("tests/agent_test.capnp");
    let dir = std::path::Path::new("tests");
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=tests/agent_test.capnp");

    // 1. Rust bindings via capnpc.
    capnpc::CompilerCommand::new()
        .src_prefix(dir)
        .file(schema)
        .run()
        .expect("capnpc on agent_test.capnp");

    // 2. Raw CodeGeneratorRequest bytes (what an OpaqueCap carries).
    let output = Command::new("capnp")
        .args(["compile", "-o-"])
        .arg(format!("--src-prefix={}", dir.display()))
        .arg(schema)
        .output()
        .expect("invoke capnp compile -o-");
    if !output.status.success() {
        panic!(
            "capnp compile -o- on agent_test.capnp: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::write(
        std::path::Path::new(&out_dir).join("agent_test.schema.bin"),
        output.stdout,
    )
    .expect("write agent_test.schema.bin");
}
