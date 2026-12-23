//! Typed in-process WebSocket handle backing `HomeHost::Socket`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use plakd_core::{Error, Result as CoreResult};
use tokio::sync::{mpsc, oneshot};

const WS_OUTBOUND_CAPACITY: usize = 1024;

/// Outbound frames + close channel returned to the WebSocket pump task for an
/// accepted `/wire` client connection.
pub struct NativeSocketStreams {
    /// Accepted socket handle used for subsequent `HomeActor::message`/`closed` calls.
    pub socket: NativeSocket,
    /// Ordered outbound text frames produced by `HomeSockets`.
    pub frames_rx: mpsc::Receiver<String>,
    /// Dedicated close signal `(code, reason)` that bypasses data backpressure.
    pub close_rx: oneshot::Receiver<(u16, String)>,
}

struct NativeSocketInner {
    id: u64,
    tag: String,
    open: AtomicBool,
    buffered_bytes: AtomicU64,
    attachment: Mutex<Option<String>>,
    frames_tx: mpsc::Sender<String>,
    close_tx: Mutex<Option<oneshot::Sender<(u16, String)>>>,
}

/// Typed in-process WebSocket handle backing `HomeHost::Socket`.
#[derive(Clone)]
pub struct NativeSocket(Arc<NativeSocketInner>);

impl NativeSocket {
    pub(super) fn new(id: u64, tag: String) -> (Self, NativeSocketStreams) {
        let (frames_tx, frames_rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (close_tx, close_rx) = oneshot::channel();
        let socket = Self(Arc::new(NativeSocketInner {
            id,
            tag,
            open: AtomicBool::new(true),
            buffered_bytes: AtomicU64::new(0),
            attachment: Mutex::new(None),
            frames_tx,
            close_tx: Mutex::new(Some(close_tx)),
        }));
        let streams = NativeSocketStreams {
            socket: socket.clone(),
            frames_rx,
            close_rx,
        };
        (socket, streams)
    }

    /// Stable socket identifier within this host activation.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// True while the socket has not been closed.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.0.open.load(Ordering::Acquire)
    }

    /// Queued outbound bytes not yet written to the WebSocket sink.
    #[must_use]
    pub fn buffered_bytes(&self) -> u64 {
        self.0.buffered_bytes.load(Ordering::Acquire)
    }

    /// Called by the WebSocket writer task once a frame of `len` bytes has been
    /// written to the underlying sink.
    pub fn release_buffered(&self, len: usize) {
        let delta = u64::try_from(len).unwrap_or(u64::MAX);
        let _ = self
            .0
            .buffered_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(delta))
            });
    }

    /// Marks the socket closed and delivers `(code, reason)` to the writer task.
    pub fn close_with(&self, code: u16, reason: &str) {
        if self.0.open.swap(false, Ordering::AcqRel)
            && let Some(tx) = self
                .0
                .close_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            let _ = tx.send((code, reason.to_owned()));
        }
    }

    /// Marks the socket closed without sending another close frame (e.g. peer closed).
    pub fn mark_closed(&self) {
        self.0.open.store(false, Ordering::Release);
    }

    pub(super) fn tag(&self) -> &str {
        &self.0.tag
    }

    pub(super) fn attachment(&self) -> Option<String> {
        self.0
            .attachment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_attachment(&self, value: String) {
        *self
            .0
            .attachment
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    pub(super) fn enqueue_frames(&self, frames: &[String]) -> CoreResult<()> {
        if !self.is_open() {
            return Ok(());
        }
        for frame in frames {
            let bytes = u64::try_from(frame.len()).unwrap_or(u64::MAX);
            self.0.buffered_bytes.fetch_add(bytes, Ordering::AcqRel);
            if self.0.frames_tx.try_send(frame.clone()).is_err() {
                self.release_buffered(frame.len());
                self.close_with(1011, "socket output full");
                return Err(Error::Protocol("socket send failed"));
            }
        }
        Ok(())
    }
}
