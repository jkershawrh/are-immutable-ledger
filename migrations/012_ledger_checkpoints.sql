-- Ledger checkpoints: the tombstone metadata that lets verification know an
-- archived prefix exists (retention-and-archival.md, Tier 2 point 5).
--
-- One row per chain: the archived prefix [from_position, to_position] with
-- its boundary hashes and the manifest that proves it. Recording a
-- checkpoint is the ONLY database write the archival workflow performs,
-- and it happens exclusively after a verified export -- the checkpoint
-- references evidence that was re-walked and confirmed while exporting.
--
-- Pruning remains refused by the tooling until the restore drill
-- (ledger-archive verify --manifest) and verifier awareness have both been
-- exercised; this table is their shared substrate.

CREATE TABLE IF NOT EXISTS are_ledger.ledger_checkpoints (
    entry_type       varchar(50)  PRIMARY KEY,
    from_position    bigint       NOT NULL,
    to_position      bigint       NOT NULL,
    first_entry_id   uuid         NOT NULL,
    first_entry_hash varchar(128) NOT NULL,
    last_entry_id    uuid         NOT NULL,
    last_entry_hash  varchar(128) NOT NULL,
    rows_archived    bigint       NOT NULL,
    manifest_path    text         NOT NULL,
    manifest_sha256  varchar(64)  NOT NULL,
    archived_at      timestamptz  NOT NULL DEFAULT now(),
    CONSTRAINT ledger_checkpoint_range CHECK (from_position >= 1 AND to_position >= from_position)
);

-- The archival writer needs INSERT and UPDATE (the upsert that extends an
-- archive) and the verifier needs SELECT. It must never gain DELETE or
-- UPDATE on ledger_entries: a checkpoint is recorded evidence, not a lever.
GRANT SELECT, INSERT, UPDATE ON are_ledger.ledger_checkpoints TO ledger_app;
