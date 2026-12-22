mod postgres;

pub use postgres::PostgresLedgerRepository;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::json;
use thiserror::Error;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::crypto::{canonical_entry_hash, CanonicalEntryHashInput, ENTRY_HASH_VERSION};

#[derive(Debug, Clone)]
pub struct LedgerEntryRecord {
    pub entry_id: Uuid,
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
    pub hash_version: String,
    pub entry_hash: String,
    pub previous_hash: String,
    pub chain_position: i64,
    pub written_ts: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct OutboxRecord {
    pub outbox_id: Uuid,
    pub entry_id: Uuid,
    pub entry_type: String,
    pub payload: String,
    pub status: OutboxStatus,
    pub attempt_count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxStatus {
    Pending,
    Delivered,
    Failed,
}

#[derive(Debug, Clone)]
pub struct ChainTip {
    pub entry_id: Uuid,
    pub hash: String,
    pub hash_version: String,
    pub position: i64,
    pub written_ts: DateTime<Utc>,
}

/// Persisted tamper anchor for a chain. Unlike `ChainTip`, which is derived
/// from the live entries table, the anchor is written transactionally with
/// each accepted entry and is NOT derived from the entries afterwards. If
/// entries are deleted out of band, the anchor keeps recording the position
/// and hash the chain was known to have reached, so verification can detect
/// The archived prefix of one chain: recorded only after a verified export
/// (`ledger-archive`), read by the verifier so a pruned history remains a
/// *known* boundary instead of a hole. `manifest_sha256` ties the row to the
/// archive manifest that proves the prefix; the restore drill
/// (`ledger-archive verify --manifest`) re-proves it against the files.
#[derive(Debug, Clone)]
pub struct ChainCheckpoint {
    pub entry_type: String,
    pub from_position: i64,
    pub to_position: i64,
    pub first_entry_id: Uuid,
    pub first_entry_hash: String,
    pub last_entry_id: Uuid,
    pub last_entry_hash: String,
    pub rows_archived: i64,
    pub manifest_path: String,
    pub manifest_sha256: String,
}

/// truncation instead of silently re-deriving a shorter "tip".
#[derive(Debug, Clone)]
pub struct ChainTipAnchor {
    pub entry_id: Uuid,
    pub hash: String,
    pub position: i64,
}

#[derive(Debug, Error, Clone)]
pub enum RepositoryError {
    #[error("entry not found")]
    NotFound,
    /// The database could not be reached at all: pool exhaustion, a broken
    /// connection, or a server that is down.
    #[error("repository unavailable")]
    Unavailable,
    /// The database cancelled the statement, normally because it exceeded
    /// statement_timeout. The ledger is up and the query was answered
    /// refused, which is a different fact from "unavailable" and must not be
    /// reported as one.
    #[error("repository query timed out")]
    Timeout,
    /// The database rejected the statement for a reason that is not a
    /// connectivity failure. Carries the SQLSTATE and message so the cause
    /// survives to the caller instead of collapsing into "unavailable".
    #[error("repository query failed: {0}")]
    QueryFailed(String),
    /// The statement was refused because it would violate an invariant the
    /// caller must uphold (for example a checkpoint upsert that is not a
    /// contiguous extension of the recorded prefix).
    #[error("repository conflict: {0}")]
    Conflict(String),
    #[error("chain integrity violation")]
    ChainIntegrityViolation,
    #[error("idempotency key conflict")]
    IdempotencyConflict,
}

#[derive(Debug, Clone)]
pub struct WriteResult {
    pub entry: LedgerEntryRecord,
    pub outbox: Option<OutboxRecord>,
}

#[derive(Debug, Clone)]
pub struct EntryWriteInput {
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
    pub previous_hash: String,
    pub written_ts: DateTime<Utc>,
    pub create_outbox: bool,
}

/// Sort direction for `query_entries`. The repository must translate this
/// into a fixed SQL fragment — never interpolate a client string — so the
/// planner can pair `Desc` with the backward scan of `idx_ledger_written_ts`
/// (recent entries first) instead of the forward scan that walks the whole
/// index for recent-heavy entry types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryOrder {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Clone, Default)]
pub struct EntryQuery {
    pub entry_type_prefix: Option<String>,
    pub agent_id: Option<String>,
    pub source_id: Option<String>,
    pub correlation_id: Option<String>,
    pub from_ts_ms: Option<i64>,
    pub to_ts_ms: Option<i64>,
    /// Rows to return. The service asks for `page_size + 1` so that
    /// pagination can be decided from the extra row instead of a count.
    pub limit: usize,
    pub offset: usize,
    /// When false the repository must not COUNT the filtered range;
    /// `QueryResult::total_count` is then `None`. Defaults to false because
    /// the count is the expensive half of the query.
    pub include_total_count: bool,
    pub order: QueryOrder,
    /// When true the page's entries carry empty content: the repository
    /// must not fetch the TOASTed content column at all.
    pub omit_content: bool,
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub entries: Vec<LedgerEntryRecord>,
    /// `None` means "not counted", not zero.
    pub total_count: Option<i64>,
}

#[async_trait]
pub trait LedgerRepository: Send + Sync {
    async fn write_entry_with_outbox(
        &self,
        input: EntryWriteInput,
    ) -> Result<WriteResult, RepositoryError>;
    async fn get_entry(&self, entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError>;
    async fn query_entries(&self, query: EntryQuery) -> Result<QueryResult, RepositoryError>;
    async fn get_chain_tip(&self, entry_type: &str) -> Result<ChainTip, RepositoryError>;
    async fn get_chain_tip_anchor(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainTipAnchor>, RepositoryError>;
    /// Record (or contiguously extend) the archived prefix of one chain.
    /// Only the archival workflow writes this, and only after a verified
    /// export; callers must enforce contiguity (a new range starts at
    /// `to_position + 1`) before calling.
    async fn record_checkpoint(&self, checkpoint: &ChainCheckpoint) -> Result<(), RepositoryError>;
    /// The recorded archived prefix of one chain, if any.
    async fn get_checkpoint(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainCheckpoint>, RepositoryError>;
    async fn get_entries_by_type_paged(
        &self,
        entry_type: &str,
        after_position: i64,
        limit: i64,
    ) -> Result<Vec<LedgerEntryRecord>, RepositoryError>;
    async fn find_idempotent(
        &self,
        entry_type: &str,
        idempotency_key: &str,
    ) -> Result<Option<LedgerEntryRecord>, RepositoryError>;
    async fn get_entry_by_hash(
        &self,
        entry_type: &str,
        entry_hash: &str,
    ) -> Result<LedgerEntryRecord, RepositoryError>;
    async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError>;
    async fn mark_outbox_delivered(&self, outbox_id: Uuid) -> Result<(), RepositoryError>;
    async fn increment_outbox_attempt(&self, outbox_id: Uuid) -> Result<(), RepositoryError>;
    async fn mark_outbox_failed(&self, outbox_id: Uuid) -> Result<(), RepositoryError>;
    /// Mark PENDING outbox rows created before `created_before_seconds`
    /// (unix epoch seconds) as FAILED, at most `limit` rows. Returns the
    /// number of rows expired. The outbox is a transport queue, not
    /// evidence; the immutable `ledger_entries` chain holds the record.
    async fn expire_stale_pending_outbox(
        &self,
        created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError>;
    /// Delete FAILED outbox rows created before `created_before_seconds`,
    /// at most `limit` rows. Returns the number of rows purged.
    async fn purge_failed_outbox(
        &self,
        created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError>;
    async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError>;
}

#[derive(Default, Clone)]
pub struct InMemoryLedgerRepository {
    inner: Arc<RwLock<Inner>>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<Uuid, LedgerEntryRecord>,
    ordered_by_type: HashMap<String, Vec<Uuid>>,
    chain_tips: HashMap<String, ChainTip>,
    checkpoints: HashMap<String, ChainCheckpoint>,
    idempotency_index: HashMap<(String, String), Uuid>,
    outbox: HashMap<Uuid, OutboxRecord>,
}

#[async_trait]
impl LedgerRepository for InMemoryLedgerRepository {
    async fn write_entry_with_outbox(
        &self,
        input: EntryWriteInput,
    ) -> Result<WriteResult, RepositoryError> {
        let mut guard = self.inner.write().await;
        if let Some(key) = &input.idempotency_key {
            if guard
                .idempotency_index
                .contains_key(&(input.entry_type.clone(), key.clone()))
            {
                return Err(RepositoryError::IdempotencyConflict);
            }
        }
        let next_position = guard
            .chain_tips
            .get(&input.entry_type)
            .map(|tip| tip.position + 1)
            .unwrap_or(1);

        if next_position == 1 && input.previous_hash.is_empty() {
            return Err(RepositoryError::ChainIntegrityViolation);
        }
        if next_position > 1 {
            let tip = guard
                .chain_tips
                .get(&input.entry_type)
                .ok_or(RepositoryError::ChainIntegrityViolation)?;
            if tip.hash != input.previous_hash {
                return Err(RepositoryError::ChainIntegrityViolation);
            }
        }

        let entry_id = Uuid::new_v4();
        let outbox_id = Uuid::new_v4();
        let entry_hash = canonical_entry_hash(&CanonicalEntryHashInput {
            entry_id,
            entry_type: &input.entry_type,
            agent_id: &input.agent_id,
            content: &input.content,
            content_type: &input.content_type,
            source_id: &input.source_id,
            correlation_id: input.correlation_id.as_deref(),
            idempotency_key: input.idempotency_key.as_deref(),
            input_hash: input.input_hash.as_deref(),
            writer_signature: input.writer_signature.as_deref(),
            signer_key_reference: input.signer_key_reference.as_deref(),
            attestation_report: input.attestation_report.as_deref(),
            chain_position: next_position,
            written_ts_ms: input.written_ts.timestamp_millis(),
            previous_hash: &input.previous_hash,
        });
        let outbox_payload = ledger_written_payload(LedgerWrittenPayloadInput {
            entry_id: &entry_id,
            entry_type: &input.entry_type,
            agent_id: &input.agent_id,
            source_id: &input.source_id,
            entry_hash: &entry_hash,
            hash_version: ENTRY_HASH_VERSION,
            correlation_id: input.correlation_id.as_deref(),
            written_ts_ms: input.written_ts.timestamp_millis(),
        });
        let entry = LedgerEntryRecord {
            entry_id,
            entry_type: input.entry_type.clone(),
            agent_id: input.agent_id,
            content: input.content,
            content_type: input.content_type,
            source_id: input.source_id,
            correlation_id: input.correlation_id,
            idempotency_key: input.idempotency_key.clone(),
            input_hash: input.input_hash,
            writer_signature: input.writer_signature,
            signer_key_reference: input.signer_key_reference,
            attestation_report: input.attestation_report,
            hash_version: ENTRY_HASH_VERSION.to_string(),
            entry_hash: entry_hash.clone(),
            previous_hash: input.previous_hash,
            chain_position: next_position,
            written_ts: input.written_ts,
        };
        let outbox = OutboxRecord {
            outbox_id,
            entry_id,
            entry_type: input.entry_type.clone(),
            payload: outbox_payload,
            status: OutboxStatus::Pending,
            attempt_count: 0,
        };

        guard.entries.insert(entry_id, entry.clone());
        guard
            .ordered_by_type
            .entry(input.entry_type.clone())
            .or_default()
            .push(entry_id);
        guard.chain_tips.insert(
            input.entry_type,
            ChainTip {
                entry_id,
                hash: entry_hash,
                hash_version: ENTRY_HASH_VERSION.to_string(),
                position: next_position,
                written_ts: entry.written_ts,
            },
        );
        if let Some(key) = input.idempotency_key {
            guard
                .idempotency_index
                .insert((entry.entry_type.clone(), key), entry_id);
        }
        if input.create_outbox {
            guard.outbox.insert(outbox_id, outbox.clone());
        }
        Ok(WriteResult {
            entry,
            outbox: input.create_outbox.then_some(outbox),
        })
    }

    async fn get_entry(&self, entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError> {
        self.inner
            .read()
            .await
            .entries
            .get(&entry_id)
            .cloned()
            .ok_or(RepositoryError::NotFound)
    }

    async fn query_entries(&self, query: EntryQuery) -> Result<QueryResult, RepositoryError> {
        let guard = self.inner.read().await;
        let mut values: Vec<LedgerEntryRecord> = guard.entries.values().cloned().collect();
        apply_query_filters(&mut values, &query);
        values.sort_by_key(|entry| (entry.written_ts.timestamp_millis(), entry.chain_position));
        if query.order == crate::repository::QueryOrder::Desc {
            values.reverse();
        }
        if query.omit_content {
            for entry in values.iter_mut() {
                entry.content = Vec::new();
            }
        }
        let total_count = values.len() as i64;
        let entries = values
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();
        Ok(QueryResult {
            entries,
            total_count: query.include_total_count.then_some(total_count),
        })
    }

    async fn get_chain_tip(&self, entry_type: &str) -> Result<ChainTip, RepositoryError> {
        self.inner
            .read()
            .await
            .chain_tips
            .get(entry_type)
            .cloned()
            .ok_or(RepositoryError::NotFound)
    }

    async fn get_chain_tip_anchor(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
        let guard = self.inner.read().await;
        Ok(guard.chain_tips.get(entry_type).map(|tip| ChainTipAnchor {
            entry_id: tip.entry_id,
            hash: tip.hash.clone(),
            position: tip.position,
        }))
    }

    async fn record_checkpoint(&self, checkpoint: &ChainCheckpoint) -> Result<(), RepositoryError> {
        let mut guard = self.inner.write().await;
        if let Some(existing) = guard.checkpoints.get(&checkpoint.entry_type) {
            if existing.to_position != checkpoint.from_position - 1 {
                return Err(RepositoryError::Conflict(
                    "checkpoint upsert rejected: not a contiguous extension".to_string(),
                ));
            }
        }
        guard
            .checkpoints
            .insert(checkpoint.entry_type.clone(), checkpoint.clone());
        Ok(())
    }

    async fn get_checkpoint(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainCheckpoint>, RepositoryError> {
        let guard = self.inner.read().await;
        Ok(guard.checkpoints.get(entry_type).cloned())
    }

    async fn get_entries_by_type_paged(
        &self,
        entry_type: &str,
        after_position: i64,
        limit: i64,
    ) -> Result<Vec<LedgerEntryRecord>, RepositoryError> {
        let guard = self.inner.read().await;
        let Some(ids) = guard.ordered_by_type.get(entry_type) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(entry) = guard.entries.get(id) {
                if entry.chain_position > after_position {
                    out.push(entry.clone());
                    if out.len() >= limit as usize {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    async fn get_entry_by_hash(
        &self,
        entry_type: &str,
        entry_hash: &str,
    ) -> Result<LedgerEntryRecord, RepositoryError> {
        let guard = self.inner.read().await;
        guard
            .entries
            .values()
            .find(|e| e.entry_type == entry_type && e.entry_hash == entry_hash)
            .cloned()
            .ok_or(RepositoryError::NotFound)
    }

    async fn find_idempotent(
        &self,
        entry_type: &str,
        idempotency_key: &str,
    ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
        let guard = self.inner.read().await;
        let Some(entry_id) = guard
            .idempotency_index
            .get(&(entry_type.to_string(), idempotency_key.to_string()))
        else {
            return Ok(None);
        };
        Ok(guard.entries.get(entry_id).cloned())
    }

    async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
        let guard = self.inner.read().await;
        Ok(guard
            .outbox
            .values()
            .filter(|record| record.status == OutboxStatus::Pending)
            .cloned()
            .collect())
    }

    async fn mark_outbox_delivered(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let mut guard = self.inner.write().await;
        let Some(record) = guard.outbox.get_mut(&outbox_id) else {
            return Err(RepositoryError::NotFound);
        };
        record.status = OutboxStatus::Delivered;
        Ok(())
    }

    async fn increment_outbox_attempt(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let mut guard = self.inner.write().await;
        let Some(record) = guard.outbox.get_mut(&outbox_id) else {
            return Err(RepositoryError::NotFound);
        };
        record.attempt_count += 1;
        Ok(())
    }

    async fn mark_outbox_failed(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let mut guard = self.inner.write().await;
        let Some(record) = guard.outbox.get_mut(&outbox_id) else {
            return Err(RepositoryError::NotFound);
        };
        record.status = OutboxStatus::Failed;
        Ok(())
    }

    async fn expire_stale_pending_outbox(
        &self,
        _created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError> {
        // The in-memory store does not track created_ts; the sweep contract
        // under test is the status transition and the row bound, so the
        // timestamp filter is honoured by the postgres implementation only.
        let mut guard = self.inner.write().await;
        let mut expired: u64 = 0;
        for record in guard.outbox.values_mut() {
            if expired >= limit as u64 {
                break;
            }
            if record.status == OutboxStatus::Pending {
                record.status = OutboxStatus::Failed;
                expired += 1;
            }
        }
        Ok(expired)
    }

    async fn purge_failed_outbox(
        &self,
        _created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError> {
        let mut guard = self.inner.write().await;
        let failed: Vec<Uuid> = guard
            .outbox
            .iter()
            .filter(|(_, record)| record.status == OutboxStatus::Failed)
            .take(limit as usize)
            .map(|(id, _)| *id)
            .collect();
        let purged = failed.len() as u64;
        for id in failed {
            guard.outbox.remove(&id);
        }
        Ok(purged)
    }

    async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
        let guard = self.inner.read().await;
        // Include chains that only exist as persisted tip anchors: a chain
        // whose entries were deleted out of band must stay visible to the
        // background verifier so the anchor check can flag it.
        let mut types: Vec<String> = guard
            .ordered_by_type
            .keys()
            .chain(guard.chain_tips.keys())
            .cloned()
            .collect();
        types.sort();
        types.dedup();
        Ok(types)
    }
}

pub struct LedgerWrittenPayloadInput<'a> {
    pub entry_id: &'a Uuid,
    pub entry_type: &'a str,
    pub agent_id: &'a str,
    pub source_id: &'a str,
    pub entry_hash: &'a str,
    pub hash_version: &'a str,
    pub correlation_id: Option<&'a str>,
    pub written_ts_ms: i64,
}

pub fn ledger_written_payload(input: LedgerWrittenPayloadInput<'_>) -> String {
    json!({
        "event_id": Uuid::new_v4().to_string(),
        "event_type": "LEDGER_ENTRY_WRITTEN",
        "entry_id": input.entry_id.to_string(),
        "entry_type": input.entry_type,
        "agent_id": input.agent_id,
        "source_id": input.source_id,
        "entry_hash": input.entry_hash,
        "hash_version": input.hash_version,
        "correlation_id": input.correlation_id,
        "written_ts": input.written_ts_ms,
        "schema_version": "1.0.0"
    })
    .to_string()
}

fn apply_query_filters(entries: &mut Vec<LedgerEntryRecord>, query: &EntryQuery) {
    if let Some(filter) = query.entry_type_prefix.as_deref() {
        entries.retain(|entry| entry.entry_type.starts_with(filter));
    }
    if let Some(filter) = query.agent_id.as_deref() {
        entries.retain(|entry| entry.agent_id == filter);
    }
    if let Some(filter) = query.source_id.as_deref() {
        entries.retain(|entry| entry.source_id == filter);
    }
    if let Some(filter) = query.correlation_id.as_deref() {
        entries.retain(|entry| entry.correlation_id.as_deref() == Some(filter));
    }
    if let Some(from) = query.from_ts_ms {
        entries.retain(|entry| entry.written_ts.timestamp_millis() >= from);
    }
    if let Some(to) = query.to_ts_ms {
        entries.retain(|entry| entry.written_ts.timestamp_millis() <= to);
    }
}

#[cfg(test)]
impl InMemoryLedgerRepository {
    /// Simulates an out-of-band SQL DELETE of every entry in a chain while
    /// leaving the persisted tip anchor in place, exactly like deleting rows
    /// from `ledger_entries` without touching `ledger_chain_tips`.
    /// Returns the number of entries removed.
    pub async fn test_delete_entries_for_type(&self, entry_type: &str) -> usize {
        self.test_delete_entries_from_position(entry_type, 1).await
    }

    /// Simulates an out-of-band SQL DELETE of the chain tail: removes every
    /// entry at or after `position` while leaving the tip anchor in place.
    /// Returns the number of entries removed.
    pub async fn test_delete_entries_from_position(
        &self,
        entry_type: &str,
        position: i64,
    ) -> usize {
        let mut g = self.inner.write().await;
        let ids: Vec<Uuid> = match g.ordered_by_type.get(entry_type) {
            Some(ids) => ids.clone(),
            None => return 0,
        };
        let mut removed = 0;
        for id in ids {
            let delete = g
                .entries
                .get(&id)
                .map(|entry| entry.chain_position >= position)
                .unwrap_or(false);
            if delete {
                g.entries.remove(&id);
                g.idempotency_index.retain(|_, stored_id| *stored_id != id);
                if let Some(list) = g.ordered_by_type.get_mut(entry_type) {
                    list.retain(|entry_id| *entry_id != id);
                }
                removed += 1;
            }
        }
        removed
    }

    /// Simulates a deployment that never persisted a tip anchor for existing
    /// entries (pre-migration state): entries remain, the anchor row is gone.
    pub async fn test_drop_tip_anchor(&self, entry_type: &str) -> bool {
        self.inner
            .write()
            .await
            .chain_tips
            .remove(entry_type)
            .is_some()
    }

    /// Corrupts a stored entry hash (tests only).
    pub async fn test_corrupt_entry_hash(&self, entry_id: Uuid) -> bool {
        let mut g = self.inner.write().await;
        if let Some(e) = g.entries.get_mut(&entry_id) {
            e.entry_hash = "tampered-hash".to_string();
            return true;
        }
        false
    }

    /// Corrupts stored correlation metadata (tests only).
    pub async fn test_corrupt_correlation_id(&self, entry_id: Uuid, correlation_id: &str) -> bool {
        let mut g = self.inner.write().await;
        if let Some(e) = g.entries.get_mut(&entry_id) {
            e.correlation_id = Some(correlation_id.to_string());
            return true;
        }
        false
    }

    /// Corrupts stored proof material (tests only).
    pub async fn test_corrupt_writer_signature(&self, entry_id: Uuid) -> bool {
        let mut g = self.inner.write().await;
        if let Some(e) = g.entries.get_mut(&entry_id) {
            e.writer_signature = Some(b"tampered-signature".to_vec());
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    #[tokio::test]
    async fn writes_and_reads_entry_with_tip_and_outbox() {
        let repo = InMemoryLedgerRepository::default();
        let result = repo
            .write_entry_with_outbox(EntryWriteInput {
                entry_type: "TYPE".to_string(),
                agent_id: "agent".to_string(),
                content: b"payload".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "source".to_string(),
                correlation_id: None,
                idempotency_key: Some("idem".to_string()),
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
                previous_hash: "genesis".to_string(),
                written_ts: Utc::now(),
                create_outbox: true,
            })
            .await
            .expect("write");
        let fetched = repo.get_entry(result.entry.entry_id).await.expect("get");
        assert!(!fetched.entry_hash.is_empty());
        let tip = repo.get_chain_tip("TYPE").await.expect("tip");
        assert_eq!(tip.position, 1);
        let pending = repo.pending_outbox().await.expect("outbox");
        assert_eq!(pending.len(), 1);
        repo.mark_outbox_delivered(result.outbox.expect("created outbox").outbox_id)
            .await
            .expect("mark delivered");
        let pending_after = repo.pending_outbox().await.expect("outbox");
        assert!(pending_after.is_empty());
    }

    #[tokio::test]
    async fn outbox_sweep_expires_pending_then_purges_failed() {
        let repo = InMemoryLedgerRepository::default();
        let mut previous_hash = "genesis".to_string();
        for i in 0..5 {
            let result = repo
                .write_entry_with_outbox(EntryWriteInput {
                    entry_type: "TYPE".to_string(),
                    agent_id: "agent".to_string(),
                    content: format!("{{\"seq\": {i}}}").into_bytes(),
                    content_type: "application/json".to_string(),
                    source_id: "source".to_string(),
                    correlation_id: None,
                    idempotency_key: Some(format!("sweep-{i}")),
                    input_hash: None,
                    writer_signature: None,
                    signer_key_reference: None,
                    attestation_report: None,
                    previous_hash: previous_hash.clone(),
                    written_ts: Utc::now(),
                    create_outbox: true,
                })
                .await
                .expect("write");
            previous_hash = result.entry.entry_hash.clone();
        }
        assert_eq!(repo.pending_outbox().await.expect("pending").len(), 5);

        // The in-memory store ignores the timestamp; the postgres
        // implementation honours it. The contract under test is the status
        // transition and the row bound.
        let expired = repo
            .expire_stale_pending_outbox(0.0, 3)
            .await
            .expect("expire");
        assert_eq!(expired, 3, "the batch limit bounds one pass");
        assert_eq!(repo.pending_outbox().await.expect("pending").len(), 2);

        let expired_rest = repo
            .expire_stale_pending_outbox(0.0, 3)
            .await
            .expect("expire");
        assert_eq!(expired_rest, 2);

        let purged = repo.purge_failed_outbox(0.0, 10).await.expect("purge");
        assert_eq!(purged, 5, "all FAILED rows are purgeable");
        assert_eq!(repo.pending_outbox().await.expect("pending").len(), 0);
    }

    #[tokio::test]
    async fn sweep_once_respects_disabled_ttls() {
        let repo = InMemoryLedgerRepository::default();
        repo.write_entry_with_outbox(EntryWriteInput {
            entry_type: "TYPE".to_string(),
            agent_id: "agent".to_string(),
            content: b"payload".to_vec(),
            content_type: "application/json".to_string(),
            source_id: "source".to_string(),
            correlation_id: None,
            idempotency_key: Some("sweep-disabled".to_string()),
            input_hash: None,
            writer_signature: None,
            signer_key_reference: None,
            attestation_report: None,
            previous_hash: "genesis".to_string(),
            written_ts: Utc::now(),
            create_outbox: true,
        })
        .await
        .expect("write");

        // TTL 0 disables the phase: nothing expires, nothing purges.
        let (expired, purged) = crate::outbox_sweep::sweep_once(&repo, 0, 0, 10)
            .await
            .expect("sweep");
        assert_eq!(expired, 0);
        assert_eq!(purged, 0);
        assert_eq!(repo.pending_outbox().await.expect("pending").len(), 1);

        // With TTLs enabled the single pass expires the stale row and then
        // purges it: expiry runs before purge within the same pass, and a
        // row that already failed its TTL is also past the purge horizon.
        let (expired, purged) = crate::outbox_sweep::sweep_once(&repo, 1, 1, 10)
            .await
            .expect("sweep");
        assert_eq!(expired, 1);
        assert_eq!(purged, 1);
        assert_eq!(repo.pending_outbox().await.expect("pending").len(), 0);
    }

    #[tokio::test]
    async fn writes_entry_without_outbox_when_delivery_is_disabled() {
        let repo = InMemoryLedgerRepository::default();
        let result = repo
            .write_entry_with_outbox(EntryWriteInput {
                entry_type: "TYPE.NO.OUTBOX".to_string(),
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
                previous_hash: "genesis".to_string(),
                written_ts: Utc::now(),
                create_outbox: false,
            })
            .await
            .expect("write");

        assert!(result.outbox.is_none());
        assert!(repo.pending_outbox().await.expect("outbox").is_empty());
        assert!(repo.get_entry(result.entry.entry_id).await.is_ok());
    }

    #[tokio::test]
    async fn rejects_chain_integrity_violation() {
        let repo = InMemoryLedgerRepository::default();
        let _ = repo
            .write_entry_with_outbox(EntryWriteInput {
                entry_type: "TYPE".to_string(),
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
                previous_hash: "genesis".to_string(),
                written_ts: Utc::now(),
                create_outbox: true,
            })
            .await
            .expect("first");
        let err = repo
            .write_entry_with_outbox(EntryWriteInput {
                entry_type: "TYPE".to_string(),
                agent_id: "agent".to_string(),
                content: b"payload-2".to_vec(),
                content_type: "application/json".to_string(),
                source_id: "source".to_string(),
                correlation_id: None,
                idempotency_key: None,
                input_hash: None,
                writer_signature: None,
                signer_key_reference: None,
                attestation_report: None,
                previous_hash: "wrong-prev".to_string(),
                written_ts: Utc::now(),
                create_outbox: true,
            })
            .await
            .expect_err("should fail");
        assert!(matches!(err, RepositoryError::ChainIntegrityViolation));
    }
}
