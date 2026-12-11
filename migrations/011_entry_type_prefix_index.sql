-- Make the entry_type prefix filter indexable.
--
-- QueryEntries filters `entry_type LIKE '<prefix>%'`. Under a non-C collation
-- (this database is en_US.utf8) a plain btree on entry_type cannot serve a
-- LIKE prefix, so the planner falls back to a sequential scan. On infra01 that
-- scan covers 167 GB and cost 8,466,759, which exceeds the 10 s
-- statement_timeout: any prefix that matched nothing answered
-- `503 the database cancelled the query` after 10 s. A single mistyped entry
-- type was enough to trigger it.
--
-- varchar_pattern_ops supplies the ~>=~ / ~<~ operators the LIKE rewrite
-- needs. The column is character varying, and the planner picks the varchar
-- opclass over text_pattern_ops for it; this was verified on a 2M-row clone
-- rather than assumed. The trailing written_ts, chain_position columns let the
-- paging ORDER BY be served from the same index instead of sorting.
--
-- Measured on infra01 (75.7M rows / 167 GB): the zero-match prefix plan drops
-- from cost 8,466,759 to 8.60, and the request that used to fail at 10,003 ms
-- answers 200 in 7 ms. Adding the index did not change the plan for populated
-- prefixes; those still use idx_ledger_written_ts, which is cheaper for them.
--
-- CREATE INDEX CONCURRENTLY cannot run inside a transaction block. Apply this
-- file with autocommit (psql without -1/--single-transaction) on a live
-- database, and with statement_timeout raised, or it fails and leaves an
-- INVALID index that must be dropped with DROP INDEX CONCURRENTLY before
-- retrying. The build took roughly 10 minutes on infra01 and produced a
-- 3,591 MB index.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_ledger_entry_type_ts_position
  ON are_ledger.ledger_entries
     (entry_type varchar_pattern_ops, written_ts, chain_position);
