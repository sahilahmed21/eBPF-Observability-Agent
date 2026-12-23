//! Merge queue. All its state is in the remote repo's refs; a gate that dies loses only work.
//!
//! - `refs/obs/queue/<number>`: a submitted commit. Never moved or deleted, so a number is used once.
//! - `refs/obs/rejected/<number>`: why it was rejected, as a commit message.
//! - merged: `main` contains the commit.
//!
//! A target is not run if a receipt says that it passes. Any doubt about that means: run it.

use crate::env::Env;
use crate::git::{Repo, Tree};
use crate::lease::{Board, Job, Next, Ran};
use crate::receipt::{Misses, Receipt, Verdict, check};
use crate::record::{Request, output, record};
use crate::store;
use anyhow::{Context as _, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

pub(crate) const REMOTE: &str = "origin";
pub(crate) const MAIN: &str = "refs/heads/main";
pub(crate) const QUEUE: &str = "refs/obs/queue/";
const REJECTED: &str = "refs/obs/rejected/";
/// Tries to push a tested merge while main stays where it was.
const PUSHES: u32 = 5;
/// A lease lasts for ten times the last run of its target, and this for the rest: getting the tree,
/// scanning the environment, starting the sandbox. Too short only costs a second run.
const LEASE_EXTRA: Duration = Duration::from_secs(20);

/// What the gate needs to know about a project's tests.
pub trait Tests {
    /// Targets of this tree; empty if they could not be listed, which counts as a failure.
    fn list(&mut self, tree: &Tree) -> Result<Vec<String>>;
    fn command(&self, target: &str) -> Vec<String>;
    fn env_id(&self) -> &str;
    fn timeout(&self) -> Duration;
    /// An error once the gate should stop.
    fn not_cancelled(&self) -> Result<()>;
    /// Run one target. An interrupted run is an error, not a failure.
    fn run(&self, tree: &Tree, target: &str) -> Result<Receipt>;
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Merged,
    Rejected(String),
}

/// Put a branch in the queue and return its number. The same commit always gets the same number.
pub fn submit(repo: &Repo, branch: &str) -> Result<u64> {
    let commit = repo.git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{branch}^{{commit}}"),
    ])?;
    let commit = text(commit)?;
    let mut last = None;
    for _ in 0..50 {
        let queue = numbered(&refs(repo)?, QUEUE);
        if let Some((number, _)) = queue.iter().find(|(_, c)| **c == commit) {
            return Ok(*number);
        }
        let number = queue.keys().last().unwrap_or(&0) + 1;
        let name = format!("{QUEUE}{number}");
        // Only if the number is still free. Whatever this returns, the next look at the queue tells.
        match push(
            repo,
            &format!("--force-with-lease={name}:"),
            &format!("{commit}:{name}"),
        ) {
            Ok(()) => return Ok(number),
            Err(e) => last = Some(e),
        }
    }
    Err(last.context("no try")?).context("could not get a number")
}

pub struct Gate<'a, T> {
    repo: &'a Repo,
    tests: T,
    board: Arc<Board>,
    /// Numbers that need no more work. A new process finds them again.
    done: BTreeSet<u64>,
}

impl<'a, T: Tests> Gate<'a, T> {
    /// Runners take their work from `board`; without any, the gate does it all.
    pub fn new(repo: &'a Repo, tests: T, board: Arc<Board>) -> Self {
        Self {
            repo,
            tests,
            board,
            done: BTreeSet::new(),
        }
    }

    /// Take the lowest open number to its end. `None` if the queue is empty. After an error the
    /// change is still in the queue.
    pub fn advance(&mut self) -> Result<Option<(u64, Outcome)>> {
        let refs = refs(self.repo)?;
        let main = refs.get(MAIN).context("the remote has no branch main")?;
        let mut open = numbered(&refs, QUEUE);
        open.retain(|number, _| !self.done.contains(number));
        if open.is_empty() {
            return Ok(None);
        }
        self.fetch(MAIN)?;
        let rejected = numbered(&refs, REJECTED);
        for (number, commit) in open {
            // Finished before this process started. A commit that is not here yet is not on main.
            if rejected.contains_key(&number) || self.contains(main, &commit).unwrap_or(false) {
                self.done.insert(number);
                continue;
            }
            step("queued");
            let outcome = self
                .process(number, &commit)
                .with_context(|| format!("#{number}"))?;
            self.done.insert(number);
            return Ok(Some((number, outcome)));
        }
        Ok(None)
    }

    fn process(&mut self, number: u64, commit: &str) -> Result<Outcome> {
        loop {
            let main = self.main()?;
            self.fetch(&format!("{QUEUE}{number}"))?;
            if text(self.repo.git(&["cat-file", "-t", commit])?)? != "commit" {
                return self.reject(number, &main, "not a commit");
            }
            if self.contains(&main, commit)? {
                return Ok(Outcome::Merged);
            }
            step("fetched");
            let candidate = match self.merge(number, &main, commit)? {
                Ok(candidate) => candidate,
                Err(why) => return self.reject(number, &main, &why),
            };
            step("built");
            println!("#{number} testing {candidate} on main {main}");
            let failure = self.test(number, &main, commit, &Tree::load(self.repo, &candidate)?)?;
            step("tested");
            if let Some(why) = failure {
                if self.main()? == main {
                    return self.reject(number, &main, &why);
                }
                println!("#{number} failed, but main moved: testing again");
                continue;
            }
            println!("#{number} ready");
            if self.push_main(&main, &candidate)? {
                return Ok(Outcome::Merged);
            }
            println!("#{number} main moved: testing again");
        }
    }

    /// Where the remote's main is now; its commits are fetched.
    fn main(&self) -> Result<String> {
        let main = refs(self.repo)?
            .remove(MAIN)
            .context("the remote has no branch main")?;
        self.fetch(MAIN)?;
        Ok(main)
    }

    fn fetch(&self, name: &str) -> Result<()> {
        remote(
            self.repo,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                REMOTE,
                name,
            ],
        )
        .map(drop)
    }

    /// Main becomes `candidate` only if it still is `main`. False if main moved elsewhere. The
    /// push's own answer may be lost, so main itself is what counts.
    fn push_main(&self, main: &str, candidate: &str) -> Result<bool> {
        for wait in 0..PUSHES {
            std::thread::sleep(Duration::from_secs(wait.into()));
            step("ready");
            let answer = push(
                self.repo,
                &format!("--force-with-lease={MAIN}:{main}"),
                &format!("{candidate}:{MAIN}"),
            );
            step("pushed");
            let now = self.main()?;
            if self.contains(&now, candidate)? {
                return Ok(true);
            }
            if now != main {
                return Ok(false);
            }
            if let Err(e) = answer {
                eprintln!("obs: merge not accepted: {e:#}");
            }
        }
        bail!("could not push to main")
    }

    fn contains(&self, main: &str, commit: &str) -> Result<bool> {
        yes_no(
            self.repo
                .git_command(&["merge-base", "--is-ancestor", commit, main]),
        )
    }

    /// Merge commit of `commit` into `main`, or why there is none.
    fn merge(&self, number: u64, main: &str, commit: &str) -> Result<Result<String, String>> {
        if !yes_no(self.repo.git_command(&["merge-base", main, commit]))? {
            return Ok(Err("no common history with main".into()));
        }
        let tree = match merge_tree(self.repo, main, commit)? {
            Ok(tree) => tree,
            Err(why) => return Ok(Err(why)),
        };
        let subject = text(self.repo.git(&["log", "-1", "--format=%s", commit])?)?;
        Ok(Ok(self.commit(
            &tree,
            &[main, commit],
            &format!("Merge #{number}: {subject}"),
        )?))
    }

    fn commit(&self, tree: &str, parents: &[&str], message: &str) -> Result<String> {
        let mut args = vec!["commit-tree", tree, "-m", message];
        args.extend(parents.iter().flat_map(|p| ["-p", p]));
        let mut cmd = self.repo.git_command(&args);
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "obs")
                .env(format!("GIT_{who}_EMAIL"), "obs@localhost");
        }
        text(crate::git::run(cmd)?)
    }

    fn reject(&self, number: u64, main: &str, why: &str) -> Result<Outcome> {
        step("rejecting");
        let commit = self.commit(
            &format!("{main}^{{tree}}"),
            &[],
            &format!("#{number} rejected: {why}"),
        )?;
        let name = format!("{REJECTED}{number}");
        let answer = push(
            self.repo,
            &format!("--force-with-lease={name}:"),
            &format!("{commit}:{name}"),
        );
        step("rejected");
        // Another gate may have been first, or the answer was lost.
        if !numbered(&refs(self.repo)?, REJECTED).contains_key(&number) {
            answer?;
            bail!("the remote did not keep the rejection");
        }
        Ok(Outcome::Rejected(why.into()))
    }

    /// Run the targets of `tree` that no receipt answers. Returns what failed twice, if anything.
    fn test(
        &mut self,
        number: u64,
        main: &str,
        change: &str,
        tree: &Tree,
    ) -> Result<Option<String>> {
        let targets = self.plan(tree)?;
        if targets.is_empty() {
            return Ok(Some("the test targets could not be listed".into()));
        }
        step("listed");
        let (skip, run): (Vec<_>, Vec<_>) = targets.into_iter().partition(|t| t.passes.is_some());
        for Target { name, passes, .. } in &skip {
            let id = passes.as_ref().map(store::id).transpose()?;
            println!("#{number} skip {name}: receipt {}", id.unwrap_or_default());
        }
        let ran = self.run(&run, tree, (main, change, Some(number)), true)?;
        for (Target { name, .. }, ran) in run.iter().zip(&ran) {
            match ran.failures[..] {
                [a, b, ..] => return Ok(Some(format!("{name} exits {a} and {b}"))),
                [a] => println!("#{number} flaky: {name} exits {a}, then 0"),
                [] => {}
            }
        }
        println!(
            "#{number} passed: ran {} targets in {} ms, skipped {} that took {} ms",
            run.len(),
            ran.iter().map(|r| r.ms).sum::<u64>(),
            skip.len(),
            skip.iter().filter_map(|t| t.last_ms).sum::<u64>()
        );
        Ok(None)
    }

    /// Run every target of `rev`, or of the remote's main, whatever the receipts say. A failure that
    /// the gate would have skipped is stored as a miss. Returns the number of targets that fail.
    pub fn full(&mut self, rev: Option<&str>) -> Result<usize> {
        let main = self.main()?;
        let rev = format!("{}^{{commit}}", rev.unwrap_or(&main));
        let commit = text(
            self.repo
                .git(&["rev-parse", "--verify", "--end-of-options", &rev])?,
        )?;
        let tree = Tree::load(self.repo, &commit)?;
        println!("full run of {commit}");
        let targets = self.plan(&tree)?;
        if targets.is_empty() {
            bail!("the test targets could not be listed");
        }
        let ran = self.run(&targets, &tree, (&commit, &commit, None), false)?;
        let mut failed = 0;
        for (target, ran) in targets.iter().zip(&ran).filter(|(_, r)| r.failed()) {
            failed += 1;
            println!("full run: {} exits {:?}", target.name, ran.failures);
            if let Some(receipt) = &target.passes {
                let id = store::id(receipt)?;
                println!(
                    "MISSED FAILURE: {} would be skipped: receipt {id}",
                    target.name
                );
                let what = format!("exits {:?}, the receipt says 0", ran.failures);
                store::save_miss(self.repo, receipt, &id, &what)?;
            }
        }
        println!(
            "full run: {failed} of {} targets fail, {} would be skipped",
            targets.len(),
            targets.iter().filter(|t| t.passes.is_some()).count()
        );
        Ok(failed)
    }

    /// All targets of a tree, and what the receipts say about each. The last to fail comes first; the
    /// order decides how soon a failure is found, never whether a target runs.
    fn plan(&mut self, tree: &Tree) -> Result<Vec<Target>> {
        let mut names = self.tests.list(tree)?;
        if names.is_empty() {
            names = self.tests.list(tree)?;
        }
        let misses = store::misses(self.repo)?;
        let target = |name: String| {
            let command = self.tests.command(&name);
            let receipts = store::load_dated(self.repo, &name)?;
            let failed = receipts.iter().find(|(_, r)| r.exit_code != 0);
            let last_failure = failed.map(|(time, _)| *time);
            let receipts: Vec<_> = receipts.into_iter().map(|r| r.1).collect();
            Ok(Target {
                last_ms: receipts.first().map(|r| r.duration_ms),
                last_failure,
                passes: passes(receipts, tree, self.tests.env_id(), &command, &misses),
                name,
                command,
            })
        };
        let mut targets = names.into_iter().map(target).collect::<Result<Vec<_>>>()?;
        targets.sort_by_key(|t| std::cmp::Reverse(t.last_failure));
        Ok(targets)
    }

    /// Run these targets here and on the runners, each once more if it fails.
    fn run(
        &self,
        targets: &[Target],
        tree: &Tree,
        (main, change, number): (&str, &str, Option<u64>),
        stop_early: bool,
    ) -> Result<Vec<Ran>> {
        let timeout = self.tests.timeout();
        let job = |t: &Target| {
            let job = Job {
                target: t.name.clone(),
                command: t.command.clone(),
                tree: tree.oid.clone(),
                env_id: self.tests.env_id().into(),
                timeout_s: timeout.as_secs(),
                main: main.into(),
                change: change.into(),
                number,
            };
            let usual = t
                .last_ms
                .map_or(timeout, |ms| Duration::from_millis(ms) * 10);
            (job, usual.min(timeout) + LEASE_EXTRA)
        };
        self.board
            .start(targets.iter().map(job).collect(), stop_early);
        let done = self.work(tree);
        // Also after an error: nobody should start on what is left.
        let ran = self.board.end();
        done.map(|()| ran)
    }

    fn work(&self, tree: &Tree) -> Result<()> {
        while let Next::Run(lease, job) = self.board.next(|| self.tests.not_cancelled())? {
            let receipt = self.tests.run(tree, &job.target)?;
            let id = store::save(self.repo, &receipt)?;
            step("ran");
            self.board.finish(lease, &id, &receipt);
        }
        Ok(())
    }
}

struct Target {
    name: String,
    command: Vec<String>,
    /// Lets the gate skip it.
    passes: Option<Receipt>,
    /// Duration of its last run.
    last_ms: Option<u64>,
    last_failure: Option<SystemTime>,
}

/// The receipt that makes a run unnecessary. None if another one, just as valid, says that the
/// target fails: then it is flaky, or depends on something that is not recorded.
fn passes(
    receipts: Vec<Receipt>,
    tree: &Tree,
    env_id: &str,
    command: &[String],
    misses: &Misses,
) -> Option<Receipt> {
    let valid = |r: &Receipt| check(r, tree, env_id, Some(command), misses) == Verdict::Valid;
    let mut valid: Vec<_> = receipts.into_iter().filter(valid).collect();
    (valid.iter().all(|r| r.exit_code == 0) && !valid.is_empty()).then(|| valid.swap_remove(0))
}

/// Runs targets in the recorder's sandbox. Needs root.
pub struct Sandbox<'a> {
    pub repo: &'a Repo,
    pub env_dirs: Vec<PathBuf>,
    /// Shell command that prints one target per line.
    pub list: String,
    /// `{}` stands for the target.
    pub command: Vec<String>,
    pub timeout: Duration,
    pub cancel: &'a AtomicBool,
    env: Option<Env>,
}

impl<'a> Sandbox<'a> {
    pub fn new(
        repo: &'a Repo,
        env_dirs: Vec<PathBuf>,
        list: String,
        command: Vec<String>,
        timeout: Duration,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            repo,
            env_dirs,
            list,
            command,
            timeout,
            cancel,
            env: None,
        }
    }

    fn request<'b>(
        &'b self,
        tree: &'b Tree,
        target: &'b str,
        command: &'b [String],
    ) -> Result<Request<'b>> {
        let env = self.env.as_ref().context("list comes first")?;
        Ok(Request {
            repo: self.repo,
            tree,
            env,
            target,
            command,
            timeout: self.timeout,
            cancel: self.cancel,
        })
    }
}

impl Tests for Sandbox<'_> {
    fn list(&mut self, tree: &Tree) -> Result<Vec<String>> {
        // Once per tested tree: a gate runs for days, and packages get updated.
        self.env = Some(Env::scan(&self.env_dirs)?);
        let command = ["sh", "-c", &self.list].map(String::from);
        let text = output(&self.request(tree, "", &command)?)?;
        self.not_cancelled()?;
        let text = text.unwrap_or_default();
        Ok(text
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    fn command(&self, target: &str) -> Vec<String> {
        self.command
            .iter()
            .map(|arg| arg.replace("{}", target))
            .collect()
    }

    fn env_id(&self) -> &str {
        self.env.as_ref().map_or("", |e| &e.id)
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn not_cancelled(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("interrupted");
        }
        Ok(())
    }

    fn run(&self, tree: &Tree, target: &str) -> Result<Receipt> {
        let receipt = record(&self.request(tree, target, &self.command(target))?)?;
        self.not_cancelled()?;
        Ok(receipt)
    }
}

/// Crash tests stop the process here, as abruptly as a power cut.
pub(crate) fn step(name: &str) {
    if std::env::var_os("OBS_TEST_GATE_KILL").is_some_and(|v| v == name) {
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

/// Tree of the merge of two commits, or why there is none. Writes the tree to the repo.
pub(crate) fn merge_tree(repo: &Repo, main: &str, commit: &str) -> Result<Result<String, String>> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "-z",
        main,
        commit,
    ];
    let out = repo.git_command(&args).output()?;
    let mut parts = out.stdout.split(|b| *b == 0).map(String::from_utf8_lossy);
    let tree = parts.next().unwrap_or_default().into_owned();
    match out.status.code() {
        Some(0) => Ok(Ok(tree)),
        Some(1) => {
            let paths: Vec<_> = parts.take_while(|p| !p.is_empty()).collect();
            Ok(Err(format!("conflicts with main: {}", paths.join(", "))))
        }
        _ => bail!(
            "git merge-tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn text(out: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(out)?.trim_end().into())
}

fn yes_no(mut cmd: Command) -> Result<bool> {
    let out = cmd.output()?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

pub(crate) fn remote(repo: &Repo, args: &[&str]) -> Result<Vec<u8>> {
    crate::git::run(repo.remote_command(args))
}

fn push(repo: &Repo, lease: &str, refspec: &str) -> Result<()> {
    remote(repo, &["push", "--quiet", lease, REMOTE, refspec]).map(drop)
}

fn refs(repo: &Repo) -> Result<BTreeMap<String, String>> {
    let list = text(remote(repo, &["ls-remote", REMOTE, MAIN, "refs/obs/*"])?)?;
    let pair = |line: &str| {
        line.split_once('\t')
            .map(|(commit, name)| (name.into(), commit.into()))
    };
    Ok(list.lines().filter_map(pair).collect())
}

fn numbered(refs: &BTreeMap<String, String>, prefix: &str) -> BTreeMap<u64, String> {
    let number = |(name, commit): (&String, &String)| {
        let number = name.strip_prefix(prefix)?;
        let parsed: u64 = number.parse().ok()?;
        (parsed.to_string() == number).then(|| (parsed, commit.clone()))
    };
    refs.iter().filter_map(number).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::tests::receipt;
    use crate::receipt::{Input, Kind};
    use std::cell::{Cell, RefCell};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// `bad` in a tree fails its only target, which lists the top folder, or with `narrow` only looks
    /// for `bad`; `during` runs in the middle of a test.
    struct Fake<'a> {
        ran: RefCell<Vec<String>>,
        during: RefCell<Option<Box<dyn FnOnce() + 'a>>>,
        flaky: Cell<bool>,
        narrow: Cell<bool>,
        targets: Vec<&'static str>,
    }

    impl Default for Fake<'_> {
        fn default() -> Self {
            Self {
                ran: Default::default(),
                during: Default::default(),
                flaky: Default::default(),
                narrow: Default::default(),
                targets: vec!["t"],
            }
        }
    }

    impl Tests for &Fake<'_> {
        fn list(&mut self, tree: &Tree) -> Result<Vec<String>> {
            Ok(if tree.entries.contains_key("unlisted") {
                vec![]
            } else {
                self.targets.iter().map(|t| t.to_string()).collect()
            })
        }
        fn command(&self, target: &str) -> Vec<String> {
            vec![target.into()]
        }
        fn env_id(&self) -> &str {
            "e"
        }
        fn timeout(&self) -> Duration {
            Duration::from_secs(5)
        }
        fn not_cancelled(&self) -> Result<()> {
            Ok(())
        }
        fn run(&self, tree: &Tree, target: &str) -> Result<Receipt> {
            self.ran.borrow_mut().push(tree.oid.clone());
            if let Some(during) = self.during.take() {
                during();
            }
            let (path, kind) = match self.narrow.get() {
                true => ("bad", Kind::Missing),
                false => (".", Kind::Names),
            };
            let job = Job {
                command: self.command(target),
                tree: tree.oid.clone(),
                ..crate::lease::tests::job(target)
            };
            let bad = self.flaky.take() || tree.entries.contains_key("bad");
            Ok(Receipt {
                inputs: vec![Input {
                    path: path.into(),
                    kind,
                    hash: tree.observe(path, kind),
                }],
                ..receipt(&job, bad as i32)
            })
        }
    }

    fn gate_of<'a, 'b>(w: &'a World, fake: &'a Fake<'b>) -> Gate<'a, &'a Fake<'b>> {
        Gate::new(&w.repo, fake, Arc::default())
    }

    struct World {
        top: PathBuf,
        repo: Repo,
    }

    impl World {
        fn new(name: &str) -> Self {
            let top = std::env::temp_dir().join(format!("obs-gate-{name}-{}", std::process::id()));
            std::fs::create_dir_all(top.join("work")).unwrap();
            let at = |dir: &str, args: &[&str]| git(&top.join(dir), args);
            at("", &["init", "-q", "--bare", "-b", "main", "origin.git"]);
            at("work", &["init", "-q", "-b", "main"]);
            at("work", &["remote", "add", "origin", "../origin.git"]);
            let repo = Repo::open(&top.join("work")).unwrap();
            let world = Self { top, repo };
            world.commit("base");
            world.git(&["push", "-q", "origin", "main"]);
            world
        }

        fn git(&self, args: &[&str]) -> String {
            git(&self.top.join("work"), args)
        }

        /// Add a file named `name` to the current branch.
        fn commit(&self, name: &str) {
            std::fs::write(self.top.join("work").join(name), name).unwrap();
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", name]);
        }

        fn submit(&self, name: &str) -> u64 {
            self.git(&["checkout", "-q", "-B", name, "origin/main"]);
            self.commit(name);
            submit(&self.repo, name).unwrap()
        }

        fn main(&self) -> String {
            git(&self.top.join("origin.git"), &["rev-parse", "main"])
        }

        fn hook(&self, name: &str, body: &str) {
            let path = self.top.join("origin.git/hooks").join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.top);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        text(out.stdout).unwrap()
    }

    #[test]
    fn merges_and_rejects_in_order() {
        let w = World::new("order");
        assert_eq!(
            [
                w.submit("one"),
                w.submit("bad"),
                w.submit("unlisted"),
                w.submit("two")
            ],
            [1, 2, 3, 4]
        );
        assert_eq!(submit(&w.repo, "bad").unwrap(), 2);
        let fake = Fake::default();
        let mut gate = gate_of(&w, &fake);
        let mut next = || gate.advance().unwrap();
        assert_eq!(next(), Some((1, Outcome::Merged)));
        let tree = git(&w.top.join("origin.git"), &["rev-parse", "main^{tree}"]);
        assert_eq!(*fake.ran.borrow(), [tree]);
        assert_eq!(
            next(),
            Some((2, Outcome::Rejected("t exits 1 and 1".into())))
        );
        assert!(matches!(next(), Some((3, Outcome::Rejected(_)))));
        assert_eq!(next(), Some((4, Outcome::Merged)));
        assert_eq!(next(), None);
        // A new process knows the same, and the same commit keeps its number.
        assert_eq!(gate_of(&w, &fake).advance().unwrap(), None);
        assert_eq!(fake.ran.borrow().len(), 4);
        assert_eq!(submit(&w.repo, "one").unwrap(), 1);
    }

    #[test]
    fn retests_when_main_moved_and_forgives_one_failure() {
        let w = World::new("moved");
        w.submit("one");
        w.git(&["checkout", "-q", "-B", "person", "origin/main"]);
        w.commit("person");
        let fake = Fake::default();
        fake.flaky.set(true);
        *fake.during.borrow_mut() = Some(Box::new(|| {
            drop(w.git(&["push", "-q", "origin", "person:main"]))
        }));
        assert_eq!(
            gate_of(&w, &fake).advance().unwrap(),
            Some((1, Outcome::Merged))
        );
        let ran = fake.ran.borrow();
        assert_eq!(ran.len(), 3);
        assert_ne!(ran[1], ran[2]);
        assert_eq!(
            ran[2],
            git(&w.top.join("origin.git"), &["rev-parse", "main^{tree}"])
        );
    }

    #[test]
    fn a_lost_push_answer_is_looked_up() {
        let w = World::new("lost");
        w.submit("one");
        w.hook("post-receive", "kill -9 $PPID");
        assert_eq!(
            gate_of(&w, &Fake::default()).advance().unwrap(),
            Some((1, Outcome::Merged))
        );
        w.submit("two");
        let before = w.main();
        w.hook("post-receive", "");
        w.hook(
            "pre-receive",
            &format!(
                "mkdir {}/once 2>/dev/null && kill -9 $PPID; exit 0",
                w.top.display()
            ),
        );
        assert_eq!(
            gate_of(&w, &Fake::default()).advance().unwrap(),
            Some((2, Outcome::Merged))
        );
        assert_eq!(
            git(&w.top.join("origin.git"), &["rev-parse", "main^"]),
            before
        );
    }

    #[test]
    fn conflicts_and_strange_commits_are_rejected() {
        let w = World::new("strange");
        w.git(&["checkout", "-q", "-B", "conflict", "origin/main"]);
        std::fs::write(w.top.join("work/base"), "x").unwrap();
        w.git(&["commit", "-qam", "x"]);
        submit(&w.repo, "conflict").unwrap();
        w.git(&["checkout", "-q", "main"]);
        std::fs::write(w.top.join("work/base"), "y").unwrap();
        w.git(&["commit", "-qam", "y"]);
        w.git(&["push", "-q", "origin", "main"]);
        w.git(&[
            "push",
            "-q",
            "origin",
            "HEAD:refs/obs/queue/x7",
            "HEAD^{tree}:refs/obs/queue/9",
        ]);
        let before = w.main();
        let fake = Fake::default();
        let mut gate = gate_of(&w, &fake);
        assert_eq!(
            gate.advance().unwrap(),
            Some((1, Outcome::Rejected("conflicts with main: base".into())))
        );
        assert_eq!(
            gate.advance().unwrap(),
            Some((9, Outcome::Rejected("not a commit".into())))
        );
        assert_eq!(gate.advance().unwrap(), None);
        assert_eq!(w.main(), before);
    }

    #[test]
    fn a_receipt_saves_a_run_until_there_is_doubt() {
        let w = World::new("reuse");
        let fake = Fake::default();
        fake.narrow.set(true);
        let mut gate = gate_of(&w, &fake);
        let runs = |n: usize| assert_eq!(fake.ran.borrow().len(), n);
        for (name, ran) in [("one", 1), ("two", 1)] {
            w.submit(name);
            assert_eq!(gate.advance().unwrap().unwrap().1, Outcome::Merged);
            runs(ran);
        }
        w.submit("bad");
        let outcome = gate.advance().unwrap().unwrap().1;
        assert_eq!(outcome, Outcome::Rejected("t exits 1 and 1".into()));
        runs(3);

        // Failed on the same inputs that pass: from now on it runs, though it passes again.
        assert_eq!(gate.full(None).unwrap(), 0);
        fake.flaky.set(true);
        assert_eq!(gate.full(None).unwrap(), 0);
        runs(6);
        w.submit("three");
        assert_eq!(gate.advance().unwrap().unwrap().1, Outcome::Merged);
        runs(7);
        assert!(store::misses(&w.repo).unwrap().0.is_empty());
    }

    #[test]
    fn a_full_run_finds_what_a_receipt_hid() {
        let w = World::new("full");
        let fake = Fake::default();
        fake.narrow.set(true);
        w.submit("one");
        let mut gate = gate_of(&w, &fake);
        gate.advance().unwrap();
        // As if the recorder had missed the lookup of `bad`.
        let mut lie = store::load(&w.repo, "t").unwrap().remove(0);
        lie.inputs.clear();
        store::save(&w.repo, &lie).unwrap();
        w.submit("bad");
        assert_eq!(gate.advance().unwrap().unwrap().1, Outcome::Merged);
        assert_eq!(gate.full(Some("origin/main~1")).unwrap(), 0);
        assert!(store::misses(&w.repo).unwrap().0.is_empty());
        assert_eq!(gate.full(None).unwrap(), 1);
        assert_eq!(store::misses(&w.repo).unwrap().0.len(), 1);
        let ran = fake.ran.borrow().len();
        w.submit("two");
        assert!(matches!(
            gate.advance().unwrap().unwrap().1,
            Outcome::Rejected(_)
        ));
        assert_eq!(fake.ran.borrow().len(), ran + 2);
    }

    #[test]
    fn what_failed_last_comes_first_and_everything_still_runs() {
        let w = World::new("sorted");
        let fake = Fake {
            targets: vec!["a", "b", "c", "d"],
            ..Fake::default()
        };
        let mut gate = gate_of(&w, &fake);
        let tree = Tree::load(&w.repo, "main").unwrap();
        let mut order = || -> String {
            gate.plan(&tree)
                .unwrap()
                .iter()
                .map(|t| &t.name[..])
                .collect()
        };
        assert_eq!(order(), "abcd");
        for (target, exit_code) in [("c", 1), ("b", 2), ("a", 0), ("c", 0)] {
            let r = receipt(&crate::lease::tests::job(target), exit_code);
            store::save(&w.repo, &r).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(order(), "bcad");
    }
}
