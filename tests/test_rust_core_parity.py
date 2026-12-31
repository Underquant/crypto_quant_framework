"""Cross-language P1 parity tests: Python `core/` vs compiled Rust `crypto_quant_core`.

Golden fixtures are produced by `scripts/generate_p1_golden_fixtures.py` and are
also consumed by `rust/crates/quant-core/tests/golden_parity.rs`. Build the
extension with `uv run maturin develop -m rust/crates/quant-py/Cargo.toml`
before running pytest.
"""
from __future__ import annotations

import json
from dataclasses import fields as dataclass_fields
from decimal import Decimal
from pathlib import Path
from typing import Any, cast

import crypto_quant_core as rust_core
import pytest

import core.order as py_order_module
import exchange_interface.errors as py_errors
from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.market_data import (
    Candle,
    FundingEvent,
    OrderBookLevel,
    OrderBookSnapshot,
    Tick,
    TickSide,
)
from core.order import (
    InvalidOrderTransitionError,
    Order,
    OrderSide,
    OrderStatus,
    OrderType,
    TimeInForce,
)
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp

FIXTURE_PATH = Path(__file__).resolve().parents[1] / "fixtures" / "p1_core_golden.json"
NS_PER_MS = 1_000_000


def load_golden() -> dict[str, Any]:
    return cast("dict[str, Any]", json.loads(FIXTURE_PATH.read_text(encoding="utf-8")))


def golden_rule(spec: dict[str, Any]) -> PrecisionRule:
    return PrecisionRule(
        step=Decimal(spec["step"]),
        min_value=Decimal(spec["min_value"]) if spec["min_value"] is not None else None,
        max_value=Decimal(spec["max_value"]) if spec["max_value"] is not None else None,
    )


def golden_symbol(value: dict[str, Any]) -> Symbol:
    return Symbol(
        exchange=value["venue"],
        base=value["base"],
        quote=value["quote"],
        market_type=MarketType(value["market_type"]),
        native_symbol=value["native_symbol"],
    )


def golden_contract(value: dict[str, Any]) -> ContractSpec:
    perp_data = value["perpetual"]
    perpetual: PerpetualDetails | None = None
    if perp_data is not None:
        funding_data = perp_data["funding"]
        perpetual = PerpetualDetails(
            contract_multiplier=Decimal(perp_data["contract_multiplier"]),
            default_margin_mode=MarginMode(perp_data["default_margin_mode"]),
            max_leverage=Decimal(perp_data["max_leverage"]),
            funding=FundingSchedule(
                interval_hours=funding_data["interval_hours"],
                funding_rate_cap=Decimal(funding_data["funding_rate_cap"])
                if funding_data["funding_rate_cap"] is not None
                else None,
            ),
            maintenance_margin_rate=Decimal(perp_data["maintenance_margin_rate"]),
            liquidation_fee_rate=Decimal(perp_data["liquidation_fee_rate"]),
        )
    return ContractSpec(
        symbol=golden_symbol(value["symbol"]),
        precision=PrecisionSpec(
            price=golden_rule(value["precision"]["price"]),
            quantity=golden_rule(value["precision"]["quantity"]),
            min_notional=Decimal(value["precision"]["min_notional"])
            if value["precision"]["min_notional"] is not None
            else None,
        ),
        is_active=value["is_active"],
        perpetual=perpetual,
    )


def golden_full_order(value: dict[str, Any]) -> Order:
    created = Timestamp.from_ms(value["created_at_ms"])
    order = Order(
        client_order_id=value["client_order_id"],
        symbol=next(s for s in GOLDEN_SYMBOLS if s.canonical == value["symbol"]),
        side=OrderSide(value["side"]),
        order_type=OrderType(value["order_type"]),
        quantity=Decimal(value["quantity"]),
        price=Decimal(value["price"]) if value["price"] is not None else None,
        time_in_force=TimeInForce(value["time_in_force"]),
        reduce_only=value["reduce_only"],
        exchange_order_id=value["exchange_order_id"],
        status=OrderStatus(value["initial_status"]),
        filled_quantity=Decimal(value["filled_quantity"]),
        average_fill_price=Decimal(value["average_fill_price"])
        if value["average_fill_price"] is not None
        else None,
        created_at=created,
        updated_at=Timestamp.from_ms(value["updated_at_ms"]),
        rejection_reason=value["rejection_reason"],
    )
    for status, at_ms in zip(value["transitions"], value["transitions_at_ms"], strict=True):
        order.transition_to(OrderStatus(status), at=Timestamp.from_ms(at_ms))
    return order


GOLDEN_SYMBOLS = [
    Symbol(
        exchange="binance",
        base="BTC",
        quote="USDT",
        market_type=MarketType.LINEAR_PERPETUAL,
        native_symbol="BTCUSDT",
    ),
    Symbol(
        exchange="mock",
        base="ETH",
        quote="USDT",
        market_type=MarketType.SPOT,
        native_symbol="ETHUSDT",
    ),
]


def test_schema_version_and_logging() -> None:
    assert rust_core.schema_version() == 1
    rust_core.init_logging("warn")


def test_golden_symbol_parity() -> None:
    golden = load_golden()
    for entry in golden["symbols"]:
        market_type = MarketType(entry["market_type"])
        py_symbol = Symbol(
            exchange=entry["venue"],
            base=entry["base"],
            quote=entry["quote"],
            market_type=market_type,
            native_symbol=entry["native_symbol"],
        )
        rust_market_type = (
            rust_core.PyMarketType.Spot
            if market_type == MarketType.SPOT
            else rust_core.PyMarketType.LinearPerpetual
        )
        rs_symbol = rust_core.PyInstrumentId(
            entry["venue"],
            entry["base"],
            entry["quote"],
            rust_market_type,
            entry["native_symbol"],
        )
        assert py_symbol.canonical == entry["canonical"] == rs_symbol.canonical
        assert str(rs_symbol) == entry["canonical"]
        assert rs_symbol.venue == py_symbol.exchange
        assert rs_symbol.market_type.value == py_symbol.market_type.value
        assert isinstance(hash(rs_symbol), int)


def test_golden_precision_parity() -> None:
    golden = load_golden()
    cases = golden["precision"]
    assert len(cases) == 43
    for case in cases:
        step = Decimal(case["step"])
        min_value = Decimal(case["min_value"]) if case.get("min_value") else None
        max_value = Decimal(case["max_value"]) if case.get("max_value") else None
        value = Decimal(case["value"])

        py_rule = PrecisionRule(step=step, min_value=min_value, max_value=max_value)
        rs_rule = rust_core.PyPrecisionRule(step, min_value, max_value)

        assert py_rule.round_down(value) == Decimal(case["round_down"])
        assert Decimal(rs_rule.round_down(value)) == py_rule.round_down(value)
        assert py_rule.round_up(value) == Decimal(case["round_up"])
        assert Decimal(rs_rule.round_up(value)) == py_rule.round_up(value)
        assert py_rule.round_half_up(value) == Decimal(case["round_half_up"])
        assert Decimal(rs_rule.round_half_up(value)) == py_rule.round_half_up(value)
        assert py_rule.is_valid(value) == case["is_valid"]
        assert rs_rule.is_valid(value) == py_rule.is_valid(value)


def test_golden_precision_specs_parity() -> None:
    golden = load_golden()
    cases = golden["precision_specs"]
    assert len(cases) == 2
    for case in cases:
        price = golden_rule(case["price"])
        quantity = golden_rule(case["quantity"])
        min_notional = Decimal(case["min_notional"]) if case["min_notional"] is not None else None
        py_spec = PrecisionSpec(price=price, quantity=quantity, min_notional=min_notional)
        rs_spec = rust_core.PyPrecisionSpec(
            rust_core.PyPrecisionRule(str(price.step), str(price.min_value), str(price.max_value))
            if price.min_value is not None or price.max_value is not None
            else rust_core.PyPrecisionRule(str(price.step)),
            rust_core.PyPrecisionRule(str(quantity.step), str(quantity.min_value), str(quantity.max_value))
            if quantity.min_value is not None or quantity.max_value is not None
            else rust_core.PyPrecisionRule(str(quantity.step)),
            str(min_notional) if min_notional is not None else None,
        )
        assert py_spec.min_notional == min_notional
        assert rs_spec.validate_notional(Decimal(1), Decimal(1)) == py_spec.validate_notional(
            Decimal(1), Decimal(1)
        )
        rs_price = rs_spec.price
        rs_quantity = rs_spec.quantity
        assert rs_price.step == str(price.step)
        assert rs_price.min_value == (str(price.min_value) if price.min_value is not None else None)
        assert rs_price.max_value == (str(price.max_value) if price.max_value is not None else None)
        assert rs_quantity.step == str(quantity.step)
        assert rs_quantity.min_value == (
            str(quantity.min_value) if quantity.min_value is not None else None
        )
        assert rs_quantity.max_value == (
            str(quantity.max_value) if quantity.max_value is not None else None
        )
        assert rs_spec.min_notional == (str(min_notional) if min_notional is not None else None)
        for check in case["validate_notional"]:
            expected = py_spec.validate_notional(Decimal(check["price"]), Decimal(check["quantity"]))
            assert expected == check["expected"]
            assert rs_spec.validate_notional(
                Decimal(check["price"]), Decimal(check["quantity"])
            ) == expected


def test_golden_timestamp_parity_and_submillisecond_guard() -> None:
    golden = load_golden()
    for case in golden["timestamps"]:
        epoch_ms = int(case["epoch_ms"])
        py_ts = Timestamp.from_ms(epoch_ms)
        rs_ts = rust_core.PyTimestampNs.from_epoch_ms(epoch_ms)
        assert rs_ts.epoch_ns == int(case["epoch_ns"])
        assert rs_ts.epoch_ms() == py_ts.epoch_ms == epoch_ms
        assert rust_core.PyTimestampNs.from_rfc3339(case["rfc3339"]).epoch_ns == rs_ts.epoch_ns
        assert rust_core.PyTimestampNs.from_rfc3339(rs_ts.to_rfc3339()).epoch_ns == rs_ts.epoch_ns

    sub_ms = rust_core.PyTimestampNs.from_epoch_ns(1_700_000_000_000_123_456)
    with pytest.raises(ValueError, match="sub-millisecond"):
        sub_ms.epoch_ms()

    stamps = rust_core.PyEventTimestamps.from_exchange_ms(1_700_000_000_000)
    stamps.validate()
    assert stamps.exchange_ts_ns is not None
    assert stamps.exchange_ts_ns.epoch_ms() == 1_700_000_000_000
    assert stamps.monotonic_ns > 0


def test_golden_event_timestamps_four_bases_parity() -> None:
    golden = load_golden()
    cases = golden["event_timestamps"]
    assert len(cases) == 3
    for case in cases:
        exchange = case["exchange_ts_ns"]
        rs_exchange = (
            rust_core.PyTimestampNs.from_epoch_ns(exchange) if exchange is not None else None
        )
        if not case["is_valid"]:
            with pytest.raises(ValueError):
                rust_core.PyEventTimestamps(
                    rs_exchange,
                    rust_core.PyTimestampNs.from_epoch_ns(case["receive_ts_ns"]),
                    rust_core.PyTimestampNs.from_epoch_ns(case["processing_ts_ns"]),
                    case["monotonic_ns"],
                )
            continue
        stamps = rust_core.PyEventTimestamps(
            rs_exchange,
            rust_core.PyTimestampNs.from_epoch_ns(case["receive_ts_ns"]),
            rust_core.PyTimestampNs.from_epoch_ns(case["processing_ts_ns"]),
            case["monotonic_ns"],
        )
        stamps.validate()
        assert (stamps.exchange_ts_ns.epoch_ns if stamps.exchange_ts_ns else None) == exchange
        assert stamps.receive_ts_ns.epoch_ns == case["receive_ts_ns"]
        assert stamps.processing_ts_ns.epoch_ns == case["processing_ts_ns"]
        assert stamps.monotonic_ns == case["monotonic_ns"]


def test_golden_contract_invariant_parity() -> None:
    golden = load_golden()
    assert golden["contracts"]["spot_with_perpetual_raises"]
    assert golden["contracts"]["perp_without_perpetual_raises"]

    spot = Symbol("ETH", "USDT", MarketType.SPOT, "mock", "ETHUSDT")
    perp = Symbol("BTC", "USDT", MarketType.LINEAR_PERPETUAL, "binance", "BTCUSDT")
    py_precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.001")),
    )
    rs_precision = rust_core.PyPrecisionSpec(
        rust_core.PyPrecisionRule("0.01"), rust_core.PyPrecisionRule("0.001")
    )
    rs_spot = rust_core.PyInstrumentId(
        "mock", "ETH", "USDT", rust_core.PyMarketType.Spot, "ETHUSDT"
    )
    rs_perp = rust_core.PyInstrumentId(
        "binance", "BTC", "USDT", rust_core.PyMarketType.LinearPerpetual, "BTCUSDT"
    )
    py_perp_details = PerpetualDetails(
        contract_multiplier=Decimal(1),
        default_margin_mode=MarginMode.CROSS,
        max_leverage=Decimal(10),
        funding=FundingSchedule(interval_hours=8),
        maintenance_margin_rate=Decimal("0.01"),
        liquidation_fee_rate=Decimal("0.001"),
    )
    rs_perp_details = rust_core.PyPerpetualDetails(
        "1",
        rust_core.PyMarginMode.Cross,
        "10",
        rust_core.PyFundingSchedule(8),
        "0.01",
        "0.001",
    )
    assert rs_perp_details.maintenance_margin_source.value == "PLACEHOLDER"

    with pytest.raises(ValueError):
        ContractSpec(symbol=spot, precision=py_precision, is_active=True, perpetual=py_perp_details)
    with pytest.raises(ValueError):
        rust_core.PyContractSpec(rs_spot, rs_precision, True, rs_perp_details)

    with pytest.raises(ValueError):
        ContractSpec(symbol=perp, precision=py_precision, is_active=True, perpetual=None)
    with pytest.raises(ValueError):
        rust_core.PyContractSpec(rs_perp, rs_precision, True, None)

    assert rust_core.PyContractSpec(rs_spot, rs_precision, True, None).is_perpetual is False
    assert rust_core.PyContractSpec(rs_perp, rs_precision, True, rs_perp_details).is_perpetual is True


def test_golden_contract_specs_field_parity() -> None:
    golden = load_golden()
    cases = golden["contract_specs"]
    assert len(cases) == 3
    for case in cases:
        py_spec = golden_contract(case)
        assert py_spec.symbol.canonical == case["symbol"]["canonical"]
        assert py_spec.is_active == case["is_active"]
        assert (py_spec.perpetual is not None) == case["is_perpetual"]
        assert py_spec.precision.price.step == Decimal(case["precision"]["price"]["step"])
        assert py_spec.precision.quantity.step == Decimal(case["precision"]["quantity"]["step"])
        min_notional = case["precision"]["min_notional"]
        assert py_spec.precision.min_notional == (
            Decimal(min_notional) if min_notional is not None else None
        )
        perp = py_spec.perpetual
        expected_perp = case["perpetual"]
        if perp is None or expected_perp is None:
            assert perp is None and expected_perp is None
        else:
            assert perp.contract_multiplier == Decimal(expected_perp["contract_multiplier"])
            assert perp.default_margin_mode.value == expected_perp["default_margin_mode"]
            assert perp.max_leverage == Decimal(expected_perp["max_leverage"])
            assert perp.funding.interval_hours == expected_perp["funding"]["interval_hours"]
            cap = expected_perp["funding"]["funding_rate_cap"]
            assert perp.funding.funding_rate_cap == (Decimal(cap) if cap is not None else None)
            assert perp.maintenance_margin_rate == Decimal(
                expected_perp["maintenance_margin_rate"]
            )
            assert perp.liquidation_fee_rate == Decimal(expected_perp["liquidation_fee_rate"])

    rs_precision = rust_core.PyPrecisionSpec(
        rust_core.PyPrecisionRule("0.01"), rust_core.PyPrecisionRule("0.001")
    )
    for case in cases:
        sym = case["symbol"]
        rs_symbol = rust_core.PyInstrumentId(
            sym["venue"],
            sym["base"],
            sym["quote"],
            rust_core.PyMarketType.Spot
            if sym["market_type"] == "SPOT"
            else rust_core.PyMarketType.LinearPerpetual,
            sym["native_symbol"],
        )
        perp_data = case["perpetual"]
        rs_perp: Any = None
        if perp_data is not None:
            funding = perp_data["funding"]
            rs_perp = rust_core.PyPerpetualDetails(
                perp_data["contract_multiplier"],
                rust_core.PyMarginMode.Cross
                if perp_data["default_margin_mode"] == "CROSS"
                else rust_core.PyMarginMode.Isolated,
                perp_data["max_leverage"],
                rust_core.PyFundingSchedule(
                    funding["interval_hours"], funding["funding_rate_cap"]
                ),
                perp_data["maintenance_margin_rate"],
                perp_data["liquidation_fee_rate"],
            )
        rs_spec = rust_core.PyContractSpec(rs_symbol, rs_precision, case["is_active"], rs_perp)
        assert rs_spec.symbol.canonical == sym["canonical"]
        assert rs_spec.is_active == case["is_active"]
        assert rs_spec.is_perpetual == case["is_perpetual"]
        if rs_perp is not None and perp_data is not None:
            details = rs_spec.perpetual
            assert details is not None
            assert details.contract_multiplier == perp_data["contract_multiplier"]
            assert details.default_margin_mode.value == perp_data["default_margin_mode"]
            assert details.max_leverage == perp_data["max_leverage"]
            assert details.funding.interval_hours == perp_data["funding"]["interval_hours"]
            cap = perp_data["funding"]["funding_rate_cap"]
            assert details.funding.funding_rate_cap == cap
            assert details.maintenance_margin_rate == perp_data["maintenance_margin_rate"]
            assert details.liquidation_fee_rate == perp_data["liquidation_fee_rate"]
            assert details.maintenance_margin_source.value == perp_data["maintenance_margin_source"]
        else:
            assert rs_spec.perpetual is None


def test_golden_order_state_machine_parity() -> None:
    golden = load_golden()
    created = rust_core.PyTimestampNs.from_epoch_ms(1_700_000_000_000)

    for case in golden["orders"]:
        py_symbol = Symbol("ETH", "USDT", MarketType.SPOT, "mock", "ETHUSDT")
        rs_symbol = rust_core.PyInstrumentId(
            "mock", "ETH", "USDT", rust_core.PyMarketType.Spot, "ETHUSDT"
        )
        py_order = Order(
            client_order_id=case["client_order_id"],
            symbol=py_symbol,
            side=OrderSide(case["side"]),
            order_type=OrderType(case["order_type"]),
            quantity=Decimal(case["quantity"]),
            price=Decimal(case["price"]) if case.get("price") else None,
        )
        rs_order = rust_core.PyOrder(
            case["client_order_id"],
            rs_symbol,
            rust_core.PyOrderSide.Buy if case["side"] == "BUY" else rust_core.PyOrderSide.Sell,
            rust_core.PyOrderType.Limit if case["order_type"] == "LIMIT" else rust_core.PyOrderType.Market,
            case["quantity"],
            case["price"],
            created_at=created,
        )
        py_error = False
        rs_error = False
        for status in case["transitions"]:
            if not py_error:
                try:
                    py_order.transition_to(OrderStatus(status))
                except InvalidOrderTransitionError:
                    py_error = True
            if not rs_error:
                try:
                    rs_order.transition_to(getattr(rust_core.PyOrderStatus, status), created)
                except rust_core.InvalidOrderTransitionError:
                    rs_error = True

        expected_error = case["expected_error"] is not None
        assert py_error == expected_error
        assert rs_error == expected_error
        assert py_order.status.value == case["final_status"] == rs_order.status.value
        assert py_order.is_terminal == case["is_terminal"] == rs_order.is_terminal
        assert Decimal(rs_order.remaining_quantity) == py_order.remaining_quantity


def test_golden_order_fields_parity() -> None:
    golden = load_golden()
    cases = golden["order_fields"]
    assert len(cases) == 4
    for case in cases:
        py_order = golden_full_order(case)
        assert py_order.client_order_id == case["client_order_id"]
        assert py_order.symbol.canonical == case["symbol"]
        assert py_order.side.value == case["side"]
        assert py_order.order_type.value == case["order_type"]
        assert py_order.quantity == Decimal(case["quantity"])
        assert py_order.price == (Decimal(case["price"]) if case["price"] is not None else None)
        assert py_order.time_in_force.value == case["time_in_force"]
        assert py_order.reduce_only == case["reduce_only"]
        assert py_order.exchange_order_id == case["exchange_order_id"]
        assert py_order.status.value == case["final_status"]
        assert py_order.filled_quantity == Decimal(case["filled_quantity"])
        assert py_order.average_fill_price == (
            Decimal(case["average_fill_price"]) if case["average_fill_price"] is not None else None
        )
        assert py_order.created_at.epoch_ms == case["created_at_ms"]
        assert py_order.updated_at.epoch_ms == case["updated_at_ms"]
        assert py_order.created_at.epoch_ms * NS_PER_MS == case["created_at_ns"]
        assert py_order.updated_at.epoch_ms * NS_PER_MS == case["updated_at_ns"]
        assert py_order.rejection_reason == case["rejection_reason"]
        assert py_order.remaining_quantity == Decimal(case["remaining_quantity"])
        assert py_order.is_terminal == case["is_terminal"]


def test_golden_order_fields_pyo3_parity() -> None:
    """PyO3 full-field getters/constructor match golden order fields."""
    golden = load_golden()
    created = rust_core.PyTimestampNs.from_epoch_ms(1_700_000_000_000)
    for case in golden["order_fields"]:
        sym = next(s for s in golden["symbols"] if s["canonical"] == case["symbol"])
        rs_symbol = rust_core.PyInstrumentId(
            sym["venue"],
            sym["base"],
            sym["quote"],
            rust_core.PyMarketType.Spot
            if sym["market_type"] == "SPOT"
            else rust_core.PyMarketType.LinearPerpetual,
            sym["native_symbol"],
        )
        rs_order = rust_core.PyOrder(
            case["client_order_id"],
            rs_symbol,
            rust_core.PyOrderSide.Buy if case["side"] == "BUY" else rust_core.PyOrderSide.Sell,
            rust_core.PyOrderType.Limit
            if case["order_type"] == "LIMIT"
            else rust_core.PyOrderType.Market,
            case["quantity"],
            case["price"],
            created_at=created,
            time_in_force=getattr(rust_core.PyTimeInForce, case["time_in_force"]),
            reduce_only=case["reduce_only"],
            exchange_order_id=case["exchange_order_id"],
            status=getattr(rust_core.PyOrderStatus, case["initial_status"]),
            filled_quantity=case["filled_quantity"],
            average_fill_price=case["average_fill_price"],
            updated_at=rust_core.PyTimestampNs.from_epoch_ns(case["updated_at_ns"]),
            rejection_reason=case["rejection_reason"],
        )
        assert rs_order.client_order_id == case["client_order_id"]
        assert rs_order.symbol.canonical == case["symbol"]
        assert rs_order.side.value == case["side"]
        assert rs_order.order_type.value == case["order_type"]
        assert rs_order.quantity == case["quantity"]
        assert rs_order.price == case["price"]
        assert rs_order.created_at.epoch_ns == case["created_at_ns"]
        for status, at_ms in zip(case["transitions"], case["transitions_at_ms"], strict=True):
            rs_order.transition_to(
                getattr(rust_core.PyOrderStatus, status),
                rust_core.PyTimestampNs.from_epoch_ms(at_ms),
            )
        assert rs_order.status.value == case["final_status"]
        assert rs_order.is_terminal == case["is_terminal"]
        assert Decimal(rs_order.remaining_quantity) == Decimal(case["remaining_quantity"])
        for field_name, expected in (
            ("time_in_force", case["time_in_force"]),
            ("reduce_only", case["reduce_only"]),
            ("exchange_order_id", case["exchange_order_id"]),
            ("filled_quantity", case["filled_quantity"]),
            ("average_fill_price", case["average_fill_price"]),
            ("rejection_reason", case["rejection_reason"]),
        ):
            actual = getattr(rs_order, field_name)
            assert getattr(actual, "value", actual) == expected


def test_decimal_boundary_rejects_float() -> None:
    with pytest.raises(TypeError, match="float is forbidden"):
        rust_core.PyPrecisionRule(0.1)
    rule = rust_core.PyPrecisionRule(Decimal("0.01"))
    assert rule.round_down(Decimal("1.239")) == "1.23"


def test_golden_market_events_parity() -> None:
    golden = load_golden()
    market = golden["market_events"]
    by_canonical = {s["canonical"]: golden_symbol(s) for s in golden["symbols"]}

    for case in market["order_book_snapshots"]:
        symbol = by_canonical[case["symbol"]]
        event_ts = case["timestamp"]
        reference_ns = (
            event_ts["exchange_ts_ns"]
            if event_ts["exchange_ts_ns"] is not None
            else event_ts["receive_ts_ns"]
        )
        py_snapshot = OrderBookSnapshot(
            symbol=symbol,
            timestamp=Timestamp.from_ms(reference_ns // NS_PER_MS),
            bids=tuple(OrderBookLevel(Decimal(p), Decimal(q)) for p, q in case["bids"]),
            asks=tuple(OrderBookLevel(Decimal(p), Decimal(q)) for p, q in case["asks"]),
            sequence=case["sequence"],
            is_snapshot=case["is_snapshot"],
        )
        assert [format(l.price, "f") for l in py_snapshot.bids] == [p for p, _ in case["bids"]]
        assert [format(l.quantity, "f") for l in py_snapshot.asks] == [q for _, q in case["asks"]]
        assert py_snapshot.sequence == case["sequence"]
        assert py_snapshot.is_snapshot == case["is_snapshot"]
        for label, best in (("best_bid", py_snapshot.best_bid), ("best_ask", py_snapshot.best_ask)):
            expected_best = case[label]
            assert (best is not None) == (expected_best is not None)
            if best is not None and expected_best is not None:
                assert format(best.price, "f") == expected_best[0]
                assert format(best.quantity, "f") == expected_best[1]
        stamps = rust_core.PyEventTimestamps(
            rust_core.PyTimestampNs.from_epoch_ns(case["timestamp"]["exchange_ts_ns"])
            if case["timestamp"]["exchange_ts_ns"] is not None
            else None,
            rust_core.PyTimestampNs.from_epoch_ns(case["timestamp"]["receive_ts_ns"]),
            rust_core.PyTimestampNs.from_epoch_ns(case["timestamp"]["processing_ts_ns"]),
            case["timestamp"]["monotonic_ns"],
        )
        rs_snapshot = rust_core.PyOrderBookSnapshot(
            rust_core.PyInstrumentId(
                symbol.exchange,
                symbol.base,
                symbol.quote,
                rust_core.PyMarketType.Spot
                if symbol.market_type == MarketType.SPOT
                else rust_core.PyMarketType.LinearPerpetual,
                symbol.native_symbol,
            ),
            stamps,
            [rust_core.PyOrderBookLevel(p, q) for p, q in case["bids"]],
            [rust_core.PyOrderBookLevel(p, q) for p, q in case["asks"]],
            case["sequence"],
        )
        decoded = rust_core.PyOrderBookSnapshot.from_json(rs_snapshot.to_json())
        assert decoded.sequence == case["sequence"]
        assert decoded.is_snapshot == case["is_snapshot"]

    for case in market["order_book_deltas"]:
        assert case["first_update_id"] > 0
        assert case["last_update_id"] >= case["first_update_id"]
        assert case["prev_update_id"] < case["first_update_id"]
        assert isinstance(case["purge"], bool)
        assert case["timestamp"]["receive_ts_ns"] > 0

    for case in market["trade_ticks"]:
        py_tick = Tick(
            symbol=by_canonical[case["symbol"]],
            timestamp=Timestamp.from_ms(case["timestamp"]["exchange_ts_ns"] // NS_PER_MS),
            price=Decimal(case["price"]),
            quantity=Decimal(case["quantity"]),
            side=TickSide(case["side"]),
            trade_id=case["trade_id"],
        )
        assert format(py_tick.price, "f") == case["price"]
        assert format(py_tick.quantity, "f") == case["quantity"]
        assert py_tick.side.value == case["side"]
        assert py_tick.trade_id == case["trade_id"]

    for case in market["funding_events"]:
        next_funding = case["next_funding_time"]
        py_funding = FundingEvent(
            symbol=by_canonical[case["symbol"]],
            timestamp=Timestamp.from_ms(case["timestamp"]["exchange_ts_ns"] // NS_PER_MS),
            funding_rate=Decimal(case["funding_rate"]),
            is_settled=case["is_settled"],
            next_funding_time=Timestamp.from_ms(next_funding["epoch_ms"])
            if next_funding is not None
            else None,
        )
        assert format(py_funding.funding_rate, "f") == case["funding_rate"]
        assert py_funding.is_settled == case["is_settled"]
        assert py_funding.next_funding_time is not None
        assert py_funding.next_funding_time.epoch_ms * NS_PER_MS == next_funding["epoch_ns"]

    for case in market["candles"]:
        py_candle = Candle(
            symbol=by_canonical[case["symbol"]],
            open_time=Timestamp.from_ms(case["open_time"]["epoch_ms"]),
            close_time=Timestamp.from_ms(case["close_time"]["epoch_ms"]),
            interval=case["interval"],
            open=Decimal(case["open"]),
            high=Decimal(case["high"]),
            low=Decimal(case["low"]),
            close=Decimal(case["close"]),
            volume=Decimal(case["volume"]),
            quote_volume=Decimal(case["quote_volume"])
            if case["quote_volume"] is not None
            else None,
            trade_count=case["trade_count"],
            is_closed=case["is_closed"],
        )
        assert format(py_candle.open, "f") == case["open"]
        assert format(py_candle.high, "f") == case["high"]
        assert format(py_candle.low, "f") == case["low"]
        assert format(py_candle.close, "f") == case["close"]
        assert format(py_candle.volume, "f") == case["volume"]
        assert py_candle.interval == case["interval"]
        assert py_candle.trade_count == case["trade_count"]
        assert py_candle.is_closed == case["is_closed"]
        assert py_candle.open_time.epoch_ms * NS_PER_MS == case["open_time"]["epoch_ns"]
        assert py_candle.close_time.epoch_ms * NS_PER_MS == case["close_time"]["epoch_ns"]

    for case in market["gap_events"]:
        assert case["expected_sequence"] < case["received_sequence"]
        assert case["missing_count"] == case["received_sequence"] - case["expected_sequence"]
        assert case["action"] == "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS"
        assert case["detected_at_ns"] > 0


def _stamps_from_golden(value: dict[str, Any]) -> rust_core.PyEventTimestamps:
    exchange_ns = value["exchange_ts_ns"]
    return rust_core.PyEventTimestamps(
        rust_core.PyTimestampNs.from_epoch_ns(exchange_ns) if exchange_ns is not None else None,
        rust_core.PyTimestampNs.from_epoch_ns(value["receive_ts_ns"]),
        rust_core.PyTimestampNs.from_epoch_ns(value["processing_ts_ns"]),
        value["monotonic_ns"],
    )


def test_golden_market_events_pyo3_parity() -> None:
    """Every PyO3 market event type matches its golden fields and JSON round-trip."""
    golden = load_golden()
    market = golden["market_events"]
    symbols_by_canonical = {s["canonical"]: golden_symbol(s) for s in golden["symbols"]}
    rs_symbols = {
        canonical: rust_core.PyInstrumentId.from_symbol(symbol)
        for canonical, symbol in symbols_by_canonical.items()
    }

    assert len(market["order_book_deltas"]) == 2
    for case in market["order_book_deltas"]:
        delta = rust_core.PyOrderBookDelta(
            rs_symbols[case["symbol"]],
            _stamps_from_golden(case["timestamp"]),
            [rust_core.PyOrderBookLevel(p, q) for p, q in case["bids"]],
            [rust_core.PyOrderBookLevel(p, q) for p, q in case["asks"]],
            case["first_update_id"],
            case["last_update_id"],
            case["prev_update_id"],
            purge=case["purge"],
        )
        assert delta.symbol.canonical == case["symbol"]
        assert [(l.price, l.quantity) for l in delta.bids] == [tuple(x) for x in case["bids"]]
        assert [(l.price, l.quantity) for l in delta.asks] == [tuple(x) for x in case["asks"]]
        assert delta.first_update_id == case["first_update_id"]
        assert delta.last_update_id == case["last_update_id"]
        assert delta.prev_update_id == case["prev_update_id"]
        assert delta.purge == case["purge"]
        decoded_delta = rust_core.PyOrderBookDelta.from_json(delta.to_json())
        assert decoded_delta.last_update_id == case["last_update_id"]
        assert decoded_delta.purge == case["purge"]

    for case in market["trade_ticks"]:
        side = rust_core.PyTickSide.Buy if case["side"] == "BUY" else rust_core.PyTickSide.Sell
        tick = rust_core.PyTradeTick(
            rs_symbols[case["symbol"]],
            _stamps_from_golden(case["timestamp"]),
            case["price"],
            case["quantity"],
            side,
            case["trade_id"],
        )
        py_tick = Tick(
            symbol=symbols_by_canonical[case["symbol"]],
            timestamp=Timestamp.from_ms(case["timestamp"]["exchange_ts_ns"] // NS_PER_MS),
            price=Decimal(case["price"]),
            quantity=Decimal(case["quantity"]),
            side=TickSide(case["side"]),
            trade_id=case["trade_id"],
        )
        assert tick.symbol.canonical == py_tick.symbol.canonical
        assert Decimal(tick.price) == py_tick.price
        assert Decimal(tick.quantity) == py_tick.quantity
        assert tick.side.value == py_tick.side.value
        assert tick.trade_id == py_tick.trade_id
        assert tick.timestamp.exchange_ts_ms() == py_tick.timestamp.epoch_ms
        decoded_tick = rust_core.PyTradeTick.from_json(tick.to_json())
        assert decoded_tick.trade_id == case["trade_id"]
        assert decoded_tick.price == case["price"]

    for case in market["funding_events"]:
        next_ns = case["next_funding_time"]["epoch_ns"] if case["next_funding_time"] else None
        funding = rust_core.PyFundingEvent(
            rs_symbols[case["symbol"]],
            _stamps_from_golden(case["timestamp"]),
            case["funding_rate"],
            is_settled=case["is_settled"],
            next_funding_time=rust_core.PyTimestampNs.from_epoch_ns(next_ns) if next_ns else None,
        )
        assert funding.funding_rate == case["funding_rate"]
        assert funding.is_settled == case["is_settled"]
        assert (funding.next_funding_time.epoch_ns if funding.next_funding_time else None) == next_ns
        decoded_funding = rust_core.PyFundingEvent.from_json(funding.to_json())
        assert decoded_funding.is_settled == case["is_settled"]
        assert decoded_funding.funding_rate == case["funding_rate"]

    for case in market["candles"]:
        candle = rust_core.PyCandle(
            rs_symbols[case["symbol"]],
            rust_core.PyTimestampNs.from_epoch_ns(case["open_time"]["epoch_ns"]),
            rust_core.PyTimestampNs.from_epoch_ns(case["close_time"]["epoch_ns"]),
            case["interval"],
            case["open"],
            case["high"],
            case["low"],
            case["close"],
            case["volume"],
            case["quote_volume"],
            case["trade_count"],
            case["is_closed"],
        )
        assert candle.open_time.epoch_ms() == case["open_time"]["epoch_ms"]
        assert candle.close_time.epoch_ms() == case["close_time"]["epoch_ms"]
        assert candle.interval == case["interval"]
        assert (candle.open, candle.high, candle.low, candle.close) == (
            case["open"], case["high"], case["low"], case["close"]
        )
        assert candle.volume == case["volume"]
        assert candle.quote_volume == case["quote_volume"]
        assert candle.trade_count == case["trade_count"]
        assert candle.is_closed == case["is_closed"]
        decoded_candle = rust_core.PyCandle.from_json(candle.to_json())
        assert decoded_candle.close == case["close"]
        assert decoded_candle.is_closed == case["is_closed"]

    for case in market["gap_events"]:
        gap = rust_core.PyGapEvent(
            rs_symbols[case["symbol"]],
            case["expected_sequence"],
            case["received_sequence"],
            case["missing_count"],
            rust_core.PyTimestampNs.from_epoch_ns(case["detected_at_ns"]),
        )
        assert gap.symbol.canonical == case["symbol"]
        assert gap.expected_sequence == case["expected_sequence"]
        assert gap.received_sequence == case["received_sequence"]
        assert gap.missing_count == case["missing_count"]
        assert gap.detected_at_ns == case["detected_at_ns"]
        assert gap.detected_at.epoch_ns == case["detected_at_ns"]
        assert gap.action.value == case["action"]

    # Defaults must match Python dataclass defaults, not diverge silently.
    first_sym = rs_symbols[market["funding_events"][0]["symbol"]]
    stamps = rust_core.PyEventTimestamps.from_exchange_ms(1_700_000_000_000)
    funding_default = dataclass_fields(FundingEvent)[3].default
    candle_default = dataclass_fields(Candle)[-1].default
    assert funding_default is True and candle_default is True
    assert rust_core.PyFundingEvent(first_sym, stamps, "0.0001").is_settled is funding_default
    assert rust_core.PyCandle(
        first_sym,
        rust_core.PyTimestampNs.from_epoch_ms(1_700_000_000_000),
        rust_core.PyTimestampNs.from_epoch_ms(1_700_000_059_999),
        "1m", "1", "1", "1", "1", "1",
    ).is_closed is candle_default


def test_orderbook_snapshot_delta_gap_and_recovery_parity() -> None:
    symbol = rust_core.PyInstrumentId(
        "binance", "BTC", "USDT", rust_core.PyMarketType.LinearPerpetual, "BTCUSDT"
    )
    stamps = rust_core.PyEventTimestamps.from_exchange_ms(1_700_000_000_000)
    book = rust_core.PyL2OrderBook(symbol)
    assert book.is_usable is False

    def make_snapshot(seq: int) -> rust_core.PyOrderBookSnapshot:
        return rust_core.PyOrderBookSnapshot(
            symbol,
            stamps,
            [
                rust_core.PyOrderBookLevel("60000.00", "1.5"),
                rust_core.PyOrderBookLevel("59999.00", "3.0"),
            ],
            [rust_core.PyOrderBookLevel("60000.10", "2.0")],
            seq,
        )

    def make_delta(u: int, price: str, qty: str) -> rust_core.PyOrderBookDelta:
        return rust_core.PyOrderBookDelta(
            symbol,
            stamps,
            [rust_core.PyOrderBookLevel(price, qty)],
            [],
            u,
            u,
            u - 1,
        )

    snap = make_snapshot(100)
    assert rust_core.PyOrderBookSnapshot.from_json(snap.to_json()).best_bid is not None
    book.apply_snapshot(snap)
    assert book.is_usable is True
    assert book.mid_price() == "60000.05"
    assert book.spread() == "0.10"

    assert book.apply_delta(make_delta(101, "60000.20", "0.5")) == "applied"
    assert book.best_bid == ("60000.20", "0.5")
    assert book.apply_delta(make_delta(101, "99999.00", "1")) == "duplicate_or_stale"

    assert book.apply_delta(make_delta(105, "60000.30", "9.0")) == "gap"
    gap = book.last_gap
    assert gap is not None
    assert (gap.expected_sequence, gap.received_sequence, gap.missing_count) == (102, 105, 3)
    assert gap.action.value == "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS"
    assert book.is_invalidated is True
    assert book.is_usable is False
    assert book.mid_price() is None
    assert book.apply_delta(make_delta(106, "60000.40", "1")) == "requires_snapshot"

    book.apply_snapshot(make_snapshot(105))
    assert book.is_usable is True
    assert book.last_gap is None
    assert book.last_update_id == 105

    validator = rust_core.PySequenceValidator()
    validator.reset_from_snapshot(10)
    assert validator.check_delta(symbol, make_delta(11, "60000", "1")) == "accept"
    assert validator.check_delta(symbol, make_delta(11, "60000", "1")) == "duplicate_or_stale"
    assert validator.check_delta(symbol, make_delta(15, "60000", "1")) == "gap"



def test_python_exception_identity_and_catch_compatibility() -> None:
    for name in (
        "ExchangeError",
        "NetworkError",
        "AuthenticationError",
        "RateLimitError",
        "InsufficientBalanceError",
        "OrderNotFoundError",
        "InvalidSymbolError",
        "InvalidOrderParamsError",
        "ExchangeTimeoutError",
    ):
        assert getattr(rust_core, name) is getattr(py_errors, name)
    assert rust_core.InvalidOrderTransitionError is py_order_module.InvalidOrderTransitionError
    assert issubclass(rust_core.SequenceGapError, py_errors.ExchangeError)
    assert issubclass(rust_core.SnapshotRequiredError, py_errors.ExchangeError)

    with pytest.raises(py_errors.InvalidSymbolError):
        rust_core.PyInstrumentId(
            "bad:venue", "BTC", "USDT", rust_core.PyMarketType.Spot, "BTCUSDT"
        )

    sym = rust_core.PyInstrumentId(
        "binance", "BTC", "USDT", rust_core.PyMarketType.Spot, "BTCUSDT"
    )
    with pytest.raises(py_errors.InvalidOrderParamsError):
        rust_core.PyOrder(
            "c1", sym, rust_core.PyOrderSide.Buy, rust_core.PyOrderType.Limit, "1", None
        )

    order = rust_core.PyOrder(
        "c1", sym, rust_core.PyOrderSide.Buy, rust_core.PyOrderType.Limit, "1", "60000"
    )
    order.transition_to(rust_core.PyOrderStatus.Filled)
    with pytest.raises(py_order_module.InvalidOrderTransitionError):
        order.transition_to(rust_core.PyOrderStatus.Canceled)


def test_symbol_and_order_positional_compatibility() -> None:
    py_symbol = Symbol("BTC", "USD", MarketType.LINEAR_PERPETUAL, "BINANCE", "BTC-USD-PERP")
    rs_symbol = rust_core.PyInstrumentId.from_symbol(py_symbol)
    assert rs_symbol.venue == "BINANCE"
    assert rs_symbol.canonical == py_symbol.canonical
    assert rs_symbol.symbol() == py_symbol
    assert rs_symbol.to_symbol() == py_symbol

    created_ms = 1_700_000_000_000
    py_order = Order(
        "pos-1",
        py_symbol,
        OrderSide.BUY,
        OrderType.LIMIT,
        Decimal(2),
        Decimal(60000),
        TimeInForce.IOC,
        True,
        "ex-1",
        OrderStatus.PARTIALLY_FILLED,
        Decimal("0.5"),
        Decimal(59999),
        Timestamp.from_ms(created_ms),
        Timestamp.from_ms(created_ms + 5000),
        None,
    )
    rs_order = rust_core.PyOrder(
        "pos-1",
        rs_symbol,
        rust_core.PyOrderSide.BUY,
        rust_core.PyOrderType.LIMIT,
        "2",
        "60000",
        rust_core.PyTimeInForce.IOC,
        True,
        "ex-1",
        rust_core.PyOrderStatus.PARTIALLY_FILLED,
        "0.5",
        "59999",
        rust_core.PyTimestampNs.from_epoch_ms(created_ms),
        rust_core.PyTimestampNs.from_epoch_ms(created_ms + 5000),
        None,
    )
    assert rs_order.symbol.canonical == py_order.symbol.canonical
    assert rs_order.time_in_force.value == py_order.time_in_force.value
    assert rs_order.reduce_only == py_order.reduce_only
    assert rs_order.exchange_order_id == py_order.exchange_order_id
    assert rs_order.status.value == py_order.status.value
    assert Decimal(rs_order.filled_quantity) == py_order.filled_quantity
    assert rs_order.created_at.epoch_ms() == py_order.created_at.epoch_ms
    assert rs_order.updated_at.epoch_ms() == py_order.updated_at.epoch_ms


def test_json_and_orderbook_validation_cannot_be_bypassed() -> None:
    sym = rust_core.PyInstrumentId(
        "binance", "BTC", "USDT", rust_core.PyMarketType.LinearPerpetual, "BTCUSDT"
    )
    stamps = rust_core.PyEventTimestamps.from_exchange_ms(1_700_000_000_000)
    book = rust_core.PyL2OrderBook(sym)
    valid_snap = rust_core.PyOrderBookSnapshot(
        sym,
        stamps,
        [rust_core.PyOrderBookLevel("60000", "1"), rust_core.PyOrderBookLevel("59999", "2")],
        [rust_core.PyOrderBookLevel("60001", "1")],
        sequence=100,
    )
    snap_dict = json.loads(valid_snap.to_json())

    def bad_snap(mutate: Any) -> None:
        payload = json.loads(valid_snap.to_json())
        mutate(payload)
        with pytest.raises(ValueError):
            rust_core.PyOrderBookSnapshot.from_json(json.dumps(payload))

    bad_snap(lambda d: d.update(is_snapshot=False))
    bad_snap(lambda d: d["bids"][0].update(price="-5"))
    bad_snap(lambda d: d["bids"][0].update(price="0"))
    bad_snap(lambda d: d["bids"].reverse())
    bad_snap(lambda d: d["bids"][0].update(quantity="0"))
    bad_snap(lambda d: d["timestamp"].update(receive_ts_ns=0))
    assert snap_dict["sequence"] == 100

    # apply_snapshot also validates (and a snapshot without sequence cannot be usable).
    no_seq_book = rust_core.PyL2OrderBook(sym)
    no_seq_book.apply_snapshot(
        rust_core.PyOrderBookSnapshot(sym, stamps, valid_snap.bids, valid_snap.asks, None)
    )
    assert no_seq_book.is_usable is False
    assert no_seq_book.mid_price() is None

    valid_delta = rust_core.PyOrderBookDelta(
        sym, stamps, [rust_core.PyOrderBookLevel("60000", "1.5")], [], 101, 101, 100
    )
    delta_dict = json.loads(valid_delta.to_json())

    def bad_delta(mutate: Any) -> None:
        payload = json.loads(valid_delta.to_json())
        mutate(payload)
        with pytest.raises(ValueError):
            rust_core.PyOrderBookDelta.from_json(json.dumps(payload))

    bad_delta(lambda d: d["bids"][0].update(quantity="-1"))
    bad_delta(lambda d: d["bids"][0].update(price="0"))
    bad_delta(lambda d: d.update(first_update_id=0))
    bad_delta(lambda d: d.update(last_update_id=99))
    assert delta_dict["first_update_id"] == 101

    book.apply_snapshot(valid_snap)
    assert book.apply_delta(valid_delta) == "applied"
    assert book.best_bid == ("60000", "1.5")

    # pu mismatch with contiguous U must emit coherent chain-id fields.
    pu_gap = rust_core.PyOrderBookDelta(
        sym, stamps, [], [], 102, 102, 100
    )
    assert book.apply_delta(pu_gap) == "gap"
    gap = book.last_gap
    assert gap is not None
    assert (gap.expected_sequence, gap.received_sequence, gap.missing_count) == (101, 100, 1)
