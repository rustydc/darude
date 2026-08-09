// darude-fs — the shared file-tree engine (see Cargo.toml header and
// docs/fs-caps.md). Everything here is a pure function over &Path:
// no capnp, no async, no platform state. workspace-init and the
// platform's fs.v1 volume server are the two consumers; keeping them
// on one engine is what keeps their tool surfaces identical.

pub mod fileio;
pub mod search;
pub mod tree;
