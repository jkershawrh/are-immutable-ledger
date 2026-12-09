"""Shared helpers for the ledger consumer examples.

Standard library only, so these run anywhere Python does: no grpc, no SDK
install, no network beyond the REST gateway you point them at.

Two things matter here and both are deliberately explicit:

* ``fetch_all_entries`` walks the REST pagination contract and returns the
  server's own ``total_count`` alongside the entries, so callers can detect a
  short read instead of silently trusting what they collected.
* ``canonical_entry_hash`` reimplements the ledger's V3 entry hash
  (``src/crypto/mod.rs``). That is what makes offline verification possible:
  given the JSON ``GET /api/entries`` returns, you can recompute the digest the
  writer committed to without asking the server anything.
"""

from __future__ import annotations

import hashlib
import json
import os
import urllib.error
import urllib.parse
import urllib.request

HASH_V3 = "ARE_LEDGER_ENTRY_HASH_V3"

#: Where the demo compose stack puts the REST gateway.
DEFAULT_ENDPOINT = "http://127.0.0.1:18099"


def default_endpoint() -> str:
    """Endpoint from ``LEDGER``, else the demo stack's port."""
    return os.environ.get("LEDGER", "").strip() or DEFAULT_ENDPOINT


def default_token() -> str:
    """Bearer token from ``LEDGER_TOKEN``, else empty (demo gateway is open)."""
    return os.environ.get("LEDGER_TOKEN", "").strip()

# Field order is normative: it mirrors canonical_entry_hash_v3() in
# src/crypto/mod.rs. Content is hashed as raw bytes, and the two proof blobs
# (writer_signature, attestation_report) are hashed as bytes, not hex text.
_HASH_FIELDS = (
    "hash_version",
    "entry_id",
    "entry_type",
    "agent_id",
    "content",
    "content_type",
    "source_id",
    "correlation_id",
    "idempotency_key",
    "input_hash",
    "writer_signature",
    "signer_key_reference",
    "attestation_report",
    "chain_position",
    "written_ts_ms",
    "previous_hash",
)


class LedgerError(RuntimeError):
    """Raised when the gateway answers with a non-2xx status."""

    def __init__(self, status: int, body: str, url: str):
        super().__init__(f"HTTP {status} from {url}: {body[:300]}")
        self.status = status
        self.body = body


def fetch_json(endpoint: str, path: str, params=None, token: str = ""):
    """GET ``endpoint + path`` and decode JSON, surfacing HTTP errors as-is."""
    url = endpoint.rstrip("/") + path
    if params:
        clean = {k: v for k, v in params.items() if v not in (None, "")}
        if clean:
            url += "?" + urllib.parse.urlencode(clean)
    req = urllib.request.Request(url)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise LedgerError(exc.code, exc.read().decode("utf-8", "replace"), url) from exc


def fetch_all_entries(
    endpoint: str,
    token: str = "",
    page_size: int = 500,
    max_entries: int = 0,
    **filters,
):
    """Collect every entry matching ``filters``.

    Returns ``(entries, total_count)``. ``total_count`` is what the server
    reported for the same filter, so ``len(entries) != total_count`` is a real
    signal that the export is incomplete (a page failed, the ledger moved under
    a time-bounded window, or a cap was hit).
    """
    entries = []
    page_token = ""
    total = None
    while True:
        body = fetch_json(
            endpoint,
            "/api/entries",
            params={**filters, "page_size": page_size, "page_token": page_token},
            token=token,
        )
        entries.extend(body["entries"])
        if total is None:
            total = body.get("total_count", 0)
        page_token = body.get("next_page_token", "")
        if not page_token:
            break
        if max_entries and len(entries) >= max_entries:
            break
    if max_entries:
        entries = entries[:max_entries]
    return entries, (total if total is not None else len(entries))


def _field(name: str, value: bytes) -> bytes:
    return name.encode() + b":" + str(len(value)).encode() + b":" + value + b"\n"


def canonical_entry_hash(entry: dict) -> str:
    """Recompute the V3 entry hash from a ``/api/entries`` object.

    Raises ``ValueError`` when the payload cannot be re-hashed faithfully —
    notably when ``content_raw`` is absent (it is omitted by
    ``include_content_raw=false``) or the hash version is unknown. Failing
    loudly beats returning a digest that does not cover the content.
    """
    version = entry.get("hash_version") or HASH_V3
    if version != HASH_V3:
        raise ValueError(f"unsupported hash_version {version!r}; this example implements V3 only")

    raw_content = entry.get("content_raw")
    if entry.get("content_omitted") or raw_content is None:
        raise ValueError(
            "entry has no content_raw (the export used include_content_raw=false); "
            "the hash cannot be recomputed"
        )

    values = {
        "hash_version": version.encode(),
        "entry_id": str(entry["entry_id"]).encode(),
        "entry_type": str(entry["entry_type"]).encode(),
        "agent_id": str(entry.get("agent_id", "")).encode(),
        "content": raw_content.encode("utf-8"),
        "content_type": str(entry.get("content_type", "")).encode(),
        "source_id": str(entry.get("source_id", "")).encode(),
        "correlation_id": str(entry.get("correlation_id", "")).encode(),
        "idempotency_key": str(entry.get("idempotency_key", "")).encode(),
        "input_hash": str(entry.get("input_hash", "")).encode(),
        "writer_signature": bytes.fromhex(entry.get("writer_signature") or ""),
        "signer_key_reference": str(entry.get("signer_key_reference", "")).encode(),
        "attestation_report": bytes.fromhex(entry.get("attestation_report") or ""),
        "chain_position": str(int(entry["chain_position"])).encode(),
        "written_ts_ms": str(int(entry["written_ts"])).encode(),
        "previous_hash": str(entry.get("previous_hash", "")).encode(),
    }

    buf = bytearray(version.encode() + b"\n")
    for name in _HASH_FIELDS:
        buf += _field(name, values[name])
    return hashlib.sha256(bytes(buf)).hexdigest()


def group_by_chain(entries):
    """Return ``{entry_type: [entries sorted by chain_position]}``."""
    chains = {}
    for entry in entries:
        chains.setdefault(entry["entry_type"], []).append(entry)
    for chain in chains.values():
        chain.sort(key=lambda e: int(e["chain_position"]))
    return chains
