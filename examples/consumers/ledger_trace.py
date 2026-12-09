#!/usr/bin/env python3
"""Reconstruct one investigation across systems from a correlation id.

A correlation id is the thread that ties an agent's request to every other
system that touched it. ``/api/timeline`` already groups by correlation id and
flags cross-system links; this prints it as a readable story instead of raw
JSON — the shape of thing you paste into an incident channel or attach to an
audit finding.

    ./ledger_trace.py --correlation-id 083afb94-437e-48df-a9ad-1d77a0acd496

Without ``--correlation-id`` it prints the cross-system correlations currently
visible, which is a quick way to find one worth tracing.
"""

from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime, timezone

from _common import default_endpoint, default_token, fetch_json

# Fields worth surfacing, in priority order. Content shapes differ per producer
# (Praxis PPE decisions, GCL audit verdicts, cascade records), so this is a
# best-effort summary, not a schema.
_INTERESTING = (
    "decision",
    "disposition",
    "verdict",
    "outcome",
    "status",
    "action",
    "tool",
    "tool_name",
    "policy",
    "reason",
    "denied",
    "allowed",
    "salary",
    "employee_id",
    "class_uid",
    "activity_name",
    "step",
    "severity",
)


def ts(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).strftime("%Y-%m-%d %H:%M:%S.%f")[:-3]


def summarise(content):
    if not isinstance(content, dict):
        return ""
    flat = {}

    def walk(obj, prefix=""):
        for key, value in obj.items():
            path = f"{prefix}{key}"
            if isinstance(value, dict):
                walk(value, path + ".")
            elif isinstance(value, (str, int, float, bool)) or value is None:
                flat[path] = value

    walk(content)
    bits = []
    for key in _INTERESTING:
        for path, value in flat.items():
            if path == key or path.endswith("." + key):
                bits.append(f"{path}={value}")
                break
    return " ".join(bits[:6])


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--endpoint", default=default_endpoint())
    ap.add_argument("--token", default=default_token())
    ap.add_argument("--correlation-id", default="")
    ap.add_argument("--json", action="store_true", help="print the raw timeline response")
    args = ap.parse_args(argv)

    timeline = fetch_json(
        args.endpoint,
        "/api/timeline",
        params={"correlation_id": args.correlation_id},
        token=args.token,
    )
    if args.json:
        print(json.dumps(timeline, indent=2))
        return 0

    entries = timeline.get("entries", [])
    if not entries:
        print(f"No entries for correlation id {args.correlation_id or '(any)'}.")
        return 2

    sources = sorted({e.get("source_id") or "(unknown)" for e in entries})
    types = sorted({e["entry_type"] for e in entries})
    print(f"Correlation {args.correlation_id or '(multiple)'}")
    print(f"  {len(entries)} entries, {len(sources)} source(s), {len(types)} entry type(s)")
    print(f"  sources   {', '.join(sources)}")
    print(f"  window    {ts(int(entries[0]['written_ts']))} .. {ts(int(entries[-1]['written_ts']))}")
    print()
    for entry in entries:
        detail = summarise(entry.get("content"))
        print(
            f"  {ts(int(entry['written_ts']))}  {entry.get('source_id') or '-':<24} "
            f"{entry['entry_type']:<28} {detail}"
        )

    cross = timeline.get("cross_links") or {}
    if cross:
        print()
        print("  Cross-system links (same correlation id, different source_id):")
        for correlation, ids in cross.items():
            print(f"    {correlation}: {len(ids)} entries")
    if timeline.get("truncated"):
        print()
        print("  NOTE: response was truncated by the gateway's result cap.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
