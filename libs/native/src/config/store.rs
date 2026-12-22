//! A client-owned snapshot of direct mappings. No credentials, file paths or
//! environment expansion are accepted from a management request.
use super::{AccessPath, ClientConfig, Compression, Service, ServiceKind};
use crate::{
    private::{Access, Protocol},
    private_file::persistence,
    session::MAX_SERVICES,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_BYTES: usize = 512 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum StoreEntry {
    Service {
        name: String,
        #[serde(rename = "type", default)]
        protocol: ServiceKind,
        port: Option<u16>,
        target: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        compression: Option<Compression>,
        #[serde(skip_serializing_if = "Option::is_none")]
        multiplex: Option<bool>,
        #[serde(default)]
        direct: bool,
    },
    Access {
        name: String,
        #[serde(rename = "type")]
        protocol: ServiceKind,
        provider: String,
        service: String,
        bind: SocketAddr,
        path: Option<AccessPath>,
    },
}

impl StoreEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Service { name, .. } | Self::Access { name, .. } => name,
        }
    }

    fn is_service(&self) -> bool {
        matches!(self, Self::Service { .. })
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            super::valid_name(self.name())
                && !self.name().trim().is_empty()
                && !self.name().starts_with('-'),
            "use a Store name of 1-128 bytes without control characters or a leading dash"
        );
        match self {
            Self::Service {
                protocol,
                port,
                target,
                direct,
                ..
            } => {
                ensure!(
                    *protocol != ServiceKind::Vnet,
                    "configure VNET in the main file"
                );
                ensure!(
                    protocol.private() == port.is_none(),
                    "omit port on private services and set it on public services"
                );
                ensure!(
                    !matches!(port, Some(0)) || protocol.automatic(0),
                    "port 0 is available only for TCP and UDP"
                );
                ensure!(
                    !*direct || *protocol == ServiceKind::Ptcp,
                    "direct requires ptcp"
                );
                let address = target.strip_prefix("http://").unwrap_or(target);
                ensure!(
                    address.len() <= 1024 && !address.starts_with("unix:") && super::host(address).is_ok(),
                    "use a direct host:port target or http://host:port for HTTP"
                );
                ensure!(
                    address == target || matches!(protocol, ServiceKind::Http | ServiceKind::Https),
                    "http:// targets require an HTTP or HTTPS route"
                );
            }
            Self::Access {
                protocol,
                provider,
                service,
                bind,
                path,
                ..
            } => {
                ensure!(
                    matches!(protocol, ServiceKind::Ptcp | ServiceKind::Pudp),
                    "access requires ptcp or pudp"
                );
                ensure!(
                    bind.ip().is_loopback() && bind.port() != 0,
                    "use a loopback bind address and a nonzero port"
                );
                ensure!(
                    *protocol != ServiceKind::Pudp || path.is_none_or(|p| p == AccessPath::Relay),
                    "pudp requires path = 'relay' or no path"
                );
                ensure!(
                    super::valid_name(provider) && super::valid_name(service),
                    "invalid private provider or service"
                );
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum StoreEdit {
    Add { entry: StoreEntry },
    Set { entry: StoreEntry },
    Remove { name: String },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    revision: u64,
    entries: Vec<StoreEntry>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    path: PathBuf,
    digest: Option<[u8; 32]>,
    document: Document,
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    persistence::no_follow(&mut opts);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(rfrp_config::discovery::read_error(path, e)),
    };
    persistence::regular(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "Store exceeds 512 KiB");
    Ok(Some(bytes))
}

impl Snapshot {
    pub(super) fn load(root: &Path, file: &Path) -> Result<Self> {
        let path = root.parent().unwrap_or(Path::new(".")).join(file);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = parent
            .canonicalize()
            .with_context(|| format!("store_file requires an existing directory {parent:?}. Check the mount and directory permissions"))?
            .join(file.file_name().context("store_file must name a file")?);
        ensure!(
            path.parent().is_some_and(Path::is_dir),
            "store_file parent must be a directory"
        );
        ensure!(
            root.canonicalize().ok().as_ref() != Some(&path),
            "store_file cannot be the main configuration"
        );
        let (document, digest) = if let Some(bytes) = read(&path)
            .with_context(|| format!("cannot read store_file {path:?}. Use a readable regular JSON file, never a symlink"))?
        {
            let doc: Document = serde_json::from_slice(&bytes).map_err(|e| {
                anyhow::anyhow!(
                    "invalid Store JSON in {path:?} at line {}, column {}. Restore the last valid snapshot",
                    e.line(),
                    e.column()
                )
            })?;
            ensure!(
                doc.schema_version == 1 && doc.revision > 0,
                "unsupported Store schema or revision"
            );
            (doc, Some(Sha256::digest(&bytes).into()))
        } else {
            (
                Document {
                    schema_version: 1,
                    revision: 0,
                    entries: vec![],
                },
                None,
            )
        };
        Ok(Self {
            path,
            digest,
            document,
        })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.document.revision
    }
    pub(crate) fn entries(&self) -> &[StoreEntry] {
        &self.document.entries
    }
    pub(crate) fn service_count(&self) -> usize {
        self.entries().iter().filter(|e| e.is_service()).count()
    }

    pub(crate) fn access_count(&self) -> usize {
        self.entries().len() - self.service_count()
    }

    pub(super) fn append(&self, cfg: &mut ClientConfig) -> Result<()> {
        let mut names = cfg
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect::<HashSet<_>>();
        for (index, entry) in self.entries().iter().enumerate() {
            entry
                .validate()
                .with_context(|| format!("invalid Store entry {index}"))?;
            ensure!(
                names.insert(entry.name().to_owned()),
                "Store name already used by another entry or a file service"
            );
            match entry {
                StoreEntry::Service {
                    name,
                    protocol,
                    port,
                    target,
                    compression,
                    multiplex,
                    direct,
                } => {
                    cfg.services.push(Service {
                        name: name.clone(),
                        kind: *protocol,
                        port: *port,
                        target: target.clone(),
                        compression: *compression,
                        multiplex: *multiplex,
                        direct: *direct,
                        ..Default::default()
                    });
                }
                StoreEntry::Access {
                    protocol,
                    provider,
                    service,
                    bind,
                    path,
                    ..
                } => {
                    cfg.access.push(Access {
                        protocol: if *protocol == ServiceKind::Ptcp {
                            Protocol::Tcp
                        } else {
                            Protocol::Udp
                        },
                        provider: provider.clone(),
                        service: service.clone(),
                        bind: Some(*bind),
                        path: *path,
                        peer: None,
                    });
                }
            }
        }
        ensure!(
            cfg.services.len() <= MAX_SERVICES && cfg.access.len() <= MAX_SERVICES,
            super::Hint("file and Store together allow up to 64 services and 64 access listeners")
        );
        Ok(())
    }

    pub(crate) fn check_disk(&self) -> Result<()> {
        let current = read(&self.path)
            .context("cannot check store_file")?
            .map(|bytes| Sha256::digest(&bytes).into());
        ensure!(
            self.digest == current,
            "Store changed on disk. Inspect the file and restart the client before editing"
        );
        Ok(())
    }

    pub(crate) fn edit(
        self: &Arc<Self>,
        edit: StoreEdit,
        expected: Option<u64>,
    ) -> Result<Arc<Self>> {
        ensure!(
            expected.is_none_or(|r| r == self.revision()),
            "Store revision conflict. Run 'rfrpc store ls -j' and review the current entries"
        );
        let mut next = (**self).clone();
        let doc = &mut next.document;
        match edit {
            StoreEdit::Add { entry } => {
                entry.validate()?;
                ensure!(
                    !self.entries().iter().any(|e| e.name() == entry.name()),
                    "Store name already exists. Use 'store set' to replace it"
                );
                doc.entries.push(entry);
            }
            StoreEdit::Set { entry } => {
                entry.validate()?;
                let row = doc
                    .entries
                    .iter_mut()
                    .find(|e| e.name() == entry.name())
                    .context("Store entry not found. Use 'store add' to create it")?;
                ensure!(
                    row.is_service() == entry.is_service(),
                    "remove the entry before changing its kind"
                );
                if row == &entry {
                    return Ok(self.clone());
                }
                *row = entry;
            }
            StoreEdit::Remove { name } => {
                let i = doc.entries.iter().position(|e| e.name() == name).context(
                    "Store entry not found. File mappings must be edited in the configuration",
                )?;
                doc.entries.remove(i);
            }
        }
        doc.revision = doc
            .revision
            .checked_add(1)
            .context("Store revision exhausted")?;
        Ok(Arc::new(next))
    }

    pub(crate) fn stage(self: &Arc<Self>, next: &mut Arc<Self>) -> Result<Publication> {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".lock");
        let lock = persistence::lock_file(Path::new(&name))
            .context("cannot open Store lock. Make the store_file directory writable by the client. In Docker use a read-write mount or a separate writable volume for the Store")?;
        lock.try_lock().context("Store is busy")?;
        self.check_disk()?;
        let mut bytes = serde_json::to_vec_pretty(&next.document)?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= MAX_BYTES, "Store exceeds 512 KiB");
        let parent = self.path.parent().context("missing Store directory")?;
        let mut file = persistence::stage(parent)
            .context("cannot stage Store. Check free space and write access to the store_file directory. In Docker use a writable volume")?;
        file.write_all(&bytes)
            .and_then(|_| file.as_file().sync_all())
            .context("cannot flush staged Store. Check free space")?;
        Arc::make_mut(next).digest = Some(Sha256::digest(&bytes).into());
        Ok(Publication {
            _lock: lock,
            file,
            previous: self.clone(),
        })
    }
}

// The session owns this after dispatch. A denied registration or failed bind
// simply drops the temporary file and the stable sibling lock.
pub(crate) struct Publication {
    _lock: File,
    file: tempfile::NamedTempFile,
    previous: Arc<Snapshot>,
}

impl Publication {
    pub(crate) async fn commit(self) -> Result<bool> {
        tokio::task::spawn_blocking(move || {
            self.previous.check_disk()?;
            let path = &self.previous.path;
            persistence::publish_synced(self.file, path, self.previous.digest.is_some()).context(
                "cannot publish Store. Check permissions and mount the containing directory",
            )?;
            // A directory fsync failure cannot undo the rename. Keep the
            // running state consistent with the visible file and warn.
            #[cfg(unix)]
            if File::open(path.parent().unwrap())
                .and_then(|dir| dir.sync_all())
                .is_err()
            {
                return Ok(false);
            }
            Ok(true)
        })
        .await
        .context("Store publisher stopped")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(name: &str) -> StoreEdit {
        StoreEdit::Add {
            entry: StoreEntry::Service {
                name: name.into(),
                protocol: ServiceKind::Tcp,
                port: Some(0),
                target: "127.0.0.1:8080".into(),
                compression: None,
                multiplex: None,
                direct: false,
            },
        }
    }

    #[tokio::test]
    async fn lock_and_final_compare_protect_the_saved_snapshot() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("client.toml");
        let store = Path::new("routes.store");
        let first = Arc::new(Snapshot::load(&root, store)?);
        let other = Arc::new(Snapshot::load(&root, store)?);
        let mut next = first.edit(add("web"), Some(0))?;
        let mut stale = other.edit(add("old"), Some(0))?;
        let staged = first.stage(&mut next)?;
        assert!(!first.path.exists());
        assert!(other.stage(&mut stale).is_err());
        assert!(staged.commit().await?);
        assert!(other.stage(&mut stale).is_err());
        assert_eq!(Snapshot::load(&root, store)?.revision(), 1);
        let mut changed = next.edit(add("test"), Some(1))?;
        let staged = next.stage(&mut changed)?;
        std::fs::write(&first.path, b"externally replaced")?;
        assert!(staged.commit().await.is_err());
        assert_eq!(std::fs::read(&first.path)?, b"externally replaced");
        assert!(Snapshot::load(&root, store).is_err());
        Ok(())
    }

    #[test]
    fn saved_services_distinguish_inheritance_from_explicit_auto() -> Result<()> {
        let mut row = serde_json::json!({"kind":"service","name":"docs","type":"tcp","port":6000,"target":"127.0.0.1:8080"});
        for mode in [None, Some(true), Some(false)] {
            row["multiplex"] = serde_json::json!(mode);
            let saved = serde_json::to_value(serde_json::from_value::<StoreEntry>(row.clone())?)?;
            assert_eq!(saved.get("multiplex").is_some(), mode.is_some());
            assert_eq!(saved["multiplex"].as_bool(), mode);
        }
        for value in [None, Some("auto"), Some("off"), Some("on")] {
            row["compression"] = serde_json::json!(value);
            let saved = serde_json::to_value(serde_json::from_value::<StoreEntry>(row.clone())?)?;
            assert_eq!(saved.get("compression").is_some(), value.is_some());
            assert_eq!(saved["compression"].as_str(), value);
            assert!(serde_json::from_value::<StoreEntry>(saved)? == serde_json::from_value::<StoreEntry>(row.clone())?);
        }
        Ok(())
    }

    #[test]
    fn transport_credentials_and_file_targets_are_not_store_entries() -> Result<()> {
        let row = serde_json::json!({"kind":"service","name":"web","type":"tcp","port":6000,"target":"127.0.0.1:8080"});
        for key in [
            "token",
            "cert_file",
            "plugin",
            "auth",
            "includes",
            "store_file",
        ] {
            let mut bad = row.clone();
            bad[key] = "private".into();
            assert!(serde_json::from_value::<StoreEntry>(bad).is_err());
        }
        for target in [
            "unix:/tmp/socket",
            "http://user:pass@host:80",
            "host:0",
            "host:80/path",
        ] {
            let mut bad = row.clone();
            bad["target"] = target.into();
            assert!(serde_json::from_value::<StoreEntry>(bad)?
                .validate()
                .is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuse_links_and_drop_unpublished_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("rfrpc.toml");
        let path = temp.path().join("routes.store");
        let first = Arc::new(Snapshot::load(&root, &path)?);
        let mut next = first.edit(add("web"), None)?;
        drop(first.stage(&mut next)?);
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
        std::os::unix::fs::symlink("missing", &path)?;
        assert!(Snapshot::load(&root, &path).is_err());
        assert!(first.stage(&mut next).is_err());
        Ok(())
    }
}
