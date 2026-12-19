# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-19

### Added

- **`order=desc` returns recent entries first without the full-index scan.**
  `query_entries` hardcoded `ORDER BY written_ts, chain_position` ASC. For an
  entry type whose rows are all recent (`memory.batch`), the ascending scan
  started at the table's oldest row and walked the `written_ts` index until it
  found `page_size` matches: measured **8,637 ms and 3,518,428 rows removed by
  filter** on the infra01 ledger (75.8M rows / 178 GB), colliding with the
  role's 10 s `statement_timeout`. The identical query descending measured
  **17 ms**, because the backward scan meets recent rows first. `order` is
  now an optional, whitelisted parameter end to end (proto field 10, gRPC
  mapping, gateway `/api/entries`, Python SDK `query`/`query_page`): only the
  literal `desc` (case-insensitive) selects descending order, every other
  value keeps the backward-compatible ascending default, and the repository
  builds the ORDER BY from a fixed fragment matched on an enum — client
  strings are never interpolated into SQL. Measured on-cluster after rollout:
  `memory.batch&page_size=10&order=desc` **9.18 s → 0.91 s**; unrecognized
  `order` values fall back to ascending. The ascending default for
  recent-heavy types remains scan-bound by design; consumers that want
  recent entries must ask.
- **`omit_content` serves metadata-only pages.** Full-content pages of recent
  `memory.batch` entries are payload-bound: the newest 100 entries carry
  **24 MB** of content and measured ~8.6 s end to end through gRPC and
  gateway JSON even after the scan fix. `QueryEntriesRequest.omit_content`
  (proto field 11, default false) makes the repository select a blank bytea in
  place of the TOASTed content column — a fixed SQL fragment — so the content
  is never fetched. Entry hashes, identity and `content_type` are preserved;
  consumers that need a payload re-fetch it by `entry_id` or hash. Measured
  on-cluster: `memory.batch&page_size=100&order=desc&omit_content=true`
  **0.02 s** steady-state.
- **A bounded outbox retention sweep** so a dead queue cannot fossilize. The
  infra01 `ledger_write_outbox` held **5,966,669 PENDING rows (3.5 GB)** from
  2026-08-07 to 2026-09-08 with `attempt_count = 0`: the running core had no
  outbox HTTP publisher, and the app role held only INSERT/SELECT on the
  table, so neither a consumer nor the status machinery could ever run. The
  outbox is a transport queue, not evidence — 1,000 of 1,000 sampled rows
  were verified present in `ledger_entries` — and the backlog was deleted
  (0 rows / 24 kB final). The new sweep marks PENDING rows older than
  `ARE_LEDGER_OUTBOX_PENDING_TTL_SECONDS` (default 14 d) FAILED and deletes
  FAILED rows older than `ARE_LEDGER_OUTBOX_FAILED_TTL_SECONDS` (default
  30 d), one bounded pass per `ARE_LEDGER_OUTBOX_SWEEP_INTERVAL_SECONDS`
  (default 3600) with at most `ARE_LEDGER_OUTBOX_SWEEP_BATCH_LIMIT` (default
  10,000) rows per statement, each phase independently disabled at 0.
  **Deployment note:** the app role needs UPDATE and DELETE on
  `are_ledger.ledger_write_outbox`; the infra01 `ledger_app` role held only
  INSERT and SELECT, which is also why the pre-existing consume machinery
  could never make progress.

### Fixed

- **A paged read no longer pays for a COUNT it does not use.** `QueryEntries`
  ran `SELECT COUNT(*)` over the whole filtered range on every page. On the
  infra01 ledger that count measured **151.6 s** against `ledger_entries`
  (75.7M rows / 167 GB) while the page itself took **36.6 ms**, so the count
  alone exceeded the database's 10 s `statement_timeout`. SQLSTATE 57014 was
  discarded by a blanket `map_err(|_| Unavailable)`, the client was told
  `UNAVAILABLE`, and its retry of a question that could never finish produced
  87 HTTP 500s against `gcl-app` over two days while the ledger was healthy.
  The count is now opt-in (`include_total_count`, default false), runs under
  its own `ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS` budget (default 2000), and its
  absence is reported as an absent field rather than a zero. Pagination is
  decided from one extra row instead of the count.
- **Consumers ask for that count, or admit they do not have one.** Making the
  count opt-in silently broke both consumers of the field. `cascade-audit`
  (schedule `*/10`) has not completed a run since 2026-12-11T22:14:44Z: every
  attempt now dies on `audit incomplete: missing or malformed total_count`,
  because it never sent `include_total_count`. The shared consumer helper had
  the quieter version of the same defect — `examples/consumers/_common.py`
  substituted `len(entries)` for an answer the server never gave, so
  `ledger_export.py` wrote `"complete": true` into every bundle by
  construction. The helper now requests `include_total_count=true`, raises
  `LedgerContractError` when the server declines rather than inventing a
  number, and returns `None` (never zero, never a guess) when a caller opts
  out; `ledger_siem_tail.py` opts out because a tail never claims completeness.
  Measured on infra01 for `decision.record` over a 15-minute window:
  `total_count: null` in 1.68 s without the flag, `total_count: 148` in 2.84 s
  with it.
- **Database errors keep their cause.** `RepositoryError` gained `Timeout`
  (statement cancelled, normally `statement_timeout`) and `QueryFailed`
  (SQLSTATE + message), and every query now maps through them instead of
  collapsing to `Unavailable`. On the wire a timeout is `DEADLINE_EXCEEDED`
  and an outage is `UNAVAILABLE` with a detail that names the repository,
  rather than the bare word "unavailable".
- **The ledger's own integrity check is now probed.** `ledger-core` had no
  probes and the gateway's readiness was a TCP socket, so `/readyz` answering
  `503 chain verification failed` every 285 s for two days was invisible.
  `ledger-core` now has a liveness probe on `/healthz` and a readiness probe
  on `/readyz`, and the gateway has a liveness probe. The readiness probe must
  be applied only after the failing anchor is resolved, otherwise a correct
  503 removes the gateway from service.
- **An `entry_type` prefix is indexable.** `entry_type LIKE '<prefix>%'` could
  not use a btree under a non-C collation, so any prefix matching nothing fell
  back to a sequential scan of `ledger_entries`: cost 8,466,759 over 167 GB,
  cancelled at the 10 s `statement_timeout` and returned as a 503. A mistyped
  entry type was enough to trigger it. Migration 011 adds
  `idx_ledger_entry_type_ts_position` on
  `(entry_type varchar_pattern_ops, written_ts, chain_position)`; the plan
  cost drops to 8.60 and the failing request answers in 7 ms. It is subject to
  the same `varchar`/`text` opclass question as any prefix index, which is why
  the opclass was confirmed against a 2M-row clone instead of assumed.

### Changed

- **`total_count` is optional in the protocol.** `QueryEntriesResponse.total_count`
  is `optional int64`: absent means "not counted", which is not zero. A caller
  that wants it sets `include_total_count` and accepts that the count may be
  absent if it cannot finish inside the budget.
- **Release images are multi-arch.** `.github/workflows/release.yaml` builds
  `linux/amd64` and `linux/arm64` on native runners and merges them into one
  index per image; each architecture also keeps a `<version>-<arch>` tag. A
  single-arch *index* does not fall back to emulation the way a bare manifest
  does, so on Apple silicon `podman pull` failed with "no image found in image
  index for architecture arm64" — the platform the quickstart targets.
- **Image labels name the commit that was built.** `workflow_dispatch` runs on
  the default branch, so `github.sha` was the dispatch commit rather than the
  tag that `actions/checkout` resolved; the workflow now reads `HEAD` after
  checkout.
- **Publishing can fall back to `GHCR_PAT`.** `GITHUB_TOKEN` is refused with
  `denied: permission_denied: write_package` on a container package that is not
  linked to its repository, and GitHub exposes no API to establish that link.
  A repository secret named `GHCR_PAT` (scope `write:packages`) is used when
  present; it can be removed once the package settings grant this repository
  write access under *Manage Actions access*.
- **The `praxis-audit` demo runs the 0.3.1 image.** Its compose file now pins
  the release that ships the gateway fix, so the demo and the standalone
  quickstart read the same service version.

## [0.3.1] — 2026-12-09

**The read side.** Export evidence, verify it offline, trace an incident across
systems. This release adds the consumer tools, the REST surface the Praxis demo
was missing, and the gateway image that lets those tools run without a
checkout. One fix was required first: the API dropped a field the entry hash
commits to, which made client-side verification impossible.

### Added

- **Consumer examples (`examples/consumers/`).** Four standard-library
  scripts against the REST gateway — no gRPC or SDK install — covering the
  read side of the ledger: `ledger_export.py` writes a portable evidence
  bundle; `ledger_verify.py` verifies it **offline** by recomputing the V3
  canonical entry hash and walking `previous_hash` links, including a
  recorded-tip check that catches tail truncation; `ledger_trace.py`
  reconstructs one incident across systems from a correlation id; and
  `ledger_siem_tail.py` streams new entries as JSON lines for a SIEM.
  Endpoint and token come from the environment (`LEDGER`, `LEDGER_TOKEN`),
  so the scripts need no flags in a shell that has them set.
  Verified end-to-end against real Praxis demo traffic.
- **`rest` service in the `praxis-audit` demo stack.** The demo exposed gRPC
  only, so consumers had no HTTP surface. The stack now runs the REST gateway
  on `127.0.0.1:18099` (unauthenticated, local demo only).
- **Release workflow publishes both images.** `.github/workflows/release.yaml`
  builds `are-immutable-ledger` (`Dockerfile`) and `are-ledger-gateway`
  (`api/Dockerfile`) on a `v*` tag, so a consumer can run the gateway without
  a checkout. The gateway image is what the standalone quickstart
  ([jkershawrh/are-ledger-quickstart](https://github.com/jkershawrh/are-ledger-quickstart))
  runs on.

### Fixed

- **`/api/entries` omitted `idempotency_key`.** The V3 entry hash commits to
  that field, so the REST projection dropped the one value that made
  client-side re-hashing impossible: an auditor could not verify a record
  from the API alone. `_entry_to_dict` now includes it, and
  `test_entries_response_exposes_every_field_the_entry_hash_commits_to`
  pins the full hashed-field set.

### Changed

- **`demo/praxis-audit` runs the released ledger image** instead of
  compiling from source (a cold `cargo build --release` is ~20 minutes on the
  demo VM and adds nothing). Set `LEDGER_IMAGE` to test an unreleased build.
- **The demo gateway vendors OpenSSL** and pins its toolchain
  (`gateway/rust-toolchain.toml`), so `./run-demo.sh` builds on a machine
  without Homebrew `openssl@3` (macOS ships LibreSSL, no dev headers) and
  does not rebuild under a different `rustup default`.
- **Keycloak's host bind is configurable** (`KEYCLOAK_BIND`, default
  `127.0.0.1`). The issuer stays `http://localhost:8081` to match
  `config/policy.yaml`; bind `[::1]` when something else owns IPv4 8081.

## [0.3.0] — 2026-12-09

**Tamper evidence that fails closed.** A live red-team drill on a production
deployment (2026-12-09) found three gaps in the proof story; all are closed
and validated against live traffic on the same deployment.

### Fixed

- **Background verifier fails closed.** When the background verifier could
  not enumerate chains (for example, its `SELECT DISTINCT entry_type`
  timed out against a large, under-provisioned database), it logged a
  warning and then reported `all_valid: true` with `chains_checked: 0` —
  a vacuous green checkmark (observed in production 2026-12-09: every
  5-minute cycle failed with `unavailable` while `are_ledger_chain_integrity_valid`
  stayed 1). Enumeration failure now sets `all_valid: false`, surfaces a
  new `error` field on `/verifyz`, and increments the new
  `are_ledger_verifier_errors_total` counter. The new
  `are_ledger_verifier_chains_checked` gauge exposes per-cycle coverage so
  alerting can distinguish "verified N chains" from "verified nothing".
- **Whole-chain and chain-tail deletion is now detectable.** The hash-link
  walk detects mid-chain edits and deletions (a deleted entry's successor
  stops linking), but deleting the tail or the entire chain left no
  successor to fail the link check: an emptied chain verified as a
  vacuous success with `entries_checked: 0` (observed in production
  2026-12-09 by deleting a chain's only entry and calling
  `VerifyChain`). Each accepted write now maintains a persisted tip anchor
  (`are_ledger.ledger_chain_tips`) inside the same transaction, and
  verification cross-checks walked entries against it:
  `chain_truncated_behind_anchor` (entries missing behind the recorded
  tip), `tip_anchor_mismatch` (tip replaced), `tip_entry_missing`
  (anchored tip deleted), and `missing_tip_anchor` (entries exist with no
  anchor; apply the new migration). Migration
  `010_backfill_chain_tips.sql` backfills anchors for existing entries —
  **apply it before deploying this build**, otherwise active chains fail
  verification with `chain_truncated_behind_anchor` until their next
  write refreshes the anchor.
- **REST gateway maps gRPC errors to honest HTTP statuses on read
  endpoints.** The write endpoints already mapped `RpcError` to honest
  statuses; the read endpoints let it escape as a generic HTTP 500, so an
  unknown receipt hash answered 500 instead of 404 and a strained ledger
  answered 500 instead of 503 (observed in production 2026-12-09 on
  `GET /api/receipts/verify`). All read endpoints (`/api/receipts/verify`,
  `/api/entries/by-hash`, `/api/receipts/chain`, `/api/entries`,
  `/api/summary`, `/api/chains`, `/api/verify`, `/api/verify/{type}`,
  `/api/timeline`, `/api/drift`) now use the same mapping:
  `INVALID_ARGUMENT` → 400, `NOT_FOUND` → 404, `ALREADY_EXISTS` → 409,
  `UNAVAILABLE`/`DEADLINE_EXCEEDED` → 503, anything else → 500.
- **Demo compose applies all migrations.** The compose demo was missing
  `009_legacy_writer_signature_bytes.sql` from its init mounts; it now
  mounts migrations 009 and 010.
- **Per-chain appends are serialized in the service layer** (from
  `10e2c70`, previously unreleased): a per-`entry_type` mutex around the
  tip read and entry write eliminates position races between concurrent
  writers to the same chain, complementing the database advisory locks.

### Changed

- **Chain enumeration uses a loose index scan** (recursive CTE, one btree
  probe per distinct chain) instead of `SELECT DISTINCT entry_type`, which
  walks every row and timed out on every verifier cycle against a
  68M-entry production database. Measured: the recursive form enumerates
  all 7 chains on that database in well under a second where the DISTINCT
  form exceeded the 10s pool timeout.
- **README quotes production evidence**: live traffic numbers from the
  shared OpenShift deployment (44.85M writes / 5 invalid / 0 errors
  through one pod in 15 days, 97% under 10ms write latency on an untuned
  500m-CPU Postgres holding ~68M entries, zero chain-integrity retries
  across 30M+ observations) and the 2026-12-09 tamper-drill result.

### Security

- **Dependency refresh**: `cargo update` clears ten RustSec advisories
  published since the October lockfile (serde_json x3, url, rustls-webpki,
  webpki-root-certs, pulldown-cmark x2, quinn-udp, ctutils), and the
  frontend lockfile clears the `vite` <=6.4.3 high advisories
  (launch-editor command execution, Vite middleware cross-origin script
  execution, `server.fs.allow` bypass). CI's audit gates are green again.

### Added

- **Audit-style ledger reads** (from `f30b691`, previously unreleased):
  `GET /api/entries` accepts `include_content_raw=false` to omit raw
  content bytes from responses, for consumers that only need proof
  metadata.
- **Database role hardening script** (`deploy/harden-roles.sql`). The
  bootstrap admin role created by the platform image owns the ledger
  tables and therefore holds UPDATE/DELETE/TRUNCATE on them; anyone with
  that credential can tamper with entries directly, and it typically
  lives in the same namespace as the application secret (observed in
  production 2026-12-09). The script moves ownership to a `NOLOGIN`
  `ledger_owner` role, demotes the bootstrap role to SELECT-only
  inspection, and pins `ledger_app` to exactly the privileges the service
  needs. Migrations run via explicit `SET ROLE ledger_owner` (break-glass)
  instead of by default.
- **Verifier coverage metrics**: `are_ledger_verifier_chains_checked`
  (gauge, chains verified by the last cycle — alert when it drops to 0
  while entries exist) and `are_ledger_verifier_errors_total` (counter,
  verifier infrastructure failures).

## [0.2.0] — 2026-10-16

### Added

- **Praxis PPE preview adapter** (`adapters/praxis_ppe/`): consumes
  producer-neutral `praxis.ppe.audit.v1` decisions, maps them to OCSF 6003,
  and requests ledger proof receipts. Entry namespace `praxis.ppe.*`,
  deliberately separate from the CPEX adapter's `cpex.*`. Contract defined in
  `contracts/praxis-ppe-ocsf-ledger-contract.md`.
- **`demo/praxis-audit/`** — the joint demo on the real Praxis pipeline: an
  HR copilot making MCP tool calls through a Praxis gateway (Keycloak
  identity, PPE policy filter, session taint via Valkey), every decision
  landing in the ledger as a signed OCSF 6003 record. Includes tamper and
  deletion scenarios that fail loudly when detection is absent, a live chat
  walkthrough, a recorder, and offline verification with per-file hashes.
- **CPEX adapter AID-EMIT-1 alignment**: reads `aid.*` keys alongside legacy
  `cpex.*` records, orders `emission_seq` per epoch, and vendors the Rev 3
  evidence fixtures (real `plugin_panic` beat, one stream across two epochs).
- Regression tests for the JCS scalar rejection in `canonicalize_content`.

### Changed

- **The REST gateway is now async FastAPI served by uvicorn**, replacing the
  Flask implementation that accumulated threads under sustained write load
  (#11). The REST contract is unchanged: query filters, result caps and
  truncation markers, chain source classification, timeline cross-system
  links, `400` (not `422`) on malformed query parameters, and the
  `GATEWAY_HOST`/`GATEWAY_PORT` env contract all behave as before.
  Fail-closed auth without `GATEWAY_API_TOKEN` is preserved from #9, and
  `api/requirements.txt` moves from `flask`/`flask-cors` to
  `fastapi`/`uvicorn`.

### Fixed

- GapDetector checks the head of every epoch — a first record above 0 is a
  "GAP at head", so a restart that lost record 0 no longer passes
  `--strict-gaps` — and flags per-stream epoch regression (#15).
- Online chain verification is bounded; hash version migration is
  metadata-first.
- Outbox rows are skipped when publishing is disabled.
- `canonicalize_content` rejects floats, NaN and Infinity with path-qualified
  errors before hashing: RFC 8785 has no canonical encoding for them, and
  the value feeds the ledger `input_hash` (#16 review).
- The praxis-audit demo's `gateway.sh` verifies PID command lines before
  signalling, so a recycled or similarly named PID can no longer terminate an
  unrelated process; all demo compose ports are bound to `127.0.0.1`.

### Security

- rustls bumped to 0.23.46 (RUSTSEC-2026-0346..0349).
- async-trait bumped to 0.1.92 (also clears the Rust 1.99 `double_must_use`
  clippy gate that fires in the macro's generated code).
- Frontend lockfile refreshed for the `browserslist`, `source-map-js`, and
  `baseline-browser-mapping` advisories.
- CI now runs `cargo audit`, `pip-audit`, and `npm audit --audit-level=high`
  gates alongside fmt/clippy/test.

### Testing

- 61 Rust tests, 138 Python tests (gateway contract/auth, CPEX adapter,
  Praxis PPE adapter, MLflow webhook), 146-check evidence matrix.

## [0.1.0] — 2026-08-12

Initial release: append-only cryptographic ledger for agentic AI trust
infrastructure.

- 9 gRPC RPCs (WriteEntry, IssueReceipt, VerifyProof, VerifyChain,
  GetEntryByHash, QueryEntries, VerifyEntry, GetEntry, GetChainTip)
- V3 canonical hash envelope binding writer signatures and attestation
  reports into the entry hash
- PostgreSQL backend with advisory locks, connection pooling, and optional
  rustls-based TLS
- Background chain verifier (`/readyz`, `/verifyz`, Prometheus gauge)
- Outbox pattern with exponential backoff; DB permission enforcement
  (INSERT+SELECT only); constant-time bearer token comparison
- OCSF, OTEL, and MLflow adapters; REST gateway; proof-explorer CLI;
  React + Vite frontend; Python gRPC SDK; Docker Compose demo
