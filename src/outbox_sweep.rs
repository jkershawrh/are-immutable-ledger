//! Background outbox retention sweep.
//!
//! The outbox is a transport queue, not evidence: the immutable
//! `ledger_entries` chain holds the record of every write. A queue row that
//! cannot be delivered — because its publisher was removed, its endpoint
//! went away, or its consumer never ran — must not fossilize the table.
//!
//! On 2026-12-19 the infra01 ledger carried 5,966,669 PENDING outbox rows
//! from 2026-08-07 to 2026-09-08 (3.5 GB) with no publisher configured and
//! no consumer running; `create_outbox` had been false on every write since.
//! This sweeper makes that state impossible to recur: PENDING rows older
//! than the pending TTL are marked FAILED, and FAILED rows older than the
//! failed TTL are deleted, in batches bounded well inside the database's
//! statement_timeout.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::time::{interval, MissedTickBehavior};

use crate::repository::LedgerRepository;

/// Spawns the sweep loop. Does nothing when
/// `outbox_sweep_interval_seconds` is 0; expiry or purge phases are
/// independently disabled when their TTLs are 0.
pub fn spawn_outbox_sweeper<T: LedgerRepository + 'static>(
    repo: Arc<T>,
    pending_ttl_seconds: u64,
    failed_ttl_seconds: u64,
    interval_seconds: u64,
    batch_limit: usize,
) -> Option<tokio::task::JoinHandle<()>> {
    if interval_seconds == 0 {
        return None;
    }
    Some(tokio::spawn(async move {
        // The sweep pass is tiny and idempotent; a missed tick is a missed
        // sweep, not a backlog of sweeps.
        let mut ticker = interval(Duration::from_secs(interval_seconds));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = sweep_once(
                repo.as_ref(),
                pending_ttl_seconds,
                failed_ttl_seconds,
                batch_limit,
            )
            .await
            {
                tracing::warn!(error = %err, "outbox retention sweep failed");
            }
        }
    }))
}

/// One bounded pass: expire then purge. Exposed separately so tests and
/// operators can run a single pass without the loop.
pub async fn sweep_once<T: LedgerRepository + ?Sized>(
    repo: &T,
    pending_ttl_seconds: u64,
    failed_ttl_seconds: u64,
    batch_limit: usize,
) -> Result<(u64, u64), crate::repository::RepositoryError> {
    let limit = batch_limit as i64;
    let mut expired = 0;
    let mut purged = 0;
    if pending_ttl_seconds > 0 {
        let before = Utc::now() - Duration::from_secs(pending_ttl_seconds);
        expired = repo
            .expire_stale_pending_outbox(before.timestamp() as f64, limit)
            .await?;
    }
    if failed_ttl_seconds > 0 {
        let before = Utc::now() - Duration::from_secs(failed_ttl_seconds);
        purged = repo
            .purge_failed_outbox(before.timestamp() as f64, limit)
            .await?;
    }
    if expired > 0 || purged > 0 {
        tracing::info!(expired, purged, "outbox retention sweep");
    }
    Ok((expired, purged))
}
