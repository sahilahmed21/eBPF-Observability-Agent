#!/usr/bin/env python3
"""Gate for `obs record`: compare receipts with strace, then try to make the record lie.

Run as root:  python3 scripts/correctness-recorder.py [path/to/obs] [case ...]
Every case gets its own throwaway git repo. Needs strace, bwrap, git and python3."""
import codecs, concurrent.futures as cf, glob, hashlib, json, os, re, shutil, signal, subprocess as sp, sys, tempfile, time

OBS = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.expanduser("~/.cargo/obs")
ONLY = sys.argv[2:]
USER = int(os.environ.get("OBS_TEST_UID", 1000))
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": "/tmp", "LANG": "C.UTF-8"}
DEEP = "/".join(["d" * 60] * 50)  # 3,050 characters
FILES = {
    "a.txt": "1", "b.txt": "2", "old.txt": "3", "unused.txt": "4", "data.json": '{"a": 1}',
    "pkg/__init__.py": "", "pkg/price.py": 'import json; D = json.load(open("data.json"))',
    "pkg/helper.py": "X = 1", "dirs/x": "5", "dirs/y": "6", "dirs/sub/z": "7",
    "run.sh": "#!/bin/sh\ncat b.txt\n", "new\nline.txt": "8", "é space\t.txt": "9",
    DEEP + "/" + "n" * 200: "10",
}
LINKS = {"link.txt": "a.txt", "dirlink": "dirs/sub", "chain": "dirlink"}

# name: (shell command, inputs where the path strace shows is not the file from the tree: a
# renamed or linked file still depends on the original, a replaced one no longer on its contents)
CASES = {
    "relative": ("cat a.txt pkg/../b.txt", []),
    "absolute": ('cat "$PWD/a.txt" "$PWD/none"', []),
    "nested shells": ("sh -c 'sh -c \"cat a.txt\"; cat b.txt'", []),
    "double fork": ("( ( sleep 0.2; cat a.txt ) & ); sleep 0.6", []),
    "setsid": ("setsid sh -c 'cat a.txt' & wait", []),
    "symlink": ("cat link.txt", []),
    "symlinked folder": ("cat chain/z dirlink/none chain/../y", []),
    "long path": (f"cat {DEEP}/{'n' * 200}", []),
    "deep folder": (f"cd {DEEP}; cat ../{'d' * 60}/{'n' * 200} none ../../none", []),
    "newline in name": ("cat 'new\nline.txt' 'no\nsuch'", []),
    "odd names": ("cat 'é space\t.txt'; cat \"$(printf '\\377bad')\" 'back\\slash'", []),
    "data file": ("python3 -B -c 'import pkg.price'", []),
    "missing module": ("python3 -B -c 'import pkg\ntry: import pkg.plugin\nexcept ImportError: pass'", []),
    "folder listing": ("ls dirs", []),
    "recursive listing": ("find dirs pkg -name '*.py'", []),
    "stat only": ("stat a.txt none; test -e b.txt", []),
    "access only": ("python3 -B -c 'import os; os.access(\"a.txt\", 4); os.access(\"none\", 0)'", []),
    "failed open": ("cat none dirs/none a.txt/none", []),
    "rename": ("mv a.txt moved; cat moved", [("a.txt", "content")]),
    "hard link": ("ln a.txt hard; cat hard", [("a.txt", "content")]),
    "replace by rename": ("python3 -B -c 'import os; os.replace(\"b.txt\", \"old.txt\")'; cat old.txt", [("b.txt", "content"), ("old.txt", "exists")]),
    "delete": ("rm b.txt; rm -f none; mkdir -p dirs made; rmdir made", []),
    "write then read": ("echo x > out; cat out; echo y >> a.txt", []),
    "change folder": ("cd dirs/sub; cat ../x ../../a.txt ../none", []),
    "folder descriptor": ("python3 -B -c 'import os; d = os.open(\"dirs\", os.O_RDONLY); os.open(\"x\", 0, dir_fd=d)\n"
                          "try: os.open(\"../none\", 0, dir_fd=d)\nexcept OSError: pass'", []),
    "O_PATH": ("python3 -B -c 'import os; os.fstat(os.open(\"a.txt\", os.O_PATH))'", []),
    "script": ("./run.sh; ./none.sh", []),
    "threads": ("python3 -B -c 'import threading as t\nT = [t.Thread(target=lambda f=f: open(f).read()) for f in "
                "(\"a.txt\", \"b.txt\", \"dirs/x\")]\n[x.start() for x in T]; [x.join() for x in T]'", []),
    "subprocess": ("python3 -B -c 'import subprocess; subprocess.run([\"cat\", \"x\", \"none\"], cwd=\"dirs\")'", []),
    "own link into repo": ("T=$(mktemp -d); ln -s \"$PWD/dirs\" $T/l; cat $T/l/x $T/l/none; ln -s dirs own; cat own/none2", []),
    "login shell in sandbox": ("bash -lc 'cat a.txt'", []),
}


def git(repo, *args):
    return sp.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args], cwd=repo, user=USER,
                  group=USER, extra_groups=[], env=ENV, check=True, capture_output=True).stdout


def make_repo(files=FILES, links=LINKS):
    top = tempfile.mkdtemp(prefix="obs-test.", dir="/var/tmp")
    repo = top + "/repo"
    os.mkdir(repo)
    for name, text in files.items():
        os.makedirs(os.path.dirname(f"{repo}/{name}"), exist_ok=True)
        with open(f"{repo}/{name}", "w") as f:
            f.write(text)
    for name, target in links.items():
        os.symlink(target, f"{repo}/{name}")
    if "run.sh" in files:
        os.chmod(repo + "/run.sh", 0o755)
    sp.run(["chown", "-R", f"{USER}:{USER}", top], check=True)
    os.chmod(top, 0o755)
    git(repo, "init", "-q", "-b", "main")
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", "x")
    return repo


def record(repo, *cmd, env={}, flags=(), target="t", **kw):
    r = sp.run([OBS, "record", "--target", target, *flags, "--", *cmd], cwd=repo, env={**os.environ, **env},
               capture_output=True, **kw)
    r.stderr = r.stderr.decode(errors="replace")
    found = re.search(r"obs: receipt (\w+)", r.stderr)
    if not found:
        raise AssertionError(f"no receipt: exit {r.returncode}: {r.stderr[-600:]}")
    receipt = json.load(open(glob.glob(f"{repo}/.git/obs/receipts/*/{found[1]}.json")[0]))
    return r, receipt


def inputs(receipt):
    return {(i["path"], i["kind"]) for i in receipt["inputs"]}


def escape(path):
    text = path.decode("utf8", "surrogateescape")
    return "".join("\\\\" if c == "\\" else "\\n" if c == "\n" else f"\\x{ord(c) & 0xff:02x}"
                   if ord(c) < 32 or ord(c) == 127 or 0xdc80 <= ord(c) <= 0xdcff else c for c in text)


# --- what strace says -------------------------------------------------------------------------

PATH_ARG = re.compile(rb'(?:(AT_FDCWD|\d+)(?:<((?:[^>\\]|\\.)*)>)?, )?"((?:[^"\\]|\\.)*)"')
unquote = lambda b: codecs.escape_decode(b)[0]


# Runs its arguments under strace and leaves only the traces on stdout.
STRACE = ("mkdir /tmp/trace; strace -ff -y -s 9999 -o /tmp/trace/out "
          "-e trace=%file,%process,getdents64,fchdir,fstat,statx \"$@\" >/dev/null 2>&1; tar -cC /tmp/trace .")


def record_both(repo, *cmd, **kw):
    """One run, seen by obs and by strace inside its sandbox: (receipt, strace's inputs)."""
    result, receipt = record(repo, "sh", "-c", STRACE, "sh", *cmd, **kw)
    top = tempfile.mkdtemp(prefix="obs-test.", dir="/var/tmp")
    sp.run(["tar", "-xC", top], input=result.stdout, check=True)
    return receipt, truth(repo, top)


def truth(repo, top):
    """(path, kind) of everything the traced command touched."""
    modes = {}
    for line in git(repo, "ls-tree", "-r", "-t", "-z", "HEAD").split(b"\0")[:-1]:
        meta, path = line.split(b"\t", 1)
        modes[path] = meta[:6]
    root = repo.encode()
    links = {root + b"/" + p: os.readlink(root + b"/" + p) for p, m in modes.items() if m == b"120000"}

    def resolve(base, name):
        todo = [c for c in name.split(b"/") if c not in (b"", b".")][::-1]
        at = [] if name.startswith(b"/") else [c for c in base.split(b"/") if c]
        while todo:
            c = todo.pop()
            if c == b"..":
                at = at[:-1]
                continue
            at.append(c)
            link = links.get(b"/" + b"/".join(at))
            if link:
                at = [] if link.startswith(b"/") else at[:-1]
                todo += [c for c in link.split(b"/") if c not in (b"", b".")][::-1]
        return b"/" + b"/".join(at)

    seen = {}
    rank = ["missing", "exists", "names", "content"]

    def note(path, kind):
        path = path.removesuffix(b" (deleted)")
        if not (path + b"/").startswith(root + b"/"):
            return
        rel = path[len(root) + 1:] or b"."
        mode = b"040000" if rel == b"." else modes.get(rel)
        if mode is None:
            kind = "missing"
        elif kind == "content" and mode == b"040000":
            kind = "exists"
        old = seen.get(rel, kind)
        seen[rel] = max(old, kind, key=rank.index)

    def walk(pid, cwd):
        for line in open(f"{top}/out.{pid}", "rb"):
            call, _, rest = line.partition(b"(")
            args, _, result = rest.rpartition(b" = ")
            ok = not result.startswith((b"-1", b"?"))
            if call in (b"clone", b"clone3", b"fork", b"vfork") and ok:
                walk(int(result.split()[0]), cwd)
            elif call == b"getdents64":
                note(unquote(re.search(rb"<(.*?)>", args)[1]), "names")
            elif call == b"fchdir" and ok:
                cwd = unquote(re.search(rb"<(.*?)>", args)[1])
            elif call == b"fstat" and ok:
                note(unquote(re.search(rb"<(.*)>", args)[1]), "exists")
            elif call != b"getcwd":
                found = PATH_ARG.findall(args)
                if call in (b"execve", b"readlink", b"readlinkat"):
                    found = found[:1]
                if call in (b"symlink", b"symlinkat"):
                    target, found = unquote(found[0][2]), re.findall(rb'()()"((?:[^"\\]|\\.)*)"', args)[1:]
                for fd, fdpath, name in found:
                    name = unquote(name)
                    base = unquote(fdpath) if fd not in (b"", b"AT_FDCWD") else cwd
                    path = resolve(base, name)
                    if name:
                        note(path, "exists")
                    elif fdpath:
                        note(unquote(fdpath), "exists")
                    if call in (b"symlink", b"symlinkat") and ok:
                        links[path] = target
                    if call == b"chdir" and ok:
                        cwd = path
                if call in (b"open", b"openat", b"openat2") and ok and b"O_PATH" not in args:
                    note(unquote(re.search(rb"<(.*)>", result)[1]), "content")

    first = min(int(f.rsplit(".", 1)[1]) for f in glob.glob(top + "/out.*"))
    walk(first, root)
    return {(escape(p), k) for p, k in seen.items() if modes.get(p) != b"120000"}


def compare(name):
    command, extra = CASES[name]
    repo = make_repo()
    receipt, want = record_both(repo, "sh", "-c", command)
    assert receipt["status"] == "complete", receipt["status"]
    got = inputs(receipt)
    links = {(p, "content") for p in LINKS}
    assert links <= got, "links are always inputs"
    for path, _ in [i for i in got if i[1] == "content"]:
        above = os.path.join(os.path.dirname(path), ".gitattributes")
        assert (above, "missing") in got, f"{above} could change {path}"
    # Unless the command looked for one itself, strace cannot know about these.
    got = {(p, k) for p, k in got if os.path.basename(p) != ".gitattributes"}
    want = {(p, k) for p, k in want if p not in dict(extra)} | set(extra)
    got -= links | {(".", "exists")}
    want -= {(".", "exists")}
    assert got == want, f"only strace: {sorted(want - got)}; only obs: {sorted(got - want)}"
    return f"{len(want)} inputs"


# --- void, isolation and checks ---------------------------------------------------------------
EXTRA = {}
extra = lambda f: EXTRA.setdefault(f.__name__.replace("_", " "), f)


def void(receipt, reason):
    status = receipt["status"]
    assert isinstance(status, dict) and status["void"].startswith(reason), f"want void ({reason}), got {status}"
    return f"void ({status['void'][:70]})"


def nothing_left(repo):
    out = sp.run(["pgrep", "-af", re.escape(repo)], capture_output=True, text=True).stdout
    assert not out, f"left running: {out}"


@extra
def exit_code():
    result, receipt = record(make_repo(), "sh", "-c", "exit 7")
    assert result.returncode == receipt["exit_code"] == 7 and receipt["status"] == "complete"


@extra
def lost_events():
    _, r = record(make_repo(), "sh", "-c", "find /usr/lib /usr/share >/dev/null; cat a.txt", env={"OBS_TEST_RING_BYTES": "4096"})
    return void(r, "lost events")


@extra
def timeout():
    repo, start = make_repo(), time.time()
    result, r = record(repo, "sh", "-c", "sleep 50 & setsid sleep 50", flags=["--timeout", "1"])
    assert result.returncode == 124 and time.time() - start < 15
    nothing_left(repo)
    return void(r, "timeout")


@extra
def timeout_under_load():
    start = time.time()
    result, _ = record(make_repo(), "sh", "-c", "while :; do [ -e none ]; done", flags=["--timeout", "2"])
    assert result.returncode == 124 and time.time() - start < 20


@extra
def command_killed():
    return void(record(make_repo(), "sh", "-c", "kill -9 $$")[1], "killed")


@extra
def crash_is_a_result():
    result, r = record(make_repo(), "sh", "-c", "kill -SEGV $$")
    assert r["status"] == "complete" and result.returncode == 139, (r["status"], result.returncode)


def start_sleeper(repo):
    p = sp.Popen([OBS, "record", "--target", "t", "--", "sh", "-c", "echo go; sleep 47.5"], cwd=repo,
                 stdout=sp.PIPE, stderr=sp.PIPE, text=True)
    assert p.stdout.readline() == "go\n"
    for _ in range(200):
        for group in glob.glob(f"/sys/fs/cgroup/obs-{p.pid}-*"):
            for pid in open(group + "/cgroup.procs").read().split():
                try:
                    if open(f"/proc/{pid}/cmdline").read() == "sleep\x0047.5\0":
                        return p, group, pid
                except OSError:
                    pass
        time.sleep(0.05)
    raise AssertionError("the command never started")


@extra
def recorder_interrupted():
    repo = make_repo()
    p, group, _ = start_sleeper(repo)
    p.send_signal(signal.SIGTERM)
    assert p.wait(20) == 124
    assert not os.path.exists(group)
    return void(json.load(open(glob.glob(repo + "/.git/obs/receipts/*/*.json")[0])), "killed")


@extra
def recorder_killed():
    repo = make_repo()
    p, group, pid = start_sleeper(repo)
    p.kill()
    p.wait()
    time.sleep(1)
    assert not os.path.exists(f"/proc/{pid}"), "the sandbox outlived the recorder"
    assert not glob.glob(repo + "/.git/obs/receipts/*/*.json"), "a receipt appeared"
    record(repo, "true")
    assert not os.path.exists(group) and not os.path.exists("/var/lib/obs/" + os.path.basename(group))


@extra
def moved_out_of_its_cgroup():
    repo = make_repo()
    p, _, pid = start_sleeper(repo)
    other = f"/sys/fs/cgroup/obs-test-{pid}"
    os.mkdir(other)
    with open(other + "/cgroup.procs", "w") as f:
        f.write(pid)
    os.kill(int(pid), signal.SIGKILL)
    p.wait(20)
    os.rmdir(other)
    return void(json.load(open(glob.glob(repo + "/.git/obs/receipts/*/*.json")[0])), "process left its cgroup")


@extra
def login_shell():
    """The real thing: PAM and systemd move a login shell to a session cgroup."""
    if sp.run(["systemctl", "is-active", "-q", "systemd-logind"]).returncode:
        return "SKIP: no systemd-logind"
    user = sp.run(["id", "-nu", str(USER)], capture_output=True, text=True).stdout.strip()
    repo = make_repo()
    _, r = record(repo, "runuser", "-l", user, "-c", f"cat {repo}/a.txt", env={"OBS_TEST_UNISOLATED": "1"})
    assert ("a.txt", "content") not in inputs(r), "it stayed in the cgroup, so this proves nothing"
    return void(r, "process left its cgroup")


@extra
def warm_python_cache():
    """A cache hides which sources a result came from. The detector must see it; isolation must avoid it."""
    repo = make_repo()
    use = ["python3", "-S", "-c", "import pkg.helper"]  # -S: the host's site hooks are outside the environment
    sp.run(use, cwd=repo, env=ENV, check=True)
    seen = void(record(repo, *use, env={"OBS_TEST_UNISOLATED": "1"})[1], "unexplained file: pkg/__pycache__")
    _, r = record(repo, *use)
    assert r["status"] == "complete" and ("pkg/helper.py", "content") in inputs(r)
    return seen


@extra
def warm_cargo_cache():
    cargo = shutil.which("cargo") or f"/home/{sp.getoutput(f'id -nu {USER}')}/.cargo/bin/cargo"
    if not os.path.exists(cargo):
        return "SKIP: no cargo"
    home = os.path.dirname(os.path.dirname(cargo))
    rustup = os.path.join(os.path.dirname(home), ".rustup")
    repo = make_repo({"Cargo.toml": '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n',
                      "src/lib.rs": "mod m;\n#[test] fn t() { assert_eq!(m::f(), 4) }\n",
                      "src/m.rs": "pub fn f() -> u32 { 4 }\n", ".gitignore": "target\n",
                      "Cargo.lock": '# generated\nversion = 4\n\n[[package]]\nname = "a"\nversion = "0.1.0"\n'}, {})
    use = ["env", f"CARGO_HOME={home}", f"RUSTUP_HOME={rustup}", cargo, "test", "--offline", "-q"]
    sp.run(use, cwd=repo, check=True, user=USER, group=USER, extra_groups=[], capture_output=True, env=ENV)
    flags = ["--env", home, "--env", rustup]
    seen = void(record(repo, *use, flags=flags, env={"OBS_TEST_UNISOLATED": "1"})[1], "unexplained file: target")
    result, r = record(repo, *use, flags=flags)
    assert r["status"] == "complete" and result.returncode == 0, (r["status"], result.stderr[-900:])
    assert {("src/lib.rs", "content"), ("src/m.rs", "content")} <= inputs(r)
    return seen


@extra
def bad_paths():
    a = void(record(make_repo(), "sh", "-c", "cat /proc/self/cwd/none")[1], "bad path")
    b = void(record(make_repo(), "sh", "-c", "mv dirs elsewhere; cat elsewhere/none")[1], "bad path: dirs was moved")
    return f"{a}; {b}"


@extra
def isolation():
    probe = r'''
import ctypes, os, socket, subprocess
def refused(f):
    try: f(); return False
    except OSError: return True
libc = ctypes.CDLL(None, use_errno=True)
print(dict(
    not_root=os.getuid() != 0 and os.getgid() != 0,
    no_network=refused(lambda: socket.create_connection(("1.1.1.1", 443), 1)),
    localhost=socket.gethostbyname("localhost") == "127.0.0.1" and len(open("/etc/hosts").readlines()) == 2,
    no_vsock=refused(lambda: socket.socket(40, socket.SOCK_STREAM)),
    no_host_socket=not os.path.exists("/run/systemd") and not os.path.exists("/var/run/docker.sock"),
    no_host_process=len([p for p in os.listdir("/proc") if p.isdigit()]) < 6,
    no_home=not os.path.exists("/home") and not os.path.exists("/root"),
    no_secret_env="OBS_SECRET" not in os.environ,
    no_other_etc=not os.path.exists("/etc/shadow") and not os.path.exists("/etc/rancher"),
    env_read_only=refused(lambda: open("/usr/x", "w")) and refused(lambda: open("/x", "w")),
    no_io_uring=libc.syscall(425, 1, 0) == -1 and ctypes.get_errno() == 38,
    no_userns=subprocess.run(["unshare", "-U", "true"], capture_output=True).returncode != 0,
    no_git=not os.path.exists(".git"),
))'''
    result, r = record(make_repo(), "python3", "-B", "-c", probe, env={"OBS_SECRET": "x"})
    assert r["status"] == "complete" and result.returncode == 0, (r["status"], result.stderr)
    bad = [k for k, v in eval(result.stdout).items() if not v]
    assert not bad, bad


@extra
def check_command():
    repo = make_repo()
    cmd = ["sh", "-c", "cat a.txt; ls dirs; cat none"]
    record(repo, *cmd)

    def check(*args, tree="HEAD", want):
        out = sp.run([OBS, "check", "--target", "t", "--tree", tree, *args], cwd=repo, capture_output=True, text=True)
        assert out.stdout.strip() == want, f"want {want}, got {out.stdout}{out.stderr}"

    def commit(path, text):
        with open(f"{repo}/{path}", "w") as f:
            f.write(text)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", path)

    first = git(repo, "rev-parse", "HEAD").decode().strip()
    ok = "valid (the command exits 1)"
    check(want=ok)
    check("--", *cmd, want=ok)
    check("--", "true", want="expired (command)")
    check("--env", os.path.dirname(repo), want="expired (environment)")
    commit("unused.txt", "changed")
    check(want=ok)
    commit("none", "now here")
    check(want="expired (none)")
    git(repo, "revert", "--no-edit", "HEAD")
    commit("dirs/new", "")
    check(want="expired (dirs/new)")
    check(tree=first, want=ok)
    record(repo, "sh", "-c", "kill -9 $$")
    check(tree=first, want=ok)
    check(want="unknown (killed)")


@extra
def names_the_file_that_expired_a_result():
    """For every kind of input: only the tests that used the file, and the right file, also as an agent
    gets it from the hook, before anything is committed."""
    repo = make_repo()
    tests = {"reads": "cat a.txt", "stats": "test -e b.txt", "lists": "ls dirs", "misses": "cat none || true", "other": "cat old.txt"}
    for target, cmd in tests.items():
        record(repo, "sh", "-c", cmd, target=target)
    hook = [sys.executable, os.path.dirname(os.path.abspath(__file__)) + "/obs-expired-hook.py"]
    write = lambda path: open(f"{repo}/{path}", "w").write("new") and None
    changes = [  # what an edit does, the file, who must hear of it
        (write, "a.txt", {"reads"}), (write, "b.txt", set()), (write, "dirs/x", set()), (write, "unused.txt", set()),
        (write, "none", {"misses"}), (write, "dirs/new", {"lists"}), (write, "dirs/sub/new", set()),
        (lambda p: os.remove(f"{repo}/{p}"), "a.txt", {"reads"}), (lambda p: os.remove(f"{repo}/{p}"), "b.txt", {"stats"}),
        (lambda p: os.remove(f"{repo}/{p}"), "dirs/y", {"lists"}), (lambda p: os.chmod(f"{repo}/{p}", 0o755), "b.txt", {"stats"}),
        (lambda p: os.rename(f"{repo}/old.txt", f"{repo}/{p}"), "dirs/old.txt", {"lists"}),
    ]
    for change, path, want in changes:
        change(path)
        sp.run(["chown", "-R", f"{USER}:{USER}", repo], check=True)
        event = {"cwd": repo + "/pkg", "hook_event_name": "PostToolUse", "tool_name": "Write", "tool_input": {"file_path": f"{repo}/{path}"}}
        before = git(repo, "status", "--porcelain")
        out = sp.run(hook, input=json.dumps(event), env=ENV | {"OBS": OBS}, user=USER, group=USER, extra_groups=[], capture_output=True, text=True)
        assert out.returncode == 0 and git(repo, "status", "--porcelain") == before, out.stderr
        told = set()
        if out.stdout:
            answer = json.loads(out.stdout)["hookSpecificOutput"]
            assert answer["hookEventName"] == "PostToolUse" and answer["additionalContext"].startswith(f"{path} is an input of "), answer
            told = set(re.search("no longer hold: (.*?)\\. ", answer["additionalContext"])[1].split(", "))
        assert told == want, (path, told, want)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "x")
        result = sp.run([OBS, "check", "--tree", "HEAD"], cwd=repo, capture_output=True, text=True)
        gone = {"other": "old.txt"} if path == "dirs/old.txt" else {}
        lines = [f"{t}: expired ({(gone | dict.fromkeys(want, path))[t]})" if t in want or t in gone else f"{t}: valid" for t in sorted(tests)]
        assert result.stdout.splitlines() == lines and result.returncode == bool(want), (path, result.stdout, result.stderr)
        git(repo, "reset", "-q", "--hard", "HEAD~1")


@extra
def git_attributes():
    """They decide the bytes a test sees, so edits must not leak in and new ones must expire receipts."""
    repo = make_repo({"a.txt": "one\n"}, {})
    with open(repo + "/.gitattributes", "w") as f:
        f.write("* text eol=crlf\n")
    result, _ = record(repo, "cat", "a.txt")
    assert result.stdout == b"one\n", f"uncommitted attributes were used: {result.stdout}"
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", "x")
    out = sp.run([OBS, "check", "--target", "t", "--tree", "HEAD"], cwd=repo, capture_output=True, text=True).stdout
    assert out.strip() == "expired (.gitattributes)", out
    assert record(repo, "cat", "a.txt")[0].stdout == b"one\r\n"


# --- audits -----------------------------------------------------------------------------------

def audit(repo, receipt_id, *flags):
    out = sp.run([OBS, "audit", receipt_id, *flags], cwd=repo, capture_output=True, text=True)
    return out.returncode, out.stdout.strip(), out.stderr


def verdict(repo, target):
    return sp.run([OBS, "check", "--target", target, "--tree", "HEAD"], cwd=repo, capture_output=True, text=True).stdout.strip()


def receipt_id(repo, target, *cmd):
    return re.search(r"obs: receipt (\w+) complete", record(repo, *cmd, target=target)[0].stderr)[1]


def without(repo, rid, path):
    """The same receipt as if the recorder had missed `path`."""
    old = glob.glob(f"{repo}/.git/obs/receipts/*/{rid}.json")[0]
    receipt = json.load(open(old))
    kept = [i for i in receipt["inputs"] if i["path"] != path]
    assert len(kept) == len(receipt["inputs"]) - 1, f"{path} was not recorded"
    text = json.dumps(receipt | {"inputs": kept})
    new = hashlib.sha256(text.encode()).hexdigest()
    with open(f"{os.path.dirname(old)}/{new}.json", "w") as f:
        f.write(text)
    return new


@extra
def audit_same():
    repo = make_repo()
    for i, cmd in enumerate(["cat a.txt; ls dirs; cat dirs/sub/none; test -e b.txt", "cat link.txt none; exit 3",
                             "python3 -B -c 'import pkg.price'", "./run.sh", "cat 'new\nline.txt'", "true"]):
        rid = receipt_id(repo, f"t{i}", "sh", "-c", cmd)
        code, out, err = audit(repo, rid)
        assert (code, out) == (0, "same"), (cmd, code, out, err)
    assert not os.path.exists(repo + "/.git/obs/misses")


@extra
def audit_finds_a_missed_input():
    """One planted miss per kind of input; the second failed target turns all reuse off."""
    repo = make_repo()
    record(repo, "true", target="other")
    planted = [("content", "grep -q 1 a.txt", "a.txt"), ("exists", "test -e pkg/helper.py", "pkg/helper.py"),
               ("names", "test $(ls dirs/sub | wc -l) = 1", "dirs/sub"),
               ("missing", "cat pkg/helper.py; cat dirs/none dirs/sub/none; ! test -e pkg/none", "pkg/none")]
    for n, (kind, cmd, path) in enumerate(planted):
        rid = receipt_id(repo, kind, "sh", "-c", cmd)
        assert audit(repo, rid)[1] == "same", kind
        code, out, err = audit(repo, without(repo, rid, path))
        assert code == 1 and out.startswith("different ("), (kind, code, out, err)
        assert verdict(repo, kind).startswith("unknown (failed an audit)"), verdict(repo, kind)
        want = "valid" if n == 0 else f"unknown (reuse is off: {n + 1} targets failed an audit)"
        assert verdict(repo, "other") == want, verdict(repo, "other")


@extra
def audit_without_an_answer_is_an_error():
    repo = make_repo()
    flaky = receipt_id(repo, "flaky", "python3", "-c", "import time, sys; sys.exit(time.time_ns() // 1000 % 97)")
    slow = receipt_id(repo, "slow", "sh", "-c", "sleep 1.5")
    killed = re.search(r"obs: receipt (\w+)", record(repo, "sh", "-c", "kill -9 $$", target="killed")[0].stderr)[1]
    for rid, flags, why in [(flaky, [], "flaky"), (slow, ["--timeout", "1"], "timeout"), (killed, [], "cannot audit"),
                            (slow, ["--env", os.path.dirname(repo)], "cannot audit"), ("00", [], "no receipt")]:
        code, out, err = audit(repo, rid, *flags)
        assert code == 125 and not out and why in err, (why, code, out, err)
    assert not os.path.exists(repo + "/.git/obs/misses")


@extra
def many_at_once():
    repo = make_repo()
    names = ["a.txt", "b.txt", "old.txt", "dirs/x", "dirs/y", "data.json"]
    with cf.ThreadPoolExecutor(6) as ex:
        got = list(ex.map(lambda n: inputs(record(repo, "cat", n, target=n)[1]), names))
    for name, seen in zip(names, got):
        assert {p for p, k in seen if k == "content"} == {name} | set(LINKS), (name, seen)


def main():
    assert os.geteuid() == 0, "run as root"
    jobs = {n: (lambda n=n: compare(n)) for n in CASES} | EXTRA
    jobs = {n: f for n, f in jobs.items() if not ONLY or n in ONLY}

    def run(name):
        try:
            return name, True, jobs[name]() or ""
        except Exception as e:
            return name, False, f"{type(e).__name__}: {e}"[:1500]

    failed = 0
    # Loss and timing cases run alone, so a busy machine cannot decide them.
    alone = [n for n in jobs if n in EXTRA]
    with cf.ThreadPoolExecutor(4) as ex:
        results = list(ex.map(run, [n for n in jobs if n not in alone]))
    for name, ok, note in results + [run(n) for n in alone]:
        failed += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: {note}", flush=True)
    for d in glob.glob("/var/tmp/obs-test.*"):
        shutil.rmtree(d)
    print(f"{len(jobs) - failed} of {len(jobs)} passed")
    sys.exit(failed > 0)


if __name__ == "__main__":
    main()
