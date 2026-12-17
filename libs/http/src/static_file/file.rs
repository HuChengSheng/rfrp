use super::{media::Policy, Body};
use futures_util::{stream, Stream};
use http::{header, HeaderMap, HeaderValue, Response, StatusCode};
use http_body_util::BodyExt;
use http_serve::{BoxError, Entity};
use hyper::body::Bytes;
use std::{
    fs::File,
    io,
    ops::Range,
    path::Path,
    pin::Pin,
    sync::Arc,
    time::SystemTime,
};

mod multipart;

#[derive(Clone)]
pub(super) struct OpenFile {
    file: Arc<File>,
    len: u64,
    modified: Option<SystemTime>,
    content_type: HeaderValue,
    policy: Policy,
}

impl OpenFile {
    pub(super) fn new(file: File, path: &Path, policy: Policy) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let content_type = policy.content_type(path, &file)?;
        let modified = metadata.modified().ok().and_then(super::http_modified);
        Ok(Self {
            file: Arc::new(file),
            len: metadata.len(),
            modified,
            content_type,
            policy,
        })
    }

    pub(super) fn response(self, mut request: http::Request<()>) -> Response<Body> {
        let headers = request.headers_mut();
        let compat = matches!(self.policy, Policy::Frp);
        if compat && headers.contains_key(header::IF_MATCH) {
            headers.remove(header::IF_UNMODIFIED_SINCE);
        }
        let date = |value: &HeaderValue| {
            value
                .to_str()
                .ok()
                .and_then(|s| httpdate::parse_http_date(s).ok())
        };
        for name in [header::IF_MODIFIED_SINCE, header::IF_UNMODIFIED_SINCE] {
            if headers.get(&name).is_some_and(|v| date(v).is_none()) {
                headers.remove(name);
            }
        }
        if self
            .modified
            .is_some_and(|m| headers.get(header::IF_RANGE).and_then(date) == Some(m))
        {
            headers.remove(header::IF_RANGE);
        }
        let mut multi = None;
        let mut missed = false;
        if let Some(value) = headers.remove(header::RANGE) {
            // The entity has no ETag. Only the exact HTTP date above can
            // satisfy If-Range. A stale validator skips even invalid ranges.
            if !headers.contains_key(header::IF_RANGE) {
                let requested = value
                    .to_str()
                    .ok()
                    .and_then(|s| normalize_ranges(s, self.len));
                match requested {
                    Some(Ranges::Selected(ranges)) if compat && ranges.len() > 1 => {
                        multi = Some((self.clone(), ranges));
                    }
                    Some(Ranges::Selected(ranges)) if !ranges.is_empty() => {
                        let offsets = ranges
                            .iter()
                            .map(|r| format!("{}-{}", r.start, r.end - 1))
                            .collect::<Vec<_>>()
                            .join(",");
                        headers.insert(
                            header::RANGE,
                            format!("bytes={offsets}").parse().expect("numeric ranges"),
                        );
                    }
                    Some(Ranges::Selected(_)) => {}
                    invalid => {
                        missed = matches!(invalid, Some(Ranges::Missed));
                        headers.insert(
                            header::RANGE,
                            format!("bytes={}-", self.len)
                                .parse()
                                .expect("numeric length"),
                        );
                    }
                }
            }
        }
        let mut res = http_serve::serve(self, &request).map(BodyExt::boxed_unsync);
        if compat {
            match res.status() {
                StatusCode::OK => {
                    if let Some((file, ranges)) = multi {
                        return multipart::reply(file, ranges, res);
                    }
                }
                StatusCode::PRECONDITION_FAILED => {
                    res.headers_mut().remove(header::ACCEPT_RANGES);
                    *res.body_mut() = super::response(res.status(), Bytes::new()).into_body();
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    let message = if missed {
                        "invalid range: failed to overlap\n"
                    } else {
                        res.headers_mut().remove(header::CONTENT_RANGE);
                        "invalid range\n"
                    };
                    let headers = res.headers_mut();
                    headers.remove(header::LAST_MODIFIED);
                    headers.remove(header::ACCEPT_RANGES);
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/plain; charset=utf-8"),
                    );
                    headers.insert(
                        header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    );
                    *res.body_mut() = super::response(res.status(), message.into()).into_body();
                }
                _ => {}
            }
        }
        res
    }
}

enum Ranges {
    Selected(Vec<Range<u64>>),
    Missed,
}

// Clamp offsets before passing them to the HTTP range encoder. Go accepts
// oversized suffixes and ignores a set of ranges larger than the file itself.
fn normalize_ranges(header: &str, len: u64) -> Option<Ranges> {
    if header.is_empty() {
        return Some(Ranges::Selected(Vec::new()));
    }
    let mut ranges = Vec::new();
    let mut missed = false;
    let mut total = 0u64;
    let number = |s: &str| s.parse::<i64>().ok().and_then(|n| u64::try_from(n).ok());
    for range in header
        .strip_prefix("bytes=")?
        .split(',')
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        let (start, end) = range.split_once('-')?;
        let start = start.trim();
        let end = end.trim();
        let (first, last) = if start.is_empty() {
            if end.starts_with('-') {
                return None;
            }
            let count = number(end)?.min(len);
            if count == 0 {
                missed = true;
                continue;
            }
            (len - count, len - 1)
        } else {
            let first = number(start)?;
            if first >= len {
                missed = true;
                continue;
            }
            let last = if end.is_empty() {
                len - 1
            } else {
                number(end)?.min(len - 1)
            };
            if last < first {
                return None;
            }
            (first, last)
        };
        total = total.saturating_add(last - first + 1);
        // Bound per-request file reads and part headers. Fall back to a
        // complete representation when the client asks for too many parts.
        if ranges.len() >= 128 || total > len {
            return Some(Ranges::Selected(Vec::new()));
        }
        ranges.push(first..last + 1);
    }
    if ranges.is_empty() && missed && len > 0 {
        return Some(Ranges::Missed);
    }
    Some(Ranges::Selected(ranges))
}

impl Entity for OpenFile {
    type Data = Bytes;
    type Error = BoxError;
    fn len(&self) -> u64 {
        self.len
    }
    fn etag(&self) -> Option<HeaderValue> {
        None
    }
    fn last_modified(&self) -> Option<SystemTime> {
        self.modified
    }
    fn add_headers(&self, headers: &mut HeaderMap) {
        headers.insert(header::CONTENT_TYPE, self.content_type.clone());
    }

    fn get_range(
        &self,
        range: Range<u64>,
    ) -> Pin<Box<dyn Stream<Item = Result<Bytes, BoxError>> + Send + Sync>> {
        // rfrpc also uses a current-thread executor. Each bounded file read goes to
        // Tokio's blocking pool and uses the already-authorized file descriptor.
        Box::pin(stream::try_unfold(
            (self.file.clone(), range),
            |(file, range)| async move {
                if range.is_empty() {
                    return Ok(None);
                }
                tokio::task::spawn_blocking(move || {
                    let mut data = vec![0; (range.end - range.start).min(64 * 1024) as usize];
                    #[cfg(unix)]
                    let count =
                        std::os::unix::fs::FileExt::read_at(&*file, &mut data, range.start)?;
                    #[cfg(windows)]
                    let count =
                        std::os::windows::fs::FileExt::seek_read(&*file, &mut data, range.start)?;
                    if count == 0 {
                        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
                    }
                    data.truncate(count);
                    Ok(Some((
                        Bytes::from(data),
                        (file, range.start + count as u64..range.end),
                    )))
                })
                .await?
            },
        ))
    }
}
