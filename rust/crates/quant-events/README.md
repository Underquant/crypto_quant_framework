# quant-events

Versioned `EventEnvelope` (`schema_version` + stream sequence) and tagged
`MarketEvent`: `OrderBookSnapshot`, `OrderBookDelta` (Binance `U`/`u`/`pu`),
`TradeTick`, `FundingEvent`, `Candle`, `ConnectionStateEvent`, and `GapEvent`.

Constructors validate timestamp bases, sequence ranges, and best-first sorted
snapshot levels. All events are serde-serializable for IPC and fixture replay.
