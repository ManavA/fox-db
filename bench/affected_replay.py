#!/usr/bin/env python3
"""Replay commits that changed code and a test: does `fox tests` list that test before it changed?

For each commit the checkout goes to its parent, takes only the files of the commit that are not
tests, and asks `fox tests diff`. The tests the commit changed are the answer to find. The
repository given is modified: pass a copy.

    python3 bench/affected_replay.py --fox target/release/fox --home SCRATCH --repo COPY --out rows.jsonl
"""
import argparse
import json
import os
import re
import subprocess
import time

CODE = {".rs", ".go", ".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"}
START = {
    "rs": re.compile(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)"),
    "go": re.compile(r"^func\s+(Test\w*)\("),
    "py": re.compile(r"^\s*(?:async\s+)?def\s+(test\w*)\("),
    "js": re.compile(r"^\s*(?:it|test)(?:\.\w+(?:\([^)]*\))?)*\s*\("),
}


def language(path):
    ext = os.path.splitext(path)[1]
    if ext not in CODE:
        return None
    return {".rs": "rs", ".go": "go", ".py": "py"}.get(ext, "js")


def is_test(path):
    name = os.path.basename(path)
    stem = name.rsplit(".", 1)[0]
    kind = language(path)
    if kind == "rs":
        return "tests/" in path or stem in ("tests", "test") or stem.endswith(("_test", "_tests"))
    if kind == "go":
        return stem.endswith("_test")
    if kind == "py":
        return stem.startswith("test_") or stem.endswith("_test")
    if kind == "js":
        return bool(re.search(r"\.(test|spec)$", stem)) or "__tests__/" in path
    return False


def starts(text, kind):
    """The lines where a test starts, one-based."""
    lines = text.splitlines()
    out = []
    for i, line in enumerate(lines):
        if not START[kind].match(line):
            continue
        if kind == "rs":
            above = i - 1
            marked = False
            while above >= 0 and lines[above].lstrip().startswith(("#[", "//")):
                marked |= bool(re.search(r"#\[(\w+::)*(test|rstest|test_case)\b", lines[above]))
                above -= 1
            if not marked:
                continue
        out.append(i + 1)
    return out


class Repo:
    def __init__(self, a):
        self.a = a
        self.root = os.path.abspath(a.repo)
        self.env = dict(os.environ, HOME=a.home, FOXDB_HOME=os.path.join(a.home, "fox"), FOXDB_NO_DAEMON="1", FOXDB_NO_GLOBAL="1")

    def git(self, *args):
        out = subprocess.run(["git", "-C", self.root, *args], capture_output=True)
        if out.returncode:
            raise RuntimeError(out.stderr.decode(errors="replace"))
        return out.stdout.decode(errors="replace")

    def fox(self, *args):
        t = time.monotonic()
        out = subprocess.run([self.a.fox, *args], cwd=self.root, env=self.env, capture_output=True)
        return out, time.monotonic() - t

    def candidates(self):
        log = self.git("log", "--no-merges", "--no-renames", "--name-status", "-z", "--format=%x01%H", "-n", str(self.a.scan), self.a.head)
        for entry in log.split("\x01")[1:]:
            fields = [f.strip("\n") for f in entry.split("\0")]
            commit, rest = fields[0], [f for f in fields[1:] if f]
            files = list(zip(rest[::2], rest[1::2]))
            if not files or len(files) > self.a.max_files:
                continue
            tests = [p for s, p in files if s == "M" and is_test(p)]
            code = [(s, p) for s, p in files if language(p) and not is_test(p)]
            if tests and code:
                yield commit, files, tests

    def changed_tests(self, commit, path):
        """The tests of the parent whose lines the commit changed."""
        begin = starts(self.git("show", f"{commit}^:{path}"), language(path))
        found = set()
        patch = self.git("diff", "-U0", "--no-renames", f"{commit}^", commit, "--", path)
        for first, count in re.findall(r"^@@ -(\d+)(?:,(\d+))? ", patch, re.M):
            for line in range(int(first), int(first) + int(count or 1)):
                before = [s for s in begin if s <= line]
                if before:
                    found.add((path, before[-1]))
        return found

    def suite(self):
        total = 0
        for path in self.git("ls-files", "-z").split("\0"):
            kind = language(path)
            if not kind or kind != "rs" and not is_test(path):
                continue
            try:
                with open(os.path.join(self.root, path), encoding="utf-8", errors="replace") as f:
                    total += len(starts(f.read(), kind))
            except OSError:
                pass
        return total


def rank(rows, wanted):
    return next((i for i, row in enumerate(rows, 1) if wanted(row)), None)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--fox", required=True)
    p.add_argument("--home", required=True)
    p.add_argument("--repo", required=True)
    p.add_argument("--commits", type=int, default=60)
    p.add_argument("--scan", type=int, default=3000)
    p.add_argument("--max-files", type=int, default=20)
    p.add_argument("--head", default="origin/HEAD", help="the newest commit to look at")
    p.add_argument("--out", required=True)
    a = p.parse_args()
    a.fox = os.path.abspath(a.fox)
    repo = Repo(a)
    done = 0
    with open(a.out, "w", encoding="utf-8") as out:
        for commit, files, tests in repo.candidates():
            if done == a.commits:
                break
            repo.git("checkout", "-q", "-f", "--detach", f"{commit}^")
            repo.git("clean", "-qfd")
            repo.fox("index", "--no-global", "--quiet")
            for status, path in files:
                if is_test(path):
                    continue
                if status == "D":
                    os.unlink(os.path.join(repo.root, path))
                else:
                    repo.git("checkout", "-q", commit, "--", path)
            repo.git("reset", "-q")
            answer, seconds = repo.fox("tests", "diff", "--base", "HEAD", "--wide", "--json")
            if answer.returncode:
                print("skipped", commit[:10], answer.stderr.decode(errors="replace").strip()[:200], flush=True)
                continue
            v = json.loads(answer.stdout)
            rows = v["tests"]
            changed = set().union(*(repo.changed_tests(commit, t) for t in tests))
            wider, everything = v["wider"], v["full_run"]["needed"]
            unsure = bool(wider["why"] if wider else v["full_run"]["why"])
            places = [(r["path"], r["line"]) for r in rows]
            row = {
                "commit": commit,
                "suite": repo.suite(),
                "selected": len(rows),
                "file_rank": rank(rows, lambda r: r["path"] in tests),
                "tests_changed": len(changed),
                "tests_found": len(changed & set(places)),
                "test_rank": rank(places, lambda place: place in changed) if changed else None,
                "full": v.get("full_run", {}).get("needed"),
                "why": v.get("full_run", {}).get("why"),
                "unsure": unsure,
                "wider": len(wider["files"]) if wider else None,
                "of": wider["of"] if wider else None,
                "chosen": len({r["path"] for r in rows}),
                "wider_holds": everything or any(t in wider["files"] for t in tests),
                "notes": v["coverage"]["notes"],
                "uncovered": v["uncovered"],
                "seconds": round(seconds, 2),
                "files": [p for _, p in files],
                "tests": tests,
                "top": [[r["path"], r["line"], r["certainty"], r.get("distance")] for r in rows[:400]],
                "changed": sorted(changed),
            }
            out.write(json.dumps(row) + "\n")
            out.flush()
            done += 1
    report(a.out)


def report(path):
    with open(path, encoding="utf-8") as f:
        rows = [json.loads(line) for line in f]
    if not rows:
        print("no commits")
        return

    def share(hits, of):
        return f"{hits}/{of} ({100 * hits / of:.0f}%)" if of else "0/0"

    for name, key, of in (("test file", "file_rank", rows), ("changed test", "test_rank", [r for r in rows if r["tests_changed"]])):
        first, twenty, every = (share(sum(1 for r in of if r[key] and r[key] <= n), len(of)) for n in (5, 20, 10**9))
        print(f"{name}: first 5 {first}, first 20 {twenty}, all {every}")
    left = sorted(1 - min(1, r["selected"] / r["suite"]) for r in rows if r["suite"])
    print(f"left out of the suite: median {100 * left[len(left) // 2]:.1f}%, mean {100 * sum(left) / len(left):.1f}%")
    trusted = [r for r in rows if not r["unsure"]]
    limited = [r for r in rows if r["unsure"] and not r["full"]]
    print(f"no doubt: {share(len(trusted), len(rows))}; test file listed there: {share(sum(1 for r in trusted if r['file_rank']), len(trusted))}")
    print(f"doubt with a limit: {share(len(limited), len(rows))}, run all: {share(sum(1 for r in rows if r['unsure'] and r['full']), len(rows))}")
    print(f"test file in the wider set: {share(sum(1 for r in rows if r['wider_holds']), len(rows))}")
    most = max(r["of"] or 1 for r in rows)
    kept = sorted(r["wider"] / r["of"] if r["wider"] is not None else 1 for r in rows)
    print(f"wider set, share of the {most} test files: median {100 * kept[len(kept) // 2]:.0f}%, mean {100 * sum(kept) / len(kept):.0f}%")
    followed = [1 if r["full"] else (r["wider"] if r["unsure"] else r["chosen"]) / r["of"] for r in rows]
    followed.sort()
    print(f"when the advice is followed: median {100 * followed[len(followed) // 2]:.0f}%, mean {100 * sum(followed) / len(followed):.0f}%")
    times = sorted(r["seconds"] for r in rows)
    print(f"seconds: median {times[len(times) // 2]}, slowest {times[-1]}; commits {len(rows)}, suite {rows[0]['suite']} tests")


if __name__ == "__main__":
    main()
