//! Run one command in a sandbox and turn what the kernel saw into a receipt.

use crate::env::{ETC, Env, SYSTEM};
use crate::git::{Repo, Tree, relative};
use crate::receipt::{Input, Kind, RECORDER_VERSION, Receipt, Status, VERSION, escape, unescape};
use anyhow::{Context as _, Result, bail};
use aya::maps::{Array, MapData, RingBuf};
use aya::programs::{FEntry, FExit};
use aya::{Ebpf, EbpfLoader};
use obsagent_common::record::*;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const WORK: &str = "/var/lib/obs";
/// The host's own may change at every boot. The sandbox gets a fixed one, so that tests can reach
/// their own servers as `localhost`.
const HOSTS: &str = "/etc/hosts";
/// The first lookup starts the record; the second shows that inode numbers match ours.
const RECORDED: &str = r#"[ -e "$0" ]; [ -e . ]; exec "$@""#;
/// Folder in an audited checkout that is gone once the sandbox runs.
const WAITING: &str = ".obs-waiting";
const CGROUPS: &str = "/sys/fs/cgroup";
/// Exit code of a run that was stopped (as `timeout(1)`).
const STOPPED: i32 = 124;

pub struct Request<'a> {
    pub repo: &'a Repo,
    pub tree: &'a Tree,
    pub env: &'a Env,
    pub target: &'a str,
    pub command: &'a [String],
    pub timeout: Duration,
    /// Set from outside to stop the run; the receipt is then void.
    pub cancel: &'a AtomicBool,
}

/// Needs root. The command runs from the top of a clean checkout of `tree`, as the repo's owner
/// (`nobody` if that is root), and its output goes to our own stdout and stderr.
pub fn record(req: &Request) -> Result<Receipt> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("recording needs root");
    }
    // Tests of the detectors behind the sandbox. Both can only add reasons to void a receipt.
    let isolated = std::env::var_os("OBS_TEST_UNISOLATED").is_none();
    let ring_bytes = match std::env::var("OBS_TEST_RING_BYTES") {
        Ok(v) => v.parse().context("OBS_TEST_RING_BYTES")?,
        Err(_) => RECORD_RING_BYTES,
    };

    let work = Workspace::create()?;
    let checkout = if isolated {
        clean_checkout(req, &work)?
    } else {
        req.repo.root.clone()
    };
    let mut log = Log::new(req, &checkout, isolated)?;

    let mut probes = Probes::attach(ring_bytes, fs::metadata(&work.cgroup)?.ino())?;
    let cmd = if isolated {
        sandbox(req, &checkout, &work)?
    } else {
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&checkout);
        cmd
    };
    let user = isolated.then(|| test_user(req.repo));
    // Bounded, so that a command that never stops opening files can still time out.
    let tick = || probes.drain(100_000, |hdr, data| log.add(hdr, data));
    let Run {
        exit,
        stopped,
        duration_ms,
    } = run(cmd, RECORDED, req, &work, user, tick)?;
    probes.drain(usize::MAX, |hdr, data| log.add(hdr, data));

    // The first reason is the one reported, so the worst for the record goes first.
    let mut void = vec![];
    let losses = probes.losses()?;
    if losses.left > 0 {
        void.push("process left its cgroup".into());
    }
    if let Some(reason) = stopped {
        void.push(reason.to_string());
    } else if was_killed(exit) {
        void.push("killed".into());
    }
    if losses.lost > 0 {
        void.push(format!("lost events: {}", losses.lost));
    }
    if losses.bad_path > 0 {
        void.push("bad path".into());
    }
    let inputs = log.finish(&mut void);
    if !isolated {
        void.push("not isolated".into());
    }
    Ok(Receipt {
        version: VERSION,
        recorder_version: RECORDER_VERSION.into(),
        target: req.target.into(),
        command: req.command.to_vec(),
        tree: req.tree.oid.clone(),
        env_id: req.env.id.clone(),
        inputs,
        status: match void.into_iter().next() {
            Some(reason) => Status::Void(reason),
            None => Status::Complete,
        },
        exit_code: match stopped {
            Some(_) => STOPPED,
            None => exit
                .code()
                .unwrap_or_else(|| 128 + exit.signal().unwrap_or(0)),
        },
        duration_ms,
    })
}

/// Run the command again in the same sandbox, unrecorded, and return its exit code. With `changed`,
/// the checkout is altered to match that tree first. A run that was stopped is an error. The
/// command's output goes to our stderr.
pub fn rerun(req: &Request, changed: Option<&Tree>) -> Result<i32> {
    let work = Workspace::create()?;
    let checkout = clean_checkout(req, &work)?;
    let (uid, gid) = test_user(req.repo);
    if let Some(changed) = changed {
        alter(&checkout, req.tree, changed)?;
        chown_all(&checkout, uid, gid)?;
    }
    let mut cmd = sandbox(req, &checkout, &work)?;
    cmd.stdout(std::io::stderr().as_fd().try_clone_to_owned()?);
    // bwrap exits 1 if it cannot start, like many failing tests.
    let waiting = checkout.join(WAITING);
    fs::create_dir(&waiting)?;
    let script = format!(r#"rmdir {WAITING} && exec "$@""#);
    let Run { exit, stopped, .. } = run(cmd, &script, req, &work, Some((uid, gid)), || {})?;
    if waiting.exists() {
        bail!("the sandbox did not start");
    }
    if let Some(reason) = stopped.or(was_killed(exit).then_some("killed")) {
        bail!("the command did not finish: {reason}");
    }
    exit.code().context("no exit code")
}

/// Run a command in the same sandbox, unrecorded, and return what it prints; `None` if it fails,
/// is stopped, or prints something other than UTF-8.
pub fn output(req: &Request) -> Result<Option<String>> {
    let work = Workspace::create()?;
    let checkout = clean_checkout(req, &work)?;
    let mut cmd = sandbox(req, &checkout, &work)?;
    let (mut reader, writer) = std::io::pipe()?;
    cmd.stdout(writer);
    let output = std::thread::spawn(move || std::io::read_to_string(&mut reader));
    let waiting = checkout.join(WAITING);
    fs::create_dir(&waiting)?;
    let script = format!(r#"rmdir {WAITING} && exec "$@""#);
    let user = Some(test_user(req.repo));
    let Run { exit, stopped, .. } = run(cmd, &script, req, &work, user, || {})?;
    if waiting.exists() {
        bail!("the sandbox did not start");
    }
    let text = output
        .join()
        .map_err(|_| anyhow::anyhow!("reading the output failed"))?;
    Ok(text.ok().filter(|_| exit.success() && stopped.is_none()))
}

/// Make a checkout of `base` one of `changed`. Only names and modes of `changed` are used: files
/// whose id differs get arbitrary contents of another size.
fn alter(dir: &Path, base: &Tree, changed: &Tree) -> Result<()> {
    const TEXT: &[u8] = b"<<<((( changed by obs audit )))>>>\n";
    let at = |path: &str| dir.join(std::ffi::OsStr::from_bytes(&unescape(path)));
    for (path, entry) in base.entries.iter().rev() {
        if !changed.entries.contains_key(path) {
            let folder = matches!(&entry.mode[..], "040000" | "160000");
            let gone = if folder {
                fs::remove_dir(at(path))
            } else {
                fs::remove_file(at(path))
            };
            gone.with_context(|| format!("hide {path}"))?;
        }
    }
    for (path, entry) in changed
        .entries
        .iter()
        .filter(|(_, e)| e.mode.starts_with("100"))
    {
        if base.entries.get(path) == Some(entry) {
            continue;
        }
        let at = at(path);
        let same_size = at
            .symlink_metadata()
            .is_ok_and(|m| m.len() == TEXT.len() as u64);
        fs::write(&at, TEXT.repeat(1 + same_size as usize))
            .with_context(|| format!("change {path}"))?;
        let mode = if entry.mode == "100755" { 0o755 } else { 0o644 };
        fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    }
    Ok(())
}

/// Tests run as the repo's owner, or as `nobody` if that is root.
fn test_user(repo: &Repo) -> (u32, u32) {
    let nobody = |id| if id == 0 { 65534 } else { id };
    (nobody(repo.uid), nobody(repo.gid))
}

fn clean_checkout(req: &Request, work: &Workspace) -> Result<PathBuf> {
    for dir in &req.env.dirs {
        if let Some(rel) = relative(&req.repo.root, dir.as_os_str().as_bytes()) {
            if req.tree.observe(&rel, Kind::Exists) != "" {
                bail!("--env {}: holds files of the tree", dir.display());
            }
        }
    }
    let git_dir = work.dir.join("git");
    let checkout = work.dir.join("repo");
    for dir in [&git_dir, &checkout] {
        fs::create_dir(dir)?;
        std::os::unix::fs::chown(dir, Some(req.repo.uid), Some(req.repo.gid))?;
    }
    req.repo
        .checkout(req.tree, &checkout, &git_dir.join("index"))?;
    let (uid, gid) = test_user(req.repo);
    if (uid, gid) != (req.repo.uid, req.repo.gid) {
        chown_all(&checkout, uid, gid)?;
    }
    Ok(checkout)
}

struct Run {
    exit: ExitStatus,
    /// Why `obs` stopped it, if it did.
    stopped: Option<&'static str>,
    duration_ms: u64,
}

/// Run the command in the workspace's cgroup until nothing of it is left. `sandbox` gets the
/// arguments of a shell; `script` ends by starting the command, `$@`. `tick` is called every few milliseconds.
fn run(
    mut sandbox: Command,
    script: &str,
    req: &Request,
    work: &Workspace,
    user: Option<(u32, u32)>,
    mut tick: impl FnMut(),
) -> Result<Run> {
    sandbox.args(["-c", script, START_MARK]);
    sandbox.args(req.command).stdin(Stdio::null());
    let procs = File::options()
        .write(true)
        .open(work.cgroup.join("cgroup.procs"))?;
    unsafe {
        sandbox.pre_exec(move || {
            // Join first, as root; std would change user before calling us.
            let ok = libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1
                && user.is_none_or(|(uid, gid)| {
                    libc::setgroups(0, std::ptr::null()) == 0
                        && libc::setgid(gid) == 0
                        && libc::setuid(uid) == 0
                });
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }

    let start = Instant::now();
    let mut child = sandbox.spawn().context("start the sandbox (bwrap)")?;
    let mut stopped = None;
    let exit = loop {
        tick();
        if let Some(exit) = child.try_wait()? {
            break exit;
        }
        if stopped.is_none() {
            stopped = if req.cancel.load(Ordering::Relaxed) {
                Some("killed")
            } else if start.elapsed() > req.timeout {
                Some("timeout")
            } else {
                None
            };
            if stopped.is_some() {
                work.kill()?;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let duration_ms = start.elapsed().as_millis() as u64;
    work.kill()?;
    work.wait_empty()?;
    Ok(Run {
        exit,
        stopped,
        duration_ms,
    })
}

/// SIGKILL or SIGTERM ended the command (bwrap and shells pass that on as 128 + signal). Other
/// signals are crashes, which are results.
fn was_killed(exit: ExitStatus) -> bool {
    let kills = [libc::SIGKILL, libc::SIGTERM];
    exit.signal().is_some() || exit.code().is_some_and(|c| kills.contains(&(c - 128)))
}

fn chown_all(path: &Path, uid: u32, gid: u32) -> Result<()> {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))?;
    if path.symlink_metadata()?.is_dir() {
        for entry in fs::read_dir(path)? {
            chown_all(&entry?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// One run's directory and cgroup, removed on drop.
struct Workspace {
    dir: PathBuf,
    cgroup: PathBuf,
    /// Locked while the recorder lives, so the next one can tell what a killed one left behind.
    _lock: File,
}

impl Workspace {
    fn create() -> Result<Self> {
        fs::create_dir_all(WORK)?;
        let mut fs_info = unsafe { std::mem::zeroed::<libc::statfs>() };
        let path = std::ffi::CString::new(WORK)?;
        if unsafe { libc::statfs(path.as_ptr(), &mut fs_info) } != 0 {
            return Err(std::io::Error::last_os_error()).context(WORK);
        }
        if fs_info.f_type == libc::OVERLAYFS_SUPER_MAGIC {
            bail!("{WORK} is on overlayfs, which hides inode numbers: mount a volume there");
        }
        for entry in fs::read_dir(WORK)? {
            let dir = entry?.path();
            if dir
                .file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b"."))
            {
                continue; // being created, see below
            }
            let Ok(lock) = File::open(dir.join("lock")) else {
                continue;
            };
            if lock.try_lock().is_ok() {
                drop(Self::at(dir, lock)?);
            }
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let name = format!("obs-{}-{}", std::process::id(), now.as_nanos());
        let dir = Path::new(WORK).join(&name);
        // Locked before it gets its final name: a sweep must never find it unlocked.
        let new = Path::new(WORK).join(format!(".{name}"));
        fs::create_dir(&new)?;
        let lock = File::create(new.join("lock"))?;
        lock.lock()?;
        fs::rename(&new, &dir)?;
        let work = Self::at(dir, lock)?;
        fs::create_dir(&work.cgroup).context("create a cgroup (is cgroup v2 mounted?)")?;
        Ok(work)
    }

    fn at(dir: PathBuf, lock: File) -> Result<Self> {
        let name = dir.file_name().context("no name")?;
        Ok(Self {
            cgroup: Path::new(CGROUPS).join(name),
            dir,
            _lock: lock,
        })
    }

    fn kill(&self) -> Result<()> {
        fs::write(self.cgroup.join("cgroup.kill"), "1").context("cgroup.kill")
    }

    fn wait_empty(&self) -> Result<()> {
        let events = self.cgroup.join("cgroup.events");
        for _ in 0..5000 {
            if fs::read_to_string(&events)?.contains("populated 0") {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        bail!("processes of the recorded command survived SIGKILL")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if self.cgroup.exists() {
            let _ = self.kill();
            let _ = self.wait_empty();
            let _ = fs::remove_dir(&self.cgroup);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Not root, no network, no host sockets or processes, nothing writable but the checkout and
/// empty temporary directories, no environment variables from outside.
fn sandbox(req: &Request, checkout: &Path, work: &Workspace) -> Result<Command> {
    let (uid, gid) = test_user(req.repo);
    let mut cmd = Command::new("bwrap");
    cmd.args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--die-with-parent",
    ]);
    cmd.args(["--new-session", "--hostname", "obs", "--clearenv"]);
    cmd.args(["--uid", &uid.to_string(), "--gid", &gid.to_string()]);
    for (name, value) in [
        ("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
        ("HOME", "/tmp"),
        ("LANG", "C.UTF-8"),
    ] {
        cmd.args(["--setenv", name, value]);
    }
    for dir in SYSTEM {
        match fs::read_link(dir) {
            Ok(target) => cmd.arg("--symlink").arg(target).arg(dir),
            Err(_) => cmd.args(["--ro-bind-try", dir, dir]),
        };
    }
    for path in ETC {
        cmd.args(["--ro-bind-try", path, path]);
    }
    let hosts = work.dir.join("hosts");
    fs::write(&hosts, "127.0.0.1 localhost obs\n::1 localhost\n")?;
    cmd.arg("--ro-bind").arg(&hosts).arg(HOSTS);
    cmd.args([
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/var/tmp",
    ]);
    let (inside, outside): (Vec<_>, Vec<_>) = req
        .env
        .dirs
        .iter()
        .partition(|d| d.starts_with(&req.repo.root));
    for dir in outside {
        cmd.arg("--ro-bind").args([dir, dir]);
    }
    cmd.arg("--bind").args([checkout, &req.repo.root]);
    for dir in inside {
        cmd.arg("--ro-bind").args([dir, dir]);
    }
    let filter = work.dir.join("seccomp");
    File::create(&filter)?.write_all(&seccomp())?;
    let filter = File::open(&filter)?;
    cmd.args(["--seccomp", &filter.as_raw_fd().to_string()]);
    unsafe {
        cmd.pre_exec(
            move || match libc::fcntl(filter.as_raw_fd(), libc::F_SETFD, 0) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            },
        );
    }
    cmd.args(["--remount-ro", "/", "--chdir"])
        .arg(&req.repo.root);
    cmd.args(["--", "/bin/sh"]);
    Ok(cmd)
}

/// ENOSYS for what the probes or the sandbox cannot follow: io_uring (kernel threads outside the
/// cgroup do the opens), openat2 (can move the root of an absolute name), and vsock (reaches the
/// host from any network namespace).
fn seccomp() -> Vec<u8> {
    const LOAD: u16 = 0x20;
    const AND: u16 = 0x54;
    const JEQ: u16 = 0x15;
    const RET: u16 = 0x06;
    const X32: u32 = 0x4000_0000;
    let program: [(u16, u8, u8, u32); 11] = [
        (LOAD, 0, 0, 0), // syscall number
        (AND, 0, 0, !X32),
        (JEQ, 7, 0, libc::SYS_io_uring_setup as u32),
        (JEQ, 6, 0, libc::SYS_io_uring_enter as u32),
        (JEQ, 5, 0, libc::SYS_io_uring_register as u32),
        (JEQ, 4, 0, libc::SYS_openat2 as u32),
        (JEQ, 0, 2, libc::SYS_socket as u32),
        (LOAD, 0, 0, 16), // first argument, low half (little-endian)
        (JEQ, 1, 0, libc::AF_VSOCK as u32),
        (RET, 0, 0, 0x7fff_0000), // allow
        (RET, 0, 0, 0x0005_0000 | libc::ENOSYS as u32),
    ];
    let mut bytes = vec![];
    for (code, yes, no, k) in program {
        bytes.extend(code.to_ne_bytes());
        bytes.extend([yes, no]);
        bytes.extend(k.to_ne_bytes());
    }
    bytes
}

struct Losses {
    lost: u64,
    bad_path: u64,
    left: u64,
}

struct Probes {
    ring: RingBuf<MapData>,
    counts: Array<MapData, u64>,
    bpf: Ebpf,
}

impl Probes {
    fn attach(ring_bytes: u32, cgroup_id: u64) -> Result<Self> {
        let offsets = crate::btf::kernel_offsets()?;
        let mut bpf = EbpfLoader::new()
            .override_global("OFFSETS", &offsets, true)
            .map_max_entries("EVENTS", ring_bytes)
            .load(aya::include_bytes_aligned!(concat!(
                env!("OUT_DIR"),
                "/recorder"
            )))?;
        let btf = aya::Btf::from_sys_fs()?;
        for (program, function) in [
            ("on_open", "security_file_open"),
            ("on_stat", "security_inode_getattr"),
        ] {
            let p: &mut FExit = bpf.program_mut(program).context(program)?.try_into()?;
            p.load(function, &btf)
                .with_context(|| format!("probe {function}"))?;
            p.attach()?;
        }
        for (program, function) in [
            ("on_lookup", "path_init"),
            ("on_names", "iterate_dir"),
            ("on_rename", "security_inode_rename"),
            ("on_symlink", "security_inode_symlink"),
            ("on_move", "cgroup_attach_task"),
        ] {
            let p: &mut FEntry = bpf.program_mut(program).context(program)?.try_into()?;
            p.load(function, &btf)
                .with_context(|| format!("probe {function}"))?;
            p.attach()?;
        }
        let ring = RingBuf::try_from(bpf.take_map("EVENTS").context("EVENTS")?)?;
        let counts = Array::try_from(bpf.take_map("COUNTS_MAP").context("COUNTS_MAP")?)?;
        let mut watch: Array<_, u64> = Array::try_from(bpf.take_map("WATCH").context("WATCH")?)?;
        watch.set(0, cgroup_id, 0)?;
        Ok(Self { ring, counts, bpf })
    }

    fn drain(&mut self, most: usize, mut each: impl FnMut(&RecordHdr, &[u8])) {
        const HDR: usize = size_of::<RecordHdr>();
        for _ in 0..most {
            let Some(item) = self.ring.next() else { break };
            let hdr = unsafe { item.as_ptr().cast::<RecordHdr>().read_unaligned() };
            each(&hdr, &item[HDR..]);
        }
    }

    fn losses(&self) -> Result<Losses> {
        let count = |slot| self.counts.get(&slot, 0);
        let mut lost = count(COUNT_LOST)?;
        // The kernel skips a probe that is already running on this CPU (possible when it can be
        // preempted), and says so only here.
        for (name, program) in self.bpf.programs() {
            let fd = program.fd()?.as_fd().as_raw_fd();
            let info = fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
            let missed = info
                .lines()
                .find_map(|l| l.strip_prefix("recursion_misses:"))
                .with_context(|| format!("no miss counter for {name}"))?;
            lost += missed.trim().parse::<u64>()?;
        }
        Ok(Losses {
            lost,
            bad_path: count(COUNT_BAD_PATH)?,
            left: count(COUNT_LEFT)?,
        })
    }
}

type Inode = (u32, u64);

/// Turns kernel records into inputs. Repo files are recognised by inode, so renaming or linking
/// a file does not hide its use.
struct Log<'a> {
    root: PathBuf,
    root_inode: Inode,
    tree: &'a Tree,
    env: &'a Env,
    isolated: bool,
    /// Files and directories of the tree.
    tracked: HashMap<Inode, String>,
    /// Anything else that was in the checkout before the run.
    leftover: HashMap<Inode, String>,
    paths: Paths,
    /// Last path each thread looked up.
    last: HashMap<u32, Vec<u8>>,
    inputs: BTreeMap<String, Kind>,
    root_seen: bool,
    bad_path: Option<String>,
    unexplained: Option<String>,
}

impl<'a> Log<'a> {
    fn new(req: &Request<'a>, checkout: &Path, isolated: bool) -> Result<Self> {
        let meta = checkout.metadata()?;
        let mut log = Self {
            root: req.repo.root.clone(),
            root_inode: inode(&meta),
            tree: req.tree,
            env: req.env,
            isolated,
            tracked: HashMap::from([(inode(&meta), ".".into())]),
            leftover: HashMap::new(),
            paths: Paths::new(req.env),
            last: HashMap::new(),
            inputs: BTreeMap::new(),
            root_seen: false,
            bad_path: None,
            unexplained: None,
        };
        log.snapshot(checkout, checkout, meta.dev())?;
        for (path, entry) in &req.tree.entries {
            // Every link and attribute file counts as read: links are followed without an event
            // of their own, and .gitattributes shapes the checkout. Both are few and change
            // rarely.
            if entry.mode == "120000" || path.rsplit('/').next() == Some(".gitattributes") {
                log.inputs.insert(path.clone(), Kind::Content);
            }
        }
        Ok(log)
    }

    fn snapshot(&mut self, checkout: &Path, dir: &Path, dev: u64) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            let rel = relative(checkout, path.as_os_str().as_bytes()).context("not in checkout")?;
            if self.tree.entries.contains_key(&rel) {
                if meta.is_symlink() {
                    let at = self.root.join(path.strip_prefix(checkout)?);
                    let target = fs::read_link(&path)?.into_os_string();
                    self.paths
                        .link(at.as_os_str().as_bytes(), target.as_bytes());
                }
                self.tracked.insert(inode(&meta), rel);
            } else if !self.env.dirs.contains(&path) && rel != ".git" {
                self.leftover.insert(inode(&meta), rel);
            } else {
                continue;
            }
            if meta.is_dir() && meta.dev() == dev {
                self.snapshot(checkout, &path, dev)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, hdr: &RecordHdr, data: &[u8]) {
        let at = (hdr.dev, hdr.ino);
        // d_path and the name copies end with a NUL.
        let text = data[..hdr.a_len as usize]
            .strip_suffix(b"\0")
            .unwrap_or(b"");
        match hdr.kind {
            REC_OPEN | REC_STAT => {
                self.root_seen |= at == self.root_inode;
                let file = hdr.mode & libc::S_IFMT == libc::S_IFREG;
                let kind = if file && hdr.kind == REC_OPEN {
                    Kind::Content
                } else {
                    Kind::Exists
                };
                if let Some(path) = self.tracked.get(&at) {
                    let path = path.clone();
                    self.input(path, kind);
                } else if let Some(path) = self.leftover.get(&at) {
                    self.unexplained.get_or_insert(path.clone());
                } else if file {
                    self.other_file(text);
                }
            }
            REC_NAMES => {
                if let Some(path) = self.tracked.get(&at) {
                    let path = path.clone();
                    self.input(path, Kind::Names);
                }
            }
            REC_LOOKUP => self.lookup(hdr.tid, text, &data[hdr.a_len as usize..]),
            REC_SYMLINK => {
                if let Some(link) = self.last.get(&hdr.tid) {
                    self.paths.link(link, text);
                }
            }
            REC_MOVED => {
                // Names below it can no longer be traced back to the tree.
                if let Some(path) = self.tracked.get(&at).filter(|p| self.tree.is_dir(p)) {
                    self.bad_path.get_or_insert(format!("{path} was moved"));
                }
            }
            _ => {
                self.bad_path.get_or_insert("unknown record".into());
            }
        }
    }

    fn input(&mut self, path: String, kind: Kind) {
        let old = self.inputs.entry(path).or_insert(kind);
        *old = kind.max(*old);
    }

    /// A regular file that was not in the checkout: it must come from the environment or from
    /// this run.
    fn other_file(&mut self, path: &[u8]) {
        if path.is_empty() {
            self.bad_path.get_or_insert("path too long".into());
            return;
        }
        if self.paths.in_env(path) {
            return;
        }
        if let Some(rel) = relative(&self.root, path) {
            // The run replaced a file of the tree. Counting it as used costs a rerun at most.
            if self.tree.entries.contains_key(&rel) {
                self.input(rel, Kind::Content);
            }
            return;
        }
        let under = |dir: &str| path.starts_with(dir.as_bytes());
        let kernel = ["/proc/", "/sys/", "/dev/"].into_iter().any(under);
        let scratch = self.isolated && (under("/tmp/") || under("/var/tmp/"));
        if !kernel && !scratch {
            self.unexplained.get_or_insert(escape(path));
        }
    }

    fn lookup(&mut self, tid: u32, name: &[u8], start: &[u8]) {
        if name == START_MARK.as_bytes() {
            return;
        }
        let mut dirs: Vec<&[u8]> = start.split(|b| *b == 0).filter(|c| !c.is_empty()).collect();
        dirs.reverse();
        let Some(found) = self.paths.resolve(&dirs, name) else {
            self.bad_path.get_or_insert(escape(name));
            return;
        };
        for path in &found {
            if self.paths.in_env(path) {
                continue;
            }
            if let Some(rel) = relative(&self.root, path) {
                let known = rel == "." || self.tree.entries.contains_key(&rel);
                self.input(rel, if known { Kind::Exists } else { Kind::Missing });
            }
        }
        if let Some(path) = found.into_iter().next() {
            self.last.insert(tid, path);
        }
    }

    fn finish(mut self, void: &mut Vec<String>) -> Vec<Input> {
        // A new .gitattributes can change the bytes checked out for any file below it.
        let mut read = self.inputs.clone();
        read.retain(|_, kind| *kind == Kind::Content);
        for path in read.keys() {
            for (at, _) in path.match_indices('/').chain([(0, "")]) {
                let dir = if at == 0 { "" } else { &path[..=at] };
                let file = format!("{dir}.gitattributes");
                if !self.tree.entries.contains_key(&file) {
                    self.input(file, Kind::Missing);
                }
            }
        }
        if !self.root_seen {
            void.push("nothing recorded".into());
        }
        if let Some(path) = self.bad_path {
            void.push(format!("bad path: {path}"));
        }
        if let Some(path) = self.unexplained {
            void.push(format!("unexplained file: {path}"));
        }
        let hash = |(path, kind): (String, Kind)| Input {
            hash: self.tree.observe(&path, kind),
            path,
            kind,
        };
        self.inputs.into_iter().map(hash).collect()
    }
}

/// `stat` and the kernel's `s_dev` pack device numbers differently.
fn inode(meta: &fs::Metadata) -> Inode {
    let dev = meta.dev();
    (libc::major(dev) << 20 | libc::minor(dev), meta.ino())
}

/// Follows names the way the kernel does, for lookups that end without an inode.
struct Paths {
    links: HashMap<Vec<u8>, Option<Vec<u8>>>,
    env: Vec<Vec<u8>>,
    skipped: Vec<Vec<u8>>,
}

impl Paths {
    fn new(env: &Env) -> Self {
        let bytes = |p: &Path| p.as_os_str().as_bytes().to_vec();
        let fixed = SYSTEM
            .iter()
            .chain(&ETC)
            .chain(&[HOSTS])
            .map(|p| p.as_bytes().to_vec());
        Self {
            links: HashMap::from([
                (b"/dev/fd".to_vec(), Some(b"/proc/self/fd".to_vec())),
                (HOSTS.into(), None),
            ]),
            env: fixed.chain(env.dirs.iter().map(|d| bytes(d))).collect(),
            skipped: env.skipped.iter().map(|d| bytes(d)).collect(),
        }
    }

    fn link(&mut self, at: &[u8], target: &[u8]) {
        self.links.insert(at.to_vec(), Some(target.to_vec()));
    }

    fn in_env(&self, path: &[u8]) -> bool {
        let under = |dirs: &[Vec<u8>]| {
            dirs.iter().any(|d| {
                path.strip_prefix(&d[..])
                    .is_some_and(|rest| matches!(rest, [] | [b'/', ..]))
            })
        };
        under(&self.env) && !under(&self.skipped)
    }

    /// Target if `path` is a symlink. Environment paths are the same outside the sandbox.
    fn target(&mut self, path: &[u8]) -> Option<Vec<u8>> {
        if let Some(known) = self.links.get(path) {
            return known.clone();
        }
        if !self.in_env(path) {
            return None;
        }
        let target = fs::read_link(std::ffi::OsStr::from_bytes(path)).ok();
        let target = target.map(|t| t.into_os_string().as_bytes().to_vec());
        self.links.insert(path.to_vec(), target.clone());
        target
    }

    /// Absolute paths `name` stands for when looked up in `dir`: the name itself, then what it
    /// links to. `None` if it goes through a /proc link, which only the kernel can follow.
    fn resolve(&mut self, dir: &[&[u8]], name: &[u8]) -> Option<Vec<Vec<u8>>> {
        let split = |p: &[u8]| -> Vec<Vec<u8>> {
            p.split(|b| *b == b'/')
                .filter(|c| !c.is_empty() && *c != b".")
                .map(Into::into)
                .collect()
        };
        let mut at: Vec<Vec<u8>> = dir.iter().map(|c| c.to_vec()).collect();
        if name.first() == Some(&b'/') {
            at.clear();
        }
        let mut rest = VecDeque::from(split(name));
        let mut found = vec![];
        let mut links = 0;
        loop {
            let Some(part) = rest.pop_front() else {
                found.push([&b"/"[..], &at.join(&b"/"[..])].concat());
                return Some(found);
            };
            if part == b".." {
                at.pop();
                continue;
            }
            at.push(part);
            if at[0] == b"proc" && !rest.is_empty() {
                let magic = |c: &Vec<u8>| c == b"cwd" || c == b"root";
                if at.last().is_some_and(magic) || at.len() > 1 && at[at.len() - 2] == b"fd" {
                    return None;
                }
            }
            let path = [&b"/"[..], &at.join(&b"/"[..])].concat();
            let Some(target) = self.target(&path) else {
                continue;
            };
            if rest.is_empty() {
                found.push(path);
            }
            links += 1;
            if links > 40 {
                return Some(found); // ELOOP
            }
            if target.first() == Some(&b'/') {
                at.clear();
            } else {
                at.pop();
            }
            for part in split(&target).into_iter().rev() {
                rest.push_front(part);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Paths {
        let env = Env {
            id: String::new(),
            dirs: vec!["/r/.venv".into()],
            skipped: vec!["/usr/lib/mounted".into()],
        };
        let mut p = Paths::new(&env);
        p.links.insert(b"/bin".to_vec(), Some(b"usr/bin".to_vec()));
        p.link(b"/r/link", b"dir/sub");
        p.link(b"/tmp/abs", b"/r/dir");
        p.link(b"/r/loop", b"loop");
        p
    }

    fn resolve(dir: &str, name: &str) -> Option<Vec<String>> {
        let dir: Vec<&[u8]> = dir
            .split('/')
            .filter(|c| !c.is_empty())
            .map(str::as_bytes)
            .collect();
        let found = paths().resolve(&dir, name.as_bytes())?;
        Some(
            found
                .into_iter()
                .map(|p| String::from_utf8(p).unwrap())
                .collect(),
        )
    }

    #[test]
    fn resolves_like_the_kernel() {
        let one = |s: &str| Some(vec![s.to_string()]);
        assert_eq!(resolve("/r/a", "../b//./c"), one("/r/b/c"));
        assert_eq!(resolve("/r/a", "/x/../.."), one("/"));
        assert_eq!(resolve("/r", "link/../gone"), one("/r/dir/gone"));
        assert_eq!(resolve("/r", "/tmp/abs/gone"), one("/r/dir/gone"));
        assert_eq!(
            resolve("/r", "link"),
            Some(vec!["/r/link".into(), "/r/dir/sub".into()])
        );
        assert!(resolve("/r", "loop/x").is_some());
        assert_eq!(resolve("/r", "/proc/self/cwd/gone"), None);
        assert_eq!(resolve("/r", "/dev/fd/3/gone"), None);
        assert_eq!(resolve("/r", "/proc/self/status"), one("/proc/self/status"));
    }

    #[test]
    fn environment_is_matched_by_whole_components() {
        let p = paths();
        assert!(p.in_env(b"/usr/lib/x") && p.in_env(b"/r/.venv") && p.in_env(b"/etc/passwd"));
        assert!(!p.in_env(b"/usrx") && !p.in_env(b"/r/.venv2/x") && !p.in_env(b"/etc/shadow"));
        assert!(!p.in_env(b"/usr/lib/mounted/x"));
    }

    #[test]
    fn seccomp_jumps_land_on_the_right_return() {
        let bytes = seccomp();
        // Tiny classic-BPF interpreter: enough for the filter above.
        let run = |nr: i64, arg: u32| {
            let (mut pc, mut acc) = (0, 0u32);
            loop {
                let i = &bytes[pc * 8..pc * 8 + 8];
                let k = u32::from_ne_bytes(i[4..].try_into().unwrap());
                pc += 1;
                match u16::from_ne_bytes([i[0], i[1]]) {
                    0x20 => acc = if k == 0 { nr as u32 } else { arg },
                    0x54 => acc &= k,
                    0x15 => pc += if acc == k { i[2] } else { i[3] } as usize,
                    _ => return k & 0xffff_0000 == 0x7fff_0000,
                }
            }
        };
        for nr in [
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_register,
            libc::SYS_openat2,
        ] {
            assert!(!run(nr, 0));
            assert!(!run(nr | 0x4000_0000, 0));
        }
        assert!(!run(libc::SYS_socket, libc::AF_VSOCK as u32));
        assert!(run(libc::SYS_socket, libc::AF_INET as u32));
        assert!(run(libc::SYS_openat, libc::AF_VSOCK as u32));
    }
}
