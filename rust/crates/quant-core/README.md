# quant-core

Exact decimal market values (`Price`, `Quantity`, `Money`), `InstrumentId` /
`VenueId` / `MarketType`, `ContractSpec` with spot/perpetual invariants and
`RiskParamSource`, `PrecisionRule`/`PrecisionSpec` matching Python rounding
semantics, `TimestampNs` + four-basis `EventTimestamps`, `Order` state machine,
and the unified `QuantError` hierarchy.

Golden parity fixtures: `../../../fixtures/p1_core_golden.json`.
