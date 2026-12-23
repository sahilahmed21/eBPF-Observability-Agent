//! Does a receipt name everything its result depended on? Run the command again on trees that
//! differ from the recorded one wherever the receipt allows it: the result must be the same.

use crate::git::{Entry, Tree, relative};
use crate::receipt::{Kind, Misses, Receipt, Verdict, check};
use crate::record::{Request, rerun};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::ffi::OsStrExt as _;

/// Runs of each kind that must confirm a difference before it counts as a miss.
const CONFIRM: usize = 3;
const NEW: &str = "obs-audit-new";
/// Plausible names (`conftest.py`, `package.json`) to put where the receipt says nothing.
const PLAUSIBLE: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Way {
    /// Every file the command did not open has other contents and another size.
    Changed,
    /// Also gone, where no input promises the name; new names in folders it did not list.
    Hidden,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Same,
    /// A miss: the result depends on something the receipt does not name.
    Different(String),
}

/// `req` holds the recorded tree, target and command. Needs root. An audit without a clear answer
/// (stopped, flaky command, other environment) is an error, never [`Outcome::Same`].
pub fn audit(req: &Request, receipt: &Receipt) -> Result<Outcome> {
    let valid = |tree: &Tree| {
        check(
            receipt,
            tree,
            &req.env.id,
            Some(req.command),
            &Misses::default(),
        )
    };
    match valid(req.tree) {
        Verdict::Valid => {}
        other => bail!("cannot audit this receipt here: {other:?}"),
    }
    let root = &req.repo.root;
    let env = req
        .env
        .dirs
        .iter()
        .filter_map(|d| relative(root, d.as_os_str().as_bytes()));
    let env: Vec<String> = env.collect();
    for way in [Way::Changed, Way::Hidden] {
        let tree = mutate(receipt, req.tree, way, &env);
        if valid(&tree) != Verdict::Valid {
            bail!(
                "auditor bug: the {way:?} tree breaks the receipt: {:?}",
                valid(&tree)
            );
        }
        let (mut changed, mut hidden) = (0, 0);
        for (path, entry) in req.tree.entries.iter().filter(|(_, e)| e.mode != "040000") {
            match tree.entries.get(path) {
                None => hidden += 1,
                Some(e) => changed += (e != entry) as usize,
            }
        }
        let added = tree
            .entries
            .keys()
            .filter(|p| !req.tree.entries.contains_key(*p))
            .count();
        eprintln!("obs: audit {way:?}: {changed} changed, {hidden} hidden, {added} added");
        if way == Way::Changed && changed == 0 || way == Way::Hidden && hidden + added == 0 {
            bail!("the receipt names every file, so there is nothing to audit");
        }
        let code = rerun(req, Some(&tree))?;
        if code == receipt.exit_code {
            continue;
        }
        for _ in 0..CONFIRM {
            for (tree, want, what) in [
                (None, receipt.exit_code, "recorded"),
                (Some(&tree), code, "audited"),
            ] {
                eprintln!("obs: audit confirms on the {what} tree");
                let again = rerun(req, tree)?;
                if again != want {
                    bail!(
                        "flaky: exits {want} and {again} on the same {what} tree ({way:?} exits {code})"
                    );
                }
            }
        }
        let how = format!("{way:?}: exits {code}, recorded {}", receipt.exit_code);
        return Ok(Outcome::Different(how));
    }
    Ok(Outcome::Same)
}

/// The tree furthest from `base` for which the receipt is still valid. `env`: environment folders in
/// the repo; the sandbox mounts them there, so no file may take their place.
fn mutate(receipt: &Receipt, base: &Tree, way: Way, env: &[String]) -> Tree {
    let used: BTreeMap<&str, Kind> = receipt
        .inputs
        .iter()
        .map(|i| (&i.path[..], i.kind))
        .collect();
    let parent = |path: &str| path.rfind('/').map_or(".", |i| &path[..i]).to_string();
    let listed = |path: &str| used.get(&parent(path)[..]) == Some(&Kind::Names);
    // A lookup below a file fails differently from one below nothing, so that file must stay.
    let blocking: BTreeSet<&str> = receipt
        .inputs
        .iter()
        .filter(|i| i.kind == Kind::Missing)
        .map(|i| &i.path)
        .chain(env)
        .flat_map(|path| path.match_indices('/').map(|(at, _)| &path[..at]))
        .chain(env.iter().map(String::as_str))
        .collect();
    let mut out = Tree {
        oid: "audit".into(),
        entries: BTreeMap::new(),
    };
    let put = |out: &mut Tree, path: &str, entry: Entry| {
        out.entries.insert(path.into(), entry);
        for (at, _) in path.match_indices('/') {
            if let Some(dir) = base.entries.get(&path[..at]) {
                out.entries.insert(path[..at].into(), dir.clone());
            }
        }
    };
    let new = || Entry {
        mode: "100644".into(),
        oid: "audit".into(),
    };

    for (path, entry) in base.entries.iter().filter(|(_, e)| e.mode != "040000") {
        let kind = used.get(&path[..]);
        let named = kind.is_some() || listed(path) || blocking.contains(&path[..]);
        if way == Way::Hidden && !named {
            continue;
        }
        let mut entry = entry.clone();
        if entry.mode.starts_with("100") && kind != Some(&Kind::Content) {
            entry.oid = "audit".into();
            if kind.is_none() {
                entry.mode = if entry.mode == "100644" {
                    "100755"
                } else {
                    "100644"
                }
                .into();
            }
        }
        put(&mut out, path, entry);
    }
    // Deepest first, so that one new file keeps every folder above it alive too.
    for (path, _) in base
        .entries
        .iter()
        .rev()
        .filter(|(_, e)| e.mode == "040000")
    {
        let named = used.contains_key(&path[..]) || listed(path);
        if named && !out.entries.contains_key(path) {
            put(&mut out, &format!("{path}/{NEW}"), new());
        }
    }
    if way == Way::Hidden {
        let mut counts = HashMap::<&str, usize>::new();
        for input in receipt.inputs.iter().filter(|i| i.kind == Kind::Missing) {
            let name = input.path.rsplit('/').next().unwrap_or_default();
            *counts.entry(name).or_default() += (name != ".gitattributes") as usize;
        }
        let mut names: Vec<_> = counts.into_iter().filter(|(_, n)| *n > 0).collect();
        names.sort_by_key(|(name, n)| (usize::MAX - n, *name));
        let names = names
            .iter()
            .map(|(name, _)| *name)
            .take(PLAUSIBLE)
            .chain([NEW]);
        let dirs = out
            .entries
            .iter()
            .filter(|(_, e)| e.mode == "040000")
            .map(|(p, _)| p.clone());
        let dirs: Vec<_> = dirs.chain([".".to_string()]).collect();
        for name in names {
            for dir in dirs
                .iter()
                .filter(|d| used.get(&d[..]) != Some(&Kind::Names))
            {
                let path = if dir == "." {
                    name.into()
                } else {
                    format!("{dir}/{name}")
                };
                let taken = base.entries.contains_key(&path) || used.contains_key(&path[..]);
                if !taken && !blocking.contains(&path[..]) {
                    out.entries.insert(path, new());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::tree;
    use crate::receipt::tests::receipt;

    fn both(files: &[(&str, &str, &str)], inputs: &[(&str, Kind)]) -> [Tree; 2] {
        let base = tree(files);
        let r = receipt(&base, inputs);
        [Way::Changed, Way::Hidden].map(|way| {
            let out = mutate(&r, &base, way, &["seen/venv".into(), "opt/venv".into()]);
            assert_eq!(
                check(&r, &out, "e", None, &Misses::default()),
                Verdict::Valid,
                "{way:?} {out:?}"
            );
            for path in out.entries.keys() {
                let dir = path.rfind('/').map(|i| &path[..i]);
                assert!(dir.is_none_or(|d| out.is_dir(d)), "{path} has no folder");
            }
            out
        })
    }

    const FILES: [(&str, &str, &str); 13] = [
        ("a", "040000", "1"),
        ("a/listed", "040000", "1"),
        ("a/listed/f", "100644", "1"),
        ("a/listed/sub", "040000", "1"),
        ("a/listed/sub/deep", "100644", "1"),
        ("a/read", "100644", "1"),
        ("a/stat", "100755", "1"),
        ("a/unused", "100644", "1"),
        ("file", "100644", "1"),
        ("gone", "040000", "1"),
        ("gone/x", "100644", "1"),
        ("seen", "040000", "1"),
        ("seen/x", "100644", "1"),
    ];

    #[test]
    fn changes_all_that_the_receipt_allows() {
        let [changed, hidden] = both(
            &FILES,
            &[
                ("a/listed", Kind::Names),
                ("a/none.py", Kind::Missing),
                ("a/read", Kind::Content),
                ("a/stat", Kind::Exists),
                ("file/none", Kind::Missing),
                ("seen", Kind::Exists),
            ],
        );
        let get = |t: &Tree, p: &str| t.entries.get(p).map(|e| format!("{} {}", e.mode, e.oid));
        let some = |s: &str| Some(s.to_string());
        for t in [&changed, &hidden] {
            assert_eq!(get(t, "a/read"), some("100644 1"));
            assert_eq!(get(t, "a/stat"), some("100755 audit"));
            assert_eq!(get(t, "a/listed/f"), some("100755 audit"));
            assert_eq!(get(t, "file"), some("100755 audit"));
        }
        assert_eq!(get(&changed, "a/unused"), some("100755 audit"));
        assert_eq!(changed.entries.len(), FILES.len());

        for gone in [
            "a/unused",
            "gone",
            "gone/x",
            "seen/x",
            "a/listed/sub/deep",
            "a/none.py",
        ] {
            assert_eq!(get(&hidden, gone), None, "{gone}");
        }
        for new in [
            "obs-audit-new",
            "none.py",
            "seen/none.py",
            "a/listed/sub/obs-audit-new",
        ] {
            assert_eq!(get(&hidden, new), some("100644 audit"), "{new}");
        }
        assert_eq!(get(&hidden, "a/listed/none.py"), None);
    }

    #[test]
    fn a_name_looked_up_below_nothing_is_not_put_there() {
        // `lib/none` was looked up and `lib` is not in the tree: a file `lib` would change ENOENT
        // to ENOTDIR.
        let [_, hidden] = both(
            &FILES,
            &[("lib/none", Kind::Missing), ("a/lib", Kind::Missing)],
        );
        assert!(!hidden.entries.contains_key("lib"));
        assert!(hidden.entries.contains_key("none"));
        // Nor where the sandbox mounts an environment folder.
        let missing = [
            ("a/opt", Kind::Missing),
            ("a/venv", Kind::Missing),
            ("seen", Kind::Exists),
        ];
        let [_, hidden] = both(&FILES, &missing);
        assert!(!hidden.entries.contains_key("opt") && !hidden.entries.contains_key("seen/venv"));
        assert!(hidden.entries.contains_key("venv") && hidden.entries.contains_key("seen/opt"));
    }
}
