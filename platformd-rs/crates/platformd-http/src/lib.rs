// The HTTP layer of platformd — the axum app, the shell routes, the shell
// asset bundle, and the per-grain reverse proxy. Split into its own crate so
// editing http.rs (the largest, most-churned file in the tree) recompiles
// just this crate and the thin `platformd` bin, not the whole core. It sits
// at the top of the dependency graph: it depends on darude-platformd (core)
// and darude-platformd-foundation, and nothing depends back on it except the
// binary. See docs/plan-crate-split.md (Stage 2).

#![allow(dead_code)]

pub mod http;
pub mod push;
