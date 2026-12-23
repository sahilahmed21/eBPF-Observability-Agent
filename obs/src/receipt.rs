//! Receipts, and the pure comparison of a receipt with a git tree.

use crate::git::Tree;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const VERSION: u32 = 1;
pub const RECORDER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How the command used a path. Ordered: a later kind says everything an earlier one does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Looked up and not in the tree.
    Missing,
    /// Looked up or stat-ed.
    Exists,
    /// Directory listed.
    Names,
    /// File opened.
    Content,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// Repo-relative, escaped ([`escape`]); the root is `.`.
    pub path: String,
    pub kind: Kind,
    /// [`Tree::observe`] on the recorded tree.
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Complete,
    /// The record may be incomplete, for this reason. Never reusable.
    Void(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u32,
    pub recorder_version: String,
    pub target: String,
    pub command: Vec<String>,
    pub tree: String,
    pub env_id: String,
    pub inputs: Vec<Input>,
    pub status: Status,
    pub exit_code: i32,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Running the command on the tree would give the recorded result, pass or fail.
    Valid,
    /// What differs: a path, `command` or `environment`.
    Expired(String),
    Unknown(String),
}

/// Targets that failed an audit, as [`target_id`]s. Read them with `store::misses`.
#[derive(Clone, Debug, Default)]
pub struct Misses(pub BTreeSet<String>);

pub fn target_id(target: &str) -> String {
    crate::sha256(target.as_bytes())[..16].into()
}

/// `command`: what the target runs today, if the caller knows it.
pub fn check(
    receipt: &Receipt,
    tree: &Tree,
    env_id: &str,
    command: Option<&[String]>,
    misses: &Misses,
) -> Verdict {
    if misses.0.contains(&target_id(&receipt.target)) {
        return Verdict::Unknown("failed an audit".into());
    }
    if misses.0.len() > 1 {
        return Verdict::Unknown(format!(
            "reuse is off: {} targets failed an audit",
            misses.0.len()
        ));
    }
    if receipt.version != VERSION || receipt.recorder_version != RECORDER_VERSION {
        return Verdict::Unknown("unrecognised version".into());
    }
    if let Status::Void(reason) = &receipt.status {
        return Verdict::Unknown(reason.clone());
    }
    if command.is_some_and(|c| c != receipt.command) {
        return Verdict::Expired("command".into());
    }
    if env_id != receipt.env_id {
        return Verdict::Expired("environment".into());
    }
    match receipt
        .inputs
        .iter()
        .find(|i| tree.observe(&i.path, i.kind) != i.hash)
    {
        Some(input) => Verdict::Expired(input.path.clone()),
        None => Verdict::Valid,
    }
}

/// One-line UTF-8 form of a path: backslash, control bytes and invalid UTF-8 become `\\`, `\n`
/// or `\xNN`. Distinct paths stay distinct, and `/` is untouched.
pub fn escape(path: &[u8]) -> String {
    let mut out = String::new();
    for chunk in path.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out += "\\\\",
                '\n' => out += "\\n",
                c if c.is_ascii_control() => out += &format!("\\x{:02x}", c as u32),
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            out += &format!("\\x{b:02x}");
        }
    }
    out
}

/// Undo [`escape`].
pub fn unescape(path: &str) -> Vec<u8> {
    let mut out = vec![];
    let mut rest = path.as_bytes();
    while let [c, tail @ ..] = rest {
        let (byte, used) = match (c, tail) {
            (b'\\', [b'n', ..]) => (b'\n', 1),
            (b'\\', [b'x', hi, lo, ..]) => {
                let digit = |b: &u8| (*b as char).to_digit(16).unwrap_or(0) as u8;
                (digit(hi) << 4 | digit(lo), 3)
            }
            (b'\\', [b, ..]) => (*b, 1),
            (c, _) => (*c, 0),
        };
        out.push(byte);
        rest = &tail[used..];
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::git::tests::tree;

    pub fn receipt(tree: &Tree, inputs: &[(&str, Kind)]) -> Receipt {
        Receipt {
            version: VERSION,
            recorder_version: RECORDER_VERSION.into(),
            target: "t".into(),
            command: vec!["true".into()],
            tree: tree.oid.clone(),
            env_id: "e".into(),
            inputs: inputs
                .iter()
                .map(|(path, kind)| Input {
                    path: (*path).into(),
                    kind: *kind,
                    hash: tree.observe(path, *kind),
                })
                .collect(),
            status: Status::Complete,
            exit_code: 0,
            duration_ms: 1,
        }
    }

    const NONE: Misses = Misses(BTreeSet::new());
    const BASE: [(&str, &str, &str); 4] = [
        ("d", "040000", "1"),
        ("d/used", "100644", "2"),
        ("d/unused", "100644", "3"),
        ("top", "100644", "4"),
    ];

    #[test]
    fn only_used_inputs_expire_a_receipt() {
        let base = tree(&BASE);
        let r = receipt(
            &base,
            &[
                ("d/used", Kind::Content),
                ("d/none", Kind::Missing),
                ("d", Kind::Exists),
            ],
        );
        let verdict = |files: &[(&str, &str, &str)]| check(&r, &tree(files), "e", None, &NONE);
        assert_eq!(verdict(&BASE), Verdict::Valid);

        let mut files = BASE.to_vec();
        files[2].2 = "changed";
        files.push(("d/new", "100644", "5"));
        assert_eq!(verdict(&files), Verdict::Valid);

        files.push(("d/none", "100644", "5"));
        assert_eq!(verdict(&files), Verdict::Expired("d/none".into()));

        let mut files = BASE.to_vec();
        files[1].1 = "100755";
        assert_eq!(verdict(&files), Verdict::Expired("d/used".into()));
        // The directory became a symlink: the file is no longer in the tree at that path.
        let files = [("d", "120000", "9"), ("top", "100644", "4")];
        assert_eq!(verdict(&files), Verdict::Expired("d/used".into()));
    }

    #[test]
    fn listing_expires_when_a_name_appears() {
        let base = tree(&BASE);
        let r = receipt(&base, &[("d", Kind::Names)]);
        let mut files = BASE.to_vec();
        files[1].2 = "changed";
        assert_eq!(check(&r, &tree(&files), "e", None, &NONE), Verdict::Valid);
        files.push(("d/new", "100644", "5"));
        assert_eq!(
            check(&r, &tree(&files), "e", None, &NONE),
            Verdict::Expired("d".into())
        );
    }

    #[test]
    fn command_env_status_and_version() {
        let base = tree(&BASE);
        let r = receipt(&base, &[]);
        let cmd = |s: &str| Some(vec![s.to_string()]);
        let run =
            |r: &Receipt, env, c: Option<Vec<String>>| check(r, &base, env, c.as_deref(), &NONE);
        assert_eq!(run(&r, "e", cmd("true")), Verdict::Valid);
        assert_eq!(
            run(&r, "e", cmd("false")),
            Verdict::Expired("command".into())
        );
        assert_eq!(run(&r, "f", None), Verdict::Expired("environment".into()));
        let void = Receipt {
            status: Status::Void("lost events".into()),
            ..r.clone()
        };
        assert_eq!(
            run(&void, "e", None),
            Verdict::Unknown("lost events".into())
        );
        let newer = Receipt {
            version: VERSION + 1,
            ..r
        };
        assert!(matches!(run(&newer, "e", None), Verdict::Unknown(_)));
    }

    #[test]
    fn a_miss_stops_its_target_and_two_stop_all() {
        let base = tree(&BASE);
        let r = receipt(&base, &[]);
        let verdict = |failed: &[&str]| {
            let misses = Misses(failed.iter().map(|t| target_id(t)).collect());
            check(&r, &base, "e", None, &misses)
        };
        assert_eq!(verdict(&["other"]), Verdict::Valid);
        assert_eq!(verdict(&["t"]), Verdict::Unknown("failed an audit".into()));
        assert!(matches!(verdict(&["other", "third"]), Verdict::Unknown(_)));
    }

    #[test]
    fn escaping_is_one_line_and_distinct() {
        assert_eq!(escape(b"a\nb"), "a\\nb");
        assert_eq!(escape(b"a\\nb"), "a\\\\nb");
        assert_eq!(escape("é\t".as_bytes()), "é\\x09");
        assert_eq!(escape(b"\xff/x"), "\\xff/x");
        for path in [
            &b"a\nb\\n\\"[..],
            b"\\x41\x01\xff/\xc3\xa9",
            "é\t".as_bytes(),
        ] {
            assert_eq!(unescape(&escape(path)), path);
        }
    }

    #[test]
    fn json_round_trip() {
        let base = tree(&BASE);
        let mut r = receipt(&base, &[("d/used", Kind::Content)]);
        r.status = Status::Void("timeout".into());
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""status":{"void":"timeout"}"#), "{json}");
        assert_eq!(serde_json::from_str::<Receipt>(&json).unwrap(), r);
    }
}
