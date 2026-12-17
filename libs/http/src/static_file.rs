mod encoding;
mod file;
mod media;

use anyhow::{ensure, Context, Result};
use async_compression::tokio::bufread::GzipEncoder;
use base64::{engine::general_purpose::STANDARD, Engine};
use cap_std::{ambient_authority, fs::{Dir, OpenOptions}};
use file::OpenFile;
use futures_util::TryStreamExt;
use http::{header, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, StreamBody};
use hyper::{body::{Bytes, Frame, Incoming}, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rfrp_proxy::Credentials;
use std::{convert::Infallible, io, path::{Component, Path, PathBuf}, sync::Arc,
          time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::io::{ReaderStream, StreamReader};

type Body = UnsyncBoxBody<Bytes, http_serve::BoxError>;
pub type ManagementBody = http_body_util::Either<Full<Bytes>, Body>;
const URL_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

#[derive(Clone)]
enum Root {
    Native(Arc<Dir>),
    Compat(PathBuf),
}

pub struct StaticFiles {
    root: Root,
    prefix: String,
    credentials: Option<Credentials>,
    list_directory: bool,
}

/// A listener owns one directory handle. Neither the frp client and gateway
/// nor multiple instances in the same process share a global asset root.
#[derive(Clone)]
pub struct DashboardAssets(Arc<Dir>);

impl DashboardAssets {
    pub fn open(path: &str) -> Result<Option<Self>> {
        if path.is_empty() { return Ok(None); }
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .map_err(|_| anyhow::anyhow!("cannot open webServer.assetsDir as a directory"))?;
        Ok(Some(Self(Arc::new(root))))
    }

    pub fn handles(&self, path: &str) -> bool {
        matches!(path, "/" | "/favicon.ico") || path.starts_with("/static/")
    }

    /// Called only after management authentication and method checks.
    pub async fn serve(&self, request: Request<Incoming>) -> Response<ManagementBody> {
        let mut res = self.get(&request).await;
        let headers = res.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'; form-action 'self'"));
        res.map(ManagementBody::Right)
    }

    async fn get(&self, request: &Request<Incoming>) -> Response<Body> {
        let uri = request.uri();
        let raw = match uri.path() {
            "/" => return redirect("/static/".into(), None),
            "/favicon.ico" => "favicon.ico",
            path => match path.strip_prefix("/static/") {
                Some(relative) => relative,
                None => return error(StatusCode::NOT_FOUND),
            }
        };
        let Ok(name) = percent_decode_str(raw).decode_utf8() else { return error(StatusCode::BAD_REQUEST) };
        if name.starts_with('/') || name.contains("//") || name.contains('\\')
            || name.chars().any(char::is_control)
            || name.split('/').any(|part| !part.is_empty() && (part.starts_with('.') || !safe_component(part))) {
            return error(StatusCode::NOT_FOUND);
        }
        if name == "index.html" || name.ends_with("/index.html") {
            return redirect("./".into(), uri.query());
        }
        let trimmed = name.trim_end_matches('/');
        let relative = PathBuf::from(if trimmed.is_empty() { "." } else { trimmed });
        let trailing = name.is_empty() || name.ends_with('/');
        let root = Root::Native(self.0.clone());
        let result = tokio::task::spawn_blocking(move || lookup(root, &relative, trailing, false, None)).await;
        let res = match result {
            Ok(Ok(Item::File(file))) => file_reply(file, request),
            Ok(Ok(Item::Redirect(to))) => return redirect(to, uri.query()),
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR),
            _ => return error(StatusCode::NOT_FOUND),
        };
        if uri.path() == "/favicon.ico" { return res; }
        // The management site serves byte ranges without any transformation.
        let gzip_available = res.status() != StatusCode::PARTIAL_CONTENT;
        encoding::select(request.headers(), res, gzip_available)
    }
}

fn file_reply(file: OpenFile, request: &Request<Incoming>) -> Response<Body> {
    let mut conditions = Request::new(());
    *conditions.headers_mut() = request.headers().clone();
    file.response(conditions)
}

impl StaticFiles {
    pub fn frp(root: PathBuf, prefix: &str, user: &str, password: &str) -> Result<Self> {
        ensure!(!root.as_os_str().is_empty(), "static_file localPath is required");
        Ok(Self::new(Root::Compat(root), prefix, user, password, true))
    }

    pub fn native(root: &Path, prefix: &str, user: &str, password: &str, list_directory: bool) -> Result<Self> {
        ensure!(user.is_empty() == password.is_empty() && !user.contains(':'), "configure both static file credentials");
        ensure!(prefix.is_empty() || prefix.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains('\\')),
                "strip_prefix requires a relative URL path");
        let root = Dir::open_ambient_dir(root, ambient_authority()).context("opening static file root")?;
        Ok(Self::new(Root::Native(Arc::new(root)), prefix, user, password, list_directory))
    }

    fn new(root: Root, prefix: &str, user: &str, password: &str, list_directory: bool) -> Self {
        let prefix = if prefix.is_empty() { "/".to_owned() } else { format!("/{prefix}/") };
        Self { root, prefix, credentials: Credentials::configured(user, password), list_directory }
    }

    pub async fn serve(&self, work: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Result<()> {
        let service = service_fn(|request| async { Ok::<_, Infallible>(self.handle(request).await) });
        http1::Builder::new().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(60))
            .max_buf_size(64 * 1024).serve_connection(TokioIo::new(work), service).await?;
        Ok(())
    }

    async fn handle(&self, request: Request<Incoming>) -> Response<Body> {
        let uri = request.uri();
        let Ok(path) = percent_decode_str(uri.path()).decode_utf8() else { return error(StatusCode::BAD_REQUEST) };
        if !path.starts_with('/') || path.contains(['\\', '\0']) { return error(StatusCode::BAD_REQUEST); }
        if path.split('/').any(|s| matches!(s, "." | "..")) || path.contains("//") {
            let mut parts = Vec::new();
            for part in path.split('/') {
                match part { "" | "." => {}, ".." => { parts.pop(); }, name => parts.push(encode(name)) }
            }
            let mut clean = format!("/{}", parts.join("/"));
            if path.ends_with('/') && !clean.ends_with('/') { clean.push('/'); }
            return redirect(clean, uri.query());
        }
        let Some(relative) = path.strip_prefix(&self.prefix) else { return error(StatusCode::NOT_FOUND) };
        if request.method() != Method::GET { return response(StatusCode::METHOD_NOT_ALLOWED, Bytes::new()); }
        if let Some(credentials) = &self.credentials {
            let valid = request.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                .and_then(|s| s.split_once(' ')).filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Basic"))
                .and_then(|(_, token)| STANDARD.decode(token).ok()).is_some_and(|plain| {
                    plain.iter().position(|b| *b == b':').is_some_and(|i| credentials.matches(&plain[..i], &plain[i+1..]))
                });
            if !valid {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let mut res = error(StatusCode::UNAUTHORIZED);
                res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Restricted\""));
                return res;
            }
        }
        if path.ends_with("/index.html") { return redirect("./".into(), uri.query()); }
        let root = self.root.clone();
        let listing = self.list_directory;
        let name = relative.trim_end_matches('/');
        if name.split('/').any(|s| !s.is_empty() && !safe_component(s)) { return error(StatusCode::BAD_REQUEST); }
        let relative = PathBuf::from(if name.is_empty() { "." } else { name });
        let trailing = path.ends_with('/');
        let since = request.headers().get(header::IF_MODIFIED_SINCE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| httpdate::parse_http_date(s).ok());
        let item = tokio::task::spawn_blocking(move || lookup(root, &relative, trailing, listing, since)).await;
        let res = match item {
            Ok(Ok(Item::File(file))) => file_reply(file, &request),
            Ok(Ok(Item::NotModified)) => response(StatusCode::NOT_MODIFIED, Bytes::new()),
            Ok(Ok(Item::Listing(body, modified))) => {
                let mut res = response(StatusCode::OK, body.into());
                res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                if let Some(time) = modified {
                    res.headers_mut().insert(header::LAST_MODIFIED,
                        httpdate::fmt_http_date(time).parse().expect("ASCII HTTP date"));
                }
                res
            }
            Ok(Ok(Item::Redirect(to))) => return redirect(to, uri.query()),
            Ok(Err(e)) => match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => error(StatusCode::NOT_FOUND),
                io::ErrorKind::PermissionDenied => error(StatusCode::FORBIDDEN),
                _ => error(StatusCode::INTERNAL_SERVER_ERROR),
            },
            Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR),
        };
        if matches!(self.root, Root::Compat(_)) {
            encoding::select(request.headers(), res, true)
        } else { res }
    }
}

enum Item { File(OpenFile), Listing(String, Option<SystemTime>), NotModified, Redirect(String) }

// HTTP dates have second precision. httpdate cannot represent dates
// outside 1970..=9999, even on file systems with a wider timestamp range.
fn http_modified(time: SystemTime) -> Option<SystemTime> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    (seconds < 253_402_300_800).then(|| UNIX_EPOCH + Duration::from_secs(seconds))
}

fn safe_component(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none() &&
        (!cfg!(windows) || !name.contains(':'))
}

fn lookup(root: Root, path: &Path, trailing: bool, listing: bool, since: Option<SystemTime>) -> io::Result<Item> {
    let (root, media) = match root {
        Root::Native(root) => (root, media::Policy::Native),
        Root::Compat(path) => (Arc::new(Dir::open_ambient_dir(path, ambient_authority())?), media::Policy::Frp),
    };
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let metadata = root.metadata(path)?;
    if metadata.is_dir() {
        if !trailing { return Ok(Item::Redirect(format!("{}/", encode(name)))); }
        let index = path.join("index.html");
        match open_file(&root, &index, media) {
            Ok(file) => return Ok(Item::File(file)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if !listing { return Err(io::ErrorKind::PermissionDenied.into()); }
        // Only a directory without an index uses the directory timestamp.
        // Take it from the same handle as the listing. As in frpc, a
        // matching date can skip enumeration even when gzip is requested.
        let dir = root.open_dir(path)?;
        let modified = if matches!(media, media::Policy::Frp) {
            dir.dir_metadata()?.modified().ok().and_then(|t| http_modified(t.into_std()))
        } else { None };
        if matches!((modified, since), (Some(last), Some(date)) if last <= date) {
            return Ok(Item::NotModified);
        }
        return Ok(Item::Listing(directory_page(dir)?, modified));
    }
    if !metadata.is_file() { return Err(io::ErrorKind::PermissionDenied.into()); }
    if trailing { return Ok(Item::Redirect(format!("../{}", encode(name)))); }
    open_file(&root, path, media).map(Item::File)
}

fn open_file(dir: &Dir, path: &Path, media: media::Policy) -> io::Result<OpenFile> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)] {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = dir.open_with(path, &opts)?.into_std();
    OpenFile::new(file, path, media)
}

fn encode(name: &str) -> String { utf8_percent_encode(name, URL_SEGMENT).to_string() }

fn directory_page(dir: Dir) -> io::Result<String> {
    let mut entries = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        if entries.len() >= 10_000 { return Err(io::Error::other("directory listing limit")); }
        entries.push((entry.file_name().to_string_lossy().into_owned(), entry.file_type()?.is_dir()));
    }
    entries.sort_unstable();
    let mut html = String::from("<!doctype html>\n<meta name=\"viewport\" content=\"width=device-width\">\n<pre>\n");
    for (name, directory) in entries {
        let suffix = if directory { "/" } else { "" };
        let label = name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
            .replace('"', "&#34;").replace('\'', "&#39;");
        html.push_str(&format!("<a href=\"{}{suffix}\">{label}{suffix}</a>\n", encode(&name)));
    }
    html.push_str("</pre>\n");
    Ok(html)
}

fn response(status: StatusCode, bytes: Bytes) -> Response<Body> {
    let mut res = Response::new(Full::new(bytes).map_err(|e| match e {}).boxed_unsync());
    *res.status_mut() = status;
    res
}

fn error(status: StatusCode) -> Response<Body> {
    let msg = if status == StatusCode::NOT_FOUND { "404 page not found" } else { status.canonical_reason().unwrap_or("Error") };
    let mut res = response(status, format!("{msg}\n").into());
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

fn redirect(mut location: String, query: Option<&str>) -> Response<Body> {
    if let Some(q) = query { location.push('?'); location.push_str(q); }
    let Ok(location) = HeaderValue::from_str(&location) else { return error(StatusCode::BAD_REQUEST) };
    let mut res = response(StatusCode::MOVED_PERMANENTLY, Bytes::new());
    res.headers_mut().insert(header::LOCATION, location);
    res
}

fn gzip(res: Response<Body>) -> Response<Body> {
    let (mut parts, body) = res.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    let reader = StreamReader::new(body.into_data_stream().map_err(io::Error::other));
    let output = ReaderStream::new(GzipEncoder::new(reader)).map_ok(Frame::data).map_err(Into::into);
    Response::from_parts(parts, StreamBody::new(output).boxed_unsync())
}
