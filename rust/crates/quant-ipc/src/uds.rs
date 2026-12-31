//! Unix domain socket fallback transport.
//!
//! The subscriber side owns the listening socket ([`UdsTransport::bind`]) and
//! the publisher side connects to it ([`UdsTransport::connect`]). Both
//! directions run on dedicated blocking `std` threads:
//!
//! - **Publisher side**: `connect()` spawns a writer thread that owns the
//!   `UnixStream` and a bounded `sync_channel::<Vec<u8>>` of encoded wire
//!   frames (capacity `config.capacity`). `publish()` validates and encodes
//!   on the caller thread and enqueues with `try_send`, so it never blocks: a
//!   full channel drops the event (`PublishOutcome::Dropped(QueueFull)`), skips
//!   its transport sequence number and the consumer observes `missing_before`.
//!   The writer thread drains buffered frames before exiting when the
//!   publisher is dropped, then closes the socket.
//! - **Subscriber side**: `bind()` spawns a reader thread that blocks in
//!   `accept()`, reads `28-byte header || payload` frames, decodes and
//!   validates each envelope, and forwards events over a bounded
//!   `sync_channel::<ReceivedEvent>` (capacity `config.capacity`). When the
//!   consumer's channel is full the reader blocks in `send()`, which stalls
//!   the socket reads and applies backpressure through the kernel buffers.
//!
//! Wire format: `FrameHeader` (28 bytes, `QIPC` magic, version 1) followed by
//! the MessagePack-encoded payload from [`crate::frame::encode_frame`]. The
//! 28-byte header is not counted against `max_frame_bytes`.
//!
//! # Limitations (v1)
//!
//! - **Single connection, no reconnect.** A bound subscriber accepts exactly
//!   one publisher connection. Once that connection ends (peer close, framing
//!   error, ...) the reader exits and the subscriber drains buffered events
//!   and then reports [`IpcError::Closed`]; a new publisher cannot reconnect
//!   to the same bound transport.
//! - **EOF timing is asynchronous.** After the publisher is dropped, its
//!   writer thread first flushes the frames already accepted into the socket,
//!   and the reader thread only observes EOF (and drops its channel sender)
//!   some short moment later. Consumers must therefore poll for `Closed`
//!   (for example with `recv_timeout` in a bounded loop) instead of expecting
//!   an immediate error; buffered events are always delivered before
//!   `Closed`.
//! - **Socket path length.** `sun_path` is limited to roughly 104 bytes on
//!   macOS (108 on Linux). Use short paths such as `/tmp/qipc_<pid>_<n>.sock`.
//! - **Existing socket path.** `bind` refuses any path that already exists
//!   (without probing it), so a stale socket file left behind by a crashed
//!   process must be removed manually; dropping a bound [`UdsTransport`]
//!   unlinks the socket it created.
//! - Reader/writer threads are detached. Dropping a [`UdsTransport`] unlinks
//!   the socket file if it was bound, but endpoints (and already established
//!   connections) keep working; the reader/writer threads exit on EOF,
//!   channel disconnect, or (before `accept`) the transport being dropped.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quant_events::EventEnvelope;

use crate::config::TransportConfig;
use crate::error::{IpcError, Result};
use crate::frame::{decode_envelope, encode_frame, unix_ns_now, FrameHeader, FRAME_HEADER_LEN};
use crate::metrics::{MetricsHandle, TransportMetrics};
use crate::transport::{
    DropReason, PublishOutcome, ReceivedEvent, SequenceTracker, Transport, TransportKind,
    TransportPublisher, TransportSubscriber,
};

/// Retry interval used while waiting for a subscriber socket to appear.
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// Which side of the socket a transport endpoint represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// Owns the listening socket; can hand out a subscriber.
    Bound,
    /// Owns a connected socket; can hand out a publisher.
    Connected,
}

/// Unix domain socket transport endpoint.
///
/// A transport created with [`UdsTransport::bind`] owns the listening socket
/// and yields a single [`UdsSubscriber`]; one created with
/// [`UdsTransport::connect`] owns the connected socket and yields a single
/// [`UdsPublisher`].
#[derive(Debug)]
pub struct UdsTransport {
    path: PathBuf,
    name: String,
    config: TransportConfig,
    metrics: MetricsHandle,
    role: Role,
    events: Mutex<Option<Receiver<ReceivedEvent>>>,
    frames: Mutex<Option<SyncSender<Vec<u8>>>>,
    writer_done: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl UdsTransport {
    /// Bind the subscriber-side listening socket.
    ///
    /// Fails with [`IpcError::Config`] when `path` is empty or already
    /// exists (stale socket files must be removed manually) and with
    /// [`IpcError::Io`] when binding fails.
    pub fn bind(path: impl AsRef<Path>, config: TransportConfig) -> Result<Self> {
        config.validate()?;
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(IpcError::Config("uds socket path must not be empty".into()));
        }
        if path.exists() {
            return Err(IpcError::Config(format!(
                "uds socket path already exists: {} (remove a stale socket file if no subscriber is running)",
                path.display()
            )));
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        let channel_capacity = config.capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel::<ReceivedEvent>(channel_capacity);
        let metrics = MetricsHandle::new(config.capacity);
        let reader_metrics = metrics.clone();
        let reader_config = config.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        if let Err(error) = std::thread::Builder::new()
            .name("qipc-uds-reader".to_owned())
            .spawn(move || {
                reader_loop(listener, sender, reader_metrics, reader_config, reader_stop);
            })
        {
            let _ = std::fs::remove_file(path);
            return Err(IpcError::Io(error));
        }
        Ok(Self {
            path: path.to_path_buf(),
            name: path.to_string_lossy().into_owned(),
            config,
            metrics,
            role: Role::Bound,
            events: Mutex::new(Some(receiver)),
            frames: Mutex::new(None),
            writer_done: Arc::new(AtomicBool::new(false)),
            stop,
        })
    }

    /// Connect the publisher-side socket.
    ///
    /// Retries `UnixStream::connect` roughly every 10 ms until the socket
    /// accepts the connection or `config.connect_timeout` elapses. On timeout
    /// the last I/O error is returned as [`IpcError::Io`].
    pub fn connect(path: impl AsRef<Path>, config: TransportConfig) -> Result<Self> {
        config.validate()?;
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(IpcError::Config("uds socket path must not be empty".into()));
        }
        let stream = connect_with_retry(path, config.connect_timeout)?;
        let channel_capacity = config.capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(channel_capacity);
        let metrics = MetricsHandle::new(config.capacity);
        let writer_metrics = metrics.clone();
        let writer_done = Arc::new(AtomicBool::new(false));
        let writer_done_thread = Arc::clone(&writer_done);
        if let Err(error) = std::thread::Builder::new()
            .name("qipc-uds-writer".to_owned())
            .spawn(move || writer_loop(stream, receiver, writer_metrics, writer_done_thread))
        {
            return Err(IpcError::Io(error));
        }
        Ok(Self {
            path: path.to_path_buf(),
            name: path.to_string_lossy().into_owned(),
            config,
            metrics,
            role: Role::Connected,
            events: Mutex::new(None),
            frames: Mutex::new(Some(sender)),
            writer_done,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Socket path this endpoint is bound to or connected to.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Transport configuration used to create this endpoint.
    #[must_use]
    pub fn config(&self) -> &TransportConfig {
        &self.config
    }

    /// Snapshot of the shared transport counters.
    #[must_use]
    pub fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }
}

impl Drop for UdsTransport {
    fn drop(&mut self) {
        if self.role == Role::Bound {
            self.stop.store(true, Ordering::Relaxed);
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// UDS publisher endpoint.
#[derive(Debug)]
pub struct UdsPublisher {
    sender: Option<SyncSender<Vec<u8>>>,
    writer_done: Arc<AtomicBool>,
    next_seq: u64,
    max_frame_bytes: usize,
    metrics: MetricsHandle,
}

/// UDS subscriber endpoint.
#[derive(Debug)]
pub struct UdsSubscriber {
    receiver: Receiver<ReceivedEvent>,
    metrics: MetricsHandle,
}

impl Transport for UdsTransport {
    type Publisher = UdsPublisher;
    type Subscriber = UdsSubscriber;

    fn kind(&self) -> TransportKind {
        TransportKind::Uds
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn publisher(&mut self) -> Result<Self::Publisher> {
        if self.role == Role::Bound {
            return Err(IpcError::Config(format!(
                "uds transport bound to {} can only create a subscriber",
                self.name
            )));
        }
        let sender = self
            .frames
            .lock()
            .map_err(|_| IpcError::Config("uds publisher lock poisoned".into()))?
            .take()
            .ok_or_else(|| IpcError::AlreadyClaimed("uds publisher".into()))?;
        Ok(UdsPublisher {
            sender: Some(sender),
            writer_done: Arc::clone(&self.writer_done),
            next_seq: 1,
            max_frame_bytes: self.config.max_frame_bytes,
            metrics: self.metrics.clone(),
        })
    }

    fn subscriber(&mut self) -> Result<Self::Subscriber> {
        if self.role == Role::Connected {
            return Err(IpcError::Config(format!(
                "uds transport connected to {} can only create a publisher",
                self.name
            )));
        }
        let receiver = self
            .events
            .lock()
            .map_err(|_| IpcError::Config("uds subscriber lock poisoned".into()))?
            .take()
            .ok_or_else(|| IpcError::AlreadyClaimed("uds subscriber".into()))?;
        Ok(UdsSubscriber {
            receiver,
            metrics: self.metrics.clone(),
        })
    }
}

impl TransportPublisher for UdsPublisher {
    fn publish(&mut self, envelope: EventEnvelope) -> Result<PublishOutcome> {
        envelope.validate()?;
        if self.metrics.is_closed() {
            return Err(IpcError::Closed);
        }
        let seq = self.next_seq;
        let frame = encode_frame(seq, unix_ns_now(), &envelope, self.max_frame_bytes)?;
        // The sequence number is consumed only once encoding succeeded; a
        // drop below therefore still advances it so the consumer sees a gap.
        self.next_seq = self.next_seq.saturating_add(1);
        let frame_len = frame.len();
        let Some(sender) = self.sender.as_ref() else {
            return Err(IpcError::Closed);
        };
        match sender.try_send(frame) {
            Ok(()) => {
                self.metrics.record_published(frame_len);
                Ok(PublishOutcome::Delivered)
            }
            Err(TrySendError::Full(_frame)) => {
                self.metrics.record_dropped();
                Ok(PublishOutcome::Dropped(DropReason::QueueFull))
            }
            Err(TrySendError::Disconnected(_frame)) => {
                self.metrics.mark_closed();
                Err(IpcError::Closed)
            }
        }
    }

    fn flush(&mut self, timeout: Duration) -> Result<()> {
        // Dropping the sender makes the writer thread drain accepted frames,
        // close the socket, and mark `writer_done`.
        drop(self.sender.take());
        let deadline = Instant::now() + timeout;
        while !self.writer_done.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err(IpcError::Timeout);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Uds
    }
}

impl TransportSubscriber for UdsSubscriber {
    fn try_recv(&mut self) -> Result<Option<ReceivedEvent>> {
        match self.receiver.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.metrics.mark_closed();
                Err(IpcError::Closed)
            }
        }
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<ReceivedEvent>> {
        if timeout.is_zero() {
            return self.try_recv();
        }
        match self.receiver.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.metrics.mark_closed();
                Err(IpcError::Closed)
            }
        }
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Uds
    }
}

/// Connect to `path`, retrying until `timeout` elapses.
fn connect_with_retry(path: &Path, timeout: Duration) -> Result<UnixStream> {
    let started = Instant::now();
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    return Err(IpcError::Io(error));
                }
                let remaining = timeout.saturating_sub(elapsed);
                std::thread::sleep(remaining.min(CONNECT_RETRY_INTERVAL));
            }
        }
    }
}

/// Publisher-side writer thread: drains accepted frames to the socket and
/// closes the connection when the channel disconnects.
fn writer_loop(
    mut stream: UnixStream,
    receiver: Receiver<Vec<u8>>,
    metrics: MetricsHandle,
    writer_done: Arc<AtomicBool>,
) {
    // `for` keeps draining frames that were already accepted before the
    // publisher dropped its sender, so every `Delivered` event is flushed.
    for frame in receiver {
        if stream.write_all(&frame).is_err() {
            metrics.record_error();
            metrics.mark_closed();
            break;
        }
    }
    // `stream` is dropped here, closing the connection (peer sees EOF).
    writer_done.store(true, Ordering::Release);
}

/// Outcome of trying to read a complete frame header.
enum HeaderRead {
    /// A full 28-byte header was read.
    Complete,
    /// The peer closed the connection cleanly at a frame boundary.
    PeerClosed,
    /// An I/O error or a mid-header EOF occurred.
    Failed,
}

/// Read exactly one frame header, distinguishing a clean EOF at a frame
/// boundary from a truncated header or I/O error.
fn read_header(stream: &mut UnixStream, buffer: &mut [u8; FRAME_HEADER_LEN]) -> HeaderRead {
    let mut filled = 0;
    while filled < FRAME_HEADER_LEN {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => {
                return if filled == 0 {
                    HeaderRead::PeerClosed
                } else {
                    HeaderRead::Failed
                };
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return HeaderRead::Failed,
        }
    }
    HeaderRead::Complete
}

/// Subscriber-side reader thread: accepts one publisher connection and
/// forwards decoded events to the subscriber channel.
fn reader_loop(
    listener: UnixListener,
    sender: SyncSender<ReceivedEvent>,
    metrics: MetricsHandle,
    config: TransportConfig,
    stop: Arc<AtomicBool>,
) {
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _address)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if stop.load(Ordering::Relaxed) {
                    metrics.mark_closed();
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                metrics.record_error();
                metrics.mark_closed();
                return;
            }
        }
    };
    if stream.set_nonblocking(false).is_err() {
        metrics.record_error();
        metrics.mark_closed();
        return;
    }
    // Single-connection v1: stop listening as soon as the publisher is in.
    drop(listener);

    let mut tracker = SequenceTracker::default();
    let mut header_bytes = [0u8; FRAME_HEADER_LEN];
    loop {
        match read_header(&mut stream, &mut header_bytes) {
            HeaderRead::Complete => {}
            HeaderRead::PeerClosed => {
                metrics.mark_closed();
                break;
            }
            HeaderRead::Failed => {
                metrics.record_error();
                metrics.mark_closed();
                break;
            }
        }
        let header = match FrameHeader::decode(&header_bytes, config.max_frame_bytes) {
            Ok(header) => header,
            Err(_) => {
                // Framing can no longer be trusted: stop reading.
                metrics.record_error();
                metrics.mark_closed();
                break;
            }
        };
        let mut payload = vec![0u8; header.payload_len as usize];
        if stream.read_exact(&mut payload).is_err() {
            metrics.record_error();
            metrics.mark_closed();
            break;
        }
        let envelope = match decode_envelope(&payload, config.max_frame_bytes) {
            Ok(envelope) => envelope,
            Err(_) => {
                // The frame itself was consumed cleanly; skip it. The tracker
                // is not updated, so the next valid frame reports the skipped
                // transport sequence in `missing_before`.
                metrics.record_decode_error();
                continue;
            }
        };
        let missing_before = tracker.observe(header.transport_seq, &metrics);
        metrics.record_received(payload.len());
        let event = ReceivedEvent {
            transport_seq: header.transport_seq,
            sent_unix_ns: header.sent_unix_ns,
            receive_unix_ns: unix_ns_now(),
            missing_before,
            envelope,
        };
        // Blocks while the consumer's channel is full (socket backpressure).
        if sender.send(event).is_err() {
            // Subscriber endpoint dropped.
            break;
        }
    }
    // `stream` and `sender` drop here; the subscriber channel disconnects
    // after any events already buffered in it have been drained.
}
