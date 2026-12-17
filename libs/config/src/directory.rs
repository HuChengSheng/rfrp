//! One startup snapshot, shared by client directory verification and serving.
use anyhow::{Context, Result};
use std::{fs, io, path::{Path, PathBuf}};

#[derive(Default)]
pub struct ConfigFiles {
    pub files: Vec<PathBuf>,
    pub errors: usize,
}

impl ConfigFiles {
    fn record(&mut self, path: &Path, err: io::Error) {
        self.errors += 1;
        eprintln!("cannot inspect {}: {err}", path.display());
    }
}

pub fn scan(root: &Path) -> Result<ConfigFiles> {
    let mut found = ConfigFiles::default();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if dir == root => return Err(err).with_context(|| format!("opening configuration directory {}", root.display())),
            Err(err) => { found.record(&dir, err); continue; }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => { found.record(&dir, err); continue; }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_symlink() => match fs::metadata(&path) {
                    Ok(target) if target.is_file() => found.files.push(path),
                    Ok(_) => {}
                    Err(err) => found.record(&path, err),
                },
                Ok(kind) if kind.is_dir() => {
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        match entry.metadata() {
                            Ok(m) if m.file_attributes() & 0x400 != 0 => continue, // Junction or other reparse point.
                            Err(err) => { found.record(&path, err); continue; }
                            Ok(_) => {}
                        }
                    }
                    pending.push(path);
                }
                Ok(kind) if kind.is_file() => found.files.push(path),
                Ok(_) => {} // A FIFO or device is not a configuration file.
                Err(err) => found.record(&path, err),
            }
        }
    }
    found.files.sort_unstable();
    Ok(found)
}
