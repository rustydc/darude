// Library face of platformd — re-exports the modules so the binary
// (src/main.rs) and the integration tests in tests/ can both reach
// them. The binary is just a thin entrypoint that opens the DB,
// builds AppState, and launches the HTTP server.

#![allow(dead_code)]

// The foundation layer lives in its own crate now (see
// docs/plan-crate-split.md). Re-export its modules at the same paths so
// `crate::auth::…`, `darude_platformd_lib::users::…`, etc. keep resolving
// unchanged in this crate, the binary, and the integration tests.
pub use darude_platformd_foundation::{
    auth, egress, handoff, manifest, owners, share_links, shelves, users, volumes,
};

pub mod backup;
pub mod events;
pub mod grain;
pub mod grain_log;
pub mod incoming;
pub mod install;
pub mod notifications;
pub mod oci_archive;
pub mod powerbox;
pub mod push;
pub mod releases;
pub mod reqctx;
pub mod rpc;
pub mod shelf;
pub mod snapshot;
pub mod state;
pub mod state_templates;
pub mod submissions;
pub mod supervisor;
pub mod udp;
