#!/usr/bin/env python3
"""Export a provable bundle of ledger entries to a single JSON file.

The bundle is the unit of evidence you hand to someone who does not trust the
ledger: it carries the entries themselves, the chain summary observed at
export time, and enough metadata to re-verify the whole thing offline with
``ledger_verify.py``.

    # everything (bounded)
    ./ledger_export.py --endpoint http://127.0.0.1:18099 \
        --out evidence-$(date +%Y%m%d).json

    # one investigation: everything sharing a correlation id
    ./ledger_export.py --correlation-id 083afb94-... --out case-1234.json

    # a compliance window
    ./ledger_export.py --from-ts 1765000000000 --to-ts 1765600000000 --out q4.json
"""

from __future__ import annotations

import argparse
import json
import sys
import time

from _common import (
    default_endpoint,
    default_token,
    fetch_all_entries,
    fetch_json,
    group_by_chain,
)


def build_bundle(entries, total_count, endpoint, filters, token_present):
    chains = group_by_chain(entries)
    summary = {}
    for entry_type, chain in chains.items():
        summary[entry_type] = {
            "entries": len(chain),
            "first_position": int(chain[0]["chain_position"]),
            "last_position": int(chain[-1]["chain_position"]),
            # The tip as this export observed it. Verification compares the
            # last exported entry against this value, so a chain that shrank
            # after the export is detectable even without the server.
            "tip_hash": chain[-1]["entry_hash"],
            "tip_entry_id": chain[-1]["entry_id"],
            "tip_written_ts": int(chain[-1]["written_ts"]),
            "contiguous": _contiguous(chain),
        }
    return {
        "bundle_version": 1,
        "exported_at_ms": int(time.time() * 1000),
        "source": {
            "endpoint": endpoint,
            "authenticated": token_present,
            "filters": {k: v for k, v in filters.items() if v not in (None, "")},
        },
        "server_total_count": total_count,
        "entry_count": len(entries),
        # Only a server-reported total can certify completeness. A caller that
        # declined the count gets None here, and None is not "yes".
        "complete": total_count is not None and len(entries) == total_count,
        "chains": summary,
        "entries": entries,
    }


def _contiguous(chain) -> bool:
    """True when chain positions run 1-by-1 from first to last."""
    positions = [int(e["chain_position"]) for e in chain]
    return all(b - a == 1 for a, b in zip(positions, positions[1:]))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--endpoint", default=default_endpoint(), help="REST gateway base URL (env LEDGER)")
    ap.add_argument("--token", default=default_token(), help="bearer token, if the gateway requires one (env LEDGER_TOKEN)")
    ap.add_argument("--entry-type", default="")
    ap.add_argument("--source-id", default="")
    ap.add_argument("--agent-id", default="")
    ap.add_argument("--correlation-id", default="")
    ap.add_argument("--from-ts", type=int, default=None, help="inclusive lower bound, unix ms")
    ap.add_argument("--to-ts", type=int, default=None, help="inclusive upper bound, unix ms")
    ap.add_argument("--page-size", type=int, default=500)
    ap.add_argument("--max-entries", type=int, default=0, help="0 = no cap")
    ap.add_argument("--out", required=True)
    args = ap.parse_args(argv)

    filters = {
        "entry_type": args.entry_type,
        "source_id": args.source_id,
        "agent_id": args.agent_id,
        "correlation_id": args.correlation_id,
        "from_ts": args.from_ts,
        "to_ts": args.to_ts,
    }

    # Confirm the endpoint is reachable and the filter is sane before pulling
    # a large export: a typo'd URL otherwise looks like an empty ledger.
    fetch_json(args.endpoint, "/api/summary", params={"entry_type": args.entry_type}, token=args.token)

    entries, total = fetch_all_entries(
        args.endpoint,
        token=args.token,
        page_size=args.page_size,
        max_entries=args.max_entries,
        **{k: v for k, v in filters.items() if v is not None},
    )

    bundle = build_bundle(entries, total, args.endpoint, filters, bool(args.token))
    with open(args.out, "w", encoding="utf-8") as fh:
        json.dump(bundle, fh, indent=2, sort_keys=False)

    print(f"wrote {args.out}")
    print(f"  entries          {len(entries)} (server reported {total})")
    print(f"  complete         {'yes' if bundle['complete'] else 'NO - window moved, capped, or server reported no total'}")
    for entry_type, info in bundle["chains"].items():
        flag = "" if info["contiguous"] else "  <-- positions have gaps"
        print(
            f"  {entry_type:<40} {info['entries']:>8} entries"
            f"  positions {info['first_position']}..{info['last_position']}{flag}"
        )
    if not entries:
        print("  (nothing matched the filter)")
    return 0 if bundle["complete"] else 2


if __name__ == "__main__":
    sys.exit(main())
