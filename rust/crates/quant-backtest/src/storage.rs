//! Replay adapter: load recorded [`EventEnvelope`] streams from a `quant-storage`
//! Parquet store.
//!
//! The backtest engine consumes `EventEnvelope` values in non-decreasing canonical
//! time. Recorded events live in the lossless `raw` layer of a [`quant_storage`]
//! store (`raw/venue=.../market_type=.../symbol=.../date=.../hour=.../*.parquet`,
//! one JSON envelope per row), so replaying them preserves every field exactly and
//! needs no inverse mapping from the standardized tables.
//!
//! The loader:
//!
//! 1. applies [`QueryFilter`] partition pruning and half-open `[start_ns, end_ns)`
//!    time bounds in `quant-storage`,
//! 2. de-duplicates events by deterministic `quant_storage::event_id` (identical to
//!    the writer's dedup key),
//! 3. sorts stably by canonical event timestamp (payload timestamp plus the
//!    optional per-symbol clock offset supplied by the caller).
//!
//! Events with the same canonical timestamp keep their storage order, which is
//! deterministic (files sorted by hive path, then row order). The engine still
//! validates every envelope, contract and monotonic timestamp, so a corrupt or
//! unsorted store fails loudly instead of silently dropping events.

use std::collections::BTreeSet;
use std::path::Path;

use quant_core::InstrumentId;
use quant_events::EventEnvelope;
use quant_storage::{event_id, ParquetStore, QueryFilter, StorageConfig};

use crate::engine::canonical_event_ts;
use crate::error::{BacktestError, Result};

/// Load raw-layer events from a `quant-storage` store and return them ordered by
/// canonical event timestamp (no clock offsets).
///
/// # Errors
///
/// - [`BacktestError::InvalidScenario`] when `root` does not exist.
/// - [`BacktestError::Storage`] when Parquet reading/decoding fails.
/// - [`BacktestError::Arithmetic`] when a timestamp plus clock offset overflows.
pub fn load_storage_envelopes(
    root: impl AsRef<Path>,
    filter: &QueryFilter,
) -> Result<Vec<EventEnvelope>> {
    load_storage_envelopes_with_offsets(root, filter, |_| 0)
}

/// Load, de-duplicate and canonically sort raw-layer events, adding
/// `offset_for(symbol)` nanoseconds to each event's venue timestamp.
pub(crate) fn load_storage_envelopes_with_offsets<F>(
    root: impl AsRef<Path>,
    filter: &QueryFilter,
    offset_for: F,
) -> Result<Vec<EventEnvelope>>
where
    F: Fn(&InstrumentId) -> i128,
{
    let root = root.as_ref();
    if !root.is_dir() {
        return Err(BacktestError::InvalidScenario(format!(
            "storage root {} does not exist or is not a directory",
            root.display()
        )));
    }
    // Reading only: skip the writer's dedup index scan and never create files.
    let store = ParquetStore::open(StorageConfig::new(root).with_dedup(false))?;
    let envelopes = store.read_raw_envelopes(filter)?;

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut keyed: Vec<(i128, usize, EventEnvelope)> = Vec::with_capacity(envelopes.len());
    for (index, envelope) in envelopes.into_iter().enumerate() {
        if !seen.insert(event_id(&envelope)) {
            continue;
        }
        let offset_ns = envelope.payload.symbol().map_or(0, &offset_for);
        let key_ns = canonical_event_ts(&envelope.payload, &envelope.timestamps, offset_ns)?;
        keyed.push((key_ns, index, envelope));
    }
    keyed.sort_by_key(|(key_ns, index, _)| (*key_ns, *index));
    Ok(keyed.into_iter().map(|(_, _, envelope)| envelope).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_storage::TableKind;

    #[test]
    fn missing_root_is_reported_as_invalid_scenario() {
        let error = load_storage_envelopes("/definitely/not/a/storage/root", &QueryFilter::new())
            .expect_err("must fail");
        assert!(matches!(error, BacktestError::InvalidScenario(_)));
    }

    #[test]
    fn empty_existing_root_loads_no_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let events = load_storage_envelopes(dir.path(), &QueryFilter::new()).expect("load");
        assert!(events.is_empty());
        // The reader must not create a raw layer.
        assert!(!dir.path().join(TableKind::Raw.layer_dir()).exists());
    }
}
