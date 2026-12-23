//! Test runs that are waiting or under way, shared by the gate's own thread and its runners.
//! In memory only: a gate that dies has to repeat them.

use crate::receipt::{RECORDER_VERSION, Receipt, VERSION};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Leases remembered for late receipts.
const REMEMBER: usize = 10_000;
/// How often [`Board::next`] looks up from waiting.
const TICK: Duration = Duration::from_millis(100);

/// One target to run on one tree, with all a runner needs to do it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub target: String,
    pub command: Vec<String>,
    pub tree: String,
    pub env_id: String,
    pub timeout_s: u64,
    /// A runner that does not have the tree merges `change` into `main` itself.
    pub main: String,
    pub change: String,
    /// Where `change` is in the queue; `None` if it is on main.
    pub number: Option<u64>,
}

/// What became of a target.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ran {
    /// Exit codes of its failed runs. Two mean that it fails.
    pub failures: Vec<i32>,
    pub passed: bool,
    /// Time of all its runs.
    pub ms: u64,
}

impl Ran {
    pub fn failed(&self) -> bool {
        self.failures.len() > 1
    }

    fn over(&self) -> bool {
        self.passed || self.failed()
    }
}

struct Task {
    job: Arc<Job>,
    /// How long a lease on it lasts.
    lease_for: Duration,
    /// The latest lease, unless its receipt came.
    lease: Option<(u64, Instant)>,
    ran: Ran,
}

struct Lease {
    job: Arc<Job>,
    round: u64,
    task: usize,
    receipt: Option<String>,
}

#[derive(Default)]
struct State {
    round: u64,
    tasks: Vec<Task>,
    /// End the round at the first target that fails.
    stop_early: bool,
    leases: BTreeMap<u64, Lease>,
    last: u64,
}

impl State {
    fn over(&self) -> bool {
        self.tasks.iter().all(|t| t.ran.over())
            || self.stop_early && self.tasks.iter().any(|t| t.ran.failed())
    }

    fn lease(&mut self, now: Instant) -> Option<(u64, Arc<Job>, Duration)> {
        if self.over() {
            return None;
        }
        let free = |t: &Task| !t.ran.over() && t.lease.is_none_or(|(_, end)| end <= now);
        let task = self.tasks.iter().position(free)?;
        self.last += 1;
        let Task { job, lease_for, .. } = &self.tasks[task];
        let (job, lease_for) = (job.clone(), *lease_for);
        self.tasks[task].lease = Some((self.last, now + lease_for));
        let lease = Lease {
            job: job.clone(),
            round: self.round,
            task,
            receipt: None,
        };
        self.leases.insert(self.last, lease);
        if self.leases.len() > REMEMBER {
            self.leases.pop_first();
        }
        Some((self.last, job, lease_for))
    }
}

/// Why a receipt was not accepted.
#[derive(Debug, PartialEq)]
pub enum Refused {
    UnknownLease,
    /// It is not about the leased job, or the lease already has another receipt.
    Mismatch(&'static str),
}

pub enum Next {
    Run(u64, Arc<Job>),
    Over,
}

#[derive(Default)]
pub struct Board {
    state: Mutex<State>,
    changed: Condvar,
}

impl Board {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing in here panics half-way through a change.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Offer these jobs, first ones first, each with the length of its leases.
    pub fn start(&self, jobs: Vec<(Job, Duration)>, stop_early: bool) {
        let mut state = self.state();
        state.round += 1;
        state.stop_early = stop_early;
        let task = |(job, lease_for)| Task {
            job: Arc::new(job),
            lease_for,
            lease: None,
            ran: Ran::default(),
        };
        state.tasks = jobs.into_iter().map(task).collect();
    }

    /// Offer nothing more; returns what became of each job.
    pub fn end(&self) -> Vec<Ran> {
        let mut state = self.state();
        state.round += 1;
        std::mem::take(&mut state.tasks)
            .into_iter()
            .map(|t| t.ran)
            .collect()
    }

    /// A free job of this environment: its lease, and for how long.
    pub fn lease(&self, env_id: &str) -> Result<Option<(u64, Arc<Job>, Duration)>, String> {
        let mut state = self.state();
        match state.tasks.first() {
            Some(t) if t.job.env_id != env_id => Err(t.job.env_id.clone()),
            _ => Ok(state.lease(Instant::now())),
        }
    }

    /// The next job for the gate's own thread. Waits while others run the rest, and calls
    /// `check` meanwhile, whose error ends the wait.
    pub fn next<E>(&self, check: impl Fn() -> Result<(), E>) -> Result<Next, E> {
        let mut state = self.state();
        loop {
            check()?;
            if state.over() {
                return Ok(Next::Over);
            }
            if let Some((lease, job, _)) = state.lease(Instant::now()) {
                return Ok(Next::Run(lease, job));
            }
            let woken = self.changed.wait_timeout(state, TICK);
            state = woken.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Is this a receipt for what was leased? Late and repeated ones are.
    pub fn accepts(&self, lease: u64, id: &str, r: &Receipt) -> Result<(), Refused> {
        let state = self.state();
        let lease = state.leases.get(&lease).ok_or(Refused::UnknownLease)?;
        let job = &lease.job;
        let wrong = if r.version != VERSION || r.recorder_version != RECORDER_VERSION {
            "version"
        } else if r.target != job.target {
            "target"
        } else if r.command != job.command {
            "command"
        } else if r.tree != job.tree {
            "tree"
        } else if r.env_id != job.env_id {
            "environment"
        } else if lease.receipt.as_ref().is_some_and(|other| other != id) {
            "the lease has another receipt"
        } else {
            return Ok(());
        };
        Err(Refused::Mismatch(wrong))
    }

    /// Count the result of a stored receipt that [`Board::accepts`]: once per lease, and only for
    /// a target that is still undecided.
    pub fn finish(&self, lease: u64, id: &str, r: &Receipt) {
        let mut state = self.state();
        let round = state.round;
        let Some(entry) = state.leases.get_mut(&lease) else {
            return;
        };
        if entry.receipt.replace(id.into()).is_some() || entry.round != round {
            return;
        }
        let task = entry.task;
        let task = &mut state.tasks[task];
        if task.lease.is_some_and(|(latest, _)| latest == lease) {
            task.lease = None;
        }
        if !task.ran.over() {
            task.ran.ms += r.duration_ms;
            match r.exit_code {
                0 => task.ran.passed = true,
                code => task.ran.failures.push(code),
            }
        }
        self.changed.notify_all();
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::receipt::Status;

    pub fn job(target: &str) -> Job {
        Job {
            target: target.into(),
            command: vec!["run".into(), target.into()],
            tree: "tree".into(),
            env_id: "e".into(),
            timeout_s: 5,
            main: "m".into(),
            change: "c".into(),
            number: Some(1),
        }
    }

    pub fn receipt(job: &Job, exit_code: i32) -> Receipt {
        Receipt {
            version: VERSION,
            recorder_version: RECORDER_VERSION.into(),
            target: job.target.clone(),
            command: job.command.clone(),
            tree: job.tree.clone(),
            env_id: job.env_id.clone(),
            inputs: vec![],
            status: Status::Complete,
            exit_code,
            duration_ms: 1,
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    fn board(jobs: &[(&str, Duration)], stop_early: bool) -> Board {
        let board = Board::default();
        let jobs = jobs.iter().map(|(t, d)| (job(t), *d)).collect();
        board.start(jobs, stop_early);
        board
    }

    fn lease(board: &Board) -> Option<(u64, String)> {
        let got = board.lease("e").unwrap();
        got.map(|(lease, job, _)| (lease, job.target.clone()))
    }

    fn finish(board: &Board, (lease, target): &(u64, String), code: i32) {
        board.finish(*lease, &format!("{lease}"), &receipt(&job(target), code));
    }

    #[test]
    fn each_job_goes_out_once_and_a_failure_is_run_again() {
        let b = board(&[("a", LONG), ("b", LONG)], true);
        assert_eq!(b.lease("other"), Err("e".into()));
        let (a, second) = (lease(&b).unwrap(), lease(&b).unwrap());
        assert_eq!((&a.1[..], &second.1[..]), ("a", "b"));
        assert_eq!(lease(&b), None);
        finish(&b, &a, 1);
        // The same answer again is no second failure.
        finish(&b, &a, 1);
        let again = lease(&b).unwrap();
        assert_eq!(again.1, "a");
        assert_eq!(lease(&b), None);
        finish(&b, &again, 0);
        finish(&b, &second, 0);
        assert!(matches!(b.next(|| Ok::<_, ()>(())), Ok(Next::Over)));
        let ran = b.end();
        assert_eq!((ran[0].failures.len(), ran[0].passed), (1, true));
        assert!(ran[1].passed && ran[1].failures.is_empty());
    }

    #[test]
    fn two_failures_end_the_round_or_not() {
        for stop_early in [true, false] {
            let b = board(&[("a", LONG), ("b", LONG)], stop_early);
            for _ in 0..2 {
                let a = lease(&b).unwrap();
                assert_eq!(a.1, "a");
                finish(&b, &a, 3);
            }
            assert_eq!(lease(&b).is_none(), stop_early);
            assert_eq!(b.end()[0].failures, [3, 3]);
        }
    }

    #[test]
    fn an_expired_lease_goes_to_another_and_its_late_receipt_still_counts() {
        let b = board(&[("a", Duration::ZERO)], true);
        let (slow, quick) = (lease(&b).unwrap(), lease(&b).unwrap());
        assert_eq!(slow.1, quick.1);
        assert_ne!(slow.0, quick.0);
        // Two runs, two results: this is a second failure, not a repeated one.
        finish(&b, &quick, 1);
        finish(&b, &slow, 1);
        assert_eq!(b.end()[0].failures, [1, 1]);

        // After the round nothing is counted, but the receipt is still about its lease.
        let b = board(&[("a", LONG)], true);
        let old = lease(&b).unwrap();
        b.end();
        b.start(vec![(job("other"), LONG)], true);
        assert_eq!(b.accepts(old.0, "x", &receipt(&job("a"), 1)), Ok(()));
        finish(&b, &old, 1);
        assert_eq!(b.end(), [Ran::default()]);
    }

    #[test]
    fn only_a_receipt_for_the_leased_job_is_accepted() {
        let b = board(&[("a", LONG)], true);
        let (lease, _) = lease(&b).unwrap();
        let good = receipt(&job("a"), 0);
        assert_eq!(b.accepts(lease + 1, "x", &good), Err(Refused::UnknownLease));
        let change = |f: fn(&mut Receipt)| {
            let mut r = good.clone();
            f(&mut r);
            b.accepts(lease, "x", &r)
        };
        assert_eq!(change(|_| ()), Ok(()));
        for (f, what) in [
            ((|r| r.target = "b".into()) as fn(&mut Receipt), "target"),
            (|r| r.command = vec!["true".into()], "command"),
            (|r| r.tree = "other".into(), "tree"),
            (|r| r.env_id = "other".into(), "environment"),
            (|r| r.recorder_version = "0".into(), "version"),
        ] {
            assert_eq!(change(f), Err(Refused::Mismatch(what)));
        }
        b.finish(lease, "x", &good);
        assert_eq!(b.accepts(lease, "x", &good), Ok(()));
        assert!(matches!(
            b.accepts(lease, "y", &good),
            Err(Refused::Mismatch(_))
        ));
    }

    #[test]
    fn waiting_ends_with_a_result_or_an_interruption() {
        let b = board(&[("a", LONG)], true);
        let a = lease(&b).unwrap();
        assert!(b.next(|| Err(())).is_err());
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                finish(&b, &a, 0);
            });
            assert!(matches!(b.next(|| Ok::<_, ()>(())), Ok(Next::Over)));
        });
    }
}
