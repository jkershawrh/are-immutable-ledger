//! Verified checkpoint export against a live database.
//!
//! Skipped unless `ARE_LEDGER_TEST_DATABASE_URL` is set; see
//! tests/query_count_budget.rs for the container recipe this reuses:
//!
//!   docker run -d --name ledger-probe -e POSTGRES_PASSWORD=probe \
//!     -e POSTGRES_DB=are_ledger -p 55432:5432 docker.io/library/postgres:16-alpine
//!   # apply migrations/0*.sql as the container superuser, then:
//!   ARE_LEDGER_TEST_DATABASE_URL=postgres://postgres:probe@127.0.0.1:55432/are_ledger?sslmode=disable \
//!     cargo test --test archive_export -- --nocapture

use std::sync::Arc;

use are_immutable_ledger::archive::{export_chain, genesis_hash};
use are_immutable_ledger::config::AppConfig;
use are_immutable_ledger::repository::{LedgerRepository, PostgresLedgerRepository};
use are_immutable_ledger::service::{ImmutableLedgerService, NoopEventPublisher, WriteEntryInput};
use are_immutable_ledger::tls::make_pg_tls;

// The service's own NoopEventPublisher: an export test must not require
// outbox delivery.

async fn connect(url: &str) -> anyhow::Result<PostgresLedgerRepository> {
    let pg_config: tokio_postgres::Config = url.parse()?;
    let tls = make_pg_tls(url)?;
    let pool = deadpool_postgres::Pool::builder(deadpool_postgres::Manager::new(pg_config, tls))
        .max_size(4)
        .build()?;
    Ok(PostgresLedgerRepository::new(pool))
}

fn test_config() -> AppConfig {
    AppConfig {
        grpc_port: 9092,
        health_port: 8080,
        metrics_port: 8083,
        max_content_size_bytes: 1_048_576,
        db_connection_string: String::new(),
        outbox_http_endpoint: None,
        outbox_http_bearer_token: None,
        outbox_http_timeout_seconds: 10,
        genesis_hash_input: "ARE_LEDGER_GENESIS".to_string(),
        pool_max_size: 4,
        chain_max_retries: 10,
        chain_halt_recovery_seconds: 60,
        outbox_max_retries: 10,
        outbox_pending_ttl_seconds: 1_209_600,
        outbox_failed_ttl_seconds: 2_592_000,
        outbox_sweep_interval_seconds: 0,
        outbox_sweep_batch_limit: 10_000,
        verify_interval_seconds: 0,
        verify_max_entries_per_chain: 10_000,
        api_token: None,
        shutdown_token: None,
    }
}

#[tokio::test]
async fn export_verifies_a_service_written_chain_and_detects_tampering() {
    let Ok(url) = std::env::var("ARE_LEDGER_TEST_DATABASE_URL") else {
        eprintln!("skipping: ARE_LEDGER_TEST_DATABASE_URL is not set");
        return;
    };
    let repo = connect(&url).await.expect("connect");
    let service = ImmutableLedgerService::new(
        Arc::new(connect(&url).await.expect("reconnect")),
        Arc::new(NoopEventPublisher),
        Arc::new(test_config()),
    );
    let chain = format!("archive.test.{}", uuid::Uuid::new_v4().simple());
    let out = std::env::temp_dir().join(format!("ledger-archive-test-{}", uuid::Uuid::new_v4()));

    // 1. Write a real chain through the service: canonical hashes, anchors.
    let mut last = None;
    for index in 0..3 {
        let written = service
            .write_entry(WriteEntryInput {
                entry_type: chain.clone(),
                agent_id: "archive-test".to_string(),
                content: format!("{{\"seq\": {index}}}").into_bytes(),
                content_type: "application/json".to_string(),
                source_id: "test".to_string(),
                correlation_id: None,
                idempotency_key: Some(format!("{chain}-{index}")),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");
        last = Some(written);
    }
    let last = last.expect("wrote entries");

    // 2. Export and verify the intact chain.
    let genesis = genesis_hash();
    let report = export_chain(&repo, &chain, None, None, &genesis, &out)
        .await
        .expect("export");
    assert!(
        report.verified,
        "intact chain must verify: {}",
        report.failure_reason
    );
    assert_eq!(report.rows, 3);
    assert_eq!(report.from_position, 1);
    assert_eq!(report.to_position, 3);
    assert_eq!(
        report.last_entry_hash.as_deref(),
        Some(last.entry_hash.as_str())
    );
    let jsonl = std::fs::read_to_string(&report.file).expect("export file");
    let lines: Vec<&str> = jsonl.lines().collect();
    assert_eq!(lines.len(), 3);
    for line in &lines {
        let entry: serde_json::Value = serde_json::from_str(line).expect("jsonl line");
        assert!(entry["entry_hash"].as_str().is_some_and(|h| !h.is_empty()));
        assert!(entry["content_b64"].as_str().is_some());
    }

    // 3. Corrupt one stored hash and confirm the export refuses to verify.
    let pg_config: tokio_postgres::Config = url.parse().unwrap();
    let tls = make_pg_tls(&url).unwrap();
    let (client, connection) = tokio_postgres::connect(&url, tls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let _ = pg_config; // config parsed above for clarity; connect takes the URL
    let updated = client
        .execute(
            "UPDATE are_ledger.ledger_entries SET entry_hash = 'tampered' \
             WHERE entry_type = $1 AND chain_position = 2",
            &[&chain],
        )
        .await
        .expect("tamper");
    assert_eq!(updated, 1, "tamper row");

    let report2 = export_chain(&repo, &chain, None, None, &genesis, &out)
        .await
        .expect("export after tamper");
    assert!(!report2.verified, "tampered chain must not verify");
    assert!(report2.failure_reason.contains("position 2"));

    // 4. Clean up the test chain so the probe database stays reusable.
    client
        .execute(
            "DELETE FROM are_ledger.ledger_entries WHERE entry_type = $1",
            &[&chain],
        )
        .await
        .expect("cleanup entries");
    client
        .execute(
            "DELETE FROM are_ledger.ledger_chain_tips WHERE entry_type = $1",
            &[&chain],
        )
        .await
        .expect("cleanup tips");
    std::fs::remove_dir_all(&out).ok();
}
