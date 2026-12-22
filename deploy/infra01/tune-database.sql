-- Database-level tuning for the are_ledger database. Run once after the
-- database is provisioned and the schema applied, as the bootstrap owner:
--
--   psql "$ADMIN_DATABASE_URL" -f deploy/infra01/tune-database.sql
--
-- Every setting here was paid for on infra01 (2026-12-18 .. 2026-12-21):
-- see the CHANGELOG entries for v0.4.0 and the claims register in the
-- cascade-production-proof repository. Idempotent.

-- 1. Bound every statement the application role issues. The 2026-11-20
--    COUNT(*) convoy hung the ledger's write path for ~71 h; this ceiling
--    turns any recurrence into a bounded failure instead.
ALTER ROLE ledger_app SET statement_timeout = '10s';

-- 2. Custom plans for the application role's prepared statements. The
--    v0.4.0 predicate rewrite made each filter a plain comparison, but only
--    a custom plan binds the actual values to indexes; the generic plan of
--    the old ($n IS NULL OR ...) catch-all defeated every index.
ALTER ROLE ledger_app SET plan_cache_mode = 'force_custom_plan';

-- 3. Statistics targets for the high-cardinality filter columns. The live
--    planner misestimated combined selectivity by ~17x (24k estimated vs
--    406k actual on a dense window), picking the wrong index.
ALTER TABLE are_ledger.ledger_entries ALTER COLUMN agent_id SET STATISTICS 1000;
ALTER TABLE are_ledger.ledger_entries ALTER COLUMN source_id SET STATISTICS 1000;
ANALYZE are_ledger.ledger_entries;

-- 4. Outbox consume permissions. The TTL sweep (v0.4.0) and the pre-existing
--    consume machinery need UPDATE+DELETE on the transport queue; on infra01
--    ledger_app held only INSERT/SELECT and the machinery could never run
--    (5,966,669 rows sat PENDING with attempt_count 0). deploy/harden-roles.sql
--    already grants this; this line is a belt-and-braces idempotent repeat.
GRANT UPDATE, DELETE ON are_ledger.ledger_write_outbox TO ledger_app;
