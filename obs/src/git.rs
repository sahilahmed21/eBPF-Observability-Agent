//! The parts of git a receipt needs: one tree's listing, and a clean checkout of it.

use crate::receipt::{Kind, escape};
use anyhow::{Context as _, Result, bail};
use std::collections::BTreeMap;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::{fs::MetadataExt as _, process::CommandExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Repo {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    /// Owner of the checkout. As root, git runs as this user: a repo's own config can make git
    /// run programs.
    pub uid: u32,
    pub gid: u32,
}

impl Repo {
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let meta = dir.metadata()?;
        let mut repo = Self {
            root: dir,
            common_dir: PathBuf::new(),
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let ask = |what: &str| -> Result<PathBuf> {
            let mut out = repo.git(&["rev-parse", "--path-format=absolute", what])?;
            out.pop();
            Ok(std::ffi::OsString::from_vec(out).into())
        };
        let (root, common_dir) = (ask("--show-toplevel")?, ask("--git-common-dir")?);
        (repo.root, repo.common_dir) = (root, common_dir);
        Ok(repo)
    }

    pub fn git_command(&self, args: &[&str]) -> Command {
        self.prepare(Command::new("git"), args)
    }

    /// For commands that talk to a remote: with a time limit, no questions, and the settings of a
    /// user who runs this as themselves (credentials, ssh).
    pub fn remote_command(&self, args: &[&str]) -> Command {
        let limit = if args.first() == Some(&"push") {
            "60"
        } else {
            "600"
        };
        let mut cmd = Command::new("timeout");
        cmd.args(["-k", "5", limit, "git"]);
        let mut cmd = self.prepare(cmd, args);
        cmd.env_remove("GIT_CONFIG_NOSYSTEM")
            .env_remove("GIT_CONFIG_GLOBAL");
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }

    fn prepare(&self, mut cmd: Command, args: &[&str]) -> Command {
        cmd.arg("-C")
            .arg(&self.root)
            .args(args)
            .stdin(Stdio::null());
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            cmd.env_remove(var);
        }
        // The checkout must depend on the tree alone, not on this user's line-ending settings.
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        if unsafe { libc::geteuid() } == 0 && self.uid != 0 {
            // Root's own home and config are not readable for the repo's owner.
            cmd.uid(self.uid).gid(self.gid).env("HOME", "/nonexistent");
            cmd.env_remove("XDG_CONFIG_HOME");
        }
        cmd
    }

    pub fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        run(self.git_command(args))
    }

    /// Write `tree` (and nothing else) to the existing empty directory `dir`.
    pub fn checkout(&self, tree: &Tree, dir: &Path, index: &Path) -> Result<()> {
        let mut read = self.git_command(&["read-tree", &tree.oid]);
        read.env("GIT_INDEX_FILE", index);
        run(read)?;
        // Not --prefix: that takes .gitattributes from the user's checkout, edits included.
        let mut write = self.git_command(&["checkout-index", "--all"]);
        write.env("GIT_WORK_TREE", dir).env("GIT_INDEX_FILE", index);
        run(write)?;
        Ok(())
    }
}

pub(crate) fn run(mut cmd: Command) -> Result<Vec<u8>> {
    let out = cmd.output().context("run git")?;
    if !out.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Git mode: 100644, 100755, 120000, 040000 or 160000.
    pub mode: String,
    pub oid: String,
}

/// Every entry of one git tree, directories included. Paths are repo-relative and escaped
/// ([`escape`]), so are all paths passed in; the root is `.`.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub oid: String,
    pub entries: BTreeMap<String, Entry>,
}

impl Tree {
    pub fn load(repo: &Repo, rev: &str) -> Result<Self> {
        let oid = repo.git(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{tree}}"),
        ])?;
        let oid = String::from_utf8(oid)?.trim().to_string();
        let list = repo.git(&["ls-tree", "-r", "-t", "-z", "--full-tree", &oid])?;
        Self::parse(oid, &list)
    }

    fn parse(oid: String, list: &[u8]) -> Result<Self> {
        let mut entries = BTreeMap::new();
        for line in list.split(|b| *b == 0).filter(|l| !l.is_empty()) {
            let tab = line
                .iter()
                .position(|b| *b == b'\t')
                .context("bad ls-tree line")?;
            let meta = std::str::from_utf8(&line[..tab])?;
            let [mode, _, oid] = meta.split(' ').collect::<Vec<_>>()[..] else {
                bail!("bad ls-tree line: {meta}");
            };
            let entry = Entry {
                mode: mode.into(),
                oid: oid.into(),
            };
            entries.insert(escape(&line[tab + 1..]), entry);
        }
        Ok(Self { oid, entries })
    }

    pub fn is_dir(&self, path: &str) -> bool {
        path == "." || self.entries.get(path).is_some_and(|e| e.mode == "040000")
    }

    /// What a test that used `path` in this way could have seen, as a comparable string.
    pub fn observe(&self, path: &str, kind: Kind) -> String {
        if kind == Kind::Names {
            return if self.is_dir(path) {
                self.names(path)
            } else {
                String::new()
            };
        }
        if self.is_dir(path) {
            return "040000".into();
        }
        match (self.entries.get(path), kind) {
            // The mode is part of it: losing the executable bit breaks a script.
            (Some(e), Kind::Content) => format!("{}:{}", e.mode, e.oid),
            // `stat` also shows the size, but nearly every caller only asks for the type, and
            // test runners stat every file they pass. The audit covers the rest.
            (Some(e), _) => e.mode.clone(),
            // ENOTDIR and ENOENT are different answers.
            (None, _) if self.has_file_above(path) => "notdir".into(),
            (None, _) => String::new(),
        }
    }

    /// The first entry of a directory that is new in `new`, gone from it, or of another type: what
    /// a changed listing is about.
    pub fn changed_name<'a>(&'a self, new: &'a Tree, dir: &str) -> Option<&'a str> {
        let kind = |tree: &'a Tree, path| tree.entries.get(path).map(|e: &Entry| &e.mode[..3]);
        let paths = self.entries.keys().chain(new.entries.keys());
        paths
            .filter(|p| p.rsplit_once('/').map_or(".", |(parent, _)| parent) == dir)
            .filter(|p| kind(self, *p) != kind(new, *p))
            .map(String::as_str)
            .min()
    }

    fn has_file_above(&self, path: &str) -> bool {
        path.match_indices('/')
            .any(|(i, _)| self.entries.contains_key(&path[..i]) && !self.is_dir(&path[..i]))
    }

    /// Hash of a directory's entry names and types (`getdents` shows both).
    fn names(&self, dir: &str) -> String {
        let prefix = if dir == "." {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut list = String::new();
        for (path, entry) in self.entries.range(prefix.clone()..) {
            let Some(name) = path.strip_prefix(&prefix) else {
                break;
            };
            if !name.contains('/') {
                list += &format!("{} {name}\n", &entry.mode[..3]);
            }
        }
        crate::sha256(list.as_bytes())
    }
}

/// Repo-relative form of an absolute path, escaped; `None` if it is not in the repo.
pub fn relative(root: &Path, path: &[u8]) -> Option<String> {
    match path.strip_prefix(root.as_os_str().as_bytes())? {
        [] => Some(".".into()),
        [b'/', rest @ ..] => Some(escape(rest)),
        _ => None,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn tree(files: &[(&str, &str, &str)]) -> Tree {
        let mut list = vec![];
        for (path, mode, oid) in files {
            list.extend(format!("{mode} any {oid}\t{path}\0").bytes());
        }
        Tree::parse("t".into(), &list).unwrap()
    }

    #[test]
    fn observes_each_kind() {
        let t = tree(&[
            ("a", "040000", "1"),
            ("a/x.py", "100644", "2"),
            ("a/new\nline", "100755", "3"),
            ("a.txt", "100644", "4"),
        ]);
        assert_eq!(t.observe("a/x.py", Kind::Content), "100644:2");
        assert_eq!(t.observe("a/x.py", Kind::Exists), "100644");
        assert_eq!(t.observe("a/new\\nline", Kind::Content), "100755:3");
        assert_eq!(t.observe("a", Kind::Exists), "040000");
        assert_eq!(t.observe("a/y.py", Kind::Missing), "");
        assert_eq!(t.observe("a.txt/y.py", Kind::Missing), "notdir");
        assert_eq!(t.observe("a.txt", Kind::Names), "");
    }

    #[test]
    fn names_change_with_entries_and_types_not_contents() {
        let base = tree(&[
            ("a", "040000", "1"),
            ("a/x", "100644", "2"),
            ("ab", "100644", "3"),
        ]);
        let names = |files: &[(&str, &str, &str)], dir| tree(files).observe(dir, Kind::Names);
        let edited = [
            ("a", "040000", "9"),
            ("a/x", "100755", "8"),
            ("ab", "100644", "3"),
        ];
        assert_eq!(base.observe("a", Kind::Names), names(&edited, "a"));
        assert_eq!(base.observe(".", Kind::Names), names(&edited, "."));
        let link = [
            ("a", "040000", "1"),
            ("a/x", "120000", "2"),
            ("ab", "100644", "3"),
        ];
        assert_ne!(base.observe("a", Kind::Names), names(&link, "a"));
        let more = [
            ("a", "040000", "1"),
            ("a/x", "100644", "2"),
            ("a/y", "100644", "2"),
        ];
        assert_ne!(base.observe("a", Kind::Names), names(&more, "a"));
    }

    #[test]
    fn a_changed_listing_names_the_file() {
        let old = [
            ("a", "040000", "1"),
            ("a/x", "100644", "2"),
            ("ab", "100644", "3"),
        ];
        let find = |files: &[(&str, &str, &str)], dir| {
            let (old, new) = (tree(&old), tree(files));
            old.changed_name(&new, dir).map(String::from)
        };
        let mut files = old.to_vec();
        files[1].2 = "edited";
        assert_eq!(find(&files, "a"), None);
        files.push(("a/deep/y", "100644", "5"));
        assert_eq!(find(&files, "a"), None);
        files.push(("a/new", "100644", "5"));
        files.push(("b", "100644", "5"));
        assert_eq!(find(&files, "a").as_deref(), Some("a/new"));
        assert_eq!(find(&files, ".").as_deref(), Some("b"));
        assert_eq!(find(&old[..1], "a").as_deref(), Some("a/x"));
        files[1].1 = "120000";
        assert_eq!(find(&files[..3], "a").as_deref(), Some("a/x"));
    }

    #[test]
    fn relative_needs_a_whole_component() {
        let root = Path::new("/r/repo");
        assert_eq!(relative(root, b"/r/repo").as_deref(), Some("."));
        assert_eq!(relative(root, b"/r/repo/a/b").as_deref(), Some("a/b"));
        assert_eq!(relative(root, b"/r/repo2/a"), None);
    }
}
