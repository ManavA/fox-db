#!/usr/bin/env python3
"""Scale pass on very large repositories: index time, peak memory, store size, query latency,
incremental saves, and byte-level output dumps to prove a change leaves every answer the same.

Every fox run gets an isolated HOME and FOXDB_HOME and `--no-global`. Stdlib only.

  scale.py index    --bin B --repo R --home H [--trace OUT]
  scale.py queries  --db H/fh/fox.db --name NAME --out bench/queries/scale-NAME.toml [--seed 7] [--per-kind 50]
  scale.py latency  --bin B --repo R --home H --queries Q [--warm] [--runs 5]
  scale.py edits    --bin B --repo R --home H --ext .c --n 1 [--rounds 5]
  scale.py dump     --bin B --repo R --home H --queries Q --out DIR
  scale.py diff     A B [--mask time-capped-scan] [--min-queries 200]
"""

import argparse
import json
import os
import random
import re
import signal
import sqlite3
import statistics
import subprocess
import sys
import time
import tomllib
from pathlib import Path

# Capped impact answers are excluded from the verified query count.
MASKS = {
    # `code --rel impact` scans the files naming a symbol up to a size and time cap, so on a busy
    # host the counts and the listed lines vary from run to run.
    "time-capped-scan": re.compile(
        rb"; partial at d1: counted in [0-9]+ of the [0-9]+ files naming it "
        rb"\(the scan stops at a size and time cap\)(?:$|;)", re.MULTILINE
    ),
}


def env_for(home):
    home = Path(home)
    e = dict(os.environ)
    e.pop("FOXDB_TRACE", None)
    e.pop("FOXDB_NO_DAEMON", None)
    e.update(HOME=str(home / "home"), FOXDB_HOME=str(home / "fh"), FOXDB_CLAUDE_PROJECTS=str(home / "no-claude"))
    (home / "home").mkdir(parents=True, exist_ok=True)
    return e


def run_measured(cmd, env, cwd=None, err_path=None):
    """Run `cmd`; return (exit code, stdout, stderr, wall seconds, peak RSS KiB) from wait4's rusage.
    With `err_path`, stderr streams to that file as it is written (progress of a long run)."""
    t0 = time.monotonic()
    err_f = open(err_path, "w") if err_path else subprocess.PIPE
    p = _Popen(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=err_f, text=True)
    out, err = p.communicate()
    wall = time.monotonic() - t0
    if err_path:
        err_f.close()
        err = Path(err_path).read_text()
    return p.returncode, out, err, wall, p.rusage_maxrss


class _Popen(subprocess.Popen):
    """Popen that keeps the child's peak RSS (KiB) from wait4."""

    rusage_maxrss = None

    def _try_wait(self, wait_flags):
        try:
            pid, sts, ru = os.wait4(self.pid, wait_flags)
        except ChildProcessError:
            return (self.pid, 0)
        if pid:
            self.rusage_maxrss = ru.ru_maxrss
        return (pid, sts)


DURATION = re.compile(r"^(.*?) ([0-9.]+)(ns|µs|us|ms|s)$")
UNIT = {"ns": 1e-9, "µs": 1e-6, "us": 1e-6, "ms": 1e-3, "s": 1.0}


def parse_trace(text):
    """Stage seconds from FOXDB_TRACE lines. Stamps in one group are cumulative from the group's
    start, so a stage is its stamp minus the previous one; `total:` lines are already totals.
    So `ts parse+store` comes out as the time after `ts parse`: the store loop, the words write and
    the bulk index build, without parsing."""
    out, last = [], {}
    for line in text.splitlines():
        m = DURATION.match(line.strip())
        if not m:
            continue
        name, secs = m.group(1), float(m.group(2)) * UNIT[m.group(3)]
        if name.startswith("total:"):
            out.append((name, secs))
            continue
        group = name.split(":", 1)[0] if ":" in name else name.split(" ", 1)[0]
        out.append((name, secs - last.get(group, 0.0)))
        last[group] = secs
    return out


def mem_available_kib(meminfo):
    m = re.search(r"^MemAvailable:\s+(\d+) kB", meminfo, re.M)
    return int(m.group(1)) if m else None


def percentiles(per_query_runs):
    """p50 and p95 over the per-query medians (nearest rank)."""
    meds = sorted(statistics.median(r) for r in per_query_runs)
    rank = lambda p: meds[max(0, min(len(meds) - 1, -(-p * len(meds) // 100) - 1))]
    return rank(50), rank(95)


def edit_plan(files, n):
    """Every k-th file of the sorted list: the same picks every time, spread over the tree."""
    files = sorted(files)
    k = max(1, len(files) // n)
    return files[::k][:n]


def probe(ext, rnd, i):
    if ext == ".rs":
        return f"\npub fn fox_scale_probe_{rnd}_{i}() {{}}\n"
    return f"\nint fox_scale_probe_{rnd}_{i}(void) {{ return 0; }}\n"


def query_header(rel, data):
    if rel.parent == Path("q") and rel.stem.isdecimal() and rel.suffix == ".txt":
        header, sep, _ = data.partition(b"\n")
        if sep and header.partition(b" ")[0] in (b"find", b"callers", b"impact") and b" " in header:
            return header
    return b""


def is_masked(rel, data, names):
    return query_header(rel, data).startswith(b"impact ") and any(
        MASKS[name].search(data.partition(b"\n")[2]) for name in names
    )


def diff_dirs(a, b, names=()):
    """First difference between two dump directories as (file, line, a, b), or None; files the named
    masks leave out are skipped (see `MASKS`)."""
    a, b = Path(a), Path(b)
    fa = sorted(p.relative_to(a) for p in a.rglob("*") if p.is_file())
    fb = sorted(p.relative_to(b) for p in b.rglob("*") if p.is_file())
    if fa != fb:
        return ("file list", sorted(set(fa) ^ set(fb))[:5])
    for rel in fa:
        la = (a / rel).read_bytes()
        lb = (b / rel).read_bytes()
        if la == lb:
            continue
        if query_header(rel, la) == query_header(rel, lb) and (
            is_masked(rel, la, names) or is_masked(rel, lb, names)
        ):
            continue
        la, lb = la.splitlines(keepends=True), lb.splitlines(keepends=True)
        i = next((i for i, (x, y) in enumerate(zip(la, lb)) if x != y), min(len(la), len(lb)))
        return (str(rel), i + 1, la[i] if i < len(la) else None, lb[i] if i < len(lb) else None)
    return None


def masked(a, names):
    root = Path(a)
    return sorted(str(p.relative_to(root)) for p in (root / "q").glob("*.txt")
                  if p.is_file() and is_masked(p.relative_to(root), p.read_bytes(), names))


def load_queries(path):
    return tomllib.loads(Path(path).read_text())["q"]


def argv_for(q):
    if q["cat"] == "find":
        return ["find", q["q"], "--budget", "500"]
    return ["code", q["q"], "--rel", q["cat"], "--budget", "500"]


def fox_out(bin_dir, repo, env, q):
    cmd = [str(Path(bin_dir) / "fox"), *argv_for(q)]
    r = subprocess.run(cmd, cwd=repo, env=env, capture_output=True)
    if r.returncode:
        raise RuntimeError(f"{cmd!r} exited {r.returncode}: {r.stderr.decode(errors='replace')}")
    return r.stdout


def cmd_index(a):
    env = env_for(a.home)
    if a.trace:
        env["FOXDB_TRACE"] = "1"
    cmd = [str(Path(a.bin) / "fox"), "index", str(a.repo), "--no-global"]
    load0 = Path("/proc/loadavg").read_text().split()[0]
    avail0 = mem_available_kib(Path("/proc/meminfo").read_text())
    code, out, err, wall, rss = run_measured(cmd, env, err_path=a.trace)
    fh = Path(env["FOXDB_HOME"])
    store = sum(p.stat().st_size for p in fh.glob("fox.db*") if p.is_file())
    du = sum(p.stat().st_size for p in fh.rglob("*") if p.is_file())
    rec = {
        "wall_s": round(wall, 3), "peak_rss_kib": rss, "store_bytes": store, "home_bytes": du,
        "load_before": float(load0), "mem_available_kib_before": avail0, "load_after": float(Path("/proc/loadavg").read_text().split()[0]),
        "summary": out.strip().splitlines()[-1] if out.strip() else "", "exit": code,
        "stages": parse_trace(err) if a.trace else [],
    }
    print(json.dumps(rec))
    return 0 if code == 0 else 1


def build_queries(names, deg, paths, seed, per_kind=50):
    """`per_kind` find, callers and impact queries. At 50 per kind: 20 names, 10 word pairs, 10
    prefixes and 10 file names; callers and impact take a fifth from the top-100 hubs and spread the
    rest over the in-degree ranks."""
    rng = random.Random(seed)
    n_hub = per_kind // 5
    n_word = n_pre = n_file = per_kind // 5
    n_name = per_kind - n_word - n_pre - n_file

    def graph_set(seed_off):
        r = random.Random(seed + seed_off)
        hubs = r.sample(deg[:100], n_hub)
        rest = deg[100:]
        n_spread = per_kind - n_hub
        step = max(1, len(rest) // n_spread)
        spread = [rest[min(len(rest) - 1, i * step + r.randrange(step))] for i in range(n_spread)]
        return [n for n, _ in hubs + spread]

    qs = [{"cat": "find", "q": n} for n in rng.sample(names, n_name)]
    for n in rng.sample(names, n_word):
        words = re.findall(r"[a-z]{3,}", re.sub(r"([a-z])([A-Z])", r"\1 \2", n).lower())
        qs.append({"cat": "find", "q": " ".join(words[:2]) or n})
    for n in rng.sample(names, n_pre):
        qs.append({"cat": "find", "q": n[: max(4, len(n) // 2)]})
    for p in rng.sample(paths, n_file):
        qs.append({"cat": "find", "q": p.rsplit("/", 1)[-1]})
    qs += [{"cat": "callers", "q": n} for n in graph_set(1)]
    qs += [{"cat": "impact", "q": n} for n in graph_set(2)]
    return qs


def cmd_queries(a):
    c = sqlite3.connect(f"file:{a.db}?mode=ro", uri=True)
    names = [r[0] for r in c.execute(
        "SELECT name FROM node WHERE kind='symbol' AND source='treesitter' AND length(name) >= 4 ORDER BY id")]
    deg = c.execute(
        "SELECT n.name, COUNT(*) FROM edge e JOIN node n ON n.id = e.dst WHERE e.source='treesitter' "
        "AND n.kind='symbol' GROUP BY n.name ORDER BY 2 DESC, 1").fetchall()
    paths = [r[0] for r in c.execute("SELECT path FROM ts_file ORDER BY path")]
    qs = build_queries(names, deg, paths, a.seed, a.per_kind)
    lines = [f"# Scale pass query set: built by bench/scale.py queries --seed {a.seed}.", f"name = {json.dumps(a.name)}", ""]
    for q in qs:
        lines += ["[[q]]", f"cat = {json.dumps(q['cat'])}", f"q = {json.dumps(q['q'])}"]
    Path(a.out).write_text("\n".join(lines) + "\n")
    print(f"{len(qs)} queries -> {a.out}")


def start_foxd(bin_dir, env):
    p = subprocess.Popen([str(Path(bin_dir) / "foxd")], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    sock = Path(env["FOXDB_HOME"]) / "foxd.sock"
    for _ in range(100):
        if sock.exists():
            break
        time.sleep(0.1)
    return p


def vm_hwm(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return int(line.split()[1])
    return None


def cmd_latency(a):
    env = env_for(a.home)
    qs = load_queries(a.queries)
    d = None
    if a.warm:
        d = start_foxd(a.bin, env)
    else:
        env["FOXDB_NO_DAEMON"] = "1"
    res = {}
    try:
        if d:
            fox_out(a.bin, a.repo, env, qs[0])
        for cat in ("find", "callers", "impact"):
            runs = []
            for q in (q for q in qs if q["cat"] == cat):
                fox_out(a.bin, a.repo, env, q)
                t = []
                for _ in range(a.runs):
                    t0 = time.perf_counter()
                    fox_out(a.bin, a.repo, env, q)
                    t.append((time.perf_counter() - t0) * 1000)
                runs.append(t)
            p50, p95 = percentiles(runs)
            res[cat] = {"p50_ms": round(p50, 1), "p95_ms": round(p95, 1), "queries": len(runs), "runs": a.runs}
        if d:
            res["foxd_vmhwm_kib"] = vm_hwm(d.pid)
    finally:
        if d:
            d.send_signal(signal.SIGTERM)
            d.wait(timeout=30)
    print(json.dumps(res))


def tree_files(repo, ext):
    r = subprocess.run(["git", "-C", str(repo), "ls-files", f"*{ext}"], capture_output=True, text=True, check=True)
    return r.stdout.split()


def timed_index(a, env):
    t0 = time.perf_counter()
    r = subprocess.run([str(Path(a.bin) / "fox"), "index", str(a.repo), "--no-global"], env=env, capture_output=True, text=True)
    if r.returncode:
        sys.exit(r.stderr)
    return time.perf_counter() - t0


def cmd_edits(a):
    env = env_for(a.home)
    picks = edit_plan(tree_files(a.repo, a.ext), a.n)
    out = {"n": a.n, "edit_s": [], "nochange_s": []}
    for rnd in range(a.rounds):
        time.sleep(3)
        for i, f in enumerate(picks):
            with open(Path(a.repo) / f, "a") as fh:
                fh.write(probe(a.ext, rnd, i))
        time.sleep(3)
        out["edit_s"].append(round(timed_index(a, env), 3))
        out["nochange_s"].append(round(timed_index(a, env), 3))
    if not a.keep:
        subprocess.run(["git", "-C", str(a.repo), "checkout", "--", "."], check=True)
        time.sleep(3)
        timed_index(a, env)
    out["edit_median_s"] = statistics.median(out["edit_s"])
    out["nochange_median_s"] = statistics.median(out["nochange_s"])
    print(json.dumps(out))


def store_dump(db, out):
    c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    loc = {i: f"{p}:{l}:{n}" for i, p, l, n in c.execute(
        "SELECT id, COALESCE(path,''), COALESCE(line,0), name FROM node WHERE kind='symbol'")}
    L = lambda i: loc.get(i, "") if i else ""
    out.mkdir(parents=True, exist_ok=True)
    with open(out / "ids.txt", "w") as f:
        for i, k in c.execute("SELECT id, key FROM node WHERE kind='symbol' ORDER BY id"):
            f.write(f"{i}\t{k}\n")

    def strip_pid(meta):
        m = json.loads(meta) if meta else {}
        if m.get("pid"):
            m["pid"] = L(m["pid"])
        return json.dumps(m, sort_keys=True)

    rows = sorted(f"{p}\t{l}\t{n}\t{k}\t{strip_pid(m)}" for p, l, n, k, m in c.execute(
        "SELECT COALESCE(path,''), COALESCE(line,0), name, kind, meta FROM node WHERE kind='symbol'"))
    (out / "node.txt").write_text("\n".join(rows) + "\n")
    rows = sorted(f"{p}\t{l}\t{n}\t{k}\t{L(d)}\t{amb}\t{L(s)}\t{recv}\t{via}\t{rt}" for p, l, n, k, d, amb, s, recv, via, rt in c.execute(
        "SELECT path, line, name, kind, dst, amb, slot, recv, via, rtype FROM ts_ref"))
    (out / "ts_ref.txt").write_text("\n".join(rows) + "\n")
    rows = sorted(f"{L(s)}\t{L(d)}\t{k}\t{src}\t{conf}" for s, d, k, src, conf in c.execute(
        "SELECT src, dst, kind, source, confidence FROM edge"))
    (out / "edge.txt").write_text("\n".join(rows) + "\n")


def cmd_dump(a):
    env = env_for(a.home)
    env["FOXDB_NO_DAEMON"] = "1"
    out = Path(a.out)
    (out / "q").mkdir(parents=True, exist_ok=True)
    for n, q in enumerate(load_queries(a.queries)):
        header = f"{q['cat']} {json.dumps(q['q'], ensure_ascii=False)}\n".encode()
        (out / "q" / f"{n:03}.txt").write_bytes(header + fox_out(a.bin, a.repo, env, q))
    if not a.queries_only:
        store_dump(Path(env["FOXDB_HOME"]) / "fox.db", out / "store")


def cmd_diff(a):
    d = diff_dirs(a.a, a.b, a.mask)
    if d:
        print("DIFF", d)
        return 1
    n = sum(1 for p in Path(a.a).rglob("*") if p.is_file())
    m = set(masked(a.a, a.mask)) | set(masked(a.b, a.mask))
    root = Path(a.a)
    headers = {
        query_header(p.relative_to(root), p.read_bytes())
        for p in (root / "q").glob("*.txt")
        if p.is_file() and str(p.relative_to(root)) not in m
    } - {b""}
    print(f"identical: {n - len(m)} of {n} files; {len(headers)} distinct queries; masked: {', '.join(sorted(m)) or 'none'}")
    if len(headers) < a.min_queries:
        print(f"need at least {a.min_queries} distinct unmasked queries")
        return 1
    return 0


def parser():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("index")
    s.add_argument("--bin", required=True); s.add_argument("--repo", required=True); s.add_argument("--home", required=True)
    s.add_argument("--trace")
    s = sub.add_parser("queries")
    s.add_argument("--db", required=True); s.add_argument("--name", required=True); s.add_argument("--out", required=True)
    s.add_argument("--seed", type=int, default=7)
    s.add_argument("--per-kind", type=int, default=50, help="queries of each kind; 70 gives the 210 an equality check needs")
    s = sub.add_parser("latency")
    s.add_argument("--bin", required=True); s.add_argument("--repo", required=True); s.add_argument("--home", required=True)
    s.add_argument("--queries", required=True); s.add_argument("--warm", action="store_true"); s.add_argument("--runs", type=int, default=5)
    s = sub.add_parser("edits")
    s.add_argument("--bin", required=True); s.add_argument("--repo", required=True); s.add_argument("--home", required=True)
    s.add_argument("--ext", required=True); s.add_argument("--n", type=int, required=True); s.add_argument("--rounds", type=int, default=5)
    s.add_argument("--keep", action="store_true", help="leave the edits in place (for an equality dump)")
    s = sub.add_parser("dump")
    s.add_argument("--bin", required=True); s.add_argument("--repo", required=True); s.add_argument("--home", required=True)
    s.add_argument("--queries", required=True); s.add_argument("--out", required=True); s.add_argument("--queries-only", action="store_true")
    s = sub.add_parser("diff")
    s.add_argument("a"); s.add_argument("b"); s.add_argument("--mask", action="append", default=[], choices=sorted(MASKS))
    s.add_argument("--min-queries", type=int, default=0, help="require this many distinct unmasked query answers")
    return ap


def main():
    a = parser().parse_args()
    return {"index": cmd_index, "queries": cmd_queries, "latency": cmd_latency, "edits": cmd_edits,
            "dump": cmd_dump, "diff": cmd_diff}[a.cmd](a) or 0


if __name__ == "__main__":
    sys.exit(main())
