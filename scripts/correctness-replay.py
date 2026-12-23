#!/usr/bin/env python3
"""Replay real commits of a real repo through `obs gate` with runners: how many test files does it
run, and does a full run of the same trees find a failure that it skipped?

Run as root:  python3 scripts/correctness-replay.py path/to/obs RESULTS_DIR [otel|click] ...

1. A full run of the base commit. Files that fail there (packages that are not installed) are left out.
2. The next 40 commits of the default branch, one by one, through the gate.
3. A full run of each of the 40 trees, in another clone that shares no receipts with the gate.
4. Twelve planted faults (a `raise` in a random function), each through the gate and a full run.
5. Control: the receipts lose the file of one fault. The gate now merges it; the full run must notice.

Interrupted? Run it again: finished steps are kept in RESULTS_DIR/<repo>-<build>/. The corpora in
/var/tmp/obs-rts are not modified: clones are mounted over them in private mount namespaces."""
import ast, contextlib, hashlib, json, os, random, re, signal, socket, subprocess as sp, sys, time

RTS, PYC = "/var/tmp/obs-rts", "/var/tmp/obs-audit/pyc"
CHANGES, FAULTS, SEED = 40, 12, 5
RUNNERS = int(os.environ.get("OBS_REPLAY_RUNNERS", 11))
USER = 1000
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": "/tmp", "LANG": "C.UTF-8",
       **{f"GIT_{who}_{k}": v for who in ("AUTHOR", "COMMITTER") for k, v in (("NAME", "t"), ("EMAIL", "t@example.com"))}}
# The test command itself notes each run, so the count does not depend on what the gate says. Many
# processes write to one log, so nothing we look for is sure to be at the start of a line.
COMMAND = ["sh", "-c", f'echo "@RUN $1"; exec env PYTHONPYCACHEPREFIX={PYC} .venv/bin/python -m pytest -q -p no:cacheprovider "$1"', "sh", "{}"]
LIST = r"find . -path ./.venv -prune -o -name 'test_*.py' -print | sed 's|^\./||' | grep -v '/test_apps/' | LC_ALL=C sort"
ENTER = 'mount --bind "$1/.venv" "$0/.venv" && mount --rbind "$0" "$1" && cd "$1" && shift && exec "$@"'


class Replay:
    def __init__(self, obs, out, name):
        self.obs, self.name, self.repo = obs, name, f"{RTS}/{name}"
        self.env = [x for d in (self.repo + "/.venv", RTS + "/py", PYC) for x in ("--env", d)]
        build = hashlib.sha256(open(obs, "rb").read() + open(__file__, "rb").read()).hexdigest()[:12]
        self.top = f"{out}/{name}-{build}"
        self.origin, self.results = self.top + "/origin.git", self.top + "/results.jsonl"
        if not os.path.exists(self.top + "/ready"):
            os.makedirs(self.top, exist_ok=True)
            sp.run(["rm", "-rf", self.origin, self.top + "/gate", self.top + "/full"], check=True)
            sp.run(["cp", "-r", self.repo + "/.git", self.origin], check=True)
            for clone in ("gate", "full"):
                os.makedirs(f"{self.top}/{clone}/.venv")
                sp.run(["cp", "-r", self.repo + "/.git", f"{self.top}/{clone}/.git"], check=True)
            with open(self.top + "/full/.git/objects/info/alternates", "w") as f:
                f.write(self.top + "/gate/.git/objects\n")  # it sees the planted commits, but no receipts
            with open(self.top + "/secret", "wb") as f:
                f.write(os.urandom(32))
            sp.run(["chown", "-R", f"{USER}:{USER}", self.origin, self.top + "/gate", self.top + "/full"], check=True)
            os.chmod(self.top + "/secret", 0o600)
            self.commits = self.history()
            self.git("config", "core.bare", "true", at=self.origin)
            for ref in self.git("for-each-ref", "--format=%(refname)", at=self.origin).split():
                self.git("update-ref", "-d", ref, at=self.origin)
            self.git("update-ref", "refs/heads/main", self.commits[0], at=self.origin)
            self.git("symbolic-ref", "HEAD", "refs/heads/main", at=self.origin)
            for clone in ("gate", "full"):
                self.git("config", "--replace-all", "remote.origin.url", self.origin, at=f"{self.top}/{clone}")
            open(self.top + "/ready", "w").close()
        self.commits, self.read_to = self.history(), 0
        self.rows = [json.loads(line) for line in open(self.results)] if os.path.exists(self.results) else []

    def git(self, *args, at=None, **kw):
        return sp.run(["git", *args], cwd=at or self.top + "/gate", user=USER, group=USER, extra_groups=[], env=ENV, check=True,
                      capture_output=True, text=True, **kw).stdout.strip()

    def history(self):
        """Base commit and the changes after it, oldest first."""
        tip = self.git("rev-parse", "HEAD")
        return self.git("rev-list", "--first-parent", f"-{CHANGES + 1}", tip).split()[::-1]

    def row(self, step, key):
        return next((r for r in self.rows if (r["step"], r["key"]) == (step, key)), None)

    def save(self, step, key, **row):
        row = dict(step=step, key=key, **row)
        self.rows.append(row)
        with open(self.results, "a") as f:
            f.write(json.dumps(row) + "\n")
        return row

    def spawn(self, clone, *args):
        """As if `clone` were the corpus: packages know their own path."""
        return sp.Popen(["unshare", "-m", "--propagation", "private", "sh", "-c", ENTER, f"{self.top}/{clone}", self.repo, self.obs, *args],
                        cwd="/", stdin=sp.DEVNULL, stdout=open(f"{self.top}/{clone}.log", "a"), stderr=sp.STDOUT)

    @contextlib.contextmanager
    def runners(self, clone, count=RUNNERS):
        with socket.create_server(("127.0.0.1", 0)) as s:
            self.port = str(s.getsockname()[1])
        running = [self.spawn(clone, "runner", "--connect", self.port, "--secret-file", self.top + "/secret", *self.env) for _ in range(count)]
        try:
            yield
        finally:
            self.end(running)

    @staticmethod
    def end(processes):
        for p in processes:
            p.send_signal(signal.SIGTERM)
        for p in processes:
            p.wait(60)

    def gate(self, clone, without, *args):
        listing = LIST + "".join([" | grep -vxF", *(f" -e '{t}'" for t in sorted(without))] if without else [])
        return self.spawn(clone, "gate", "--listen", self.port, "--secret-file", self.top + "/secret", *self.env, "--timeout", "300", *args,
                          "--list", listing, "--", *COMMAND)

    def log(self, clone, start=0):
        path = f"{self.top}/{clone}.log"
        if not os.path.exists(path):
            return ""
        with open(path, errors="surrogateescape", newline="") as f:
            f.seek(start)
            return f.read()

    def full(self, clone, commit, without):
        """Run everything; returns the numbers and what failed."""
        start = os.path.getsize(f"{self.top}/{clone}.log") if os.path.exists(f"{self.top}/{clone}.log") else 0
        begin = time.time()
        code = self.gate(clone, without, "--full", "--tree", commit).wait()
        log = self.log(clone, start)
        total = re.search(r"full run: (\d+) of (\d+) targets fail", log, re.M)
        assert total and code == (total[1] != "0"), log[-3000:]
        failed = dict(re.findall(r"full run: (\S+) exits (.*)$", log, re.M))
        assert len(failed) == int(total[1])
        return dict(targets=int(total[2]), failed=failed, runs=len(re.findall("@RUN ", log)), seconds=round(time.time() - begin),
                    missed=re.findall(r"MISSED FAILURE: (\S+)", log, re.M))

    def submit(self, commit):
        """One commit through a gate that is already running. After a rejection the runners finish what
        they had started, so a change is charged with all runs since the end of the one before."""
        start = self.read_to = self.read_to or os.path.getsize(self.top + "/gate.log")
        begin = time.time()
        number = sp.run([self.obs, "submit", commit], cwd=self.top + "/gate", user=USER, group=USER, extra_groups=[], env=ENV, check=True,
                        capture_output=True, text=True).stdout.strip()
        while not (end := re.search(rf"#{number} (merged|rejected: .*)$", log := self.log("gate", start), re.M)):
            assert self.running.poll() is None, self.log("gate", start)[-3000:]
            time.sleep(0.2)
        self.read_to += len(log.encode(errors="surrogateescape"))
        runs, skipped = re.findall("@RUN (.*)$", log, re.M), re.findall(rf"#{number} skip (\S+):", log)
        targets = 0
        for ran, not_run in re.findall(rf"#{number} passed: ran (\d+) targets in \d+ ms, skipped (\d+) ", log):
            assert len(set(runs)) >= int(ran) and len(skipped) == int(not_run), f"we count {len(set(runs))} and {len(skipped)}, the gate {ran} and {not_run}"
            targets = int(ran) + int(not_run)
        return dict(result=end[1], runs=runs, skipped=skipped, targets=targets,
                    seconds=round(time.time() - begin), tree=self.git("rev-parse", commit + "^{tree}"),
                    skipped_ms=sum(map(int, re.findall(r"skipped \d+ that took (\d+) ms", log))), ran_ms=sum(map(int, re.findall(r"targets in (\d+) ms", log))))

    def through_the_gate(self, base):
        """Steps 1 (in the gate's clone) and 2."""
        without = set(base["failed"])
        with self.runners("gate"):
            if not self.row("warm", ""):
                self.save("warm", "", **self.full("gate", self.commits[0], without))
            self.running = self.gate("gate", without)
            for i, commit in enumerate(self.commits[1:], 1):
                tries = 0
                while True:
                    row = self.row("gate", f"{i}.{tries}")
                    if not row:
                        # An empty commit on top, to try again: the same commit keeps its number.
                        again = commit if not tries else self.git("commit-tree", commit + "^{tree}", "-p", commit, "-m", f"try {tries}")
                        row = self.save("gate", f"{i}.{tries}", commit=commit, without=len(without), **self.submit(again))
                        print(f"{self.name} {i}: ran {len(row['runs'])}, skipped {len(row['skipped'])}, {row['result'][:90]}, {row['seconds']} s", flush=True)
                    if row["result"] == "merged":
                        break
                    failed = re.match(r"rejected: (\S+) exits ", row["result"])
                    assert failed, row["result"]
                    without.add(failed[1])
                    tries += 1
                    self.end([self.running])
                    self.running = self.gate("gate", without)
            self.end([self.running])

    def fault(self, n):
        """The tip with a `raise` in a random function."""
        rng, tip = random.Random(SEED * 1000 + n), self.commits[-1]
        files = [f for f in self.git("ls-tree", "-r", "--name-only", tip).split("\n") if re.search(r"(^|/)src/.*\.py$", f)]
        while True:
            path = rng.choice(files)
            text = self.git("show", f"{tip}:{path}")
            found = [f for f in ast.walk(ast.parse(text)) if isinstance(f, (ast.FunctionDef, ast.AsyncFunctionDef)) and f.body[0].lineno > f.lineno]
            if found:
                break
        function = rng.choice(found)
        lines = text.split("\n")
        first = function.body[0]
        lines.insert(first.lineno - 1, " " * first.col_offset + 'raise RuntimeError("planted")')
        blob = self.git("hash-object", "-w", "--stdin", input="\n".join(lines) + "\n")
        index = {"GIT_INDEX_FILE": f"{self.top}/gate/.git/fault-index"}
        env = ENV | index
        for args in (["read-tree", tip], ["update-index", "--cacheinfo", f"100644,{blob},{path}"]):
            sp.run(["git", *args], cwd=self.top + "/gate", user=USER, group=USER, extra_groups=[], env=env, check=True)
        tree = sp.run(["git", "write-tree"], cwd=self.top + "/gate", user=USER, group=USER, extra_groups=[], env=env, check=True, capture_output=True, text=True).stdout.strip()
        commit = self.git("commit-tree", tree, "-p", tip, "-m", f"fault {n}")
        return commit, path, function.name

    def reset_main(self):
        self.git("push", "-q", "--force", self.origin, f"{self.commits[-1]}:refs/heads/main")

    def faults_through_the_gate(self, without):
        with self.runners("gate"):
            self.running = self.gate("gate", without)
            for n in range(FAULTS):
                if not self.row("fault", n):
                    self.reset_main()
                    commit, path, function = self.fault(n)
                    row = self.save("fault", n, commit=commit, path=path, function=function, **self.submit(commit))
                    print(f"{self.name} fault {n} in {path} {function}: ran {len(row['runs'])}, skipped {len(row['skipped'])}, {row['result'][:90]}", flush=True)
            self.reset_main()
            self.end([self.running])

    def control(self, without):
        """Receipts that lack the file of a fault that the gate rejected."""
        row = next(r for r in self.rows if r["step"] == "fault" and r["result"] != "merged")
        for folder, _, files in os.walk(self.top + "/gate/.git/obs/receipts"):
            for name in files:
                receipt = json.load(open(f"{folder}/{name}"))
                receipt["inputs"] = [i for i in receipt["inputs"] if i["path"] != row["path"]]
                with open(f"{folder}/{name}", "w") as f:
                    json.dump(receipt, f)
                if receipt["exit_code"]:
                    os.remove(f"{folder}/{name}")  # without that file it contradicts the others
        with self.runners("gate"):
            self.running = self.gate("gate", without)
            commit = self.git("commit-tree", row["commit"] + "^{tree}", "-p", self.commits[-1], "-m", "the same fault again")
            lied = self.submit(commit)
            self.end([self.running])
            full = self.full("gate", commit, without)
        self.save("control", "", path=row["path"], lied=lied["result"], skipped=len(lied["skipped"]), failed=sorted(full["failed"]), missed=full["missed"])

    def run(self):
        print(f"{self.name}: {self.top}", flush=True)
        with self.runners("full"):
            base = self.row("base", "") or self.save("base", "", **self.full("full", self.commits[0], []))
        print(f"{self.name} base: {base['targets']} files, {len(base['failed'])} fail and are left out, {base['seconds']} s", flush=True)
        self.through_the_gate(base)
        without = set(base["failed"])
        gone = without | {re.match(r"rejected: (\S+) exits ", r["result"])[1] for r in self.rows if r["step"] == "gate" and r["result"] != "merged"}
        self.faults_through_the_gate(gone)
        with self.runners("full"):
            todo = [("full", i, c, without) for i, c in enumerate(self.commits[1:], 1)]
            todo += [("full fault", r["key"], r["commit"], gone) for r in self.rows if r["step"] == "fault"]
            for step, key, commit, leave in todo:
                if not self.row(step, key):
                    row = self.save(step, key, **self.full("full", commit, leave))
                    print(f"{self.name} {step} {key}: {row['targets']} files, {row['seconds']} s, fails: {row['failed']}", flush=True)
        if not self.row("control", ""):
            self.control(gone)
        return self.report()

    def report(self):
        of = lambda step: [r for r in self.rows if r["step"] == step]
        full, warm = {r["key"]: r for r in of("full")}, self.row("warm", "")
        python = {i for i, c in enumerate(self.commits[1:], 1) if re.search(r"\.py$", self.git("diff", "--name-only", c + "^1", c), re.M)}
        print(f"== {self.name}: {self.commits[0][:9]}..{self.commits[-1][:9]}")
        share = []
        for what, keep in (("all changes", set(full)), ("changes with .py files", python), ("other changes", set(full) - python)):
            tries = [r for r in of("gate") if int(r["key"].split(".")[0]) in keep]
            ran = sum(len(r["runs"]) for r in tries)
            # What a gate without reuse runs at least: each file of the list once per merged change.
            every = sum(r["targets"] for r in tries if r["result"] == "merged")
            print(f"{what}: {len(keep)}; test files run {ran} of {every}: {1 - ran / max(every, 1):.1%} fewer")
            share.append(1 - ran / max(every, 1))
            if what == "all changes":
                print(f"  with the first full run counted on both sides: {1 - (ran + warm['runs']) / (every + warm['runs']):.1%} fewer; rejected tries {sum(r['result'] != 'merged' for r in tries)}")
                spent, saved = sum(r["ran_ms"] for r in tries), sum(r["skipped_ms"] for r in tries)
                print(f"  test time {spent / 1000:.0f} s, skipped {saved / 1000:.0f} s")
        bad = 0
        trees = [(f"change {i}", full[i], [r for r in of("gate") if int(r["key"].split(".")[0]) == i]) for i in sorted(full)]
        trees += [(f"fault {r['key']}", r, [f for f in of("fault") if f["key"] == r["key"]]) for r in of("full fault")]
        runs = failures = wrong = 0
        for what, truth, tries in trees:
            runs += truth["targets"]
            failures += len(truth["failed"])
            skipped = {t for r in tries for t in r["skipped"]} & set(truth["failed"])
            if skipped:
                bad += len(skipped)
                print(f"MISSED {what}: {sorted(skipped)}")
            if what.startswith("fault") and (tries[0]["result"] != "merged") != bool(truth["failed"]):
                wrong += 1
                print(f"DISAGREE {what}: gate {tries[0]['result']}, full run {truth['failed']}")
        faults = of("fault")
        print(f"full runs: {len(trees)} trees, {runs} test files, {failures} failures; skipped by the gate: {bad}")
        print(f"planted faults: {len(faults)}, {sum(bool(r['failed']) for r in of('full fault'))} make a test fail, {sum(r['result'] != 'merged' for r in faults)} rejected, {wrong} judged differently")
        control = self.row("control", "")
        noticed = control["lied"] == "merged" and set(control["missed"]) == set(control["failed"]) != set()
        print(f"control: receipts without {control['path']}: gate {control['lied']}, full run finds {len(control['missed'])} missed failures: {'noticed' if noticed else 'NOT NOTICED'}")
        return not bad and not wrong and noticed, share[0]


def main():
    assert os.geteuid() == 0, "run as root"
    os.makedirs(sys.argv[2], exist_ok=True)
    good = [Replay(os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2]), name).run()[0] for name in sys.argv[3:] or ["click", "otel"]]
    sys.exit(not all(good))


if __name__ == "__main__":
    main()
