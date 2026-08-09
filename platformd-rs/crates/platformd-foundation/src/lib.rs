// Foundation layer of platformd — the leaf modules that the rest of the
// crate builds on but which depend on nothing else in platformd. Extracting
// them here keeps edits to the tangled core (http/supervisor/rpc) from
// recompiling this stable base, and lets it compile in parallel.
//
// The main crate re-exports these as `darude_platformd_lib::<module>` (see
// platformd's lib.rs), so `crate::auth::…`, `crate::users::…`, etc. keep
// resolving unchanged across the workspace and in the integration tests.

#![allow(dead_code)]

pub mod auth;
pub mod egress;
pub mod handoff;
pub mod manifest;
pub mod owners;
pub mod share_links;
pub mod shelves;
pub mod users;
pub mod volumes;
