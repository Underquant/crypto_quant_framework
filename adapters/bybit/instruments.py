"""Bybit ``/v5/market/instruments-info`` -> ``core.contract.ContractSpec``.

Shared by both ``trading.py`` (the formal ``get_trading_rules`` contract
method) and ``market_data.py`` (a convenience accessor), so the parsing
logic for Bybit's instrument filters lives in exactly one place.
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any

from adapters.bybit.rest_client import BybitRestClient
from adapters.bybit.symbols import CATEGORY_LINEAR, CATEGORY_SPOT, category_for
from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import Symbol
from exchange_interface.errors import InvalidSymbolError

# RISK FLAG FOR HUMAN REVIEW: Bybit's instruments-info response does not
# carry maintenance-margin-rate or liquidation-fee-rate (those live on the
# separate /v5/market/risk-limit endpoint, tiered by position notional,
# not modeled here). The values below are placeholders consistent with
# Bybit's typical lowest-tier USDT perpetual risk limit as of this
# writing, NOT a live read of the account's actual tier. Do not use these
# two fields for real liquidation-distance math without wiring up
# risk-limit lookups first.
_PLACEHOLDER_MAINTENANCE_MARGIN_RATE = Decimal("0.005")
_PLACEHOLDER_LIQUIDATION_FEE_RATE = Decimal("0.0006")


async def fetch_contract_spec(rest: BybitRestClient, symbol: Symbol) -> ContractSpec:
    category = category_for(symbol.market_type)
    result = await rest.get_instruments_info(category, symbol.native_symbol)
    items: list[dict[str, Any]] = result.get("list", [])
    if not items:
        raise InvalidSymbolError(f"Bybit returned no instrument info for {symbol.canonical}")
    return _build_contract_spec(items[0], symbol, category)


def _build_contract_spec(raw: dict[str, Any], symbol: Symbol, category: str) -> ContractSpec:
    price_filter = raw.get("priceFilter", {})
    lot_filter = raw.get("lotSizeFilter", {})

    tick_size = Decimal(str(price_filter.get("tickSize", "0.01")))

    if category == CATEGORY_SPOT:
        qty_step = Decimal(str(lot_filter.get("basePrecision", "0.000001")))
        min_qty = lot_filter.get("minOrderQty")
        min_notional = lot_filter.get("minOrderAmt")
    else:
        qty_step = Decimal(str(lot_filter.get("qtyStep", "0.001")))
        min_qty = lot_filter.get("minOrderQty")
        min_notional = lot_filter.get("minNotionalValue")

    precision = PrecisionSpec(
        price=PrecisionRule(step=tick_size),
        quantity=PrecisionRule(
            step=qty_step,
            min_value=Decimal(str(min_qty)) if min_qty not in (None, "") else None,
        ),
        min_notional=Decimal(str(min_notional)) if min_notional not in (None, "") else None,
    )

    is_active = raw.get("status", "Trading") == "Trading"

    perpetual = None
    if category == CATEGORY_LINEAR:
        leverage_filter = raw.get("leverageFilter", {})
        perpetual = PerpetualDetails(
            contract_multiplier=Decimal("1"),  # Bybit linear USDT perpetual: 1 contract == 1 unit of base asset
            default_margin_mode=MarginMode.CROSS,
            max_leverage=Decimal(str(leverage_filter.get("maxLeverage", "1"))),
            funding=FundingSchedule(interval_hours=8),
            maintenance_margin_rate=_PLACEHOLDER_MAINTENANCE_MARGIN_RATE,
            liquidation_fee_rate=_PLACEHOLDER_LIQUIDATION_FEE_RATE,
        )

    return ContractSpec(symbol=symbol, precision=precision, is_active=is_active, perpetual=perpetual)
