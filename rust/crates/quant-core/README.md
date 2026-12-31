# quant-core

Exact decimal market values (`Price`, `Quantity`, `Money`), `InstrumentId` /
`VenueId` / `MarketType`, `ContractSpec` with spot/perpetual invariants and
`RiskParamSource`, `PrecisionRule`/`PrecisionSpec` matching Python rounding
semantics, `TimestampNs` + four-basis `EventTimestamps`, `Order` state machine,
and the unified `QuantError` hierarchy.

Identity rules: `VenueId::new` and `InstrumentId::from_str` require strict
lowercase venue ids; `VenueId::from_boundary` also accepts uppercase ASCII at the
Python `Symbol` boundary while rejecting empty values, `:`/`/` and control chars.
`InstrumentId::from_str` synthesizes `native_symbol = base + quote` because the
canonical string does not encode exchange-native spellings; use `InstrumentId::new`
or serde when `native_symbol` must differ.

Golden parity fixtures: `../../../fixtures/p1_core_golden.json`.
