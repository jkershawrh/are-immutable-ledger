//! Regression test for the `total_count` budget and its degradation path.
//!
//! This test needs a live PostgreSQL 16 with `pg_stat_statements` preloaded.
//! It is skipped unless `ARE_LEDGER_TEST_DATABASE_URL` is set, so a plain
//! `cargo test` stays offline. To run it against a throwaway database:
//!
//! ```bash
//! docker run -d --name ledger-probe \
//!   -e POSTGRES_PASSWORD=probe -e POSTGRES_DB=are_ledger -p 55432:5432 \
//!   postgres:16-alpine \
//!   -c shared_preload_libraries=pg_stat_statements -c pg_stat_statements.max=10000
//! docker exec ledger-probe psql -U postgres -d are_ledger -c "CREATE EXTENSION pg_stat_statements"
//! for f in $(ls migrations/*.sql | sort); do
//!   docker exec -i ledger-probe psql -U postgres -d are_ledger -q < "$f"
//! done
//! ARE_LEDGER_TEST_DATABASE_URL=postgres://postgres:probe@127.0.0.1:55432/are_ledger?sslmode=disable \
//!   cargo test --test query_count_budget -- --nocapture
//! ```
//!
//! The assertions are deliberately not wall-clock based. On this fixture the
//! uncounted page costs 69–669 ms (see `idx_ledger_written_ts` and the deep
//! offset below) and the count costs 923 ms — too close to separate reliably
//! by timing on a laptop. `pg_stat_statements` can prove the stronger claim
//! directly: the count is *never executed* unless it was asked for.
//!
//! What it establishes:
//!
//! 1. An uncounted page executes no `COUNT(*)` at all, and returns rows.
//! 2. Asking for the count executes it exactly once and returns it.
//! 3. A count that cannot finish inside its budget degrades to "not counted"
//!    without failing the page — absence is neither an error nor a zero.
//! 4. A statement the database cancels surfaces as `RepositoryError::Timeout`,
//!    not `RepositoryError::Unavailable`, which is what made clients retry a
//!    query that could never finish.


use are_immutable_ledger::repository::{
    EntryQuery, LedgerRepository, PostgresLedgerRepository,
};

const ROWS: i64 = 2_000_000;
/// Marks the count statement out from the page statement in
/// `pg_stat_statements.query`.
const COUNT_MARKER: &str = "COUNT(*)::BIGINT AS total_count";

fn database_url() -> Option<String> {
    let url = std::env::var("ARE_LEDGER_TEST_DATABASE_URL").ok()?;
    if url.trim().is_empty() {
        return None;
    }
    Some(url)
}

fn pool_for(url: &str) -> deadpool_postgres::Pool {
    let pg_config: tokio_postgres::Config = url.parse().expect("parse database url");
    let tls = are_immutable_ledger::tls::make_pg_tls(url).expect("configure postgres TLS");
    deadpool_postgres::Pool::builder(deadpool_postgres::Manager::new(pg_config, tls))
        .max_size(4)
        .build()
        .expect("build pool")
}

/// How many times the count statement has been executed since the last reset.
async fn count_executions(client: &deadpool_postgres::Client) -> i64 {
    client
        .query_one(
            "SELECT COALESCE(SUM(calls), 0)::BIGINT AS n
             FROM pg_stat_statements
             WHERE query LIKE '%' || $1 || '%'",
            &[&COUNT_MARKER],
        )
        .await
        .expect("read pg_stat_statements")
        .get("n")
}

async fn reset_statements(client: &deadpool_postgres::Client) {
    client
        .query_one("SELECT pg_stat_statements_reset()", &[])
        .await
        .expect("reset pg_stat_statements");
}

async fn page_query(repo: &PostgresLedgerRepository, counted: bool) -> QueryOutcome {
    match repo
        .query_entries(EntryQuery {
            entry_type_prefix: Some("probe.count".to_string()),
            limit: 3,
            offset: 0,
            include_total_count: counted,
            ..Default::default()
        })
        .await
    {
        Ok(result) => QueryOutcome::Ok(result.entries.len(), result.total_count),
        Err(err) => QueryOutcome::Err(format!("{err:?}")),
    }
}

#[derive(Debug)]
enum QueryOutcome {
    Ok(usize, Option<i64>),
    Err(String),
}

/// One test function on purpose: it mutates process-wide environment variables
/// and the database's own `statement_timeout`, and separate `#[test]`
/// functions run concurrently.
#[tokio::test]
async fn total_count_is_opt_in_bounded_and_never_fails_the_page() {
    let Some(url) = database_url() else {
        eprintln!("skipping: ARE_LEDGER_TEST_DATABASE_URL is not set");
        return;
    };

    // --- fixture -------------------------------------------------------------
    // The database-level budget is cleared first: a previous run leaves it at
    // 1 ms, which would cancel the seed itself.
    {
        let bootstrap = pool_for(&url);
        let c = bootstrap.get().await.expect("acquire");
        c.batch_execute("ALTER DATABASE are_ledger SET statement_timeout = 0")
            .await
            .expect("clear database statement_timeout");
        bootstrap.close();
    }

    let setup = pool_for(&url);
    {
        let c = setup.get().await.expect("acquire");
        let present: i64 = c
            .query_one(
                "SELECT COUNT(*)::BIGINT AS n FROM are_ledger.ledger_entries
                 WHERE entry_type = 'probe.count'",
                &[],
            )
            .await
            .expect("count fixture")
            .get("n");
        if present < ROWS {
            c.batch_execute(&format!(
                "INSERT INTO are_ledger.ledger_entries (
                     entry_id, entry_type, agent_id, content, content_type, source_id,
                     correlation_id, idempotency_key, input_hash, writer_signature,
                     signer_key_reference, attestation_report, hash_version, entry_hash,
                     previous_hash, chain_position, written_ts
                 )
                 SELECT md5('probe-' || g::text)::uuid, 'probe.count', 'agent-probe',
                        '\\x00'::bytea, 'application/json', 'probe-source', NULL, NULL,
                        NULL, NULL, NULL, NULL, 'ARE_LEDGER_ENTRY_HASH_V3',
                        md5(g::text), md5((g - 1)::text), g, to_timestamp(1700000000 + g)
                 FROM generate_series(1, {rows}) AS g
                 ON CONFLICT DO NOTHING",
                rows = ROWS
            ))
            .await
            .expect("seed rows");
            c.batch_execute("ANALYZE are_ledger.ledger_entries")
                .await
                .expect("analyze fixture");
        }
    }

    // A measured baseline, printed but not asserted: how long the count the
    // ledger used to run on every page actually takes here.
    let count_cost = {
        let c = setup.get().await.expect("acquire");
        let started = std::time::Instant::now();
        let n: i64 = c
            .query_one(
                "SELECT COUNT(*)::BIGINT AS n FROM are_ledger.ledger_entries
                 WHERE entry_type LIKE 'probe.count%'",
                &[],
            )
            .await
            .expect("baseline count")
            .get("n");
        assert_eq!(n, ROWS);
        started.elapsed()
    };
    eprintln!("baseline: COUNT(*) over {ROWS} rows took {count_cost:?}");

    let pool = pool_for(&url);
    let repo = PostgresLedgerRepository::new(pool.clone());
    let client = pool.get().await.expect("acquire");

    // --- 1. no count unless asked for ---------------------------------------
    std::env::remove_var("ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS");
    reset_statements(&client).await;
    let uncounted = page_query(&repo, false).await;
    let calls_after_uncounted = count_executions(&client).await;
    eprintln!(
        "uncounted page: {uncounted:?}; COUNT executions: {calls_after_uncounted}"
    );
    assert_eq!(
        calls_after_uncounted, 0,
        "an unrequested total_count must not execute a COUNT at all"
    );
    match uncounted {
        QueryOutcome::Ok(rows, total) => {
            assert_eq!(rows, 3, "the page itself must still be produced");
            assert_eq!(total, None, "an unrequested count is absent, not zero");
        }
        QueryOutcome::Err(err) => panic!("uncounted page failed: {err}"),
    }

    // --- 2. counting is possible on request ---------------------------------
    reset_statements(&client).await;
    let counted = page_query(&repo, true).await;
    let calls_after_counted = count_executions(&client).await;
    eprintln!("counted page: {counted:?}; COUNT executions: {calls_after_counted}");
    assert_eq!(
        calls_after_counted, 1,
        "an opt-in total_count must execute the count exactly once"
    );
    match counted {
        QueryOutcome::Ok(rows, total) => {
            assert_eq!(rows, 3);
            assert_eq!(total, Some(ROWS));
        }
        QueryOutcome::Err(err) => panic!("counted page failed: {err}"),
    }

    // --- 3. a count that misses its budget degrades, it does not fail -------
    // 1 ms cannot cover a scan of two million rows, so the statement is
    // cancelled by the repository's own SET LOCAL budget every time.
    std::env::set_var("ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS", "1");
    let degraded = page_query(&repo, true).await;
    std::env::remove_var("ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS");
    eprintln!("degraded budget: {degraded:?}");
    match degraded {
        QueryOutcome::Ok(rows, total) => {
            assert_eq!(rows, 3, "a slow count must not cost the caller the page");
            assert_eq!(total, None, "\"not counted\" must never be reported as 0");
        }
        QueryOutcome::Err(err) => {
            panic!("a slow total_count failed the whole page instead of degrading: {err}")
        }
    }

    // --- 4. a cancelled statement is a timeout, not an outage --------------
    // The uncounted page has nowhere to degrade to. Give the database a 1 ms
    // budget of its own: the page statement needs tens of milliseconds, so it
    // is cancelled, and the error must say so.
    {
        let c = pool.get().await.expect("acquire");
        c.batch_execute("ALTER DATABASE are_ledger SET statement_timeout = '1ms'")
            .await
            .expect("set database statement_timeout");
    }
    pool.close();

    // ALTER DATABASE only reaches new sessions, so build a fresh pool.
    let cancelling_pool = pool_for(&url);
    let cancelling_repo = PostgresLedgerRepository::new(cancelling_pool.clone());
    {
        let c = cancelling_pool.get().await.expect("acquire");
        let in_effect: String = c
            .query_one("SHOW statement_timeout", &[])
            .await
            .expect("show statement_timeout")
            .get(0);
        assert_eq!(
            in_effect, "1ms",
            "the pool must be seeing the database-level budget, otherwise \
             this case tests nothing"
        );
    }
    match page_query(&cancelling_repo, false).await {
        QueryOutcome::Err(err) if err.contains("Timeout") => {
            eprintln!("cancelled page reported as Timeout: {err}");
        }
        QueryOutcome::Err(err) => panic!(
            "a statement the database cancelled must be RepositoryError::Timeout, \
             got: {err}"
        ),
        QueryOutcome::Ok(rows, _) => panic!(
            "{rows} rows came back under a 1 ms database budget; the case is not \
             being exercised (raise ROWS)"
        ),
    }

    // --- restore -----------------------------------------------------------
    {
        let c = cancelling_pool.get().await.expect("acquire");
        c.batch_execute("ALTER DATABASE are_ledger SET statement_timeout = 0")
            .await
            .expect("restore database statement_timeout");
        reset_statements(&c).await;
    }
    cancelling_pool.close();
}
