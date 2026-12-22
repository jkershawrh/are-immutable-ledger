use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::repository::LedgerRepository;
use crate::service::{EventPublisher, ImmutableLedgerService};

#[derive(Debug, Clone, Serialize)]
pub struct VerificationStatus {
    pub all_valid: bool,
    pub chains_checked: usize,
    pub last_run: DateTime<Utc>,
    pub duration_ms: u64,
    pub chain_results: Vec<ChainResult>,
    /// Which verification produced this status: `"tips"` is the bounded
    /// startup pass that checks each chain's anchored tip entry only;
    /// `"recent"` is the periodic full pass over the recent window. A
    /// tips-scoped status is a preliminary signal published within
    /// milliseconds of startup so readiness has *some* verified basis;
    /// the recent-scoped pass replaces it on its own cadence.
    pub scope: &'static str,
    /// Set when the verifier could not do its job at all (for example, the
    /// chain enumeration query failed). `all_valid` is false in that case:
    /// an unverified ledger must never report a green checkmark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChainResult {
    pub entry_type: String,
    pub valid: bool,
    pub entries_checked: i64,
    pub failure_reason: String,
}

pub type SharedVerificationStatus = Arc<RwLock<Option<VerificationStatus>>>;

pub fn spawn_background_verifier<R, P>(
    service: Arc<ImmutableLedgerService<R, P>>,
    status: SharedVerificationStatus,
    interval: Duration,
    max_entries_per_chain: i64,
) where
    R: LedgerRepository + 'static,
    P: EventPublisher + 'static,
{
    tokio::spawn(async move {
        // Bounded startup pass first: one anchored-tip check per chain,
        // milliseconds, so readiness never green-lights an entirely
        // unverified ledger. A chain without a persisted anchor reports
        // invalid here and is resolved by the full pass below.
        let start = std::time::Instant::now();
        let (chain_results, error) = run_tips_verification(&service).await;
        publish_verification(
            &status,
            VerificationStatus {
                all_valid: error.is_none() && chain_results.iter().all(|r| r.valid),
                chains_checked: chain_results.len(),
                last_run: Utc::now(),
                duration_ms: start.elapsed().as_millis() as u64,
                chain_results,
                scope: "tips",
                error,
            },
        )
        .await;
        loop {
            let start = std::time::Instant::now();
            let (chain_results, error) = run_verification(&service, max_entries_per_chain).await;
            // Fail closed: an empty result set only means "valid" when the
            // enumeration itself succeeded (a genuinely empty ledger).
            let all_valid = error.is_none() && chain_results.iter().all(|r| r.valid);
            let verification = VerificationStatus {
                all_valid,
                chains_checked: chain_results.len(),
                last_run: Utc::now(),
                duration_ms: start.elapsed().as_millis() as u64,
                chain_results,
                scope: "recent",
                error,
            };

            publish_verification(&status, verification).await;
            tokio::time::sleep(interval).await;
        }
    });
}

/// Publish one verification status, keeping the metrics and log lines in
/// step with the loop's own publishing.
async fn publish_verification(status: &SharedVerificationStatus, verification: VerificationStatus) {
    crate::metrics::VERIFIER_CHAINS_CHECKED.set(verification.chains_checked as i64);
    if verification.all_valid {
        crate::metrics::CHAIN_INTEGRITY_VALID.set(1);
        info!(
            chains = verification.chains_checked,
            scope = verification.scope,
            "verification passed"
        );
    } else {
        crate::metrics::CHAIN_INTEGRITY_VALID.set(0);
        warn!(
            chains = verification.chains_checked,
            scope = verification.scope,
            error = verification.error.as_deref().unwrap_or_default(),
            "verification found invalid chain(s) or could not run"
        );
    }
    *status.write().await = Some(verification);
}

async fn run_tips_verification<R: LedgerRepository + 'static, P: EventPublisher + 'static>(
    service: &ImmutableLedgerService<R, P>,
) -> (Vec<ChainResult>, Option<String>) {
    let entry_types = match service.get_distinct_entry_types().await {
        Ok(types) => types,
        Err(e) => {
            warn!("tips verification failed to get entry types: {e}");
            return (Vec::new(), Some(format!("failed to get entry types: {e}")));
        }
    };
    let mut results = Vec::with_capacity(entry_types.len());
    for entry_type in entry_types {
        let result = match service.verify_chain_tip(&entry_type).await {
            Ok(output) => ChainResult {
                entry_type,
                valid: output.chain_valid,
                entries_checked: output.entries_checked,
                failure_reason: output.failure_reason,
            },
            Err(e) => ChainResult {
                entry_type,
                valid: false,
                entries_checked: 0,
                failure_reason: format!("{e}"),
            },
        };
        results.push(result);
    }
    (results, None)
}

async fn run_verification<R: LedgerRepository + 'static, P: EventPublisher + 'static>(
    service: &ImmutableLedgerService<R, P>,
    max_entries_per_chain: i64,
) -> (Vec<ChainResult>, Option<String>) {
    let entry_types = match service.get_distinct_entry_types().await {
        Ok(types) => types,
        Err(e) => {
            // Do not swallow this into an empty, vacuously-valid result: a
            // ledger whose chains cannot even be enumerated is unverifiable,
            // and unverifiable must never read as valid.
            warn!("background verifier failed to get entry types: {e}");
            return (Vec::new(), Some(format!("failed to get entry types: {e}")));
        }
    };
    let mut results = Vec::with_capacity(entry_types.len());
    for entry_type in entry_types {
        let result = match service
            .verify_recent_chain(&entry_type, max_entries_per_chain)
            .await
        {
            Ok(output) => ChainResult {
                entry_type,
                valid: output.chain_valid,
                entries_checked: output.entries_checked,
                failure_reason: output.failure_reason,
            },
            Err(e) => ChainResult {
                entry_type,
                valid: false,
                entries_checked: 0,
                failure_reason: format!("{e}"),
            },
        };
        results.push(result);
    }
    (results, None)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use uuid::Uuid;

    use super::run_verification;
    use crate::config::AppConfig;
    use crate::repository::{
        ChainCheckpoint, ChainTip, ChainTipAnchor, EntryQuery, EntryWriteInput, LedgerEntryRecord,
        LedgerRepository, OutboxRecord, QueryResult, RepositoryError, WriteResult,
    };
    use crate::service::{ImmutableLedgerService, NoopEventPublisher};

    /// A repository whose every operation fails, mirroring a database that is
    /// unreachable or timing out under load. The verifier must report that as
    /// a failure, never as a green checkmark.
    struct UnavailableRepository;

    #[async_trait]
    impl LedgerRepository for UnavailableRepository {
        async fn write_entry_with_outbox(
            &self,
            _input: EntryWriteInput,
        ) -> Result<WriteResult, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_entry(&self, _entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn query_entries(&self, _query: EntryQuery) -> Result<QueryResult, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_chain_tip(&self, _entry_type: &str) -> Result<ChainTip, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_chain_tip_anchor(
            &self,
            _entry_type: &str,
        ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn record_checkpoint(
            &self,
            _checkpoint: &ChainCheckpoint,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn get_checkpoint(
            &self,
            _entry_type: &str,
        ) -> Result<Option<ChainCheckpoint>, RepositoryError> {
            Ok(None)
        }
        async fn get_entries_by_type_paged(
            &self,
            _entry_type: &str,
            _after_position: i64,
            _limit: i64,
        ) -> Result<Vec<LedgerEntryRecord>, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn find_idempotent(
            &self,
            _entry_type: &str,
            _idempotency_key: &str,
        ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_entry_by_hash(
            &self,
            _entry_type: &str,
            _entry_hash: &str,
        ) -> Result<LedgerEntryRecord, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn mark_outbox_delivered(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn increment_outbox_attempt(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn mark_outbox_failed(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn expire_stale_pending_outbox(
            &self,
            _created_before_seconds: f64,
            _limit: i64,
        ) -> Result<u64, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn purge_failed_outbox(
            &self,
            _created_before_seconds: f64,
            _limit: i64,
        ) -> Result<u64, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
    }

    fn test_config() -> Arc<AppConfig> {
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
    async fn verification_fails_closed_when_chain_enumeration_fails() {
        let service = ImmutableLedgerService::new(
            Arc::new(UnavailableRepository),
            Arc::new(NoopEventPublisher),
            test_config(),
        );

        let (results, error) = run_verification(&service, 10_000).await;
        assert!(results.is_empty());

        // Fail closed: no chains were checked, so all_valid must be false.
        let all_valid = error.is_none() && results.iter().all(|r| r.valid);
        assert!(!all_valid);

        let error = error.expect("enumeration failure must surface as an error");
        assert!(error.contains("failed to get entry types"));
    }
}
