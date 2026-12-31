//! Contract specification, mirroring `core.contract.ContractSpec`.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{QuantError, Result};
use crate::precision::PrecisionSpec;
use crate::symbol::{InstrumentId, MarketType};

/// Margin mode for perpetual positions (meaningless for spot).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MarginMode {
    Cross,
    Isolated,
}

impl MarginMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cross => "CROSS",
            Self::Isolated => "ISOLATED",
        }
    }
}

/// Provenance of risk parameters such as maintenance margin rate.
///
/// Python `PerpetualDetails` has no provenance field and several adapters use
/// placeholder values. Rust makes the source explicit so placeholder values are
/// never mistaken for venue-verified liquidation inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RiskParamSource {
    #[default]
    Placeholder,
    VenueTier,
    Realtime,
}

/// Funding schedule for a linear perpetual contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FundingSchedule {
    pub interval_hours: u32,
    pub funding_rate_cap: Option<Decimal>,
}

impl FundingSchedule {
    pub fn new(interval_hours: u32, funding_rate_cap: Option<Decimal>) -> Result<Self> {
        if interval_hours == 0 {
            return Err(QuantError::InvalidContractSpec(
                "funding interval_hours must be positive".into(),
            ));
        }
        Ok(Self {
            interval_hours,
            funding_rate_cap,
        })
    }
}

/// Fields that only make sense for a linear perpetual contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerpetualDetails {
    pub contract_multiplier: Decimal,
    pub default_margin_mode: MarginMode,
    pub max_leverage: Decimal,
    pub funding: FundingSchedule,
    pub maintenance_margin_rate: Decimal,
    pub liquidation_fee_rate: Decimal,
    #[serde(default)]
    pub maintenance_margin_source: RiskParamSource,
}

impl PerpetualDetails {
    /// Construct perpetual details with explicit risk parameter provenance.
    pub fn new(
        contract_multiplier: Decimal,
        default_margin_mode: MarginMode,
        max_leverage: Decimal,
        funding: FundingSchedule,
        maintenance_margin_rate: Decimal,
        liquidation_fee_rate: Decimal,
        maintenance_margin_source: RiskParamSource,
    ) -> Result<Self> {
        if contract_multiplier.is_sign_negative() || contract_multiplier.is_zero() {
            return Err(QuantError::InvalidContractSpec(
                "contract_multiplier must be positive".into(),
            ));
        }
        if max_leverage.is_sign_negative() || max_leverage.is_zero() {
            return Err(QuantError::InvalidContractSpec(
                "max_leverage must be positive".into(),
            ));
        }
        if maintenance_margin_rate.is_sign_negative() || liquidation_fee_rate.is_sign_negative() {
            return Err(QuantError::InvalidContractSpec(
                "maintenance margin and liquidation fee rates must be non-negative".into(),
            ));
        }
        Ok(Self {
            contract_multiplier,
            default_margin_mode,
            max_leverage,
            funding,
            maintenance_margin_rate,
            liquidation_fee_rate,
            maintenance_margin_source,
        })
    }
}

/// Full tradable-instrument specification for one symbol on one venue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSpec {
    pub symbol: InstrumentId,
    pub precision: PrecisionSpec,
    pub is_active: bool,
    pub perpetual: Option<PerpetualDetails>,
}

impl ContractSpec {
    /// Enforce the Python `ContractSpec.__post_init__` spot/perpetual invariant.
    pub fn new(
        symbol: InstrumentId,
        precision: PrecisionSpec,
        is_active: bool,
        perpetual: Option<PerpetualDetails>,
    ) -> Result<Self> {
        let is_perp = symbol.market_type == MarketType::LinearPerpetual;
        if is_perp && perpetual.is_none() {
            return Err(QuantError::InvalidContractSpec(
                "perpetual details are required for LINEAR_PERPETUAL symbols".into(),
            ));
        }
        if !is_perp && perpetual.is_some() {
            return Err(QuantError::InvalidContractSpec(
                "perpetual details must be None for SPOT symbols".into(),
            ));
        }
        Ok(Self {
            symbol,
            precision,
            is_active,
            perpetual,
        })
    }

    #[must_use]
    pub const fn is_perpetual(&self) -> bool {
        self.perpetual.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::decimal_from_str;
    use crate::precision::PrecisionRule;
    use crate::symbol::VenueId;

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid")
    }

    fn symbol(market_type: MarketType) -> InstrumentId {
        InstrumentId::new(
            VenueId::new("mock").expect("valid"),
            "BTC",
            "USDT",
            market_type,
            "BTCUSDT",
        )
        .expect("valid")
    }

    fn precision() -> PrecisionSpec {
        PrecisionSpec {
            price: PrecisionRule::new(dec("0.01"), None, None).expect("valid"),
            quantity: PrecisionRule::new(dec("0.001"), None, None).expect("valid"),
            min_notional: None,
        }
    }

    fn perp_details() -> PerpetualDetails {
        PerpetualDetails::new(
            dec("1"),
            MarginMode::Cross,
            dec("10"),
            FundingSchedule::new(8, None).expect("valid"),
            dec("0.01"),
            dec("0.001"),
            RiskParamSource::Placeholder,
        )
        .expect("valid")
    }

    #[test]
    fn perp_requires_details_and_spot_rejects_them() {
        assert!(
            ContractSpec::new(symbol(MarketType::LinearPerpetual), precision(), true, None)
                .is_err()
        );
        assert!(ContractSpec::new(
            symbol(MarketType::Spot),
            precision(),
            true,
            Some(perp_details())
        )
        .is_err());
        assert!(ContractSpec::new(symbol(MarketType::Spot), precision(), true, None).is_ok());
        assert!(ContractSpec::new(
            symbol(MarketType::LinearPerpetual),
            precision(),
            true,
            Some(perp_details())
        )
        .is_ok());
    }

    #[test]
    fn placeholder_risk_source_defaults_to_placeholder() {
        let json = r#"{
            "contract_multiplier": "1",
            "default_margin_mode": "CROSS",
            "max_leverage": "10",
            "funding": {"interval_hours": 8, "funding_rate_cap": null},
            "maintenance_margin_rate": "0.01",
            "liquidation_fee_rate": "0.001"
        }"#;
        let details: PerpetualDetails = serde_json::from_str(json).expect("deserialize");
        assert_eq!(
            details.maintenance_margin_source,
            RiskParamSource::Placeholder
        );
    }
}
