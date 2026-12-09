-- Harden the ledger database roles. Run as a PostgreSQL superuser (or the
-- bootstrap owner) on the target database, e.g.:
--
--   psql "$ADMIN_DATABASE_URL" -f deploy/harden-roles.sql
--
-- Problem this solves: the bootstrap role created by the platform image
-- (POSTGRESQL_USER=ledger, or compose's POSTGRES_USER) owns the ledger
-- tables and therefore holds UPDATE/DELETE/TRUNCATE on them. The
-- application role (ledger_app) is already restricted to INSERT+SELECT,
-- and the service refuses to start if that role could UPDATE or DELETE —
-- but anyone holding the bootstrap credential can tamper with entries
-- directly, and the credential typically lives in the same namespace or
-- compose file as the application secret.
--
-- After this script:
--   * ledger_owner (NOLOGIN) owns the schema and tables. It exists purely
--     to hold ownership so no login role can silently rewrite entries.
--   * The bootstrap role (`ledger`) can SET ROLE to ledger_owner for
--     break-glass DDL (migrations), but by default has SELECT-only access
--     to ledger_entries for inspection.
--   * ledger_app keeps exactly the privileges the service needs:
--     INSERT+SELECT on ledger_entries, and INSERT+SELECT+UPDATE on
--     ledger_chain_tips and ledger_write_outbox (anchor and outbox
--     maintenance happen inside the write transaction).
--
-- The service's startup permission check still applies: if any role the
-- service connects as gains UPDATE/DELETE on ledger_entries, it refuses
-- to start.
--
-- Idempotent: safe to re-run. Adjust role names if your deployment uses
-- different ones.

BEGIN;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'ledger_owner') THEN
        CREATE ROLE ledger_owner NOLOGIN;
    END IF;
END $$;

-- Break-glass path for migrations: the bootstrap role may escalate to the
-- owner explicitly (SET ROLE ledger_owner) but never inherits its rights.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'ledger') THEN
        IF NOT EXISTS (
            SELECT 1 FROM pg_auth_members m
            JOIN pg_roles g ON g.oid = m.roleid
            JOIN pg_roles r ON r.oid = m.member
            WHERE g.rolname = 'ledger_owner' AND r.rolname = 'ledger'
        ) THEN
            GRANT ledger_owner TO ledger WITH SET TRUE;
        END IF;
    END IF;
END $$;

ALTER SCHEMA are_ledger OWNER TO ledger_owner;
ALTER TABLE are_ledger.ledger_entries OWNER TO ledger_owner;
ALTER TABLE are_ledger.ledger_chain_tips OWNER TO ledger_owner;
ALTER TABLE are_ledger.ledger_write_outbox OWNER TO ledger_owner;

-- Future objects created by migrations running as ledger_owner stay
-- readable/writable by the application role without extra grants.
ALTER DEFAULT PRIVILEGES FOR ROLE ledger_owner IN SCHEMA are_ledger
    GRANT INSERT, SELECT, UPDATE ON TABLES TO ledger_app;

-- Demote the bootstrap role to inspection-only on ledger data.
REVOKE ALL ON are_ledger.ledger_entries FROM ledger;
REVOKE ALL ON are_ledger.ledger_chain_tips FROM ledger;
REVOKE ALL ON are_ledger.ledger_write_outbox FROM ledger;
GRANT USAGE ON SCHEMA are_ledger TO ledger;
GRANT SELECT ON are_ledger.ledger_entries TO ledger;
GRANT SELECT ON are_ledger.ledger_chain_tips TO ledger;
GRANT SELECT ON are_ledger.ledger_write_outbox TO ledger;

-- Pin the application role to exactly what the service needs.
GRANT USAGE ON SCHEMA are_ledger TO ledger_app;
GRANT INSERT, SELECT ON are_ledger.ledger_entries TO ledger_app;
GRANT INSERT, SELECT, UPDATE ON are_ledger.ledger_chain_tips TO ledger_app;
GRANT INSERT, SELECT, UPDATE ON are_ledger.ledger_write_outbox TO ledger_app;
REVOKE UPDATE, DELETE, TRUNCATE ON are_ledger.ledger_entries FROM ledger_app;

COMMIT;
