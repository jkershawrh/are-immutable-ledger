# Rebuilding the ledger + cascade stack on a fresh infra01

Written 2026-12-22 after ocpv-infra01 was decommissioned by the demo platform
(DNS removed between 04:44Z and 04:53Z; the 75.8M-entry / 186 GB evidence
chain existed only on that cluster and is not recoverable). Everything below
rebuilds from git and published images. The runbook bakes in every lesson
paid for between 2026-11-20 and 2026-12-22 — do not skip the sections marked
PAID FOR.

## 0. Hygiene: pin your kubeconfig (PAID FOR — twice)

`~/.kube/config` is a shared file; other tooling (other sessions, deployer
service accounts) rewrites the current context without warning, and on
2026-12-22 that made a cluster expiry read as a targeted deletion. For every
shell that touches the rebuild:

```bash
oc login --token=<token> --server=<api-url> -n immutable-ledger
oc config view --minify --flatten > ~/.kube/infra01-rebuild.yaml
export KUBECONFIG=~/.kube/infra01-rebuild.yaml    # this shell only
```

Scripts that probe the cluster (capture cadence, monitors) must export their
own pinned KUBECONFIG. Never rely on the ambient context.

## 1. Ledger namespace

```bash
oc apply -f deploy/infra01/ledger.yaml   # namespace, PVC, DB, core, gateway
```

The manifest carries the incident-hardened defaults:

- **/dev/shm 256 Mi** on the database pod (PAID FOR: the 2026-12-21 wedge —
  parallel workers exhausted the 64 Mi default and the database stopped
  answering even authentication for 5.5 h).
- **DB resources 2 Gi / 8 Gi, 500 m / 2 CPU** (PAID FOR: 512 Mi ran a 186 GB
  database at a 31 % buffer hit ratio).
- **`ARE_LEDGER_TOTAL_COUNT_TIMEOUT_MS=9500`** (PAID FOR: count-budget nulls
  stalled the strict verdict catch-up for 7 days before the predicate fix).
- Images reference imagestream tags, not stale digests.

Secrets first:

```bash
oc create secret generic ledger-postgres-credentials \
  --from-literal=password="$(openssl rand -hex 24)" \
  --from-literal=database-url="postgres://ledger_app:<app-password>@ledger-db.immutable-ledger.svc:5432/are_ledger"
```

## 2. Ledger images

Either pull the release (simplest, attested):

```bash
oc tag --source=docker ghcr.io/jkershawrh/are-immutable-ledger:v0.4.0 \
  immutable-ledger/are-immutable-ledger:latest
oc tag --source=docker ghcr.io/jkershawrh/are-ledger-gateway:v0.4.0 \
  immutable-ledger/are-ledger-gateway:latest
```

…or build latest main in-cluster with the BuildConfigs in
`deploy/infra01/builds.yaml` (`oc start-build --from-dir=<git archive>`).

## 3. Database schema, roles, and tuning

Apply migrations in order (`migrations/0*.sql` as the bootstrap owner), then:

```bash
psql "$ADMIN_DATABASE_URL" -f deploy/harden-roles.sql        # ownership + least privilege
psql "$ADMIN_DATABASE_URL" -f deploy/infra01/tune-database.sql  # see below
```

`tune-database.sql` is idempotent and encodes four PAID FOR settings:
`statement_timeout=10s` and `plan_cache_mode=force_custom_plan` for
`ledger_app`, statistics targets of 1000 on `agent_id`/`source_id`, and the
outbox UPDATE/DELETE grant without which the TTL sweep and consume machinery
silently never run (5.97 M rows sat PENDING with zero attempts on infra01).

## 4. Verification gates (in order, before any cascade work)

1. `curl :8080/healthz` → 200; `curl :8080/readyz` → 200 (tips pass publishes
   within milliseconds; a fresh chain set is valid immediately).
2. `curl :8080/verifyz` → `all_valid: true`, `scope` moves `tips → recent`.
3. Write one canary entry through the gateway (`POST /api/entries`), read it
   back by hash, and verify the chain still reports valid.
4. `GET /api/entries?entry_type=<canary>&page_size=10&order=desc&omit_content=true`
   answers in milliseconds — proves the v0.4.0 read path end to end.

## 5. Cascade fleet

Pattern (BuildConfig per engine commit, matching the fleet that ran on
infra01 until 2026-12-22):

```bash
SHA=$(git -C <cascade-checkout> rev-parse HEAD)
oc apply -f - <<EOF
apiVersion: build.openshift.io/v1
kind: BuildConfig
metadata: {name: cascade-oss-${SHA:0:7}, namespace: cascade-compression}
spec:
  source: {git: {uri: https://github.com/jkershawrh/cascade-compression.git, ref: $SHA}}
  strategy: {type: Docker, dockerStrategy: {dockerfilePath: Containerfile}}
  output: {to: {kind: ImageStreamTag, name: cascade-oss-${SHA:0:7}:${SHA:0:7}}}
---
apiVersion: image.openshift.io/v1
kind: ImageStream
metadata: {name: cascade-oss-${SHA:0:7}, namespace: cascade-compression}
spec: {lookupPolicy: {local: true}}
EOF
```

Deployments: `cascade-k8s`, `cascade-aap` (ingest), `cascade-memory`,
`cascade-knowledge` (federation/knowledge), each with:

- image: `cascade-oss-<shortsha>:<shortsha>` (latest main includes the
  verdict-catchup fixes and the `order=desc` ledger reader by default)
- `CASCADE_LEDGER_URL=https://ledger-gateway-immutable-ledger.<apps-domain>`
- `CASCADE_LEDGER_TOKEN` from a secret
- **`CASCADE_VERDICT_MAX_SPAN_HOURS=1`** (PAID FOR: 4-hour default made dense
  catch-up windows count 5–9 s against the budget and stall the walk)
- collectors per instance (k8s/aap sidecars, jira/git/confluence for knowledge)

## 6. Day-one infrastructure (the gap that cost the evidence)

**Archive tier — build this before the ledger holds anything you care about.**
On infra01 the entire chain existed on a single PVC with no backup; when the
cluster expired, the evidence went with it. Minimum viable regime:

1. Nightly run of `ledger-archive` (built from this repo; see
   `src/bin/ledger_archive.rs`) exporting entries older than a retention
   horizon to JSONL with per-entry verification while walking, plus a
   digest-committed manifest recording boundary hashes and file digests —
   the archive stays independently verifiable. Then sync the archive
   directory to object storage; a cluster expiry then costs a redeploy,
   not the evidence. The integration test
   (`tests/archive_export.rs`, `ARE_LEDGER_TEST_DATABASE_URL`) proves the
   verify-while-exporting property against a live database.
2. The checkpoint-archive-prune design (drafted 2026-12-22) then turns this
   into a retention policy: hot DB holds weeks, archive holds years.
3. A cron/launchd job on the capture host **cannot** be the only copy of
   anything — local evidence directories must sync to object storage too.

**Alerts — PAID FOR: 5.5 h of silent outage.** Nothing fired when
ledger-core readiness failed 909 consecutive times or when verdict watermarks
froze. Minimum: alert on `/readyz` non-200 for >5 min, and on
`verdict_watermark` age >30 min on any ingest instance.

## 7. Open the observation window

Only after the gates in §4 and §5 pass: run
`~/bin/cascade-evidence-capture.sh <window-id>`, point `~/cascade-evidence/.window`
at it, and start the launchd capture agent — with a **pinned KUBECONFIG** in
the plist's environment. Record the window in the cascade proof checkout's
`docs/CLAIMS.md` with the exact image digests it binds.

## What is intentionally not recovered

The pre-expiry chain (75.8M entries, 7 chains, 2026-07 → 2026-12-22) cannot
be restored: it existed only on the expired cluster's PVC. The claims
register records the boundary — every figure and incident through window
`20261220T141500Z` is preserved locally in `~/cascade-evidence/` and in the
repo's claims entries; the raw chain is gone. New genesis chains start from
`ARE_LEDGER_GENESIS` and everything downstream (anchors, verification,
verdict catch-up) treats them as a new epoch.
