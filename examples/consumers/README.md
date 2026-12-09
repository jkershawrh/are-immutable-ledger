# Consuming agent evidence

A short quickstart for the read side of the ledger: what it is worth
commercially, what agents can put in it, and how to run the four consumer
scripts against a live ledger in about five minutes.

Writing evidence is half the job. This directory is the other half.

These scripts are also published, with a compose stack and sample data, as the
standalone quickstart
[jkershawrh/are-ledger-quickstart](https://github.com/jkershawrh/are-ledger-quickstart)
— clone that if you only want to read evidence. This directory stays the
source of truth; the standalone repo vendors it at a pinned tag.

---

## 1. The business problem

Autonomous agents now do work that used to require a person: read a customer
record, move money, deploy code, change a configuration, answer a customer,
call a partner API. The moment one of those actions is questioned — by an
auditor, a regulator, a lawyer, a customer, or your own incident team — the
answer comes from application logs: mutable, scattered across vendors, and
trusted only because nobody has challenged them yet.

That shows up as cost in three places:

| Where it hurts | What it looks like today |
|---|---|
| **Audit and certification** | Weeks of evidence gathering, screenshots of dashboards, findings for gaps nobody can reconstruct |
| **Incident response** | "The log says the agent was denied" — but nothing proves the log was not edited after the fact |
| **Disputes and liability** | No way to show a third party *what* was authorised, *by whom*, *when*, without giving them access to your systems |

The ledger answers those questions with evidence a third party can verify
**offline**, holding nothing but the export and a public key.

## 2. Who this is for — and who else

**Primary: regulated operators.** Financial services, healthcare, insurance,
public sector. The requirement is usually explicit: an external auditor or
regulator must be able to verify a record without being granted access to the
production estate.

**Equally useful with no regulator in the room:**

- **AI platform teams** — post-incident forensics on agent behaviour that no
  single vendor's log can reconstruct.
- **Security operations** — a tamper-evident feed of agent decisions into
  existing SIEM/SOAR, where an attacker cannot rewrite history after the fact.
- **Legal and compliance** — litigation hold and disclosure without handing over
  a database.
- **Product and trust teams** — customer-facing "here is what our agent did"
  transparency reports that are checkable, not just asserted.
- **Partners and suppliers** — hand a verifiable bundle instead of a CSV
  attachment and a promise.

The same primitive serves all of them; only the question changes.

## 3. What agents can use it for

The ledger does not care what an agent is. It cares that the producer stamps
the same identifying fields, so a later consumer can ask a question. Real
patterns:

| Agent pattern | What lands in the ledger | What you do with it |
|---|---|---|
| **Tool-calling copilot** (the `demo/praxis-audit` pipeline) | Every allow / deny / modify, with the policy reason and the tool arguments | Prove an access control operated; answer "who read compensation" |
| **Multi-agent orchestration** | Delegation and handoff events, with the requesting and receiving agent ids | Reconstruct which agent did what under whose authority |
| **Retrieval / RAG** | Which corpus documents and versions informed an answer, plus an input hash | Explain an answer after the fact; re-run the same input and compare |
| **Coding and release agents** | Proposed change, approver, test evidence, deploy outcome | Change-control evidence without a separate manual trail |
| **Operations / runbook agents** | Restarts, config changes, remediations, in order | Incident timeline that survives log rotation and someone else's console |
| **Customer-facing agents** | Commitments made, escalations, refusals | Resolve disputes; show a customer exactly what was said and done |
| **Finance / payment agents** | Authorisation chain, amount, counterparty, policy verdict | Audit trail for automated money movement |
| **Data and model pipelines** | Artifact hashes, model versions, dataset revisions | Supply-chain provenance: prove which model produced which output |

Two properties do the heavy lifting, and both are structural rather than
marketing:

1. The hash commits to **every** identifying field — content, actor, source,
   correlation and idempotency ids, input hash, and the writer's signature
   bytes. An edited copy cannot be made to verify.
2. The chain is **linked and anchored per chain**, and correlation ids are
   producer-neutral, so different systems writing different entry types stay
   independently verifiable *and* joinable.

## 4. What "provable" means in this lab

`ledger_verify.py` recomputes, locally, from the export alone:

| Check | Catches |
|---|---|
| **Hash** — every `entry_hash` = SHA-256 over the entry's own fields (V3 canonical form) | Any edit to any hashed field |
| **Links** — each `previous_hash` equals the prior entry's hash | Reordering, splicing, mid-chain deletion |
| **Sequence** — chain positions advance by exactly one | Missing entries in the bundle |
| **Tip** — the last exported entry matches the tip recorded at export time | Deleting the newest entries (where no successor exists to disagree) |

It never contacts the gateway. That is the point: the verifier works on an
air-gapped machine, and still works if the ledger is unavailable, compromised,
or lying.

## 5. Run it (about five minutes)

Against the demo stack in `demo/praxis-audit` — which already runs a REST
gateway on `127.0.0.1:18099`:

```bash
cd examples/consumers
export LEDGER=http://127.0.0.1:18099

./ledger_export.py --out evidence.json     # export
./ledger_verify.py evidence.json           # verify with the server not involved
```

Standard library only. No gRPC, no SDK install, no client certificate.
`LEDGER` sets the endpoint for all four tools (`--endpoint` overrides it), and
`LEDGER_TOKEN` supplies a bearer token when the gateway needs one.

Captured below against a real `./run-demo.sh --deep-dive` run: 27 records the
Praxis gateway produced from actual HR-copilot tool calls, receipted into the
ledger by the CPEX adapter.

```
$ ./ledger_export.py --out /tmp/praxis-evidence.json
wrote /tmp/praxis-evidence.json
  entries          27 (server reported 27)
  complete         yes
  cpex.decision                                  27 entries  positions 1..27

$ ./ledger_verify.py /tmp/praxis-evidence.json
Bundle verification (offline)
  source endpoint  http://127.0.0.1:18099
  filters          (none - full ledger)
  entries          27 (server reported 27)
  complete export  yes

  cpex.decision                            VALID         27 entries  positions 1..27

  All chains verified: hashes and links recomputed locally, tail matches recorded tip.
  Note: writer signatures are covered by the hash but not cryptographically
  checked here (that needs the key named by signer_key_reference).
```

Exit codes are CI-friendly: `0` verified, `1` failed, `2` unusable bundle. A
verifier that cannot check something fails; it does not pass quietly.

### Proof that the check bites

Edit one byte of content in that same bundle:

```
  cpex.decision                            INVALID       27 entries  positions 1..27
      - position 6 (6a5554de-...): hash mismatch, stored 55e6c4a9..., recomputed 6669ccbc...
  VERIFICATION FAILED - do not treat this bundle as evidence.
```

Delete the newest entry — no successor remains to break a link, so the
recorded tip is what catches it:

```
  cpex.decision                            INVALID       26 entries  positions 1..26
      - exported tail does not match the recorded chain tip (recorded 689cff47..., got 6f7ccc47...)
```

## 6. The four tools

| Tool | Question it answers | Typical owner |
|---|---|---|
| `ledger_export.py` | Give me a portable, verifiable copy of this evidence. | Compliance, legal, incident lead |
| `ledger_verify.py` | Can I trust this copy without asking the server? | External auditor, partner, regulator |
| `ledger_trace.py` | What actually happened in this incident, across systems? | SRE, security, customer support |
| `ledger_siem_tail.py` | Feed every new decision into my detection pipeline. | SecOps, platform engineering |

### `ledger_export.py`

Filters mirror the REST query contract: `--entry-type`, `--source-id`,
`--agent-id`, `--correlation-id`, `--from-ts`, `--to-ts`. The bundle records
the filters, the server's own `total_count`, and per-chain first/last position
plus tip hash, so the verifier can tell a short read from a clean one.

```bash
# everything (bounded)
./ledger_export.py --out evidence.json --max-entries 5000

# one investigation
./ledger_export.py --correlation-id 083afb94-... --out case-1234.json

# a compliance window
./ledger_export.py --from-ts 1765000000000 --to-ts 1765600000000 --out q4.json
```

### `ledger_trace.py`

A correlation id is the thread that ties an agent's request to every other
system that touched it. `/api/timeline` groups by correlation id and flags
cross-system links; this prints it as a story instead of raw JSON.

On the Praxis demo it shows one source, because that demo does not stamp a
correlation uid on its records — an honest property of that producer, not a
limitation of the query:

```
$ ./ledger_trace.py
Correlation (multiple)
  27 entries, 1 source(s), 1 entry type(s)
  sources   cpex-audit-seam
  window    2026-12-09 17:08:35.212 .. 2026-12-09 17:08:39.459

  2026-12-09 17:08:35.212  cpex-audit-seam  cpex.decision  disposition=Allowed action=Modified class_uid=6003 activity_name=Invoke Tool
```

When producers do stamp `metadata.correlation_uid` (the CPEX adapter maps it
straight through), the same command joins a decision in one system to its
consequence in another and prints a `Cross-system links` block. That is the
shape to aim for: one id, many chains, one story.

### `ledger_siem_tail.py`

One JSON object per line, with a `derived` block that marks plausible denials —
kept clearly separate from ledger data so nobody mistakes the adapter's guess
for evidence.

```bash
./ledger_siem_tail.py --follow \
  | jq -c 'select(.derived.denied) | {chain:.derived.chain, pos:.derived.position, src:.derived.source_id}'
```

## 7. From this demo to production

The lab is deliberately small; the path from it is incremental, and each stage
is useful on its own.

| Stage | What you add | What it buys |
|---|---|---|
| **0. Demo** (this) | Nothing — run the four scripts | Agreement on what "provable" means |
| **1. Shadow one producer** | Point one real agent in front of the gateway; keep the demo consumer | Evidence with no operational risk; measure volume and retention |
| **2. Detection** | `ledger_siem_tail.py` into your SIEM; alert on `/api/verify` and the chain-integrity metric | Tamper and denial alerting |
| **3. First real audit** | Export a window, hand over the bundle and the writer's public key | An auditor verifies without access |
| **4. Cross-system** | Stamp one correlation id across producers | Incident reconstruction across vendors |
| **5. External parties** | Proof receipts per entry; publish the verifying key | Partners and customers verify single records, not whole chains |

Two things need real engineering before stage 3, and the lab does not pretend
otherwise: **key custody** (who holds the signing key, how it rotates, how
verifiers get it) and **retention** (how long bundles must remain verifiable
after the live database ages out).

## 8. Honest limits

- **Windowed exports are windowed.** `--from-ts/--to-ts` records the tip *within
  the window*; deleting newer entries later is invisible to that bundle. Export
  unbounded, or re-verify against the live `/api/verify`, when truncation
  detection is the point.
- **Writer signatures are hashed, not validated.** The bundle proves bytes are
  unchanged since writing. Proving *who* wrote them needs the public key named
  by `signer_key_reference` — a verification step a production consumer adds.
- **Correlation is producer-supplied.** No id stamped upstream, no cross-system
  join. The ledger cannot invent what the agent did not record.
- **The SIEM feed is at-least-once.** Deduplicate on `entry_id`, or on
  `(entry_type, chain_position)` which is unique per chain.
- **`content_raw` is required.** Exporting with `include_content_raw=false`
  halves response size but makes offline re-hashing impossible; the verifier
  refuses rather than pretending.
- **This gateway is unauthenticated in the demo.** Anything beyond a laptop sets
  `GATEWAY_API_TOKEN` on the gateway and `LEDGER_TOKEN` (or `--token`) on the
  client. Unauthenticated mode is a local-development affordance, not a
  deployment option.

## Running the gateway

The ledger core speaks gRPC. These scripts need the REST gateway in front of it.

**With the demo stack** (`demo/praxis-audit`), it is part of the compose file
and listens on `127.0.0.1:18099`:

```bash
cd demo/praxis-audit && docker compose up -d
export LEDGER=http://127.0.0.1:18099
```

**Against any other ledger**, run the gateway yourself:

```bash
LEDGER_ENDPOINT=localhost:19292 GATEWAY_PORT=18099 python api/gateway.py
```

or run the image built from `api/Dockerfile`.
