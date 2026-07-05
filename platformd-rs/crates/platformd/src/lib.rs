// Library face of platformd — re-exports the modules so the binary
// (src/main.rs) and the integration tests in tests/ can both reach
// them. The binary is just a thin entrypoint that opens the DB,
// builds AppState, and launches the HTTP server.

#![allow(dead_code)]

pub mod auth;
pub mod backup;
pub mod egress;
pub mod events;
pub mod grain;
pub mod grain_log;
pub mod handoff;
pub mod http;
pub mod install;
pub mod manifest;
pub mod owners;
pub mod powerbox;
pub mod rpc;
pub mod share_links;
pub mod shelf;
pub mod snapshot;
pub mod state;
pub mod state_templates;
pub mod supervisor;
pub mod users;
