//! Preserve the requested order, including repeated or adjacent parts.
//! http-serve normally sends the whole file when multipart overhead is high.
use super::{Body, OpenFile};
use futures_util::{stream, StreamExt, TryStreamExt};
use http::{header, Response, StatusCode};
use http_body_util::{BodyExt, StreamBody};
use http_serve::{BoxError, Entity};
use hyper::body::{Bytes, Frame};
use rand::{rngs::OsRng, RngCore};
use std::ops::Range;

pub(super) fn reply(
    file: OpenFile,
    ranges: Vec<Range<u64>>,
    full: Response<Body>,
) -> Response<Body> {
    let mut seed = [0u8; 16];
    if OsRng.try_fill_bytes(&mut seed).is_err() {
        return full;
    }
    let boundary = format!("{:032x}", u128::from_be_bytes(seed));
    let end = Bytes::from(format!("\r\n--{boundary}--\r\n"));
    let mut length = end.len() as u64;
    let mut parts = Vec::with_capacity(ranges.len());
    let mime = file.content_type.to_str().expect("static MIME type");
    for range in ranges {
        let newline = if parts.is_empty() { "" } else { "\r\n" };
        let prefix = Bytes::from(format!(
            "{newline}--{boundary}\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: {mime}\r\n\r\n",
            range.start, range.end - 1, file.len,
        ));
        let Some(next) = length
            .checked_add(prefix.len() as u64)
            .and_then(|n| n.checked_add(range.end - range.start))
        else {
            return full;
        };
        length = next;
        parts.push((prefix, range));
    }
    // Only poll one range at a time. Superseding the unpolled full body
    // does not schedule a read of the complete file.
    let stream = stream::iter(parts)
        .flat_map(move |(prefix, range)| {
            stream::iter([Ok::<_, BoxError>(prefix)]).chain(file.get_range(range))
        })
        .chain(stream::iter([Ok(end)]))
        .map_ok(Frame::data);
    let mut res = full.map(|_| StreamBody::new(stream).boxed_unsync());
    *res.status_mut() = StatusCode::PARTIAL_CONTENT;
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_LENGTH, length.into());
    headers.insert(
        header::CONTENT_TYPE,
        format!("multipart/byteranges; boundary={boundary}")
            .parse()
            .expect("ASCII MIME boundary"),
    );
    res
}
