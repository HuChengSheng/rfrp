//! HTTP/2 visitor framing shared by the gateway and HTTPS bridges.
//! Routing, origin selection and upgraded streams remain with their owners.
use crate::interim;
use anyhow::{Context, Result};
use h2::{server::{Builder, SendResponse}, RecvStream, SendStream};
use http_body_util::BodyExt;
use hyper::{
    body::{Body as HttpBody, Bytes, Frame},
    header, Request, Response, StatusCode, Version,
};
use std::{future::{poll_fn, Future}, pin::Pin, task::{Context as TaskContext, Poll, ready}, time::SystemTime};
use tokio::{io::{AsyncRead, AsyncWrite}, sync::mpsc, task::JoinSet, time::{timeout_at, Instant}};

pub async fn serve<F>(
    socket: impl AsyncRead + AsyncWrite + Unpin,
    deadline: Instant,
    allow_connect: bool,
    dispatch: impl Fn(Request<RecvStream>, SendResponse<Bytes>) -> F,
    on_error: impl Fn(anyhow::Error),
) -> Result<()>
where F: Future<Output=Result<()>> + Send + 'static {
    let mut builder = Builder::new();
    builder.max_concurrent_streams(128)
        .max_header_list_size(64 * 1024)
        .initial_window_size(1024 * 1024)
        .initial_connection_window_size(1024 * 1024)
        .max_send_buffer_size(400 * 1024)
        .max_local_error_reset_streams(Some(1024));
    if allow_connect {
        builder.enable_connect_protocol();
    }
    let mut conn = timeout_at(deadline, builder.handshake::<_, Bytes>(socket)).await??;
    let mut streams = JoinSet::new();
    let mut first = true;
    let timer = tokio::time::sleep_until(deadline);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            biased;
            _ = &mut timer, if first => anyhow::bail!("HTTP/2 request headers timed out"),
            Some(result) = streams.join_next(), if !streams.is_empty() => {
                // Errors reset only the affected stream. Never propagate a
                // cancelled upload or a slow backend to other streams.
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => on_error(e),
                    Err(_) => on_error(anyhow::anyhow!("HTTP/2 stream task failed")),
                }
            }
            incoming = conn.accept() => {
                let Some(incoming) = incoming else { return Ok(()) };
                let (req, mut respond) = incoming?;
                first = false;
                // Include tasks still releasing work after a peer reset.
                if streams.len() >= 128 {
                    respond.send_reset(h2::Reason::REFUSED_STREAM);
                    continue;
                }
                streams.spawn(dispatch(req, respond));
            }
        }
    }
}

pub struct Upload {
    recv: RecvStream,
    data_done: bool,
    continue_tx: Option<mpsc::Sender<Response<()>>>,
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = anyhow::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>)
        -> Poll<Option<Result<Frame<Bytes>>>>
    {
        // The upstream driver first polls the upload after authorization and
        // acquiring a work stream. A visitor may wait here before sending DATA.
        if let Some(tx) = self.continue_tx.take() {
            let mut head = Response::new(());
            *head.status_mut() = StatusCode::CONTINUE;
            *head.version_mut() = Version::HTTP_2;
            let _ = tx.try_send(head);
        }
        if !self.data_done {
            if let Some(data) = ready!(self.recv.poll_data(cx)) {
                let data = data?;
                self.recv.flow_control().release_capacity(data.len())?;
                return Poll::Ready(Some(Ok(Frame::data(data))));
            }
            self.data_done = true;
        }
        Poll::Ready(ready!(self.recv.poll_trailers(cx))?.map(|h| Ok(Frame::trailers(h))))
    }

    fn is_end_stream(&self) -> bool {
        self.recv.is_end_stream()
    }
}

pub type Hints = mpsc::Sender<Response<()>>;

pub fn upload(req: Request<RecvStream>, hints: &Hints) -> Result<Request<Upload>> {
    let mut lengths = req.headers().get_all(header::CONTENT_LENGTH).iter();
    if let Some(length) = lengths.next() {
        anyhow::ensure!(lengths.next().is_none() && length.as_bytes().iter().all(u8::is_ascii_digit)
            && length.to_str().ok().and_then(|s| s.parse::<u64>().ok()).is_some(), "invalid HTTP/2 content length");
    }
    let expect = req.headers().get(header::EXPECT)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    let continue_tx = (expect && !req.body().is_end_stream()).then(|| hints.clone());
    Ok(req.map(|recv| Upload { recv, data_done: false, continue_tx }))
}

/// Pump interim HEADERS while the application waits for the origin.
/// Dropping the application future on RST_STREAM cancels only this request.
pub async fn response<B, F: Future<Output=Response<B>>>(
    respond: &mut SendResponse<Bytes>, route: impl FnOnce(Hints) -> F,
) -> Result<Option<Response<B>>> {
    // Reserve an extra slot for the gateway's optional 100 Continue.
    let (tx, mut rx) = mpsc::channel(interim::MAX_HEADS + 1);
    let response = {
        let response = route(tx);
        tokio::pin!(response);
        let mut listen = true;
        loop {
            tokio::select! {
                biased;
                _ = poll_fn(|cx| respond.poll_reset(cx)) => return Ok(None),
                msg = rx.recv(), if listen => match msg {
                    Some(info) => respond.send_informational(info)?,
                    None => listen = false,
                },
                result = &mut response => break result,
            }
        }
    };
    // The callback may have queued the last 1xx during the same poll that
    // resolved the final response. The observer guard is closed by now.
    while let Ok(info) = rx.try_recv() {
        respond.send_informational(info)?;
    }
    Ok(Some(response))
}

pub fn start<B: HttpBody<Data=Bytes>>(
    respond: &mut SendResponse<Bytes>, response: Response<B>, head: bool, upgraded: bool,
) -> Result<Option<(SendStream<Bytes>, B)>> {
    let (mut parts, body) = response.into_parts();
    parts.version = Version::HTTP_2;
    for name in ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade", "te"] {
        parts.headers.remove(name);
    }
    if !parts.headers.contains_key(header::DATE) {
        parts.headers.insert(header::DATE, httpdate::fmt_http_date(SystemTime::now()).parse()?);
    }
    let no_body = head || matches!(parts.status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    if !upgraded && !no_body && !parts.headers.contains_key(header::CONTENT_LENGTH) {
        if let Some(len) = body.size_hint().exact() {
            parts.headers.insert(header::CONTENT_LENGTH, len.into());
        }
    }
    let end = !upgraded && (no_body || body.is_end_stream());
    let send = respond.send_response(Response::from_parts(parts, ()), end)?;
    Ok((!end).then_some((send,body)))
}

pub async fn finish<B: HttpBody<Data=Bytes> + Unpin>(mut send: SendStream<Bytes>, mut body: B) -> Result<()>
where B::Error: Into<anyhow::Error> {
    loop {
        let frame = tokio::select! {
            biased;
            _ = poll_fn(|cx| send.poll_reset(cx)) => return Ok(()),
            frame = body.frame() => frame,
        };
        let Some(frame) = frame else {
            send.send_data(Bytes::new(), true)?;
            return Ok(());
        };
        match frame.map_err(Into::into)?.into_data() {
            Ok(data) => send_chunk(&mut send, data).await?,
            Err(frame) => if let Ok(trailers) = frame.into_trailers() {
                send.send_trailers(trailers)?;
                return Ok(());
            }
        }
    }
}

pub async fn send_chunk(send: &mut SendStream<Bytes>, mut bytes: Bytes) -> Result<()> {
    while !bytes.is_empty() {
        send.reserve_capacity(bytes.len().min(16 * 1024));
        if send.capacity() == 0 {
            poll_fn(|cx| send.poll_capacity(cx)).await.context("HTTP/2 stream closed")??;
        }
        let len = bytes.len().min(send.capacity());
        if len > 0 {
            send.send_data(bytes.split_to(len), false)?;
        }
    }
    Ok(())
}
