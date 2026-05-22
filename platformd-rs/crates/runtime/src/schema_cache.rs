// Per-connection schema cache for the OpaqueCap protocol.
//
// The protocol contract (see platformd-rs/schemas/introspectable.capnp):
//
//   * Sender MUST include CodeGeneratorRequest bytes on the first
//     send of each interfaceId per (connection, direction); MAY
//     omit on subsequent sends.
//   * Receiver maintains a cache mapping interfaceId → CGR bytes.
//     On receive:
//        if schema.size() > 0 → store, use
//        else if cached       → use cached
//        else                 → PROTOCOL ERROR
//
// The schema field is exactly a serialized capnp
// CodeGeneratorRequest — no envelope, no projection, the same
// bytes capnpc emits. Storage is the raw bytes; parsing is on-
// demand via `with_cgr`, which gives the caller a typed
// CodeGeneratorRequest::Reader they can walk to find any node
// the CGR contains (the interface itself + every type it
// transitively references; a single CGR is a self-contained
// universe).
//
// One `SchemaCache` per RpcSystem (i.e. per capnp connection),
// per direction. Senders and receivers each have their own;
// usually you pair them on the same struct that owns the
// connection.

use anyhow::{anyhow, Result};
use capnp::schema_capnp::code_generator_request;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

#[derive(Default)]
pub struct SchemaCache {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// interfaceId → the raw CGR bytes the receiver has logged for
    /// it. An Arc so cloned handles for parsing don't copy the
    /// (potentially ~20 KB) buffer.
    cgr_by_iface: HashMap<u64, Arc<Vec<u8>>>,
    /// interfaceIds the SENDER has already shipped on this
    /// connection. First send wins; subsequent `pack_send` returns
    /// an empty vec.
    sent: std::collections::HashSet<u64>,
}

impl SchemaCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// SENDER side: decide what to put in OpaqueCap.schema.
    ///
    /// First time we ship `iface` on this connection, return the
    /// caller's `full_bytes`. Subsequent times return an empty vec
    /// (receiver pulls from its cache).
    pub fn pack_send(&self, iface: u64, full_bytes: &[u8]) -> Vec<u8> {
        let mut g = self.inner.lock().unwrap();
        if !g.sent.insert(iface) {
            return Vec::new();
        }
        full_bytes.to_vec()
    }

    /// RECEIVER side: record the schema for `iface`.
    ///
    /// `schema_bytes` is the OpaqueCap.schema field as received off
    /// the wire. Empty bytes mean "I assume you already have this";
    /// non-empty bytes are a fresh CGR to store.
    ///
    /// Returns an error only on the protocol violation case:
    /// empty bytes for an interfaceId we've never seen.
    pub fn ensure_loaded(&self, iface: u64, schema_bytes: &[u8]) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if schema_bytes.is_empty() {
            if g.cgr_by_iface.contains_key(&iface) {
                return Ok(());
            }
            return Err(anyhow!(
                "OpaqueCap protocol violation: receiver got empty schema \
                 for unseen interfaceId 0x{iface:016x}"
            ));
        }
        // Defensive: try to parse before storing, so corruption shows
        // up here instead of at a later `with_cgr` call. The cheap
        // way is to read the message and confirm we can get the root.
        // read_message (not _from_flat_slice) copies into an aligned
        // buffer. The flat-slice variant requires 8-byte alignment
        // which Vec<u8> doesn't guarantee.
        let msg = capnp::serialize::read_message(
            schema_bytes,
            capnp::message::ReaderOptions::new(),
        )?;
        let _ = msg.get_root::<code_generator_request::Reader>()?;
        g.cgr_by_iface
            .insert(iface, Arc::new(schema_bytes.to_vec()));
        Ok(())
    }

    /// RECEIVER side: run `f` with the parsed CodeGeneratorRequest
    /// reader for `iface`. The CGR contains the interface node
    /// + every struct/enum/interface it transitively references —
    /// callers walk `cgr.get_nodes()` to find anything they need.
    pub fn with_cgr<R>(
        &self,
        iface: u64,
        f: impl FnOnce(code_generator_request::Reader<'_>) -> Result<R>,
    ) -> Result<R> {
        let bytes = {
            let g = self.inner.lock().unwrap();
            g.cgr_by_iface
                .get(&iface)
                .cloned()
                .ok_or_else(|| anyhow!(
                    "with_cgr called before ensure_loaded for 0x{iface:016x}"
                ))?
        };
        let msg = capnp::serialize::read_message(
            &bytes[..],
            capnp::message::ReaderOptions::new(),
        )?;
        let cgr = msg.get_root::<code_generator_request::Reader>()?;
        f(cgr)
    }
}

/// Walk the CodeGeneratorRequest, find the node with the given id,
/// invoke the callback. Returns NotFound if the id isn't present in
/// this CGR. Convenience for callers that already have a CGR reader
/// (e.g. inside a `with_cgr` block) and want a specific type.
pub fn find_node<'a, R>(
    cgr: code_generator_request::Reader<'a>,
    id: u64,
    f: impl FnOnce(capnp::schema_capnp::node::Reader<'a>) -> Result<R>,
) -> Result<R> {
    for node in cgr.get_nodes()? {
        if node.get_id() == id {
            return f(node);
        }
    }
    Err(anyhow!(
        "node 0x{id:016x} not present in CodeGeneratorRequest"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::schema_capnp::node;
    use capnp::traits::HasTypeId;

    #[test]
    fn pack_send_dedupes_per_interface_id() {
        let c = SchemaCache::new();
        let bytes = darude_wire::WAVE_V1_SCHEMA;
        let first = c.pack_send(0x1234, bytes);
        let second = c.pack_send(0x1234, bytes);
        let third = c.pack_send(0x5678, bytes);
        assert_eq!(first.len(), bytes.len());
        assert!(second.is_empty(), "second send must omit schema");
        assert_eq!(third.len(), bytes.len(), "new iface, full bytes again");
    }

    #[test]
    fn receiver_rejects_empty_for_unseen_interface() {
        let c = SchemaCache::new();
        let err = c.ensure_loaded(0xdead, b"").expect_err("must error");
        assert!(format!("{err}").contains("protocol violation"));
    }

    #[test]
    fn parses_wave_v1_and_finds_methods() {
        let c = SchemaCache::new();
        let iface = <darude_wire::wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID;
        c.ensure_loaded(iface, darude_wire::WAVE_V1_SCHEMA).unwrap();

        // The CGR contains both wave_v1 nodes AND any imports
        // (introspectable). Walk it, find the WaveV1 interface
        // node, list method names.
        c.with_cgr(iface, |cgr| {
            let names = find_node(cgr, iface, |n| {
                let iface_data = match n.which()? {
                    node::Interface(i) => i,
                    _ => anyhow::bail!("not an interface node"),
                };
                let methods = iface_data.get_methods()?;
                let mut out = Vec::new();
                for m in methods.iter() {
                    out.push(m.get_name()?.to_string()?);
                }
                Ok(out)
            })?;
            assert!(names.contains(&"withParticipant".to_string()), "{names:?}");
            assert!(names.contains(&"openBlipWriter".to_string()), "{names:?}");
            assert!(names.contains(&"subscribe".to_string()), "{names:?}");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn cached_iface_short_circuits_with_empty_bytes() {
        let c = SchemaCache::new();
        let iface = <darude_wire::wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID;
        c.ensure_loaded(iface, darude_wire::WAVE_V1_SCHEMA).unwrap();
        // Subsequent receive with empty bytes is a valid no-op.
        c.ensure_loaded(iface, b"").unwrap();
        // Lookup still works.
        c.with_cgr(iface, |_| Ok(())).unwrap();
    }
}
