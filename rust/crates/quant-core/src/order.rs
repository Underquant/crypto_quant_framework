//! Unified order model and its state machine, mirroring `core.order`.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{QuantError, Result};
use crate::symbol::InstrumentId;
use crate::timestamp::TimestampNs;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderSide {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderType {
    Market,
    Limit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TimeInForce {
    Gtc,
    Ioc,
    Fok,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    New,
    PartiallyFilled,
    Filled,
    Canceled,
    Rejected,
    Expired,
}

impl OrderStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::PartiallyFilled => "PARTIALLY_FILLED",
            Self::Filled => "FILLED",
            Self::Canceled => "CANCELED",
            Self::Rejected => "REJECTED",
            Self::Expired => "EXPIRED",
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Canceled | Self::Rejected | Self::Expired
        )
    }

    /// Legal transitions copied from `core/order.py::_ALLOWED_TRANSITIONS`.
    #[must_use]
    pub const fn can_transition_to(self, new_status: Self) -> bool {
        match self {
            Self::New => !matches!(new_status, Self::New),
            Self::PartiallyFilled => {
                matches!(new_status, Self::Filled | Self::Canceled | Self::Expired)
            }
            Self::Filled | Self::Canceled | Self::Rejected | Self::Expired => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub client_order_id: String,
    pub symbol: InstrumentId,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    pub exchange_order_id: Option<String>,
    pub status: OrderStatus,
    pub filled_quantity: Decimal,
    pub average_fill_price: Option<Decimal>,
    pub created_at: TimestampNs,
    pub updated_at: TimestampNs,
    pub rejection_reason: Option<String>,
}

impl Order {
    /// Validate order invariants before construction.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client_order_id: impl Into<String>,
        symbol: InstrumentId,
        side: OrderSide,
        order_type: OrderType,
        quantity: Decimal,
        price: Option<Decimal>,
        time_in_force: TimeInForce,
        reduce_only: bool,
        created_at: TimestampNs,
    ) -> Result<Self> {
        let client_order_id = client_order_id.into();
        if client_order_id.is_empty() {
            return Err(QuantError::InvalidOrder(
                "client_order_id must be non-empty".into(),
            ));
        }
        if quantity.is_sign_negative() || quantity.is_zero() {
            return Err(QuantError::InvalidOrder("quantity must be positive".into()));
        }
        if order_type == OrderType::Limit && price.is_none() {
            return Err(QuantError::InvalidOrder(
                "LIMIT orders require a price".into(),
            ));
        }
        if price.is_some_and(|p| p.is_sign_negative()) {
            return Err(QuantError::InvalidOrder(
                "price must be non-negative".into(),
            ));
        }
        Ok(Self {
            client_order_id,
            symbol,
            side,
            order_type,
            quantity,
            price,
            time_in_force,
            reduce_only,
            exchange_order_id: None,
            status: OrderStatus::New,
            filled_quantity: Decimal::ZERO,
            average_fill_price: None,
            created_at,
            updated_at: created_at,
            rejection_reason: None,
        })
    }

    /// Move the order to `new_status`, enforcing the legal state machine.
    pub fn transition_to(
        &mut self,
        new_status: OrderStatus,
        at: Option<TimestampNs>,
    ) -> Result<()> {
        if new_status == self.status {
            return Ok(());
        }
        if !self.status.can_transition_to(new_status) {
            return Err(QuantError::InvalidOrderTransition {
                client_order_id: self.client_order_id.clone(),
                from: self.status.as_str().into(),
                to: new_status.as_str().into(),
            });
        }
        self.status = new_status;
        self.updated_at = at.unwrap_or(TimestampNs::now_utc()?);
        Ok(())
    }

    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    pub fn remaining_quantity(&self) -> Result<Decimal> {
        self.quantity
            .checked_sub(self.filled_quantity)
            .ok_or_else(|| QuantError::Arithmetic("remaining quantity underflow".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::decimal_from_str;
    use crate::symbol::{MarketType, VenueId};

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid")
    }

    fn order() -> Order {
        let symbol = InstrumentId::new(
            VenueId::new("mock").expect("valid"),
            "BTC",
            "USDT",
            MarketType::Spot,
            "BTCUSDT",
        )
        .expect("valid");
        Order::new(
            "c1",
            symbol,
            OrderSide::Buy,
            OrderType::Limit,
            dec("1"),
            Some(dec("60000")),
            TimeInForce::Gtc,
            false,
            TimestampNs::from_epoch_ms(1_700_000_000_000).expect("valid"),
        )
        .expect("valid")
    }

    #[test]
    fn happy_path_state_transitions() {
        let mut order = order();
        assert_eq!(order.status, OrderStatus::New);
        order
            .transition_to(OrderStatus::PartiallyFilled, None)
            .unwrap();
        order.transition_to(OrderStatus::Filled, None).unwrap();
        assert!(order.is_terminal());
    }

    #[test]
    fn illegal_transitions_are_typed_errors() {
        let mut order = order();
        order.transition_to(OrderStatus::Filled, None).unwrap();
        assert_eq!(
            order.transition_to(OrderStatus::Canceled, None),
            Err(QuantError::InvalidOrderTransition {
                client_order_id: "c1".into(),
                from: "FILLED".into(),
                to: "CANCELED".into(),
            })
        );
        assert!(!OrderStatus::Rejected.can_transition_to(OrderStatus::New));
    }
}
