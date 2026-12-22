use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::warn;
use uuid::Uuid;

use crate::config::AppConfig;
use crate::crypto::{canonical_entry_hash_for_version, sha256_hex, CanonicalEntryHashInput};
use crate::repository::{
    EntryQuery, EntryWriteInput, LedgerEntryRecord, LedgerRepository, OutboxRecord, RepositoryError,
};

#[derive(Debug, Clone)]
pub struct WriteEntryInput {
    pub entry_type: String,
    pub agent_id: String,
    pub content: Vec<u8>,
    pub content_type: String,
    pub source_id: String,
    pub correlation_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub input_hash: Option<String>,
    pub writer_signature: Option<Vec<u8>>,
    pub signer_key_reference: Option<String>,
    pub attestation_report: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct WriteEntryOutput {
    pub entry_id: Uuid,
    pub entry_hash: String,
    pub chain_position: i64,
    pub written_ts_ms: i64,
    pub hash_version: String,
}

#[derive(Debug, Clone)]
pub struct VerifyEntryOutput {
    pub entry_id: Uuid,
    pub hash_valid: bool,
    pub chain_link_valid: bool,
    pub failure_reason: String,
}

#[derive(Debug, Clone)]
pub struct VerifyChainOutput {
    pub chain_valid: bool,
    pub entries_checked: i64,
    pub first_invalid_entry_id: Option<Uuid>,
    pub failure_reason: String,
}

#[derive(Debug, Clone)]
pub struct ProofReceiptOutput {
    pub entry_hash: String,
    pub entry_type: String,
    pub chain_position: i64,
    pub written_ts_ms: i64,
    pub entry_id: Uuid,
    pub input_hash: String,
    pub writer_signature: Vec<u8>,
    pub signer_key_reference: String,
    pub attestation_report: Vec<u8>,
    pub hash_version: String,
}

#[derive(Debug, Clone)]
pub struct VerifyProofOutput {
    pub valid: bool,
    pub entry_type: String,
    pub agent_id: String,
    pub written_ts_ms: i64,
    pub chain_position: i64,
    pub failure_reason: String,
    pub source_id: String,
    pub correlation_id: String,
    pub content_type: String,
    pub input_hash: String,
    pub writer_signature: Vec<u8>,
    pub signer_key_reference: String,
    pub attestation_report: Vec<u8>,
    pub hash_version: String,
}

#[derive(Debug, Clone, Default)]
pub struct QueryEntriesInput {
    pub entry_type: Option<String>,
    pub agent_id: Option<String>,
    pub source_id: Option<String>,
    pub correlation_id: Option<String>,
    pub from_ts: Option<i64>,
    pub to_ts: Option<i64>,
    pub page_size: i32,
    pub page_token: Option<String>,
    /// Opt in to the filtered COUNT. Off by default: it is the expensive half
    /// of the query and no current consumer reads it.
    pub include_total_count: bool,
    /// Sort direction: `Asc` (default) keeps the backward-compatible
    /// oldest-first order; `Desc` returns recent entries first.
    pub order: crate::repository::QueryOrder,
    /// When true the page's entries carry empty content.
    pub omit_content: bool,
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("not found")]
    NotFound,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("unavailable")]
    Unavailable,
    /// A query the ledger accepted but could not finish inside its own
    /// budget. Distinct from `Unavailable`: the ledger is up and will answer
    /// smaller questions.
    #[error("query exceeded its time budget: {0}")]
    Timeout(String),
    #[error("internal: {0}")]
    Internal(String),
}

#[async_trait]
pub trait EventPublisher: Send + Sync {
    fn is_enabled(&self) -> bool {
        true
    }

    async fn publish(&self, record: &OutboxRecord) -> Result<(), String>;
}

#[derive(Default, Clone)]
pub struct NoopEventPublisher;

#[async_trait]
impl EventPublisher for NoopEventPublisher {
    fn is_enabled(&self) -> bool {
        false
    }

    async fn publish(&self, _record: &OutboxRecord) -> Result<(), String> {
        Err("event publisher is not configured".to_string())
    }
}

#[derive(Clone)]
pub struct HttpEventPublisher {
    client: reqwest::Client,
    endpoint: Option<reqwest::Url>,
    bearer_token: Option<String>,
}

impl HttpEventPublisher {
    pub fn new(
        endpoint: Option<String>,
        bearer_token: Option<String>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let endpoint = endpoint
            .map(|value| {
                reqwest::Url::parse(value.trim())
                    .map_err(|err| format!("invalid outbox HTTP endpoint: {err}"))
            })
            .transpose()?;
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|err| format!("failed to create outbox HTTP client: {err}"))?;
        Ok(Self {
            client,
            endpoint,
            bearer_token,
        })
    }
}

#[async_trait]
impl EventPublisher for HttpEventPublisher {
    fn is_enabled(&self) -> bool {
        self.endpoint.is_some()
    }

    async fn publish(&self, record: &OutboxRecord) -> Result<(), String> {
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "event publisher is not configured".to_string())?;
        let mut request = self
            .client
            .post(endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", record.outbox_id.to_string())
            .header("X-Ledger-Entry-ID", record.entry_id.to_string())
            .body(record.payload.clone());
        if let Some(token) = &self.bearer_token {
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .map_err(|err| format!("outbox HTTP request failed: {err}"))?
            .error_for_status()
            .map_err(|err| format!("outbox HTTP endpoint rejected event: {err}"))?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct ImmutableLedgerService<R: LedgerRepository, P: EventPublisher> {
    repo: Arc<R>,
    publisher: Arc<P>,
    config: Arc<AppConfig>,
    chain_halted: Arc<RwLock<std::collections::HashMap<String, std::time::Instant>>>,
    /// Per-chain append serialization. The service is the sole writer for
    /// each chain; concurrent appends racing for the next chain position
    /// turn every collision into a ChainIntegrityViolation retry (and,
    /// under write bursts, into chain halts). Serializing per entry_type
    /// removes the contention while leaving different chains concurrent.
    chain_locks:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl<R: LedgerRepository + 'static, P: EventPublisher + 'static> ImmutableLedgerService<R, P> {
    pub fn new(repo: Arc<R>, publisher: Arc<P>, config: Arc<AppConfig>) -> Self {
        let service = Self {
            repo,
            publisher,
            config,
            chain_halted: Arc::new(RwLock::new(std::collections::HashMap::new())),
            chain_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        };
        if service.publisher.is_enabled() {
            service.start_outbox_processor();
        } else {
            warn!("event publisher disabled; new writes will not create outbox records");
        }
        service
    }

    fn start_outbox_processor(&self) {
        let repo = Arc::clone(&self.repo);
        let publisher = Arc::clone(&self.publisher);
        let max_retries = self.config.outbox_max_retries;
        tokio::spawn(async move {
            loop {
                let pending = match repo.pending_outbox().await {
                    Ok(v) => v,
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        continue;
                    }
                };
                for record in pending {
                    let attempt = record.attempt_count;
                    if publish_one(&*publisher, &repo, record, max_retries)
                        .await
                        .is_err()
                    {
                        crate::metrics::OUTBOX_PUBLISH_FAILURE_TOTAL.inc();
                        warn!(
                            attempt_count = attempt + 1,
                            max_retries, "failed to publish outbox record"
                        );
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    }

    pub async fn write_entry(
        &self,
        input: WriteEntryInput,
    ) -> Result<WriteEntryOutput, ServiceError> {
        let start = std::time::Instant::now();
        let out = self.write_entry_impl(input).await;
        crate::metrics::WRITE_DURATION.observe(start.elapsed().as_secs_f64());
        let label: &'static str = match &out {
            Ok(_) => "ok",
            Err(ServiceError::InvalidArgument(_)) => "invalid",
            Err(_) => "error",
        };
        crate::metrics::inc_write(label);
        out
    }

    async fn write_entry_impl(
        &self,
        input: WriteEntryInput,
    ) -> Result<WriteEntryOutput, ServiceError> {
        if input.entry_type.is_empty()
            || input.agent_id.is_empty()
            || input.content_type.is_empty()
            || input.source_id.is_empty()
        {
            return Err(ServiceError::InvalidArgument(
                "entry_type, agent_id, content_type and source_id are required".to_string(),
            ));
        }
        if input.content.len() > self.config.max_content_size_bytes {
            return Err(ServiceError::InvalidArgument(format!(
                "content exceeds max {} bytes",
                self.config.max_content_size_bytes
            )));
        }
        {
            let recovery = Duration::from_secs(self.config.chain_halt_recovery_seconds);
            let halted = self.chain_halted.read().await;
            if let Some(halted_at) = halted.get(&input.entry_type) {
                if halted_at.elapsed() < recovery {
                    return Err(ServiceError::Unavailable);
                }
                drop(halted);
                self.chain_halted.write().await.remove(&input.entry_type);
            }
        }
        if let Some(key) = &input.idempotency_key {
            if let Some(existing) = self
                .repo
                .find_idempotent(&input.entry_type, key)
                .await
                .map_err(map_repo)?
            {
                if !idempotent_request_matches(&existing, &input) {
                    return Err(ServiceError::AlreadyExists(
                        "idempotency_key already used with different entry content or metadata"
                            .to_string(),
                    ));
                }
                return Ok(WriteEntryOutput {
                    entry_id: existing.entry_id,
                    entry_hash: existing.entry_hash,
                    chain_position: existing.chain_position,
                    written_ts_ms: existing.written_ts.timestamp_millis(),
                    hash_version: existing.hash_version,
                });
            }
        }

        let max_retries = self.config.chain_max_retries;
        // Serialize appends per chain: the tip read and the entry write
        // happen under the chain's lock so no two in-flight appends can
        // compute the same next position.
        let chain_lock = {
            let mut locks = self.chain_locks.lock().expect("chain locks poisoned");
            locks
                .entry(input.entry_type.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _chain_guard = chain_lock.lock().await;
        for attempt in 0..max_retries {
            let previous_hash = match self.repo.get_chain_tip(&input.entry_type).await {
                Ok(tip) => tip.hash,
                Err(RepositoryError::NotFound) => {
                    sha256_hex(self.config.genesis_hash_input.as_bytes())
                }
                Err(err) => return Err(map_repo(err)),
            };
            let written_ts = Utc::now();

            match self
                .repo
                .write_entry_with_outbox(EntryWriteInput {
                    entry_type: input.entry_type.clone(),
                    agent_id: input.agent_id.clone(),
                    content: input.content.clone(),
                    content_type: input.content_type.clone(),
                    source_id: input.source_id.clone(),
                    correlation_id: input.correlation_id.clone(),
                    idempotency_key: input.idempotency_key.clone(),
                    input_hash: input.input_hash.clone(),
                    writer_signature: input.writer_signature.clone(),
                    signer_key_reference: input.signer_key_reference.clone(),
                    attestation_report: input.attestation_report.clone(),
                    previous_hash,
                    written_ts,
                    create_outbox: self.publisher.is_enabled(),
                })
                .await
            {
                Ok(result) => {
                    crate::metrics::CHAIN_INTEGRITY_RETRIES.observe(attempt as f64);
                    return Ok(WriteEntryOutput {
                        entry_id: result.entry.entry_id,
                        entry_hash: result.entry.entry_hash,
                        chain_position: result.entry.chain_position,
                        written_ts_ms: result.entry.written_ts.timestamp_millis(),
                        hash_version: result.entry.hash_version,
                    });
                }
                Err(RepositoryError::ChainIntegrityViolation) if attempt + 1 < max_retries => {
                    let backoff = Duration::from_millis(10 * 2u64.pow(attempt));
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                Err(RepositoryError::IdempotencyConflict) => {
                    if let Some(key) = &input.idempotency_key {
                        let existing = self
                            .repo
                            .find_idempotent(&input.entry_type, key)
                            .await
                            .map_err(map_repo)?
                            .ok_or(ServiceError::Unavailable)?;
                        if idempotent_request_matches(&existing, &input) {
                            return Ok(WriteEntryOutput {
                                entry_id: existing.entry_id,
                                entry_hash: existing.entry_hash,
                                chain_position: existing.chain_position,
                                written_ts_ms: existing.written_ts.timestamp_millis(),
                                hash_version: existing.hash_version,
                            });
                        }
                    }
                    return Err(ServiceError::AlreadyExists(
                        "idempotency_key already used with different entry content or metadata"
                            .to_string(),
                    ));
                }
                Err(RepositoryError::ChainIntegrityViolation) => {
                    self.chain_halted
                        .write()
                        .await
                        .insert(input.entry_type.clone(), std::time::Instant::now());
                    tracing::error!(
                        entry_type = %input.entry_type,
                        retries = max_retries,
                        recovery_seconds = self.config.chain_halt_recovery_seconds,
                        "chain halted after max retries, will auto-recover"
                    );
                    return Err(ServiceError::Internal(
                        "chain integrity violation".to_string(),
                    ));
                }
                Err(err) => return Err(map_repo(err)),
            }
        }
        Err(ServiceError::Internal(
            "chain integrity violation".to_string(),
        ))
    }

    pub async fn get_entry(&self, entry_id: Uuid) -> Result<LedgerEntryRecord, ServiceError> {
        self.repo.get_entry(entry_id).await.map_err(map_repo)
    }

    pub async fn query_entries(
        &self,
        query: QueryEntriesInput,
    ) -> Result<(Vec<LedgerEntryRecord>, Option<String>, Option<i64>), ServiceError> {
        let size = if query.page_size <= 0 {
            100
        } else if query.page_size > 1000 {
            1000
        } else {
            query.page_size
        } as usize;
        let offset = query
            .page_token
            .as_deref()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(0);
        // Ask for one row beyond the page. Its presence is what proves a next
        // page exists, so pagination no longer needs a COUNT over the whole
        // filtered range just to learn where the end is.
        let result = self
            .repo
            .query_entries(EntryQuery {
                entry_type_prefix: query.entry_type,
                agent_id: query.agent_id,
                source_id: query.source_id,
                correlation_id: query.correlation_id,
                from_ts_ms: query.from_ts,
                to_ts_ms: query.to_ts,
                limit: size + 1,
                offset,
                include_total_count: query.include_total_count,
                order: query.order,
                omit_content: query.omit_content,
            })
            .await
            .map_err(map_repo)?;
        let mut page_entries = result.entries;
        let has_more = page_entries.len() > size;
        page_entries.truncate(size);
        let next_offset = offset + page_entries.len();
        let next_token = has_more.then(|| next_offset.to_string());
        Ok((page_entries, next_token, result.total_count))
    }

    pub async fn verify_entry(&self, entry_id: Uuid) -> Result<VerifyEntryOutput, ServiceError> {
        let entry = self.repo.get_entry(entry_id).await.map_err(map_repo)?;
        let recomputed = canonical_entry_hash_for_version(
            &entry.hash_version,
            &CanonicalEntryHashInput {
                entry_id: entry.entry_id,
                entry_type: &entry.entry_type,
                agent_id: &entry.agent_id,
                content: &entry.content,
                content_type: &entry.content_type,
                source_id: &entry.source_id,
                correlation_id: entry.correlation_id.as_deref(),
                idempotency_key: entry.idempotency_key.as_deref(),
                input_hash: entry.input_hash.as_deref(),
                writer_signature: entry.writer_signature.as_deref(),
                signer_key_reference: entry.signer_key_reference.as_deref(),
                attestation_report: entry.attestation_report.as_deref(),
                chain_position: entry.chain_position,
                written_ts_ms: entry.written_ts.timestamp_millis(),
                previous_hash: &entry.previous_hash,
            },
        );
        let hash_valid = recomputed.as_deref() == Some(entry.entry_hash.as_str());
        if recomputed.is_none() {
            return Ok(VerifyEntryOutput {
                entry_id,
                hash_valid: false,
                chain_link_valid: false,
                failure_reason: "unsupported_hash_version".to_string(),
            });
        }
        let chain_link_valid = if entry.chain_position == 1 {
            entry.previous_hash == sha256_hex(self.config.genesis_hash_input.as_bytes())
        } else {
            let predecessors = self
                .repo
                .get_entries_by_type_paged(&entry.entry_type, entry.chain_position - 2, 1)
                .await
                .map_err(map_repo)?;
            match predecessors.first() {
                Some(prev) => prev.entry_hash == entry.previous_hash,
                None => false,
            }
        };
        let failure_reason = if hash_valid && chain_link_valid {
            String::new()
        } else if !hash_valid {
            "entry_hash_mismatch".to_string()
        } else {
            "chain_link_mismatch".to_string()
        };

        Ok(VerifyEntryOutput {
            entry_id,
            hash_valid,
            chain_link_valid,
            failure_reason,
        })
    }

    pub async fn verify_chain(
        &self,
        entry_type: &str,
        start_entry_id: Option<Uuid>,
        end_entry_id: Option<Uuid>,
    ) -> Result<VerifyChainOutput, ServiceError> {
        const BATCH_SIZE: i64 = 50;

        let start_position = if let Some(id) = start_entry_id {
            let entry = self.repo.get_entry(id).await.map_err(map_repo)?;
            if entry.entry_type != entry_type {
                return Err(ServiceError::InvalidArgument(
                    "start_entry_id does not belong to entry_type".to_string(),
                ));
            }
            entry.chain_position
        } else {
            1
        };

        let end_position = if let Some(id) = end_entry_id {
            let entry = self.repo.get_entry(id).await.map_err(map_repo)?;
            if entry.entry_type != entry_type {
                return Err(ServiceError::InvalidArgument(
                    "end_entry_id does not belong to entry_type".to_string(),
                ));
            }
            entry.chain_position
        } else {
            i64::MAX
        };

        if start_position > end_position {
            return Err(ServiceError::InvalidArgument(
                "start_entry_id must not follow end_entry_id".to_string(),
            ));
        }

        let genesis = sha256_hex(self.config.genesis_hash_input.as_bytes());
        let mut prev_hash = if start_position == 1 {
            genesis
        } else {
            let predecessors = self
                .repo
                .get_entries_by_type_paged(entry_type, start_position - 2, 1)
                .await
                .map_err(map_repo)?;
            match predecessors.first() {
                Some(prev) => prev.entry_hash.clone(),
                None => {
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked: 0,
                        first_invalid_entry_id: None,
                        failure_reason: "predecessor_not_found".to_string(),
                    });
                }
            }
        };

        let mut after_position = start_position - 1;
        let mut entries_checked: i64 = 0;
        let mut last_verified: Option<(Uuid, String)> = None;
        // Archived-prefix awareness (retention-and-archival.md point 6): when
        // a verified checkpoint exists for this chain, positions at or below
        // its boundary are proven by the export manifest and may be pruned
        // from the hot database. The online walk starts at the boundary and
        // links to the checkpoint's last hash, so a pruned history verifies
        // as a *known* boundary instead of failing predecessor lookup.
        let mut archived_prefix: i64 = 0;
        let checkpoint = self
            .repo
            .get_checkpoint(entry_type)
            .await
            .map_err(map_repo)?;
        if let Some(checkpoint) = checkpoint.as_ref() {
            if start_position <= checkpoint.to_position {
                archived_prefix = checkpoint.rows_archived.max(0);
                prev_hash = checkpoint.last_entry_hash.clone();
                after_position = after_position.max(checkpoint.to_position);
            }
        }

        loop {
            let batch = self
                .repo
                .get_entries_by_type_paged(entry_type, after_position, BATCH_SIZE)
                .await
                .map_err(map_repo)?;
            if batch.is_empty() {
                break;
            }
            for entry in &batch {
                if entry.chain_position > end_position {
                    return Ok(VerifyChainOutput {
                        chain_valid: true,
                        entries_checked,
                        first_invalid_entry_id: None,
                        failure_reason: String::new(),
                    });
                }
                if entry.previous_hash != prev_hash {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked: entries_checked + 1,
                        first_invalid_entry_id: Some(entry.entry_id),
                        failure_reason: "chain_link_mismatch".to_string(),
                    });
                }
                let recomputed = canonical_entry_hash_for_version(
                    &entry.hash_version,
                    &CanonicalEntryHashInput {
                        entry_id: entry.entry_id,
                        entry_type: &entry.entry_type,
                        agent_id: &entry.agent_id,
                        content: &entry.content,
                        content_type: &entry.content_type,
                        source_id: &entry.source_id,
                        correlation_id: entry.correlation_id.as_deref(),
                        idempotency_key: entry.idempotency_key.as_deref(),
                        input_hash: entry.input_hash.as_deref(),
                        writer_signature: entry.writer_signature.as_deref(),
                        signer_key_reference: entry.signer_key_reference.as_deref(),
                        attestation_report: entry.attestation_report.as_deref(),
                        chain_position: entry.chain_position,
                        written_ts_ms: entry.written_ts.timestamp_millis(),
                        previous_hash: &entry.previous_hash,
                    },
                );
                if recomputed.as_deref() != Some(entry.entry_hash.as_str()) {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked: entries_checked + 1,
                        first_invalid_entry_id: Some(entry.entry_id),
                        failure_reason: if recomputed.is_none() {
                            "unsupported_hash_version".to_string()
                        } else {
                            "entry_hash_mismatch".to_string()
                        },
                    });
                }
                prev_hash = entry.entry_hash.clone();
                after_position = entry.chain_position;
                last_verified = Some((entry.entry_id, entry.entry_hash.clone()));
                entries_checked += 1;
            }
            if (batch.len() as i64) < BATCH_SIZE {
                break;
            }
        }

        // Tip-anchor cross-check for full-chain audits. The hash-link walk
        // above detects mid-chain edits and deletions (a deleted entry's
        // successor stops linking). It cannot detect deletion of the chain
        // tail or of the whole chain: with the tail gone there is no
        // successor left to fail the link check, and an emptied chain walks
        // zero entries and would otherwise report vacuous success. The
        // persisted anchor closes that hole by recording what the chain was
        // known to contain.
        if start_entry_id.is_none() && end_entry_id.is_none() {
            let anchor = self
                .repo
                .get_chain_tip_anchor(entry_type)
                .await
                .map_err(map_repo)?;
            if let Some(anchor) = anchor {
                // A fully archived chain has no online entries: the
                // checkpoint's boundary IS the tip the anchor names.
                if entries_checked == 0 && archived_prefix > 0 {
                    if let Some(cp) = checkpoint.as_ref() {
                        last_verified = Some((cp.last_entry_id, cp.last_entry_hash.clone()));
                    }
                }
                // The anchor counts every position ever written; a verified
                // checkpoint accounts for the archived prefix, so the online
                // walk plus the archive must still reach it.
                let accounted = entries_checked + archived_prefix;
                if accounted != anchor.position {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked,
                        first_invalid_entry_id: None,
                        failure_reason: "chain_truncated_behind_anchor".to_string(),
                    });
                }
                if last_verified.as_ref() != Some(&(anchor.entry_id, anchor.hash.clone())) {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked,
                        first_invalid_entry_id: last_verified.map(|(id, _)| id),
                        failure_reason: "tip_anchor_mismatch".to_string(),
                    });
                }
            } else if entries_checked > 0 {
                // Entries exist but no anchor was ever persisted for them:
                // completeness cannot be proven. This happens on deployments
                // that have not applied the chain-tip anchor backfill
                // migration; apply it to restore provability.
                crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                return Ok(VerifyChainOutput {
                    chain_valid: false,
                    entries_checked,
                    first_invalid_entry_id: None,
                    failure_reason: "missing_tip_anchor".to_string(),
                });
            }
        }

        Ok(VerifyChainOutput {
            chain_valid: true,
            entries_checked,
            first_invalid_entry_id: None,
            failure_reason: String::new(),
        })
    }

    /// Verify a fixed-size tail window of a chain. This is intended for the
    /// online background verifier; callers requiring a full audit should use
    /// `verify_chain` explicitly.
    ///
    /// The window is anchored on the persisted tip anchor rather than on the
    /// current maximum entry position: if the tail of the chain has been
    /// deleted out of band, the entries table silently shrinks and a
    /// window derived from it would verify a shorter chain as if nothing
    /// happened. The anchor remembers where the chain was supposed to end.
    pub async fn verify_recent_chain(
        &self,
        entry_type: &str,
        max_entries: i64,
    ) -> Result<VerifyChainOutput, ServiceError> {
        if max_entries <= 0 {
            return Err(ServiceError::InvalidArgument(
                "max_entries must be positive".to_string(),
            ));
        }
        let anchor = match self.repo.get_chain_tip_anchor(entry_type).await {
            Ok(anchor) => anchor,
            Err(error) => return Err(map_repo(error)),
        };
        let Some(anchor) = anchor else {
            // No persisted anchor: either the chain was never written or the
            // deployment predates anchor persistence. Fall back to a full
            // audit of whatever entries exist; a full audit flags entries
            // without an anchor as unverifiable.
            return self.verify_chain(entry_type, None, None).await;
        };

        // The anchored tip entry must still exist and still be the chain tip.
        match self.repo.get_entry(anchor.entry_id).await {
            Ok(entry) => {
                if entry.entry_type != entry_type
                    || entry.chain_position != anchor.position
                    || entry.entry_hash != anchor.hash
                {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked: 0,
                        first_invalid_entry_id: Some(entry.entry_id),
                        failure_reason: "tip_anchor_mismatch".to_string(),
                    });
                }
            }
            Err(RepositoryError::NotFound) => {
                crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                return Ok(VerifyChainOutput {
                    chain_valid: false,
                    entries_checked: 0,
                    first_invalid_entry_id: None,
                    failure_reason: "tip_entry_missing".to_string(),
                });
            }
            Err(error) => return Err(map_repo(error)),
        }

        let start_position = (anchor.position - max_entries + 1).max(1);
        let start_entry_id = if start_position == 1 {
            None
        } else {
            self.repo
                .get_entries_by_type_paged(entry_type, start_position - 1, 1)
                .await
                .map_err(map_repo)?
                .first()
                .map(|entry| entry.entry_id)
        };
        if start_position > 1 && start_entry_id.is_none() {
            return Ok(VerifyChainOutput {
                chain_valid: false,
                entries_checked: 0,
                first_invalid_entry_id: None,
                failure_reason: "window_start_not_found".to_string(),
            });
        }
        self.verify_chain(entry_type, start_entry_id, Some(anchor.entry_id))
            .await
    }

    pub async fn get_distinct_entry_types(&self) -> Result<Vec<String>, ServiceError> {
        self.repo.get_distinct_entry_types().await.map_err(map_repo)
    }

    /// O(1) per-chain tip verification for the startup pass.
    ///
    /// Verifies only the anchored tip entry: the anchor must still name the
    /// chain's last entry, that entry's hash must still recompute, and its
    /// previous-hash linkage must still hold. Unlike
    /// [`Self::verify_recent_chain`] there is **no full-audit fallback**:
    /// a chain without a persisted anchor reports
    /// `no_tip_anchor` and is left to the background verifier's full pass,
    /// because a startup check must stay bounded even against a legacy
    /// chain that predates anchor persistence.
    pub async fn verify_chain_tip(
        &self,
        entry_type: &str,
    ) -> Result<VerifyChainOutput, ServiceError> {
        let anchor = match self.repo.get_chain_tip_anchor(entry_type).await {
            Ok(anchor) => anchor,
            Err(error) => return Err(map_repo(error)),
        };
        let Some(anchor) = anchor else {
            return Ok(VerifyChainOutput {
                chain_valid: false,
                entries_checked: 0,
                first_invalid_entry_id: None,
                failure_reason: "no_tip_anchor".to_string(),
            });
        };
        match self.repo.get_entry(anchor.entry_id).await {
            Ok(entry) => {
                if entry.entry_type != entry_type
                    || entry.chain_position != anchor.position
                    || entry.entry_hash != anchor.hash
                {
                    crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                    return Ok(VerifyChainOutput {
                        chain_valid: false,
                        entries_checked: 0,
                        first_invalid_entry_id: Some(entry.entry_id),
                        failure_reason: "tip_anchor_mismatch".to_string(),
                    });
                }
            }
            Err(RepositoryError::NotFound) => {
                crate::metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.inc();
                return Ok(VerifyChainOutput {
                    chain_valid: false,
                    entries_checked: 0,
                    first_invalid_entry_id: None,
                    failure_reason: "tip_entry_missing".to_string(),
                });
            }
            Err(error) => return Err(map_repo(error)),
        }
        // Exactly the tip entry: hash recomputation and previous-hash
        // linkage for one row.
        self.verify_chain(entry_type, Some(anchor.entry_id), Some(anchor.entry_id))
            .await
    }

    pub async fn get_chain_tip(
        &self,
        entry_type: &str,
    ) -> Result<crate::repository::ChainTip, ServiceError> {
        self.repo.get_chain_tip(entry_type).await.map_err(map_repo)
    }

    pub async fn get_entry_by_hash(
        &self,
        entry_type: &str,
        entry_hash: &str,
    ) -> Result<LedgerEntryRecord, ServiceError> {
        self.repo
            .get_entry_by_hash(entry_type, entry_hash)
            .await
            .map_err(map_repo)
    }

    pub async fn issue_receipt(
        &self,
        input: WriteEntryInput,
    ) -> Result<ProofReceiptOutput, ServiceError> {
        let entry_type = input.entry_type.clone();
        let input_hash = input.input_hash.clone().unwrap_or_default();
        let writer_signature = input.writer_signature.clone().unwrap_or_default();
        let signer_key_reference = input.signer_key_reference.clone().unwrap_or_default();
        let attestation_report = input.attestation_report.clone().unwrap_or_default();
        let write = self.write_entry(input).await?;
        Ok(ProofReceiptOutput {
            entry_hash: write.entry_hash,
            entry_type,
            chain_position: write.chain_position,
            written_ts_ms: write.written_ts_ms,
            entry_id: write.entry_id,
            input_hash,
            writer_signature,
            signer_key_reference,
            attestation_report,
            hash_version: write.hash_version,
        })
    }

    pub async fn verify_proof(
        &self,
        entry_type: &str,
        entry_hash: &str,
    ) -> Result<VerifyProofOutput, ServiceError> {
        let start = std::time::Instant::now();
        let entry = self
            .repo
            .get_entry_by_hash(entry_type, entry_hash)
            .await
            .map_err(map_repo)?;

        let computed = canonical_entry_hash_for_version(
            &entry.hash_version,
            &CanonicalEntryHashInput {
                entry_id: entry.entry_id,
                entry_type: &entry.entry_type,
                agent_id: &entry.agent_id,
                content: &entry.content,
                content_type: &entry.content_type,
                source_id: &entry.source_id,
                correlation_id: entry.correlation_id.as_deref(),
                idempotency_key: entry.idempotency_key.as_deref(),
                input_hash: entry.input_hash.as_deref(),
                writer_signature: entry.writer_signature.as_deref(),
                signer_key_reference: entry.signer_key_reference.as_deref(),
                attestation_report: entry.attestation_report.as_deref(),
                chain_position: entry.chain_position,
                written_ts_ms: entry.written_ts.timestamp_millis(),
                previous_hash: &entry.previous_hash,
            },
        );

        let hash_valid = computed.as_deref() == Some(entry.entry_hash.as_str());
        crate::metrics::VERIFY_DURATION.observe(start.elapsed().as_secs_f64());
        Ok(VerifyProofOutput {
            valid: hash_valid,
            entry_type: entry.entry_type,
            agent_id: entry.agent_id,
            written_ts_ms: entry.written_ts.timestamp_millis(),
            chain_position: entry.chain_position,
            failure_reason: if computed.is_none() {
                "unsupported_hash_version".to_string()
            } else if hash_valid {
                String::new()
            } else {
                "entry_hash_mismatch".to_string()
            },
            source_id: entry.source_id,
            correlation_id: entry.correlation_id.unwrap_or_default(),
            content_type: entry.content_type,
            input_hash: entry.input_hash.unwrap_or_default(),
            writer_signature: entry.writer_signature.unwrap_or_default(),
            signer_key_reference: entry.signer_key_reference.unwrap_or_default(),
            attestation_report: entry.attestation_report.unwrap_or_default(),
            hash_version: entry.hash_version,
        })
    }
}

async fn publish_one<R: LedgerRepository, P: EventPublisher>(
    publisher: &P,
    repo: &Arc<R>,
    record: OutboxRecord,
    max_retries: u32,
) -> Result<(), ServiceError> {
    match publisher.publish(&record).await {
        Ok(()) => {
            repo.mark_outbox_delivered(record.outbox_id)
                .await
                .map_err(map_repo)?;
            Ok(())
        }
        Err(err) => {
            let _ = repo.increment_outbox_attempt(record.outbox_id).await;
            let next_attempt = record.attempt_count + 1;
            if next_attempt >= max_retries as i32 {
                let _ = repo.mark_outbox_failed(record.outbox_id).await;
                warn!(
                    outbox_id = %record.outbox_id,
                    "outbox record permanently failed after {} attempts", next_attempt
                );
            } else {
                let backoff_ms = 500 * 2u64.pow(next_attempt.min(10) as u32);
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
            Err(ServiceError::Internal(err))
        }
    }
}

fn map_repo(err: RepositoryError) -> ServiceError {
    match err {
        RepositoryError::NotFound => ServiceError::NotFound,
        RepositoryError::Unavailable => ServiceError::Unavailable,
        RepositoryError::Timeout => ServiceError::Timeout(
            "the database cancelled the query, normally statement_timeout".to_string(),
        ),
        RepositoryError::QueryFailed(detail) => ServiceError::Internal(detail),
        RepositoryError::Conflict(detail) => {
            ServiceError::Internal(format!("repository conflict: {detail}"))
        }
        RepositoryError::IdempotencyConflict => ServiceError::AlreadyExists(
            "idempotency_key already used with different entry content or metadata".to_string(),
        ),
        RepositoryError::ChainIntegrityViolation => {
            ServiceError::Internal("chain integrity violation".to_string())
        }
    }
}

fn idempotent_request_matches(existing: &LedgerEntryRecord, input: &WriteEntryInput) -> bool {
    existing.agent_id == input.agent_id
        && existing.content == input.content
        && existing.content_type == input.content_type
        && existing.source_id == input.source_id
        && existing.correlation_id == input.correlation_id
        && existing.input_hash == input.input_hash
        && existing.writer_signature == input.writer_signature
        && existing.signer_key_reference == input.signer_key_reference
        && existing.attestation_report == input.attestation_report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{canonical_entry_hash, ENTRY_HASH_VERSION};
    use crate::metrics;
    use crate::repository::InMemoryLedgerRepository;
    use crate::repository::{
        ChainCheckpoint, ChainTip, ChainTipAnchor, EntryQuery, EntryWriteInput, LedgerEntryRecord,
        QueryResult, WriteResult,
    };
    use async_trait::async_trait;
    use chrono::Utc;
    use std::collections::HashMap;
    use tokio::sync::Mutex;
    use uuid::Uuid;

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

    fn service() -> ImmutableLedgerService<InMemoryLedgerRepository, NoopEventPublisher> {
        ImmutableLedgerService::new(
            Arc::new(InMemoryLedgerRepository::default()),
            Arc::new(NoopEventPublisher),
            config(),
        )
    }

    #[test]
    fn noop_event_publisher_reports_disabled() {
        assert!(!NoopEventPublisher.is_enabled());
    }

    #[tokio::test]
    async fn disabled_publisher_does_not_create_orphan_outbox_record() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());

        service
            .write_entry(WriteEntryInput {
                entry_type: "NO.OUTBOX".to_string(),
                agent_id: "agent".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "source".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("ledger write");

        assert!(repo.pending_outbox().await.expect("outbox").is_empty());
    }

    #[test]
    fn http_event_publisher_requires_a_valid_endpoint() {
        let publisher = HttpEventPublisher::new(None, None, Duration::from_secs(1))
            .expect("disabled publisher");
        assert!(!publisher.is_enabled());

        let error =
            HttpEventPublisher::new(Some("not a URL".to_string()), None, Duration::from_secs(1))
                .err()
                .expect("invalid endpoint must fail");
        assert!(error.contains("invalid outbox HTTP endpoint"));
    }

    #[tokio::test]
    async fn http_event_publisher_sends_idempotent_authenticated_json() {
        use axum::body::Bytes;
        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::Router;

        type CapturedRequest = Arc<Mutex<Option<(HeaderMap, Vec<u8>)>>>;

        async fn capture(
            State(captured): State<CapturedRequest>,
            headers: HeaderMap,
            body: Bytes,
        ) -> axum::http::StatusCode {
            *captured.lock().await = Some((headers, body.to_vec()));
            axum::http::StatusCode::CREATED
        }

        let captured: CapturedRequest = Arc::new(Mutex::new(None));
        let app = Router::new()
            .route("/events", post(capture))
            .with_state(Arc::clone(&captured));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let record = OutboxRecord {
            outbox_id: Uuid::new_v4(),
            entry_id: Uuid::new_v4(),
            entry_type: "ledger.entry.written".to_string(),
            payload: r#"{"entry_id":"test"}"#.to_string(),
            status: crate::repository::OutboxStatus::Pending,
            attempt_count: 0,
        };
        let publisher = HttpEventPublisher::new(
            Some(format!("http://{address}/events")),
            Some("secret".to_string()),
            Duration::from_secs(1),
        )
        .expect("publisher");

        publisher.publish(&record).await.expect("publish");
        let (headers, body) = captured.lock().await.take().expect("captured request");
        assert_eq!(
            headers.get("idempotency-key").expect("idempotency header"),
            record.outbox_id.to_string().as_str()
        );
        assert_eq!(
            headers
                .get("x-ledger-entry-id")
                .expect("ledger entry header"),
            record.entry_id.to_string().as_str()
        );
        assert_eq!(
            headers.get("authorization").expect("authorization"),
            "Bearer secret"
        );
        assert_eq!(
            headers.get("content-type").expect("content type"),
            "application/json"
        );
        assert_eq!(body, record.payload.as_bytes());
        server.abort();
    }

    #[tokio::test]
    async fn write_then_get_and_verify() {
        let service = service();
        let write = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"hello".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");
        let verify = service.verify_entry(write.entry_id).await.expect("verify");
        assert!(verify.hash_valid);
        assert!(verify.chain_link_valid);
    }

    #[tokio::test]
    async fn idempotency_returns_same_entry() {
        let service = service();
        let first = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"one".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: Some("idem-1".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("first");
        let second = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"one".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: Some("idem-1".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("second");
        assert_eq!(first.entry_id, second.entry_id);
        assert_eq!(first.entry_hash, second.entry_hash);
    }

    #[tokio::test]
    async fn idempotency_rejects_conflicting_retry() {
        let service = service();
        let _ = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"one".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: Some("trace-1".to_string()),
                idempotency_key: Some("idem-conflict".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("first");
        let err = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"two".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: Some("trace-1".to_string()),
                idempotency_key: Some("idem-conflict".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect_err("conflicting retry should fail");
        assert!(matches!(err, ServiceError::AlreadyExists(_)));
    }

    #[tokio::test]
    async fn idempotency_rejects_changed_proof_material() {
        let svc = service();
        let base = WriteEntryInput {
            entry_type: "governance.decision".to_string(),
            agent_id: "strategy-agent".to_string(),
            content: br#"{"decision":"approve"}"#.to_vec(),
            content_type: "application/json".to_string(),
            source_id: "strategy".to_string(),
            input_hash: Some("sha256:input-a".to_string()),
            writer_signature: Some(vec![1, 2, 3]),
            signer_key_reference: Some("kms://signers/alice".to_string()),
            attestation_report: Some(vec![4, 5, 6]),
            correlation_id: Some("strategy-42".to_string()),
            idempotency_key: Some("decision-42".to_string()),
        };

        let first = svc.issue_receipt(base.clone()).await.expect("first write");
        let identical_retry = svc
            .issue_receipt(base.clone())
            .await
            .expect("identical retry");
        assert_eq!(identical_retry.entry_id, first.entry_id);
        assert_eq!(identical_retry.entry_hash, first.entry_hash);
        assert_eq!(identical_retry.input_hash, first.input_hash);
        assert_eq!(identical_retry.writer_signature, first.writer_signature);
        assert_eq!(
            identical_retry.signer_key_reference,
            first.signer_key_reference
        );
        assert_eq!(identical_retry.attestation_report, first.attestation_report);
        assert_eq!(identical_retry.hash_version, first.hash_version);

        let mut changed_inputs = Vec::new();

        let mut changed = base.clone();
        changed.input_hash = Some("sha256:input-b".to_string());
        changed_inputs.push(changed);

        let mut changed = base.clone();
        changed.writer_signature = Some(vec![9, 9, 9]);
        changed_inputs.push(changed);

        let mut changed = base.clone();
        changed.signer_key_reference = Some("kms://signers/bob".to_string());
        changed_inputs.push(changed);

        let mut changed = base;
        changed.attestation_report = Some(vec![8, 8, 8]);
        changed_inputs.push(changed);

        for changed in changed_inputs {
            let err = svc
                .issue_receipt(changed)
                .await
                .expect_err("changed proof material must conflict");
            assert!(matches!(err, ServiceError::AlreadyExists(_)));
        }
    }

    #[tokio::test]
    async fn max_content_size_enforced() {
        let service = service();
        let err = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_GATE_DECISION".to_string(),
                agent_id: "agent-1".to_string(),
                content: vec![0_u8; 1_048_577],
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect_err("content should be rejected");
        assert!(matches!(err, ServiceError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn chain_positions_increment_without_gaps() {
        let service = service();
        for i in 0..5 {
            let _ = service
                .write_entry(WriteEntryInput {
                    entry_type: "LEDGER_ENTRY_TYPE_POLICY_EVAL".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{}", i).into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "ARE-A-S1-004".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("idem-{}", i)),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }
        let entries = service
            .repo
            .get_entries_by_type_paged("LEDGER_ENTRY_TYPE_POLICY_EVAL", 0, 100)
            .await
            .expect("list");
        let positions: Vec<i64> = entries.iter().map(|entry| entry.chain_position).collect();
        assert_eq!(positions, vec![1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn concurrent_same_type_writes_succeed_without_halt() {
        let service = service();
        let mut jobs = Vec::new();
        for i in 0..200 {
            let svc = service.clone();
            jobs.push(tokio::spawn(async move {
                svc.write_entry(WriteEntryInput {
                    entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                    agent_id: format!("agent-{}", i),
                    content: format!("payload-{}", i).into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "ARE-FOUNDATION-PROOF".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("idem-{}", i)),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
            }));
        }
        for job in jobs {
            let result = job.await.expect("join");
            assert!(result.is_ok());
        }
        let verify = service
            .verify_chain("LEDGER_ENTRY_TYPE_ACTION_RECEIPT", None, None)
            .await
            .expect("verify");
        assert!(verify.chain_valid);
        assert_eq!(verify.entries_checked, 200);
    }

    #[tokio::test]
    async fn query_entries_filters_and_paginates() {
        let service = service();
        for i in 0..6 {
            let _ = service
                .write_entry(WriteEntryInput {
                    entry_type: if i % 2 == 0 {
                        "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()
                    } else {
                        "LEDGER_ENTRY_TYPE_POLICY_EVAL".to_string()
                    },
                    agent_id: "agent-x".to_string(),
                    content: format!("payload-{}", i).into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "ARE-A-S0-003".to_string(),
                    correlation_id: if i < 3 {
                        Some("corr-a".to_string())
                    } else {
                        None
                    },
                    idempotency_key: Some(format!("page-{}", i)),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let (page1, next, total) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-x".to_string()),
                source_id: Some("ARE-A-S0-003".to_string()),
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 2,
                page_token: None,
                include_total_count: false,
                order: crate::repository::QueryOrder::Asc,
                omit_content: false,
            })
            .await
            .expect("query");
        // No count unless asked: the page must not pay for a range scan.
        assert_eq!(total, None);
        assert_eq!(page1.len(), 2);
        assert_eq!(next.as_deref(), Some("2"));

        let (page2, next2, _) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-x".to_string()),
                source_id: Some("ARE-A-S0-003".to_string()),
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 2,
                page_token: next,
                include_total_count: false,
                order: crate::repository::QueryOrder::Asc,
                omit_content: false,
            })
            .await
            .expect("query");
        assert_eq!(page2.len(), 1);
        // The last page is the one with no extra row behind it, which is what
        // terminates pagination now that no COUNT is involved.
        assert_eq!(next2, None);

        let (_, _, counted) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-x".to_string()),
                source_id: Some("ARE-A-S0-003".to_string()),
                page_size: 2,
                include_total_count: true,
                ..Default::default()
            })
            .await
            .expect("query");
        assert_eq!(counted, Some(3));
    }

    #[tokio::test]
    async fn query_entries_desc_returns_recent_first() {
        let service = service();
        for i in 0..3 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                    agent_id: "agent-desc".to_string(),
                    content: format!("{{\"seq\": {i}}}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "ARE-A-S0-003".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("desc-{i}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let (asc, _, _) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-desc".to_string()),
                source_id: None,
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 2,
                page_token: None,
                include_total_count: false,
                order: crate::repository::QueryOrder::Asc,
                omit_content: false,
            })
            .await
            .expect("asc query");

        let (desc, _, _) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-desc".to_string()),
                source_id: None,
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 2,
                page_token: None,
                include_total_count: false,
                order: crate::repository::QueryOrder::Desc,
                omit_content: false,
            })
            .await
            .expect("desc query");

        assert_eq!(asc.len(), 2);
        assert_eq!(desc.len(), 2);
        // Ascending starts at the oldest write, descending at the newest;
        // chain_position strictly increases per write, so both are stable
        // even when timestamps tie within the test's write burst.
        assert_eq!(asc[0].idempotency_key, Some("desc-0".to_string()));
        assert_eq!(asc[1].idempotency_key, Some("desc-1".to_string()));
        assert_eq!(desc[0].idempotency_key, Some("desc-2".to_string()));
        assert_eq!(desc[1].idempotency_key, Some("desc-1".to_string()));
        assert!(
            asc[0].written_ts <= desc[0].written_ts,
            "descending order must lead with the newest entry"
        );
    }

    #[tokio::test]
    async fn query_entries_omit_content_returns_metadata_only_pages() {
        let service = service();
        service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent-omit".to_string(),
                content: b"{\"memory\": [\"a\", \"b\"]}".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-A-S0-003".to_string(),
                correlation_id: None,
                idempotency_key: Some("omit-0".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");

        let (full, _, _) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-omit".to_string()),
                source_id: None,
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 10,
                page_token: None,
                include_total_count: false,
                order: crate::repository::QueryOrder::Asc,
                omit_content: false,
            })
            .await
            .expect("full query");
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].content, b"{\"memory\": [\"a\", \"b\"]}".to_vec());

        let (meta, _, _) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some("LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string()),
                agent_id: Some("agent-omit".to_string()),
                source_id: None,
                correlation_id: None,
                from_ts: None,
                to_ts: None,
                page_size: 10,
                page_token: None,
                include_total_count: false,
                order: crate::repository::QueryOrder::Asc,
                omit_content: true,
            })
            .await
            .expect("metadata query");
        assert_eq!(meta.len(), 1);
        assert!(
            meta[0].content.is_empty(),
            "omit_content must blank the content but keep the row and its hash identity"
        );
        assert_eq!(meta[0].entry_hash, full[0].entry_hash);
        assert_eq!(meta[0].content_type, full[0].content_type);
    }

    #[tokio::test]
    async fn query_entries_entry_type_filter_matches_prefix() {
        let service = service();
        let prefix = "openshell";
        for suffix in ["http_activity", "network_activity"] {
            let _ = service
                .write_entry(WriteEntryInput {
                    entry_type: format!("{prefix}.{suffix}"),
                    agent_id: "agent-x".to_string(),
                    content: suffix.as_bytes().to_vec(),
                    content_type: "application/json".to_string(),
                    source_id: "openshell-supervisor".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("prefix-{suffix}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }
        let _ = service
            .write_entry(WriteEntryInput {
                entry_type: "kagenti.tool.call".to_string(),
                agent_id: "agent-x".to_string(),
                content: b"other".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "kagenti".to_string(),
                correlation_id: None,
                idempotency_key: Some("prefix-other".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");

        let (entries, _, total) = service
            .query_entries(QueryEntriesInput {
                entry_type: Some(prefix.to_string()),
                page_size: 10,
                include_total_count: true,
                ..Default::default()
            })
            .await
            .expect("query");
        assert_eq!(total, Some(2));
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|entry| entry.entry_type.starts_with(prefix)));
    }

    #[tokio::test]
    async fn verify_chain_not_found_on_invalid_bounds() {
        let service = service();
        let _ = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: Some("bounds-1".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("seed");
        let err = service
            .verify_chain(
                "LEDGER_ENTRY_TYPE_ACTION_RECEIPT",
                Some(Uuid::new_v4()),
                Some(Uuid::new_v4()),
            )
            .await
            .expect_err("expected not found");
        assert!(matches!(err, ServiceError::NotFound));
    }

    #[tokio::test]
    async fn verify_chain_tip_passes_on_intact_chain() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        for index in 0..3 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "tip.intact".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("tip-intact-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let output = service
            .verify_chain_tip("tip.intact")
            .await
            .expect("verify tip");
        assert!(output.chain_valid);
        assert_eq!(
            output.entries_checked, 1,
            "the tip check is bounded to one entry"
        );
    }

    #[tokio::test]
    async fn verify_chain_tip_reports_missing_anchor_without_full_walk() {
        let service = service();
        // A type that was never written has no anchor: the tip check must
        // report that bounded fact instead of falling back to a full walk
        // of whatever exists (there is nothing to walk here, but the
        // contract is that the startup pass never leaves O(1) territory).
        let output = service
            .verify_chain_tip("never.written")
            .await
            .expect("verify tip");
        assert!(!output.chain_valid);
        assert_eq!(output.failure_reason, "no_tip_anchor");
        assert_eq!(output.entries_checked, 0);
    }

    #[tokio::test]
    async fn verify_chain_tip_detects_corrupted_tip_hash() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        let mut tip_entry_id = None;
        for index in 0..3 {
            let result = service
                .write_entry(WriteEntryInput {
                    entry_type: "tip.corrupt".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("tip-corrupt-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
            tip_entry_id = Some(result.entry_id);
        }
        assert!(
            repo.test_corrupt_entry_hash(tip_entry_id.expect("tip written"))
                .await
        );

        let output = service
            .verify_chain_tip("tip.corrupt")
            .await
            .expect("verify tip");
        assert!(!output.chain_valid);
        assert_eq!(output.failure_reason, "tip_anchor_mismatch");
    }

    #[tokio::test]
    async fn verify_recent_chain_limits_online_work_to_tail_window() {
        let service = service();
        for index in 0..7 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "recent.window".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("recent-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let output = service
            .verify_recent_chain("recent.window", 3)
            .await
            .expect("verify recent window");
        assert!(output.chain_valid);
        assert_eq!(output.entries_checked, 3);
    }

    #[tokio::test]
    async fn verify_chain_detects_whole_chain_deletion_via_anchor() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        for index in 0..3 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "deleted.whole".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("whole-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let removed = repo.test_delete_entries_for_type("deleted.whole").await;
        assert_eq!(removed, 3);

        // The chain must stay visible to enumeration via its anchor so the
        // background verifier reaches it instead of skipping it silently.
        let types = service.get_distinct_entry_types().await.expect("types");
        assert!(types.contains(&"deleted.whole".to_string()));

        // Without the anchor this walk finds zero entries and used to report
        // vacuous success. The anchor must turn that into a detection.
        let output = service
            .verify_chain("deleted.whole", None, None)
            .await
            .expect("verify");
        assert!(!output.chain_valid);
        assert_eq!(output.entries_checked, 0);
        assert_eq!(output.failure_reason, "chain_truncated_behind_anchor");
    }

    #[tokio::test]
    async fn verify_chain_detects_tail_deletion_via_anchor() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        for index in 0..5 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "deleted.tail".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("tail-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        let removed = repo
            .test_delete_entries_from_position("deleted.tail", 4)
            .await;
        assert_eq!(removed, 2);

        let output = service
            .verify_chain("deleted.tail", None, None)
            .await
            .expect("verify");
        assert!(!output.chain_valid);
        assert_eq!(output.entries_checked, 3);
        assert_eq!(output.failure_reason, "chain_truncated_behind_anchor");
    }

    #[tokio::test]
    async fn verify_recent_chain_flags_missing_tip_entry() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        for index in 0..5 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "missing.tip".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("missing-tip-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        repo.test_delete_entries_for_type("missing.tip").await;

        let output = service
            .verify_recent_chain("missing.tip", 10)
            .await
            .expect("verify recent");
        assert!(!output.chain_valid);
        assert_eq!(output.failure_reason, "tip_entry_missing");
    }

    #[tokio::test]
    async fn verify_chain_flags_entries_without_persisted_anchor() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let service =
            ImmutableLedgerService::new(Arc::clone(&repo), Arc::new(NoopEventPublisher), config());
        for index in 0..3 {
            service
                .write_entry(WriteEntryInput {
                    entry_type: "no.anchor".to_string(),
                    agent_id: "agent-1".to_string(),
                    content: format!("payload-{index}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "test".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("no-anchor-{index}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                })
                .await
                .expect("write");
        }

        assert!(repo.test_drop_tip_anchor("no.anchor").await);

        // Entries that cannot be anchored cannot be proven complete.
        let output = service
            .verify_chain("no.anchor", None, None)
            .await
            .expect("verify");
        assert!(!output.chain_valid);
        assert_eq!(output.failure_reason, "missing_tip_anchor");
    }

    #[tokio::test]
    async fn verify_chain_accepts_empty_never_written_chain() {
        let service = service();
        let output = service
            .verify_chain("never.written", None, None)
            .await
            .expect("verify");
        assert!(output.chain_valid);
        assert_eq!(output.entries_checked, 0);
        assert_eq!(output.failure_reason, "");
    }

    #[tokio::test]
    async fn verify_recent_chain_rejects_non_positive_window() {
        let error = service()
            .verify_recent_chain("recent.window", 0)
            .await
            .expect_err("zero window must fail");
        assert!(matches!(error, ServiceError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn verify_chain_rejects_bounds_from_another_chain() {
        let service = service();
        let other = service
            .write_entry(WriteEntryInput {
                entry_type: "other.chain".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "test".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write other chain");

        let err = service
            .verify_chain("expected.chain", Some(other.entry_id), None)
            .await
            .expect_err("cross-chain bound must fail");
        assert!(matches!(err, ServiceError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn verify_chain_rejects_reversed_bounds() {
        let service = service();
        let first = service
            .write_entry(WriteEntryInput {
                entry_type: "bounded.chain".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"first".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "test".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write first");
        let second = service
            .write_entry(WriteEntryInput {
                entry_type: "bounded.chain".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"second".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "test".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write second");

        let err = service
            .verify_chain("bounded.chain", Some(second.entry_id), Some(first.entry_id))
            .await
            .expect_err("reversed bounds must fail");
        assert!(matches!(err, ServiceError::InvalidArgument(_)));
    }

    #[derive(Default)]
    struct StaticRepo {
        entries: Mutex<HashMap<Uuid, LedgerEntryRecord>>,
        entries_by_type: Mutex<HashMap<String, Vec<LedgerEntryRecord>>>,
    }

    #[async_trait]
    impl LedgerRepository for StaticRepo {
        async fn write_entry_with_outbox(
            &self,
            _input: EntryWriteInput,
        ) -> Result<WriteResult, RepositoryError> {
            Err(RepositoryError::Unavailable)
        }
        async fn get_entry(&self, entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError> {
            self.entries
                .lock()
                .await
                .get(&entry_id)
                .cloned()
                .ok_or(RepositoryError::NotFound)
        }
        async fn query_entries(&self, _query: EntryQuery) -> Result<QueryResult, RepositoryError> {
            Ok(QueryResult {
                entries: Vec::new(),
                total_count: None,
            })
        }
        async fn get_chain_tip(&self, _entry_type: &str) -> Result<ChainTip, RepositoryError> {
            Err(RepositoryError::NotFound)
        }
        async fn get_chain_tip_anchor(
            &self,
            _entry_type: &str,
        ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
            // StaticRepo seeds raw entries without persisted anchors, so
            // full audits of its data correctly report missing_tip_anchor.
            Ok(None)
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
            entry_type: &str,
            after_position: i64,
            limit: i64,
        ) -> Result<Vec<LedgerEntryRecord>, RepositoryError> {
            let guard = self.entries_by_type.lock().await;
            let all = guard.get(entry_type).cloned().unwrap_or_default();
            Ok(all
                .into_iter()
                .filter(|e| e.chain_position > after_position)
                .take(limit as usize)
                .collect())
        }
        async fn find_idempotent(
            &self,
            _entry_type: &str,
            _idempotency_key: &str,
        ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
            Ok(None)
        }
        async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
            let guard = self.entries_by_type.lock().await;
            let mut types: Vec<String> = guard.keys().cloned().collect();
            types.sort();
            Ok(types)
        }
        async fn get_entry_by_hash(
            &self,
            entry_type: &str,
            entry_hash: &str,
        ) -> Result<LedgerEntryRecord, RepositoryError> {
            self.entries
                .lock()
                .await
                .values()
                .find(|entry| entry.entry_type == entry_type && entry.entry_hash == entry_hash)
                .cloned()
                .ok_or(RepositoryError::NotFound)
        }
        async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn mark_outbox_delivered(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn increment_outbox_attempt(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn mark_outbox_failed(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Ok(())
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
    }

    #[tokio::test]
    async fn verify_chain_detects_tamper() {
        let repo = Arc::new(StaticRepo::default());
        let first = LedgerEntryRecord {
            entry_id: Uuid::new_v4(),
            entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
            agent_id: "agent-1".to_string(),
            content: b"payload-1".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "ARE-FOUNDATION-PROOF".to_string(),
            correlation_id: None,
            idempotency_key: None,
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            hash_version: ENTRY_HASH_VERSION.to_string(),
            entry_hash: "bad-hash".to_string(),
            previous_hash: sha256_hex(b"ARE_LEDGER_GENESIS"),
            chain_position: 1,
            written_ts: Utc::now(),
        };
        let first_id = first.entry_id;
        repo.entries_by_type.lock().await.insert(
            "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
            vec![first.clone()],
        );
        repo.entries.lock().await.insert(first_id, first);

        let service = ImmutableLedgerService::new(repo, Arc::new(NoopEventPublisher), config());
        let result = service
            .verify_chain("LEDGER_ENTRY_TYPE_ACTION_RECEIPT", None, None)
            .await
            .expect("verify chain");
        assert!(!result.chain_valid);
    }

    struct FailingRepo {
        error: RepositoryError,
    }

    #[async_trait]
    impl LedgerRepository for FailingRepo {
        async fn write_entry_with_outbox(
            &self,
            _input: EntryWriteInput,
        ) -> Result<WriteResult, RepositoryError> {
            Err(self.error.clone())
        }
        async fn get_entry(&self, _entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError> {
            Err(self.error.clone())
        }
        async fn query_entries(&self, _query: EntryQuery) -> Result<QueryResult, RepositoryError> {
            Err(self.error.clone())
        }
        async fn get_chain_tip(&self, _entry_type: &str) -> Result<ChainTip, RepositoryError> {
            Err(self.error.clone())
        }
        async fn get_chain_tip_anchor(
            &self,
            _entry_type: &str,
        ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
            Err(self.error.clone())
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
            Err(self.error.clone())
        }
        async fn find_idempotent(
            &self,
            _entry_type: &str,
            _idempotency_key: &str,
        ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
            Err(self.error.clone())
        }
        async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
            Err(self.error.clone())
        }
        async fn get_entry_by_hash(
            &self,
            _entry_type: &str,
            _entry_hash: &str,
        ) -> Result<LedgerEntryRecord, RepositoryError> {
            Err(self.error.clone())
        }
        async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn mark_outbox_delivered(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(self.error.clone())
        }
        async fn increment_outbox_attempt(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(self.error.clone())
        }
        async fn mark_outbox_failed(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
            Err(self.error.clone())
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
    }

    #[tokio::test]
    async fn maps_repository_unavailable_errors() {
        let repo = Arc::new(FailingRepo {
            error: RepositoryError::Unavailable,
        });
        let service = ImmutableLedgerService::new(repo, Arc::new(NoopEventPublisher), config());
        let err = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent-1".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-FOUNDATION-PROOF".to_string(),
                correlation_id: None,
                idempotency_key: Some("unavail".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect_err("must fail");
        assert!(matches!(err, ServiceError::Unavailable));
    }

    #[tokio::test]
    async fn write_entry_rejects_missing_required_fields() {
        let service = service();
        let err = service
            .write_entry(WriteEntryInput {
                entry_type: String::new(),
                agent_id: "agent".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "src".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect_err("missing field should fail");
        assert!(matches!(err, ServiceError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn write_entry_halts_after_repeated_chain_integrity_violation() {
        struct AlwaysChainViolationRepo;

        #[async_trait]
        impl LedgerRepository for AlwaysChainViolationRepo {
            async fn write_entry_with_outbox(
                &self,
                _input: EntryWriteInput,
            ) -> Result<WriteResult, RepositoryError> {
                Err(RepositoryError::ChainIntegrityViolation)
            }
            async fn get_entry(
                &self,
                _entry_id: Uuid,
            ) -> Result<LedgerEntryRecord, RepositoryError> {
                Err(RepositoryError::NotFound)
            }
            async fn query_entries(
                &self,
                _query: EntryQuery,
            ) -> Result<QueryResult, RepositoryError> {
                Ok(QueryResult {
                    entries: Vec::new(),
                    total_count: None,
                })
            }
            async fn get_chain_tip(&self, _entry_type: &str) -> Result<ChainTip, RepositoryError> {
                Ok(ChainTip {
                    entry_id: Uuid::new_v4(),
                    hash: "tip".to_string(),
                    hash_version: ENTRY_HASH_VERSION.to_string(),
                    position: 1,
                    written_ts: Utc::now(),
                })
            }
            async fn get_chain_tip_anchor(
                &self,
                _entry_type: &str,
            ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
                Ok(None)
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
                Ok(Vec::new())
            }
            async fn find_idempotent(
                &self,
                _entry_type: &str,
                _idempotency_key: &str,
            ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
                Ok(None)
            }
            async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
                Ok(Vec::new())
            }
            async fn get_entry_by_hash(
                &self,
                _entry_type: &str,
                _entry_hash: &str,
            ) -> Result<LedgerEntryRecord, RepositoryError> {
                Err(RepositoryError::NotFound)
            }
            async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
                Ok(Vec::new())
            }
            async fn mark_outbox_delivered(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
                Ok(())
            }
            async fn increment_outbox_attempt(
                &self,
                _outbox_id: Uuid,
            ) -> Result<(), RepositoryError> {
                Ok(())
            }
            async fn mark_outbox_failed(&self, _outbox_id: Uuid) -> Result<(), RepositoryError> {
                Ok(())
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
        }

        let service = ImmutableLedgerService::new(
            Arc::new(AlwaysChainViolationRepo),
            Arc::new(NoopEventPublisher),
            config(),
        );
        let first = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent".to_string(),
                content: b"x".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "src".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await;
        assert!(matches!(first, Err(ServiceError::Internal(_))));

        let second = service
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
                agent_id: "agent".to_string(),
                content: b"y".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "src".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await;
        assert!(matches!(second, Err(ServiceError::Unavailable)));
    }

    #[tokio::test]
    async fn verify_entry_reports_chain_mismatch_when_previous_missing() {
        let repo = Arc::new(StaticRepo::default());
        let current = LedgerEntryRecord {
            entry_id: Uuid::new_v4(),
            entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
            agent_id: "agent-1".to_string(),
            content: b"payload".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "ARE-FOUNDATION-PROOF".to_string(),
            correlation_id: None,
            idempotency_key: None,
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            hash_version: ENTRY_HASH_VERSION.to_string(),
            entry_hash: "hash".to_string(),
            previous_hash: "missing-prev".to_string(),
            chain_position: 2,
            written_ts: Utc::now(),
        };
        repo.entries_by_type
            .lock()
            .await
            .insert(current.entry_type.clone(), vec![current.clone()]);
        repo.entries
            .lock()
            .await
            .insert(current.entry_id, current.clone());

        let service = ImmutableLedgerService::new(repo, Arc::new(NoopEventPublisher), config());
        let response = service
            .verify_entry(current.entry_id)
            .await
            .expect("verify");
        assert!(!response.chain_link_valid);
    }

    #[tokio::test]
    async fn verify_chain_reports_first_invalid_entry() {
        let repo = Arc::new(StaticRepo::default());
        let entry1_id = Uuid::new_v4();
        let entry1_ts = chrono::DateTime::<Utc>::from_timestamp_millis(1).expect("ts");
        let entry1_prev = sha256_hex(b"ARE_LEDGER_GENESIS");
        let entry1_hash = canonical_entry_hash(&CanonicalEntryHashInput {
            entry_id: entry1_id,
            entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT",
            agent_id: "agent-1",
            content: b"payload-1",
            content_type: "application/json",
            source_id: "ARE-FOUNDATION-PROOF",
            correlation_id: None,
            idempotency_key: None,
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            chain_position: 1,
            written_ts_ms: entry1_ts.timestamp_millis(),
            previous_hash: &entry1_prev,
        });
        let entry1 = LedgerEntryRecord {
            entry_id: entry1_id,
            entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
            agent_id: "agent-1".to_string(),
            content: b"payload-1".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "ARE-FOUNDATION-PROOF".to_string(),
            correlation_id: None,
            idempotency_key: None,
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            hash_version: ENTRY_HASH_VERSION.to_string(),
            entry_hash: entry1_hash,
            previous_hash: entry1_prev,
            chain_position: 1,
            written_ts: entry1_ts,
        };
        let entry2 = LedgerEntryRecord {
            entry_id: Uuid::new_v4(),
            entry_type: "LEDGER_ENTRY_TYPE_ACTION_RECEIPT".to_string(),
            agent_id: "agent-1".to_string(),
            content: b"payload-2".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "ARE-FOUNDATION-PROOF".to_string(),
            correlation_id: None,
            idempotency_key: None,
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            hash_version: ENTRY_HASH_VERSION.to_string(),
            entry_hash: "bad".to_string(),
            previous_hash: "wrong-prev".to_string(),
            chain_position: 2,
            written_ts: chrono::DateTime::<Utc>::from_timestamp_millis(2).expect("ts"),
        };
        repo.entries_by_type
            .lock()
            .await
            .insert(entry1.entry_type.clone(), vec![entry1, entry2.clone()]);
        repo.entries
            .lock()
            .await
            .insert(entry2.entry_id, entry2.clone());

        let service = ImmutableLedgerService::new(repo, Arc::new(NoopEventPublisher), config());
        let result = service
            .verify_chain("LEDGER_ENTRY_TYPE_ACTION_RECEIPT", None, None)
            .await
            .expect("verify");
        assert!(!result.chain_valid);
        assert_eq!(result.first_invalid_entry_id, Some(entry2.entry_id));
    }

    #[tokio::test]
    async fn verify_chain_fails_after_hash_tamper() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let svc = ImmutableLedgerService::new(repo.clone(), Arc::new(NoopEventPublisher), config());
        let entry_type = "LEDGER_ENTRY_TYPE_TAMPER_TEST";
        let w = svc
            .write_entry(WriteEntryInput {
                entry_type: entry_type.to_string(),
                agent_id: "agent-x".to_string(),
                content: b"payload-a".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-TEST".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");
        assert!(
            repo.test_corrupt_entry_hash(w.entry_id).await,
            "expected corrupt helper to find entry"
        );
        let v = svc
            .verify_chain(entry_type, None, None)
            .await
            .expect("verify");
        assert!(!v.chain_valid);
        assert_eq!(v.failure_reason, "entry_hash_mismatch");
    }

    #[tokio::test]
    async fn verify_entry_fails_after_correlation_id_tamper() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let svc = ImmutableLedgerService::new(repo.clone(), Arc::new(NoopEventPublisher), config());
        let w = svc
            .write_entry(WriteEntryInput {
                entry_type: "LEDGER_ENTRY_TYPE_CORRELATION_TAMPER".to_string(),
                agent_id: "agent-y".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-TEST".to_string(),
                correlation_id: Some("trace-original".to_string()),
                idempotency_key: Some("corr-tamper".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");
        assert!(
            repo.test_corrupt_correlation_id(w.entry_id, "trace-tampered")
                .await,
            "expected corrupt helper to find entry"
        );
        let v = svc.verify_entry(w.entry_id).await.expect("verify");
        assert!(!v.hash_valid);
        assert_eq!(v.failure_reason, "entry_hash_mismatch");
    }

    #[tokio::test]
    async fn v3_verify_proof_detects_signature_tamper() {
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let svc = ImmutableLedgerService::new(repo.clone(), Arc::new(NoopEventPublisher), config());
        let receipt = svc
            .issue_receipt(WriteEntryInput {
                entry_type: "governance.decision".to_string(),
                agent_id: "strategy-agent".to_string(),
                content: br#"{"decision":"approve"}"#.to_vec(),
                content_type: "application/json".to_string(),
                source_id: "strategy".to_string(),
                input_hash: Some("sha256:input".to_string()),
                writer_signature: Some(vec![1, 2, 3]),
                signer_key_reference: Some("kms://signers/alice".to_string()),
                attestation_report: Some(vec![4, 5, 6]),
                correlation_id: None,
                idempotency_key: None,
            })
            .await
            .expect("write receipt");

        assert!(repo.test_corrupt_writer_signature(receipt.entry_id).await);

        let verified = svc
            .verify_proof(&receipt.entry_type, &receipt.entry_hash)
            .await
            .expect("verify");
        assert!(!verified.valid);
        assert_eq!(verified.failure_reason, "entry_hash_mismatch");
    }

    #[tokio::test]
    async fn metrics_increment_on_failed_verify_chain() {
        let before: f64 = metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.get();
        let repo = Arc::new(InMemoryLedgerRepository::default());
        let svc = ImmutableLedgerService::new(repo.clone(), Arc::new(NoopEventPublisher), config());
        let entry_type = "LEDGER_ENTRY_TYPE_METRIC_TEST";
        let w = svc
            .write_entry(WriteEntryInput {
                entry_type: entry_type.to_string(),
                agent_id: "agent-y".to_string(),
                content: b"p".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "ARE-TEST".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
            })
            .await
            .expect("write");
        repo.test_corrupt_entry_hash(w.entry_id).await;
        let _ = svc
            .verify_chain(entry_type, None, None)
            .await
            .expect("verify");
        let after: f64 = metrics::LEDGER_CHAIN_VERIFY_FAILURE_TOTAL.get();
        assert!(
            after > before,
            "expected chain verify failure counter to increment"
        );
    }
}
