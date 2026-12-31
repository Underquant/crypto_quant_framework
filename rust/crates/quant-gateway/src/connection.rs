//! Connection state and heartbeat supervision.
//!
//! Tracks liveness of a public market-data link and emits explicit
//! [`ConnectionState`] transitions so downstream consumers can suspend signals
//! when the feed is stale instead of silently trading on old data.

use std::time::Duration;

use quant_core::{EventTimestamps, InstrumentId};
use quant_events::{ConnectionState, ConnectionStateEvent};
use tokio::time::Instant;

use crate::config::HeartbeatConfig;
use crate::error::{GatewayError, Result};

/// Pure state machine for one venue connection or one subscribed stream.
#[derive(Clone, Debug)]
pub struct ConnectionMonitor {
    config: HeartbeatConfig,
    state: ConnectionState,
    connected_at: Option<Instant>,
    last_message_at: Option<Instant>,
    last_ping_at: Option<Instant>,
    awaiting_pong_since: Option<Instant>,
    last_pong_at: Option<Instant>,
    last_reason: Option<String>,
}

impl ConnectionMonitor {
    /// Create a monitor in the `Disconnected` state.
    #[must_use]
    pub fn new(config: HeartbeatConfig) -> Self {
        Self {
            config,
            state: ConnectionState::Disconnected,
            connected_at: None,
            last_message_at: None,
            last_ping_at: None,
            awaiting_pong_since: None,
            last_pong_at: None,
            last_reason: None,
        }
    }

    /// Current connection state.
    #[must_use]
    pub const fn state(&self) -> ConnectionState {
        self.state
    }

    /// Last recorded disconnect reason, if any.
    #[must_use]
    pub fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    /// When the current connection was established.
    #[must_use]
    pub const fn connected_at(&self) -> Option<Instant> {
        self.connected_at
    }

    /// Timestamp of the most recent inbound message.
    #[must_use]
    pub const fn last_message_at(&self) -> Option<Instant> {
        self.last_message_at
    }

    /// Whether a pong is still owed for the most recent ping.
    #[must_use]
    pub const fn awaiting_pong(&self) -> bool {
        self.awaiting_pong_since.is_some()
    }

    /// Record a successful connection; resets liveness anchors.
    pub fn on_connected(&mut self, now: Instant) {
        self.state = ConnectionState::Connected;
        self.connected_at = Some(now);
        self.last_message_at = Some(now);
        self.last_ping_at = None;
        self.awaiting_pong_since = None;
        self.last_pong_at = None;
        self.last_reason = None;
    }

    /// Record an inbound message. Returns the recovered state when a stale or
    /// degraded link becomes healthy again.
    pub fn on_message(&mut self, now: Instant) -> Option<ConnectionState> {
        self.last_message_at = Some(now);
        if matches!(
            self.state,
            ConnectionState::Degraded | ConnectionState::Stale
        ) {
            self.state = ConnectionState::Connected;
            self.last_reason = None;
            return Some(ConnectionState::Connected);
        }
        None
    }

    /// Record that a ping was sent (venue protocol heartbeat).
    pub fn on_ping_sent(&mut self, now: Instant) {
        self.last_ping_at = Some(now);
        self.awaiting_pong_since = Some(now);
    }

    /// Record a pong response to the outstanding ping, if any.
    pub fn on_pong(&mut self, now: Instant) {
        self.last_pong_at = Some(now);
        self.awaiting_pong_since = None;
    }

    /// Record a disconnect with a human-readable reason.
    pub fn on_disconnected(&mut self, now: Instant, reason: impl Into<String>) {
        self.state = ConnectionState::Disconnected;
        self.last_message_at = Some(now);
        self.connected_at = None;
        self.awaiting_pong_since = None;
        self.last_reason = Some(reason.into());
    }

    /// Whether the venue expects a client ping now.
    #[must_use]
    pub fn should_ping(&self, now: Instant) -> bool {
        if !matches!(
            self.state,
            ConnectionState::Connected | ConnectionState::Degraded
        ) {
            return false;
        }
        match self.last_ping_at {
            Some(last) => {
                now.saturating_duration_since(last)
                    >= Duration::from_millis(self.config.ping_interval_ms)
            }
            None => self.connected_at.is_some_and(|at| {
                now.saturating_duration_since(at)
                    >= Duration::from_millis(self.config.ping_interval_ms)
            }),
        }
    }

    /// Whether an outstanding ping exceeded the allowed pong latency.
    #[must_use]
    pub fn pong_overdue(&self, now: Instant) -> bool {
        self.awaiting_pong_since.is_some_and(|sent| {
            now.saturating_duration_since(sent)
                >= Duration::from_millis(self.config.pong_timeout_ms)
        })
    }

    /// Silence duration since the last inbound message (or connection time).
    #[must_use]
    pub fn silence(&self, now: Instant) -> Duration {
        self.last_message_at
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
    }

    /// Re-evaluate liveness. Returns the new state when it changes.
    pub fn evaluate(&mut self, now: Instant) -> Option<ConnectionState> {
        if !matches!(
            self.state,
            ConnectionState::Connected | ConnectionState::Degraded
        ) {
            return None;
        }
        let silent = self.silence(now);
        let stale_after = Duration::from_millis(self.config.stale_after_ms);
        let next = if silent >= stale_after {
            ConnectionState::Stale
        } else if silent >= stale_after / 2 {
            ConnectionState::Degraded
        } else {
            ConnectionState::Connected
        };
        if next != self.state {
            self.state = next;
            self.last_reason = Some(format!(
                "no inbound market data for {} ms",
                silent.as_millis()
            ));
            Some(next)
        } else {
            None
        }
    }

    /// Return a heartbeat timeout error if the link is stale or the pong is overdue.
    pub fn heartbeat_error(&mut self, now: Instant) -> Option<GatewayError> {
        let silent_ms = self.silence(now).as_millis() as u64;
        if silent_ms >= self.config.stale_after_ms {
            return Some(GatewayError::HeartbeatTimeout {
                silent_ms,
                timeout_ms: self.config.stale_after_ms,
            });
        }
        if self.pong_overdue(now) {
            return Some(GatewayError::HeartbeatTimeout {
                silent_ms,
                timeout_ms: self.config.pong_timeout_ms,
            });
        }
        None
    }

    /// Build a validated [`ConnectionStateEvent`] for emission downstream.
    pub fn event(
        symbol: Option<&InstrumentId>,
        state: ConnectionState,
        reason: Option<String>,
    ) -> Result<ConnectionStateEvent> {
        let timestamp = EventTimestamps::capture_without_exchange_ts()?;
        Ok(ConnectionStateEvent {
            symbol: symbol.cloned(),
            timestamp,
            state,
            reason,
        })
    }

    /// Convenience: emit an event for the current state.
    pub fn current_event(&self, symbol: Option<&InstrumentId>) -> Result<ConnectionStateEvent> {
        Self::event(symbol, self.state, self.last_reason.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor() -> ConnectionMonitor {
        ConnectionMonitor::new(HeartbeatConfig {
            ping_interval_ms: 1_000,
            stale_after_ms: 3_000,
            pong_timeout_ms: 500,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn detects_degraded_then_stale_and_recovers() {
        let mut monitor = monitor();
        let start = Instant::now();
        monitor.on_connected(start);
        assert_eq!(monitor.state(), ConnectionState::Connected);

        tokio::time::advance(Duration::from_millis(1_600)).await;
        assert_eq!(
            monitor.evaluate(Instant::now()),
            Some(ConnectionState::Degraded)
        );

        tokio::time::advance(Duration::from_millis(1_500)).await;
        assert_eq!(
            monitor.evaluate(Instant::now()),
            Some(ConnectionState::Stale)
        );

        let timeout = monitor.heartbeat_error(Instant::now()).expect("stale");
        assert!(matches!(timeout, GatewayError::HeartbeatTimeout { .. }));

        assert_eq!(
            monitor.on_message(Instant::now()),
            Some(ConnectionState::Connected)
        );
        assert_eq!(monitor.evaluate(Instant::now()), None);
    }

    #[tokio::test(start_paused = true)]
    async fn ping_schedule_and_pong_overdue() {
        let mut monitor = monitor();
        let start = Instant::now();
        monitor.on_connected(start);
        assert!(!monitor.should_ping(start));
        assert!(!monitor.awaiting_pong());

        tokio::time::advance(Duration::from_millis(1_000)).await;
        assert!(monitor.should_ping(Instant::now()));
        monitor.on_ping_sent(Instant::now());
        assert!(monitor.awaiting_pong());

        tokio::time::advance(Duration::from_millis(600)).await;
        assert!(monitor.pong_overdue(Instant::now()));
        assert!(matches!(
            monitor.heartbeat_error(Instant::now()),
            Some(GatewayError::HeartbeatTimeout { .. })
        ));

        monitor.on_pong(Instant::now());
        assert!(!monitor.awaiting_pong());
        assert!(monitor.heartbeat_error(Instant::now()).is_none());
    }

    #[test]
    fn disconnect_records_reason() {
        let mut monitor = monitor();
        monitor.on_connected(Instant::now());
        monitor.on_disconnected(Instant::now(), "websocket closed by peer");
        assert_eq!(monitor.state(), ConnectionState::Disconnected);
        assert_eq!(monitor.last_reason(), Some("websocket closed by peer"));
    }
}
