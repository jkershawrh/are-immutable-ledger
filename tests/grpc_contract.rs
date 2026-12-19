use std::sync::Arc;

use are_immutable_ledger::config::AppConfig;
use are_immutable_ledger::crypto::ENTRY_HASH_VERSION;
use are_immutable_ledger::grpc::pb::immutable_ledger_service_client::ImmutableLedgerServiceClient;
use are_immutable_ledger::grpc::{pb, ImmutableLedgerGrpc};
use are_immutable_ledger::repository::InMemoryLedgerRepository;
use are_immutable_ledger::service::{ImmutableLedgerService, NoopEventPublisher};
use tonic::transport::Server;

fn config() -> Arc<AppConfig> {
    Arc::new(AppConfig {
        grpc_port: 9092,
        health_port: 8080,
        metrics_port: 8083,
        max_content_size_bytes: 1_048_576,
        db_connection_string: "postgres://local/test".to_string(),
        outbox_http_endpoint: None,
        outbox_http_bearer_token: None,
        outbox_http_timeout_seconds: 10,
        genesis_hash_input: "ARE_LEDGER_GENESIS".to_string(),
        pool_max_size: 16,
        chain_max_retries: 10,
        chain_halt_recovery_seconds: 60,
        outbox_max_retries: 10,
        outbox_pending_ttl_seconds: 1_209_600,
        outbox_failed_ttl_seconds: 2_592_000,
        outbox_sweep_interval_seconds: 3_600,
        outbox_sweep_batch_limit: 10_000,
        verify_interval_seconds: 0,
        verify_max_entries_per_chain: 10_000,
        api_token: None,
        shutdown_token: None,
    })
}

#[tokio::test]
async fn ig006_grpc_contract_smoke() {
    let service = Arc::new(ImmutableLedgerService::new(
        Arc::new(InMemoryLedgerRepository::default()),
        Arc::new(NoopEventPublisher),
        config(),
    ));
    let grpc = ImmutableLedgerGrpc::new(service);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(
                pb::immutable_ledger_service_server::ImmutableLedgerServiceServer::new(grpc),
            )
            .serve_with_incoming(incoming)
            .await
            .expect("serve");
    });

    let mut client = ImmutableLedgerServiceClient::connect(format!("http://{}", addr))
        .await
        .expect("connect");
    let write = client
        .write_entry(pb::WriteEntryRequest {
            entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
            agent_id: "agent-x".to_string(),
            content: b"payload".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "ARE-FOUNDATION-PROOF".to_string(),
            correlation_id: String::new(),
            idempotency_key: "grpc-smoke".to_string(),
            input_hash: String::new(),
            writer_signature: Vec::new(),
            signer_key_reference: String::new(),
            attestation_report: Vec::new(),
        })
        .await
        .expect("write")
        .into_inner();
    assert_eq!(write.hash_version, ENTRY_HASH_VERSION);
    let get = client
        .get_entry(pb::GetEntryRequest {
            entry_id: write.entry_id.clone(),
        })
        .await
        .expect("get")
        .into_inner();
    assert_eq!(
        get.entry.as_ref().map(|entry| entry.hash_version.as_str()),
        Some(ENTRY_HASH_VERSION)
    );

    let verify = client
        .verify_entry(pb::VerifyEntryRequest {
            entry_id: write.entry_id,
        })
        .await
        .expect("verify")
        .into_inner();
    assert!(verify.hash_valid);
    assert!(verify.chain_link_valid);

    let query = client
        .query_entries(pb::QueryEntriesRequest {
            entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
            agent_id: String::new(),
            source_id: String::new(),
            correlation_id: String::new(),
            from_ts: 0,
            to_ts: 0,
            page_size: 10,
            page_token: String::new(),
            include_total_count: true,
            order: String::new(),
            omit_content: false,
        })
        .await
        .expect("query")
        .into_inner();
    assert_eq!(query.total_count, Some(1));
    assert_eq!(query.entries.len(), 1);
    assert_eq!(query.entries[0].hash_version, ENTRY_HASH_VERSION);

    let chain_tip = client
        .get_chain_tip(pb::GetChainTipRequest {
            entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
        })
        .await
        .expect("tip")
        .into_inner();
    assert!(!chain_tip.entry_id.is_empty());
    assert_eq!(chain_tip.hash_version, ENTRY_HASH_VERSION);

    let chain_verify = client
        .verify_chain(pb::VerifyChainRequest {
            entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
            start_entry_id: String::new(),
            end_entry_id: String::new(),
        })
        .await
        .expect("verify chain")
        .into_inner();
    assert!(chain_verify.chain_valid);

    let not_found = client
        .get_entry(pb::GetEntryRequest {
            entry_id: "11111111-1111-1111-1111-111111111111".to_string(),
        })
        .await;
    assert!(not_found.is_err());

    server.abort();
}
