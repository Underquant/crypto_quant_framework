//! Hyperliquid symbol normalization and perpetual metadata parsing.
//!
//! Hyperliquid perpetuals are quoted in USD and named by the venue-native coin
//! string (`BTC`, `kPEPE`, builder-deployed prefixes such as `xyz:TSLA`). The
//! original spelling is preserved as [`InstrumentId::native_symbol`] and
//! [`InstrumentId::base`] so subscription frames can echo the exact coin back
//! to the venue.

use std::collections::HashSet;

use quant_core::{InstrumentId, MarketType, QuantError, VenueId};
use quant_gateway::{GatewayError, Result};
use serde_json::Value;

/// Canonical venue identifier used in every [`InstrumentId`] produced here.
pub const HYPERLIQUID_VENUE: &str = "hyperliquid";
/// Quote asset of every Hyperliquid perpetual contract.
pub const HYPERLIQUID_QUOTE: &str = "USD";

/// Heuristic: whether a coin string uses Hyperliquid spot naming.
///
/// Spot markets are addressed by `@<index>` pairs or `TOKEN/USDC` names in the
/// spot metadata; this gateway only serves perpetuals, so the helper is used
/// for rejection/diagnostics only.
#[must_use]
pub fn is_spot_coin(coin: &str) -> bool {
    let trimmed = coin.trim();
    trimmed.starts_with('@') || trimmed.contains('@') || trimmed.contains('/')
}

/// Normalize a Hyperliquid perpetual coin into a canonical [`InstrumentId`].
///
/// Mapping: `venue = "hyperliquid"`, `base = coin`, `quote = "USD"`,
/// `market_type = LinearPerpetual`, `native_symbol = coin`. The original case
/// is preserved (`kPEPE` stays `kPEPE`).
///
/// # Errors
///
/// Returns [`QuantError::InvalidSymbol`] (wrapped in [`GatewayError::Quant`])
/// when the coin is empty, contains whitespace/control characters, uses spot
/// naming (`@` or `/`), or contains characters outside `[A-Za-z0-9:_.-]`.
pub fn normalize_perp_coin(coin: &str) -> Result<InstrumentId> {
    if coin.is_empty() {
        return Err(invalid_coin(coin, "coin must not be empty"));
    }
    if coin.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid_coin(
            coin,
            "coin must not contain whitespace or control characters",
        ));
    }
    if coin.contains('@') || coin.contains('/') {
        return Err(invalid_coin(
            coin,
            "spot-style coin names are not supported by this perpetuals-only gateway",
        ));
    }
    if let Some((dex, coin_name)) = coin.split_once(':') {
        // Builder-deployed (HIP-3) perps are named `{dex}:{coin}`; the WS
        // subscription spelling for them is not fully verified yet, so the
        // name is preserved as-is and only its shape is validated here.
        if dex.is_empty() || coin_name.is_empty() || coin_name.contains(':') {
            return Err(invalid_coin(
                coin,
                "expected builder perp format {dex}:{coin}",
            ));
        }
    }
    if !coin
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.'))
    {
        return Err(invalid_coin(coin, "coin contains unsupported characters"));
    }
    let venue = VenueId::new(HYPERLIQUID_VENUE)?;
    let symbol = InstrumentId::new(
        venue,
        coin,
        HYPERLIQUID_QUOTE,
        MarketType::LinearPerpetual,
        coin,
    )?;
    symbol.validate()?;
    Ok(symbol)
}

fn invalid_coin(coin: &str, reason: &str) -> GatewayError {
    GatewayError::Quant(QuantError::InvalidSymbol(format!("{coin:?}: {reason}")))
}

/// One entry of the `/info {"type":"meta"}` `universe` array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerpAssetMeta {
    /// Venue-native coin name, e.g. `BTC`, `kPEPE`, `xyz:TSLA`.
    pub name: String,
    /// Number of decimals allowed for order sizes.
    pub sz_decimals: u32,
    /// Maximum leverage published for the asset, when present.
    pub max_leverage: Option<u32>,
    /// Whether only isolated margin is allowed, when the venue publishes it.
    pub only_isolated: Option<bool>,
    /// Conservative HIP-3 (builder-deployed perp) marker.
    ///
    /// Verified from the official docs: builder-deployed perps always have
    /// names formatted `{dex}:{coin}`; they live on separate perp dexes queried
    /// with the `dex` parameter of the meta request (`perpDexs` lists the dexes,
    /// the first element is `null` for the main dex). This gateway still only
    /// reads the main-dex meta. TODO(P2-TODO-08): the exact WebSocket `coin`
    /// spelling for HIP-3 subscriptions is not yet verified; assets flagged
    /// here are NOT subscribed with special handling, the name is passed
    /// through unchanged.
    pub is_hip3: bool,
    /// `dex` prefix of a `{dex}:{coin}` builder perp name (`None` for main dex).
    pub dex_prefix: Option<String>,
}

impl PerpAssetMeta {
    fn from_value(item: &Value) -> std::result::Result<Self, String> {
        let obj = item
            .as_object()
            .ok_or_else(|| "asset entry must be a JSON object".to_owned())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "asset entry missing string \"name\"".to_owned())?;
        normalize_perp_coin(name).map_err(|error| format!("invalid asset name: {error}"))?;
        let sz_decimals = obj
            .get("szDecimals")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| "asset entry missing non-negative integer \"szDecimals\"".to_owned())?;
        let max_leverage = match obj.get("maxLeverage") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(|| {
                        "asset entry \"maxLeverage\" must be a non-negative integer".to_owned()
                    })?,
            ),
        };
        let only_isolated = match obj.get("onlyIsolated") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_bool()
                    .ok_or_else(|| "asset entry \"onlyIsolated\" must be a boolean".to_owned())?,
            ),
        };
        Ok(Self {
            name: name.to_owned(),
            sz_decimals,
            max_leverage,
            only_isolated,
            is_hip3: name.contains(':'),
            dex_prefix: name
                .split_once(':')
                .map(|(dex, _)| dex.to_owned())
                .filter(|dex| !dex.is_empty()),
        })
    }
}

/// Parsed `/info {"type":"meta"}` response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperliquidMeta {
    /// Perpetual universe in venue order (index-aligned with `metaAndAssetCtxs`).
    pub universe: Vec<PerpAssetMeta>,
}

impl HyperliquidMeta {
    /// Parse the `/info {"type":"meta"}` response body.
    ///
    /// Only the `universe` array is retained; margin tables and collateral
    /// metadata are ignored. Duplicate or malformed entries are rejected with
    /// [`GatewayError::Protocol`].
    pub fn from_json(json: &Value) -> Result<Self> {
        let obj = json
            .as_object()
            .ok_or_else(|| protocol("meta response must be a JSON object"))?;
        let universe = obj
            .get("universe")
            .and_then(Value::as_array)
            .ok_or_else(|| protocol("meta response missing \"universe\" array"))?;
        if universe.is_empty() {
            return Err(protocol("meta response \"universe\" array is empty"));
        }
        let mut assets = Vec::with_capacity(universe.len());
        let mut seen = HashSet::with_capacity(universe.len());
        for (index, item) in universe.iter().enumerate() {
            let asset = PerpAssetMeta::from_value(item)
                .map_err(|reason| protocol(format!("universe[{index}]: {reason}")))?;
            if !seen.insert(asset.name.clone()) {
                return Err(protocol(format!(
                    "universe[{index}]: duplicate asset {:?}",
                    asset.name
                )));
            }
            assets.push(asset);
        }
        Ok(Self { universe: assets })
    }

    /// Look up an asset by exact venue coin name.
    #[must_use]
    pub fn asset(&self, coin: &str) -> Option<&PerpAssetMeta> {
        self.universe.iter().find(|asset| asset.name == coin)
    }

    /// Reverse-lookup the venue coin used for subscriptions.
    ///
    /// Returns `None` for instruments that are not Hyperliquid linear
    /// perpetuals or whose coin is not part of this meta universe.
    #[must_use]
    pub fn coin_for_instrument(&self, symbol: &InstrumentId) -> Option<&str> {
        if symbol.venue.as_str() != HYPERLIQUID_VENUE
            || symbol.market_type != MarketType::LinearPerpetual
        {
            return None;
        }
        self.asset(&symbol.native_symbol)
            .or_else(|| self.asset(&symbol.base))
            .map(|asset| asset.name.as_str())
    }
}

fn protocol(message: impl Into<String>) -> GatewayError {
    GatewayError::Protocol(message.into())
}
