//! `ledger-archive` — checkpoint export CLI for the tiered retention design.
//!
//! Thin wrapper over `are_immutable_ledger::archive`; see that module and
//! docs/retention-and-archival.md for the safety contract. The tool never
//! writes to the database and never deletes anything.
//!
//! Usage:
//!   ARE_LEDGER_DB_CONNECTION_STRING=... \
//!   ledger_archive --out /path/to/archive [--entry-type TYPE] \
//!       [--to-position POS | --max-age-hours N]
//!
//! Exit 0 only when every exported chain verified. Exit 2 on verification
//! failure (files remain for forensics; the manifest records verified:false).

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::json;

use are_immutable_ledger::archive::{export_chain, report_json};
use are_immutable_ledger::repository::{LedgerRepository, PostgresLedgerRepository};
use are_immutable_ledger::tls::make_pg_tls;

struct Args {
    out: PathBuf,
    entry_type: Option<String>,
    to_position: Option<i64>,
    max_age_hours: Option<i64>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        out: PathBuf::from("./ledger-archive"),
        entry_type: None,
        to_position: None,
        max_age_hours: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || -> Result<String> {
            it.next()
                .with_context(|| format!("missing value for {flag}"))
        };
        match flag.as_str() {
            "--out" => args.out = PathBuf::from(value()?),
            "--entry-type" => args.entry_type = Some(value()?),
            "--to-position" => {
                args.to_position = Some(value()?.parse().context("parsing --to-position")?)
            }
            "--max-age-hours" => {
                args.max_age_hours = Some(value()?.parse().context("parsing --max-age-hours")?)
            }
            other => anyhow::bail!("unknown flag {other}"),
        }
    }
    if args.to_position.is_some() && args.max_age_hours.is_some() {
        anyhow::bail!("--to-position and --max-age-hours are mutually exclusive");
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> Result<()> {
    // Restore drill: `ledger_archive verify --manifest <path>` re-proves an
    // archive against its manifest with no database access.
    if std::env::args().nth(1).as_deref() == Some("verify") {
        let mut it = std::env::args().skip(2);
        let mut manifest = None;
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--manifest" => manifest = Some(it.next().context("missing value for --manifest")?),
                other => anyhow::bail!("unknown flag {other}"),
            }
        }
        let path = std::path::PathBuf::from(manifest.context("--manifest is required")?);
        let report = are_immutable_ledger::archive::verify_manifest(&path).await?;
        for (chain, ok, reason) in &report.chains {
            if *ok {
                println!("OK   {chain}");
            } else {
                println!("FAIL {chain}: {reason}");
            }
        }
        if !report.all_valid {
            std::process::exit(2);
        }
        return Ok(());
    }
    let args = parse_args()?;
    let connection = std::env::var("ARE_LEDGER_DB_CONNECTION_STRING")
        .context("ARE_LEDGER_DB_CONNECTION_STRING is required")?;
    let genesis = are_immutable_ledger::archive::genesis_hash();

    let pg_config: tokio_postgres::Config =
        connection.parse().context("parsing connection string")?;
    let tls = make_pg_tls(&connection).context("configuring postgres TLS")?;
    let pool = deadpool_postgres::Pool::builder(deadpool_postgres::Manager::new(pg_config, tls))
        .max_size(4)
        .build()
        .context("building connection pool")?;
    let repo = PostgresLedgerRepository::new(pool);

    std::fs::create_dir_all(&args.out).with_context(|| format!("creating {:?}", args.out))?;

    let chains: Vec<String> = match &args.entry_type {
        Some(one) => vec![one.clone()],
        None => repo
            .get_distinct_entry_types()
            .await
            .context("enumerating chains")?,
    };

    let mut chain_reports = Vec::new();
    let mut any_failed = false;
    for chain in chains {
        let report = export_chain(
            &repo,
            &chain,
            args.to_position,
            args.max_age_hours,
            &genesis,
            &args.out,
        )
        .await;
        match report {
            Ok(report) => {
                if report.verified {
                    println!(
                        "OK   {} positions {}..{} rows {} file {}",
                        chain,
                        report.from_position,
                        report.to_position,
                        report.rows,
                        report.file.display()
                    );
                } else {
                    println!(
                        "FAIL {} last verified position {}: {}",
                        chain, report.to_position, report.failure_reason
                    );
                    any_failed = true;
                }
                chain_reports.push(report);
            }
            Err(e) => {
                println!("ERR  {}: {e:#}", chain);
                any_failed = true;
                chain_reports.push(are_immutable_ledger::archive::ChainReport {
                    entry_type: chain,
                    from_position: 0,
                    to_position: 0,
                    first_entry_id: None,
                    first_entry_hash: None,
                    last_entry_id: None,
                    last_entry_hash: None,
                    rows: 0,
                    verified: false,
                    failure_reason: format!("{e:#}"),
                    file: PathBuf::new(),
                    file_sha256: String::new(),
                    file_bytes: 0,
                });
            }
        }
    }

    let (manifest_path, manifest_bytes) =
        are_immutable_ledger::archive::write_manifest(&args.out, &genesis, &chain_reports)?;
    let manifest_digest = are_immutable_ledger::archive::hex_digest(&manifest_bytes);
    println!(
        "manifest {} sha256 {}",
        manifest_path.display(),
        manifest_digest
    );

    if any_failed {
        std::process::exit(2);
    }
    Ok(())
}
