# Merge receipts

`obs` runs one test command, records every repo file its result depended on, and writes a receipt.
While those files are unchanged in a git tree, the result still holds there and the test need not run.

It is a separate program from `obsagent`, with its own eBPF object and ring buffer. The agent may lose
events under load; a receipt may not, so any loss makes it void.

| Crate | Holds |
|---|---|
| `obs/` | library (receipts, recorder, auditor, gate, runners) and the `obs` binary |
| `obs-ebpf/` | kernel probes |
| `common/src/record.rs` | record layout shared by both |

## Commands

```
obs record --target T [--env DIR]... [--timeout SECONDS] -- CMD...
obs check  [--target T] --tree REF [--env DIR]... [-- CMD...]
obs audit  RECEIPT [--env DIR]... [--timeout SECONDS]
obs submit BRANCH
obs gate   --list SHELL-CMD [--env DIR]... [--timeout SECONDS] [--listen PORT --secret-file FILE]
           [--full [--tree REF]] -- CMD...
obs runner --connect PORT --secret-file FILE [--env DIR]...
```

`record` needs root (`sudo obs record ...`). It tests `HEAD`, not uncommitted changes, and exits with the
command's code: 124 if it was stopped (timeout, signal), 125 if `obs` itself failed. The default timeout is 600 s.

`check` prints one line and exits 0 (`valid`), 1 (`expired (what)`) or 2 (`unknown (reason)`). A failing
result can be valid too: it prints `valid (the command exits N)`. Pass the same `--env` as for `record`,
and the command if you know it; without it only the target name ties the receipt to a command.
Without `--target` it prints one line `T: ...` for every target that has a receipt, and exits with the highest code.

What `expired` names is the first input that differs: a file, `command` or `environment`. If a folder listing
changed, it is the file that came or went, or the folder itself if git no longer has the recorded tree.

`audit` ([below](#audits)) needs root and prints `same` (exit 0) or `different (how)` (1). Anything else, such as a
flaky command, a timeout or another environment, is an error (125), never `same`. `submit`, `gate` and `runner` are
described under [Gate](#gate).

## Receipt

One JSON file in `<git common dir>/obs/receipts/<hash of target>/<hash of receipt>.json`, newest 20 per target.

```
{ version, recorder_version, target, command, tree, env_id,
  inputs: [{path, kind, hash}], status: "complete" | {"void": reason}, exit_code, duration_ms }
```

| `kind` | The command | `hash` |
|---|---|---|
| `content` | opened the file | git mode and blob hash |
| `names` | listed the directory | hash of entry names and types |
| `exists` | looked it up or stat-ed it | git mode |
| `missing` | looked it up; not in the tree | empty, or `notdir` if a file is in the way |

Each path appears once, with the strongest kind. Paths are relative to the repo and on one line: newline is
`\n`, a backslash `\\`, other control or non-UTF-8 bytes `\xNN`. Every symlink and `.gitattributes` in the tree
is always a `content` input. A `.gitattributes` that is not there, in any folder above an opened file, is a `missing`
input: adding one can change the bytes git checks out.

`exists` does not cover the file's size, which `stat` also shows. Including it would expire most Python
receipts on any change to a README or changelog, because pytest stats every file it passes. Audits therefore
also change the contents and size of `exists` files, not only of unrecorded ones.

## Library

```rust
let repo = Repo::open(dir)?;                     // obs::git
let tree = Tree::load(&repo, "HEAD")?;           // any commit or tree
let env = Env::scan(&dirs)?;                     // obs::env, about 0.5 s: scan once, use often
let receipt = record(&Request { .. })?;          // obs::record, needs root
let id = store::save(&repo, &receipt)?;          // obs::store; the same receipt twice is fine
let newest_first = store::load(&repo, target)?;
let misses = store::misses(&repo)?;              // targets that failed an audit
let verdict = check(&receipt, &tree, &env.id, Some(&command), &misses); // obs::receipt, pure
let outcome = audit(&request, &receipt)?;        // obs::audit, needs root
```

- `check` returns `Valid`, `Expired(what)` or `Unknown(reason)`. It says nothing about pass or fail: **a gate
  must also require `exit_code == 0`.**
- `Request::cancel` stops a run from another thread. Recorders can run side by side; the kernel allows 38
  programs per probed function, so at most about that many.

## How a run works

1. Check out the tree into an empty directory under `/var/lib/obs`, and note every inode number.
2. Read struct offsets from the running kernel's BTF, load the probes, make a cgroup.
3. Join the cgroup, drop root, start `bwrap`, run the command from the top of the repo, at the repo's own path.
4. When it ends, kill what is left in the cgroup, read the last records, delete the directory and the cgroup.

The sandbox has no network, no outside processes or sockets, no outside environment variables and no `.git`. Only the
checkout and empty temporary directories are writable. Read-only are the system directories, a short list
from `/etc` (`obs/src/env.rs`), a fixed `/etc/hosts` with only `localhost`, and each `--env` directory. `env_id` covers all of those by path, mode, size
and time (`/etc` by content), plus the kernel release. **Do not pass an `--env` directory that holds secrets**, such as
a cargo home with a credentials file: the command can read it.

| Probe | Records |
|---|---|
| `path_init` | every path lookup, found or not |
| `security_file_open`, `security_inode_getattr` | inode and full path of what was opened or stat-ed |
| `iterate_dir` | directories listed |
| `security_inode_symlink`, `security_inode_rename` | links the run makes; directories it moves |
| `cgroup_attach_task` | a process leaving the cgroup |

Files are matched by inode, so renaming or hard-linking a file does not hide that it was used. Failed lookups have
no inode; for those `obs` follows symlinks itself. Repeated opens and stats of one inode are dropped in
the kernel by exact key, lookups never.

## Audits

`check` promises that a command gives the recorded result on every tree where the inputs are the same. `obs audit`
tests that promise on two trees made to differ from the recorded one as much as the receipt allows, and
refuses to run unless `check` still says `valid` for them:

- **changed**: every file without a `content` input gets other contents and another size; those without any input also
  another executable bit.
- **hidden**: also, files without any input disappear, unless a `names` input lists them. Folders that were looked
  up but not listed get new names, including the names the command looked for most (`conftest.py`,
  `package.json`), except where a `missing` input says there are none.

A different exit code counts as a miss only after three more runs on the recorded tree and three on the audited one
all repeat their result. If any does not, the command is flaky and the audit has no answer.

A miss is stored in `<git common dir>/obs/misses/<hash of target>.json`. `check` then says `unknown` for that target,
and for every target once two have missed. Only deleting the file undoes this; do that after fixing the cause.

## Gate

`obs submit BRANCH` puts a commit in the queue and prints its number. The same commit always gets the same number, so
to try a rejected change again, make a new commit. `obs gate` takes the changes in order, one at a time:

```
sudo obs gate --env "$PWD/.venv" --list 'ls tests/test_*.py' \
     -- .venv/bin/python -m pytest -q -p no:cacheprovider {}
```

Both commands run in the sandbox from the top of the tested tree; `{}` is the target. Run the gate in a clone of
its own. The remote must be called `origin` and the branch `main`.

1. Merge the change into the current `main`, locally. Conflicts are rejected.
2. Skip each target that a receipt answers ([below](#what-is-skipped)) and run the others. A target that fails is run
   once more. If it fails again and `main` has not moved, the change is rejected; if `main` has moved, start again.
3. Push that merge commit with `--force-with-lease=main:<the main it was built on>`. If `main` moved, start again.
   The answer to the push is not trusted: the gate reads `main`, and if it contains the merge, it is merged.

The target that failed last runs first, then the others in the order of the list. The order never decides whether a
target runs.

### What is skipped

A target is skipped only if `check` says `valid` for this tree, command and environment, the recorded exit
code is 0, and no other receipt that is just as valid says that it fails. Everything else runs: no receipt, expired,
void, unknown, a flaky test. The log names the receipt behind each skip.

`obs gate --full` runs every target of `main` (or of `--tree REF`) once, skips nothing, merges nothing, and exits 1 if
a target fails. Run it every night with the same arguments and in the same clone as the gate. If a target
fails that the gate would have skipped, it prints `MISSED FAILURE` and stores a miss. As with an
[audit](#audits), that target then always runs, and after a second one nothing is skipped until someone
deletes the files.

**The gate's clone must belong to a user that no agent can act as.** Whoever can write to its `.git` can
add a receipt, and with it merge anything. The gate refuses a clone that everybody can write to; it cannot
know who else has the owner's rights. (Tests run as that user too, but the sandbox hides `.git` from them.)

### Runners

The gate itself runs one target at a time. Each runner adds one more:

```
sudo sh -c 'umask 077; head -c 32 /dev/urandom > /etc/obs-secret'
sudo obs gate   --listen 7070  --secret-file /etc/obs-secret --env ... --list ... -- ...
sudo obs runner --connect 7070 --secret-file /etc/obs-secret --env ...   # the same --env
```

A runner needs a clone with the gate's remote as `origin`. It may be the gate's own clone. If it does not have the
merged tree, it makes the same merge itself and checks that the tree has the same hash.

| Request | Answer |
|---|---|
| `POST /lease?env=ENV_ID` | 200 `{lease, deadline_s, job}`; 204 nothing to do; 409 the gate has another environment |
| `PUT /receipts/ID?lease=N` | 200 stored; 400 not a receipt with this hash; 404 unknown lease; 409 not what was leased |

- **Leases** are in the gate's memory only. One lasts ten times the target's last run (at most the timeout) plus 20 s.
  After that the job goes to whoever asks next, so a dead runner costs time, not a result.
- **Late and repeated receipts** are stored: they are facts. A result counts once per lease, and only while its
  target is undecided. The same failure sent twice is one failure.
- After a restart the gate knows no old leases. It refuses their receipts and runs those targets again.
- **Trust.** The port is open on 127.0.0.1 only; for another machine, use an ssh tunnel. Each request carries an
  HMAC-SHA256 made with the secret, which is checked before the gate reads a body. The secret file must belong to
  root with mode 600. Answers are signed as well, so a runner takes no job from another process on that port.
- A receipt must have the hash in its path, and the target, command, tree, environment and recorder version of
  the leased job. It can be at most 32 MB. What a runner *with* the secret says about its run is believed.
- The environment includes modification times below `/usr`, so a runner on another machine only gets work if both
  come from the same image.

All state is in the remote's refs, so a gate can be killed at any time, and two can run at once:

| Ref | Meaning |
|---|---|
| `refs/obs/queue/<number>` | a submitted commit; created only if the number is free, never moved or deleted |
| `refs/obs/rejected/<number>` | a commit whose message says why |
| `main` contains the commit | merged |

As root, the gate runs git as the owner of the clone, without that user's global git settings: put credentials
in the clone's own config, or use ssh. An empty target list is a failure, but a change that deletes some tests is
merged without them.

## Telling an agent

`scripts/obs-expired-hook.py` is an example hook for Claude Code (`PostToolUse`, matcher `Edit|Write`; the
settings are at the top of the file). After an edit it makes a tree of the files as they are, uncommitted ones included,
runs `obs check` on it, and adds one sentence to the agent's context: which recorded results the edited file
expired, at most 15 by name. It never blocks and runs no test. It takes about as long as `obs check`, mostly for the
environment scan.

It reads the receipts of the clone it runs in. To use the gate's, let the agent's clone point to them, readable
but not writable for the agent, and pass the gate's `--env`:

```
ln -s /srv/gate/.git/obs .git/obs
```

## Void reasons

| Reason | Meaning |
|---|---|
| `process left its cgroup` | something moved it (a login shell, through systemd) |
| `timeout`, `killed` | stopped by `obs`, a signal to `obs`, or SIGKILL/SIGTERM to the command |
| `lost events` | the ring was full, a kernel read failed, or the kernel skipped a probe (`recursion_misses`) |
| `nothing recorded` | the first two lookups, made by `obs` itself, did not show up as expected |
| `bad path` | a name `obs` cannot follow: through `/proc/*/cwd`, too long, or below a moved directory |
| `unexplained file` | opened, but not from the tree, the environment or this run |

Isolation keeps login shells and leftover caches from reaching these checks. To test the checks themselves,
`OBS_TEST_UNISOLATED=1` runs the command as root in the real checkout, and `OBS_TEST_RING_BYTES=4096`
shrinks the ring. Both can only make a receipt void: an unisolated run never gives a complete one.

## Checking it

`sudo python3 scripts/correctness-recorder.py path/to/obs` compares receipts with `strace` on 31 commands and
provokes every void reason. It also plants a miss of each input kind and checks that `audit` finds it. It needs `strace`,
`bwrap` and BTF. CI runs the unit tests, which include the gate with a stand-in for the sandbox.

Measured on 2026-12-23 in WSL2 (kernel 6.18, 16 threads, idle except for a k3s service that uses about 15% of one
core, so treat small differences as noise):

- **strace, same run.** 32 real test files (8 each from Flask, Click, Jinja and OpenTelemetry Python), 10,651 inputs:
  no input was seen by only one of the two. `.venv` paths are left out; they belong to `env_id`.
- **fspy** (commit 9d9fb0f1, separate runs). The same repo paths on 8 Flask test files (201 to 251 each). In the
  small cases fspy reports the name as typed, so it does not name the original behind a symlink, rename or hard link;
  `obs` does.

| Median time inside the command | plain | `obs` | fspy |
|---|---|---|---|
| Flask `test_basic.py` (n=10) | 1.56 s | 1.63 s | 1.59 s |
| 100,000 open + read + close (n=5) | 0.36 s | 0.61 s | 0.73 s |
| 100,000 `stat` (n=5) | 0.19 s | 0.42 s | 0.53 s |
| 100,000 failed lookups (n=5) | 0.09 s | 0.27 s | 0.44 s |

The Flask difference is within the spread of the runs (1.49 to 2.19 s). The calls themselves cost 1.8 to 2.5 µs more each.
On top, each `obs record` has a fixed cost (measured before the environment scan was made about 40% faster): `obs record -- true` takes 1.7 s in the Flask repo, of which about 0.5 s is
the environment scan that library users do once. fspy adds under 0.15 s, but it does not isolate the run or
check out a clean tree.

### Go or no-go: 3,262 audits, 0 misses

`sudo python3 scripts/correctness-audit.py path/to/obs RESULTS_DIR` (about 95 minutes, 12 at a time, resumable).
Measured on 2026-12-23. One audit is one test file at one commit: recorded once, then run on both the changed and the
hidden tree. Both the exit code and the numbers of passed, failed and skipped tests had to be the same.

| Repo | Audits | Test files | Commits | Different input sets | Misses | Control noticed |
|---|---|---|---|---|---|---|
| Flask | 462 | 22 | 21 | 332 | 0 | 41 of 41 |
| Click | 650 | 44 | 416 | 607 | 0 | 66 of 66 |
| Jinja | 600 | 23 | 299 | 517 | 0 | 64 of 64 |
| OpenTelemetry Python | 650 | 174 | 268 | 621 | 0 | 63 of 63 |
| Fastify (Node.js) | 750 | 190 | 237 | 728 | 0 | 74 of 74 |
| bytes (Rust) | 150 | 12 | 88 | 150 | 0 | 13 of 13 |
| Total | 3,262 | 465 | 1,329 | 2,955 | 0 | 321 of 321 |

- No pair of file and commit is counted twice, but neighbouring commits are similar: 2,955 audits had an input
  set (paths and hashes) of their own.
- Positive control: on every tenth pair, one opened file is removed from the receipt, as if the recorder had missed
  it. The audit has to notice.
- Not counted: 1,947 pairs that fail before any audit (nearly all because the installed packages do not fit an old commit)
  and 8 void receipts (6 timeouts, 2 bad paths). No audit was flaky or without an answer.
- With no misses in 3,262 audits, the true rate is below about 0.1% (95% confidence), if these repos are typical.

The corpora are clones in `/var/tmp/obs-rts` with a uv virtualenv each, and in `/var/tmp/obs-audit`: Fastify after
`npm install --ignore-scripts`, a Node.js release checked against its published SHA-256, and bytes with `cargo fetch`.

### Killing the gate

`sudo python3 scripts/correctness-gate.py path/to/obs` runs 51 cases; all pass. Seventeen of them are run once without
runners and once with. It kills the gate with SIGKILL at each of ten steps, when it leases a job and when a receipt
arrives, at 20 random moments and during a push. It also tries:

- `main` moving during a test and just before the push, several gates at once, the same commit submitted many times,
  and pushes whose answer is lost or late;
- changes that fail, hang, conflict or are flaky;
- runners that are killed, stopped or hang past their deadline, and receipts that are late, repeated, forged or
  about something else.

The proof relies on neither the gate's word nor its receipts. A test gets a copy of only the files it names and prints
their hash. A hook in the bare repo notes in the same log when `main` moves. Every commit the gate put on `main` must have
an earlier pass of each test on exactly the bytes it has there. The script also checks that it notices an untested merge.
Three gates broken on purpose were each caught: one that skips a target whose files changed, one that counts the same
failure twice, and one that accepts unsigned requests.

### What reuse saves

`sudo python3 scripts/correctness-replay.py path/to/obs RESULTS_DIR` (about 4 hours, resumable). It puts the 40 newest
commits of a repo through the real gate, one by one, with 11 runners. All kinds of commits count, also documentation and CI.
The commits were chosen before any result was seen. The test command itself writes a line for each run, and those lines are
counted. The first change starts with the receipts of one full run. Test files that fail on the base
commit, mostly because they need Docker or a package that is not installed, are left out. Measured on 2026-12-23:

| | OpenTelemetry Python (many packages) | Click (one package) |
|---|---|---|
| Test files | 180 | 32 to 42 |
| Runs if everything is rerun | 7,200 | 1,439 |
| Runs with reuse | 1,994: **72.3% fewer** | 1,057: **26.5% fewer** |
| the same, only commits that change a `.py` file | 64.0% fewer (28 commits) | 20.8% fewer (32 commits) |
| the same, first full run counted on both sides | 70.5% fewer | 26.2% fewer |
| Planted faults for which a full run fails | 10 of 12 | 10 of 12 |
| ... rejected by the gate | 9, see below | 10 |
| Failures in full runs of the 52 merged and faulty trees | 125 | 42, see below |
| **... that the gate had skipped** | **4**, see below | **0** |

In a small package nearly every test imports nearly every module, so most changes to the code expire everything.
Flask was meant to be the small repo, but all its test files fail on the base commit with the installed pytest. Click
replaced it before any saving was known.

Click's `tests/test_utils/test_echo_via_pager.py` fails from the change that adds it. The gate rejected that change, and
the script then left the file out of the gate's list. It also fails in each of the 40 full runs of merged trees. Those 40
failures are not in the table, because the gate never had to decide about them. No other test failed there, so for
Click only the planted faults could have shown a missed failure.

**The 4 skipped failures** are all of one file, `docs/getting_started/tests/test_otlpcollector.py`: changes 1, 23 and 32,
and one planted fault that breaks nothing else. The file starts Python and fails if that has not printed a line
after 2 seconds. Run again on those four trees and on the four trees whose receipts let the gate skip it, it failed in
0 of 48 runs alone and in 73 of 160 runs with 20 at once, on all eight trees. So its result depends on the load of the
machine, not on the tree, and no input was missed. It still means that a full run can fail where the gate did not,
and in daily use this file would have been stored as a miss and would always run.

Control: the receipts lose the file of one planted fault, as if the recorder had missed it. The gate then merges
the fault, and the full run reports the missed failures in both repos.

### Order

`sudo python3 scripts/correctness-order.py OBS_BEFORE OBS_AFTER RESULTS_DIR` puts 20 other planted faults through two
builds, one that runs targets in the listed order and one that runs recent failures first. Each change that is rejected
is submitted once more, still broken, like a fix that did not help. There are no runners. Both builds gave the same
verdict every time. Test files run until the one that fails, itself included:

| | Changes | Mean, listed order | Mean, failures first | Median, before and after | Fewer / same / more |
|---|---|---|---|---|---|
| OpenTelemetry, first try | 13 | 19.5 | 18.4 | 16, 4 | 6 / 2 / 5 |
| OpenTelemetry, second try | 13 | 19.4 | 1.0 | 16, 1 | 11 / 2 / 0 |
| Click, first try | 17 | 8.9 | 6.9 | 2, 2 | 5 / 7 / 5 |
| Click, second try | 17 | 8.8 | 1.0 | 2, 1 | 11 / 6 / 0 |

So the order helps when a change comes back still broken. For a new change it helps about as often as it hurts.

## Limits

- x86_64 and cgroup v2. Run on one kernel only (WSL2 6.18). `path_init` is a static kernel function: where the
  compiler inlined it, loading fails and nothing is recorded.
- `/var/lib/obs` must be on a filesystem with stable inode numbers. overlayfs is refused; on btrfs every
  receipt is void (`nothing recorded`).
- Submodules and Git LFS files are not fetched: the test sees an empty path or the pointer file.
- Time, randomness, CPU count, the load of the machine, `/proc` and directory sizes are not inputs. A test that needs to be
  fast can pass once, be skipped, and fail in a full run. Two such tests are enough to turn all reuse off.
- `openat2`, `io_uring` and vsock sockets return `ENOSYS`.
- `env_id` does not notice a changed file whose size and time stayed the same.
- The checkout also depends on the repo's own git config and `.git/info/attributes`, which receipts do not cover.
- An audit compares exit codes. A test that silently checks less on another tree is only seen by the script above,
  which also compares test counts.
- A test that is killed twice, for example because memory ran out, gets its change rejected.
- A full run finds a missed failure only after it was merged. It is a check on the receipts, not a second gate.
- Any local user can keep the gate's port busy. Runners then get no work, and the gate does it alone.
