#!/usr/bin/env python3
"""How many test files does `obs gate` run before it finds that a change fails? Compares two builds of
obs, such as one that runs targets in the listed order and one that starts with recent failures.

Run as root:  python3 scripts/correctness-order.py OBS_BEFORE OBS_AFTER RESULTS_DIR [otel|click] ...

Twenty planted faults (other ones than in correctness-replay.py), one after the other. Each is
submitted, and then once more, still broken: an agent whose fix did not help. There are no runners,
so the gate runs one file at a time and the count is exact. Run it again to continue."""
import concurrent.futures as cf, importlib.util, os, statistics, sys

spec = importlib.util.spec_from_file_location("replay", os.path.dirname(os.path.abspath(__file__)) + "/correctness-replay.py")
replay = importlib.util.module_from_spec(spec)
spec.loader.exec_module(replay)
FAULTS = range(100, 120)


class Order(replay.Replay):
    def again(self, commit, path):
        """The same change with one more line in the same file."""
        git = self.git
        blob = git("hash-object", "-w", "--stdin", input=git("show", f"{commit}:{path}") + "\n# second try\n")
        lines, folder = f"100644 blob {blob}\t{os.path.basename(path)}\n", os.path.dirname(path)
        while True:  # rebuild the trees above it
            old = git("ls-tree", f"{commit}:{folder}" if folder else commit)
            name = lines.rstrip("\n").split("\t")[1]
            tree = git("mktree", input="".join(line + "\n" for line in old.split("\n") if line.split("\t")[1] != name) + lines)
            if not folder:
                return git("commit-tree", tree, "-p", self.commits[-1], "-m", "second try")
            lines, folder = f"040000 tree {tree}\t{os.path.basename(folder)}\n", os.path.dirname(folder)

    def warm(self):
        if not self.row("warm", ""):
            with self.runners("gate"):
                self.save("warm", "", **self.full("gate", self.commits[-1], []))

    def measure(self):
        without = set(self.row("warm", "")["failed"])
        with self.runners("gate", 0):
            self.running = self.gate("gate", without)
            for n in FAULTS:
                commit, path, function = self.fault(n)
                for step in ("first", "second"):
                    if not self.row(step, n):
                        self.reset_main()
                        row = self.save(step, n, path=path, function=function, **self.submit(commit))
                        print(f"{self.name} {os.path.basename(self.obs)} {n} {step} {path} {function}: {len(set(row['runs']))} files, {row['result'][:80]}", flush=True)
                    if self.row(step, n)["result"] == "merged":
                        break
                    commit = self.again(commit, path)
            self.reset_main()
            self.end([self.running])
        return {(r["key"], r["step"]): (len(set(r["runs"])), r["result"] == "merged") for r in self.rows if r["step"] in ("first", "second")}


def main():
    before, after, out, *names = sys.argv[1:]
    for name in names or ["click", "otel"]:
        builds = [Order(os.path.abspath(obs), os.path.abspath(out), name) for obs in (before, after)]
        for build in builds:
            build.warm()
        with cf.ThreadPoolExecutor() as ex:  # a count, not a time, so they can share the machine
            a, b = ex.map(Order.measure, builds)
        differ = [k for k in a.keys() | b.keys() if (k in a) != (k in b) or a[k][1] != b[k][1]]
        assert not differ, f"the two disagree on {differ}"
        failing = sorted(k for k in a if not a[k][1])
        print(f"== {name}: {len(FAULTS)} faults, {sum(k[1] == 'first' for k in failing)} make a test fail; test files run until the rejection, before and after")
        for what, keys in (("first try", [k for k in failing if k[1] == "first"]), ("second try", [k for k in failing if k[1] == "second"]), ("all", failing)):
            x, y = [a[k][0] for k in keys], [b[k][0] for k in keys]
            print(f"{what}: {len(keys)} changes, mean {statistics.mean(x):.1f} -> {statistics.mean(y):.1f}, median {statistics.median(x)} -> {statistics.median(y)}, "
                  f"fewer {sum(j < i for i, j in zip(x, y))}, same {sum(i == j for i, j in zip(x, y))}, more {sum(j > i for i, j in zip(x, y))}")


if __name__ == "__main__":
    main()
