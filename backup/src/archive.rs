use anyhow::{bail, ensure, Context, Result};
use chacha20poly1305::{aead::{AeadInPlace, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use rustls::{
    crypto::ring::sign::any_supported_type,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::ParsedCertificate,
};
use rustix::fs::{openat, renameat_with, Mode, OFlags, RenameFlags, CWD};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use zeroize::Zeroizing;

const MAGIC: &[u8] = b"RFRPBK\x00\x01";
const NONCE: usize = 24;
const LIMIT: usize = 16 * 1024 * 1024;
// A gateway can reference an independent file for each of 1024 accounts.
// Keep the existing 16 MiB cap on the total encoded snapshot.
const FILES: usize = 2048;
const DIR: OFlags = OFlags::RDONLY.union(OFlags::CLOEXEC).union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW);
const REGULAR: OFlags = OFlags::RDONLY.union(OFlags::CLOEXEC).union(OFlags::NONBLOCK).union(OFlags::NOFOLLOW);

fn parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn relative(path: &Path) -> Result<PathBuf> {
    let raw = path.to_str().context("paths must be UTF-8")?;
    ensure!(!raw.ends_with('/') && !raw.ends_with("/."), "expected file path");
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            _ => bail!("expected a relative path without parent components"),
        }
    }
    let text = clean.to_str().context("paths must be UTF-8")?;
    ensure!(!text.is_empty() && text.len() <= 2048 && !text.contains('\\')
        && !text.chars().any(char::is_control), "invalid archive path");
    ensure!(clean.file_name().unwrap() != "ca-key.pem", "offline signing keys must be kept separately");
    Ok(clean)
}

fn source(root: &File, path: &Path) -> Result<File> {
    let mut dir = root.try_clone()?;
    for component in path.parent().unwrap_or(Path::new("")).iter() {
        dir = openat(dir, component, DIR, Mode::empty())?.into();
    }
    let file: File = openat(dir, path.file_name().context("missing filename")?, REGULAR, Mode::empty())?.into();
    ensure!(file.metadata()?.nlink() == 1, "linked runtime files are not supported");
    Ok(file)
}

fn bounded(file: File, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() <= limit as u64, "expected a bounded regular file");
    let mut buf = Zeroizing::new(Vec::with_capacity(meta.len() as usize + 1));
    file.take(meta.len() + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() == meta.len() as usize, "file changed during read");
    Ok(buf)
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = parent(path);
    let mut stage = tempfile::NamedTempFile::new_in(dir)?;
    stage.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    stage.write_all(bytes)?;
    stage.as_file().sync_all()?;
    stage.persist_noclobber(path).map_err(|e| e.error)?;
    File::open(dir)?.sync_all().context("published, but directory sync failed")
}

pub fn keygen(path: &Path) -> Result<()> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng.try_fill_bytes(bytes.as_mut())?;
    publish(path, bytes.as_ref())
}

pub fn cipher(path: &Path) -> Result<XChaCha20Poly1305> {
    let file: File = openat(CWD, path, REGULAR, Mode::empty())?.into();
    ensure!(file.metadata()?.mode() & 0o077 == 0, "backup key must be private");
    let bytes = bounded(file, 32)?;
    XChaCha20Poly1305::new_from_slice(&bytes).map_err(|_| anyhow::anyhow!("expected 32-byte key"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Usage {
    Certificate,
    Trust,
    Key,
    Scram,
    AccountSecret,
}

#[derive(Default)]
struct References {
    files: BTreeMap<PathBuf, Usage>,
    identities: BTreeSet<(PathBuf, PathBuf)>,
}

// rustls skips PEM sections it does not need. The archive copies every byte,
// so detect other private key sections too, including encrypted and SSH keys.
fn key_headers(bytes: &[u8]) -> Result<usize> {
    Ok(std::str::from_utf8(bytes)?
        .split("-----BEGIN ")
        .skip(1)
        .filter(|part| part.split_once("-----").is_some_and(|(label, _)| label.ends_with("PRIVATE KEY")))
        .count())
}

impl References {
    // Validate the bytes in the snapshot, never a fresh read from the filesystem.
    fn validate(&self, files: &BTreeMap<PathBuf, &[u8]>) -> Result<()> {
        let mut public_keys = BTreeMap::new();
        let mut anchors = BTreeSet::new();
        for (path, usage) in &self.files {
            let data = *files.get(path).context("backup missing runtime file")?;
            let count = key_headers(data)?;
            ensure!(count == usize::from(*usage == Usage::Key), "unexpected PEM private key count");
            match usage {
                Usage::Key => {
                    let key = Zeroizing::new(PrivateKeyDer::from_pem_slice(data)
                        .map_err(|_| anyhow::anyhow!("invalid runtime private key"))?);
                    let signer = any_supported_type(&key)
                        .map_err(|_| anyhow::anyhow!("unsupported runtime private key"))?;
                    let public = signer.public_key().context("cannot verify private key")?;
                    public_keys.insert(path, public.as_ref().to_vec());
                }
                Usage::Certificate | Usage::Trust => {
                    let mut seen = false;
                    for cert in CertificateDer::pem_slice_iter(data) {
                        let cert = cert.map_err(|_| anyhow::anyhow!("invalid PEM certificate"))?;
                        let public = ParsedCertificate::try_from(&cert)?.subject_public_key_info();
                        if *usage == Usage::Trust {
                            anchors.insert(public.as_ref().to_vec());
                        } else if !seen {
                            public_keys.insert(path, public.as_ref().to_vec());
                        }
                        seen = true;
                    }
                    ensure!(seen, "empty certificate file");
                }
                Usage::Scram => ensure!(data.len() <= 4096, "credential file too long"),
                Usage::AccountSecret => ensure!(!data.is_empty() && data.len() <= 64 * 1024,
                    "empty or oversized authentication file"),
            }
        }
        for (cert, key) in &self.identities {
            let public = public_keys.get(key).context("missing runtime key")?;
            ensure!(public_keys.get(cert) == Some(public), "certificate and key do not match");
            ensure!(!anchors.contains(public), "a trust anchor cannot be a runtime identity");
        }
        Ok(())
    }
}

// Interpret only the runtime credential fields. Never recursively copy a
// configuration directory, a static site root or the offline issuer.
fn references(kind: &str, config: &Path, raw: &[u8]) -> Result<References> {
    let mut result = References::default();
    if kind == "frp-store" {
        let store = rfrp_json::parse(raw).context("invalid Store JSON")?;
        let object = store.as_object().context("expected Store object")?;
        for (key, entries) in object {
            ensure!(matches!(key.as_str(), "proxies" | "visitors"), "unexpected Store section");
            if entries.is_null() { continue; }
            let mut names = BTreeSet::new();
            for entry in entries.as_array().context("invalid Store section")? {
                let name = entry["name"].as_str().context("invalid Store name")?;
                ensure!(!name.is_empty() && names.insert(name) && entry["type"].is_string(),
                    "invalid or duplicate Store entry");
            }
        }
        return Ok(result);
    }
    ensure!(key_headers(raw)? == 0, "private key embedded in native configuration");
    let document: toml::Value = toml::from_str(std::str::from_utf8(raw)?)
        .map_err(|_| anyhow::anyhow!("invalid native TOML"))?;
    let doc = document.as_table().context("invalid native TOML root")?;
    ensure!(doc.get("includes").is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
        "format 1 cannot back up configuration fragments. Back up the main file, fragments and referenced credentials together");
    let gateway = kind == "native-gateway";
    if doc.contains_key("ssh") || doc.contains_key("store_file") {
        eprintln!("Warning: back up SSH keys and native Store data separately before restoring this configuration.");
    }
    ensure!(doc.get("schema_version").is_none_or(|v| v.as_integer() == Some(1))
        && doc.get("mode").is_none_or(|v| v.as_str() == Some("native")), "unsupported native schema");
    ensure!(if gateway {
        !doc.contains_key("server") && !doc.contains_key("services") && !doc.contains_key("scram")
    } else {
        doc.get("server").is_some_and(toml::Value::is_str) && !doc.contains_key("grants") && !doc.contains_key("web")
    }, "configuration does not match specified role");
    let mut add = |section: &toml::Value, fields: &[&str], public_leaf: bool| -> Result<()> {
        let table = section.as_table().context("invalid credential section")?;
        let mut identity = (None, None);
        for field in fields {
            if let Some(value) = table.get(*field) {
                let file = relative(Path::new(value.as_str().context("invalid credential path")?))
                    .with_context(|| format!("{field} must be relative to the configuration directory. Back up external credentials separately"))?;
                let file = relative(&parent(config).join(file))?;
                ensure!(file != config, "credential aliases main configuration");
                let usage = match *field {
                    "cert_file" => { identity.0 = Some(file.clone()); Usage::Certificate }
                    "key_file" => { identity.1 = Some(file.clone()); Usage::Key }
                    "ca_file" | "gateway_ca_file" => Usage::Trust,
                    "password_file" | "verifier_file" => Usage::Scram,
                    "token_file" | "client_secret_file" => Usage::AccountSecret,
                    _ => bail!("unsupported credential field"),
                };
                ensure!(result.files.insert(file, usage).is_none_or(|old| old == usage),
                        "conflicting credential file roles");
                ensure!(result.files.len() < FILES, "too many runtime files");
            }
        }
        // A gateway pins the client's public leaf. It must never hold that private key.
        if public_leaf {
            ensure!(identity.1.is_none(), "gateway account entries cannot include a client key_file");
            return Ok(());
        }
        match identity {
            (Some(cert), Some(key)) => { result.identities.insert((cert, key)); }
            (None, None) => {}
            _ => bail!("cert_file and key_file must be configured together"),
        }
        Ok(())
    };
    let tls_fields = ["cert_file", "key_file", "ca_file"];
    let plaintext = match doc.get("transport").and_then(|v| v.get("encryption")) {
        None => false,
        Some(value) if value.as_str() == Some("required") => false,
        Some(value) if value.as_str() == Some("off") => true,
        _ => bail!("invalid encryption setting"),
    };
    let auth = doc.get("auth");
    ensure!(!plaintext || auth.is_none(), "account authentication requires TLS");
    if let Some(auth) = auth {
        let mut external = false;
        let mut account = |entry: &toml::Value| -> Result<()> {
            external |= entry.get("token_env").is_some() || entry.get("token_command").is_some();
            add(entry, &["cert_file", "key_file", "token_file"], gateway)
        };
        account(auth)?;
        if let Some(users) = auth.get("users") {
            ensure!(gateway, "auth.users belongs on the gateway");
            for user in users.as_table().context("invalid auth.users")?.values() {
                account(user)?;
            }
        }
        if let Some(oidc) = auth.get("oidc") {
            external |= oidc.get("token_command").is_some();
            add(oidc, &["token_file", "client_secret_file", "ca_file"], false)?;
        }
        if external {
            eprintln!("Warning: credentials from environment variables or commands are external. Supply them separately before starting a restored service.");
        }
    }
    if let Some(tls) = doc.get("tls") {
        ensure!(!plaintext, "inconsistent TLS settings");
        if auth.is_none() {
            ensure!(tls_fields.iter().all(|key| tls.get(*key).is_some()), "incomplete TLS settings");
        } else if gateway {
            ensure!(tls.get("cert_file").is_some() && tls.get("key_file").is_some(), "missing gateway certificate or key");
        } else {
            ensure!(tls.get("ca_file").is_some() || tls.get("use_system_ca").and_then(toml::Value::as_bool) == Some(true),
                "missing gateway trust settings");
        }
        add(tls, &tls_fields, false)?;
    } else {
        ensure!(plaintext || auth.is_some(), "inconsistent TLS settings");
    }
    if gateway {
        add(&document, &["gateway_ca_file"], false)?;
        if let Some(web) = doc.get("web") { add(web, &["cert_file", "key_file"], false)?; }
        if let Some(routes) = doc.get("routes") {
            for route in routes.as_array().context("invalid route list")? {
                add(route, &["cert_file", "key_file"], false)?;
            }
        }
        if let Some(grants) = doc.get("grants") {
            for grant in grants.as_array().context("invalid grant list")? {
                ensure!(grant.get("verifier_file").is_some() == plaintext
                    && grant.get("fingerprint").is_some() != plaintext, "inconsistent grant credentials");
                add(grant, &["verifier_file"], false)?;
            }
        }
    } else {
        ensure!(doc.contains_key("scram") == plaintext, "inconsistent SCRAM settings");
        if plaintext {
            let scram = doc.get("scram").context("missing SCRAM settings")?;
            ensure!(scram.get("password_file").is_some(), "missing password_file");
            add(scram, &["password_file"], false)?;
        }
        if let Some(services) = doc.get("services") {
            for service in services.as_array().context("invalid service list")? {
                add(service, &tls_fields, false)?;
                if let Some(plugin) = service.get("plugin") {
                    let (frontend, backend) = match plugin.get("type").and_then(|v| v.as_str()) {
                        Some("http2https") => (false, true),
                        Some("https2http") => (true, false),
                        Some("https2https") => (true, true),
                        Some("static_file" | "http_proxy" | "socks5" | "http2http") => (false, false),
                        _ => bail!("unsupported native plugin"),
                    };
                    ensure!(plugin.get("cert_file").is_some() == frontend
                        && plugin.get("key_file").is_some() == frontend
                        && (backend || plugin.get("ca_file").is_none()), "inconsistent plugin TLS settings");
                    add(plugin, &tls_fields, false)?;
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod account_tests {
    use super::*;

    #[test]
    fn backup_account_credential_roles_are_distinct() {
        let refs = |kind, config: &str| references(kind, Path::new("conf/rfrp.toml"), config.as_bytes());
        let gateway = r#"
[tls]
mode = "file"
cert_file = "server.pem"
key_file = "server.key"
ca_file = "ca.pem"
[auth]
token_file = "admin.token"
[auth.users.office]
method = "mtls"
cert_file = "office.pem"
[auth.users.lab]
token_file = "lab.token"
"#;
        let files = refs("native-gateway", gateway).unwrap();
        assert_eq!(files.files.len(), 6);
        assert_eq!(files.identities.len(), 1);
        assert!(files.files[Path::new("conf/office.pem")] == Usage::Certificate);
        assert!(files.files[Path::new("conf/lab.token")] == Usage::AccountSecret);
        assert!(refs("native-gateway", &format!("{gateway}key_file='client.key'")).is_err());
        let agent = "server='gw:7443'\n[tls]\nca_file='ca.pem'\n[auth]\nname='office'\nmethod='mtls'\ncert_file='office.pem'\n";
        assert!(refs("native-agent", agent).is_err());
        let paired = refs("native-agent", &format!("{agent}key_file='office.key'")).unwrap();
        assert_eq!(paired.identities.len(), 1);
        let oidc = "server='gw:7443'\n[tls]\nuse_system_ca=true\n[auth.oidc]\nclient_secret_file='secret'\nca_file='issuer.pem'";
        assert_eq!(refs("native-agent", oidc).unwrap().files.len(), 2);
        assert!(refs("native-gateway", "[auth.users.lab]\ntoken_file='../escape'").is_err());
    }

    #[test]
    fn backup_account_file_limit_supports_all_users() {
        let mut cfg = String::from("[auth]\ntoken_file='root.token'\n");
        for i in 0..1024 {
            cfg.push_str(&format!("[auth.users.u{i}]\ntoken_file='keys/u{i}'\n"));
        }
        let refs = references("native-gateway", Path::new("gateway.toml"), cfg.as_bytes()).unwrap();
        assert_eq!(refs.files.len(), 1025);
    }

    #[test]
    fn backup_account_files_are_restored_with_a_token_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("rfrps.toml"), "[auth.users.office]\ntoken_file='office.token'").unwrap();
        fs::write(root.join("office.token"), b"0123456789abcdefghijklmnopqrstuvwxyz").unwrap();
        let cipher = XChaCha20Poly1305::new_from_slice(&[42;32]).unwrap();
        let archive = root.join("backup");
        let restored = root.join("restored");
        assert_eq!(create(&cipher, "native-gateway", root, Path::new("rfrps.toml"), &archive).unwrap(), 2);
        assert_eq!(read(&cipher, "native-gateway", &archive, Some(&restored)).unwrap(), 2);
        assert_eq!(fs::read(root.join("office.token")).unwrap(), fs::read(restored.join("office.token")).unwrap());
    }
}

// The authenticated payload starts with the main document, then the sorted
// set of referenced files. Each record has BE u16 path and u32 byte lengths.
fn append(data: &mut Vec<u8>, path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path.to_str().context("invalid file path")?.as_bytes();
    ensure!(data.len() + 6 + name.len() + bytes.len() <= LIMIT, "snapshot exceeds 16 MiB");
    data.extend_from_slice(&(name.len() as u16).to_be_bytes());
    data.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    data.extend_from_slice(name);
    data.extend_from_slice(bytes);
    Ok(())
}

fn header(kind: &str) -> Vec<u8> {
    [MAGIC, kind.as_bytes(), b"\0"].concat()
}

pub fn create(cipher: &XChaCha20Poly1305, kind: &str, root: &Path, config: &Path, out: &Path) -> Result<usize> {
    let config = relative(config)?;
    let root: File = openat(CWD, root, DIR, Mode::empty())?.into();
    let raw = bounded(source(&root, &config)?, LIMIT)?;
    let files = references(kind, &config, &raw)?;
    let mut data = Zeroizing::new(Vec::with_capacity(LIMIT + 16));
    append(&mut data, &config, &raw)?;
    for file in files.files.keys() {
        let bytes = bounded(source(&root, file)?, LIMIT - data.len())?;
        append(&mut data, file, &bytes)?;
    }
    // Require an offline snapshot. Detect files changed while gathering the set.
    let mut cursor = data.as_slice();
    let mut snapshot = BTreeMap::new();
    while !cursor.is_empty() {
        let (path, bytes) = record(&mut cursor)?;
        ensure!(bounded(source(&root, &path)?, LIMIT)?.as_slice() == bytes, "source changed during backup");
        snapshot.insert(path, bytes);
    }
    files.validate(&snapshot)?;
    let mut nonce = [0u8; NONCE];
    OsRng.try_fill_bytes(&mut nonce)?;
    let mut output = header(kind);
    cipher.encrypt_in_place(XNonce::from_slice(&nonce), &output, &mut *data)
        .map_err(|_| anyhow::anyhow!("backup encryption failed"))?;
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&data);
    publish(out, &output)?;
    Ok(1 + files.files.len())
}

fn record<'a>(input: &mut &'a [u8]) -> Result<(PathBuf, &'a [u8])> {
    let mut head = [0; 6];
    input.read_exact(&mut head)?;
    let name_len = u16::from_be_bytes([head[0], head[1]]) as usize;
    let size = u32::from_be_bytes(head[2..].try_into().unwrap()) as usize;
    let (path, rest) = input.split_at_checked(name_len).context("invalid path length")?;
    let (bytes, rest) = rest.split_at_checked(size).context("invalid record size")?;
    *input = rest;
    Ok((relative(Path::new(std::str::from_utf8(path)?))?, bytes))
}

pub fn read(cipher: &XChaCha20Poly1305, kind: &str, path: &Path, out: Option<&Path>) -> Result<usize> {
    let head = header(kind);
    let mut raw = bounded(openat(CWD, path, REGULAR, Mode::empty())?.into(), LIMIT + head.len() + NONCE + 16)?;
    ensure!(raw.starts_with(&head) && raw.len() >= head.len() + NONCE + 16, "invalid backup format or role");
    let (meta, data) = raw.split_at_mut(head.len() + NONCE);
    let (body, tag) = data.split_at_mut(data.len() - 16);
    cipher.decrypt_in_place_detached(XNonce::from_slice(&meta[head.len()..]), &head, body, (&*tag).into())
        .map_err(|_| anyhow::anyhow!("backup authentication failed"))?;
    let mut cursor = &*body;
    let (main, bytes) = record(&mut cursor)?;
    let expected = references(kind, &main, bytes)?;
    let mut files = BTreeMap::from([(main, bytes)]);
    while !cursor.is_empty() {
        let (name, bytes) = record(&mut cursor)?;
        ensure!(expected.files.contains_key(&name) && files.insert(name, bytes).is_none(),
                "unexpected or duplicate file");
    }
    expected.validate(&files)?;
    if let Some(out) = out { restore(out, &files)?; }
    Ok(files.len())
}

fn restore(out: &Path, files: &BTreeMap<PathBuf, &[u8]>) -> Result<()> {
    let dir = parent(out);
    ensure!(!out.try_exists()?, "restore destination already exists");
    let stage = tempfile::Builder::new().prefix(".rfrp-restore-")
        .permissions(fs::Permissions::from_mode(0o700)).tempdir_in(dir)?;
    let mut dirs = BTreeSet::new();
    for (name, bytes) in files {
        let target = stage.path().join(name);
        DirBuilder::new().recursive(true).mode(0o700).create(parent(&target))?;
        let mut file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&target)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        dirs.extend(name.ancestors().skip(1));
    }
    for relative in dirs.iter().rev() { File::open(stage.path().join(relative))?.sync_all()?; }
    renameat_with(CWD, stage.path(), CWD, out, RenameFlags::NOREPLACE)?;
    let _ = stage.keep();
    File::open(dir)?.sync_all().context("restored, but directory sync failed")
}
