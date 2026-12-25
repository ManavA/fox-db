#!/usr/bin/env python3
"""Score `fox find --kind recall` (the CLI form of `fox_memory op=recall`) on a question file.

Usage: recall_eval.py --fox BIN --store DIR --repo DIR --questions FILE [--budget N] [--out FILE.jsonl]
(example question file: bench/recall_questions.example.json)

The question file is a JSON list of {"id", "q", "sid", "fact": [substrings]}: `sid` is a substring of
the id or transcript path of the session that holds the answer, `fact` the words the answer must contain (all, any case).
Per question it records: rank of the first row from the expected session, whether every fact word
is in the answer, the evidence handles printed in `[...]` and how many of them `fox code` reads,
the answer's tokens (o200k_base via tiktoken when installed, else bytes/4) and wall-clock latency.
The store must already hold the sessions (`fox ingest sessions`); it is opened read-only.
"""

import argparse
import json
import os
import re
import sqlite3
import statistics
import subprocess
import time

HEAD = re.compile(r"^~?([a-z]):([0-9a-f]+)\b")


def tokenizer():
    try:
        import tiktoken

        enc = tiktoken.get_encoding("o200k_base")
        return "o200k_base", lambda s: len(enc.encode(s))
    except ImportError:
        return "bytes/4", lambda s: (len(s.encode()) + 3) // 4


def run(fox, env, repo, args):
    t0 = time.perf_counter()
    p = subprocess.run([fox, *args], cwd=repo, env=env, capture_output=True, text=True)
    return p.returncode, p.stdout, (time.perf_counter() - t0) * 1000


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fox", required=True)
    ap.add_argument("--store", required=True)
    ap.add_argument("--repo", required=True)
    ap.add_argument("--questions", required=True)
    ap.add_argument("--budget", type=int, default=500)
    ap.add_argument("--out")
    a = ap.parse_args()
    env = dict(os.environ, FOXDB_HOME=a.store, FOXDB_NO_DAEMON="1")
    db = sqlite3.connect(f"file:{os.path.join(a.store, 'fox.db')}?mode=ro", uri=True)
    sid_of = lambda i: (db.execute("SELECT path || ' ' || json_extract(meta, '$.sid') FROM node WHERE id = ? AND kind = 'session'", (i,)).fetchone() or [None])[0]
    tok_name, count = tokenizer()
    rows = []
    for q in json.load(open(a.questions)):
        code, out, ms = run(a.fox, env, a.repo, ["find", q["q"], "--kind", "recall", "--budget", str(a.budget)])
        heads = [m for m in (HEAD.match(l) for l in out.splitlines()) if m]
        rank = next((i + 1 for i, m in enumerate(heads) if m[1] == "x" and q["sid"] in (sid_of(int(m[2], 16)) or "")), None)
        cited = [h.split()[0] for l in out.splitlines() for b in re.findall(r"\[([^\]]*)\]\s*$", l) for h in b.split(", ") if HEAD.match(h)]
        ok = sum(1 for h in cited if run(a.fox, env, a.repo, ["code", h, "--budget", "40"])[0] == 0)
        rows.append({"id": q["id"], "code": code, "rank": rank, "fact": all(f.lower() in out.lower() for f in q["fact"]),
                     "tokens": count(out), "ms": round(ms, 1), "cited": len(cited), "cited_ok": ok})
    if a.out:
        with open(a.out, "w") as f:
            f.writelines(json.dumps(r) + "\n" for r in rows)
    n = len(rows)
    cited = sum(r["cited"] for r in rows)
    print(json.dumps({
        "questions": n,
        "tokenizer": tok_name,
        "top1": sum(1 for r in rows if r["rank"] == 1),
        "top3": sum(1 for r in rows if r["rank"] and r["rank"] <= 3),
        "fact": sum(1 for r in rows if r["fact"]),
        "median_tokens": statistics.median(r["tokens"] for r in rows) if rows else 0,
        "median_ms": statistics.median(r["ms"] for r in rows) if rows else 0,
        "cited": cited,
        "cited_resolve": sum(r["cited_ok"] for r in rows),
        "errors": sum(1 for r in rows if r["code"] != 0),
    }))


if __name__ == "__main__":
    main()
