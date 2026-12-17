//! MIME selection for an already-open regular file. Only the explicit frp
//! plugin follows FileServer's content detection for unrecognized suffixes.
use http::HeaderValue;
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

const TEXT: &str = "text/plain; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";
const XML: &str = "text/xml; charset=utf-8";

#[derive(Clone, Copy)]
pub(super) enum Policy {
    Native,
    Frp,
}

impl Policy {
    pub(super) fn content_type(self, path: &Path, mut file: &File) -> io::Result<HeaderValue> {
        if let Some(value) = self.by_extension(path) {
            return Ok(HeaderValue::from_static(value));
        }
        // Reads run on the blocking pool. All subsequent full and partial
        // responses use absolute offsets, independent of this file cursor.
        let mut buffer = [0; 512];
        let count = file.read(&mut buffer)?;
        let prefix = &buffer[..count];
        if matches!(self, Self::Frp) {
            if let Some(value) = detect(prefix) {
                return Ok(HeaderValue::from_static(value));
            }
        }
        let binary = prefix
            .iter()
            .any(|b| matches!(*b, 0..=8 | 11 | 14..=26 | 28..=31));
        Ok(HeaderValue::from_static(if binary {
            "application/octet-stream"
        } else {
            TEXT
        }))
    }

    fn by_extension(self, path: &Path) -> Option<&'static str> {
        let mime = mime_guess::from_path(path).first_raw()?;
        if matches!(self, Self::Frp) {
            // Prefer the pinned Linux reference's common web types over
            // machine-specific associations. Some aliases vary by suffix.
            match mime {
                "text/javascript" | "application/javascript" => {
                    return Some("text/javascript; charset=utf-8")
                }
                "text/xml" => return Some(XML),
                "text/csv" => return Some("text/csv; charset=utf-8"),
                "text/markdown" => return Some("text/markdown; charset=utf-8"),
                "image/x-icon" => return Some("image/vnd.microsoft.icon"),
                "application/font-woff" => return Some("font/woff"),
                "application/manifest+json" => return None,
                _ => {}
            }
        }
        Some(match mime {
            "text/html" => HTML,
            "text/plain" => TEXT,
            "text/css" => "text/css; charset=utf-8",
            other => other,
        })
    }
}

// Match whole start tags, so short files and longer names with a common
// prefix (e.g. <htmlx>) stay plain text. Whitespace is skipped only for markup.
fn markup(data: &[u8]) -> Option<&'static str> {
    let start = data
        .iter()
        .position(|b| !matches!(*b, 9 | 10 | 12 | 13 | 32))?;
    let tag = data[start..].strip_prefix(b"<")?;
    if tag.starts_with(b"?xml") {
        return Some(XML);
    }
    for name in [
        "!doctype html",
        "html",
        "head",
        "script",
        "iframe",
        "h1",
        "div",
        "font",
        "table",
        "a",
        "style",
        "title",
        "b",
        "body",
        "br",
        "p",
        "!--",
    ] {
        if matches!(tag.get(name.len()), Some(b' ' | b'>'))
            && tag[..name.len()].eq_ignore_ascii_case(name.as_bytes())
        {
            return Some(HTML);
        }
    }
    None
}

fn mp4(data: &[u8]) -> bool {
    let [a, b, c, d, b'f', b't', b'y', b'p', ..] = *data else {
        return false;
    };
    let size = u32::from_be_bytes([a, b, c, d]) as usize;
    let Some(brands) = data.get(8..size) else {
        return false;
    };
    // The second word is a version, not a brand. Ignore incomplete boxes.
    brands.len().is_multiple_of(4)
        && brands
            .chunks_exact(4)
            .enumerate()
            .any(|(pos, brand)| pos != 1 && brand.starts_with(b"mp4"))
}

fn detect(data: &[u8]) -> Option<&'static str> {
    if let Some(mime) = markup(data) {
        return Some(mime);
    }
    Some(match data {
        [0xfe, 0xff, _, _, ..] => "text/plain; charset=utf-16be",
        [0xff, 0xfe, _, _, ..] => "text/plain; charset=utf-16le",
        [0xef, 0xbb, 0xbf, _, ..] => TEXT,
        [0, 0, 1 | 2, 0, ..] => "image/x-icon",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        _ if data.starts_with(b"%PDF-") => "application/pdf",
        _ if data.starts_with(b"%!PS-Adobe-") => "application/postscript",
        _ if data.starts_with(b"BM") => "image/bmp",
        _ if data.starts_with(b"GIF89a") || data.starts_with(b"GIF87a") => "image/gif",
        _ if data.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        _ if data.starts_with(b"RIFF") && data.get(8..14) == Some(b"WEBPVP") => "image/webp",
        _ if data.starts_with(b"FORM") && data.get(8..12) == Some(b"AIFF") => "audio/aiff",
        _ if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") => "audio/wave",
        _ if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"AVI ") => "video/avi",
        _ if data.starts_with(b"ID3") => "audio/mpeg",
        _ if data.starts_with(b"OggS\0") => "application/ogg",
        _ if data.starts_with(b"MThd\0\0\0\x06") => "audio/midi",
        _ if mp4(data) => "video/mp4",
        [0x1a, 0x45, 0xdf, 0xa3, ..] => "video/webm",
        _ if data.get(34..36) == Some(b"LP") => "application/vnd.ms-fontobject",
        [0, 1, 0, 0, ..] => "font/ttf",
        _ if data.starts_with(b"OTTO") => "font/otf",
        _ if data.starts_with(b"ttcf") => "font/collection",
        _ if data.starts_with(b"wOFF") => "font/woff",
        _ if data.starts_with(b"wOF2") => "font/woff2",
        [0x1f, 0x8b, 8, ..] => "application/x-gzip",
        _ if data.starts_with(b"PK\x03\x04") => "application/zip",
        _ if data.starts_with(b"Rar!\x1a\x07\0") || data.starts_with(b"Rar!\x1a\x07\x01\0") => {
            "application/x-rar-compressed"
        }
        _ if data.starts_with(b"\0asm") => "application/wasm",
        _ => return None,
    })
}
