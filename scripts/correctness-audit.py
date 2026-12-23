#!/usr/bin/env python3
"""Go/no-go for receipts: audit real test files of real repos and count misses.

Run as root:  python3 scripts/correctness-audit.py path/to/obs RESULTS_DIR [corpus[=count] ...]

One audit is one (test file, commit) pair: record it once, then `obs audit` runs it on two other
trees, one with every file the receipt does not promise changed and one with it hidden. A pair is
never counted twice. On every tenth pair a positive control removes one recorded file from the
receipt, as if the recorder had missed it, and expects the audit to notice.

Results are kept per build of `obs` and version of this script in RESULTS_DIR/<hash>/; run again to continue. The repos are
not modified: their .git is covered by an overlay in a private mount namespace.
Corpora must exist (see CORPORA); how they were made is in docs/architecture/merge-receipts.md."""
import collections, concurrent.futures as cf, glob, hashlib, json, os, random, re, subprocess as sp, sys, threading, time

RTS, NEW = "/var/tmp/obs-rts", "/var/tmp/obs-audit"
RUST = os.environ.get("OBS_AUDIT_RUST", "/home/sahil/.rustup/toolchains/stable-x86_64-unknown-linux-gnu")
# Compiled Python of the installed packages, or every run would spend most of its time on that.
PYC = f"{NEW}/pyc"
PYTEST = ["env", f"PYTHONPYCACHEPREFIX={PYC}", ".venv/bin/python", "-m", "pytest", "-q", "-p", "no:cacheprovider", "{}"]
PY_TEST = r"^(?!.*test_apps/).*/test_[^/]*\.py$"
PY_RESULT = r"^=* ?((?:\d+ [a-z ]+(?:, )?)+) in [\d.]+s"
python = lambda name, count, back: dict(repo=f"{RTS}/{name}", env=[f"{RTS}/{name}/.venv", f"{RTS}/py", PYC], tests=PY_TEST,
                                        command=PYTEST, result=PY_RESULT, count=count, back=back)
# back: how many commits to go back; the installed dependencies fit recent commits only.
CORPORA = {
    "flask": python("flask", 500, 90),
    "click": python("click", 650, 900),
    "jinja": python("jinja", 600, 500),
    "otel": python("otel", 650, 300),
    "fastify": dict(repo=f"{NEW}/fastify", env=[f"{NEW}/fastify/node_modules", f"{NEW}/node"], tests=r"^test/.*\.test\.js$",
                    command=[f"{NEW}/node/bin/node", "--test", "--test-reporter=tap", "{}"],
                    result=r"^# ((?:tests|suites|pass|fail|cancelled|skipped|todo) \d+)$", count=750, back=250),
    "bytes": dict(repo=f"{NEW}/bytes", env=[f"{NEW}/cargo", RUST], tests=r"^tests/test_\w+\.rs$",
                  command=["env", f"PATH={RUST}/bin:/usr/bin:/bin", f"CARGO_HOME={NEW}/cargo", "cargo", "test", "--offline",
                           "--test", "{stem}"], result=r"^test result: (.*?); finished", count=150, back=120),
}
WORKERS = int(os.environ.get("OBS_AUDIT_JOBS", 12))
MIN_FREE_MB = 1200
FIRST = "obs: audit Changed"


def git(repo, *args):
    return sp.run(["git", "-c", "safe.directory=*", "-C", repo, *args], check=True, capture_output=True, text=True).stdout


def wait_for_memory():
    while int(re.search(r"MemAvailable: +(\d+)", open("/proc/meminfo").read())[1]) < MIN_FREE_MB * 1024:
        time.sleep(0.5)


def planted(repo, rid, test):
    """Store the receipt again without one file the command read; returns (id, path)."""
    path = glob.glob(f"{repo}/.git/obs/receipts/*/{rid}.json")[0]
    receipt = json.load(open(path))
    read = [i for i in receipt["inputs"] if i["kind"] == "content" and i["hash"].startswith("100")
            and i["path"] != test and not i["path"].endswith(".gitattributes")]
    if not read:
        return None, None
    gone = random.Random(rid).choice(read)
    # Its own target, so that the control does not count as a failed audit of the real one.
    receipt |= {"inputs": [i for i in receipt["inputs"] if i is not gone], "target": "control " + receipt["target"]}
    text = json.dumps(receipt)
    new = hashlib.sha256(text.encode()).hexdigest()
    with open(f"{os.path.dirname(path)}/{new}.json", "w") as f:
        f.write(text)
    return new, gone["path"]


def compile_python(names):
    """As nobody and without site hooks, so that no code of the packages runs."""
    os.makedirs(PYC, exist_ok=True)
    os.chown(PYC, 65534, 65534)
    python = glob.glob(f"{RTS}/py/cpython-3*-gnu/bin/python3")[0]
    dirs = [d for d in [f"{RTS}/py"] + [f"{RTS}/{n}/.venv/lib" for n in names if n in CORPORA] if os.path.isdir(d)]
    # Not `compileall -j`: its workers ignore the prefix and write into the packages. Some packages
    # ship files that are not valid Python, so the exit code says nothing.
    jobs = [sp.Popen([python, "-I", "-S", "-X", f"pycache_prefix={PYC}", "-m", "compileall", "-qq", d], user=65534, group=65534,
                     extra_groups=[], cwd="/") for d in dirs]
    for job in jobs:
        job.wait()


class Corpus:
    def __init__(self, obs, out, name, count):
        self.obs, self.out, self.name, self.count = obs, out, name, count
        self.__dict__.update({k: v for k, v in CORPORA[name].items() if k != "count"})
        self.flags = [x for d in self.env for x in ("--env", d)] + ["--timeout", "300"]
        state = f"{out}/{name}"
        for d in ("upper", "work", "heads", "logs"):
            os.makedirs(f"{state}/{d}", exist_ok=True)
        self.state = state
        meta = os.stat(self.repo + "/.git")
        os.chown(state + "/upper", meta.st_uid, meta.st_gid)
        sp.run(["mount", "-t", "overlay", "overlay", "-o", f"lowerdir={self.repo}/.git,upperdir={state}/upper,workdir={state}/work",
                self.repo + "/.git"], check=True)
        self.pairs = []
        trees = {}
        for line in git(self.repo, "log", "--format=%H %T", f"-{self.back}", "HEAD").splitlines():
            trees.setdefault(line.split()[1], line.split()[0])
        for commit in trees.values():
            files = git(self.repo, "ls-tree", "-r", "--name-only", commit).split("\n")
            self.pairs += [(commit, f) for f in files if re.match(self.tests, f)]
        random.Random(1).shuffle(self.pairs)

    def run(self, *args, commit=None):
        wait_for_memory()
        cmd = [self.obs, *args]
        if commit:  # `obs record` tests HEAD, and many commits are recorded at once
            head = f"{self.state}/heads/{commit}"
            with open(head, "w") as f:
                f.write(commit + "\n")
            cmd = ["unshare", "-m", "--propagation", "private", "sh", "-c",
                   'mount --bind "$0" .git/HEAD && exec "$@"', head, *cmd]
        r = sp.run(cmd, cwd=self.repo, capture_output=True, text=True, errors="replace")
        return r.returncode, r.stdout, r.stderr

    def results(self, text):
        return " ".join(re.findall(self.result, text, re.M))

    def record(self, commit, test):
        target = f"{test}@{commit[:12]}"
        stem = os.path.splitext(os.path.basename(test))[0]
        command = [a.replace("{stem}", stem).replace("{}", test) for a in self.command]
        code, out, err = self.run("record", "--target", target, *self.flags, "--", *command, commit=commit)
        found = re.search(r"obs: receipt (\w+) (complete|void \(.*\)), (\d+) inputs", err)
        return code, self.results(out + "\n" + err), found, out + err

    def pair(self, commit, test, control):
        row = dict(corpus=self.name, commit=commit, test=test)
        code, counts, found, log = self.record(commit, test)
        if not found:
            return row | dict(outcome="error", why="record: " + log[-300:])
        row |= dict(receipt=found[1], inputs=int(found[3]), exit=code, counts=counts)
        if found[2] != "complete":
            return row | dict(outcome="excluded", why=found[2])
        if code != 0:
            return row | dict(outcome="excluded", why=f"fails at baseline (exit {code})", log=log[-600:])
        if not counts:
            return row | dict(outcome="error", why="no test counts in the output: " + log[-300:])
        receipt = json.load(open(glob.glob(f"{self.repo}/.git/obs/receipts/*/{found[1]}.json")[0]))
        row["evidence"] = hashlib.sha256(json.dumps([test, receipt["inputs"]]).encode()).hexdigest()[:16]
        code, out, err = self.run("audit", found[1], *self.flags)
        row["sizes"] = [[int(n) for n in m] for m in re.findall(r"obs: audit \w+: (\d+) changed, (\d+) hidden, (\d+) added", err)]
        logs = err.split("obs: audit ")
        row["audit_counts"] = [self.results(t) for t in logs if t.startswith(("Changed", "Hidden"))]
        if code == 0 and out.strip() == "same" and row["audit_counts"] == [counts, counts]:
            row["outcome"] = "same"
        else:
            with open(f"{self.state}/logs/{found[1]}", "w") as f:
                f.write(log + "\n===== audit\n" + out + err)
            if code == 0:
                # Same exit code but not the same tests: a miss too, unless they vary by themselves.
                again = [self.record(commit, test)[1] for _ in range(3)]
                row |= dict(outcome="miss", why=f"test counts: {counts} | {row['audit_counts']}")
                if set(again) != {counts}:
                    row |= dict(outcome="flaky", why=f"test counts vary on the same tree: {counts} | {again}")
            elif code == 1 and out.startswith("different"):
                row |= dict(outcome="miss", why=out.strip())
            else:
                why = err.strip().split("\n")[-1]
                row |= dict(outcome="flaky" if "obs: flaky" in why else "error", why=why[-300:])
        if control:
            rid, path = planted(self.repo, found[1], test)
            if rid:
                code, out, err = self.run("audit", rid, *self.flags)
                seen = {0: "missed", 1: "noticed"}.get(code, "error: " + err.strip().split("\n")[-1][-200:])
                counted = [self.results(t) for t in err.split("obs: audit ") if t.startswith(("Changed", "Hidden"))]
                if code == 0 and counted != [counts, counts]:
                    seen = "noticed"
                row["control"] = [path, seen]
        return row


def report(rows, names):
    total = collections.Counter()
    for name in names:
        mine = [r for r in rows if r["corpus"] == name]
        got = collections.Counter(r["outcome"] for r in mine)
        done = [r for r in mine if r["outcome"] in ("same", "miss")]
        total.update(got)
        if not done:
            print(f"{name}: {dict(got)}")
            continue
        middle = lambda values: sorted(values)[len(values) // 2]
        sizes = [middle([r["sizes"][way][i] for r in done if len(r["sizes"]) > way]) for way, i in ((0, 0), (1, 0), (1, 1), (1, 2))]
        print(f"{name}: {len(done)} audits, {got['miss']} misses; {len({r['test'] for r in done})} test files, "
              f"{len({r['commit'] for r in done})} commits, {len({r['evidence'] for r in done})} different input sets; median inputs "
              f"{middle([r['inputs'] for r in done])}, changed {sizes[0]}; hidden run: changed {sizes[1]}, hidden {sizes[2]}, added {sizes[3]}")
        why = collections.Counter(re.sub(r"[:/].*", "", r["why"]) for r in mine if r["outcome"] == "excluded")
        print(f"  not counted: flaky {got['flaky']}, error {got['error']}, excluded {dict(why)}")
        seen = collections.Counter(r["control"][1][:6] for r in mine if "control" in r)
        if seen:
            print(f"  positive control: noticed {seen['notice']} of {sum(seen.values())}" + (f", errors {seen['error:']}" if seen["error:"] else ""))
    for r in rows:
        if r["outcome"] in ("miss", "flaky", "error"):
            print(f"{r['outcome'].upper()} {r['corpus']} {r['test']}@{r['commit'][:12]} {r.get('receipt', '')[:12]}: {r['why'][:300]}")
    controls = [r["control"][1] for r in rows if "control" in r]
    audits = total["same"] + total["miss"]
    print(f"TOTAL: {audits} audits, {total['miss']} misses, {total['flaky']} flaky, {total['error']} errors, "
          f"{total['excluded']} excluded; control noticed {controls.count('noticed')} of {len(controls)}")
    return audits, total


def main():
    obs = os.path.abspath(sys.argv[1])
    build = hashlib.sha256(open(obs, "rb").read() + open(__file__, "rb").read()).hexdigest()[:12]
    out = f"{os.path.abspath(sys.argv[2])}/{build}"
    counts = dict(a.partition("=")[::2] for a in sys.argv[3:]) or dict.fromkeys(CORPORA, "")
    assert os.geteuid() == 0, "run as root"
    if os.environ.get("OBS_AUDIT_INSIDE") != "1":
        os.execvpe("unshare", ["unshare", "-m", "--propagation", "private", sys.executable, *sys.argv], os.environ | {"OBS_AUDIT_INSIDE": "1"})
    os.makedirs(out, exist_ok=True)
    path = out + "/results.jsonl"
    rows = [json.loads(line) for line in open(path)] if os.path.exists(path) else []
    compile_python(counts)
    corpora = [Corpus(obs, out, name, int(n or CORPORA[name]["count"])) for name, n in counts.items()]
    done = {(r["corpus"], r["commit"], r["test"]) for r in rows}
    have = collections.Counter(r["corpus"] for r in rows if r["outcome"] in ("same", "miss"))
    lock, busy, start = threading.Lock(), collections.Counter(), time.time()
    todo = {c.name: iter([(i, p) for i, p in enumerate(c.pairs) if (c.name, *p) not in done]) for c in corpora}

    def work():
        while True:
            with lock:
                # The corpus furthest behind goes next, so that they overlap in time.
                left = [c for c in corpora if have[c.name] + busy[c.name] < c.count and c.name in todo]
                if not left:
                    return
                c = min(left, key=lambda c: (have[c.name] + busy[c.name]) / c.count)
                item = next(todo[c.name], None)
                if item is None:
                    print(f"{c.name}: no pairs left", flush=True)
                    del todo[c.name]
                    continue
                busy[c.name] += 1
            i, (commit, test) = item
            try:
                row = c.pair(commit, test, control=i % 10 == 0)
            except Exception as e:
                row = dict(corpus=c.name, commit=commit, test=test, outcome="error", why=f"{type(e).__name__}: {e}")
            with lock:
                busy[c.name] -= 1
                have[c.name] += row["outcome"] in ("same", "miss")
                rows.append(row)
                with open(path, "a") as f:
                    f.write(json.dumps(row) + "\n")
                if row["outcome"] in ("miss", "flaky", "error"):
                    print(f"{row['outcome']} {c.name} {test}@{commit[:12]}: {row['why'][:300]}", flush=True)
                if len(rows) % 100 == 0:
                    print(f"{time.time() - start:.0f} s: {dict(have)}", flush=True)

    with cf.ThreadPoolExecutor(WORKERS) as ex:
        for f in [ex.submit(work) for _ in range(WORKERS)]:
            f.result()
    audits, total = report(rows, [c.name for c in corpora])
    sys.exit(bool(total["miss"] or total["error"]))


if __name__ == "__main__":
    main()
