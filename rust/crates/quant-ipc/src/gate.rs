//! Signal gate: suppresses strategy signals when market data is incomplete.
//!
//! The gate consumes `MarketEvent` values (and IPC [`ReceivedEvent`]s, which
//! additionally carry transport sequence gaps) and answers whether signals for
//! an instrument are currently allowed.
//!
//! Rules:
//!
//! - `GapEvent` suspends signals for that instrument until a full
//!   `OrderBookSnapshot` (`is_snapshot = true`) arrives, matching the
//!   order-book contract "no signals until a fresh snapshot restores the book".
//! - `ConnectionStateEvent` with `Disconnected`, `Reconnecting`, `Degraded`
//!   or `Stale` suspends signals for its scope (`symbol = None` is global);
//!   `Connected` clears that connection suppression.
//! - A transport sequence gap (`ReceivedEvent::missing_before > 0`) suspends
//!   **all** signals with `TransportGap` until the consumer explicitly confirms
//!   resynchronisation via [`SignalGate::resume_after_resync`].
//! - With [`SignalGateConfig::fail_closed`], signals stay suspended until a
//!   `Connected` connection state has been observed in the relevant scope.

use std::collections::BTreeMap;

use quant_core::InstrumentId;
use quant_events::{ConnectionState, MarketEvent};
use serde::{Deserialize, Serialize};

use crate::transport::ReceivedEvent;

/// Why signals are currently suppressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SuppressionReason {
    /// A sequence gap invalidated the local order book; waiting for a snapshot.
    BookGap,
    /// The venue/transport connection is disconnected.
    Disconnected,
    /// The gateway is reconnecting.
    Reconnecting,
    /// The stream is degraded (e.g. stale/dropped messages reported upstream).
    Degraded,
    /// The stream is stale (heartbeat timeout).
    Stale,
    /// The IPC transport skipped events; a resync must be confirmed.
    TransportGap,
    /// Fail-closed mode: no `Connected` state has been observed yet.
    NoConnectionYet,
}

impl SuppressionReason {
    /// Convert a non-connected connection state into a suppression reason.
    #[must_use]
    pub const fn from_connection_state(state: ConnectionState) -> Option<Self> {
        match state {
            ConnectionState::Connected => None,
            ConnectionState::Disconnected => Some(Self::Disconnected),
            ConnectionState::Reconnecting => Some(Self::Reconnecting),
            ConnectionState::Degraded => Some(Self::Degraded),
            ConnectionState::Stale => Some(Self::Stale),
        }
    }

    /// Stable upper-case identifier used in logs and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BookGap => "BOOK_GAP",
            Self::Disconnected => "DISCONNECTED",
            Self::Reconnecting => "RECONNECTING",
            Self::Degraded => "DEGRADED",
            Self::Stale => "STALE",
            Self::TransportGap => "TRANSPORT_GAP",
            Self::NoConnectionYet => "NO_CONNECTION_YET",
        }
    }
}

/// Configuration of [`SignalGate`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalGateConfig {
    /// When `true`, signals are suppressed until a `Connected` state has been
    /// observed. When `false` (default), only observed adverse events suppress.
    pub fail_closed: bool,
}

impl SignalGateConfig {
    /// Fail-closed configuration: suppress until `Connected` is observed.
    #[must_use]
    pub const fn strict() -> Self {
        Self { fail_closed: true }
    }
}

/// Effective decision for one instrument at the time of the query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalDecision {
    /// Whether strategy signals may be emitted.
    pub allowed: bool,
    /// All active suppression reasons (empty when allowed).
    pub reasons: Vec<SuppressionReason>,
}

/// State change emitted by [`SignalGate`] methods.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GateTransition {
    /// A suppression reason became active.
    Suppressed {
        /// `None` means all instruments (global scope).
        symbol: Option<InstrumentId>,
        /// Reason that became active.
        reason: SuppressionReason,
    },
    /// A previously active suppression reason was cleared.
    Resumed {
        /// `None` means all instruments (global scope).
        symbol: Option<InstrumentId>,
        /// Reason that was cleared.
        cleared: SuppressionReason,
    },
    /// The IPC consumer observed missing transport sequence numbers.
    TransportGap {
        /// Number of skipped transport sequence numbers.
        missing: u64,
        /// First expected sequence number.
        expected_seq: u64,
        /// Sequence number actually received.
        received_seq: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SymbolGateState {
    gap: bool,
    connection: Option<ConnectionState>,
}

impl SymbolGateState {
    const fn is_default(&self) -> bool {
        !self.gap && self.connection.is_none()
    }
}

/// Per-instrument and global signal suppression state machine.
#[derive(Clone, Debug)]
pub struct SignalGate {
    config: SignalGateConfig,
    global_connection: Option<ConnectionState>,
    transport_gap: Option<u64>,
    symbols: BTreeMap<InstrumentId, SymbolGateState>,
    observed_events: u64,
}

impl Default for SignalGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalGate {
    /// Create a gate with default configuration (`fail_closed = false`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(SignalGateConfig::default())
    }

    /// Create a gate with explicit configuration.
    #[must_use]
    pub fn with_config(config: SignalGateConfig) -> Self {
        Self {
            config,
            global_connection: None,
            transport_gap: None,
            symbols: BTreeMap::new(),
            observed_events: 0,
        }
    }

    /// Current configuration.
    #[must_use]
    pub const fn config(&self) -> SignalGateConfig {
        self.config
    }

    /// Number of market events observed so far.
    #[must_use]
    pub const fn observed_events(&self) -> u64 {
        self.observed_events
    }

    /// Number of instruments currently tracked by the gate.
    #[must_use]
    pub fn tracked_symbols(&self) -> usize {
        self.symbols.len()
    }

    /// Whether a transport gap is currently outstanding.
    #[must_use]
    pub const fn transport_gap_outstanding(&self) -> bool {
        self.transport_gap.is_some()
    }

    /// Observe one market event and return the resulting state changes.
    pub fn observe(&mut self, event: &MarketEvent) -> Vec<GateTransition> {
        self.observed_events = self.observed_events.saturating_add(1);
        let mut transitions = Vec::new();
        match event {
            MarketEvent::Gap(gap) => {
                let state = self.symbols.entry(gap.symbol.clone()).or_default();
                if !state.gap {
                    state.gap = true;
                    transitions.push(GateTransition::Suppressed {
                        symbol: Some(gap.symbol.clone()),
                        reason: SuppressionReason::BookGap,
                    });
                }
            }
            MarketEvent::OrderBookSnapshot(snapshot) if snapshot.is_snapshot => {
                if let Some(state) = self.symbols.get_mut(&snapshot.symbol) {
                    if state.gap {
                        state.gap = false;
                        transitions.push(GateTransition::Resumed {
                            symbol: Some(snapshot.symbol.clone()),
                            cleared: SuppressionReason::BookGap,
                        });
                    }
                    if state.is_default() {
                        self.symbols.remove(&snapshot.symbol);
                    }
                }
            }
            MarketEvent::ConnectionState(connection) => {
                self.observe_connection(
                    connection.symbol.clone(),
                    connection.state,
                    &mut transitions,
                );
            }
            _ => {}
        }
        transitions
    }

    /// Observe an IPC event: first handle any transport sequence gap, then the
    /// wrapped market event.
    pub fn observe_received(&mut self, received: &ReceivedEvent) -> Vec<GateTransition> {
        let mut transitions = Vec::new();
        if received.missing_before > 0 {
            self.transport_gap = Some(received.missing_before);
            let expected_seq = received
                .transport_seq
                .saturating_sub(received.missing_before);
            transitions.push(GateTransition::TransportGap {
                missing: received.missing_before,
                expected_seq,
                received_seq: received.transport_seq,
            });
        }
        transitions.extend(self.observe(&received.envelope.payload));
        transitions
    }

    /// Confirm that downstream state has been resynchronised after a
    /// transport gap, clearing the global `TransportGap` suppression.
    pub fn resume_after_resync(&mut self) -> Vec<GateTransition> {
        match self.transport_gap.take() {
            Some(_) => vec![GateTransition::Resumed {
                symbol: None,
                cleared: SuppressionReason::TransportGap,
            }],
            None => Vec::new(),
        }
    }

    /// Effective signal decision for `symbol`.
    #[must_use]
    pub fn decision(&self, symbol: &InstrumentId) -> SignalDecision {
        let mut reasons = Vec::new();
        let mut push = |reason: SuppressionReason| {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        };

        if self.transport_gap.is_some() {
            push(SuppressionReason::TransportGap);
        }
        if let Some(state) = self.global_connection {
            if let Some(reason) = SuppressionReason::from_connection_state(state) {
                push(reason);
            }
        }
        let symbol_state = self.symbols.get(symbol);
        if let Some(state) = symbol_state {
            if state.gap {
                push(SuppressionReason::BookGap);
            }
            if let Some(state) = state.connection {
                if let Some(reason) = SuppressionReason::from_connection_state(state) {
                    push(reason);
                }
            }
        }
        let has_connection = self.global_connection == Some(ConnectionState::Connected)
            || symbol_state.and_then(|state| state.connection) == Some(ConnectionState::Connected);
        if self.config.fail_closed && !has_connection {
            push(SuppressionReason::NoConnectionYet);
        }

        SignalDecision {
            allowed: reasons.is_empty(),
            reasons,
        }
    }

    /// Whether signals are currently allowed for `symbol`.
    #[must_use]
    pub fn is_allowed(&self, symbol: &InstrumentId) -> bool {
        self.decision(symbol).allowed
    }

    /// Whether signals are currently suppressed for `symbol`.
    #[must_use]
    pub fn is_suppressed(&self, symbol: &InstrumentId) -> bool {
        !self.is_allowed(symbol)
    }

    fn observe_connection(
        &mut self,
        symbol: Option<InstrumentId>,
        state: ConnectionState,
        transitions: &mut Vec<GateTransition>,
    ) {
        match symbol {
            None => {
                if self.global_connection == Some(state) {
                    return;
                }
                let previous = self.global_connection.replace(state);
                match SuppressionReason::from_connection_state(state) {
                    Some(reason) => transitions.push(GateTransition::Suppressed {
                        symbol: None,
                        reason,
                    }),
                    None => {
                        if let Some(cleared) =
                            previous.and_then(SuppressionReason::from_connection_state)
                        {
                            transitions.push(GateTransition::Resumed {
                                symbol: None,
                                cleared,
                            });
                        } else if self.config.fail_closed && previous.is_none() {
                            transitions.push(GateTransition::Resumed {
                                symbol: None,
                                cleared: SuppressionReason::NoConnectionYet,
                            });
                        }
                    }
                }
            }
            Some(symbol) => {
                let entry = self.symbols.entry(symbol.clone()).or_default();
                if entry.connection == Some(state) {
                    return;
                }
                let previous = entry.connection.replace(state);
                match SuppressionReason::from_connection_state(state) {
                    Some(reason) => transitions.push(GateTransition::Suppressed {
                        symbol: Some(symbol),
                        reason,
                    }),
                    None => {
                        if let Some(cleared) =
                            previous.and_then(SuppressionReason::from_connection_state)
                        {
                            transitions.push(GateTransition::Resumed {
                                symbol: Some(symbol.clone()),
                                cleared,
                            });
                        }
                        if entry.is_default() {
                            self.symbols.remove(&symbol);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{connection_event, envelope, symbol, trade_event};

    fn gap_event(instrument: InstrumentId) -> MarketEvent {
        MarketEvent::Gap(quant_events::GapEvent {
            symbol: instrument,
            expected_sequence: 100,
            received_sequence: 105,
            missing_count: 5,
            detected_at: quant_core::TimestampNs::from_epoch_ms(1_700_000_000_000).unwrap(),
            action: quant_events::GapAction::InvalidateBookAndSuspendSignals,
        })
    }

    fn snapshot_event(instrument: InstrumentId, is_snapshot: bool) -> MarketEvent {
        let mut snapshot = quant_events::OrderBookSnapshot::new(
            instrument,
            quant_events::EventTimestamps::from_exchange_ms(1_700_000_000_000).unwrap(),
            vec![],
            vec![],
            Some(110),
        )
        .unwrap();
        snapshot.is_snapshot = is_snapshot;
        MarketEvent::OrderBookSnapshot(snapshot)
    }

    #[test]
    fn gap_suppresses_only_that_symbol_until_snapshot() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        let eth = crate::test_support::other_symbol();
        assert!(gate.is_allowed(&btc));

        let transitions = gate.observe(&gap_event(btc.clone()));
        assert_eq!(
            transitions,
            vec![GateTransition::Suppressed {
                symbol: Some(btc.clone()),
                reason: SuppressionReason::BookGap,
            }]
        );
        assert!(gate.is_suppressed(&btc));
        assert!(gate.is_allowed(&eth));
        assert_eq!(
            gate.decision(&btc).reasons,
            vec![SuppressionReason::BookGap]
        );

        // A non-snapshot delta does not clear the gap suppression.
        let transitions = gate.observe(&snapshot_event(btc.clone(), false));
        assert!(transitions.is_empty());
        assert!(gate.is_suppressed(&btc));

        let transitions = gate.observe(&snapshot_event(btc.clone(), true));
        assert_eq!(
            transitions,
            vec![GateTransition::Resumed {
                symbol: Some(btc.clone()),
                cleared: SuppressionReason::BookGap,
            }]
        );
        assert!(gate.is_allowed(&btc));
        assert_eq!(gate.tracked_symbols(), 0);
    }

    #[test]
    fn repeated_gap_does_not_emit_duplicate_transition() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        assert_eq!(gate.observe(&gap_event(btc.clone())).len(), 1);
        assert!(gate.observe(&gap_event(btc.clone())).is_empty());
        assert!(gate.is_suppressed(&btc));
    }

    #[test]
    fn global_connection_states_suppress_and_resume() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        let eth = crate::test_support::other_symbol();

        let transitions = gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Disconnected,
        )));
        assert_eq!(
            transitions,
            vec![GateTransition::Suppressed {
                symbol: None,
                reason: SuppressionReason::Disconnected,
            }]
        );
        assert!(gate.is_suppressed(&btc));
        assert!(gate.is_suppressed(&eth));

        // Reconnecting replaces the connection reason without duplicate resume.
        let transitions = gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Reconnecting,
        )));
        assert_eq!(
            transitions,
            vec![GateTransition::Suppressed {
                symbol: None,
                reason: SuppressionReason::Reconnecting,
            }]
        );
        assert_eq!(
            gate.decision(&btc).reasons,
            vec![SuppressionReason::Reconnecting]
        );

        let transitions = gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Connected,
        )));
        assert_eq!(
            transitions,
            vec![GateTransition::Resumed {
                symbol: None,
                cleared: SuppressionReason::Reconnecting,
            }]
        );
        assert!(gate.is_allowed(&btc));
    }

    #[test]
    fn symbol_connection_state_is_scoped() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        let eth = crate::test_support::other_symbol();
        let stale = MarketEvent::ConnectionState(quant_events::ConnectionStateEvent {
            symbol: Some(btc.clone()),
            timestamp: quant_events::EventTimestamps::capture_without_exchange_ts().unwrap(),
            state: ConnectionState::Stale,
            reason: Some("heartbeat timeout".into()),
        });
        gate.observe(&stale);
        assert!(gate.is_suppressed(&btc));
        assert!(gate.is_allowed(&eth));

        let connected = MarketEvent::ConnectionState(quant_events::ConnectionStateEvent {
            symbol: Some(btc.clone()),
            timestamp: quant_events::EventTimestamps::capture_without_exchange_ts().unwrap(),
            state: ConnectionState::Connected,
            reason: None,
        });
        gate.observe(&connected);
        assert!(gate.is_allowed(&btc));
    }

    #[test]
    fn transport_gap_suppresses_all_until_resync_confirmed() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        let eth = crate::test_support::other_symbol();
        let received = ReceivedEvent {
            transport_seq: 10,
            sent_unix_ns: 1,
            receive_unix_ns: 2,
            missing_before: 3,
            envelope: envelope(
                10,
                MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
            ),
        };
        let transitions = gate.observe_received(&received);
        assert_eq!(
            transitions,
            vec![GateTransition::TransportGap {
                missing: 3,
                expected_seq: 7,
                received_seq: 10,
            }]
        );
        assert!(gate.transport_gap_outstanding());
        assert_eq!(
            gate.decision(&btc).reasons,
            vec![SuppressionReason::TransportGap]
        );
        assert!(gate.is_suppressed(&eth));

        // Snapshots do not clear a transport-level gap automatically.
        gate.observe(&snapshot_event(btc.clone(), true));
        assert!(gate.is_suppressed(&btc));

        let transitions = gate.resume_after_resync();
        assert_eq!(
            transitions,
            vec![GateTransition::Resumed {
                symbol: None,
                cleared: SuppressionReason::TransportGap,
            }]
        );
        assert!(gate.is_allowed(&btc));
        assert!(gate.resume_after_resync().is_empty());
    }

    #[test]
    fn fail_closed_requires_connected_state() {
        let mut gate = SignalGate::with_config(SignalGateConfig::strict());
        let btc = symbol();
        assert_eq!(
            gate.decision(&btc),
            SignalDecision {
                allowed: false,
                reasons: vec![SuppressionReason::NoConnectionYet],
            }
        );
        gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Connected,
        )));
        assert!(gate.is_allowed(&btc));

        // A book gap still suppresses even when connected.
        gate.observe(&gap_event(btc.clone()));
        assert_eq!(
            gate.decision(&btc).reasons,
            vec![SuppressionReason::BookGap]
        );
        assert!(gate.is_suppressed(&btc));
    }

    #[test]
    fn combined_reasons_accumulate_without_duplicates() {
        let mut gate = SignalGate::new();
        let btc = symbol();
        gate.observe(&gap_event(btc.clone()));
        gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Degraded,
        )));
        let decision = gate.decision(&btc);
        assert!(!decision.allowed);
        assert_eq!(
            decision.reasons,
            vec![SuppressionReason::Degraded, SuppressionReason::BookGap]
        );

        // Snapshot clears only the book gap; degraded connection remains.
        gate.observe(&snapshot_event(btc.clone(), true));
        assert_eq!(
            gate.decision(&btc).reasons,
            vec![SuppressionReason::Degraded]
        );

        // Connection recovery resumes signals.
        gate.observe(&MarketEvent::ConnectionState(connection_event(
            ConnectionState::Connected,
        )));
        assert!(gate.is_allowed(&btc));
        assert_eq!(gate.observed_events(), 4);
        assert_eq!(gate.config(), SignalGateConfig::default());
        assert_eq!(SuppressionReason::BookGap.as_str(), "BOOK_GAP");
        assert_eq!(
            SuppressionReason::from_connection_state(ConnectionState::Connected),
            None
        );
        // Trade events do not affect the gate.
        assert!(gate.observe(&trade_event()).is_empty());
        let _ = envelope(
            1,
            MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
        );
    }
}
