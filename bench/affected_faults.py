#!/usr/bin/env python3
"""Plant faults in a repository: do the tests `fox tests` selects catch what the full suite catches?

A fault is one changed operator, constant or condition inside a function that is not a test. The
repository given is modified and restored: pass a copy whose suite runs offline.

    python3 bench/affected_faults.py --fox target/release/fox --home SCRATCH --repo COPY \\
        --source sphinx --runner pytest --full "pytest -q" --faults 30 --out rows.jsonl
"""
import argparse
import json
import os
import random
import re
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET

from affected_replay import is_test, language

SWAPS = [
    (r"(?<![=!<>])==(?!=)", "!="), (r"!=(?!=)", "=="), (r"===", "!=="), (r"!==", "==="),
    (r" < ", " >= "), (r" > ", " <= "), (r" <= ", " > "), (r" >= ", " < "), (r" \+ ", " - "),
    (r"\band\b", "or"), (r"&&", "||"), (r"\|\|", "&&"), (r"\bTrue\b", "False"), (r"\bFalse\b", "True"),
    (r"\btrue\b", "false"), (r"\bfalse\b", "true"), (r"\bif not ", "if "), (r"\bif \(!", "if ("), (r"\breturn (?=[\w(\[])", None),
]


def inside(lines, i, kind):
    """Only lines within an indented body."""
    line = lines[i]
    bare = line.strip()
    if not bare or line[0] not in " \t" or bare.startswith(("#", "//", "*", "/*", "import ", "from ", '"', "'", "assert", "type ", "export type")):
        return False
    return kind != "js" or not re.search(r"^\s*\w+\??:\s*\w+[;,]?$", line)


def mutate(text, kind, rng):
    lines = text.split("\n")
    options = []
    docstring = False
    for i, line in enumerate(lines):
        if kind == "py":
            quotes = line.count('"""')
            if docstring or quotes:
                docstring ^= quotes % 2 == 1
                continue
        if not inside(lines, i, kind):
            continue
        for old, new in SWAPS:
            for found in re.finditer(old, line):
                options.append((i, found, new))
    if not options:
        return None
    i, found, new = rng.choice(options)
    line = lines[i]
    if new is None:
        nothing = "None" if kind == "py" else "undefined as never"
        changed = line[: found.start()] + f"return {nothing}" + (";" if line.rstrip().endswith(";") else "")
        if line.rstrip().endswith(("(", "{", "[", ",", "\\")):
            return None
    else:
        changed = line[: found.start()] + new + line[found.end():]
    lines[i] = changed
    return "\n".join(lines), i + 1, line.strip(), changed.strip()


def sandbox(*writable):
    """A fault can turn a cleanup into a deletion of something else, so a suite only ever runs in
    here: the disk is read-only except for the copy, with no network and no other processes."""
    argv = ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--tmpfs", "/run"]
    for path in writable:
        argv += ["--bind", path, path]
    return [*argv, "--unshare-all", "--die-with-parent", "--new-session"]


class Suite:
    def __init__(self, a, env):
        self.a, self.root = a, os.path.abspath(a.repo)
        self.reports = os.path.join(os.path.abspath(a.home), "reports")
        os.makedirs(self.reports, exist_ok=True)
        self.env = dict(env, HOME=self.reports)

    def one(self, argv, cwd):
        """Failed test ids, how many ran, and the seconds, without the wait for a free slot."""
        report = tempfile.mktemp(suffix=".xml", dir=self.reports)
        argv = [*argv, *([f"--junitxml={report}", "-o", "junit_family=xunit1"] if self.a.runner == "pytest" else ["--reporter=junit", f"--outputFile={report}"])]
        timed = ["bash", "-c", 'begun=$EPOCHREALTIME; "$@" >/dev/null 2>&1; echo "$begun $EPOCHREALTIME" > "$0"', report + ".time", *argv]
        inside = sandbox(self.root, self.reports)
        subprocess.run([*self.a.wrap.split(), *inside, *timed], cwd=os.path.join(self.root, cwd), env=self.env, capture_output=True, check=False)
        with open(report + ".time", encoding="utf-8") as f:
            begun, end = map(float, f.read().split())
        os.unlink(report + ".time")
        try:
            root = ET.parse(report).getroot()
        except (OSError, ET.ParseError):
            return {"<the run broke>"}, 0, end - begun
        os.unlink(report)
        cases = [c for c in root.iter("testcase") if c.find("skipped") is None]
        failed = {f"{c.get('file') or c.get('classname') or ''}::{c.get('name', '')}" for c in cases if c.find("failure") is not None or c.find("error") is not None}
        return failed, len(cases), end - begun

    def full(self):
        return self.one(self.a.full.split(), self.a.package)

    def selected(self, commands):
        """The commands Fox gives, for the package whose suite is the measure."""
        failed, count, seconds = set(), 0, 0.0
        for command in commands:
            if os.path.normpath(command["cwd"]) == os.path.normpath(self.a.package or "."):
                more = self.one(command["argv"], command["cwd"])
                failed, count, seconds = failed | more[0], count + more[1], seconds + more[2]
        return failed, count, seconds


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--fox", required=True)
    p.add_argument("--home", required=True)
    p.add_argument("--repo", required=True)
    p.add_argument("--package", default="", help="directory the runner starts in")
    p.add_argument("--source", required=True, help="where faults go")
    p.add_argument("--runner", choices=["pytest", "vitest"], required=True)
    p.add_argument("--full", required=True, help="the command for the full suite")
    p.add_argument("--faults", type=int, default=30)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--start", type=int, default=0, help="skip this many faults, to share the work between copies")
    p.add_argument("--wrap", default="", help="a command that starts the sandbox, for limits")
    p.add_argument("--out", required=True)
    a = p.parse_args()
    root = os.path.abspath(a.repo)
    env = dict(os.environ, PYTHONPATH=root, CI="true")
    fox_env = dict(os.environ, HOME=a.home, FOXDB_HOME=os.path.join(a.home, "fox"), FOXDB_NO_DAEMON="1", FOXDB_NO_GLOBAL="1")
    git = lambda *args: subprocess.run(["git", "-C", root, *args], capture_output=True, text=True, check=True).stdout
    git("checkout", "-q", "-f")
    files = [f for f in git("ls-files", "--", a.source).splitlines() if language(f) and not is_test(f) and not f.endswith(".d.ts")]
    rng = random.Random(a.seed)
    subprocess.run([a.fox, "index", "--no-global", "--quiet"], cwd=root, env=fox_env, capture_output=True)
    suite = Suite(a, env)
    # A test that fails without a fault says nothing; two runs also drop most unsteady ones.
    broken = suite.full()[0] | suite.full()[0]
    git("checkout", "-q", "-f")
    print("fails without a fault:", len(broken), flush=True)
    done = 0
    with open(a.out, "w", encoding="utf-8") as out:
        while done < a.start + a.faults:
            path = rng.choice(files)
            with open(os.path.join(root, path), encoding="utf-8") as f:
                before = f.read()
            fault = mutate(before, language(path), rng)
            if fault is None:
                continue
            done += 1
            if done <= a.start:
                continue
            text, line, old, new = fault
            with open(os.path.join(root, path), "w", encoding="utf-8") as f:
                f.write(text)
            begun = time.monotonic()
            answer = subprocess.run([a.fox, "tests", "diff", "--base", "HEAD", "--json"], cwd=root, env=fox_env, capture_output=True, text=True)
            choose = time.monotonic() - begun
            v = json.loads(answer.stdout)
            names = v["tests"]
            chosen = suite.selected(v["commands"])
            full = suite.full()
            with open(os.path.join(root, path), "w", encoding="utf-8") as f:
                f.write(before)
            row = {
                "path": path, "line": line, "old": old, "new": new,
                "selected": len(names), "ran": chosen[1], "suite": full[1],
                "caught": sorted(chosen[0] - broken)[:20], "full": sorted(full[0] - broken)[:20], "full_failures": len(full[0] - broken),
                "run_all": v.get("full_run", {}).get("needed"), "why": v.get("full_run", {}).get("why"),
                "choose": round(choose, 2), "selected_seconds": round(chosen[2], 1), "full_seconds": round(full[2], 1),
            }
            out.write(json.dumps(row) + "\n")
            out.flush()
            print(done, path, line, "full", row["full_failures"], "caught", len(row["caught"]), "of", len(names), "selected; run all:", row["run_all"], flush=True)
    report([a.out])


def report(paths):
    rows = []
    for path in paths:
        with open(path, encoding="utf-8") as f:
            rows += [json.loads(line) for line in f]
    real = [r for r in rows if r["full"]]
    caught = [r for r in real if r["caught"]]
    missed = [r for r in real if not r["caught"]]
    trusted = [r for r in real if not r["run_all"]]
    print(f"faults {len(rows)}, caught by the full suite {len(real)}, by the selected tests {len(caught)}")
    print(f"missed: {len(missed)}, of those with a call to run all: {sum(1 for r in missed if r['run_all'])}")
    print(f"no call to run all: {len(trusted)} faults, {sum(1 for r in trusted if r['caught'])} caught")
    spent = sum(r["choose"] + r["selected_seconds"] for r in rows)
    whole = sum(r["full_seconds"] for r in rows)
    print(f"seconds: selected {spent:.0f}, full {whole:.0f}, saved {100 * (1 - spent / whole):.0f}%")
    followed = sum(r["choose"] + (r["full_seconds"] if r["run_all"] else r["selected_seconds"]) for r in rows)
    print(f"seconds when the call to run all is followed: {followed:.0f}, saved {100 * (1 - followed / whole):.0f}%")


if __name__ == "__main__":
    import sys

    if len(sys.argv) > 2 and sys.argv[1] == "report":
        report(sys.argv[2:])
    else:
        main()
