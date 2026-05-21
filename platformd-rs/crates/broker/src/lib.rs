// Capability broker — durable record of every cap that's been minted.
//
// The Rust port follows the TypeScript broker (packages/platformd/src/
// broker.ts) row-for-row. Same `capabilities` table, same parent_id
// chain semantics, same subtree revocation. The only Rust-specific
// twist is that grantCapability is a sync function but RPC handlers are
// async — we keep the broker sync-only and call it from async handlers
// via spawn_blocking when needed (SQLite is sync anyway).
//
// Empty for now; this file's just the crate boundary while we build
// the workspace up. Real impl lands in the next slice.

pub struct Broker {}
