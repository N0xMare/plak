//! Observe write activity and H1 flushes without inspecting request bytes.

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{IoDetail, RequestBody, RequestIo};

impl RequestIo {
    fn observe_write(&self, result: &Poll<io::Result<usize>>) {
        match result {
            Poll::Ready(Ok(n)) if *n > 0 => {
                let progress = self.slot.current();
                progress.started.store(true, Ordering::Release);
                if !progress.http2 {
                    progress.record_write_progress();
                }
            }
            Poll::Ready(Err(error)) => self.record_error(error),
            _ => {}
        }
    }

    fn record_error(&self, error: &io::Error) {
        let _ = self.slot.current().wire_io.set(IoDetail::from_error(error));
    }
}

impl AsyncRead for RequestIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let available = buf.remaining();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        match &result {
            Poll::Ready(Ok(())) if available != 0 && available == buf.remaining() => {
                let _ = self.slot.current().wire_io.set(IoDetail::EOF);
            }
            Poll::Ready(Err(error)) => self.record_error(error),
            _ => {}
        }
        result
    }
}

impl AsyncWrite for RequestIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.observe_write(&result);
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.observe_write(&result);
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        match &result {
            Poll::Ready(Ok(())) => {
                let progress = self.slot.current();
                if !progress.http2
                    && progress.started.load(Ordering::Acquire)
                    && progress.consumed.load(Ordering::Acquire)
                {
                    progress.mark_complete();
                }
            }
            Poll::Ready(Err(error)) => self.record_error(error),
            Poll::Pending => {}
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.bytes.is_empty() {
            return Poll::Ready(None);
        }
        // An unpolled tail proves an interrupted upload could not have arrived
        // whole. On H2, polling also reflects stream flow-control progress.
        let size = self.bytes.len().min(16 * 1024);
        let data = self.bytes.split_to(size);
        if self.progress.http2 {
            self.progress.record_write_progress();
        }
        if self.bytes.is_empty() {
            self.progress.mark_consumed();
        }
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(u64::try_from(self.bytes.len()).unwrap_or(u64::MAX))
    }
}
