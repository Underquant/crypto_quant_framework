//! Binary wire framing and `EventEnvelope` codec.
//!
//! Frame layout (little-endian):
//!
//! | offset | size | field |
//! | --- | --- | --- |
//! | 0 | 4 | magic `QIPC` |
//! | 4 | 1 | version (`1`) |
//! | 5 | 1 | frame kind (`0` = event) |
//! | 6 | 2 | reserved flags (`0`) |
//! | 8 | 8 | transport sequence number (starts at 1, monotonic per producer) |
//! | 16 | 8 | producer wall-clock send time (Unix epoch nanoseconds) |
//! | 24 | 4 | payload length in bytes |
//! | 28 | N | MessagePack-encoded `EventEnvelope` (rmp-serde) |
//!
//! The transport sequence is allocated **before** a send attempt: a producer
//! drop consumes a sequence number, so the consumer observes a gap rather
//! than silent loss.

use std::time::{SystemTime, UNIX_EPOCH};

use quant_events::{EventEnvelope, EventTimestamps, MarketEvent, TimestampNs};

use crate::error::{IpcError, Result};

/// Frame magic bytes.
pub const FRAME_MAGIC: [u8; 4] = *b"QIPC";
/// Wire frame version.
pub const FRAME_VERSION: u8 = 1;
/// Frame kind for a market event.
pub const FRAME_KIND_EVENT: u8 = 0;
/// Fixed header length in bytes.
pub const FRAME_HEADER_LEN: usize = 28;

/// Decoded transport frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// Frame kind (currently only [`FRAME_KIND_EVENT`]).
    pub kind: u8,
    /// Reserved flags (must be zero in v1).
    pub flags: u16,
    /// Transport-level monotonic sequence number.
    pub transport_seq: u64,
    /// Producer wall-clock send timestamp (Unix epoch nanoseconds).
    pub sent_unix_ns: u64,
    /// Encoded payload length.
    pub payload_len: u32,
}

impl FrameHeader {
    /// Encode the header into the wire layout.
    #[must_use]
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&FRAME_MAGIC);
        out[4] = FRAME_VERSION;
        out[5] = self.kind;
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.transport_seq.to_le_bytes());
        out[16..24].copy_from_slice(&self.sent_unix_ns.to_le_bytes());
        out[24..28].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    /// Decode and validate a wire header, enforcing `max_frame_bytes`.
    pub fn decode(bytes: &[u8], max_frame_bytes: usize) -> Result<Self> {
        if bytes.len() < FRAME_HEADER_LEN {
            return Err(IpcError::Protocol(format!(
                "frame header truncated: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != FRAME_MAGIC {
            return Err(IpcError::Protocol("invalid frame magic".into()));
        }
        if bytes[4] != FRAME_VERSION {
            return Err(IpcError::Protocol(format!(
                "unsupported frame version {}",
                bytes[4]
            )));
        }
        let kind = bytes[5];
        if kind != FRAME_KIND_EVENT {
            return Err(IpcError::Protocol(format!("unknown frame kind {kind}")));
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        if flags != 0 {
            return Err(IpcError::Protocol(format!(
                "reserved frame flags must be zero, got {flags:#06x}"
            )));
        }
        let mut seq_bytes = [0u8; 8];
        seq_bytes.copy_from_slice(&bytes[8..16]);
        let transport_seq = u64::from_le_bytes(seq_bytes);
        if transport_seq == 0 {
            return Err(IpcError::Protocol("transport sequence starts at 1".into()));
        }
        let mut ts_bytes = [0u8; 8];
        ts_bytes.copy_from_slice(&bytes[16..24]);
        let sent_unix_ns = u64::from_le_bytes(ts_bytes);
        let payload_len = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]) as usize;
        if payload_len == 0 {
            return Err(IpcError::Protocol("empty frame payload".into()));
        }
        if payload_len > max_frame_bytes {
            return Err(IpcError::FrameTooLarge {
                size: payload_len,
                max: max_frame_bytes,
            });
        }
        Ok(Self {
            kind,
            flags,
            transport_seq,
            sent_unix_ns,
            payload_len: u32::try_from(payload_len).unwrap_or(u32::MAX),
        })
    }
}

/// Encode an `EventEnvelope` into payload bytes (MessagePack via `rmp-serde`).
pub fn encode_envelope(envelope: &EventEnvelope, max_frame_bytes: usize) -> Result<Vec<u8>> {
    envelope.validate()?;
    let payload =
        rmp_serde::to_vec_named(envelope).map_err(|error| IpcError::Encode(error.to_string()))?;
    if payload.len() > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            size: payload.len(),
            max: max_frame_bytes,
        });
    }
    if payload.is_empty() {
        return Err(IpcError::Encode("encoded payload is empty".into()));
    }
    Ok(payload)
}

/// Decode payload bytes back into a validated `EventEnvelope`.
pub fn decode_envelope(payload: &[u8], max_frame_bytes: usize) -> Result<EventEnvelope> {
    if payload.len() > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            size: payload.len(),
            max: max_frame_bytes,
        });
    }
    let envelope: EventEnvelope =
        rmp_serde::from_slice(payload).map_err(|error| IpcError::Decode(error.to_string()))?;
    envelope.validate()?;
    Ok(envelope)
}

/// Encode a complete wire frame (`header || payload`).
pub fn encode_frame(
    transport_seq: u64,
    sent_unix_ns: u64,
    envelope: &EventEnvelope,
    max_frame_bytes: usize,
) -> Result<Vec<u8>> {
    let payload = encode_envelope(envelope, max_frame_bytes)?;
    let header = FrameHeader {
        kind: FRAME_KIND_EVENT,
        flags: 0,
        transport_seq,
        sent_unix_ns,
        payload_len: u32::try_from(payload.len())
            .map_err(|_| IpcError::Encode("payload length exceeds u32".into()))?,
    };
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&header.encode());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decoded wire frame.
#[derive(Debug)]
pub struct WireFrame {
    /// Decoded header.
    pub header: FrameHeader,
    /// Validated event envelope.
    pub envelope: EventEnvelope,
}

/// Decode a complete wire frame and validate its header and envelope.
pub fn decode_frame(bytes: &[u8], max_frame_bytes: usize) -> Result<(FrameHeader, EventEnvelope)> {
    let header = FrameHeader::decode(bytes, max_frame_bytes)?;
    let payload = &bytes[FRAME_HEADER_LEN..];
    if payload.len() != header.payload_len as usize {
        return Err(IpcError::Protocol(format!(
            "frame payload length mismatch: header says {}, got {}",
            header.payload_len,
            payload.len()
        )));
    }
    let envelope = decode_envelope(payload, max_frame_bytes)?;
    Ok((header, envelope))
}

/// Construct an `EventEnvelope` for a `MarketEvent`.
///
/// Uses the event's own timestamps when present; `Candle` and `Gap` events do
/// not carry envelope timestamps, so the local clock is captured for them.
pub fn envelope_from_event(sequence: u64, event: MarketEvent) -> Result<EventEnvelope> {
    let timestamps = match event.timestamps() {
        Some(stamps) => *stamps,
        None => EventTimestamps::capture_without_exchange_ts()?,
    };
    Ok(EventEnvelope::new(sequence, timestamps, event)?)
}

/// Unix epoch nanoseconds now (0 if the clock predates the epoch).
#[must_use]
pub fn unix_ns_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Convert Unix epoch nanoseconds to `TimestampNs` for event metadata.
#[must_use]
pub fn timestamp_from_unix_ns(unix_ns: u64) -> TimestampNs {
    TimestampNs::from_epoch_ns(i128::from(unix_ns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{InstrumentId, MarketType, VenueId};
    use quant_events::{
        ConnectionState, ConnectionStateEvent, OrderBookLevel, OrderBookSnapshot, Price, Quantity,
    };

    fn symbol() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("symbol")
    }

    fn trade_event() -> MarketEvent {
        use quant_events::{TickSide, TradeTick};
        MarketEvent::TradeTick(TradeTick {
            symbol: symbol(),
            timestamp: EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("stamps"),
            price: Price::from_str_exact("42000.00").expect("price"),
            quantity: Quantity::from_str_exact("0.5").expect("qty"),
            side: TickSide::Buy,
            trade_id: "7".to_owned(),
        })
    }

    #[test]
    fn header_roundtrips_and_validates() {
        let header = FrameHeader {
            kind: FRAME_KIND_EVENT,
            flags: 0,
            transport_seq: 9,
            sent_unix_ns: 123,
            payload_len: 77,
        };
        let encoded = header.encode();
        assert_eq!(FrameHeader::decode(&encoded, 1024).expect("decode"), header);

        let mut bad_magic = encoded;
        bad_magic[0] = b'X';
        assert!(matches!(
            FrameHeader::decode(&bad_magic, 1024),
            Err(IpcError::Protocol(_))
        ));

        let oversized = FrameHeader {
            payload_len: 2048,
            ..header
        }
        .encode();
        assert!(matches!(
            FrameHeader::decode(&oversized, 1024),
            Err(IpcError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn envelope_roundtrips_through_frame() {
        let envelope = EventEnvelope::new(
            1,
            EventTimestamps::from_exchange_ms(1_700_000_000_000).unwrap(),
            trade_event(),
        )
        .expect("envelope");
        let frame = encode_frame(1, 1234, &envelope, 4096).expect("encode");
        assert_eq!(&frame[0..4], b"QIPC");
        let (header, decoded) = decode_frame(&frame, 4096).expect("decode");
        assert_eq!(header.transport_seq, 1);
        assert_eq!(header.sent_unix_ns, 1234);
        assert_eq!(decoded, envelope);
    }

    #[test]
    fn oversized_payload_and_corrupt_payload_are_rejected() {
        let envelope = EventEnvelope::new(
            1,
            EventTimestamps::capture_without_exchange_ts().expect("stamps"),
            MarketEvent::ConnectionState(ConnectionStateEvent {
                symbol: None,
                timestamp: EventTimestamps::capture_without_exchange_ts().expect("stamps"),
                state: ConnectionState::Connected,
                reason: None,
            }),
        )
        .expect("envelope");
        assert!(matches!(
            encode_envelope(&envelope, 1),
            Err(IpcError::FrameTooLarge { .. })
        ));

        let mut frame = encode_frame(1, 0, &envelope, 4096).expect("encode");
        let last = frame.len() - 1;
        frame[last] ^= 0xff;
        let decode = decode_frame(&frame, 4096);
        assert!(decode.is_err());
    }

    #[test]
    fn invalid_envelope_fails_validation_before_send() {
        let invalid = EventEnvelope {
            schema_version: 999,
            sequence: 1,
            timestamps: EventTimestamps::capture_without_exchange_ts().expect("stamps"),
            payload: trade_event(),
        };
        assert!(matches!(
            encode_envelope(&invalid, 4096),
            Err(IpcError::InvalidEvent(_))
        ));
    }

    #[test]
    fn envelope_from_event_captures_timestamps_for_candle() {
        let event = MarketEvent::Candle(quant_events::Candle {
            symbol: symbol(),
            open_time: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("open"),
            close_time: TimestampNs::from_epoch_ms(1_700_000_060_000).expect("close"),
            interval: "1m".to_owned(),
            open: Price::from_str_exact("42000.00").expect("open"),
            high: Price::from_str_exact("42100.00").expect("high"),
            low: Price::from_str_exact("41900.00").expect("low"),
            close: Price::from_str_exact("42050.00").expect("close"),
            volume: Quantity::from_str_exact("10").expect("volume"),
            quote_volume: None,
            trade_count: Some(3),
            is_closed: true,
        });
        let envelope = envelope_from_event(3, event).expect("envelope");
        assert_eq!(envelope.sequence, 3);
        envelope.validate().expect("valid");
    }

    #[test]
    fn snapshot_frame_roundtrips() {
        let snapshot = OrderBookSnapshot::new(
            symbol(),
            EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("stamps"),
            vec![OrderBookLevel::new(
                Price::from_str_exact("100").expect("price"),
                Quantity::from_str_exact("2").expect("qty"),
            )],
            vec![OrderBookLevel::new(
                Price::from_str_exact("101").expect("price"),
                Quantity::from_str_exact("3").expect("qty"),
            )],
            Some(10),
        )
        .expect("snapshot");
        let envelope = EventEnvelope::new(
            2,
            snapshot.timestamp,
            MarketEvent::OrderBookSnapshot(snapshot),
        )
        .expect("envelope");
        let frame = encode_frame(2, 55, &envelope, 4096).expect("encode");
        let (header, decoded) = decode_frame(&frame, 4096).expect("decode");
        assert_eq!(header.transport_seq, 2);
        assert_eq!(decoded, envelope);
    }

    #[test]
    fn timestamp_conversion_is_zero_for_zero() {
        assert_eq!(timestamp_from_unix_ns(0).epoch_ns(), 0);
        assert_eq!(
            timestamp_from_unix_ns(1_700_000_000_000_000_000).epoch_ns(),
            1_700_000_000_000_000_000
        );
    }
}
