#!/usr/bin/env python3
"""Verify an exported bundle with no access to the ledger.

This is the consumer-side payoff. Everything below is computed from the JSON in
the bundle; the script never contacts the gateway, so it works on an air-gapped
machine and proves the evidence did not change in transit.

It checks, per chain:

  1. hash        every entry_hash equals sha256 of the entry's own fields
                 (the V3 canonical hash, recomputed locally)
  2. links       every entry's previous_hash equals the prior entry's
                 entry_hash, so reordering, insertion and excision are visible
  3. sequence    chain positions advance by exactly one
  4. tip         the last exported entry still matches the chain tip the
                 exporter recorded, so truncation is visible

What this does NOT prove, and the report says so: that a writer signature is
cryptographically valid (that needs the writer's public key, referenced by
signer_key_reference), or that the exporter saw the *whole* chain (compare
``complete`` and the chain's first_position).

Exit codes: 0 verified, 1 verification failed, 2 bundle unusable.
"""

from __future__ import annotations

import argparse
import json
import sys

from _common import canonical_entry_hash, group_by_chain


def verify_bundle(bundle):
    entries = bundle.get("entries", [])
    chains = group_by_chain(entries)
    report = {"chains": {}, "ok": True}

    for entry_type, chain in chains.items():
        problems = []
        recorded = bundle.get("chains", {}).get(entry_type, {})

        # 1. recompute every hash
        for entry in chain:
            try:
                expected = canonical_entry_hash(entry)
            except ValueError as exc:
                problems.append(f"position {entry.get('chain_position')}: {exc}")
                continue
            if expected != entry["entry_hash"]:
                problems.append(
                    f"position {entry['chain_position']} ({entry['entry_id']}): "
                    f"hash mismatch, stored {entry['entry_hash'][:16]}..., "
                    f"recomputed {expected[:16]}..."
                )

        # 2 + 3. link continuity and position sequence
        for prev, cur in zip(chain, chain[1:]):
            if cur["previous_hash"] != prev["entry_hash"]:
                problems.append(
                    f"position {cur['chain_position']}: previous_hash does not match "
                    f"entry {prev['chain_position']} (chain was reordered or spliced)"
                )
            if int(cur["chain_position"]) - int(prev["chain_position"]) != 1:
                problems.append(
                    f"positions {prev['chain_position']} -> {cur['chain_position']}: "
                    f"entries are missing from the bundle"
                )

        # 4. tip as recorded at export time
        observed_tip = chain[-1]["entry_hash"]
        if recorded and recorded.get("tip_hash") and observed_tip != recorded["tip_hash"]:
            problems.append(
                "exported tail does not match the recorded chain tip "
                f"(recorded {recorded['tip_hash'][:16]}..., got {observed_tip[:16]}...)"
            )

        report["chains"][entry_type] = {
            "entries": len(chain),
            "first_position": int(chain[0]["chain_position"]),
            "last_position": int(chain[-1]["chain_position"]),
            "tip_hash": observed_tip,
            "valid": not problems,
            "problems": problems,
        }
        if problems:
            report["ok"] = False

    report["entry_count"] = len(entries)
    report["complete"] = bundle.get("complete")
    report["server_total_count"] = bundle.get("server_total_count")
    return report


def render(report, bundle):
    src = bundle.get("source", {})
    print("Bundle verification (offline)")
    print(f"  source endpoint  {src.get('endpoint', '?')}")
    print(f"  filters          {src.get('filters') or '(none - full ledger)'}")
    print(f"  entries          {report['entry_count']} (server reported {report['server_total_count']})")
    print(f"  complete export  {'yes' if report['complete'] else 'NO'}")
    print()
    if not report["chains"]:
        print("  bundle contains no entries")
        return
    for entry_type, info in sorted(report["chains"].items()):
        status = "VALID" if info["valid"] else "INVALID"
        print(
            f"  {entry_type:<40} {status:<8} {info['entries']:>7} entries  "
            f"positions {info['first_position']}..{info['last_position']}"
        )
        for problem in info["problems"][:10]:
            print(f"      - {problem}")
        if len(info["problems"]) > 10:
            print(f"      - ... {len(info['problems']) - 10} more")
    print()
    if report["ok"]:
        print("  All chains verified: hashes and links recomputed locally, tail matches recorded tip.")
        print("  Note: writer signatures are covered by the hash but not cryptographically")
        print("  checked here (that needs the key named by signer_key_reference).")
    else:
        print("  VERIFICATION FAILED - do not treat this bundle as evidence.")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("bundle")
    ap.add_argument("--json", action="store_true", help="emit the machine-readable report")
    args = ap.parse_args(argv)

    with open(args.bundle, encoding="utf-8") as fh:
        bundle = json.load(fh)

    report = verify_bundle(bundle)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        render(report, bundle)
    if not report["chains"]:
        return 2
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
