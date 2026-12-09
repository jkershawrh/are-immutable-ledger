-- Backfill the persisted chain tip anchors.
--
-- The ledger service now maintains are_ledger.ledger_chain_tips
-- transactionally with every accepted entry, and verification cross-checks
-- walked entries against the anchor to detect out-of-band deletion of a
-- chain tail or of a whole chain (the hash-link walk alone cannot see a
-- deleted tail: there is no successor left to fail the link check, and an
-- emptied chain used to verify as a vacuous success).
--
-- Existing deployments have entries but no anchor rows. Without this
-- backfill, full-chain audits report `missing_tip_anchor` (fail closed:
-- completeness cannot be proven without an anchor). Apply this migration
-- BEFORE deploying a build that includes anchor maintenance, otherwise
-- active chains will fail verification with `chain_truncated_behind_anchor`
-- until their next write refreshes the anchor.
--
-- The DISTINCT ON subquery walks each chain's (entry_type, chain_position)
-- index once; cost is proportional to the number of chains, not entries.
-- Idempotent: safe to re-run; the conflict guard only advances positions.

INSERT INTO are_ledger.ledger_chain_tips (
    entry_type, last_entry_id, last_hash, last_position, updated_ts
)
SELECT
    tip.entry_type,
    tip.entry_id,
    tip.entry_hash,
    tip.chain_position,
    NOW()
FROM (
    SELECT DISTINCT ON (entry_type)
        entry_type, entry_id, entry_hash, chain_position
    FROM are_ledger.ledger_entries
    ORDER BY entry_type, chain_position DESC
) AS tip
ON CONFLICT (entry_type) DO UPDATE
SET last_entry_id = EXCLUDED.last_entry_id,
    last_hash = EXCLUDED.last_hash,
    last_position = EXCLUDED.last_position,
    updated_ts = EXCLUDED.updated_ts
WHERE are_ledger.ledger_chain_tips.last_position < EXCLUDED.last_position;

-- The application role maintains the anchor inside the write transaction.
-- Grant it if a deployment's bootstrap grants missed the tips table.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_roles WHERE rolname = 'ledger_app'
    ) THEN
        GRANT INSERT, SELECT, UPDATE ON are_ledger.ledger_chain_tips TO ledger_app;
    END IF;
END $$;
