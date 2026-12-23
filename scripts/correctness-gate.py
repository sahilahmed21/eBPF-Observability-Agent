#!/usr/bin/env python3
"""Gate for `obs submit`, `obs gate` and `obs runner`: kill them at every step, race them, lie to
them, and check that every commit the gate put on main has a pass of each test on what the test reads.

Run as root:  python3 scripts/correctness-gate.py path/to/obs [case ...]
Uses throwaway local repos only. The proof trusts neither the gate nor its receipts: a test names the
files it reads, gets a copy of only those, and prints their hash. A hook in the bare repo notes in the
same log when main moves."""
import concurrent.futures as cf, glob, hashlib, hmac, http.client, json, os, random, re, shutil, signal, socket, struct
import subprocess as sp, sys, tempfile, threading, time

OBS = os.path.abspath(sys.argv[1])
ONLY = sys.argv[2:]
USER = int(os.environ.get("OBS_TEST_UID", 1000))
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": "/tmp", "LANG": "C.UTF-8",
       **{f"GIT_{who}_{k}": v for who in ("AUTHOR", "COMMITTER") for k, v in (("NAME", "t"), ("EMAIL", "t@example.com"))}}
STEPS = ["queued", "fetched", "built", "listed", "ran", "tested", "ready", "pushed", "rejecting", "rejected"]
HASH = "find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha1sum | sha1sum | cut -c1-40"
READS = "# reads "
# $1 is the test. It runs on a copy of itself and the files (patterns) it names, so it cannot use others.
RUN = f"""d=$(mktemp -d); cp --parents "$1" $(sed -n 's/^{READS}//p' "$1") $d && cd $d || exit 1
h=$({HASH}); if sh -e "$1"; then echo "PASSED $h $1"; else echo "FAILED $h $1"; exit 1; fi"""
FILES = {"a": "1\n", "b": "1\n", "tests/sum.sh": READS + "a b\ntest $(($(cat a) + $(cat b))) -le 3\n",
         "tests/own.sh": READS + "a\ntest -s a\n"}
SECRET = os.urandom(32)
LOCAL = threading.local()  # .runners: how many each World of this case gets


def sh(cwd, *cmd, check=True, **kw):
    r = sp.run(cmd, cwd=cwd, user=USER, group=USER, extra_groups=[], env=ENV, capture_output=True, text=True, stdin=sp.DEVNULL, **kw)
    assert not check or r.returncode == 0, (cmd, r.stdout, r.stderr)
    return r.stdout.strip() if check else r


TOPS = []


class World:
    """A bare repo, an author's clone and one clone per gate and runner."""

    def __init__(self, files=FILES, listing="ls tests/*.sh", timeout=60, runners=None):
        self.top = tempfile.mkdtemp(prefix="obs-gate.", dir="/var/tmp")
        TOPS.append(self.top)
        os.chmod(self.top, 0o755)
        os.chown(self.top, USER, USER)
        self.origin, self.work, self.log = self.top + "/origin.git", self.top + "/work", self.top + "/log"
        self.command, self.gates, self.human = [*("--list", listing, "--timeout", str(timeout), "--", "sh", "-c", RUN, "sh", "{}")], [], set()
        self.runners, self.secret = [], self.top + "/secret"
        with open(os.open(self.secret, os.O_WRONLY | os.O_CREAT, 0o600), "wb") as f:
            f.write(SECRET)
        with socket.create_server(("127.0.0.1", 0)) as s:
            self.port = s.getsockname()[1]
        sh(self.top, "git", "init", "-q", "--bare", "-b", "main", self.origin)
        sh(self.top, "git", "init", "-q", "-b", "main", self.work)
        sh(self.top, "touch", self.log)
        self.hook("post-receive", "")
        sh(self.work, "git", "remote", "add", "origin", self.origin)
        self.commit(files, "base")
        self.push_main()
        self.clone("gate")
        for _ in range(getattr(LOCAL, "runners", 0) if runners is None else runners):
            self.runner()

    def hook(self, name, body, repo=None):
        """post-receive also notes where main goes and sets $main if it did, before `body` runs."""
        path = f"{repo or self.origin}/hooks/{name}"
        note = f'main=; while read a b c; do [ "$c" != refs/heads/main ] || {{ main=1; echo "MAIN $a $b" >> {self.log}; }}; done\n'
        with open(path + ".new", "w") as f:
            f.write("#!/bin/sh\n" + (note if name == "post-receive" else "") + body + "\n")
        os.chmod(path + ".new", 0o755)
        os.rename(path + ".new", path)

    def clone(self, name):
        sh(self.top, "git", "clone", "-q", self.origin, name)
        return name

    def commit(self, files, message):
        for path, text in files.items():
            os.makedirs(os.path.dirname(f"{self.work}/{path}"), exist_ok=True)
            with open(f"{self.work}/{path}", "w") as f:
                f.write(text)
        sp.run(["chown", "-R", f"{USER}:{USER}", self.work], check=True)
        sh(self.work, "git", "add", "-A")
        sh(self.work, "git", "commit", "-qm", message)
        return sh(self.work, "git", "rev-parse", "HEAD")

    def branch(self, name, files, base="origin/main"):
        sh(self.work, "git", "fetch", "-q", "origin")
        sh(self.work, "git", "checkout", "-q", "-B", name, base)
        return self.commit(files, name)

    def submit(self, name):
        return int(sh(self.work, OBS, "submit", name))

    def change(self, name, files):
        self.branch(name, files)
        return self.submit(name)

    def push_main(self):
        """What a person pushes; not the gate's responsibility."""
        self.human.add(sh(self.work, "git", "rev-parse", "HEAD"))
        sh(self.work, "git", "push", "-q", "origin", "HEAD:main")

    def person_changes_main(self, files):
        self.branch("person", files)
        self.push_main()

    def spawn(self, clone, *args, **env):
        return sp.Popen([OBS, *args], cwd=f"{self.top}/{clone}", env={**os.environ, **env}, stdin=sp.DEVNULL,
                        stdout=open(self.log, "a"), stderr=sp.STDOUT)

    def start(self, clone="gate", **env):
        listen = ["--listen", str(self.port), "--secret-file", self.secret] if clone == "gate" else []
        self.gates.append(self.spawn(clone, "gate", *listen, *self.command, **env))
        return self.gates[-1]

    def runner(self):
        name = self.clone(f"runner{len(self.runners)}")
        self.runners.append(self.spawn(name, "runner", "--connect", str(self.port), "--secret-file", self.secret))
        return self.runners[-1]

    def full(self):
        return self.spawn("gate", "gate", "--full", *self.command).wait(120)

    def ask(self, method, path, body=b"", secret=SECRET):
        """What a runner does, written a second time. Returns (status, body, whether the answer is signed)."""
        def sign(*parts):
            return hmac.new(secret, b"".join(struct.pack("<Q", len(p)) + p for p in parts), hashlib.sha256).hexdigest()
        nonce, c = os.urandom(8).hex(), http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        signature = sign(b"request", method.encode(), path.encode(), nonce.encode(), str(len(body)).encode())
        c.putrequest(method, path)
        for k, v in {"Content-Length": len(body), "Obs-Nonce": nonce, "Obs-Signature": signature}.items():
            c.putheader(k, str(v))
        c.endheaders(body)
        r = c.getresponse()
        got = r.read()
        return r.status, got, r.headers["Obs-Signature"] == sign(b"answer", nonce.encode(), str(r.status).encode(), got)

    def lease(self, seconds=60):
        """Be a runner that takes one job."""
        end = time.time() + seconds
        while time.time() < end:
            try:
                status, body, signed = self.ask("POST", f"/lease?env={self.env_id()}")
                if status == 200:
                    assert signed
                    return json.loads(body)
            except (ConnectionError, StopIteration):
                pass
            time.sleep(0.02)
        raise AssertionError(f"no job:\n{self.text()[-3000:]}")

    def receipts(self, clone="gate"):
        return [json.load(open(p)) for p in glob.glob(f"{self.top}/{clone}/.git/obs/receipts/*/*.json")]

    def env_id(self):
        """As in any receipt; needs one."""
        self.known_env = getattr(self, "known_env", None) or next(iter(self.receipts()))["env_id"]
        return self.known_env

    def put(self, lease, secret=SECRET, id=None, **change):
        """Bring a made-up receipt for a leased job; returns the status."""
        job = lease["job"]
        mine = [r for r in self.receipts() if (r["target"], r["tree"]) == (job["target"], job["tree"])]
        receipt = (mine or self.receipts())[0] | {k: job[k] for k in ("target", "command", "tree", "env_id")} | change
        body = json.dumps(receipt, indent=2, ensure_ascii=False).encode()
        return self.ask("PUT", f"/receipts/{id or hashlib.sha256(body).hexdigest()}?lease={lease['lease']}", body, secret)[0]

    def text(self):
        return open(self.log).read()

    def wait(self, pattern, seconds=120):
        end = time.time() + seconds
        while not re.search(pattern, self.text(), re.M):
            assert time.time() < end, f"never saw {pattern}:\n{self.text()[-3000:]}"
            time.sleep(0.02)

    def refs(self, kind):
        out = sh(self.origin, "git", "for-each-ref", "--format=%(refname:lstrip=3) %(objectname)", f"refs/obs/{kind}")
        return {int(n): c for n, c in (line.split() for line in out.splitlines())}

    def on_main(self, commit):
        return sh(self.origin, "git", "merge-base", "--is-ancestor", commit, "main", check=False).returncode == 0

    def state(self):
        rejected = self.refs("rejected")
        return {n: "merged" if self.on_main(c) else "rejected" if n in rejected else "open" for n, c in self.refs("queue").items()}

    def finish(self, seconds=180, verify=True):
        """Wait until nothing is open, stop everything and check it."""
        end = time.time() + seconds
        while "open" in self.state().values():
            assert time.time() < end, f"still open: {self.state()}\n{self.text()[-3000:]}"
            assert any(p.poll() is None for p in self.gates), f"no gate left:\n{self.text()[-3000:]}"
            time.sleep(0.1)
        self.stop()
        if verify:
            self.verify()
        return self.state()

    def stop(self):
        for p in self.gates + self.runners:
            p.send_signal(signal.SIGTERM)
        for p in self.gates + self.runners:
            p.wait(30)

    def why(self, number):
        return sh(self.origin, "git", "log", "-1", "--format=%B", f"refs/obs/rejected/{number}")

    def verify(self):
        """Every commit that reached main: its parents are the old main and a queued commit, and each
        of its tests had passed before with exactly the files it reads."""
        lines = self.text().splitlines()
        moves = [(i, *line.split()[1:]) for i, line in enumerate(lines) if line.startswith("MAIN ")]
        queue, checked = set(self.refs("queue").values()), 0
        assert moves[-1][2] == sh(self.origin, "git", "rev-parse", "main"), "main moved without a note"
        for at, old, new in moves:
            if new in self.human:
                continue
            assert sh(self.origin, "git", "log", "-1", "--format=%P", new).split()[0] == old, f"{new} does not follow {old}"
            assert sh(self.origin, "git", "log", "-1", "--format=%P", new).split()[1] in queue, f"{new} merges something else"
            with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="obs-gate-tree.") as d:
                sp.run(f"git -c safe.directory='*' -C {self.origin} archive {new} | tar -xC {d}", shell=True, check=True)
                targets = sorted("tests/" + t for t in os.listdir(d + "/tests"))
                assert targets
                for target in targets:
                    script = "set -- \"$1\"\n" + RUN.replace('if sh -e "$1"; then', "if :; then")
                    line = sp.run(["sh", "-c", script, "sh", target], cwd=d, env=ENV | {"TMPDIR": d}, capture_output=True, text=True, check=True).stdout
                    assert line.startswith("PASSED ") and line.strip() in lines[:at], f"UNTESTED: {new} reached main without {target} passing on it"
            checked += 1
        return checked


CASES = {}
case = lambda f: CASES.setdefault(f.__name__.replace("_", " "), f)


def four_changes(w):
    """Two good ones, and after each one whose sum is too large."""
    return {w.change("one", {"c1": "x"}): "merged", w.change("bad", {"a": "9\n"}): "rejected",
            w.change("two", {"b": "2\n"}): "merged", w.change("worse", {"a": "8\n"}): "rejected"}


def killed_at(step):
    def run():
        w = World(timeout=5)
        want = four_changes(w)
        for _ in range(2):  # the second one starts from what the first left
            p = w.start(OBS_TEST_GATE_KILL=step)
            assert p.wait(120) == -signal.SIGKILL, f"never got to {step}:\n{w.text()[-2000:]}"
            w.verify()
        w.start()
        got = w.finish()
        assert got == want, got
        assert w.verify() == 2, "a change was merged twice"
    return run


for s in STEPS:
    CASES["killed at: " + s] = killed_at(s)


def with_runners(f):
    def run():
        LOCAL.runners = 2
        try:
            return f()
        finally:
            LOCAL.runners = 0
    return run


for s in ["leased", "received"]:
    CASES[f"killed at: {s}, with runners"] = with_runners(killed_at(s))


@case
def killed_at_random_times():
    w = World()
    want = four_changes(w)
    rng, kills = random.Random(), 0
    for _ in range(20):
        p = w.start()
        try:
            p.wait(rng.uniform(0.05, 5))
        except sp.TimeoutExpired:
            p.kill()
            p.wait()
            kills += 1
        w.verify()
    w.start()
    got = w.finish()
    assert got == want and w.verify() == 2, got
    return f"{kills} kills"


@case
def main_moves_during_the_test():
    """Fine alone, too large together: only a test on the new main can tell."""
    w = World({**FILES, "tests/slow.sh": "sleep 3\n"})
    bad = w.change("two", {"b": "2\n"})
    w.start()
    w.wait("^#1 testing")
    w.person_changes_main({"a": "2\n"})
    w.wait("main moved: testing again")
    good = w.change("other", {"c": "x"})
    got = w.finish()
    assert got == {bad: "rejected", good: "merged"}, got


@case
def failure_on_an_old_main_is_not_a_rejection():
    w = World({**FILES, "a": "2\n", "tests/slow.sh": "sleep 3\n"})
    fixed = w.change("two", {"b": "2\n"})
    w.start()
    w.wait("^#1 testing")
    w.person_changes_main({"a": "1\n"})
    assert w.finish() == {fixed: "merged"}
    assert "failed, but main moved" in w.text()


@case
def main_moves_just_before_the_push():
    """git runs this hook after it has read the remote's refs."""
    w = World()
    sh(w.work, "git", "fetch", "-q", "origin")
    sh(w.work, "git", "checkout", "-q", "-B", "person", "origin/main")
    person = w.commit({"a": "2\n"}, "person")
    w.human.add(person)
    n = w.change("two", {"b": "2\n"})
    w.hook("pre-push", f"mkdir {w.top}/once 2>/dev/null || exit 0; unset GIT_DIR; git -C {w.work} push -q origin person:main", f"{w.top}/gate/.git")
    w.start()
    got = w.finish()
    assert got == {n: "rejected"} and "#1 ready" in w.text() and os.path.exists(w.top + "/once"), got


@case
def racing_gates():
    w = World()
    want = {w.change(f"c{i}", {f"c{i}": "x"}): "merged" for i in range(3)} | {w.change("bad", {"a": "9\n"}): "rejected"}
    for name in ("gate", w.clone("gate2"), w.clone("gate3")):
        w.start(name)
    got = w.finish(300)
    assert got == want and w.verify() == 3, got


@case
def duplicate_submits():
    w = World()
    for i in range(4):
        w.branch(f"c{i}", {f"c{i}": "x"})
    names = [f"c{i % 4}" for i in range(24)]
    with cf.ThreadPoolExecutor(12) as ex:
        numbers = list(ex.map(w.submit, names))
    assert len(set(zip(names, numbers))) == 4 and set(numbers) == {1, 2, 3, 4}, list(zip(names, numbers))
    w.start()
    assert set(w.finish(300).values()) == {"merged"}
    assert w.submit("c0") == numbers[0], "a merged commit got a new number"
    assert w.verify() == 4


@case
def push_answer_lost():
    """The server dies after main moved; then, for another change, before."""
    w = World()
    w.hook("post-receive", f"[ -z \"$main\" ] || ! mkdir {w.top}/after 2>/dev/null || kill -9 $PPID")
    first = w.change("one", {"c1": "x"})
    w.start()
    w.wait(f"^#{first} merged")
    assert os.path.exists(w.top + "/after"), "the answer was not lost"
    second = w.change("two", {"c2": "x"})
    w.wait(f"^#{second} testing")
    w.hook("pre-receive", f"mkdir {w.top}/before 2>/dev/null && kill -9 $PPID; exit 0")
    got = w.finish()
    assert got == {first: "merged", second: "merged"} and w.verify() == 2 and os.path.exists(w.top + "/before"), got


@case
def killed_while_its_push_is_under_way():
    """The push lands after its gate died, under the feet of the next one."""
    w = World()
    n = w.change("one", {"c1": "x"})
    w.hook("pre-receive", f"mkdir {w.top}/pushing 2>/dev/null && sleep 4; exit 0")
    p = w.start()
    while not os.path.exists(w.top + "/pushing"):
        assert p.poll() is None
        time.sleep(0.02)
    p.kill()
    p.wait()
    assert w.state() == {n: "open"}
    w.start()
    assert w.finish() == {n: "merged"} and w.verify() == 1


@case
def push_answer_too_late():
    w = World()
    n = w.change("one", {"c1": "x"})
    w.hook("post-receive", "[ -z \"$main\" ] || sleep 90")
    w.start()
    start = time.time()
    w.wait(f"^#{n} merged", 85)
    assert w.finish() == {n: "merged"} and w.verify() == 1
    return f"answered after {time.time() - start:.0f} s"


@case
def failing_and_broken_changes():
    w = World(timeout=10)
    w.branch("conflict", {"a": "2\n"})
    sh(w.work, "git", "branch", "lone", sh(w.work, "git", "commit-tree", "HEAD^{tree}", "-m", "lone"))
    blob = sh(w.work, "git", "rev-parse", "HEAD:a")
    cases = {w.change("bad", {"tests/fail.sh": "exit 1\n"}): "tests/fail.sh exits 1 and 1", w.submit("lone"): "no common history",
             w.change("slow", {"tests/slow.sh": "sleep 60\n"}): "tests/slow.sh exits 124 and 124"}
    w.person_changes_main({"a": "3\n", "b": "0\n"})
    cases[w.submit("conflict")] = "conflicts with main: a"
    number = max(cases) + 1
    sh(w.work, "git", "push", "-q", "origin", f"{blob}:refs/obs/queue/{number}")
    cases[number] = "not a commit"
    sh(w.work, "git", "fetch", "-q", "origin")
    sh(w.work, "git", "checkout", "-q", "-B", "empty", "origin/main")
    sh(w.work, "git", "rm", "-rq", "tests")
    sh(w.work, "git", "commit", "-qm", "no tests")
    cases[w.submit("empty")] = "could not be listed"
    last = w.change("good", {"tests/x y.sh": ""})
    w.start()
    got = w.finish(300)
    assert got.pop(last) == "merged" and set(got.values()) == {"rejected"}, got
    for number, why in cases.items():
        assert why in w.why(number), (number, why, w.why(number))


@case
def flaky_test():
    """Fails half of the time. Rejected only after two failures in a row, merged only after a pass."""
    w = World({**FILES, "c": "x", "tests/coin.sh": READS + "c*\ntest $(($(od -An -N1 -tu1 /dev/urandom) % 2)) = 0\n"})
    numbers = [w.change(f"c{i}", {f"c{i}": "x"}) for i in range(6)]
    w.start()
    got, text = w.finish(300), w.text()
    for n in numbers:
        part = re.split(r"^#\d+ testing", text[text.index(f"#{n} testing") + 1:], flags=re.M)[0]
        coins = re.findall(r"^(PASSED|FAILED) \w+ tests/coin.sh", part, re.M)
        want = "rejected" if coins == ["FAILED", "FAILED"] else "merged"
        assert got[n] == want and len(coins) in (1, 2), (n, coins, got)
    return f"{list(got.values()).count('merged')} merged, {text.count(' flaky: ')} after a retry"


@case
def stopping_is_not_a_failure():
    w = World({**FILES, "tests/slow.sh": "sleep 4\n"})
    n = w.change("one", {"c1": "x"})
    for _ in range(3):
        p = w.start()
        w.wait("^PASSED .* tests/own.sh")
        time.sleep(2)
        p.send_signal(signal.SIGTERM)
        p.wait(20)
        assert w.state() == {n: "open"}, w.state()
    w.start()
    assert w.finish() == {n: "merged"}


def tamper(w, target, *paths):
    """As if the recorder had missed that `target` uses `paths`."""
    for path in glob.glob(w.top + "/gate/.git/obs/receipts/*/*.json"):
        receipt = json.load(open(path))
        if receipt["target"] == target:
            receipt["inputs"] = [i for i in receipt["inputs"] if i["path"] not in paths]
            with open(path, "w") as f:
                json.dump(receipt, f)


@case
def skips_only_what_did_not_change():
    w = World()
    n = [w.change("one", {"c1": "x"}), w.change("two", {"b": "2\n"}), w.change("three", {"c3": "x"}), w.change("bad", {"a": "9\n"})]
    w.start()
    assert w.finish() == dict(zip(n, ["merged"] * 3 + ["rejected"])) and w.verify() == 3
    text = w.text()
    skipped = re.findall(r"^#(\d) skip (\S+): receipt \w{64}$", text, re.M)
    assert skipped == [("2", "tests/own.sh"), ("3", "tests/own.sh"), ("3", "tests/sum.sh")], skipped
    assert re.search("^#3 passed: ran 0 targets in 0 ms, skipped 2 ", text, re.M)
    assert w.full() == 0 and "full run: 0 of 2 targets fail, 2 would be skipped" in w.text()
    assert not os.path.exists(w.top + "/gate/.git/obs/misses")


@case
def full_run_finds_a_missed_failure():
    """Receipts that lack an input hide two broken merges. A full run must notice each: the first
    stops the reuse of that target, the second of all."""
    w = World()
    w.change("one", {"c1": "x"})
    w.start()
    w.wait("^#1 merged")
    tamper(w, "tests/sum.sh", "a", "b")
    bad = w.change("bad", {"a": "9\n"})
    w.wait(f"^#{bad} merged")
    try:
        w.verify()
        raise RuntimeError("the proof did not notice")
    except AssertionError as e:
        assert str(e).startswith("UNTESTED"), e
    assert w.full() == 1
    text = w.text()
    assert "MISSED FAILURE: tests/sum.sh would be skipped" in text and "full run: 1 of 2 targets fail" in text, text[-1500:]
    worse, fix = w.change("still-bad", {"c2": "x"}), w.change("fix", {"a": "1\n"})
    w.wait(f"^#{fix} merged")
    text = w.text()
    assert f"#{worse} rejected: tests/sum.sh exits 1 and 1" in text and f"#{worse} skip tests/own.sh" in text
    assert not re.search(f"^#({worse}|{fix}) skip tests/sum.sh", text, re.M)

    tamper(w, "tests/own.sh", "a")
    empty = w.change("empty", {"a": ""})
    w.wait(f"^#{empty} merged")
    assert w.full() == 1 and len(os.listdir(w.top + "/gate/.git/obs/misses")) == 2
    last = w.change("last", {"a": "1\n"})
    again = w.change("again", {"c3": "x"})
    assert w.finish(verify=False)[last] == "merged"
    assert not re.search(f"^#({last}|{again}) skip", w.text(), re.M)


# --- runners ----------------------------------------------------------------------------------

SLEEPERS = {f"tests/s{i}.sh": "sleep 3\n" for i in range(4)}


@case
def runners_do_the_work():
    w = World({**FILES, **SLEEPERS}, runners=3)
    n = w.change("one", {"c1": "x"})
    w.start()
    assert w.finish() == {n: "merged"}
    leased, came = re.findall(r"^lease (\d+): \S+ to a runner", w.text(), re.M), re.findall(r"^lease (\d+): receipt", w.text(), re.M)
    assert len(leased) >= 3 and sorted(leased) == sorted(came), (leased, came)
    assert w.text().count("PASSED") == 6, "something ran twice"


@case
def runner_killed_during_a_job():
    w = World({**FILES, **SLEEPERS}, timeout=5, runners=1)
    n = w.change("one", {"c1": "x"})
    w.start()
    w.wait("^lease 1: .* to a runner|^lease 2: .* to a runner")
    time.sleep(1.5)
    w.runners[0].kill()
    w.runners.pop().wait()
    lost = re.findall(r"^lease \d+: (\S+) to a runner", w.text(), re.M)[-1]
    assert not re.search(f"^PASSED .* {lost}$", w.text(), re.M), "killed too late"
    start = time.time()
    assert w.finish() == {n: "merged"}
    return f"{lost} was run again, done after {time.time() - start:.0f} s"


@case
def runner_stopped_is_no_failure():
    w = World({**FILES, **SLEEPERS}, timeout=5, runners=1)
    n = w.change("one", {"c1": "x"})
    w.start()
    w.wait("^lease .* to a runner")
    time.sleep(1.5)
    w.runners[0].send_signal(signal.SIGTERM)
    assert w.runners.pop().wait(20) == 0
    assert w.finish() == {n: "merged"} and " flaky" not in w.text() and "exits 124" not in w.text()


@case
def runner_hangs_past_its_deadline():
    w = World({**FILES, **SLEEPERS}, timeout=5, runners=1)
    n = w.change("one", {"c1": "x"})
    w.start()
    w.wait("^lease .* to a runner")
    time.sleep(1)
    w.runners[0].send_signal(signal.SIGSTOP)
    w.wait(f"^#{n} merged")
    w.runners[0].send_signal(signal.SIGCONT)
    w.wait("^lease .*: receipt ")  # late, and about a run that nobody needs any more
    second = w.change("two", {"b": "2\n"})
    assert w.finish() == {n: "merged", second: "merged"}


@case
def late_and_repeated_receipts():
    # The first test keeps the gate's own thread busy, so that there is a job to lease.
    w = World({**FILES, "tests/a.sh": READS + "t\nsleep 2\n", "tests/t.sh": READS + "t\n", "t": "0"}, timeout=5)
    w.start()
    w.change("first", {"c": "x"})
    w.wait("^#1 merged")  # so that there is a receipt to copy
    # A failure that arrives three times is one failure.
    n = w.change("two", {"b": "2\n", "t": "1"})
    lease = w.lease()
    target = lease["job"]["target"]
    assert [w.put(lease, exit_code=1) for _ in range(3)] == [200] * 3
    assert w.put(lease, exit_code=0) == 409, "two answers for one lease"
    w.wait(f"^#{n} merged")
    assert f"#{n} flaky: {target} exits 1, then 0" in w.text()
    # The lease runs out, someone else does the job, and then the receipt comes: kept, not counted.
    n = w.change("three", {"b": "1\n", "t": "2"})
    lease = w.lease()
    target = lease["job"]["target"]
    assert 0 < lease["deadline_s"] <= 25, lease
    w.wait(f"^#{n} merged")
    before = len(w.receipts())
    assert [w.put(lease, exit_code=1, duration_ms=77) for _ in range(2)] == [200, 200]
    assert len(w.receipts()) == before + 1
    # It says that a test fails where another receipt says that it passes, so that one runs again.
    last = w.change("four", {"d": "x"})
    w.wait(f"^#{last} merged")
    assert not re.search(f"^#{last} skip {target}:", w.text(), re.M) and re.search(f"^#{last} skip ", w.text(), re.M)
    assert set(w.finish().values()) == {"merged"}


@case
def forged_and_wrong_receipts():
    """An agent wants its failing change merged. It can reach the port and read the source of obs."""
    w = World({**FILES, **SLEEPERS})
    w.start()
    w.change("first", {"c": "x"})
    w.wait("^#1 merged")
    bad = w.change("bad", {"a": "9\n", "tests/s0.sh": "sleep 4\n", "tests/s1.sh": "sleep 4\n"})
    w.wait(f"^#{bad} testing")
    lease = w.lease()  # by a runner that has the secret
    before, wrong = len(w.receipts()), os.urandom(32)
    assert w.ask("POST", f"/lease?env={w.env_id()}", secret=wrong)[0] == 403
    for number in range(1, lease["lease"] + 9):
        assert w.put(lease | {"lease": number}, secret=wrong) == 403
    c = http.client.HTTPConnection("127.0.0.1", w.port, timeout=30)
    c.request("PUT", "/receipts/x?lease=1", b"{}")
    try:
        raise RuntimeError(f"unsigned, but answered {c.getresponse().status}")
    except (http.client.HTTPException, ConnectionError):
        pass
    # With the secret, but not what was leased.
    for change in (dict(target="tests/own.sh2"), dict(tree="0" * 40), dict(command=["true"]), dict(env_id="0"), dict(recorder_version="9")):
        assert w.put(lease, **change) == 409, change
    assert w.put(lease | {"lease": 10**6}) == 404 and w.put(lease, id="0" * 64) == 400 and w.put(lease, exit_code="0") == 400
    assert len([r for r in w.receipts() if r["target"].endswith("sh2") or r["command"] == ["true"]]) == 0 and len(w.receipts()) <= before + 3
    assert w.put(lease, exit_code=1) == 200
    listening = sp.run(["ss", "-ltnH", f"sport = :{w.port}"], capture_output=True, text=True, check=True).stdout.split()
    assert listening[3] == f"127.0.0.1:{w.port}" and len(listening) < 8, listening
    assert w.finish()[bad] == "rejected"


@case
def refuses_open_doors():
    """A secret or a clone that others can use, and a stranger on the gate's port."""
    w = World(runners=0)
    n = w.change("one", {"c1": "x"})
    os.chmod(w.secret, 0o640)
    assert w.start().wait(10) == 125 and "with mode 600" in w.text()
    os.chmod(w.secret, 0o600)
    os.chmod(w.top + "/gate", 0o777)
    assert w.start().wait(10) == 125 and "everybody can write here" in w.text()
    os.chmod(w.top + "/gate", 0o755)
    job = json.dumps({"lease": 1, "deadline_s": 9, "job": {"target": "t", "command": ["touch", w.top + "/owned"], "tree": sh(w.work, "git", "rev-parse", "HEAD^{tree}"),
                      "env_id": "", "timeout_s": 5, "main": "", "change": "", "number": None}}).encode()
    with socket.create_server(("127.0.0.1", w.port)) as s:
        w.runner()
        for _ in range(3):
            c, _ = s.accept()
            c.recv(4096)
            c.sendall(b"HTTP/1.1 200 -\r\nContent-Length: %d\r\nObs-Signature: %s\r\n\r\n" % (len(job), b"0" * 64) + job)
            c.close()
    w.wait("the answer is not signed with our secret")
    w.start()
    assert w.finish() == {n: "merged"}


@case
def the_proof_notices_an_untested_merge():
    w = World()
    n = w.change("two", {"b": "2\n"})
    commit = sh(w.work, "git", "commit-tree", "two^{tree}", "-p", "origin/main", "-p", "two", "-m", "sneaky")
    sh(w.work, "git", "push", "-q", "origin", f"{commit}:main")
    try:
        w.verify()
    except AssertionError as e:
        assert str(e).startswith("UNTESTED"), e
        return
    raise AssertionError(f"#{n} was merged untested and nobody noticed")


# What runners change: who runs a test, when its result comes, and what is left when a gate dies.
for name in [*(f"killed at: {s}" for s in STEPS), "killed at random times", "main moves during the test", "failure on an old main is not a rejection",
             "racing gates", "failing and broken changes", "flaky test", "skips only what did not change"]:
    CASES[name + ", with runners"] = with_runners(CASES[name])


def main():
    assert os.geteuid() == 0, "run as root"
    jobs = {n: f for n, f in CASES.items() if not ONLY or n in ONLY}

    def run(name):
        start = time.time()
        try:
            return name, True, f"{jobs[name]() or ''} ({time.time() - start:.0f} s)"
        except Exception as e:
            return name, False, f"{type(e).__name__}: {e}"[:4000]

    failed = 0
    with cf.ThreadPoolExecutor(int(os.environ.get("OBS_TEST_JOBS", 8))) as ex:
        for name, ok, note in ex.map(run, jobs):
            failed += not ok
            print(f"{'ok  ' if ok else 'FAIL'} {name}: {note}", flush=True)
    if not failed:
        for d in TOPS:
            shutil.rmtree(d)
    print(f"{len(jobs) - failed} of {len(jobs)} passed")
    sys.exit(failed > 0)


if __name__ == "__main__":
    main()
