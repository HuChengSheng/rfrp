use std::{
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use anyhow::Result;
use futures::io::{AsyncRead, AsyncWrite};
use hyper::{
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    Request, Response,
};
use hyper_util::rt::TokioIo;
use tokio::{sync::oneshot, task::JoinSet, time::timeout};
use tokio_util::compat::FuturesAsyncReadCompatExt;

// Hyper releases the request body after encoding its final frame (including
// trailers), or immediately after encoding the headers of a bodyless request.
struct Upload {
    body: super::Body,
    declared: super::trailers::Declared,
    finished: Arc<AtomicBool>,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = anyhow::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        result.map(|frame| frame.map(|result| result.map(|frame| self.declared.filter(frame))))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Release);
    }
}

struct RequestStream {
    work: crate::work::Meter,
    finished: Arc<AtomicBool>,
    flushed: Option<oneshot::Sender<()>>,
}

impl AsyncRead for RequestStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.work).poll_read(cx, buf)
    }
}

impl AsyncWrite for RequestStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.work).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.work).poll_flush(cx);
        // Body consumption alone doesn't account for buffered HTTP framing or
        // tunnel backpressure. Arm the timer only after the final flush.
        if matches!(result, Poll::Ready(Ok(()))) && self.finished.load(Ordering::Acquire) {
            if let Some(flushed) = self.flushed.take() {
                let _ = flushed.send(());
            }
        }
        result
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.work).poll_close(cx)
    }
}

pub(super) async fn send(
    work: crate::work::Meter,
    request: Request<super::Body>,
    declared: super::trailers::Declared,
    header_timeout: Duration,
    scope: impl Send + 'static,
    closed: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<Option<Response<Incoming>>> {
    let finished = Arc::new(AtomicBool::new(false));
    let (notify, flushed) = oneshot::channel();
    let stream = RequestStream {
        work,
        finished: finished.clone(),
        flushed: Some(notify),
    };
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream.compat())).await?;
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        let _scope = scope;
        tokio::select! {
            _ = closed => {}
            _ = connection.with_upgrades() => {}
        }
    });

    let response = sender.send_request(request.map(|body| Upload { body, declared, finished }));
    tokio::pin!(response);
    let headers = tokio::select! {
        biased;
        result = &mut response => result?,
        Ok(()) = flushed => match timeout(header_timeout, response).await {
            Ok(result) => result?,
            Err(_) => return Ok(None),
        },
    };
    // A timeout or cancelled request drops the driver and its work stream.
    // After final headers, the driver still owns the response body or upgrade.
    driver.detach_all();
    Ok(Some(headers))
}
