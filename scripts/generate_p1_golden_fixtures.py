#!/usr/bin/env python3
"""Generate P1 cross-language golden fixtures from the Python `core/` models.

The output is consumed by both:
- Rust `quant-core/tests/golden_parity.rs`
- Python `tests/test_rust_core_parity.py`

Run with: uv run python scripts/generate_p1_golden_fixtures.py
"""
from __future__ import annotations

import json
from decimal import Decimal
from pathlib import Path
from typing import Any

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

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "fixtures" / "p1_core_golden.json"
NS_PER_MS = 1_000_000


def dec_str(value: Decimal) -> str:
    """Plain fixed-point string, never scientific notation."""
    return format(value, "f")


def ts_dict(ts: Timestamp) -> dict[str, Any]:
    """Serialize a legacy Python ms timestamp with its exact ns widening."""
    return {"epoch_ms": ts.epoch_ms, "epoch_ns": ts.epoch_ms * NS_PER_MS}


def rule_dict(rule: PrecisionRule) -> dict[str, Any]:
    """Serialize a precision rule field by field."""
    return {
        "step": dec_str(rule.step),
        "min_value": dec_str(rule.min_value) if rule.min_value is not None else None,
        "max_value": dec_str(rule.max_value) if rule.max_value is not None else None,
    }


def symbol_dict(symbol: Symbol) -> dict[str, Any]:
    """Serialize a Symbol field by field."""
    return {
        "venue": symbol.exchange,
        "base": symbol.base,
        "quote": symbol.quote,
        "market_type": symbol.market_type.value,
        "native_symbol": symbol.native_symbol,
        "canonical": symbol.canonical,
    }


def event_ts_dict(
    exchange_ns: int | None,
    receive_ns: int,
    processing_ns: int,
    monotonic_ns: int,
) -> dict[str, Any]:
    """Serialize the four distinct event time bases in nanoseconds."""
    return {
        "exchange_ts_ns": exchange_ns,
        "receive_ts_ns": receive_ns,
        "processing_ts_ns": processing_ns,
        "monotonic_ns": monotonic_ns,
    }


def level_pair(level: OrderBookLevel) -> list[str]:
    """Serialize one order book level as [price, quantity]."""
    return [dec_str(level.price), dec_str(level.quantity)]


def main() -> None:
    symbols = [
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

    precision_cases: list[dict[str, Any]] = []
    steps = [Decimal("0.01"), Decimal("0.1"), Decimal(1), Decimal("0.0001"), Decimal("0.5")]
    values = [
        Decimal(0),
        Decimal("0.005"),
        Decimal("1.235"),
        Decimal("1.239"),
        Decimal("12.50004"),
        Decimal("999.99"),
        Decimal("-1.235"),
        Decimal("-1.231"),
    ]
    for step in steps:
        rule = PrecisionRule(step=step)
        for value in values:
            precision_cases.append(
                {
                    "step": dec_str(step),
                    "value": dec_str(value),
                    "round_down": dec_str(rule.round_down(value)),
                    "round_up": dec_str(rule.round_up(value)),
                    "round_half_up": dec_str(rule.round_half_up(value)),
                    "is_valid": rule.is_valid(value),
                }
            )

    bounded = PrecisionRule(step=Decimal("0.001"), min_value=Decimal(1), max_value=Decimal(10))
    for value in [Decimal("0.5"), Decimal(5), Decimal("10.5")]:
        precision_cases.append(
            {
                "step": dec_str(bounded.step),
                "min_value": dec_str(bounded.min_value) if bounded.min_value is not None else None,
                "max_value": dec_str(bounded.max_value) if bounded.max_value is not None else None,
                "value": dec_str(value),
                "round_down": dec_str(bounded.round_down(value)),
                "round_up": dec_str(bounded.round_up(value)),
                "round_half_up": dec_str(bounded.round_half_up(value)),
                "is_valid": bounded.is_valid(value),
            }
        )

    timestamps: list[dict[str, Any]] = []
    for epoch_ms in [1_700_000_000_000, 1_700_000_000_001, 1_600_000_000_123]:
        ts = Timestamp.from_ms(epoch_ms)
        timestamps.append(
            {
                "epoch_ms": epoch_ms,
                "epoch_ns": epoch_ms * NS_PER_MS,
                "rfc3339": ts.to_datetime().strftime("%Y-%m-%dT%H:%M:%S.%f") + "Z",
            }
        )

    perp_details = PerpetualDetails(
        contract_multiplier=Decimal(1),
        default_margin_mode=MarginMode.CROSS,
        max_leverage=Decimal(10),
        funding=FundingSchedule(interval_hours=8),
        maintenance_margin_rate=Decimal("0.01"),
        liquidation_fee_rate=Decimal("0.001"),
    )
    precision_spec = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.001")),
    )
    ContractSpec(symbol=symbols[0], precision=precision_spec, is_active=True, perpetual=perp_details)
    ContractSpec(symbol=symbols[1], precision=precision_spec, is_active=True, perpetual=None)

    order_cases: list[dict[str, Any]] = [
        {
            "client_order_id": "c1",
            "symbol": symbols[1].canonical,
            "side": "BUY",
            "order_type": "LIMIT",
            "quantity": "1",
            "price": "60000",
            "transitions": ["PARTIALLY_FILLED", "FILLED"],
            "expected_error": None,
        },
        {
            "client_order_id": "c2",
            "symbol": symbols[1].canonical,
            "side": "BUY",
            "order_type": "LIMIT",
            "quantity": "1",
            "price": "60000",
            "transitions": ["FILLED", "CANCELED"],
            "expected_error": "InvalidOrderTransitionError",
        },
        {
            "client_order_id": "c3",
            "symbol": symbols[1].canonical,
            "side": "SELL",
            "order_type": "MARKET",
            "quantity": "1",
            "price": None,
            "transitions": ["REJECTED", "NEW"],
            "expected_error": "InvalidOrderTransitionError",
        },
    ]
    for case in order_cases:
        order = Order(
            client_order_id=case["client_order_id"],
            symbol=symbols[1],
            side=OrderSide(case["side"]),
            order_type=OrderType(case["order_type"]),
            quantity=Decimal(case["quantity"]),
            price=Decimal(case["price"]) if case.get("price") else None,
        )
        error: str | None = None
        for status in case["transitions"]:
            try:
                order.transition_to(OrderStatus(status))
            except InvalidOrderTransitionError:
                error = "InvalidOrderTransitionError"
                break
        case["expected_error"] = error
        case["final_status"] = order.status.value
        case["is_terminal"] = order.is_terminal
        case["remaining_quantity"] = dec_str(order.remaining_quantity)

    # --- Appended P1 golden groups (existing five groups remain compatible) ---

    precision_specs: list[dict[str, Any]] = [
        {
            "price": rule_dict(PrecisionRule(step=Decimal("0.01"))),
            "quantity": rule_dict(
                PrecisionRule(step=Decimal("0.001"), min_value=Decimal("0.001"), max_value=Decimal(100))
            ),
            "min_notional": "10",
            "validate_notional": [
                {"price": "60000.00", "quantity": "0.001", "expected": True},
                {"price": "60000.00", "quantity": "0.0001", "expected": False},
            ],
        },
        {
            "price": rule_dict(PrecisionRule(step=Decimal("0.1"))),
            "quantity": rule_dict(PrecisionRule(step=Decimal(1))),
            "min_notional": None,
            "validate_notional": [
                {"price": "0.1", "quantity": "1", "expected": True},
            ],
        },
    ]
    for spec_case in precision_specs:
        spec = PrecisionSpec(
            price=PrecisionRule(
                step=Decimal(spec_case["price"]["step"]),
                min_value=Decimal(spec_case["price"]["min_value"])
                if spec_case["price"]["min_value"] is not None
                else None,
                max_value=Decimal(spec_case["price"]["max_value"])
                if spec_case["price"]["max_value"] is not None
                else None,
            ),
            quantity=PrecisionRule(
                step=Decimal(spec_case["quantity"]["step"]),
                min_value=Decimal(spec_case["quantity"]["min_value"])
                if spec_case["quantity"]["min_value"] is not None
                else None,
                max_value=Decimal(spec_case["quantity"]["max_value"])
                if spec_case["quantity"]["max_value"] is not None
                else None,
            ),
            min_notional=Decimal(spec_case["min_notional"])
            if spec_case["min_notional"] is not None
            else None,
        )
        for check in spec_case["validate_notional"]:
            check["expected"] = spec.validate_notional(Decimal(check["price"]), Decimal(check["quantity"]))

    contract_specs: list[dict[str, Any]] = [
        {
            "symbol": symbol_dict(symbols[1]),
            "precision": {
                "price": rule_dict(PrecisionRule(step=Decimal("0.01"))),
                "quantity": rule_dict(
                    PrecisionRule(step=Decimal("0.001"), min_value=Decimal("0.001"), max_value=Decimal(100))
                ),
                "min_notional": "10",
            },
            "is_active": False,
            "perpetual": None,
            "is_perpetual": False,
        },
        {
            "symbol": symbol_dict(symbols[0]),
            "precision": {
                "price": rule_dict(PrecisionRule(step=Decimal("0.01"))),
                "quantity": rule_dict(PrecisionRule(step=Decimal("0.001"))),
                "min_notional": None,
            },
            "is_active": True,
            "perpetual": {
                "contract_multiplier": "1",
                "default_margin_mode": "CROSS",
                "max_leverage": "10",
                "funding": {"interval_hours": 8, "funding_rate_cap": "0.0005"},
                "maintenance_margin_rate": "0.01",
                "liquidation_fee_rate": "0.001",
                "maintenance_margin_source": "PLACEHOLDER",
            },
            "is_perpetual": True,
        },
        {
            "symbol": symbol_dict(symbols[0]),
            "precision": {
                "price": rule_dict(PrecisionRule(step=Decimal("0.1"))),
                "quantity": rule_dict(PrecisionRule(step=Decimal(1))),
                "min_notional": "100",
            },
            "is_active": False,
            "perpetual": {
                "contract_multiplier": "0.001",
                "default_margin_mode": "ISOLATED",
                "max_leverage": "20",
                "funding": {"interval_hours": 4, "funding_rate_cap": None},
                "maintenance_margin_rate": "0.005",
                "liquidation_fee_rate": "0.0005",
                "maintenance_margin_source": "PLACEHOLDER",
            },
            "is_perpetual": True,
        },
    ]
    for spec_case in contract_specs:
        sym_data = spec_case["symbol"]
        sym = Symbol(
            exchange=sym_data["venue"],
            base=sym_data["base"],
            quote=sym_data["quote"],
            market_type=MarketType(sym_data["market_type"]),
            native_symbol=sym_data["native_symbol"],
        )
        prec_data = spec_case["precision"]
        prec = PrecisionSpec(
            price=PrecisionRule(
                step=Decimal(prec_data["price"]["step"]),
                min_value=Decimal(prec_data["price"]["min_value"])
                if prec_data["price"]["min_value"] is not None
                else None,
                max_value=Decimal(prec_data["price"]["max_value"])
                if prec_data["price"]["max_value"] is not None
                else None,
            ),
            quantity=PrecisionRule(
                step=Decimal(prec_data["quantity"]["step"]),
                min_value=Decimal(prec_data["quantity"]["min_value"])
                if prec_data["quantity"]["min_value"] is not None
                else None,
                max_value=Decimal(prec_data["quantity"]["max_value"])
                if prec_data["quantity"]["max_value"] is not None
                else None,
            ),
            min_notional=Decimal(prec_data["min_notional"])
            if prec_data["min_notional"] is not None
            else None,
        )
        perp_data = spec_case["perpetual"]
        perp: PerpetualDetails | None = None
        if perp_data is not None:
            funding_data = perp_data["funding"]
            perp = PerpetualDetails(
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
        spec_contract = ContractSpec(
            symbol=sym,
            precision=prec,
            is_active=spec_case["is_active"],
            perpetual=perp,
        )
        assert spec_contract.symbol.canonical == sym_data["canonical"]
        assert (spec_contract.perpetual is not None) == spec_case["is_perpetual"]

    created_ms = 1_700_000_000_000
    order_fields: list[dict[str, Any]] = [
        {
            "client_order_id": "f1",
            "symbol": symbols[1].canonical,
            "side": "BUY",
            "order_type": "LIMIT",
            "quantity": "2.5",
            "price": "60000.10",
            "time_in_force": "GTC",
            "reduce_only": False,
            "exchange_order_id": "EX-1001",
            "initial_status": "NEW",
            "filled_quantity": "0",
            "average_fill_price": None,
            "created_at_ms": created_ms,
            "updated_at_ms": created_ms,
            "rejection_reason": None,
            "transitions": [],
            "transitions_at_ms": [],
        },
        {
            "client_order_id": "f2",
            "symbol": symbols[0].canonical,
            "side": "SELL",
            "order_type": "LIMIT",
            "quantity": "3.0",
            "price": "60100.00",
            "time_in_force": "IOC",
            "reduce_only": True,
            "exchange_order_id": "EX-1002",
            "initial_status": "PARTIALLY_FILLED",
            "filled_quantity": "1.5",
            "average_fill_price": "60099.50",
            "created_at_ms": created_ms,
            "updated_at_ms": created_ms + 1,
            "rejection_reason": None,
            "transitions": [],
            "transitions_at_ms": [],
        },
        {
            "client_order_id": "f3",
            "symbol": symbols[1].canonical,
            "side": "BUY",
            "order_type": "MARKET",
            "quantity": "4",
            "price": None,
            "time_in_force": "FOK",
            "reduce_only": False,
            "exchange_order_id": None,
            "initial_status": "REJECTED",
            "filled_quantity": "0",
            "average_fill_price": None,
            "created_at_ms": created_ms,
            "updated_at_ms": created_ms + 2,
            "rejection_reason": "INSUFFICIENT_MARGIN",
            "transitions": [],
            "transitions_at_ms": [],
        },
        {
            "client_order_id": "f4",
            "symbol": symbols[1].canonical,
            "side": "BUY",
            "order_type": "LIMIT",
            "quantity": "4",
            "price": "59999.50",
            "time_in_force": "GTC",
            "reduce_only": False,
            "exchange_order_id": "EX-1004",
            "initial_status": "NEW",
            "filled_quantity": "4",
            "average_fill_price": "59999.50",
            "created_at_ms": created_ms,
            "updated_at_ms": created_ms,
            "rejection_reason": None,
            "transitions": ["PARTIALLY_FILLED", "FILLED"],
            "transitions_at_ms": [created_ms + 3, created_ms + 4],
        },
    ]
    for case in order_fields:
        full_order = Order(
            client_order_id=case["client_order_id"],
            symbol=next(s for s in symbols if s.canonical == case["symbol"]),
            side=OrderSide(case["side"]),
            order_type=OrderType(case["order_type"]),
            quantity=Decimal(case["quantity"]),
            price=Decimal(case["price"]) if case["price"] is not None else None,
            time_in_force=TimeInForce(case["time_in_force"]),
            reduce_only=case["reduce_only"],
            exchange_order_id=case["exchange_order_id"],
            status=OrderStatus(case["initial_status"]),
            filled_quantity=Decimal(case["filled_quantity"]),
            average_fill_price=Decimal(case["average_fill_price"])
            if case["average_fill_price"] is not None
            else None,
            created_at=Timestamp.from_ms(case["created_at_ms"]),
            updated_at=Timestamp.from_ms(case["updated_at_ms"]),
            rejection_reason=case["rejection_reason"],
        )
        for status, at_ms in zip(case["transitions"], case["transitions_at_ms"], strict=True):
            full_order.transition_to(OrderStatus(status), at=Timestamp.from_ms(at_ms))
        case["final_status"] = full_order.status.value
        case["is_terminal"] = full_order.is_terminal
        case["remaining_quantity"] = dec_str(full_order.remaining_quantity)
        case["created_at_ns"] = case["created_at_ms"] * NS_PER_MS
        case["updated_at_ns"] = full_order.updated_at.epoch_ms * NS_PER_MS
        case["updated_at_ms"] = full_order.updated_at.epoch_ms

    event_ts_a = event_ts_dict(
        1_700_000_000_000_000_000,
        1_700_000_000_010_000_000,
        1_700_000_000_010_123_456,
        42_000_000,
    )
    event_ts_b = event_ts_dict(
        None,
        1_700_000_000_020_000_000,
        1_700_000_000_020_000_500,
        84_000_000,
    )
    event_timestamps = [
        {
            "name": "exchange_and_local_sub_ms",
            **event_ts_a,
            "is_valid": True,
        },
        {
            "name": "without_exchange_ts",
            **event_ts_b,
            "is_valid": True,
        },
        {
            "name": "non_positive_receive_rejected",
            **event_ts_dict(1_700_000_000_000_000_000, 0, 1_700_000_000_000_000_000, 1),
            "is_valid": False,
        },
    ]

    snapshot = OrderBookSnapshot(
        symbol=symbols[0],
        timestamp=Timestamp.from_ms(1_700_000_000_000),
        bids=(
            OrderBookLevel(Decimal("60000.00"), Decimal("1.5")),
            OrderBookLevel(Decimal("59999.00"), Decimal("3.0")),
        ),
        asks=(
            OrderBookLevel(Decimal("60000.10"), Decimal("2.0")),
            OrderBookLevel(Decimal("60001.00"), Decimal("2.5")),
        ),
        sequence=42,
        is_snapshot=True,
    )
    snapshot_no_seq = OrderBookSnapshot(
        symbol=symbols[1],
        timestamp=Timestamp.from_ms(1_700_000_000_001),
        bids=(OrderBookLevel(Decimal("2000.50"), Decimal(7)),),
        asks=(),
        sequence=None,
        is_snapshot=True,
    )
    tick = Tick(
        symbol=symbols[0],
        timestamp=Timestamp.from_ms(1_700_000_000_002),
        price=Decimal("60000.10"),
        quantity=Decimal("0.25"),
        side=TickSide.BUY,
        trade_id="t-1001",
    )
    funding = FundingEvent(
        symbol=symbols[0],
        timestamp=Timestamp.from_ms(1_700_000_000_003),
        funding_rate=Decimal("0.0001"),
        is_settled=True,
        next_funding_time=Timestamp.from_ms(1_700_000_008_000),
    )
    candle = Candle(
        symbol=symbols[0],
        open_time=Timestamp.from_ms(1_700_000_000_000),
        close_time=Timestamp.from_ms(1_700_000_059_999),
        interval="1m",
        open=Decimal("60000.00"),
        high=Decimal("60100.50"),
        low=Decimal("59950.00"),
        close=Decimal("60010.25"),
        volume=Decimal("12.5"),
        quote_volume=Decimal("750062.50"),
        trade_count=321,
        is_closed=True,
    )

    market_events: dict[str, list[dict[str, Any]]] = {
        "order_book_snapshots": [
            {
                "symbol": snapshot.symbol.canonical,
                "timestamp": event_ts_a,
                "bids": [level_pair(level) for level in snapshot.bids],
                "asks": [level_pair(level) for level in snapshot.asks],
                "sequence": snapshot.sequence,
                "is_snapshot": snapshot.is_snapshot,
                "best_bid": level_pair(snapshot.best_bid) if snapshot.best_bid else None,
                "best_ask": level_pair(snapshot.best_ask) if snapshot.best_ask else None,
            },
            {
                "symbol": snapshot_no_seq.symbol.canonical,
                "timestamp": event_ts_b,
                "bids": [level_pair(level) for level in snapshot_no_seq.bids],
                "asks": [level_pair(level) for level in snapshot_no_seq.asks],
                "sequence": snapshot_no_seq.sequence,
                "is_snapshot": snapshot_no_seq.is_snapshot,
                "best_bid": level_pair(snapshot_no_seq.best_bid)
                if snapshot_no_seq.best_bid
                else None,
                "best_ask": level_pair(snapshot_no_seq.best_ask)
                if snapshot_no_seq.best_ask
                else None,
            },
        ],
        "order_book_deltas": [
            {
                "symbol": symbols[0].canonical,
                "timestamp": event_ts_dict(
                    1_700_000_000_001_000_000,
                    1_700_000_000_011_000_000,
                    1_700_000_000_011_000_250,
                    43_000_000,
                ),
                "bids": [["60000.20", "0.5"]],
                "asks": [["60000.30", "1.0"]],
                "first_update_id": 101,
                "last_update_id": 101,
                "prev_update_id": 99,
                "purge": False,
            },
            {
                "symbol": symbols[0].canonical,
                "timestamp": event_ts_b,
                "bids": [],
                "asks": [],
                "first_update_id": 102,
                "last_update_id": 104,
                "prev_update_id": 101,
                "purge": True,
            },
        ],
        "trade_ticks": [
            {
                "symbol": tick.symbol.canonical,
                "timestamp": event_ts_a,
                "price": dec_str(tick.price),
                "quantity": dec_str(tick.quantity),
                "side": tick.side.value,
                "trade_id": tick.trade_id,
            }
        ],
        "funding_events": [
            {
                "symbol": funding.symbol.canonical,
                "timestamp": event_ts_a,
                "funding_rate": dec_str(funding.funding_rate),
                "is_settled": funding.is_settled,
                "next_funding_time": ts_dict(funding.next_funding_time)
                if funding.next_funding_time is not None
                else None,
            }
        ],
        "candles": [
            {
                "symbol": candle.symbol.canonical,
                "open_time": ts_dict(candle.open_time),
                "close_time": ts_dict(candle.close_time),
                "interval": candle.interval,
                "open": dec_str(candle.open),
                "high": dec_str(candle.high),
                "low": dec_str(candle.low),
                "close": dec_str(candle.close),
                "volume": dec_str(candle.volume),
                "quote_volume": dec_str(candle.quote_volume)
                if candle.quote_volume is not None
                else None,
                "trade_count": candle.trade_count,
                "is_closed": candle.is_closed,
            }
        ],
        "gap_events": [
            {
                "symbol": symbols[0].canonical,
                "expected_sequence": 102,
                "received_sequence": 105,
                "missing_count": 3,
                "detected_at_ns": 1_700_000_000_010_500_000,
                "action": "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS",
            }
        ],
    }

    payload: dict[str, Any] = {
        "schema_version": 1,
        "symbols": [symbol_dict(s) for s in symbols],
        "precision": precision_cases,
        "timestamps": timestamps,
        "contracts": {
            "spot_with_perpetual_raises": True,
            "perp_without_perpetual_raises": True,
        },
        "orders": order_cases,
        "precision_specs": precision_specs,
        "contract_specs": contract_specs,
        "order_fields": order_fields,
        "event_timestamps": event_timestamps,
        "market_events": market_events,
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    print(
        f"wrote {OUT} ({len(precision_cases)} precision cases, "
        f"{len(order_cases)} order cases, "
        f"{len(order_fields)} full-order cases)"
    )


if __name__ == "__main__":
    main()
