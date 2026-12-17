"""The consumer examples must not invent a ``total_count`` they never received.

The gateway stopped paying for the COUNT unless the caller asks
(``include_total_count=true``), because one unbounded count measured 151.6 s
against infra01 while the page it annotates took 36.6 ms. ``total_count`` is
therefore ``None`` by default, and every consumer built on the shared helper
read that ``None`` as "the server agreed with whatever I collected":

* ``fetch_all_entries`` returned ``len(entries)`` in place of the answer;
* ``ledger_export.py`` wrote ``"complete": len(entries) == total_count``, which
  was then trivially true for every bundle.

A bundle that certifies its own completeness is worse than one that admits it
cannot tell, so these tests pin the honest behaviour: ask for the count, fail
loudly when the server declines, and never turn absence into a number.
"""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples" / "consumers"))

import _common  # noqa: E402
import ledger_export  # noqa: E402


def _entry(position, entry_type="decision.record"):
    return {
        "entry_id": f"entry-{position}",
        "entry_type": entry_type,
        "chain_position": position,
        "written_ts": 1_700_000_000_000 + position,
        "entry_hash": f"hash-{position}",
    }


class _Gateway:
    """Stands in for ``fetch_json``, recording the parameters of each page."""

    def __init__(self, pages):
        self.pages = pages
        self.calls = []

    def __call__(self, endpoint, path, params=None, token=""):
        self.calls.append({"path": path, "params": dict(params or {})})
        return self.pages[len(self.calls) - 1]


def test_every_page_asks_for_the_server_count(monkeypatch):
    gateway = _Gateway([
        {"entries": [_entry(1)], "next_page_token": "cursor", "total_count": 2},
        {"entries": [_entry(2)], "next_page_token": "", "total_count": 2},
    ])
    monkeypatch.setattr(_common, "fetch_json", gateway)

    entries, total = _common.fetch_all_entries("http://ledger", page_size=1)

    assert len(entries) == 2
    assert total == 2
    assert [call["params"]["include_total_count"] for call in gateway.calls] == ["true", "true"]
    assert all(call["path"] == "/api/entries" for call in gateway.calls)


@pytest.mark.parametrize("reported", [None, "2", 2.0, -1])
def test_a_self_reported_count_that_the_server_never_sent_is_loud(monkeypatch, reported):
    """Absence, a string, a float, and a negative are all "we cannot certify this"."""
    gateway = _Gateway([
        {"entries": [_entry(1), _entry(2)], "next_page_token": "", "total_count": reported},
    ])
    monkeypatch.setattr(_common, "fetch_json", gateway)

    with pytest.raises(_common.LedgerContractError) as excinfo:
        _common.fetch_all_entries("http://ledger")

    message = str(excinfo.value)
    assert "total_count" in message
    assert "include_total_count=False" in message


def test_a_declined_count_is_none_and_costs_nothing(monkeypatch):
    """A caller that does not need completeness gets ``None``, never a guess."""
    gateway = _Gateway([
        {"entries": [_entry(1)], "next_page_token": "", "total_count": 1},
    ])
    monkeypatch.setattr(_common, "fetch_json", gateway)

    entries, total = _common.fetch_all_entries("http://ledger", include_total_count=False)

    assert len(entries) == 1
    assert total is None
    assert "include_total_count" not in gateway.calls[0]["params"]


def test_a_short_read_keeps_the_server_total(monkeypatch):
    """Three of ten reported entries must stay distinguishable from three of three."""
    gateway = _Gateway([
        {"entries": [_entry(1), _entry(2), _entry(3)], "next_page_token": "", "total_count": 10},
    ])
    monkeypatch.setattr(_common, "fetch_json", gateway)

    entries, total = _common.fetch_all_entries("http://ledger")

    assert len(entries) == 3
    assert total == 10


def test_export_bundle_cannot_certify_what_the_server_did_not_report():
    bundle = ledger_export.build_bundle([_entry(1)], None, "http://ledger", {}, False)

    assert bundle["server_total_count"] is None
    assert bundle["entry_count"] == 1
    assert bundle["complete"] is False


def test_export_bundle_is_complete_only_on_a_matching_server_total():
    complete = ledger_export.build_bundle([_entry(1), _entry(2)], 2, "http://ledger", {}, False)
    short = ledger_export.build_bundle([_entry(1)], 2, "http://ledger", {}, False)

    assert complete["complete"] is True
    assert short["complete"] is False
