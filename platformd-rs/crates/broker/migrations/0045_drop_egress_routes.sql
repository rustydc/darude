-- Drop `egress_routes`. Routing is now ordinary capability delegation
-- (docs/egress-caps.md): a consumer is routed exactly when it holds an
-- egress capability whose `reach` names a transport grain, so a separate
-- consumer→provider side table has nothing left to say.
--
-- Nothing reads this table. The supervisor no longer consults it at
-- launch (it wakes transports named by the consumer's capabilities
-- instead), and the HTTP route endpoints mint and sever capabilities.
--
-- Dropped rather than left inert, unlike `private_egress`: a live route
-- row carried no authority the capability layer needs to preserve — the
-- consumer's transport capability is minted afresh by the route API — so
-- there is nothing here to migrate, only a stale mapping that would
-- mislead the next reader. `private_egress` stays precisely because it
-- DOES still carry authority: its live rows are translated to LAN
-- capabilities lazily, at each grain's next launch.
DROP TABLE IF EXISTS egress_routes;

UPDATE schema_meta SET value = '45' WHERE key = 'version';
