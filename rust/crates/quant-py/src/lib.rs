//! PyO3 bindings (`crypto_quant_core`) exposing the Rust core to Python.
//!
//! Exact decimals cross the boundary only as Python `Decimal`/`str`/`int`
//! converted through decimal strings; Python `float` is rejected explicitly.
//! Timestamps are exposed in nanoseconds with an explicit `epoch_ms()` method
//! that refuses sub-millisecond truncation.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use pyo3::basic::CompareOp;
use pyo3::create_exception;
use pyo3::exceptions::{PyArithmeticError, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyFloat, PyString, PyType};
use rust_decimal::Decimal;
use tracing::debug;

use quant_core::{
    decimal_from_str, monotonic_now_ns, ContractSpec, EventTimestamps, FundingSchedule,
    InstrumentId, MarginMode, MarketType, Order, OrderSide, OrderStatus, OrderType,
    PerpetualDetails, PrecisionRule, PrecisionSpec, Price, QuantError, Quantity, RiskParamSource,
    TimeInForce, TimestampNs, VenueId, NS_PER_MS, SCHEMA_VERSION,
};
use quant_events::{
    Candle, ConnectionState, ConnectionStateEvent, FundingEvent, GapAction, GapEvent,
    OrderBookDelta, OrderBookLevel, OrderBookSnapshot, TickSide, TradeTick,
};
use quant_orderbook::{
    ApplyOutcome, L2OrderBook, SequenceOutcome, SequencePolicy, SequenceValidator,
};

// Core invariant errors subclass the matching Python built-in so legacy
// `except ValueError` handlers keep working while preserving typed variants.
create_exception!(crypto_quant_core, InvalidDecimalError, PyValueError);
create_exception!(crypto_quant_core, InvalidPrecisionError, PyValueError);
create_exception!(crypto_quant_core, InvalidTimestampError, PyValueError);
create_exception!(
    crypto_quant_core,
    SubMillisecondPrecisionError,
    PyValueError
);
create_exception!(crypto_quant_core, InvalidContractSpecError, PyValueError);
create_exception!(crypto_quant_core, InvalidEventError, PyValueError);
create_exception!(
    crypto_quant_core,
    UnsupportedSchemaVersionError,
    PyValueError
);
create_exception!(crypto_quant_core, SerializationError, PyRuntimeError);
create_exception!(crypto_quant_core, QuantArithmeticError, PyArithmeticError);

/// Python exception classes shared with the existing codebase, so `except` on
/// `exchange_interface.errors.*` and `core.order.InvalidOrderTransitionError`
/// catches exceptions raised by Rust bindings.
struct PythonErrors {
    exchange_error: Py<PyType>,
    network_error: Py<PyType>,
    authentication_error: Py<PyType>,
    rate_limit_error: Py<PyType>,
    insufficient_balance_error: Py<PyType>,
    order_not_found_error: Py<PyType>,
    invalid_symbol_error: Py<PyType>,
    invalid_order_params_error: Py<PyType>,
    exchange_timeout_error: Py<PyType>,
    invalid_order_transition_error: Py<PyType>,
    sequence_gap_error: Py<PyType>,
    snapshot_required_error: Py<PyType>,
}

impl PythonErrors {
    fn load(py: Python<'_>) -> PyResult<Self> {
        fn class_attr(module: &Bound<'_, PyModule>, name: &str) -> PyResult<Py<PyType>> {
            Ok(module.getattr(name)?.extract::<Py<PyType>>()?)
        }

        let exchange = py.import("exchange_interface.errors")?;
        let order = py.import("core.order")?;
        let exchange_error = class_attr(&exchange, "ExchangeError")?;

        let custom_subclass = |name: &str| -> PyResult<Py<PyType>> {
            let cls = py
                .import("types")?
                .getattr("new_class")?
                .call1((name, (exchange_error.bind(py).clone(),)))?;
            cls.setattr("__module__", "crypto_quant_core")?;
            Ok(cls.extract::<Py<PyType>>()?)
        };

        Ok(Self {
            network_error: class_attr(&exchange, "NetworkError")?,
            authentication_error: class_attr(&exchange, "AuthenticationError")?,
            rate_limit_error: class_attr(&exchange, "RateLimitError")?,
            insufficient_balance_error: class_attr(&exchange, "InsufficientBalanceError")?,
            order_not_found_error: class_attr(&exchange, "OrderNotFoundError")?,
            invalid_symbol_error: class_attr(&exchange, "InvalidSymbolError")?,
            invalid_order_params_error: class_attr(&exchange, "InvalidOrderParamsError")?,
            exchange_timeout_error: class_attr(&exchange, "ExchangeTimeoutError")?,
            invalid_order_transition_error: class_attr(&order, "InvalidOrderTransitionError")?,
            sequence_gap_error: custom_subclass("SequenceGapError")?,
            snapshot_required_error: custom_subclass("SnapshotRequiredError")?,
            exchange_error,
        })
    }

    fn add_to_module(&self, py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
        let entries: [(&str, &Py<PyType>); 12] = [
            ("ExchangeError", &self.exchange_error),
            ("NetworkError", &self.network_error),
            ("AuthenticationError", &self.authentication_error),
            ("RateLimitError", &self.rate_limit_error),
            ("InsufficientBalanceError", &self.insufficient_balance_error),
            ("OrderNotFoundError", &self.order_not_found_error),
            ("InvalidSymbolError", &self.invalid_symbol_error),
            ("InvalidOrderParamsError", &self.invalid_order_params_error),
            ("ExchangeTimeoutError", &self.exchange_timeout_error),
            (
                "InvalidOrderTransitionError",
                &self.invalid_order_transition_error,
            ),
            ("SequenceGapError", &self.sequence_gap_error),
            ("SnapshotRequiredError", &self.snapshot_required_error),
        ];
        for (name, cls) in entries {
            m.add(name, cls.bind(py).clone())?;
        }
        Ok(())
    }
}

static PYTHON_ERRORS: PyOnceLock<PythonErrors> = PyOnceLock::new();

fn from_python_exception(pick: fn(&PythonErrors) -> &Py<PyType>, msg: String) -> PyErr {
    Python::attach(
        |py| match PYTHON_ERRORS.get_or_try_init(py, || PythonErrors::load(py)) {
            Ok(errors) => PyErr::from_type(pick(errors).bind(py).clone(), (msg,)),
            Err(load_err) => load_err,
        },
    )
}

fn to_py_err(err: QuantError) -> PyErr {
    let msg = err.to_string();
    match err {
        QuantError::InvalidSymbol(_) | QuantError::InvalidVenue(_) => {
            from_python_exception(|e| &e.invalid_symbol_error, msg)
        }
        QuantError::InvalidDecimal(_) => InvalidDecimalError::new_err(msg),
        QuantError::InvalidPrecision(_) => InvalidPrecisionError::new_err(msg),
        QuantError::InvalidTimestamp(_) => InvalidTimestampError::new_err(msg),
        QuantError::SubMillisecondPrecision(_) => SubMillisecondPrecisionError::new_err(msg),
        QuantError::InvalidContractSpec(_) => InvalidContractSpecError::new_err(msg),
        QuantError::InvalidOrderTransition { .. } => {
            from_python_exception(|e| &e.invalid_order_transition_error, msg)
        }
        QuantError::InvalidOrder(_) => {
            from_python_exception(|e| &e.invalid_order_params_error, msg)
        }
        QuantError::InvalidEvent(_) => InvalidEventError::new_err(msg),
        QuantError::UnsupportedSchemaVersion(_) => UnsupportedSchemaVersionError::new_err(msg),
        QuantError::SequenceGap { .. } => from_python_exception(|e| &e.sequence_gap_error, msg),
        QuantError::SnapshotRequired => from_python_exception(|e| &e.snapshot_required_error, msg),
        QuantError::Serialization(_) => SerializationError::new_err(msg),
        QuantError::Arithmetic(_) => QuantArithmeticError::new_err(msg),
    }
}

/// Allow uppercase exchange labels from Python `Symbol` while rejecting delimiters.
fn venue_from_python(exchange: &str) -> PyResult<VenueId> {
    VenueId::from_boundary(exchange.to_owned()).map_err(to_py_err)
}

fn get_attr_or_item<'py>(obj: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    if let Ok(value) = obj.getattr(name) {
        return Ok(value);
    }
    obj.get_item(name)
}

fn py_to_decimal(obj: &Bound<'_, PyAny>) -> PyResult<Decimal> {
    if obj.is_instance_of::<PyFloat>() {
        return Err(PyTypeError::new_err(
            "float is forbidden for exact decimal values; pass Decimal or str",
        ));
    }
    let text: String = obj.str()?.extract()?;
    decimal_from_str(&text).map_err(to_py_err)
}

fn opt_decimal(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Decimal>> {
    obj.map(py_to_decimal).transpose()
}

fn dec_str(value: Decimal) -> String {
    value.to_string()
}

macro_rules! py_enum {
    ($name:ident, $inner:ty, { $($variant:ident => $pyvariant:ident => $pyalias:ident => $value:literal),+ $(,)? }) => {
        #[pyclass(module = "crypto_quant_core", eq, from_py_object)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($pyvariant),+
        }

        #[pymethods]
        impl $name {
            #[getter]
            fn value(&self) -> &'static str {
                match self {
                    $( Self::$pyvariant => $value ),+
                }
            }

            $(
                #[allow(non_snake_case)]
                #[classattr]
                fn $pyalias() -> Self {
                    Self::$pyvariant
                }
            )+

            fn __str__(&self) -> &'static str {
                self.value()
            }

            fn __repr__(&self) -> String {
                format!("{}({:?})", stringify!($name), self.value())
            }
        }

        impl From<$name> for $inner {
            fn from(value: $name) -> Self {
                match value {
                    $( $name::$pyvariant => <$inner>::$variant ),+
                }
            }
        }

        impl From<$inner> for $name {
            fn from(value: $inner) -> Self {
                match value {
                    $( <$inner>::$variant => $name::$pyvariant ),+
                }
            }
        }
    };
}

py_enum!(PyMarketType, MarketType, {
    Spot => Spot => SPOT => "SPOT",
    LinearPerpetual => LinearPerpetual => LINEAR_PERPETUAL => "LINEAR_PERPETUAL",
});

py_enum!(PyMarginMode, MarginMode, {
    Cross => Cross => CROSS => "CROSS",
    Isolated => Isolated => ISOLATED => "ISOLATED",
});

py_enum!(PyRiskParamSource, RiskParamSource, {
    Placeholder => Placeholder => PLACEHOLDER => "PLACEHOLDER",
    VenueTier => VenueTier => VENUE_TIER => "VENUE_TIER",
    Realtime => Realtime => REALTIME => "REALTIME",
});

py_enum!(PyOrderSide, OrderSide, {
    Buy => Buy => BUY => "BUY",
    Sell => Sell => SELL => "SELL",
});

py_enum!(PyOrderType, OrderType, {
    Market => Market => MARKET => "MARKET",
    Limit => Limit => LIMIT => "LIMIT",
});

py_enum!(PyTimeInForce, TimeInForce, {
    Gtc => Gtc => GTC => "GTC",
    Ioc => Ioc => IOC => "IOC",
    Fok => Fok => FOK => "FOK",
});

py_enum!(PyOrderStatus, OrderStatus, {
    New => New => NEW => "NEW",
    PartiallyFilled => PartiallyFilled => PARTIALLY_FILLED => "PARTIALLY_FILLED",
    Filled => Filled => FILLED => "FILLED",
    Canceled => Canceled => CANCELED => "CANCELED",
    Rejected => Rejected => REJECTED => "REJECTED",
    Expired => Expired => EXPIRED => "EXPIRED",
});

py_enum!(PyTickSide, TickSide, {
    Buy => Buy => BUY => "BUY",
    Sell => Sell => SELL => "SELL",
});

py_enum!(PyConnectionState, ConnectionState, {
    Connected => Connected => CONNECTED => "CONNECTED",
    Disconnected => Disconnected => DISCONNECTED => "DISCONNECTED",
    Reconnecting => Reconnecting => RECONNECTING => "RECONNECTING",
    Degraded => Degraded => DEGRADED => "DEGRADED",
    Stale => Stale => STALE => "STALE",
});

py_enum!(PyGapAction, GapAction, {
    InvalidateBookAndSuspendSignals => InvalidateBookAndSuspendSignals => INVALIDATE_BOOK_AND_SUSPEND_SIGNALS => "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS",
});

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyInstrumentId {
    inner: InstrumentId,
}

#[pymethods]
impl PyInstrumentId {
    #[new]
    fn new(
        venue: &str,
        base: &str,
        quote: &str,
        market_type: PyMarketType,
        native_symbol: &str,
    ) -> PyResult<Self> {
        let inner = InstrumentId::new(
            venue_from_python(venue)?,
            base,
            quote,
            market_type.into(),
            native_symbol,
        )
        .map_err(to_py_err)?;
        Ok(Self { inner })
    }

    /// Lossless conversion from a Python `core.symbol.Symbol` (or mapping with
    /// the same fields), including uppercase `exchange` and native symbol
    /// spellings such as `BTC-USD-PERP`.
    #[staticmethod]
    fn from_symbol(symbol: &Bound<'_, PyAny>) -> PyResult<Self> {
        let exchange: String = get_attr_or_item(symbol, "exchange")?.extract()?;
        let base: String = get_attr_or_item(symbol, "base")?.extract()?;
        let quote: String = get_attr_or_item(symbol, "quote")?.extract()?;
        let native_symbol: String = get_attr_or_item(symbol, "native_symbol")?.extract()?;
        let market_type_obj = get_attr_or_item(symbol, "market_type")?;
        let market_type_str: String = if market_type_obj.is_instance_of::<PyString>() {
            market_type_obj.extract()?
        } else {
            market_type_obj.getattr("value")?.extract()?
        };
        let market_type = match market_type_str.as_str() {
            "SPOT" => PyMarketType::Spot,
            "LINEAR_PERPETUAL" => PyMarketType::LinearPerpetual,
            other => {
                return Err(to_py_err(QuantError::InvalidSymbol(format!(
                    "unknown market type {other:?}"
                ))))
            }
        };
        let inner = InstrumentId::new(
            venue_from_python(&exchange)?,
            base,
            quote,
            market_type.into(),
            native_symbol,
        )
        .map_err(to_py_err)?;
        Ok(Self { inner })
    }

    /// Construct a real `core.symbol.Symbol` with all five fields preserved.
    fn symbol(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let module = py.import("core.symbol")?;
        let market_type = module
            .getattr("MarketType")?
            .call1((self.inner.market_type.as_str(),))?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("exchange", self.inner.venue.as_str())?;
        kwargs.set_item("base", &self.inner.base)?;
        kwargs.set_item("quote", &self.inner.quote)?;
        kwargs.set_item("market_type", market_type)?;
        kwargs.set_item("native_symbol", &self.inner.native_symbol)?;
        Ok(module.getattr("Symbol")?.call((), Some(&kwargs))?.unbind())
    }

    /// Alias of `symbol()` for explicit round-trip call sites.
    fn to_symbol(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.symbol(py)
    }

    #[getter]
    fn venue(&self) -> &str {
        self.inner.venue.as_str()
    }

    #[getter]
    fn base(&self) -> &str {
        &self.inner.base
    }

    #[getter]
    fn quote(&self) -> &str {
        &self.inner.quote
    }

    #[getter]
    fn market_type(&self) -> PyMarketType {
        self.inner.market_type.into()
    }

    #[getter]
    fn native_symbol(&self) -> &str {
        &self.inner.native_symbol
    }

    #[getter]
    fn canonical(&self) -> String {
        self.inner.canonical()
    }

    fn __str__(&self) -> String {
        self.inner.canonical()
    }

    fn __repr__(&self) -> String {
        format!("InstrumentId({})", self.inner.canonical())
    }

    fn __hash__(&self) -> isize {
        let mut hasher = DefaultHasher::new();
        self.inner.canonical().hash(&mut hasher);
        hasher.finish() as isize
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<Py<PyAny>> {
        let other = other.extract::<PyInstrumentId>().ok();
        Python::attach(|py| match op {
            CompareOp::Eq => Ok((other.as_ref() == Some(self))
                .into_pyobject(py)?
                .to_owned()
                .into_any()
                .unbind()),
            CompareOp::Ne => Ok((other.as_ref() != Some(self))
                .into_pyobject(py)?
                .to_owned()
                .into_any()
                .unbind()),
            _ => Ok(py.NotImplemented()),
        })
    }
}

#[pyclass(eq, from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PyTimestampNs {
    inner: TimestampNs,
}

impl PyTimestampNs {
    fn wrap(inner: TimestampNs) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyTimestampNs {
    #[staticmethod]
    fn from_epoch_ns(epoch_ns: i128) -> Self {
        Self::wrap(TimestampNs::from_epoch_ns(epoch_ns))
    }

    #[staticmethod]
    fn from_epoch_ms(epoch_ms: i64) -> PyResult<Self> {
        Ok(Self::wrap(
            TimestampNs::from_epoch_ms(epoch_ms).map_err(to_py_err)?,
        ))
    }

    #[staticmethod]
    fn from_rfc3339(value: &str) -> PyResult<Self> {
        Ok(Self::wrap(
            TimestampNs::from_rfc3339(value).map_err(to_py_err)?,
        ))
    }

    #[staticmethod]
    fn now_utc() -> PyResult<Self> {
        Ok(Self::wrap(TimestampNs::now_utc().map_err(to_py_err)?))
    }

    #[getter]
    fn epoch_ns(&self) -> i128 {
        self.inner.epoch_ns()
    }

    /// Lossless only: raises `SubMillisecondPrecisionError` (a `ValueError`)
    /// when sub-millisecond precision would be lost. Never truncates.
    fn epoch_ms(&self) -> PyResult<i64> {
        self.inner.epoch_ms().map_err(to_py_err)
    }

    /// Explicit marker for nanosecond values that cannot narrow to `epoch_ms`.
    #[getter]
    fn has_submillisecond_precision(&self) -> bool {
        self.inner.epoch_ns() % NS_PER_MS != 0
    }

    #[allow(clippy::wrong_self_convention)]
    fn to_rfc3339(&self) -> PyResult<String> {
        self.inner.to_rfc3339().map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        format!("TimestampNs({})", self.inner.epoch_ns())
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Copy, Debug)]
pub struct PyEventTimestamps {
    inner: EventTimestamps,
}

impl PyEventTimestamps {
    fn wrap(inner: EventTimestamps) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyEventTimestamps {
    /// Construct explicitly from the four time bases and validate immediately.
    ///
    /// When `receive_ts_ns` / `processing_ts_ns` are omitted they are captured
    /// separately with `TimestampNs::now_utc()` rather than aliasing one clock
    /// onto the other; pass both explicitly for deterministic parity tests.
    #[new]
    #[pyo3(signature = (exchange_ts_ns=None, receive_ts_ns=None, processing_ts_ns=None, monotonic_ns=None))]
    fn new(
        exchange_ts_ns: Option<PyTimestampNs>,
        receive_ts_ns: Option<PyTimestampNs>,
        processing_ts_ns: Option<PyTimestampNs>,
        monotonic_ns: Option<u128>,
    ) -> PyResult<Self> {
        let receive = receive_ts_ns.map_or_else(
            || TimestampNs::now_utc().map_err(to_py_err),
            |t| Ok(t.inner),
        )?;
        let processing = processing_ts_ns.map_or_else(
            || TimestampNs::now_utc().map_err(to_py_err),
            |t| Ok(t.inner),
        )?;
        let inner = EventTimestamps::new(
            exchange_ts_ns.map(|t| t.inner),
            receive,
            processing,
            monotonic_ns.unwrap_or_else(monotonic_now_ns),
        );
        inner.validate().map_err(to_py_err)?;
        Ok(Self::wrap(inner))
    }

    /// Explicit four-basis constructor; no implicit clock capture or aliasing.
    #[staticmethod]
    fn from_bases(
        exchange_ts_ns: Option<PyTimestampNs>,
        receive_ts_ns: PyTimestampNs,
        processing_ts_ns: PyTimestampNs,
        monotonic_ns: u128,
    ) -> PyResult<Self> {
        let inner = EventTimestamps::new(
            exchange_ts_ns.map(|t| t.inner),
            receive_ts_ns.inner,
            processing_ts_ns.inner,
            monotonic_ns,
        );
        inner.validate().map_err(to_py_err)?;
        Ok(Self::wrap(inner))
    }

    /// Bridge a legacy Python `Timestamp(epoch_ms)` to nanoseconds (x1_000_000).
    ///
    /// Unlike Rust `EventTimestamps::from_exchange_ms`, this does not assign
    /// `processing_ts_ns = receive_ts_ns`: local clocks are captured separately
    /// and can also be supplied explicitly to keep the four bases distinct.
    #[staticmethod]
    #[pyo3(signature = (exchange_ms, *, receive_ts_ns=None, processing_ts_ns=None, monotonic_ns=None))]
    fn from_exchange_ms(
        exchange_ms: i64,
        receive_ts_ns: Option<PyTimestampNs>,
        processing_ts_ns: Option<PyTimestampNs>,
        monotonic_ns: Option<u128>,
    ) -> PyResult<Self> {
        let exchange_ts_ns = TimestampNs::from_epoch_ms(exchange_ms).map_err(to_py_err)?;
        let receive = receive_ts_ns.map_or_else(
            || TimestampNs::now_utc().map_err(to_py_err),
            |t| Ok(t.inner),
        )?;
        let processing = processing_ts_ns.map_or_else(
            || TimestampNs::now_utc().map_err(to_py_err),
            |t| Ok(t.inner),
        )?;
        let inner = EventTimestamps::new(
            Some(exchange_ts_ns),
            receive,
            processing,
            monotonic_ns.unwrap_or_else(monotonic_now_ns),
        );
        inner.validate().map_err(to_py_err)?;
        Ok(Self::wrap(inner))
    }

    #[staticmethod]
    fn capture_without_exchange_ts() -> PyResult<Self> {
        let inner = EventTimestamps::capture_without_exchange_ts().map_err(to_py_err)?;
        inner.validate().map_err(to_py_err)?;
        Ok(Self::wrap(inner))
    }

    #[getter]
    fn exchange_ts_ns(&self) -> Option<PyTimestampNs> {
        self.inner.exchange_ts_ns.map(PyTimestampNs::wrap)
    }

    #[getter]
    fn receive_ts_ns(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.receive_ts_ns)
    }

    #[getter]
    fn processing_ts_ns(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.processing_ts_ns)
    }

    #[getter]
    fn monotonic_ns(&self) -> u128 {
        self.inner.monotonic_ns
    }

    /// Lossless `epoch_ms` view of the exchange basis for Python `Timestamp` interop.
    fn exchange_ts_ms(&self) -> PyResult<Option<i64>> {
        self.inner
            .exchange_ts_ns
            .map(|t| t.epoch_ms().map_err(to_py_err))
            .transpose()
    }

    fn receive_ts_ms(&self) -> PyResult<i64> {
        self.inner.receive_ts_ns.epoch_ms().map_err(to_py_err)
    }

    fn processing_ts_ms(&self) -> PyResult<i64> {
        self.inner.processing_ts_ns.epoch_ms().map_err(to_py_err)
    }

    /// Names of the time bases carrying sub-millisecond nanosecond precision.
    #[getter]
    fn submillisecond_bases(&self) -> Vec<&'static str> {
        let mut bases = Vec::new();
        if self
            .inner
            .exchange_ts_ns
            .is_some_and(|t| t.epoch_ns() % NS_PER_MS != 0)
        {
            bases.push("exchange_ts_ns");
        }
        if self.inner.receive_ts_ns.epoch_ns() % NS_PER_MS != 0 {
            bases.push("receive_ts_ns");
        }
        if self.inner.processing_ts_ns.epoch_ns() % NS_PER_MS != 0 {
            bases.push("processing_ts_ns");
        }
        bases
    }

    fn validate(&self) -> PyResult<()> {
        self.inner.validate().map_err(to_py_err)
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyPrecisionRule {
    inner: PrecisionRule,
}

#[pymethods]
impl PyPrecisionRule {
    #[new]
    #[pyo3(signature = (step, min_value=None, max_value=None))]
    fn new(
        step: &Bound<'_, PyAny>,
        min_value: Option<&Bound<'_, PyAny>>,
        max_value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: PrecisionRule::new(
                py_to_decimal(step)?,
                opt_decimal(min_value)?,
                opt_decimal(max_value)?,
            )
            .map_err(to_py_err)?,
        })
    }

    #[getter]
    fn step(&self) -> String {
        dec_str(self.inner.step)
    }

    #[getter]
    fn min_value(&self) -> Option<String> {
        self.inner.min_value.map(dec_str)
    }

    #[getter]
    fn max_value(&self) -> Option<String> {
        self.inner.max_value.map(dec_str)
    }

    fn round_down(&self, value: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(dec_str(
            self.inner
                .round_down(py_to_decimal(value)?)
                .map_err(to_py_err)?,
        ))
    }

    fn round_up(&self, value: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(dec_str(
            self.inner
                .round_up(py_to_decimal(value)?)
                .map_err(to_py_err)?,
        ))
    }

    fn round_half_up(&self, value: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(dec_str(
            self.inner
                .round_half_up(py_to_decimal(value)?)
                .map_err(to_py_err)?,
        ))
    }

    fn is_valid(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        self.inner
            .is_valid(py_to_decimal(value)?)
            .map_err(to_py_err)
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyPrecisionSpec {
    inner: PrecisionSpec,
}

#[pymethods]
impl PyPrecisionSpec {
    #[new]
    #[pyo3(signature = (price, quantity, min_notional=None))]
    fn new(
        price: PyPrecisionRule,
        quantity: PyPrecisionRule,
        min_notional: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: PrecisionSpec {
                price: price.inner,
                quantity: quantity.inner,
                min_notional: opt_decimal(min_notional)?,
            },
        })
    }

    #[getter]
    fn price(&self) -> PyPrecisionRule {
        PyPrecisionRule {
            inner: self.inner.price.clone(),
        }
    }

    #[getter]
    fn quantity(&self) -> PyPrecisionRule {
        PyPrecisionRule {
            inner: self.inner.quantity.clone(),
        }
    }

    #[getter]
    fn min_notional(&self) -> Option<String> {
        self.inner.min_notional.map(dec_str)
    }

    fn validate_notional(
        &self,
        price: &Bound<'_, PyAny>,
        quantity: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        self.inner
            .validate_notional(
                Price::new(py_to_decimal(price)?),
                Quantity::new(py_to_decimal(quantity)?),
            )
            .map_err(to_py_err)
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyFundingSchedule {
    inner: FundingSchedule,
}

#[pymethods]
impl PyFundingSchedule {
    #[new]
    #[pyo3(signature = (interval_hours, funding_rate_cap=None))]
    fn new(interval_hours: u32, funding_rate_cap: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        Ok(Self {
            inner: FundingSchedule::new(interval_hours, opt_decimal(funding_rate_cap)?)
                .map_err(to_py_err)?,
        })
    }

    #[getter]
    fn interval_hours(&self) -> u32 {
        self.inner.interval_hours
    }

    #[getter]
    fn funding_rate_cap(&self) -> Option<String> {
        self.inner.funding_rate_cap.map(dec_str)
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyPerpetualDetails {
    inner: PerpetualDetails,
}

#[pymethods]
impl PyPerpetualDetails {
    #[new]
    #[pyo3(signature = (contract_multiplier, default_margin_mode, max_leverage, funding, maintenance_margin_rate, liquidation_fee_rate, maintenance_margin_source=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        contract_multiplier: &Bound<'_, PyAny>,
        default_margin_mode: PyMarginMode,
        max_leverage: &Bound<'_, PyAny>,
        funding: PyFundingSchedule,
        maintenance_margin_rate: &Bound<'_, PyAny>,
        liquidation_fee_rate: &Bound<'_, PyAny>,
        maintenance_margin_source: Option<PyRiskParamSource>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: PerpetualDetails::new(
                py_to_decimal(contract_multiplier)?,
                default_margin_mode.into(),
                py_to_decimal(max_leverage)?,
                funding.inner,
                py_to_decimal(maintenance_margin_rate)?,
                py_to_decimal(liquidation_fee_rate)?,
                maintenance_margin_source.map_or(RiskParamSource::Placeholder, Into::into),
            )
            .map_err(to_py_err)?,
        })
    }

    #[getter]
    fn contract_multiplier(&self) -> String {
        dec_str(self.inner.contract_multiplier)
    }

    #[getter]
    fn default_margin_mode(&self) -> PyMarginMode {
        self.inner.default_margin_mode.into()
    }

    #[getter]
    fn max_leverage(&self) -> String {
        dec_str(self.inner.max_leverage)
    }

    #[getter]
    fn funding(&self) -> PyFundingSchedule {
        PyFundingSchedule {
            inner: self.inner.funding.clone(),
        }
    }

    #[getter]
    fn maintenance_margin_rate(&self) -> String {
        dec_str(self.inner.maintenance_margin_rate)
    }

    #[getter]
    fn liquidation_fee_rate(&self) -> String {
        dec_str(self.inner.liquidation_fee_rate)
    }

    #[getter]
    fn maintenance_margin_source(&self) -> PyRiskParamSource {
        self.inner.maintenance_margin_source.into()
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyContractSpec {
    inner: ContractSpec,
}

#[pymethods]
impl PyContractSpec {
    #[new]
    #[pyo3(signature = (symbol, precision, is_active, perpetual=None))]
    fn new(
        symbol: PyInstrumentId,
        precision: PyPrecisionSpec,
        is_active: bool,
        perpetual: Option<PyPerpetualDetails>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: ContractSpec::new(
                symbol.inner,
                precision.inner,
                is_active,
                perpetual.map(|p| p.inner),
            )
            .map_err(to_py_err)?,
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn precision(&self) -> PyPrecisionSpec {
        PyPrecisionSpec {
            inner: self.inner.precision.clone(),
        }
    }

    #[getter]
    fn is_active(&self) -> bool {
        self.inner.is_active
    }

    #[getter]
    fn perpetual(&self) -> Option<PyPerpetualDetails> {
        self.inner
            .perpetual
            .as_ref()
            .map(|p| PyPerpetualDetails { inner: p.clone() })
    }

    #[getter]
    fn is_perpetual(&self) -> bool {
        self.inner.is_perpetual()
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyOrder {
    inner: Order,
}

#[pymethods]
impl PyOrder {
    /// Symmetric constructor for all 15 `core.order.Order` fields in identical order.
    ///
    /// Defaults mirror `core/order.py`: `GTC`, `reduce_only=False`, `NEW`,
    /// `filled_quantity=0`, `created_at=now`, `updated_at=created_at`.
    #[new]
    #[pyo3(signature = (
        client_order_id, symbol, side, order_type, quantity,
        price=None, time_in_force=None, reduce_only=false,
        exchange_order_id=None, status=None,
        filled_quantity=None, average_fill_price=None,
        created_at=None, updated_at=None, rejection_reason=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        client_order_id: &str,
        symbol: PyInstrumentId,
        side: PyOrderSide,
        order_type: PyOrderType,
        quantity: &Bound<'_, PyAny>,
        price: Option<&Bound<'_, PyAny>>,
        time_in_force: Option<PyTimeInForce>,
        reduce_only: bool,
        exchange_order_id: Option<String>,
        status: Option<PyOrderStatus>,
        filled_quantity: Option<&Bound<'_, PyAny>>,
        average_fill_price: Option<&Bound<'_, PyAny>>,
        created_at: Option<PyTimestampNs>,
        updated_at: Option<PyTimestampNs>,
        rejection_reason: Option<String>,
    ) -> PyResult<Self> {
        let created = created_at.map_or_else(
            || TimestampNs::now_utc().map_err(to_py_err),
            |t| Ok(t.inner),
        )?;
        let filled = opt_decimal(filled_quantity)?.unwrap_or(Decimal::ZERO);
        if filled.is_sign_negative() {
            return Err(to_py_err(QuantError::InvalidOrder(
                "filled_quantity must be non-negative".into(),
            )));
        }
        let mut inner = Order::new(
            client_order_id,
            symbol.inner,
            side.into(),
            order_type.into(),
            py_to_decimal(quantity)?,
            opt_decimal(price)?,
            time_in_force.unwrap_or(PyTimeInForce::Gtc).into(),
            reduce_only,
            created,
        )
        .map_err(to_py_err)?;
        inner.exchange_order_id = exchange_order_id;
        inner.status = status.unwrap_or(PyOrderStatus::New).into();
        inner.filled_quantity = filled;
        inner.average_fill_price = opt_decimal(average_fill_price)?;
        inner.updated_at = updated_at.map_or(created, |t| t.inner);
        inner.rejection_reason = rejection_reason;
        Ok(Self { inner })
    }

    #[getter]
    fn client_order_id(&self) -> &str {
        &self.inner.client_order_id
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn side(&self) -> PyOrderSide {
        self.inner.side.into()
    }

    #[getter]
    fn order_type(&self) -> PyOrderType {
        self.inner.order_type.into()
    }

    #[getter]
    fn quantity(&self) -> String {
        dec_str(self.inner.quantity)
    }

    #[getter]
    fn price(&self) -> Option<String> {
        self.inner.price.map(dec_str)
    }

    #[getter]
    fn time_in_force(&self) -> PyTimeInForce {
        self.inner.time_in_force.into()
    }

    #[getter]
    fn reduce_only(&self) -> bool {
        self.inner.reduce_only
    }

    #[getter]
    fn exchange_order_id(&self) -> Option<String> {
        self.inner.exchange_order_id.clone()
    }

    #[getter]
    fn status(&self) -> PyOrderStatus {
        self.inner.status.into()
    }

    #[getter]
    fn filled_quantity(&self) -> String {
        dec_str(self.inner.filled_quantity)
    }

    #[getter]
    fn average_fill_price(&self) -> Option<String> {
        self.inner.average_fill_price.map(dec_str)
    }

    #[getter]
    fn created_at(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.created_at)
    }

    #[getter]
    fn updated_at(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.updated_at)
    }

    #[getter]
    fn rejection_reason(&self) -> Option<String> {
        self.inner.rejection_reason.clone()
    }

    #[pyo3(signature = (new_status, at=None))]
    fn transition_to(
        &mut self,
        new_status: PyOrderStatus,
        at: Option<PyTimestampNs>,
    ) -> PyResult<()> {
        self.inner
            .transition_to(new_status.into(), at.map(|t| t.inner))
            .map_err(to_py_err)
    }

    #[getter]
    fn is_terminal(&self) -> bool {
        self.inner.is_terminal()
    }

    #[getter]
    fn remaining_quantity(&self) -> PyResult<String> {
        Ok(dec_str(self.inner.remaining_quantity().map_err(to_py_err)?))
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PyOrderBookLevel {
    price: Price,
    quantity: Quantity,
}

#[pymethods]
impl PyOrderBookLevel {
    #[new]
    fn new(price: &Bound<'_, PyAny>, quantity: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self {
            price: Price::new(py_to_decimal(price)?),
            quantity: Quantity::new(py_to_decimal(quantity)?),
        })
    }

    #[getter]
    fn price(&self) -> String {
        dec_str(self.price.value())
    }

    #[getter]
    fn quantity(&self) -> String {
        dec_str(self.quantity.value())
    }

    fn __repr__(&self) -> String {
        format!("OrderBookLevel({}, {})", self.price, self.quantity)
    }
}

impl From<PyOrderBookLevel> for OrderBookLevel {
    fn from(value: PyOrderBookLevel) -> Self {
        Self::new(value.price, value.quantity)
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyOrderBookSnapshot {
    inner: OrderBookSnapshot,
}

#[pymethods]
impl PyOrderBookSnapshot {
    #[new]
    #[pyo3(signature = (symbol, timestamp, bids, asks, sequence=None))]
    fn new(
        symbol: PyInstrumentId,
        timestamp: PyEventTimestamps,
        bids: Vec<PyOrderBookLevel>,
        asks: Vec<PyOrderBookLevel>,
        sequence: Option<u64>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: OrderBookSnapshot::new(
                symbol.inner,
                timestamp.inner,
                bids.into_iter().map(Into::into).collect(),
                asks.into_iter().map(Into::into).collect(),
                sequence,
            )
            .map_err(to_py_err)?,
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn timestamp(&self) -> PyEventTimestamps {
        PyEventTimestamps::wrap(self.inner.timestamp)
    }

    #[getter]
    fn sequence(&self) -> Option<u64> {
        self.inner.sequence
    }

    #[getter]
    fn is_snapshot(&self) -> bool {
        self.inner.is_snapshot
    }

    #[getter]
    fn bids(&self) -> Vec<PyOrderBookLevel> {
        self.inner
            .bids
            .iter()
            .map(|l| PyOrderBookLevel {
                price: l.price,
                quantity: l.quantity,
            })
            .collect()
    }

    #[getter]
    fn asks(&self) -> Vec<PyOrderBookLevel> {
        self.inner
            .asks
            .iter()
            .map(|l| PyOrderBookLevel {
                price: l.price,
                quantity: l.quantity,
            })
            .collect()
    }

    #[getter]
    fn best_bid(&self) -> Option<PyOrderBookLevel> {
        self.inner.best_bid().map(|l| PyOrderBookLevel {
            price: l.price,
            quantity: l.quantity,
        })
    }

    #[getter]
    fn best_ask(&self) -> Option<PyOrderBookLevel> {
        self.inner.best_ask().map(|l| PyOrderBookLevel {
            price: l.price,
            quantity: l.quantity,
        })
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: OrderBookSnapshot = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        inner.validate().map_err(to_py_err)?;
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyOrderBookDelta {
    inner: OrderBookDelta,
}

#[pymethods]
impl PyOrderBookDelta {
    #[new]
    #[pyo3(signature = (symbol, timestamp, bids, asks, first_update_id, last_update_id, prev_update_id=0, purge=false))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        symbol: PyInstrumentId,
        timestamp: PyEventTimestamps,
        bids: Vec<PyOrderBookLevel>,
        asks: Vec<PyOrderBookLevel>,
        first_update_id: u64,
        last_update_id: u64,
        prev_update_id: u64,
        purge: bool,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: OrderBookDelta::new(
                symbol.inner,
                timestamp.inner,
                bids.into_iter().map(Into::into).collect(),
                asks.into_iter().map(Into::into).collect(),
                first_update_id,
                last_update_id,
                prev_update_id,
            )
            .map_err(to_py_err)?
            .with_purge(purge),
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn timestamp(&self) -> PyEventTimestamps {
        PyEventTimestamps::wrap(self.inner.timestamp)
    }

    #[getter]
    fn bids(&self) -> Vec<PyOrderBookLevel> {
        self.inner
            .bids
            .iter()
            .map(|l| PyOrderBookLevel {
                price: l.price,
                quantity: l.quantity,
            })
            .collect()
    }

    #[getter]
    fn asks(&self) -> Vec<PyOrderBookLevel> {
        self.inner
            .asks
            .iter()
            .map(|l| PyOrderBookLevel {
                price: l.price,
                quantity: l.quantity,
            })
            .collect()
    }

    #[getter]
    fn first_update_id(&self) -> u64 {
        self.inner.first_update_id
    }

    #[getter]
    fn last_update_id(&self) -> u64 {
        self.inner.last_update_id
    }

    #[getter]
    fn prev_update_id(&self) -> u64 {
        self.inner.prev_update_id
    }

    #[getter]
    fn purge(&self) -> bool {
        self.inner.purge
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: OrderBookDelta = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        inner.validate().map_err(to_py_err)?;
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyTradeTick {
    inner: TradeTick,
}

#[pymethods]
impl PyTradeTick {
    #[new]
    #[pyo3(signature = (symbol, timestamp, price, quantity, side, trade_id))]
    fn new(
        symbol: PyInstrumentId,
        timestamp: PyEventTimestamps,
        price: &Bound<'_, PyAny>,
        quantity: &Bound<'_, PyAny>,
        side: PyTickSide,
        trade_id: String,
    ) -> PyResult<Self> {
        timestamp.inner.validate().map_err(to_py_err)?;
        Ok(Self {
            inner: TradeTick {
                symbol: symbol.inner,
                timestamp: timestamp.inner,
                price: Price::new(py_to_decimal(price)?),
                quantity: Quantity::new(py_to_decimal(quantity)?),
                side: side.into(),
                trade_id,
            },
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn timestamp(&self) -> PyEventTimestamps {
        PyEventTimestamps::wrap(self.inner.timestamp)
    }

    #[getter]
    fn price(&self) -> String {
        dec_str(self.inner.price.value())
    }

    #[getter]
    fn quantity(&self) -> String {
        dec_str(self.inner.quantity.value())
    }

    #[getter]
    fn side(&self) -> PyTickSide {
        self.inner.side.into()
    }

    #[getter]
    fn trade_id(&self) -> String {
        self.inner.trade_id.clone()
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: TradeTick = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        inner.symbol.validate().map_err(to_py_err)?;
        inner.timestamp.validate().map_err(to_py_err)?;
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyFundingEvent {
    inner: FundingEvent,
}

#[pymethods]
impl PyFundingEvent {
    #[new]
    #[pyo3(signature = (symbol, timestamp, funding_rate, is_settled=true, next_funding_time=None))]
    fn new(
        symbol: PyInstrumentId,
        timestamp: PyEventTimestamps,
        funding_rate: &Bound<'_, PyAny>,
        is_settled: bool,
        next_funding_time: Option<PyTimestampNs>,
    ) -> PyResult<Self> {
        timestamp.inner.validate().map_err(to_py_err)?;
        Ok(Self {
            inner: FundingEvent {
                symbol: symbol.inner,
                timestamp: timestamp.inner,
                funding_rate: py_to_decimal(funding_rate)?,
                is_settled,
                next_funding_time: next_funding_time.map(|t| t.inner),
            },
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn timestamp(&self) -> PyEventTimestamps {
        PyEventTimestamps::wrap(self.inner.timestamp)
    }

    #[getter]
    fn funding_rate(&self) -> String {
        dec_str(self.inner.funding_rate)
    }

    #[getter]
    fn is_settled(&self) -> bool {
        self.inner.is_settled
    }

    #[getter]
    fn next_funding_time(&self) -> Option<PyTimestampNs> {
        self.inner.next_funding_time.map(PyTimestampNs::wrap)
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: FundingEvent = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        inner.symbol.validate().map_err(to_py_err)?;
        inner.timestamp.validate().map_err(to_py_err)?;
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyCandle {
    inner: Candle,
}

#[pymethods]
impl PyCandle {
    #[new]
    #[pyo3(signature = (
        symbol, open_time, close_time, interval, open, high, low, close, volume,
        quote_volume=None, trade_count=None, is_closed=true,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        symbol: PyInstrumentId,
        open_time: PyTimestampNs,
        close_time: PyTimestampNs,
        interval: String,
        open: &Bound<'_, PyAny>,
        high: &Bound<'_, PyAny>,
        low: &Bound<'_, PyAny>,
        close: &Bound<'_, PyAny>,
        volume: &Bound<'_, PyAny>,
        quote_volume: Option<&Bound<'_, PyAny>>,
        trade_count: Option<u64>,
        is_closed: bool,
    ) -> PyResult<Self> {
        if open_time.inner > close_time.inner {
            return Err(to_py_err(QuantError::InvalidEvent(
                "candle open_time must not exceed close_time".into(),
            )));
        }
        Ok(Self {
            inner: Candle {
                symbol: symbol.inner,
                open_time: open_time.inner,
                close_time: close_time.inner,
                interval,
                open: Price::new(py_to_decimal(open)?),
                high: Price::new(py_to_decimal(high)?),
                low: Price::new(py_to_decimal(low)?),
                close: Price::new(py_to_decimal(close)?),
                volume: Quantity::new(py_to_decimal(volume)?),
                quote_volume: opt_decimal(quote_volume)?,
                trade_count,
                is_closed,
            },
        })
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn open_time(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.open_time)
    }

    #[getter]
    fn close_time(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.close_time)
    }

    #[getter]
    fn interval(&self) -> String {
        self.inner.interval.clone()
    }

    #[getter]
    fn open(&self) -> String {
        dec_str(self.inner.open.value())
    }

    #[getter]
    fn high(&self) -> String {
        dec_str(self.inner.high.value())
    }

    #[getter]
    fn low(&self) -> String {
        dec_str(self.inner.low.value())
    }

    #[getter]
    fn close(&self) -> String {
        dec_str(self.inner.close.value())
    }

    #[getter]
    fn volume(&self) -> String {
        dec_str(self.inner.volume.value())
    }

    #[getter]
    fn quote_volume(&self) -> Option<String> {
        self.inner.quote_volume.map(dec_str)
    }

    #[getter]
    fn trade_count(&self) -> Option<u64> {
        self.inner.trade_count
    }

    #[getter]
    fn is_closed(&self) -> bool {
        self.inner.is_closed
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: Candle = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        inner.symbol.validate().map_err(to_py_err)?;
        if inner.open_time > inner.close_time {
            return Err(to_py_err(QuantError::InvalidEvent(
                "candle open_time must not exceed close_time".into(),
            )));
        }
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyConnectionStateEvent {
    inner: ConnectionStateEvent,
}

#[pymethods]
impl PyConnectionStateEvent {
    #[new]
    #[pyo3(signature = (timestamp, state, symbol=None, reason=None))]
    fn new(
        timestamp: PyEventTimestamps,
        state: PyConnectionState,
        symbol: Option<PyInstrumentId>,
        reason: Option<String>,
    ) -> PyResult<Self> {
        timestamp.inner.validate().map_err(to_py_err)?;
        Ok(Self {
            inner: ConnectionStateEvent {
                symbol: symbol.map(|s| s.inner),
                timestamp: timestamp.inner,
                state: state.into(),
                reason,
            },
        })
    }

    #[getter]
    fn symbol(&self) -> Option<PyInstrumentId> {
        self.inner
            .symbol
            .as_ref()
            .map(|s| PyInstrumentId { inner: s.clone() })
    }

    #[getter]
    fn timestamp(&self) -> PyEventTimestamps {
        PyEventTimestamps::wrap(self.inner.timestamp)
    }

    #[getter]
    fn state(&self) -> PyConnectionState {
        self.inner.state.into()
    }

    #[getter]
    fn reason(&self) -> Option<String> {
        self.inner.reason.clone()
    }

    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))
    }

    #[staticmethod]
    fn from_json(value: &str) -> PyResult<Self> {
        let inner: ConnectionStateEvent = serde_json::from_str(value)
            .map_err(|e| to_py_err(QuantError::Serialization(e.to_string())))?;
        if let Some(symbol) = &inner.symbol {
            symbol.validate().map_err(to_py_err)?;
        }
        inner.timestamp.validate().map_err(to_py_err)?;
        Ok(Self { inner })
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyGapEvent {
    inner: GapEvent,
}

#[pymethods]
impl PyGapEvent {
    #[new]
    #[pyo3(signature = (symbol, expected_sequence, received_sequence, missing_count, detected_at, action=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        symbol: PyInstrumentId,
        expected_sequence: u64,
        received_sequence: u64,
        missing_count: u64,
        detected_at: PyTimestampNs,
        action: Option<PyGapAction>,
    ) -> Self {
        Self {
            inner: GapEvent {
                symbol: symbol.inner,
                expected_sequence,
                received_sequence,
                missing_count,
                detected_at: detected_at.inner,
                action: action
                    .unwrap_or(PyGapAction::InvalidateBookAndSuspendSignals)
                    .into(),
            },
        }
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol.clone(),
        }
    }

    #[getter]
    fn expected_sequence(&self) -> u64 {
        self.inner.expected_sequence
    }

    #[getter]
    fn received_sequence(&self) -> u64 {
        self.inner.received_sequence
    }

    #[getter]
    fn missing_count(&self) -> u64 {
        self.inner.missing_count
    }

    #[getter]
    fn action(&self) -> PyGapAction {
        self.inner.action.into()
    }

    #[getter]
    fn detected_at(&self) -> PyTimestampNs {
        PyTimestampNs::wrap(self.inner.detected_at)
    }

    #[getter]
    fn detected_at_ns(&self) -> i128 {
        self.inner.detected_at.epoch_ns()
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PySequenceValidator {
    inner: SequenceValidator,
}

#[pymethods]
impl PySequenceValidator {
    #[new]
    fn new() -> Self {
        Self {
            // Keep the P1-visible Python contract (gap fields / overlap rules)
            // unchanged while the Rust gateways use SequencePolicy::BinanceUsdm.
            inner: SequenceValidator::with_policy(SequencePolicy::BinanceLegacy),
        }
    }

    fn reset_from_snapshot(&mut self, sequence: Option<u64>) {
        self.inner.reset_from_snapshot(sequence);
    }

    #[getter]
    fn last_update_id(&self) -> Option<u64> {
        self.inner.last_update_id()
    }

    /// Returns "accept", "duplicate_or_stale", or "gap".
    fn check_delta(
        &mut self,
        symbol: PyInstrumentId,
        delta: PyOrderBookDelta,
    ) -> PyResult<&'static str> {
        let detected_at = TimestampNs::now_utc().map_err(to_py_err)?;
        Ok(
            match self
                .inner
                .check_delta(&symbol.inner, &delta.inner, detected_at)
            {
                SequenceOutcome::Accept => "accept",
                SequenceOutcome::DuplicateOrStale => "duplicate_or_stale",
                SequenceOutcome::Gap(_) => "gap",
            },
        )
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug)]
pub struct PyL2OrderBook {
    inner: L2OrderBook,
}

#[pymethods]
impl PyL2OrderBook {
    #[new]
    fn new(symbol: PyInstrumentId) -> Self {
        Self {
            inner: L2OrderBook::with_policy(symbol.inner, SequencePolicy::BinanceLegacy),
        }
    }

    #[getter]
    fn symbol(&self) -> PyInstrumentId {
        PyInstrumentId {
            inner: self.inner.symbol().clone(),
        }
    }

    #[getter]
    fn last_update_id(&self) -> Option<u64> {
        self.inner.last_update_id()
    }

    #[getter]
    fn is_invalidated(&self) -> bool {
        self.inner.is_invalidated()
    }

    #[getter]
    fn is_usable(&self) -> bool {
        self.inner.is_usable()
    }

    #[getter]
    fn last_gap(&self) -> Option<PyGapEvent> {
        self.inner
            .last_gap()
            .map(|gap| PyGapEvent { inner: gap.clone() })
    }

    fn apply_snapshot(&mut self, snapshot: &PyOrderBookSnapshot) -> PyResult<()> {
        self.inner
            .apply_snapshot(&snapshot.inner)
            .map_err(to_py_err)
    }

    /// Returns "applied", "duplicate_or_stale", "gap", or "requires_snapshot".
    fn apply_delta(&mut self, delta: &PyOrderBookDelta) -> PyResult<&'static str> {
        Ok(
            match self.inner.apply_delta(&delta.inner).map_err(to_py_err)? {
                ApplyOutcome::Applied => "applied",
                ApplyOutcome::DuplicateOrStale => "duplicate_or_stale",
                ApplyOutcome::Gap(_) => "gap",
                ApplyOutcome::RequiresSnapshot => "requires_snapshot",
            },
        )
    }

    #[getter]
    fn best_bid(&self) -> Option<(String, String)> {
        self.inner
            .best_bid()
            .map(|(price, qty)| (dec_str(price.value()), dec_str(qty.value())))
    }

    #[getter]
    fn best_ask(&self) -> Option<(String, String)> {
        self.inner
            .best_ask()
            .map(|(price, qty)| (dec_str(price.value()), dec_str(qty.value())))
    }

    fn mid_price(&self) -> PyResult<Option<String>> {
        Ok(self.inner.mid_price().map_err(to_py_err)?.map(dec_str))
    }

    fn spread(&self) -> PyResult<Option<String>> {
        Ok(self.inner.spread().map_err(to_py_err)?.map(dec_str))
    }

    fn snapshot(&self, timestamp: PyEventTimestamps) -> PyOrderBookSnapshot {
        PyOrderBookSnapshot {
            inner: self.inner.snapshot(timestamp.inner),
        }
    }
}

// ---------------------------------------------------------------------------
// P5 feature engine bindings
// ---------------------------------------------------------------------------

use quant_features::{
    compute_batch_json, CrossVenuePair, FeatureBar, FeatureConfig, FeatureEngine, FeatureError,
    FeatureInterval, FeatureValues,
};

fn feature_err_to_py(err: FeatureError) -> PyErr {
    let msg = err.to_string();
    match err {
        FeatureError::InvalidConfig(_) | FeatureError::InvalidInterval(_) => {
            PyValueError::new_err(msg)
        }
        FeatureError::OutOfOrderTimestamp { .. } => InvalidEventError::new_err(msg),
        FeatureError::Arithmetic(_) => QuantArithmeticError::new_err(msg),
        FeatureError::Json(_) => SerializationError::new_err(msg),
        FeatureError::Event(inner) => to_py_err(inner),
    }
}

fn parse_sequence_policy(value: &str) -> PyResult<SequencePolicy> {
    match value.to_ascii_lowercase().as_str() {
        "binance_usdm" | "binance-usdm" => Ok(SequencePolicy::BinanceUsdm),
        "binance_spot" | "binance-spot" => Ok(SequencePolicy::BinanceSpot),
        "hyperliquid_snapshot_only"
        | "hyperliquid-snapshot-only"
        | "snapshot_only"
        | "snapshot-only" => Ok(SequencePolicy::HyperliquidSnapshotOnly),
        "binance_legacy" | "binance-legacy" | "legacy" => Ok(SequencePolicy::BinanceLegacy),
        other => Err(PyValueError::new_err(format!(
            "unknown sequence policy {other:?} (expected binance_usdm, binance_spot, hyperliquid_snapshot_only or binance_legacy)"
        ))),
    }
}

fn build_feature_config(
    interval: &str,
    depth_levels: usize,
    funding_window: usize,
    cross_venue_window: usize,
    cross_venue_lag: usize,
    cross_venue_pairs: Option<Vec<(PyInstrumentId, PyInstrumentId)>>,
    symbol_policies: Option<Vec<(PyInstrumentId, String)>>,
) -> PyResult<FeatureConfig> {
    let parsed_interval = interval
        .parse::<FeatureInterval>()
        .map_err(feature_err_to_py)?;
    let mut config = FeatureConfig::new(parsed_interval)
        .with_depth_levels(depth_levels)
        .with_funding_window(funding_window)
        .with_cross_venue_window(cross_venue_window)
        .with_cross_venue_lag(cross_venue_lag);
    if let Some(pairs) = cross_venue_pairs {
        for (leader, follower) in pairs {
            config =
                config.with_cross_venue_pair(CrossVenuePair::new(leader.inner, follower.inner));
        }
    }
    if let Some(policies) = symbol_policies {
        for (symbol, policy) in policies {
            let parsed = parse_sequence_policy(&policy)?;
            config = config.with_symbol_sequence_policy(symbol.inner, parsed);
        }
    }
    Ok(config)
}

#[pyclass(module = "crypto_quant_core", eq, from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PyFeatureInterval {
    inner: FeatureInterval,
}

#[pymethods]
impl PyFeatureInterval {
    /// Parse one of `100ms`, `250ms`, `500ms`, `1s`, `5s`, `15s`, `1m`, `5m`, `15m`.
    #[staticmethod]
    fn parse(value: &str) -> PyResult<Self> {
        let inner = value
            .parse::<FeatureInterval>()
            .map_err(feature_err_to_py)?;
        Ok(Self { inner })
    }

    /// All supported intervals, shortest first.
    #[staticmethod]
    fn all() -> Vec<PyFeatureInterval> {
        FeatureInterval::ALL
            .iter()
            .copied()
            .map(|inner| PyFeatureInterval { inner })
            .collect()
    }

    #[getter]
    fn value(&self) -> &'static str {
        self.inner.as_str()
    }

    #[getter]
    fn duration_ns(&self) -> i128 {
        self.inner.duration_ns()
    }

    #[getter]
    fn duration_ms(&self) -> i64 {
        self.inner.duration_ms()
    }

    fn __str__(&self) -> &'static str {
        self.inner.as_str()
    }

    fn __repr__(&self) -> String {
        format!("FeatureInterval({})", self.inner.as_str())
    }
}

impl From<FeatureInterval> for PyFeatureInterval {
    fn from(value: FeatureInterval) -> Self {
        Self { inner: value }
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyFeatureValues {
    inner: FeatureValues,
}

#[pymethods]
impl PyFeatureValues {
    #[getter]
    fn ofi(&self) -> String {
        dec_str(self.inner.ofi)
    }

    #[getter]
    fn multi_level_ofi(&self) -> String {
        dec_str(self.inner.multi_level_ofi)
    }

    #[getter]
    fn obi(&self) -> String {
        dec_str(self.inner.obi)
    }

    #[getter]
    fn depth_imbalance(&self) -> String {
        dec_str(self.inner.depth_imbalance)
    }

    #[getter]
    fn microprice(&self) -> String {
        dec_str(self.inner.microprice)
    }

    #[getter]
    fn spread(&self) -> String {
        dec_str(self.inner.spread)
    }

    #[getter]
    fn cvd(&self) -> String {
        dec_str(self.inner.cvd)
    }

    #[getter]
    fn cvd_delta(&self) -> String {
        dec_str(self.inner.cvd_delta)
    }

    #[getter]
    fn trade_imbalance(&self) -> String {
        dec_str(self.inner.trade_imbalance)
    }

    #[getter]
    fn realized_vol(&self) -> String {
        dec_str(self.inner.realized_vol)
    }

    #[getter]
    fn slope(&self) -> String {
        dec_str(self.inner.slope)
    }

    #[getter]
    fn liquidity_withdrawal(&self) -> String {
        dec_str(self.inner.liquidity_withdrawal)
    }

    #[getter]
    fn cross_venue_lead_lag(&self) -> String {
        dec_str(self.inner.cross_venue_lead_lag)
    }

    #[getter]
    fn funding_zscore(&self) -> String {
        dec_str(self.inner.funding_zscore)
    }

    #[getter]
    fn oi_delta(&self) -> String {
        dec_str(self.inner.oi_delta)
    }

    #[getter]
    fn oi_delta_pct(&self) -> String {
        dec_str(self.inner.oi_delta_pct)
    }

    #[getter]
    fn mid_price(&self) -> String {
        dec_str(self.inner.mid_price)
    }

    #[getter]
    fn last_trade_price(&self) -> String {
        dec_str(self.inner.last_trade_price)
    }

    #[getter]
    fn trade_count(&self) -> u64 {
        self.inner.trade_count
    }

    #[getter]
    fn volume(&self) -> String {
        dec_str(self.inner.volume)
    }

    #[getter]
    fn book_usable(&self) -> bool {
        self.inner.book_usable
    }

    /// Exact-string dictionary representation (decimals as `str`, not `float`).
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("ofi", dec_str(self.inner.ofi))?;
        dict.set_item("multi_level_ofi", dec_str(self.inner.multi_level_ofi))?;
        dict.set_item("obi", dec_str(self.inner.obi))?;
        dict.set_item("depth_imbalance", dec_str(self.inner.depth_imbalance))?;
        dict.set_item("microprice", dec_str(self.inner.microprice))?;
        dict.set_item("spread", dec_str(self.inner.spread))?;
        dict.set_item("cvd", dec_str(self.inner.cvd))?;
        dict.set_item("cvd_delta", dec_str(self.inner.cvd_delta))?;
        dict.set_item("trade_imbalance", dec_str(self.inner.trade_imbalance))?;
        dict.set_item("realized_vol", dec_str(self.inner.realized_vol))?;
        dict.set_item("slope", dec_str(self.inner.slope))?;
        dict.set_item(
            "liquidity_withdrawal",
            dec_str(self.inner.liquidity_withdrawal),
        )?;
        dict.set_item(
            "cross_venue_lead_lag",
            dec_str(self.inner.cross_venue_lead_lag),
        )?;
        dict.set_item("funding_zscore", dec_str(self.inner.funding_zscore))?;
        dict.set_item("oi_delta", dec_str(self.inner.oi_delta))?;
        dict.set_item("oi_delta_pct", dec_str(self.inner.oi_delta_pct))?;
        dict.set_item("mid_price", dec_str(self.inner.mid_price))?;
        dict.set_item("last_trade_price", dec_str(self.inner.last_trade_price))?;
        dict.set_item("trade_count", self.inner.trade_count)?;
        dict.set_item("volume", dec_str(self.inner.volume))?;
        dict.set_item("book_usable", self.inner.book_usable)?;
        Ok(dict)
    }

    fn __repr__(&self) -> String {
        format!(
            "FeatureValues(microprice={}, cvd_delta={}, trade_count={})",
            dec_str(self.inner.microprice),
            dec_str(self.inner.cvd_delta),
            self.inner.trade_count
        )
    }
}

#[pyclass(module = "crypto_quant_core", from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyFeatureBar {
    inner: FeatureBar,
}

impl PyFeatureBar {
    fn from_rust(inner: FeatureBar) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyFeatureBar {
    #[getter]
    fn symbol(&self) -> String {
        self.inner.symbol.canonical()
    }

    #[getter]
    fn interval(&self) -> PyFeatureInterval {
        self.inner.interval.into()
    }

    #[getter]
    fn window_open_ns(&self) -> i128 {
        self.inner.window_open_ns
    }

    #[getter]
    fn window_close_ns(&self) -> i128 {
        self.inner.window_close_ns
    }

    #[getter]
    fn duration_ns(&self) -> i128 {
        self.inner.duration_ns()
    }

    #[getter]
    fn values(&self) -> PyFeatureValues {
        PyFeatureValues {
            inner: self.inner.values.clone(),
        }
    }

    /// Nested dictionary with exact-string decimals and canonical symbol label.
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("symbol", self.inner.symbol.canonical())?;
        dict.set_item("interval", self.inner.interval.as_str())?;
        dict.set_item("window_open_ns", self.inner.window_open_ns)?;
        dict.set_item("window_close_ns", self.inner.window_close_ns)?;
        let values = PyFeatureValues {
            inner: self.inner.values.clone(),
        }
        .to_dict(py)?;
        dict.set_item("values", values)?;
        Ok(dict)
    }

    fn __repr__(&self) -> String {
        format!(
            "FeatureBar(symbol={}, interval={}, open_ns={})",
            self.inner.symbol.canonical(),
            self.inner.interval,
            self.inner.window_open_ns
        )
    }
}

#[pyclass(module = "crypto_quant_core")]
#[derive(Debug)]
pub struct PyFeatureEngine {
    inner: FeatureEngine,
}

#[pymethods]
impl PyFeatureEngine {
    #[new]
    #[pyo3(signature = (
        interval,
        *,
        depth_levels = 5,
        funding_window = 30,
        cross_venue_window = 20,
        cross_venue_lag = 1,
        cross_venue_pairs = None,
        symbol_policies = None
    ))]
    fn new(
        interval: &str,
        depth_levels: usize,
        funding_window: usize,
        cross_venue_window: usize,
        cross_venue_lag: usize,
        cross_venue_pairs: Option<Vec<(PyInstrumentId, PyInstrumentId)>>,
        symbol_policies: Option<Vec<(PyInstrumentId, String)>>,
    ) -> PyResult<Self> {
        let config = build_feature_config(
            interval,
            depth_levels,
            funding_window,
            cross_venue_window,
            cross_venue_lag,
            cross_venue_pairs,
            symbol_policies,
        )?;
        let inner = FeatureEngine::new(config).map_err(feature_err_to_py)?;
        Ok(Self { inner })
    }

    #[getter]
    fn interval(&self) -> PyFeatureInterval {
        self.inner.config().interval.into()
    }

    #[getter]
    fn depth_levels(&self) -> usize {
        self.inner.config().depth_levels
    }

    #[getter]
    fn funding_window(&self) -> usize {
        self.inner.config().funding_window
    }

    #[getter]
    fn cross_venue_window(&self) -> usize {
        self.inner.config().cross_venue_window
    }

    #[getter]
    fn cross_venue_lag(&self) -> usize {
        self.inner.config().cross_venue_lag
    }

    #[getter]
    fn last_ts_ns(&self) -> Option<i128> {
        self.inner.last_ts_ns()
    }

    /// Process one `EventEnvelope` JSON object; returns bars completed by it.
    fn on_event_json(&mut self, envelope_json: &str) -> PyResult<Vec<PyFeatureBar>> {
        let bars = self
            .inner
            .on_envelope_json(envelope_json)
            .map_err(feature_err_to_py)?;
        Ok(bars.into_iter().map(PyFeatureBar::from_rust).collect())
    }

    /// Process a JSON array of `EventEnvelope`s in order.
    fn on_events_json(&mut self, envelopes_json: &str) -> PyResult<Vec<PyFeatureBar>> {
        let bars = self
            .inner
            .on_envelopes_json(envelopes_json)
            .map_err(feature_err_to_py)?;
        Ok(bars.into_iter().map(PyFeatureBar::from_rust).collect())
    }

    /// Flush the currently open bar(s); deterministic order by close time then symbol.
    fn finish(&mut self) -> PyResult<Vec<PyFeatureBar>> {
        let bars = self.inner.finish().map_err(feature_err_to_py)?;
        Ok(bars.into_iter().map(PyFeatureBar::from_rust).collect())
    }

    /// Clear all symbol state and bar history (configuration is preserved).
    fn reset(&mut self) {
        self.inner.reset();
    }
}

#[pyfunction]
#[pyo3(signature = (
    envelopes_json,
    interval,
    *,
    depth_levels = 5,
    funding_window = 30,
    cross_venue_window = 20,
    cross_venue_lag = 1,
    cross_venue_pairs = None,
    symbol_policies = None
))]
#[allow(clippy::too_many_arguments)] // Python signature mirrors the feature config fields.
fn compute_features_batch_json(
    envelopes_json: &str,
    interval: &str,
    depth_levels: usize,
    funding_window: usize,
    cross_venue_window: usize,
    cross_venue_lag: usize,
    cross_venue_pairs: Option<Vec<(PyInstrumentId, PyInstrumentId)>>,
    symbol_policies: Option<Vec<(PyInstrumentId, String)>>,
) -> PyResult<Vec<PyFeatureBar>> {
    let config = build_feature_config(
        interval,
        depth_levels,
        funding_window,
        cross_venue_window,
        cross_venue_lag,
        cross_venue_pairs,
        symbol_policies,
    )?;
    let bars = compute_batch_json(envelopes_json, config).map_err(feature_err_to_py)?;
    Ok(bars.into_iter().map(PyFeatureBar::from_rust).collect())
}

/// Canonical labels of all supported feature intervals.
#[pyfunction]
fn feature_intervals() -> Vec<&'static str> {
    FeatureInterval::ALL
        .iter()
        .map(|interval| interval.as_str())
        .collect()
}

fn backtest_err_to_py(err: quant_backtest::BacktestError) -> PyErr {
    use quant_backtest::BacktestError;
    let msg = err.to_string();
    match err {
        BacktestError::Event(inner) => to_py_err(inner),
        BacktestError::Arithmetic(_) => QuantArithmeticError::new_err(msg),
        BacktestError::Json(_)
        | BacktestError::InvalidConfig(_)
        | BacktestError::InvalidScenario(_)
        | BacktestError::MissingContract { .. }
        | BacktestError::OutOfOrderTimestamp { .. } => PyValueError::new_err(msg),
        _ => PyValueError::new_err(msg),
    }
}

/// Run a P6 backtest scenario JSON (with optional JSONL events overriding the
/// scenario's embedded events) and return the full result as a JSON string.
///
/// Decimals are serialized as exact strings (never floats) and the result includes
/// the deterministic `replay_hash`. Errors map to `ValueError` (malformed scenario
/// JSON, invalid configuration/scenario or out-of-order/missing-contract input),
/// `InvalidEventError` (malformed domain event) or `QuantArithmeticError` (checked
/// decimal overflow).
#[pyfunction]
#[pyo3(signature = (scenario_json, events_jsonl = None))]
fn run_backtest_scenario_json(scenario_json: &str, events_jsonl: Option<&str>) -> PyResult<String> {
    let mut scenario =
        quant_backtest::Scenario::from_json_str(scenario_json).map_err(backtest_err_to_py)?;
    if let Some(jsonl) = events_jsonl {
        scenario = scenario
            .with_events_jsonl_str(jsonl)
            .map_err(backtest_err_to_py)?;
    }
    let result = scenario.run().map_err(backtest_err_to_py)?;
    serde_json::to_string(&result).map_err(|err| SerializationError::new_err(err.to_string()))
}

/// Run a P6 scenario and return only its deterministic 32-hex replay hash.
#[pyfunction]
#[pyo3(signature = (scenario_json, events_jsonl = None))]
fn backtest_replay_hash(scenario_json: &str, events_jsonl: Option<&str>) -> PyResult<String> {
    let mut scenario =
        quant_backtest::Scenario::from_json_str(scenario_json).map_err(backtest_err_to_py)?;
    if let Some(jsonl) = events_jsonl {
        scenario = scenario
            .with_events_jsonl_str(jsonl)
            .map_err(backtest_err_to_py)?;
    }
    let result = scenario.run().map_err(backtest_err_to_py)?;
    Ok(result.replay_hash)
}

#[pyfunction]
fn schema_version() -> u16 {
    SCHEMA_VERSION
}

#[pyfunction]
fn init_logging(level: &str) -> PyResult<()> {
    let filter = tracing_subscriber::EnvFilter::try_new(level)
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    debug!(level, "rust quant core logging initialized");
    Ok(())
}

#[pymodule]
fn crypto_quant_core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    PYTHON_ERRORS
        .get_or_try_init(py, || PythonErrors::load(py))?
        .add_to_module(py, m)?;

    macro_rules! add_exception {
        ($name:ident) => {
            m.add(stringify!($name), py.get_type::<$name>())?;
        };
    }
    add_exception!(InvalidDecimalError);
    add_exception!(InvalidPrecisionError);
    add_exception!(InvalidTimestampError);
    add_exception!(SubMillisecondPrecisionError);
    add_exception!(InvalidContractSpecError);
    add_exception!(InvalidEventError);
    add_exception!(UnsupportedSchemaVersionError);
    add_exception!(SerializationError);
    add_exception!(QuantArithmeticError);
    m.add_function(wrap_pyfunction!(schema_version, m)?)?;
    m.add_function(wrap_pyfunction!(init_logging, m)?)?;
    m.add("NS_PER_MS", NS_PER_MS)?;
    m.add_class::<PyInstrumentId>()?;
    m.add_class::<PyMarketType>()?;
    m.add_class::<PyTimestampNs>()?;
    m.add_class::<PyEventTimestamps>()?;
    m.add_class::<PyPrecisionRule>()?;
    m.add_class::<PyPrecisionSpec>()?;
    m.add_class::<PyFundingSchedule>()?;
    m.add_class::<PyPerpetualDetails>()?;
    m.add_class::<PyContractSpec>()?;
    m.add_class::<PyMarginMode>()?;
    m.add_class::<PyRiskParamSource>()?;
    m.add_class::<PyOrder>()?;
    m.add_class::<PyOrderSide>()?;
    m.add_class::<PyOrderType>()?;
    m.add_class::<PyTimeInForce>()?;
    m.add_class::<PyOrderStatus>()?;
    m.add_class::<PyOrderBookLevel>()?;
    m.add_class::<PyOrderBookSnapshot>()?;
    m.add_class::<PyOrderBookDelta>()?;
    m.add_class::<PyTradeTick>()?;
    m.add_class::<PyFundingEvent>()?;
    m.add_class::<PyCandle>()?;
    m.add_class::<PyConnectionStateEvent>()?;
    m.add_class::<PyGapEvent>()?;
    m.add_class::<PyGapAction>()?;
    m.add_class::<PyTickSide>()?;
    m.add_class::<PyConnectionState>()?;
    m.add_class::<PySequenceValidator>()?;
    m.add_class::<PyL2OrderBook>()?;
    m.add_class::<PyFeatureInterval>()?;
    m.add_class::<PyFeatureValues>()?;
    m.add_class::<PyFeatureBar>()?;
    m.add_class::<PyFeatureEngine>()?;
    m.add_function(wrap_pyfunction!(compute_features_batch_json, m)?)?;
    m.add_function(wrap_pyfunction!(feature_intervals, m)?)?;
    m.add_function(wrap_pyfunction!(run_backtest_scenario_json, m)?)?;
    m.add_function(wrap_pyfunction!(backtest_replay_hash, m)?)?;
    Ok(())
}
