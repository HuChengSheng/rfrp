use super::{profile_error, reply, Reply};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header, Method, Request, StatusCode,
};
use std::{fmt::Write, time::Duration};
use tokio::{sync::Semaphore, time::timeout};

const MAX_INPUT: usize = 64 * 1024;
const MAX_ADDRESSES: usize = 4096;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
static SLOT: Semaphore = Semaphore::const_new(1);

// Go pprof sends raw '+' separators, including in POST bodies.
fn address(word: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(word).ok()?;
    let (digits, radix) = match word {
        [b'0', b'x' | b'X', ..] => (&text[2..], 16),
        [b'0', b'o' | b'O', ..] => (&text[2..], 8),
        [b'0', b'b' | b'B', ..] => (&text[2..], 2),
        [b'0', ..] => (text, 8),
        _ => (text, 10),
    };
    usize::from_str_radix(digits, radix)
        .ok()
        .filter(|pc| *pc != 0)
}

fn resolve(input: &[u8]) -> Reply {
    let mut out = String::from("num_symbols: 1\n");
    for word in input.split(|b| *b == b'+') {
        let Some(pc) = address(word) else { continue };
        let mut name = None;
        backtrace::resolve(pc as *mut _, |frame| {
            if name.is_none() {
                name = frame.name().map(|symbol| symbol.to_string());
            }
        });
        if let Some(name) = name {
            let name = field(&name);
            if out.len() + name.len() + 20 > MAX_OUTPUT {
                return profile_error(StatusCode::PAYLOAD_TOO_LARGE, "symbol response too large\n");
            }
            writeln!(out, "{pc:#x} {name}").unwrap();
        }
    }
    let mut res = reply(StatusCode::OK, out);
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    res
}

// The legacy pprof reader limits a line (function plus file) to 64 KiB.
pub(super) fn field(value: &str) -> std::borrow::Cow<'_, str> {
    let value = &value[..value.floor_char_boundary(24 * 1024)];
    if value.contains(char::is_control) {
        value.replace(char::is_control, " ").into()
    } else {
        value.into()
    }
}

pub(super) async fn lookup(req: Request<Incoming>) -> Reply {
    let input = if req.method() == Method::POST {
        let body = Limited::new(req.into_body(), MAX_INPUT);
        match timeout(Duration::from_secs(5), body.collect()).await {
            Ok(Ok(data)) => data.to_bytes(),
            Ok(Err(e)) if e.is::<LengthLimitError>() => {
                return profile_error(StatusCode::PAYLOAD_TOO_LARGE, "symbol input too large\n")
            }
            Ok(Err(_)) => {
                return profile_error(StatusCode::BAD_REQUEST, "invalid symbol request\n")
            }
            Err(_) => {
                return profile_error(StatusCode::REQUEST_TIMEOUT, "symbol request timed out\n")
            }
        }
    } else {
        Bytes::copy_from_slice(req.uri().query().unwrap_or_default().as_bytes())
    };
    if input.len() > MAX_INPUT || input.split(|b| *b == b'+').count() > MAX_ADDRESSES {
        return profile_error(StatusCode::PAYLOAD_TOO_LARGE, "symbol input too large\n");
    }
    let Ok(permit) = SLOT.try_acquire() else {
        return profile_error(
            StatusCode::TOO_MANY_REQUESTS,
            "symbol lookup already in progress\n",
        );
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        resolve(&input)
    })
    .await
    .unwrap_or_else(|_| {
        profile_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "symbol lookup unavailable\n",
        )
    })
}
