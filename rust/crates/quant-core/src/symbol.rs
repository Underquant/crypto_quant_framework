//! Canonical instrument identity, mirroring `core.symbol.Symbol`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{QuantError, Result};

/// Short lower-case exchange identifier, e.g. `binance`, `bybit`, `hyperliquid`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VenueId(String);

impl VenueId {
    /// Validate and construct a venue id.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty()
            || !value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err(QuantError::InvalidVenue(value));
        }
        Ok(Self(value))
    }

    /// Construct a venue id at a language boundary where case is preserved.
    ///
    /// Unlike [`VenueId::new`], uppercase ASCII letters are allowed (for
    /// example Python `Symbol(exchange="BINANCE")`), but empty strings,
    /// `:`/`/` delimiters and control characters are still rejected.
    pub fn from_boundary(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty()
            || value
                .chars()
                .any(|c| c == ':' || c == '/' || c.is_control())
        {
            return Err(QuantError::InvalidVenue(value));
        }
        Ok(Self(value))
    }

    /// Borrow the venue id string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for VenueId {
    type Err = QuantError;

    fn from_str(value: &str) -> Result<Self> {
        Self::new(value)
    }
}

/// Market type, serialized identically to Python `core.symbol.MarketType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MarketType {
    Spot,
    LinearPerpetual,
}

impl MarketType {
    /// Python-compatible string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spot => "SPOT",
            Self::LinearPerpetual => "LINEAR_PERPETUAL",
        }
    }
}

impl fmt::Display for MarketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MarketType {
    type Err = QuantError;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "SPOT" => Ok(Self::Spot),
            "LINEAR_PERPETUAL" => Ok(Self::LinearPerpetual),
            other => Err(QuantError::InvalidSymbol(format!(
                "unknown market type {other:?}"
            ))),
        }
    }
}

/// Canonical, exchange-agnostic instrument identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct InstrumentId {
    pub venue: VenueId,
    pub base: String,
    pub quote: String,
    pub market_type: MarketType,
    pub native_symbol: String,
}

impl InstrumentId {
    /// Validate all non-empty identity fields and construct an instrument.
    pub fn new(
        venue: VenueId,
        base: impl Into<String>,
        quote: impl Into<String>,
        market_type: MarketType,
        native_symbol: impl Into<String>,
    ) -> Result<Self> {
        let base = base.into();
        let quote = quote.into();
        let native_symbol = native_symbol.into();
        if base.is_empty() || quote.is_empty() || native_symbol.is_empty() {
            return Err(QuantError::InvalidSymbol(
                "base, quote and native_symbol must be non-empty".into(),
            ));
        }
        Ok(Self {
            venue,
            base,
            quote,
            market_type,
            native_symbol,
        })
    }

    /// Re-validate fields after unchecked struct construction or deserialization.
    pub fn validate(&self) -> Result<()> {
        VenueId::from_boundary(self.venue.as_str().to_owned())?;
        if self.base.is_empty() || self.quote.is_empty() || self.native_symbol.is_empty() {
            return Err(QuantError::InvalidSymbol(
                "base, quote and native_symbol must be non-empty".into(),
            ));
        }
        Ok(())
    }

    /// Stable human-readable key, e.g. `binance:BTC/USDT:LINEAR_PERPETUAL`.
    #[must_use]
    pub fn canonical(&self) -> String {
        format!(
            "{}:{}/{}:{}",
            self.venue, self.base, self.quote, self.market_type
        )
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

impl FromStr for InstrumentId {
    type Err = QuantError;

    /// Parse a canonical `venue:BASE/QUOTE:MARKET_TYPE` string (strict lowercase venue).
    ///
    /// A canonical key does not encode the exchange-native spelling, so
    /// `native_symbol` is synthesized as `{base}{quote}`. Values with a
    /// non-default native symbol (e.g. `BTC-USD-PERP`) must use `InstrumentId::new`
    /// or serde to preserve `native_symbol` losslessly.
    fn from_str(value: &str) -> Result<Self> {
        let (venue, rest) = value
            .split_once(':')
            .ok_or_else(|| QuantError::InvalidSymbol(format!("missing venue in {value:?}")))?;
        let (pair, market_type) = rest.rsplit_once(':').ok_or_else(|| {
            QuantError::InvalidSymbol(format!("missing market type in {value:?}"))
        })?;
        let (base, quote) = pair
            .split_once('/')
            .ok_or_else(|| QuantError::InvalidSymbol(format!("missing base/quote in {value:?}")))?;
        Self::new(
            VenueId::new(venue)?,
            base,
            quote,
            MarketType::from_str(market_type)?,
            format!("{base}{quote}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn btc_perp() -> Result<InstrumentId> {
        InstrumentId::new(
            VenueId::new("binance")?,
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
    }

    #[test]
    fn canonical_matches_python_format() {
        assert_eq!(
            btc_perp().expect("valid").canonical(),
            "binance:BTC/USDT:LINEAR_PERPETUAL"
        );
    }

    #[test]
    fn canonical_roundtrip() {
        let instrument = btc_perp().expect("valid");
        let parsed = InstrumentId::from_str(&instrument.canonical()).expect("parse");
        assert_eq!(parsed, instrument);
    }

    #[test]
    fn venue_validation_rejects_uppercase_and_empty() {
        assert!(VenueId::new("Binance").is_err());
        assert!(VenueId::new("").is_err());
        assert_eq!(
            VenueId::new("hyperliquid").expect("ok").as_str(),
            "hyperliquid"
        );
    }
}
