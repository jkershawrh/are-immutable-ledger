#!/usr/bin/env python3
"""Follow the ledger and emit new entries as a SIEM-style stream.

The ledger is not a message broker, but "what got written since I last looked"
is a cheap and robust feed: poll ``/api/entries`` with a moving ``from_ts``
bound and print one JSON object per line, ready for a file tailer, a pipe into
``jq``, or an HTTP collector.

    ./ledger_siem_tail.py --follow                  # keep streaming
    ./ledger_siem_tail.py --since-minutes 30        # one catch-up pass
    ./ledger_siem_tail.py --follow | jq -c 'select(.derived.denied)'

Each line is a plain ledger entry plus a ``derived`` block this adapter adds:
which chain, whether the content looks like a denial, and a severity hint. The
``derived`` block is this script's interpretation, not ledger data — keep the
distinction when you forward it.

Exactly-once is deliberately not promised: overlapping windows can repeat an
entry, and consumers should deduplicate on ``entry_id`` (or on
``(entry_type, chain_position)``, which is unique per chain).
"""

from __future__ import annotations

import argparse
import json
import sys
import time

from _common import default_endpoint, default_token, fetch_all_entries

DENY_HINTS = ("denied", "deny", "blocked", "rejected", "violation", "failure", "failed", "escalat")


def derive(entry):
    content = entry.get("content") if isinstance(entry.get("content"), dict) else {}
    blob = json.dumps(content).lower()
    denied = any(hint in blob for hint in DENY_HINTS)
    return {
        "chain": entry["entry_type"],
        "position": entry["chain_position"],
        "denied": denied,
        "severity": "warning" if denied else "info",
        "source_id": entry.get("source_id") or "",
        "correlation_id": entry.get("correlation_id") or "",
    }


def emit(entries, include_derived=True):
    out = sys.stdout
    for entry in entries:
        record = dict(entry)
        if include_derived:
            record["derived"] = derive(entry)
        out.write(json.dumps(record, separators=(",", ":")) + "\n")
    out.flush()


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--endpoint", default=default_endpoint())
    ap.add_argument("--token", default=default_token())
    ap.add_argument("--entry-type", default="", help="restrict to one chain")
    ap.add_argument("--source-id", default="")
    ap.add_argument("--since-minutes", type=float, default=5.0, help="initial catch-up window")
    ap.add_argument("--poll-seconds", type=float, default=2.0)
    ap.add_argument("--follow", action="store_true", help="keep polling instead of one pass")
    ap.add_argument("--no-derived", action="store_true")
    args = ap.parse_args(argv)

    cursor_ms = int(time.time() * 1000) - int(args.since_minutes * 60_000)
    print(f"# following from {cursor_ms} (unix ms) - entries are JSON lines", file=sys.stderr)

    while True:
        started = time.time()
        try:
            entries, _total = fetch_all_entries(
                args.endpoint,
                token=args.token,
                from_ts=cursor_ms,
                entry_type=args.entry_type,
                source_id=args.source_id,
                # A tail never claims completeness, so it must not pay for the
                # COUNT that a completeness claim needs.
                include_total_count=False,
            )
        except Exception as exc:  # keep the feed alive through transient errors
            print(f"# poll failed: {exc}", file=sys.stderr)
            if not args.follow:
                return 1
            time.sleep(args.poll_seconds)
            continue

        fresh = [e for e in entries if int(e["written_ts"]) >= cursor_ms]
        fresh.sort(key=lambda e: (int(e["written_ts"]), e["entry_type"], int(e["chain_position"])))
        emit(fresh, include_derived=not args.no_derived)

        # Advance past the newest timestamp seen. Entries written in the same
        # millisecond as the cursor can be missed; the window overlap on the
        # next poll (equal timestamp) keeps that rare case consistent with the
        # at-least-once contract stated above.
        if fresh:
            cursor_ms = max(int(fresh[-1]["written_ts"]), cursor_ms)

        if not args.follow:
            return 0
        elapsed = time.time() - started
        time.sleep(max(0.0, args.poll_seconds - elapsed))


if __name__ == "__main__":
    sys.exit(main())
