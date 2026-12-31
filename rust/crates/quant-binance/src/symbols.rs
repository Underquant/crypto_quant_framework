//! `GET /fapi/v1/exchangeInfo` parsing into canonical instrument identities.
//!
//! Only contracts with `contractType == "PERPETUAL"` and `status == "TRADING"`
//! are indexed by default. The venue id is the lowercase `"binance"` required
//! by [`quant_core::VenueId::new`]; base/quote assets come from `exchangeInfo`
//! and the exchange-native symbol (`BTCUSDT`) is preserved in
//! `InstrumentId::native_symbol`.

use std::collections::BTreeMap;

use quant_core::{decimal_from_str, InstrumentId, MarketType, VenueId};
use quant_gateway::{GatewayError, Result};
use rust_decimal::Decimal;
use serde_json::Value;

/// Canonical venue identifier for every instrument in this crate.
pub const BINANCE_VENUE: &str = "binance";

/// Trading filters extracted from `exchangeInfo.symbols[].filters`.
///
/// Values are exact decimals; a missing filter is `None` rather than a
/// fabricated default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolFilters {
    /// `PRICE_FILTER.tickSize`.
    pub tick_size: Option<Decimal>,
    /// `LOT_SIZE.stepSize`.
    pub step_size: Option<Decimal>,
    /// `MIN_NOTIONAL.notional`.
    pub min_notional: Option<Decimal>,
}

/// Index of tradable USD-M perpetual contracts keyed by exchange-native symbol.
#[derive(Clone, Debug, Default)]
pub struct SymbolIndex {
    instruments: BTreeMap<String, InstrumentId>,
    filters: BTreeMap<String, SymbolFilters>,
}

impl SymbolIndex {
    /// Parse an `exchangeInfo` JSON document.
    ///
    /// Keeps only `contractType == "PERPETUAL"` and `status == "TRADING"`
    /// symbols. Malformed entries that claim to be trading perpetuals produce a
    /// [`GatewayError::Protocol`] error instead of being silently skipped.
    pub fn from_exchange_info(json: &Value) -> Result<Self> {
        let symbols = json
            .get("symbols")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                GatewayError::Protocol("exchangeInfo is missing `symbols` array".into())
            })?;
        let venue = VenueId::new(BINANCE_VENUE)?;
        let mut instruments = BTreeMap::new();
        let mut filters = BTreeMap::new();

        for entry in symbols {
            if !entry.is_object() {
                return Err(GatewayError::Protocol(
                    "exchangeInfo `symbols` entry is not an object".into(),
                ));
            }
            let symbol = required_str(entry, "symbol", "exchangeInfo symbol")?;
            let contract_type = entry
                .get("contractType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if contract_type != "PERPETUAL" || status != "TRADING" {
                continue;
            }
            let base = required_str(entry, "baseAsset", symbol)?;
            let quote = required_str(entry, "quoteAsset", symbol)?;
            let instrument = InstrumentId::new(
                venue.clone(),
                base,
                quote,
                MarketType::LinearPerpetual,
                symbol,
            )?;
            let parsed_filters = parse_filters(entry, symbol)?;
            instruments.insert(symbol.to_owned(), instrument);
            filters.insert(symbol.to_owned(), parsed_filters);
        }

        Ok(Self {
            instruments,
            filters,
        })
    }

    /// Look up an instrument by exchange-native symbol (e.g. `"BTCUSDT"`).
    #[must_use]
    pub fn instrument(&self, native_symbol: &str) -> Option<&InstrumentId> {
        self.instruments.get(native_symbol)
    }

    /// Trading filters for an exchange-native symbol, when present.
    #[must_use]
    pub fn filters(&self, native_symbol: &str) -> Option<&SymbolFilters> {
        self.filters.get(native_symbol)
    }

    /// All indexed exchange-native symbols in lexical order.
    #[must_use]
    pub fn symbols(&self) -> Vec<String> {
        self.instruments.keys().cloned().collect()
    }

    /// Number of indexed instruments.
    #[must_use]
    pub fn len(&self) -> usize {
        self.instruments.len()
    }

    /// Whether the index contains no trading perpetuals.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.instruments.is_empty()
    }

    /// Iterate over `(native_symbol, instrument)` pairs in lexical order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &InstrumentId)> {
        self.instruments.iter()
    }
}

fn required_str<'a>(entry: &'a Value, key: &str, context: &str) -> Result<&'a str> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| GatewayError::Protocol(format!("{context}: missing or empty `{key}`")))
}

fn parse_filters(entry: &Value, symbol: &str) -> Result<SymbolFilters> {
    let mut filters = SymbolFilters::default();
    let Some(list) = entry.get("filters").and_then(Value::as_array) else {
        return Ok(filters);
    };
    for filter in list {
        let kind = filter
            .get("filterType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "PRICE_FILTER" => {
                filters.tick_size = parse_optional_decimal(filter, "tickSize", symbol)?;
            }
            "LOT_SIZE" => {
                filters.step_size = parse_optional_decimal(filter, "stepSize", symbol)?;
            }
            "MIN_NOTIONAL" => {
                filters.min_notional = parse_optional_decimal(filter, "notional", symbol)?;
            }
            _ => {}
        }
    }
    Ok(filters)
}

fn parse_optional_decimal(filter: &Value, key: &str, symbol: &str) -> Result<Option<Decimal>> {
    match filter.get(key).and_then(Value::as_str) {
        Some(raw) => decimal_from_str(raw).map(Some).map_err(|error| {
            GatewayError::Protocol(format!(
                "symbol {symbol}: filter `{key}` is not an exact decimal: {error}"
            ))
        }),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_only_trading_perpetuals_and_parses_filters() {
        let doc = json!({
            "symbols": [
                {
                    "symbol": "BTCUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "baseAsset": "BTC",
                    "quoteAsset": "USDT",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                        {"filterType": "LOT_SIZE", "stepSize": "0.001"},
                        {"filterType": "MIN_NOTIONAL", "notional": "5"}
                    ]
                },
                {
                    "symbol": "OLDUSDT",
                    "contractType": "PERPETUAL",
                    "status": "SETTLING",
                    "baseAsset": "OLD",
                    "quoteAsset": "USDT"
                },
                {
                    "symbol": "BTCUSDT_250926",
                    "contractType": "CURRENT_QUARTER",
                    "status": "TRADING",
                    "baseAsset": "BTC",
                    "quoteAsset": "USDT"
                }
            ]
        });
        let index = SymbolIndex::from_exchange_info(&doc).expect("valid exchangeInfo");
        assert_eq!(index.symbols(), vec!["BTCUSDT".to_owned()]);
        let instrument = index.instrument("BTCUSDT").expect("BTCUSDT indexed");
        assert_eq!(instrument.base, "BTC");
        assert_eq!(instrument.quote, "USDT");
        assert_eq!(instrument.native_symbol, "BTCUSDT");
        assert_eq!(instrument.market_type, MarketType::LinearPerpetual);
        assert_eq!(instrument.venue.as_str(), "binance");
        let filters = index.filters("BTCUSDT").expect("filters");
        assert_eq!(
            filters.tick_size,
            Some(decimal_from_str("0.10").expect("dec"))
        );
        assert_eq!(
            filters.step_size,
            Some(decimal_from_str("0.001").expect("dec"))
        );
        assert_eq!(
            filters.min_notional,
            Some(decimal_from_str("5").expect("dec"))
        );
    }

    #[test]
    fn missing_symbols_array_is_a_protocol_error() {
        let error = SymbolIndex::from_exchange_info(&json!({"timezone": "UTC"}))
            .expect_err("must reject document without symbols");
        assert!(matches!(error, GatewayError::Protocol(_)));
    }

    #[test]
    fn invalid_filter_decimal_is_rejected() {
        let doc = json!({
            "symbols": [{
                "symbol": "BTCUSDT",
                "contractType": "PERPETUAL",
                "status": "TRADING",
                "baseAsset": "BTC",
                "quoteAsset": "USDT",
                "filters": [{"filterType": "PRICE_FILTER", "tickSize": "abc"}]
            }]
        });
        assert!(matches!(
            SymbolIndex::from_exchange_info(&doc),
            Err(GatewayError::Protocol(_))
        ));
    }
}
