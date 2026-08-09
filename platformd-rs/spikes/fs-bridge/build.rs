// Compile the real platform fs.v1 schema (+ its blob.capnp import) from
// the shared schemas dir. Both files are listed so capnpc emits both
// modules; fs_v1_capnp references crate::blob_capnp.
fn main() {
    capnpc::CompilerCommand::new()
        .src_prefix("../../schemas")
        .file("../../schemas/blob.capnp")
        .file("../../schemas/fs-v1.capnp")
        .run()
        .expect("capnp compile (need the `capnp` binary on PATH)");
}
