//! The read-only part of a test's world: the system directories plus any `--env` directories
//! (a virtualenv, a cargo registry). One id covers all of it; single files are not inputs.

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

pub const SYSTEM: [&str; 6] = ["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64"];

/// The only parts of /etc a test can see. The rest can hold secrets (k3s, ssh, shadow) or
/// changes at every boot (resolv.conf, hosts), which would expire every receipt.
pub const ETC: [&str; 21] = [
    "/etc/alternatives",
    "/etc/bash.bashrc",
    "/etc/ca-certificates",
    "/etc/debian_version",
    "/etc/fonts",
    "/etc/group",
    "/etc/inputrc",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/locale.conf",
    "/etc/localtime",
    "/etc/magic",
    "/etc/mime.types",
    "/etc/nsswitch.conf",
    "/etc/os-release",
    "/etc/passwd",
    "/etc/profile",
    "/etc/protocols",
    "/etc/services",
    "/etc/ssl/certs",
];

pub struct Env {
    pub id: String,
    /// Extra read-only directories, visible at the same path inside the sandbox.
    pub dirs: Vec<PathBuf>,
    /// Mount points inside the environment. Their contents are not covered by `id`.
    pub skipped: Vec<PathBuf>,
}

impl Env {
    /// Walks every environment file (about half a second for /usr), so scan once and reuse it
    /// for many records or checks.
    pub fn scan(dirs: &[PathBuf]) -> Result<Self> {
        let mut dirs = dirs.to_vec();
        dirs.sort();
        dirs.dedup();
        for dir in &dirs {
            let real = dir
                .canonicalize()
                .with_context(|| format!("--env {}", dir.display()))?;
            if real != *dir {
                bail!(
                    "--env {}: give the real path, {}",
                    dir.display(),
                    real.display()
                );
            }
        }
        let mut skipped = vec![];
        let mut hash = Sha256::new();
        hash.update(std::env::consts::ARCH);
        hash.update(fs::read("/proc/sys/kernel/osrelease")?);
        let extra = dirs.iter().map(PathBuf::as_path);
        for dir in SYSTEM.iter().map(Path::new).chain(extra) {
            scan(dir, false, &mut hash, &mut skipped)?;
        }
        for path in ETC {
            scan(Path::new(path), true, &mut hash, &mut skipped)?;
        }
        Ok(Self {
            id: crate::hex(hash),
            dirs,
            skipped,
        })
    }
}

/// Paths, modes, sizes and times; for /etc (small, and rewritten without real changes) the
/// contents instead of times.
fn scan(path: &Path, contents: bool, hash: &mut Sha256, skipped: &mut Vec<PathBuf>) -> Result<()> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        meta => scan_entry(path, &meta?, contents, hash, skipped),
    }
}

fn scan_entry(
    path: &Path,
    meta: &fs::Metadata,
    contents: bool,
    hash: &mut Sha256,
    skipped: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut note = |what: &[u8]| {
        hash.update((what.len() as u64).to_le_bytes());
        hash.update(what);
    };
    note(path.as_os_str().as_bytes());
    note(&meta.mode().to_le_bytes());
    if meta.is_symlink() {
        note(fs::read_link(path)?.as_os_str().as_bytes());
    } else if meta.is_dir() {
        let mut entries = fs::read_dir(path)?
            // One `fstatat` each: with a full path walk per file this is the slowest part of `obs`.
            .map(|e| e.and_then(|e| Ok((e.path(), e.metadata()?))))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (entry, entry_meta) in entries {
            if entry_meta.is_dir() && entry_meta.dev() != meta.dev() {
                skipped.push(entry);
                continue;
            }
            scan_entry(&entry, &entry_meta, contents, hash, skipped)?;
        }
    } else if contents && meta.is_file() {
        note(&fs::read(path)?);
    } else {
        note(&meta.size().to_le_bytes());
        note(&meta.mtime().to_le_bytes());
        note(&meta.mtime_nsec().to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_follows_file_changes() {
        let dir = std::env::temp_dir().join(format!("obs-env-{}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        let dir = dir.canonicalize().unwrap();
        fs::write(dir.join("sub/a"), "1").unwrap();
        let id = || {
            let (mut hash, mut skipped) = (Sha256::new(), vec![]);
            scan(&dir, false, &mut hash, &mut skipped).unwrap();
            crate::hex(hash)
        };
        let first = id();
        assert_eq!(first, id());
        fs::write(dir.join("sub/a"), "22").unwrap();
        let second = id();
        assert_ne!(first, second);
        fs::write(dir.join("sub/b"), "").unwrap();
        assert_ne!(second, id());
        fs::remove_dir_all(&dir).unwrap();
    }
}
