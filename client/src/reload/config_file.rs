use super::{reply, store_error, Endpoint, Reply};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::{Bytes, Incoming}, header::{self, HeaderValue}, HeaderMap, Method, Request, StatusCode};
use sha2::{Digest, Sha256};
use std::{fs::{self, OpenOptions}, io::{self, Read, Write}, path::{Path, PathBuf}};
#[cfg(unix)]
use std::fs::File;

const LIMIT: usize = 8 * 1024 * 1024;

fn tag(bytes: &[u8]) -> String { format!("\"{:x}\"", Sha256::digest(bytes)) }

fn read(path: &Path) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() { return Err(io::Error::other("expected regular configuration file")); }
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT { return Err(io::ErrorKind::FileTooLarge.into()); }
    Ok((bytes, meta))
}

fn get(path: &Path) -> Reply {
    match read(path) {
        Ok((data, _)) => {
            let mut res = reply(StatusCode::OK, "");
            res.headers_mut().insert(header::ETAG, tag(&data).parse().expect("quoted hex"));
            res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
            res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            *res.body_mut() = super::ManagementBody::Left(Full::new(Bytes::from(data)));
            res
        }
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => store_error(StatusCode::PAYLOAD_TOO_LARGE, "configuration exceeds 8 MiB"),
        Err(_) => store_error(StatusCode::BAD_REQUEST, "cannot read configuration file"),
    }
}

// Canonicalize an existing link to update its target. A removed regular file
// can be recreated, as in frpc, but a dangling link is never overwritten.
fn target(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => {
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            Ok(dir.canonicalize()?.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?))
        }
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn copy_acl(original: &File, stage: &File) -> io::Result<()> {
    use rustix::{fs::{fgetxattr, fremovexattr, fsetxattr, XattrFlags}, io::Errno};
    let attr = "system.posix_acl_access";
    let mut buffer = vec![0; 65536];
    match fgetxattr(original, attr, buffer.as_mut_slice()) {
        Ok(n) => fsetxattr(stage, attr, &buffer[..n], XattrFlags::empty())?,
        Err(Errno::NODATA) => match fremovexattr(stage, attr) {
            Ok(()) | Err(Errno::NODATA) => {}
            Err(e) => return Err(e.into()),
        },
        Err(Errno::OPNOTSUPP) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}


fn put(path: &Path, headers: &HeaderMap, bytes: &[u8]) -> io::Result<Reply> {
    let path = target(path)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // Keep a stable lock inode across atomic replacements and cooperating processes.
    let mut name = path.as_os_str().to_owned();
    name.push(".rfrp-lock");
    let lock = crate::persistence::lock_file(Path::new(&name))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(store_error(StatusCode::CONFLICT, "configuration is being saved")),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    let current = match read(&path) {
        Ok(current) => Some(current),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if headers.contains_key(header::IF_MATCH) && !super::condition::matches(
        headers, current.as_ref().map(|(data, _)| tag(data)).as_deref(),
    ) {
        return Ok(store_error(StatusCode::PRECONDITION_FAILED, "configuration changed; read it again before saving"));
    }
    #[cfg(unix)]
    let dir = File::open(parent)?;
    let mut stage = crate::persistence::stage(parent)?;
    stage.write_all(bytes)?;
    if let Some((_, meta)) = &current {
        // A writable directory alone must not grant write access to a read-only configuration.
        if meta.permissions().readonly() { return Err(io::ErrorKind::PermissionDenied.into()); }
        let mut opts = OpenOptions::new();
        opts.write(true);
        crate::persistence::no_follow(&mut opts);
        let _original = opts.open(&path)?;
        crate::persistence::regular(&_original.metadata()?)?;
        #[cfg(unix)] {
            use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};
            let staged_meta = stage.as_file().metadata()?;
            if (staged_meta.uid(), staged_meta.gid()) != (meta.uid(), meta.gid()) {
                fchown(stage.as_file(), Some(meta.uid()), Some(meta.gid()))?;
            }
            #[cfg(target_os = "linux")]
            copy_acl(&_original, stage.as_file())?;
            stage.as_file().set_permissions(fs::Permissions::from_mode(meta.mode() & 0o777))?;
        }
    }
    crate::persistence::publish(stage, &path, current.is_some())?;
    #[cfg(unix)]
    if dir.sync_all().is_err() {
        return Ok(store_error(StatusCode::INTERNAL_SERVER_ERROR, "configuration replaced; directory sync failed"));
    }
    let mut res = reply(StatusCode::OK, "");
    res.headers_mut().insert(header::ETAG, tag(bytes).parse().expect("quoted hex"));
    Ok(res)
}

pub(super) async fn handle(endpoint: &Endpoint, req: Request<Incoming>) -> Reply {
    let guarded = req.uri().path() == "/api/config/conditional";
    if guarded && req.method() != Method::PUT {
        return reply(StatusCode::METHOD_NOT_ALLOWED, "");
    }
    let path = endpoint.changes.file.clone();
    let job = match *req.method() {
        Method::GET => tokio::task::spawn_blocking(move || get(&path)),
        Method::PUT => {
            let activity = endpoint.changes.activity.clone();
            let reject = |code, message| {
                activity.lock().unwrap().saved(code);
                store_error(code, message)
            };
            let (parts, body) = req.into_parts();
            if guarded {
                if let Err((code, message)) = super::condition::require(&parts.headers, super::condition::Target::File) {
                    return reject(code, message);
                }
            }
            let content = match Limited::new(body, LIMIT).collect().await {
                Ok(body) => body.to_bytes(),
                Err(e) if e.is::<http_body_util::LengthLimitError>() =>
                    return reject(StatusCode::PAYLOAD_TOO_LARGE, "configuration exceeds 8 MiB"),
                Err(_) => return reject(StatusCode::BAD_REQUEST, "invalid request body"),
            };
            if content.is_empty() { return reject(StatusCode::BAD_REQUEST, "body can't be empty"); }
            let Ok(guard) = endpoint.changes.write().await else {
                activity.lock().unwrap().draining();
                return reply(StatusCode::CONFLICT, "client is draining");
            };
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                let response = put(&path, &parts.headers, &content)
                    .unwrap_or_else(|_| store_error(StatusCode::INTERNAL_SERVER_ERROR, "cannot save configuration file"));
                activity.lock().unwrap().saved(response.status());
                response
            })
        }
        _ => return reply(StatusCode::METHOD_NOT_ALLOWED, ""),
    };
    job.await.unwrap_or_else(|_| store_error(StatusCode::INTERNAL_SERVER_ERROR, "configuration file worker failed"))
}
