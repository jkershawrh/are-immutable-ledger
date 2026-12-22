//! Verified checkpoint export for the tiered retention design
//! (docs/retention-and-archival.md, Tier 2 points 1-4).
//!
//! `export_chain` walks a chain range, writes every entry (including all
//! hash material) as JSONL, and verifies each entry hash and chain link
//! while exporting. It never writes to the database. Pruning stays refused
//! until the verifier-awareness requirements (points 5-7) exist; this module
//! is the prerequisite, never the license.

use std::path::PathBuf;

use anyhow::Context as _;
use chrono::Utc;

use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::crypto::{canonical_entry_hash_for_version, sha256_hex, CanonicalEntryHashInput};
use crate::repository::{LedgerRepository, RepositoryError};

/// Batch size for the export walk - matches the verifier's own batch shape.
pub const BATCH_SIZE: i64 = 500;

pub struct ChainReport {
    pub entry_type: String,
    pub from_position: i64,
    pub to_position: i64,
    pub first_entry_id: Option<uuid::Uuid>,
    pub first_entry_hash: Option<String>,
    pub last_entry_id: Option<uuid::Uuid>,
    pub last_entry_hash: Option<String>,
    pub rows: i64,
    pub verified: bool,
    pub failure_reason: String,
    pub file: PathBuf,
    pub file_sha256: String,
    pub file_bytes: u64,
}

pub fn report_json(r: &ChainReport) -> serde_json::Value {
    json!({
        "entry_type": r.entry_type,
        "from_position": r.from_position,
        "to_position": r.to_position,
        "first_entry_id": r.first_entry_id,
        "first_entry_hash": r.first_entry_hash,
        "last_entry_id": r.last_entry_id,
        "last_entry_hash": r.last_entry_hash,
        "rows": r.rows,
        "verified": r.verified,
        "failure_reason": r.failure_reason,
        "file": r.file.display().to_string(),
        "file_sha256": r.file_sha256,
        "file_bytes": r.file_bytes,
    })
}

pub fn genesis_hash() -> String {
    sha256_hex(
        std::env::var("ARE_LEDGER_GENESIS_HASH_INPUT")
            .unwrap_or_else(|_| "ARE_LEDGER_GENESIS".to_string())
            .as_bytes(),
    )
}

pub fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn hex_digest(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

pub async fn export_chain<R: LedgerRepository + ?Sized>(
    repo: &R,
    chain: &str,
    to_position: Option<i64>,
    max_age_hours: Option<i64>,
    genesis: &str,
    out_dir: &PathBuf,
) -> anyhow::Result<ChainReport> {
    let limit = match to_position {
        Some(pos) => pos,
        None => match repo.get_chain_tip_anchor(chain).await {
            Ok(Some(anchor)) => anchor.position,
            Ok(None) => {
                return Ok(ChainReport {
                    entry_type: chain.to_string(),
                    from_position: 0,
                    to_position: 0,
                    first_entry_id: None,
                    first_entry_hash: None,
                    last_entry_id: None,
                    last_entry_hash: None,
                    rows: 0,
                    verified: true,
                    failure_reason: "no_tip_anchor (empty chain)".to_string(),
                    file: PathBuf::new(),
                    file_sha256: String::new(),
                    file_bytes: 0,
                });
            }
            Err(e) => return Err(anyhow::anyhow!(e.to_string())),
        },
    };
    if limit < 1 {
        anyhow::bail!("to_position must be >= 1");
    }
    let age_cutoff_ms = max_age_hours.map(|h| (Utc::now().timestamp_millis() - h * 3_600_000));

    tokio::fs::create_dir_all(out_dir)
        .await
        .with_context(|| format!("creating {out_dir:?}"))?;
    let file = out_dir.join(format!("{}.jsonl", chain.replace('/', "_")));
    let mut writer = tokio::io::BufWriter::new(
        tokio::fs::File::create(&file)
            .await
            .with_context(|| format!("creating {}", file.display()))?,
    );

    let mut prev_hash = genesis.to_string();
    let mut after_position: i64 = 0;
    let mut expected_position: i64 = 1;
    let mut rows: i64 = 0;
    let mut first: Option<(uuid::Uuid, String)> = None;
    let mut last: Option<(uuid::Uuid, String)> = None;
    let mut verified = true;
    let mut failure_reason = String::new();
    let mut hasher = Sha256::new();

    'walk: loop {
        let batch = match repo
            .get_entries_by_type_paged(chain, after_position, BATCH_SIZE)
            .await
        {
            Ok(batch) => batch,
            Err(RepositoryError::Timeout) if rows > 0 => {
                // Bounded statement budget: resume from the last verified
                // position on the next run. This run reports what it got.
                break;
            }
            Err(e) => return Err(anyhow::anyhow!(e.to_string())),
        };
        if batch.is_empty() {
            break;
        }
        for entry in &batch {
            if let Some(cutoff) = age_cutoff_ms {
                if entry.written_ts.timestamp_millis() > cutoff {
                    // Reached the age boundary: the export ends here.
                    break 'walk;
                }
            }
            if entry.chain_position > limit {
                break 'walk;
            }
            if !verify_entry(entry, &prev_hash, expected_position) {
                verified = false;
                failure_reason = format!(
                    "verification failed at position {} (entry {}): hash or chain link mismatch",
                    entry.chain_position, entry.entry_id
                );
                break 'walk;
            }
            let line = entry_json(entry);
            let mut bytes = serde_json::to_vec(&line)?;
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            hasher.update(&bytes);
            prev_hash = entry.entry_hash.clone();
            after_position = entry.chain_position;
            expected_position = entry.chain_position + 1;
            rows += 1;
            if first.is_none() {
                first = Some((entry.entry_id, entry.entry_hash.clone()));
            }
            last = Some((entry.entry_id, entry.entry_hash.clone()));
        }
    }
    writer.flush().await?;
    drop(writer);

    let file_bytes = tokio::fs::metadata(&file).await?.len();
    let file_sha256 = hex_digest(&hasher.finalize());

    Ok(ChainReport {
        entry_type: chain.to_string(),
        from_position: 1,
        to_position: after_position,
        first_entry_id: first.as_ref().map(|(id, _)| *id),
        first_entry_hash: first.as_ref().map(|(_, h)| h.clone()),
        last_entry_id: last.as_ref().map(|(id, _)| *id),
        last_entry_hash: last.as_ref().map(|(_, h)| h.clone()),
        rows,
        verified: verified && rows > 0,
        failure_reason: if rows == 0 && failure_reason.is_empty() {
            "no entries exported".to_string()
        } else {
            failure_reason
        },
        file,
        file_sha256,
        file_bytes,
    })
}

/// Mirrors service::verify_chain's per-entry checks: the stored entry hash
/// must recompute from the record fields, the chain link must point at the
/// previously verified entry (or the genesis hash at position 1), and the
/// positions must be a gapless sequence.
fn verify_entry(
    entry: &crate::repository::LedgerEntryRecord,
    prev_hash: &str,
    expected_position: i64,
) -> bool {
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
    recomputed.as_deref() == Some(entry.entry_hash.as_str())
        && entry.previous_hash == prev_hash
        && entry.chain_position == expected_position
}

fn entry_json(entry: &crate::repository::LedgerEntryRecord) -> serde_json::Value {
    json!({
        "entry_id": entry.entry_id,
        "entry_type": entry.entry_type,
        "agent_id": entry.agent_id,
        "content_b64": b64(&entry.content),
        "content_type": entry.content_type,
        "source_id": entry.source_id,
        "correlation_id": entry.correlation_id,
        "idempotency_key": entry.idempotency_key,
        "input_hash": entry.input_hash,
        "writer_signature_b64": entry.writer_signature.as_deref().map(b64),
        "signer_key_reference": entry.signer_key_reference,
        "attestation_report_b64": entry.attestation_report.as_deref().map(b64),
        "hash_version": entry.hash_version,
        "entry_hash": entry.entry_hash,
        "previous_hash": entry.previous_hash,
        "chain_position": entry.chain_position,
        "written_ts": entry.written_ts.to_rfc3339(),
    })
}
