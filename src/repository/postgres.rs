use async_trait::async_trait;
use deadpool_postgres::Pool;
use postgres_types::Json;
use serde_json::Value;
use tokio_postgres::error::SqlState;
use tokio_postgres::Row;
use tracing::warn;
use uuid::Uuid;

use super::{
    ledger_written_payload, ChainCheckpoint, ChainTip, ChainTipAnchor, EntryQuery, EntryWriteInput,
    LedgerEntryRecord, LedgerRepository, LedgerWrittenPayloadInput, OutboxRecord, OutboxStatus,
    QueryResult, RepositoryError, WriteResult,
};
use crate::crypto::{
    advisory_lock_key, canonical_entry_hash, CanonicalEntryHashInput, ENTRY_HASH_VERSION,
};

pub struct PostgresLedgerRepository {
    pool: Pool,
}

/// Translate a database error into a repository error that keeps its cause.
///
/// The blanket `map_err(|_| RepositoryError::Unavailable)` used throughout
/// this file erased the cause of the failure that took paged reads down on
/// infra01: `SELECT COUNT(*)` exceeded the database's `statement_timeout`,
/// SQLSTATE 57014 was discarded, and clients were told the ledger was
/// unavailable — so they retried a query that could never finish and were
/// never told the truth. Only a failure with no server error (a broken
/// connection, pool exhaustion) is `Unavailable` now. A cancelled statement
/// is `Timeout`; anything else carries its SQLSTATE and message.
fn map_db_err(err: tokio_postgres::Error) -> RepositoryError {
    if let Some(db) = err.as_db_error() {
        if db.code() == &SqlState::QUERY_CANCELED {
            return RepositoryError::Timeout;
        }
        let message: String = db.message().chars().take(200).collect();
        return RepositoryError::QueryFailed(format!("{} ({})", message, db.code().code()));
    }
    RepositoryError::Unavailable
}

impl PostgresLedgerRepository {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn map_row_entry(row: &Row) -> LedgerEntryRecord {
        LedgerEntryRecord {
            entry_id: row.get("entry_id"),
            entry_type: row.get("entry_type"),
            agent_id: row.get("agent_id"),
            content: row.get("content"),
            content_type: row.get("content_type"),
            source_id: row.get("source_id"),
            correlation_id: row.get("correlation_id"),
            idempotency_key: row.get("idempotency_key"),
            input_hash: row.try_get("input_hash").ok().flatten(),
            writer_signature: row.try_get("writer_signature").ok().flatten(),
            signer_key_reference: row.try_get("signer_key_reference").ok().flatten(),
            attestation_report: row.try_get("attestation_report").ok().flatten(),
            hash_version: row.get("hash_version"),
            entry_hash: row.get("entry_hash"),
            previous_hash: row.get("previous_hash"),
            chain_position: row.get("chain_position"),
            written_ts: row.get("written_ts"),
        }
    }

    fn map_outbox_row(row: &Row) -> OutboxRecord {
        let status_raw: String = row.get("status");
        let status = match status_raw.to_ascii_uppercase().as_str() {
            "PENDING" => OutboxStatus::Pending,
            "DELIVERED" => OutboxStatus::Delivered,
            _ => OutboxStatus::Failed,
        };
        let payload_val: Value = row.get("payload");
        OutboxRecord {
            outbox_id: row.get("outbox_id"),
            entry_id: row.get("entry_id"),
            entry_type: row.get("entry_type"),
            payload: payload_val.to_string(),
            status,
            attempt_count: row.get("attempt_count"),
        }
    }

    /// Count the rows a filter matches, inside its own statement budget.
    ///
    /// `SET LOCAL` needs a transaction, so the count runs in one; it only
    /// reads, and the transaction is rolled back when the count is done.
    /// A count that exceeds the budget surfaces as
    /// `RepositoryError::Timeout`, which `query_entries` turns into an absent
    /// `total_count` rather than a failed page.
    async fn count_filtered(
        &self,
        client: &mut deadpool_postgres::Client,
        predicates: &QueryPredicates,
    ) -> Result<i64, RepositoryError> {
        let budget_ms = total_count_budget_ms();
        let tx = client
            .transaction()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {}", budget_ms))
            .await
            .map_err(map_db_err)?;
        let sql = format!(
            "SELECT COUNT(*)::BIGINT AS total_count
                 FROM are_ledger.ledger_entries
                 {}",
            predicates.where_clause
        );
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            predicates.refs().into_iter().collect();
        let row = tx.query_one(&sql, &refs).await.map_err(map_db_err)?;
        let count: i64 = row.get("total_count");
        let _ = tx.rollback().await;
        Ok(count)
    }
}

/// Budget for an opt-in `total_count`, in milliseconds. Lowering it is always
/// safe; the count is advisory and its absence is reported as absent.
fn total_count_budget_ms() -> u64 {
    std::env::var("ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(2_000)
}

/// The filters an `EntryQuery` actually carries, as a dynamic WHERE clause
/// with one parameter per *present* filter.
///
/// The previous shape — `($n::TEXT IS NULL OR col op $n)` with all six
/// parameters always bound — forced the planner to plan for the case where
/// every column is unfiltered, which defeated every index: the opt-in COUNT
/// degraded to a scan of the whole matched range and measured 5–9 s on
/// dense four-hour windows (null under its budget on roughly a third of
/// requests). With dynamic predicates each comparison is a plain
/// `col = $n` / range the planner can bind to
/// `idx_ledger_agent_source_ts_cover` or `idx_ledger_entry_type_ts_position`,
/// and the same count runs in tens of milliseconds. Parameter placeholders
/// are generated by this function only — never from client strings.
struct QueryPredicates {
    where_clause: String,
    params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>>,
}

fn build_predicates(query: &EntryQuery) -> QueryPredicates {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
    if let Some(prefix) = &query.entry_type_prefix {
        params.push(Box::new(prefix.clone()));
        clauses.push(format!("entry_type LIKE (${}::TEXT || '%')", params.len()));
    }
    if let Some(agent) = &query.agent_id {
        params.push(Box::new(agent.clone()));
        clauses.push(format!("agent_id = ${}", params.len()));
    }
    if let Some(source) = &query.source_id {
        params.push(Box::new(source.clone()));
        clauses.push(format!("source_id = ${}", params.len()));
    }
    if let Some(corr) = &query.correlation_id {
        params.push(Box::new(corr.clone()));
        clauses.push(format!("correlation_id = ${}", params.len()));
    }
    if let Some(from_ms) = query.from_ts_ms {
        params.push(Box::new(from_ms as f64 / 1000.0));
        clauses.push(format!(
            "written_ts >= to_timestamp(${}::DOUBLE PRECISION)",
            params.len()
        ));
    }
    if let Some(to_ms) = query.to_ts_ms {
        params.push(Box::new(to_ms as f64 / 1000.0));
        clauses.push(format!(
            "written_ts <= to_timestamp(${}::DOUBLE PRECISION)",
            params.len()
        ));
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join("\n                   AND "))
    };
    QueryPredicates {
        where_clause,
        params,
    }
}

impl QueryPredicates {
    /// References suitable for `tokio_postgres::query`/`query_one`.
    fn refs(&self) -> Vec<&(dyn tokio_postgres::types::ToSql + Sync)> {
        self.params
            .iter()
            .map(|p| &**p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect()
    }
}

#[async_trait]
impl LedgerRepository for PostgresLedgerRepository {
    async fn write_entry_with_outbox(
        &self,
        input: EntryWriteInput,
    ) -> Result<WriteResult, RepositoryError> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let tx = client
            .transaction()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;

        let lock_key = advisory_lock_key(&input.entry_type);
        tx.execute("SELECT pg_advisory_xact_lock($1::bigint)", &[&lock_key])
            .await
            .map_err(map_db_err)?;

        let tip_row = tx
            .query_opt(
                "SELECT entry_hash, chain_position
                 FROM are_ledger.ledger_entries
                 WHERE entry_type = $1
                 ORDER BY chain_position DESC
                 LIMIT 1",
                &[&input.entry_type],
            )
            .await
            .map_err(map_db_err)?;

        let next_position = match &tip_row {
            None => {
                if input.previous_hash.is_empty() {
                    let _ = tx.rollback().await;
                    return Err(RepositoryError::ChainIntegrityViolation);
                }
                1_i64
            }
            Some(row) => {
                let tip_hash: String = row.get("entry_hash");
                if tip_hash != input.previous_hash {
                    let _ = tx.rollback().await;
                    return Err(RepositoryError::ChainIntegrityViolation);
                }
                let pos: i64 = row.get("chain_position");
                pos + 1
            }
        };

        let entry_id = Uuid::new_v4();
        let outbox_id = Uuid::new_v4();
        let written_ts = input.written_ts;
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
            written_ts_ms: written_ts.timestamp_millis(),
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
            written_ts_ms: written_ts.timestamp_millis(),
        });
        let payload_json: Json<Value> =
            Json(serde_json::from_str::<Value>(&outbox_payload).map_err(|e| {
                RepositoryError::QueryFailed(format!("outbox payload is not valid JSON: {}", e))
            })?);

        if let Err(e) = tx
            .execute(
                "INSERT INTO are_ledger.ledger_entries (
                    entry_id, entry_type, agent_id, content, content_type, source_id,
                    correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
                &[
                    &entry_id,
                    &input.entry_type,
                    &input.agent_id,
                    &input.content,
                    &input.content_type,
                    &input.source_id,
                    &input.correlation_id,
                    &input.idempotency_key,
                    &input.input_hash,
                    &input.writer_signature,
                    &input.signer_key_reference,
                    &input.attestation_report,
                    &ENTRY_HASH_VERSION,
                    &entry_hash,
                    &input.previous_hash,
                    &next_position,
                    &written_ts,
                ],
            )
            .await
        {
            let _ = tx.rollback().await;
            if let Some(db) = e.as_db_error() {
                if db.code() == &SqlState::UNIQUE_VIOLATION {
                    if db.constraint() == Some("idx_ledger_idempotency") {
                        return Err(RepositoryError::IdempotencyConflict);
                    }
                    return Err(RepositoryError::ChainIntegrityViolation);
                }
            }
            return Err(map_db_err(e));
        }

        if input.create_outbox {
            if let Err(e) = tx
                .execute(
                    "INSERT INTO are_ledger.ledger_write_outbox (
                        outbox_id, entry_id, entry_type, payload, status, attempt_count
                    ) VALUES ($1, $2, $3, $4, 'PENDING', 0)",
                    &[&outbox_id, &entry_id, &input.entry_type, &payload_json],
                )
                .await
            {
                let _ = tx.rollback().await;
                return Err(map_db_err(e));
            }
        }

        // Maintain the persisted tip anchor in the same transaction as the
        // entry. The anchor is the tamper-evidence backstop: it records the
        // position and hash the chain reached, so out-of-band entry deletion
        // is detectable by verification instead of silently shortening the
        // chain. The WHERE guard keeps the anchor monotonically advancing;
        // a same-position rewrite (only possible after out-of-band deletion)
        // intentionally leaves the old anchor in place so the mismatch is
        // flagged during verification.
        if let Err(e) = tx
            .execute(
                "INSERT INTO are_ledger.ledger_chain_tips (
                    entry_type, last_entry_id, last_hash, last_position, updated_ts
                ) VALUES ($1, $2, $3, $4, NOW())
                ON CONFLICT (entry_type) DO UPDATE
                    SET last_entry_id = EXCLUDED.last_entry_id,
                        last_hash = EXCLUDED.last_hash,
                        last_position = EXCLUDED.last_position,
                        updated_ts = EXCLUDED.updated_ts
                    WHERE are_ledger.ledger_chain_tips.last_position < EXCLUDED.last_position",
                &[&input.entry_type, &entry_id, &entry_hash, &next_position],
            )
            .await
        {
            let _ = tx.rollback().await;
            return Err(map_db_err(e));
        }

        tx.commit().await.map_err(map_db_err)?;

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
            written_ts,
        };
        let outbox = OutboxRecord {
            outbox_id,
            entry_id,
            entry_type: input.entry_type,
            payload: outbox_payload,
            status: OutboxStatus::Pending,
            attempt_count: 0,
        };
        Ok(WriteResult {
            entry,
            outbox: input.create_outbox.then_some(outbox),
        })
    }

    async fn get_entry(&self, entry_id: Uuid) -> Result<LedgerEntryRecord, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT entry_id, entry_type, agent_id, content, content_type, source_id,
                        correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                 FROM are_ledger.ledger_entries WHERE entry_id = $1",
                &[&entry_id],
            )
            .await
            .map_err(map_db_err)?;
        row.map(|r| Self::map_row_entry(&r))
            .ok_or(RepositoryError::NotFound)
    }

    async fn query_entries(&self, query: EntryQuery) -> Result<QueryResult, RepositoryError> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let limit = query.limit as i64;
        let offset = query.offset as i64;
        let predicates = build_predicates(&query);
        // The count is the expensive half of this call: it scans every row the
        // filter matches, while the page reads `limit` rows from an index. It
        // is therefore opt-in, and when asked for it runs under its own budget
        // so that a slow count degrades to "not counted" instead of failing a
        // page that was cheap to produce.
        let total_count = if query.include_total_count {
            match self.count_filtered(&mut client, &predicates).await {
                Ok(count) => Some(count),
                Err(RepositoryError::Timeout) => {
                    warn!(
                        "total_count omitted: COUNT exceeded its {}ms budget",
                        total_count_budget_ms()
                    );
                    None
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };

        let order_clause = match query.order {
            crate::repository::QueryOrder::Asc => "ORDER BY written_ts, chain_position",
            // Fixed fragment: the planner pairs DESC with a backward scan of
            // idx_ledger_written_ts, so recent-heavy entry types return in
            // milliseconds instead of scanning past the table's history.
            crate::repository::QueryOrder::Desc => "ORDER BY written_ts DESC, chain_position DESC",
        };
        // Fixed fragment: a metadata-only page selects a blank bytea so the
        // TOASTed content column is never fetched.
        let content_expr = if query.omit_content {
            "''::bytea"
        } else {
            "content"
        };
        let mut page_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            predicates.refs().into_iter().collect();
        let limit_idx = page_params.len() + 1;
        let offset_idx = page_params.len() + 2;
        page_params.push(&limit);
        page_params.push(&offset);
        let rows = client
            .query(
                &format!(
                    "SELECT entry_id, entry_type, agent_id, {content_expr} AS content, content_type, source_id,
                        correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                 FROM are_ledger.ledger_entries
                 {where_clause}
                 {order_clause}
                 LIMIT ${limit_idx} OFFSET ${offset_idx}",
                    where_clause = predicates.where_clause,
                ),
                &page_params,
            )
            .await
            .map_err(map_db_err)?;
        Ok(QueryResult {
            entries: rows.iter().map(Self::map_row_entry).collect(),
            total_count,
        })
    }

    async fn get_chain_tip(&self, entry_type: &str) -> Result<ChainTip, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT entry_id, entry_hash, hash_version, chain_position, written_ts
                 FROM are_ledger.ledger_entries
                 WHERE entry_type = $1
                 ORDER BY chain_position DESC
                 LIMIT 1",
                &[&entry_type],
            )
            .await
            .map_err(map_db_err)?;
        let row = row.ok_or(RepositoryError::NotFound)?;
        Ok(ChainTip {
            entry_id: row.get("entry_id"),
            hash: row.get("entry_hash"),
            hash_version: row.get("hash_version"),
            position: row.get("chain_position"),
            written_ts: row.get("written_ts"),
        })
    }

    async fn get_chain_tip_anchor(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainTipAnchor>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT last_entry_id, last_hash, last_position
                 FROM are_ledger.ledger_chain_tips
                 WHERE entry_type = $1",
                &[&entry_type],
            )
            .await
            .map_err(map_db_err)?;
        Ok(row.map(|row| ChainTipAnchor {
            entry_id: row.get("last_entry_id"),
            hash: row.get("last_hash"),
            position: row.get("last_position"),
        }))
    }

    async fn record_checkpoint(&self, checkpoint: &ChainCheckpoint) -> Result<(), RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        // Upsert, not overwrite-at-any-cost: a conflicting row that is not a
        // contiguous extension is a repository error, so a replayed or
        // misordered export can never silently narrow the recorded prefix.
        let n = client
            .execute(
                "INSERT INTO are_ledger.ledger_checkpoints
                     (entry_type, from_position, to_position, first_entry_id,
                      first_entry_hash, last_entry_id, last_entry_hash,
                      rows_archived, manifest_path, manifest_sha256, archived_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now())
                 ON CONFLICT (entry_type) DO UPDATE
                     SET from_position = EXCLUDED.from_position,
                         to_position = EXCLUDED.to_position,
                         first_entry_id = EXCLUDED.first_entry_id,
                         first_entry_hash = EXCLUDED.first_entry_hash,
                         last_entry_id = EXCLUDED.last_entry_id,
                         last_entry_hash = EXCLUDED.last_entry_hash,
                         rows_archived = EXCLUDED.rows_archived,
                         manifest_path = EXCLUDED.manifest_path,
                         manifest_sha256 = EXCLUDED.manifest_sha256,
                         archived_at = now()
                     WHERE are_ledger.ledger_checkpoints.to_position
                           = EXCLUDED.from_position - 1",
                &[
                    &checkpoint.entry_type,
                    &checkpoint.from_position,
                    &checkpoint.to_position,
                    &checkpoint.first_entry_id,
                    &checkpoint.first_entry_hash,
                    &checkpoint.last_entry_id,
                    &checkpoint.last_entry_hash,
                    &checkpoint.rows_archived,
                    &checkpoint.manifest_path,
                    &checkpoint.manifest_sha256,
                ],
            )
            .await
            .map_err(map_db_err)?;
        if n == 0 {
            return Err(RepositoryError::Conflict(
                "checkpoint upsert rejected: not a contiguous extension".to_string(),
            ));
        }
        Ok(())
    }

    async fn get_checkpoint(
        &self,
        entry_type: &str,
    ) -> Result<Option<ChainCheckpoint>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT entry_type, from_position, to_position, first_entry_id,
                        first_entry_hash, last_entry_id, last_entry_hash,
                        rows_archived, manifest_path, manifest_sha256
                 FROM are_ledger.ledger_checkpoints
                 WHERE entry_type = $1",
                &[&entry_type],
            )
            .await
            .map_err(map_db_err)?;
        Ok(row.map(|row| ChainCheckpoint {
            entry_type: row.get("entry_type"),
            from_position: row.get("from_position"),
            to_position: row.get("to_position"),
            first_entry_id: row.get("first_entry_id"),
            first_entry_hash: row.get("first_entry_hash"),
            last_entry_id: row.get("last_entry_id"),
            last_entry_hash: row.get("last_entry_hash"),
            rows_archived: row.get("rows_archived"),
            manifest_path: row.get("manifest_path"),
            manifest_sha256: row.get("manifest_sha256"),
        }))
    }

    async fn get_entries_by_type_paged(
        &self,
        entry_type: &str,
        after_position: i64,
        limit: i64,
    ) -> Result<Vec<LedgerEntryRecord>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let rows = client
            .query(
                "SELECT entry_id, entry_type, agent_id, content, content_type, source_id,
                        correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                 FROM are_ledger.ledger_entries
                 WHERE entry_type = $1 AND chain_position > $2
                 ORDER BY chain_position
                 LIMIT $3",
                &[&entry_type, &after_position, &limit],
            )
            .await
            .map_err(map_db_err)?;
        Ok(rows.iter().map(Self::map_row_entry).collect())
    }

    async fn get_entry_by_hash(
        &self,
        entry_type: &str,
        entry_hash: &str,
    ) -> Result<LedgerEntryRecord, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT entry_id, entry_type, agent_id, content, content_type, source_id,
                        correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                 FROM are_ledger.ledger_entries
                 WHERE entry_type = $1 AND entry_hash = $2",
                &[&entry_type, &entry_hash],
            )
            .await
            .map_err(map_db_err)?;
        row.map(|r| Self::map_row_entry(&r))
            .ok_or(RepositoryError::NotFound)
    }

    async fn find_idempotent(
        &self,
        entry_type: &str,
        idempotency_key: &str,
    ) -> Result<Option<LedgerEntryRecord>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let row = client
            .query_opt(
                "SELECT entry_id, entry_type, agent_id, content, content_type, source_id,
                        correlation_id, idempotency_key, input_hash, writer_signature, signer_key_reference, attestation_report, hash_version, entry_hash, previous_hash, chain_position, written_ts
                 FROM are_ledger.ledger_entries
                 WHERE entry_type = $1 AND idempotency_key = $2",
                &[&entry_type, &idempotency_key],
            )
            .await
            .map_err(map_db_err)?;
        Ok(row.map(|r| Self::map_row_entry(&r)))
    }

    async fn pending_outbox(&self) -> Result<Vec<OutboxRecord>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let rows = client
            .query(
                "SELECT outbox_id, entry_id, entry_type, payload, status, attempt_count
                 FROM are_ledger.ledger_write_outbox
                 WHERE status = 'PENDING'
                 ORDER BY created_ts",
                &[],
            )
            .await
            .map_err(map_db_err)?;
        Ok(rows.iter().map(Self::map_outbox_row).collect())
    }

    async fn mark_outbox_delivered(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let n = client
            .execute(
                "UPDATE are_ledger.ledger_write_outbox
                 SET status = 'DELIVERED'
                 WHERE outbox_id = $1 AND status = 'PENDING'",
                &[&outbox_id],
            )
            .await
            .map_err(map_db_err)?;
        if n == 0 {
            return Err(RepositoryError::NotFound);
        }
        Ok(())
    }

    async fn increment_outbox_attempt(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let n = client
            .execute(
                "UPDATE are_ledger.ledger_write_outbox
                 SET attempt_count = attempt_count + 1,
                     last_attempt_ts = NOW()
                 WHERE outbox_id = $1",
                &[&outbox_id],
            )
            .await
            .map_err(map_db_err)?;
        if n == 0 {
            return Err(RepositoryError::NotFound);
        }
        Ok(())
    }

    async fn mark_outbox_failed(&self, outbox_id: Uuid) -> Result<(), RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let n = client
            .execute(
                "UPDATE are_ledger.ledger_write_outbox
                 SET status = 'FAILED'
                 WHERE outbox_id = $1",
                &[&outbox_id],
            )
            .await
            .map_err(map_db_err)?;
        if n == 0 {
            return Err(RepositoryError::NotFound);
        }
        Ok(())
    }

    async fn expire_stale_pending_outbox(
        &self,
        created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        // Served by the partial index (status, created_ts) WHERE PENDING;
        // bounded by `limit` so the statement stays well inside the
        // statement_timeout even against a fossilized backlog.
        let n = client
            .execute(
                "WITH stale AS (
                     SELECT outbox_id
                     FROM are_ledger.ledger_write_outbox
                     WHERE status = 'PENDING'
                       AND created_ts < to_timestamp($1::DOUBLE PRECISION)
                     LIMIT $2
                 )
                 UPDATE are_ledger.ledger_write_outbox o
                 SET status = 'FAILED',
                     last_attempt_ts = NOW()
                 FROM stale
                 WHERE o.outbox_id = stale.outbox_id
                   AND o.status = 'PENDING'",
                &[&created_before_seconds, &limit],
            )
            .await
            .map_err(map_db_err)?;
        Ok(n as u64)
    }

    async fn purge_failed_outbox(
        &self,
        created_before_seconds: f64,
        limit: i64,
    ) -> Result<u64, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        // The sweep purges FAILED rows on a regular cadence, so this scan
        // runs over a table the sweep keeps small; the bound also keeps the
        // statement inside the statement_timeout.
        let n = client
            .execute(
                "WITH stale AS (
                     SELECT outbox_id
                     FROM are_ledger.ledger_write_outbox
                     WHERE status = 'FAILED'
                       AND created_ts < to_timestamp($1::DOUBLE PRECISION)
                     LIMIT $2
                 )
                 DELETE FROM are_ledger.ledger_write_outbox o
                 USING stale
                 WHERE o.outbox_id = stale.outbox_id",
                &[&created_before_seconds, &limit],
            )
            .await
            .map_err(map_db_err)?;
        Ok(n as u64)
    }

    async fn get_distinct_entry_types(&self) -> Result<Vec<String>, RepositoryError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let rows = client
            .query(
                // Loose index scan (recursive CTE) over the entry_type index:
                // one index probe per distinct chain instead of a full scan.
                // A plain SELECT DISTINCT walks every row of the entries
                // table and times out on large ledgers, which used to stall
                // the background verifier (it now fails closed, but it
                // should actually run). Union the persisted tip anchors:
                // a chain whose entries were deleted out of band disappears
                // from the entries table and would otherwise vanish from
                // background verification entirely, even though its anchor
                // still records that the chain existed. Enumerating the
                // union lets the verifier reach those chains and flag them
                // (tip_entry_missing).
                "WITH RECURSIVE entry_types AS (
                     (SELECT entry_type FROM are_ledger.ledger_entries
                      ORDER BY entry_type LIMIT 1)
                     UNION ALL
                     SELECT (
                         SELECT next_type.entry_type
                         FROM are_ledger.ledger_entries next_type
                         WHERE next_type.entry_type > entry_types.entry_type
                         ORDER BY next_type.entry_type
                         LIMIT 1
                     )
                     FROM entry_types
                     WHERE entry_types.entry_type IS NOT NULL
                 )
                 SELECT entry_type FROM entry_types WHERE entry_type IS NOT NULL
                 UNION
                 SELECT entry_type FROM are_ledger.ledger_chain_tips
                 ORDER BY entry_type",
                &[],
            )
            .await
            .map_err(map_db_err)?;
        Ok(rows.iter().map(|r| r.get("entry_type")).collect())
    }
}
