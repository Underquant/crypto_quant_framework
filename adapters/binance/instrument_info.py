"""Parse Binance ``exchangeInfo`` symbol entries into core.contract.ContractSpec.

Shared by both the spot and futures market-data/trading adapters since the
``filters`` array shape is nearly identical between the two venues (minor
field-name differences called out below).
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any

from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import Symbol


def _filter_by_type(filters: list[dict[str, Any]], filter_type: str) -> dict[str, Any] | None:
    for f in filters:
        if f.get("filterType") == filter_type:
            return f
    return None


def parse_precision(filters: list[dict[str, Any]], *, is_futures: bool) -> PrecisionSpec:
    """Build a PrecisionSpec from a Binance symbol's ``filters`` array.

    Spot uses ``PRICE_FILTER.tickSize``, ``LOT_SIZE.stepSize/minQty``, and
    ``MIN_NOTIONAL.minNotional`` (or ``NOTIONAL.minNotional`` on newer spot
    symbols). Futures uses the same ``PRICE_FILTER``/``LOT_SIZE`` filters
    but its minimum-notional filter is named ``MIN_NOTIONAL`` with a
    ``notional`` field (not ``minNotional``).
    """
    price_filter = _filter_by_type(filters, "PRICE_FILTER")
    lot_filter = _filter_by_type(filters, "LOT_SIZE")

    price_step = Decimal(str(price_filter["tickSize"])) if price_filter else Decimal("0.01")
    qty_step = Decimal(str(lot_filter["stepSize"])) if lot_filter else Decimal("0.0001")
    qty_min = Decimal(str(lot_filter["minQty"])) if lot_filter and "minQty" in lot_filter else None
    qty_max = Decimal(str(lot_filter["maxQty"])) if lot_filter and "maxQty" in lot_filter else None

    min_notional: Decimal | None = None
    notional_filter = _filter_by_type(filters, "MIN_NOTIONAL") or _filter_by_type(filters, "NOTIONAL")
    if notional_filter is not None:
        if "notional" in notional_filter:
            min_notional = Decimal(str(notional_filter["notional"]))
        elif "minNotional" in notional_filter:
            min_notional = Decimal(str(notional_filter["minNotional"]))

    return PrecisionSpec(
        price=PrecisionRule(step=price_step),
        quantity=PrecisionRule(step=qty_step, min_value=qty_min, max_value=qty_max),
        min_notional=min_notional,
    )


def build_spot_contract_spec(symbol: Symbol, entry: dict[str, Any]) -> ContractSpec:
    precision = parse_precision(entry.get("filters", []), is_futures=False)
    is_active = entry.get("status") == "TRADING"
    return ContractSpec(symbol=symbol, precision=precision, is_active=is_active, perpetual=None)


def build_futures_contract_spec(symbol: Symbol, entry: dict[str, Any]) -> ContractSpec:
    """Build a ContractSpec for a USDT-M perpetual symbol.

    Binance's futures ``exchangeInfo`` does not expose maintenance margin
    rate or liquidation fee rate per symbol (those come from the separate,
    tiered ``leverageBracket`` endpoint) -- this adapter uses conservative
    placeholder defaults and documents the gap in
    ``adapters/binance/README.md`` ("known limitations"). Callers that need
    accurate liquidation math should fetch
    ``GET /fapi/v1/leverageBracket`` themselves rather than relying on
    these placeholders.
    """
    precision = parse_precision(entry.get("filters", []), is_futures=True)
    is_active = entry.get("status") == "TRADING"
    max_leverage = Decimal("125")  # Binance's commonly advertised ceiling; actual cap is tier-dependent.
    perpetual = PerpetualDetails(
        contract_multiplier=Decimal("1"),
        default_margin_mode=MarginMode.CROSS,
        max_leverage=max_leverage,
        funding=FundingSchedule(interval_hours=8),
        maintenance_margin_rate=Decimal("0.004"),  # placeholder -- see docstring above
        liquidation_fee_rate=Decimal("0.0075"),  # placeholder -- see docstring above
    )
    return ContractSpec(symbol=symbol, precision=precision, is_active=is_active, perpetual=perpetual)
