fn main() {
    capnpc::CompilerCommand::new()
        .src_prefix("schema")
        .file("schema/spike.capnp")
        .run()
        .expect("capnp compile (need the `capnp` binary on PATH)");
}
