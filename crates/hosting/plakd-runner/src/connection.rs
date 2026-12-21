//! Frames over a byte stream: one task writes queued frames, the other end of
//! the connection reads them one at a time.

use crate::protocol::frame::{FrameError, FrameReader, decode, encode};
use plakous::model::CancellationToken;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::protocol::RunnerFrame;
pub(crate) type Queued<T> = (T, Vec<u8>, tokio::sync::OwnedSemaphorePermit);

#[derive(Clone)]
pub(crate) struct Sender<T = RunnerFrame> {
    queue: mpsc::Sender<Queued<T>>,
    bytes: std::sync::Arc<tokio::sync::Semaphore>,
    closer: CancellationToken,
}

pub(crate) fn outgoing<T>(closer: CancellationToken) -> (Sender<T>, mpsc::Receiver<Queued<T>>) {
    let (queue, receiver) = mpsc::channel(256);
    let bytes = std::sync::Arc::new(tokio::sync::Semaphore::new(32 * 1024 * 1024));
    (
        Sender {
            queue,
            bytes,
            closer,
        },
        receiver,
    )
}

impl<T: Serialize> Sender<T> {
    pub(crate) fn close(&self) {
        self.closer.cancel();
    }
    pub(crate) fn send(&self, frame: T) -> Result<(), ()> {
        if let Ok(bytes) = encode(&frame)
            && let Ok(size) = u32::try_from(bytes.len())
            && let Ok(permit) = self.bytes.clone().try_acquire_many_owned(size)
            && self.queue.try_send((frame, bytes, permit)).is_ok()
        {
            return Ok(());
        }
        self.closer.cancel();
        Err(())
    }
}

/// Drain queued refusals before close and bound each write to a stalled peer.
pub(crate) async fn write_frames<W, T>(
    mut writer: W,
    mut control: mpsc::Receiver<Queued<T>>,
    closer: CancellationToken,
    written_frame: impl Fn(&T),
) where
    W: AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::select! {
            biased;
            frame = control.recv() => frame,
            () = closer.cancelled() => None,
        };
        let Some(frame) = frame else {
            break;
        };
        let (frame, bytes, _permit) = frame;
        let written = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        })
        .await;
        if !matches!(written, Ok(Ok(()))) {
            closer.cancel();
            break;
        }
        written_frame(&frame);
    }
    let _ = writer.shutdown().await;
}

/// Whether `frame` fits in one frame.
pub(crate) fn fits(frame: &impl Serialize) -> bool {
    encode(frame).is_ok()
}

#[test]
fn a_full_writer_closes_instead_of_growing() {
    let closer = CancellationToken::new();
    let (mut sender, _receiver) = outgoing(closer.clone());
    sender.bytes = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
    assert!(sender.send("12345678").is_ok());
    assert!(sender.send("12345678").is_err());
    assert!(closer.is_cancelled());
}

/// The reading half of a connection.
pub(crate) struct FrameStream<R> {
    reader: R,
    frames: FrameReader,
    buffer: Box<[u8]>,
    /// A framing error left the stream without frame boundaries.
    broken: bool,
}

impl<R: AsyncRead + Unpin> FrameStream<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            frames: FrameReader::new(),
            buffer: vec![0_u8; 64 * 1024].into_boxed_slice(),
            broken: false,
        }
    }

    /// The next frame; `None` once the stream ended or broke. A body that
    /// does not decode is one error and the stream goes on; an oversized
    /// prefix is the last answer, since nothing after it can be framed.
    pub(crate) async fn next<T: DeserializeOwned>(&mut self) -> Option<Result<T, FrameError>> {
        if self.broken {
            return None;
        }
        loop {
            match self.frames.next_frame() {
                Ok(Some(body)) => return Some(decode(&body)),
                Ok(None) => {}
                Err(error) => {
                    self.broken = true;
                    return Some(Err(error));
                }
            }
            match self.reader.read(&mut self.buffer).await {
                Ok(0) | Err(_) => return None,
                Ok(read) => self.frames.push(&self.buffer[..read]),
            }
        }
    }
}
