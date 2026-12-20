//! Frames over a byte stream: one task writes queued frames, the other end of
//! the connection reads them one at a time.

use crate::protocol::frame::{FrameError, FrameReader, decode, encode};
use plakous::model::CancellationToken;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// Drain queued refusals before close and bound each write to a stalled peer.
pub(crate) async fn write_frames<W, T>(
    mut writer: W,
    mut control: mpsc::UnboundedReceiver<T>,
    closer: CancellationToken,
    written_frame: impl Fn(&T),
) where
    W: AsyncWrite + Unpin,
    T: Serialize,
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
        let Ok(bytes) = encode(&frame) else {
            continue;
        };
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
