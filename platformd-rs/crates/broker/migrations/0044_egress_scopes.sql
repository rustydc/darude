-- Egress as a capability: the scope (and eventually the reach) carried by
-- an egress capability row. See docs/egress-caps.md.
--
-- Every other authority in the platform is a `capabilities` row — chained
-- by parent_id, severed transitively, audited per call. Egress was the
-- exception: its policy (the manifest allowlist) was baked into the
-- forward proxy at launch, outside the lattice, so it could not be
-- attenuated, delegated, or severed. This table is what puts it in.
--
-- A row here makes a capability row an EGRESS capability. The pair is:
--
--   scope — what the holder may ASK for. NULL means `any` (the `egress:
--     true` shape). Otherwise a JSON array of host patterns, matched with
--     the same semantics as the manifest allowlist ("api.example.com",
--     "*.example.com"). An empty array is legal and means "nothing".
--     This is the ATTENUATION axis: a child's scope must be a subset of
--     its parent's, checked at mint, and the EFFECTIVE scope is the
--     intersection down the live chain (so narrowing a parent narrows
--     everything derived from it).
--
--   reach — which network the bytes leave on. 'platform' is the
--     platform's own dial, which is SSRF/LAN-floored for everyone with no
--     override. A transport ('transport:<instance_id>') is a
--     grain-provided netstack — a tailnet, a VPN — served by that grain's
--     CONNECT/ASSOCIATE socket (platformd-foundation/src/egress.rs,
--     `reach_transport`; the egress-tailscale grain is the first).
--     Reach is fixed at the root and inherited unchanged: a platform cap
--     can never be attenuated into a transport cap, since they are
--     separate trees over separate networks.
--
-- Scope holds no notion of private-ness. A cap scoped to a LAN address is
-- a perfectly legal cap; whether it RESOLVES is decided at reach, where
-- the floor lives. That separation is the point (docs/egress-caps.md,
-- "The floor is physics").
--
-- FK to capabilities so a scope row cannot outlive its grant. Severing is
-- unchanged — it is the capabilities row's revoked_at that counts, and
-- the transitive walk already handles ancestors.
CREATE TABLE egress_scopes (
  cap_id     TEXT PRIMARY KEY REFERENCES capabilities(id),
  scope_json TEXT,                                  -- NULL = any
  reach      TEXT NOT NULL DEFAULT 'platform'
);

UPDATE schema_meta SET value = '44' WHERE key = 'version';
