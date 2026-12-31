#!/usr/bin/env python3
"""Replay commits with one file held back: does `fox check` name it, and how often is its hint wrong?

For each commit the checkout goes to its parent and takes every file of the commit but one. A hint
that names the file held back is a hit. Then it takes the whole commit: a hint now is a false alarm,
because the author did not change that file. The repository given is modified: pass a copy.

    python3 bench/cochange_replay.py --fox target/release/fox --home SCRATCH --repo COPY --commits 60
"""
import argparse
import json
import os
import random

from affected_replay import Repo


def main():
    p = argparse.ArgumentParser()
    for name in ("--fox", "--home", "--repo"):
        p.add_argument(name, required=True)
    p.add_argument("--commits", type=int, default=60)
    p.add_argument("--head", default="origin/HEAD")
    a = p.parse_args()
    a.fox = os.path.abspath(a.fox)
    repo = Repo(a)
    repo.fox("index", "--no-global", "--quiet")
    rng = random.Random(1)
    held, named, hits, alarms, done, slowest = 0, 0, 0, 0, 0, 0.0
    log = repo.git("log", "--no-merges", "--no-renames", "--name-status", "-z", "--format=%x01%H", "-n", str(a.commits * 4), a.head)
    for entry in log.split("\x01")[1:]:
        fields = [f.strip("\n") for f in entry.split("\0")]
        commit, rest = fields[0], [f for f in fields[1:] if f]
        files = list(zip(rest[::2], rest[1::2]))
        old = [p for s, p in files if s == "M"]
        if done == a.commits:
            break
        if not 2 <= len(files) <= 25 or not old:
            continue
        done += 1
        back = rng.choice(old)

        def hint(files):
            nonlocal slowest
            repo.git("checkout", "-q", "-f", "--detach", f"{commit}^")
            repo.git("clean", "-qfd")
            for status, path in files:
                if status == "D":
                    os.unlink(os.path.join(repo.root, path))
                else:
                    repo.git("checkout", "-q", commit, "--", path)
            repo.git("reset", "-q")
            out, seconds = repo.fox("check", "--base", "HEAD", "--json")
            slowest = max(slowest, seconds)
            return json.loads(out.stdout).get("usual")

        held += 1
        found = hint([f for f in files if f[1] != back])
        named += bool(found)
        hits += bool(found) and found["path"] == back
        alarms += bool(hint(files))
    print(f"{held} commits with one file held back: a hint in {named}, the right file in {hits}")
    print(f"{held} whole commits: a hint, so a false alarm, in {alarms}; slowest check {slowest:.1f} s")


if __name__ == "__main__":
    main()
