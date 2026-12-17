use super::Body;
use anyhow::{ensure, Result};
use futures::TryStreamExt;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{body::{Bytes, Frame}, header, Response, StatusCode};
use std::{io::Cursor, path::Path};
use tokio::{fs::OpenOptions, io::AsyncReadExt};
use tokio_util::io::ReaderStream;

const DEFAULT: &[u8] = b"<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Not Found</title>\
<h1>Page not found</h1><p>The requested page is unavailable.</p></html>\n";

fn full(bytes: Bytes) -> Body {
    Full::new(bytes).map_err(|never| match never {}).boxed_unsync()
}

fn page(len: u64, mime: &'static str, body: Body) -> Response<Body> {
    let mut builder = Response::builder().status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_LENGTH, len);
    if len > 0 {
        builder = builder.header(header::CONTENT_TYPE, mime);
    }
    builder.body(body).expect("static 404 response headers")
}

fn page_type(prefix: &[u8]) -> &'static str {
    let start = prefix.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(prefix.len());
    let data = &prefix[start..];
    for tag in [b"<!DOCTYPE HTML".as_slice(), b"<HTML", b"<HEAD", b"<SCRIPT", b"<IFRAME",
                b"<H1", b"<DIV", b"<FONT", b"<TABLE", b"<A", b"<STYLE", b"<TITLE",
                b"<B", b"<BODY", b"<BR", b"<P", b"<!--"] {
        if data.get(..tag.len()).is_some_and(|head| head.eq_ignore_ascii_case(tag))
            && matches!(data.get(tag.len()), Some(b' ' | b'>')) {
            return "text/html; charset=utf-8";
        }
    }
    if data.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    if prefix.len() >= 4 {
        match prefix {
            [0xfe, 0xff, ..] => return "text/plain; charset=utf-16be",
            [0xff, 0xfe, ..] => return "text/plain; charset=utf-16le",
            [0xef, 0xbb, 0xbf, ..] => return "text/plain; charset=utf-8",
            _ => {}
        }
    }
    if prefix.starts_with(b"RIFF") {
        match prefix.get(8..) {
            Some(data) if data.starts_with(b"WEBPVP") => return "image/webp",
            Some(data) if data.starts_with(b"AVI ") => return "video/avi",
            Some(data) if data.starts_with(b"WAVE") => return "audio/wave",
            _ => {}
        }
    }
    if prefix.starts_with(b"FORM") && prefix.get(8..12) == Some(b"AIFF") {
        return "audio/aiff";
    }
    if prefix.get(4..8) == Some(b"ftyp") {
        let size = u32::from_be_bytes(prefix[..4].try_into().unwrap()) as usize;
        if size.is_multiple_of(4) && prefix.get(8..size).is_some_and(|brands|
            brands.chunks_exact(4).enumerate().any(|(i, brand)| i != 1 && brand.starts_with(b"mp4"))) {
            return "video/mp4";
        }
    }
    const MAGIC: &[(&[u8], &str)] = &[
        (b"%PDF-", "application/pdf"), (b"%!PS-Adobe-", "application/postscript"),
        (b"\0\0\x01\0", "image/x-icon"), (b"\0\0\x02\0", "image/x-icon"),
        (b"BM", "image/bmp"), (b"GIF87a", "image/gif"), (b"GIF89a", "image/gif"),
        (b"\x89PNG\r\n\x1a\n", "image/png"), (b"\xff\xd8\xff", "image/jpeg"),
        (b"ID3", "audio/mpeg"), (b"OggS\0", "application/ogg"),
        (b"MThd\0\0\0\x06", "audio/midi"), (b"\x1a\x45\xdf\xa3", "video/webm"),
    ];
    for &(signature, mime) in MAGIC {
        if prefix.starts_with(signature) {
            return mime;
        }
    }
    if prefix.get(34..36) == Some(b"LP") {
        return "application/vnd.ms-fontobject";
    }
    const FONTS_AND_ARCHIVES: &[(&[u8], &str)] = &[
        (b"\0\x01\0\0", "font/ttf"), (b"OTTO", "font/otf"), (b"ttcf", "font/collection"),
        (b"wOFF", "font/woff"), (b"wOF2", "font/woff2"), (b"\x1f\x8b\x08", "application/x-gzip"),
        (b"PK\x03\x04", "application/zip"), (b"Rar!\x1a\x07\0", "application/x-rar-compressed"),
        (b"Rar!\x1a\x07\x01\0", "application/x-rar-compressed"), (b"\0asm", "application/wasm"),
    ];
    for &(signature, mime) in FONTS_AND_ARCHIVES {
        if prefix.starts_with(signature) {
            return mime;
        }
    }
    if prefix.iter().any(|b| matches!(b, 0..=8 | 11 | 14..=26 | 28..=31)) {
        return "application/octet-stream";
    }
    "text/plain; charset=utf-8"
}

async fn from_file(path: &Path) -> Result<Response<Body>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let mut file = options.open(path).await?;
    let metadata = file.metadata().await?;
    ensure!(metadata.is_file(), "expected a regular file");
    let len = metadata.len();
    let mut prefix = vec![0; len.min(512) as usize];
    file.read_exact(&mut prefix).await?;
    let mime = page_type(&prefix);
    let remaining = len - prefix.len() as u64;
    let body = if remaining == 0 {
        full(Bytes::from(prefix))
    } else {
        let reader = Cursor::new(prefix).chain(file.take(remaining));
        let frames = ReaderStream::with_capacity(reader, 16 * 1024)
            .map_ok(Frame::data)
            .map_err(anyhow::Error::from);
        StreamBody::new(frames).boxed_unsync()
    };
    Ok(page(len, mime, body))
}

pub(crate) async fn response(path: &Path, log: &rfrp_config::logging::Log) -> Response<Body> {
    if !path.as_os_str().is_empty() {
        match from_file(path).await {
            Ok(response) => return response,
            Err(err) => log.warn(format_args!("read custom404Page {}: {err}", path.display())),
        }
    }
    page(DEFAULT.len() as u64, "text/html; charset=utf-8", full(Bytes::from_static(DEFAULT)))
}
