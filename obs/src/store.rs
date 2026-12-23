//! Receipt files: `<git common dir>/obs/receipts/<hash of target>/<hash of receipt>.json`.
//! Failed audits: `<git common dir>/obs/misses/<hash of target>.json`.

use crate::git::Repo;
use crate::receipt::{Misses, Receipt, target_id};
use anyhow::{Context as _, Result, bail};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const KEEP: usize = 20;

fn dir(repo: &Repo, target: &str) -> PathBuf {
    repo.common_dir.join("obs/receipts").join(target_id(target))
}

/// Act as the repo's owner on the file system: root must not follow links planted in `.git`.
fn as_owner<T>(repo: &Repo, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if unsafe { libc::geteuid() } != 0 {
        return f();
    }
    unsafe {
        libc::setfsgid(repo.gid);
        libc::setfsuid(repo.uid);
    }
    let r = f();
    unsafe {
        libc::setfsuid(0);
        libc::setfsgid(0);
    }
    r
}

/// Whoever can write to the gate's clone can add a receipt, and with it merge anything. Its owner is
/// trusted; this refuses a clone that everybody can write to.
pub fn check_private(repo: &Repo) -> Result<()> {
    for dir in [&repo.root, &repo.common_dir, &repo.common_dir.join("obs")] {
        if dir.metadata().is_ok_and(|m| m.mode() & 0o002 != 0) {
            bail!("{}: everybody can write here", dir.display());
        }
    }
    Ok(())
}

/// The one form in which a receipt is stored and hashed.
pub fn json(receipt: &Receipt) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(receipt)?)
}

pub fn id(receipt: &Receipt) -> Result<String> {
    Ok(crate::sha256(&json(receipt)?))
}

/// Store a receipt and return its id. Storing the same receipt again changes nothing.
pub fn save(repo: &Repo, receipt: &Receipt) -> Result<String> {
    let json = json(receipt)?;
    let id = crate::sha256(&json);
    let dir = dir(repo, &receipt.target);
    as_owner(repo, || {
        write(&dir, &id, &json)?;
        for (_, old) in newest_first(&dir)?.into_iter().skip(KEEP) {
            // A recorder running at the same time may have removed it already.
            let _ = fs::remove_file(old);
        }
        Ok(())
    })
    .with_context(|| format!("store receipt in {}", dir.display()))?;
    Ok(id)
}

fn write(dir: &Path, name: &str, json: &[u8]) -> Result<()> {
    fs::create_dir_all(dir)?;
    let thread = unsafe { libc::gettid() }; // a repeated receipt can arrive twice at once
    let tmp = dir.join(format!(".{name}.{thread}"));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(json)?;
    f.sync_all()?;
    fs::rename(&tmp, dir.join(format!("{name}.json")))?;
    // The folders above may be new as well.
    for dir in dir.ancestors().take(3) {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// The receipt with this id.
pub fn find(repo: &Repo, id: &str) -> Result<Receipt> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{id}: not a receipt id");
    }
    let dir = repo.common_dir.join("obs/receipts");
    for target in fs::read_dir(&dir).with_context(|| format!("no receipts in {}", dir.display()))? {
        match fs::read(target?.path().join(format!("{id}.json"))) {
            Ok(json) => {
                return serde_json::from_slice(&json).with_context(|| format!("receipt {id}"));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("receipt {id}")),
        }
    }
    bail!("no receipt {id}")
}

/// Remember that an audit of `receipt` failed, until someone deletes the file.
pub fn save_miss(repo: &Repo, receipt: &Receipt, id: &str, what: &str) -> Result<()> {
    let dir = repo.common_dir.join("obs/misses");
    let json = serde_json::json!({ "target": receipt.target, "receipt": id, "difference": what });
    as_owner(repo, || {
        write(
            &dir,
            &target_id(&receipt.target),
            json.to_string().as_bytes(),
        )
    })
    .with_context(|| format!("store the failed audit in {}", dir.display()))
}

/// By file name alone: a damaged file still counts.
pub fn misses(repo: &Repo) -> Result<Misses> {
    let dir = repo.common_dir.join("obs/misses");
    let mut misses = Misses::default();
    match fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        entries => {
            for entry in entries.with_context(|| dir.display().to_string())? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(target) = name.strip_suffix(".json") {
                    misses.0.insert(target.into());
                }
            }
        }
    }
    Ok(misses)
}

/// Receipts of a target, newest first. Files this version cannot read are left out: like a
/// missing receipt, they mean "run the test".
pub fn load(repo: &Repo, target: &str) -> Result<Vec<Receipt>> {
    Ok(load_dated(repo, target)?.into_iter().map(|r| r.1).collect())
}

/// The same, each with the time it was stored.
pub fn load_dated(repo: &Repo, target: &str) -> Result<Vec<(SystemTime, Receipt)>> {
    let files = newest_first(&dir(repo, target))?;
    Ok(files
        .into_iter()
        .filter_map(|(time, file)| Some((time, read(&file)?)))
        .filter(|(_, r)| r.target == target)
        .collect())
}

/// Every target that has a receipt, in order.
pub fn targets(repo: &Repo) -> Result<Vec<String>> {
    let mut targets = vec![];
    match fs::read_dir(repo.common_dir.join("obs/receipts")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        dirs => {
            for dir in dirs? {
                let files = newest_first(&dir?.path())?;
                targets.extend(files.iter().find_map(|(_, f)| read(f)).map(|r| r.target));
            }
        }
    }
    targets.sort();
    Ok(targets)
}

fn read(file: &Path) -> Option<Receipt> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

fn newest_first(dir: &Path) -> Result<Vec<(SystemTime, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        r => r?,
    };
    let mut files = vec![];
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            if let Ok(meta) = path.metadata() {
                files.push((meta.modified()?, path));
            }
        }
    }
    files.sort();
    files.reverse();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receipt::{RECORDER_VERSION, Status, VERSION};

    #[test]
    fn keeps_the_newest_per_target() {
        let tmp = std::env::temp_dir().join(format!("obs-store-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let meta = tmp.metadata().unwrap();
        let repo = Repo {
            root: tmp.clone(),
            common_dir: tmp.clone(),
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let mut r = Receipt {
            version: VERSION,
            recorder_version: RECORDER_VERSION.into(),
            target: "other".into(),
            command: vec![],
            tree: String::new(),
            env_id: String::new(),
            inputs: vec![],
            status: Status::Complete,
            exit_code: 0,
            duration_ms: 0,
        };
        save(&repo, &r).unwrap();
        r.target = "a/../b::c".into();
        for i in 0..KEEP as u64 + 3 {
            r.duration_ms = i;
            assert_eq!(save(&repo, &r).unwrap(), save(&repo, &r).unwrap());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let got: Vec<u64> = load(&repo, &r.target)
            .unwrap()
            .iter()
            .map(|r| r.duration_ms)
            .collect();
        assert_eq!(got, (3..KEEP as u64 + 3).rev().collect::<Vec<_>>());
        assert_eq!(load(&repo, "other").unwrap().len(), 1);
        assert!(load(&repo, "none").unwrap().is_empty());
        assert_eq!(targets(&repo).unwrap(), ["a/../b::c", "other"]);

        let id = save(&repo, &r).unwrap();
        assert_eq!(find(&repo, &id).unwrap(), r);
        assert!(find(&repo, "00").is_err() && find(&repo, "../x").is_err());
        assert!(misses(&repo).unwrap().0.is_empty());
        save_miss(&repo, &r, &id, "x").unwrap();
        save_miss(&repo, &r, &id, "y").unwrap();
        fs::write(tmp.join("obs/misses/damaged.json"), "").unwrap();
        let failed = misses(&repo).unwrap().0;
        assert!(failed.len() == 2 && failed.contains(&target_id(&r.target)));
        fs::remove_dir_all(&tmp).unwrap();
    }
}
