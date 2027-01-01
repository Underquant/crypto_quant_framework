"""P6 tests for the Rust backtest engine PyO3 bindings (`crypto_quant_core`).

Build the extension with `uv run maturin develop -m rust/crates/quant-py/Cargo.toml`
before running pytest.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import crypto_quant_core as rust_core
import pytest

FIXTURE_DIR = Path(__file__).resolve().parents[1] / "fixtures" / "p6"
GOLDEN_HASH = "c6370382d9acc7d3d5ec07cffec6d9b8"


def _load_fixture() -> tuple[str, str, dict[str, Any]]:
    scenario_json = (FIXTURE_DIR / "scenario.json").read_text(encoding="utf-8")
    events_jsonl = (FIXTURE_DIR / "events.jsonl").read_text(encoding="utf-8")
    golden: dict[str, Any] = json.loads(
        (FIXTURE_DIR / "golden_result.json").read_text(encoding="utf-8")
    )
    return scenario_json, events_jsonl, golden


def test_run_backtest_scenario_json_matches_rust_golden() -> None:
    scenario_json, events_jsonl, golden = _load_fixture()
    result = json.loads(rust_core.run_backtest_scenario_json(scenario_json, events_jsonl))
    assert result == golden
    assert result["replay_hash"] == GOLDEN_HASH
    assert rust_core.backtest_replay_hash(scenario_json, events_jsonl) == GOLDEN_HASH


def test_run_backtest_uses_embedded_events_when_jsonl_omitted() -> None:
    scenario_json, _events_jsonl, golden = _load_fixture()
    result = json.loads(rust_core.run_backtest_scenario_json(scenario_json))
    assert result == golden
    assert rust_core.backtest_replay_hash(scenario_json) == GOLDEN_HASH


def test_run_backtest_jsonl_argument_overrides_embedded_events() -> None:
    scenario_json, events_jsonl, golden = _load_fixture()
    scenario: dict[str, Any] = json.loads(scenario_json)
    scenario.pop("events")
    stripped = json.dumps(scenario)
    result = json.loads(rust_core.run_backtest_scenario_json(stripped, events_jsonl))
    assert result == golden
    assert result["events_processed"] == 5
    empty = rust_core.run_backtest_scenario_json(stripped)
    assert json.loads(empty)["events_processed"] == 0


def test_backtest_decimal_outputs_are_exact_strings() -> None:
    scenario_json, events_jsonl, _golden = _load_fixture()
    result = json.loads(rust_core.run_backtest_scenario_json(scenario_json, events_jsonl))
    assert isinstance(result["final_cash"], str)
    assert result["final_cash"] == "9803.859775000"
    assert isinstance(result["final_equity"], str)
    assert result["final_equity"] == "10007.859775000"
    assert isinstance(result["fills"], list)
    assert result["fills"][0]["price"] == "100.05"


def test_backtest_errors_map_to_python_exceptions() -> None:
    with pytest.raises(ValueError):
        rust_core.run_backtest_scenario_json("{not json")
    scenario_json, _events_jsonl, _golden = _load_fixture()
    with pytest.raises(ValueError, match="line 1"):
        rust_core.run_backtest_scenario_json(scenario_json, "not-an-envelope")
    with pytest.raises(ValueError):
        rust_core.run_backtest_scenario_json('{"config": {"initial_cash": "abc"}}')


def test_backtest_replay_hash_is_stable_across_calls() -> None:
    scenario_json, events_jsonl, _golden = _load_fixture()
    hashes = {
        rust_core.backtest_replay_hash(scenario_json, events_jsonl) for _ in range(3)
    }
    assert hashes == {GOLDEN_HASH}
