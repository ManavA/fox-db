#!/usr/bin/env python3
"""Run the two graph CLIs against existing compiler-oracle gold, without a model."""

import argparse
from collections import Counter
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import random
import re
from statistics import median
import subprocess
import sys
import time
import tomllib

from large_oracle import generic_suffix, task_digest
from oracle.foxcli import CUT, OUTLINE, parse_graph

GITNEXUS_NON_FUZZY = 0.80
LEGACY_GITNEXUS_CONFIDENCE = 0.90
LARGE_SPEC = Path(__file__).with_name("large_repos.toml")
IMPL = re.compile(r"^(?:unsafe )?impl\b.*?  (\S+):(\d+)-(\d+)  (certain|guess)$")


def load(path):
    return json.loads(path.read_text())


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def leaf(name):
    return name.rsplit(".", 1)[-1].rsplit("::", 1)[-1]


def function(path, name):
    return path, leaf(name)


def gold_functions(rows):
    full = {(row["path"], row["func"]) for row in rows}
    projected = {function(*row) for row in full}
    if len(projected) != len(full):
        raise ValueError("gold functions collide after dropping receiver qualifiers")
    return projected


def tasks_for(name, directory, revision):
    """Read the existing small-oracle JSON or the large suite's set gold."""
    if (directory / "oracle.json").exists():
        oracle = load(directory / "oracle.json")
        if revision != oracle["meta"]["commit"]:
            raise ValueError(f"{name}: oracle revision differs from checkout")
        scope = set(load(directory / "scope.json")["files"])
        tasks = []
        for target in oracle["targets"]:
            for kind, site in (("callers", "call"), ("stores", "store")):
                gold = gold_functions(row for row in target["sites"] if row["kind"] == site)
                if gold:
                    tasks.append((f"{kind}-{target['name']}", kind, target, gold))
        for target in oracle["impacts"]:
            tasks.append((f"impact2-{target['name']}", "impact2", target,
                          gold_functions(target["hops"])))
        return tasks, scope

    spec = tomllib.loads(LARGE_SPEC.read_text())
    if revision != spec["repos"][name]["revision"]:
        raise ValueError(f"{name}: large-suite revision differs from checkout")
    tasks = []
    for task in spec["task"]:
        if task["repo"] != name:
            continue
        key = task["id"]
        if task["kind"] == "edit" or "seed_crate" in task:
            kind = "edit" if task["kind"] == "edit" else "cargo-impact"
            tasks.append((key, kind, {}, None))
            continue
        # The checked-in large oracle writes individual files. It can also be run
        # for just its retrieval probes, which write a combined probes.json.
        individual = directory / f"{key}.json"
        expected_digest = task_digest(task, spec["repos"][name])
        if individual.exists():
            artifact = load(individual)
            if artifact.get("task_sha256") != expected_digest:
                raise ValueError(f"{name}: stale compiler gold for {key}")
        elif (directory / "probes.json").exists():
            artifact = load(directory / "probes.json")[key]
            if artifact.get("task_sha256", expected_digest) != expected_digest:
                raise ValueError(f"{name}: stale compiler gold for {key}")
        else:
            artifact = None
        kind = {"call": "call-sites", "impl": "impl-sites"}[task["probe"]]
        tasks.append((key, kind, task, set(artifact["items"]) if artifact is not None else None))
    return tasks, None


class Commands:
    def __init__(self, executable, root, env):
        self.executable = executable
        self.root = root
        self.env = env
        self.raw = []

    def run(self, *args):
        start = time.perf_counter()
        proc = subprocess.run([self.executable, *args], cwd=self.root, env=self.env,
                              capture_output=True, text=True, errors="replace", timeout=1800)
        self.raw.append({"args": args, "stdout": proc.stdout, "stderr": proc.stderr,
                         "status": proc.returncode, "seconds": time.perf_counter() - start})
        if proc.returncode:
            raise RuntimeError(f"command exited with status {proc.returncode}")
        return proc.stdout


def fox_code(cmd, target, relation):
    pages, cursor = [], None
    while True:
        offset = ("--cursor", cursor) if cursor else ()
        page = cmd.run("code", target, "--rel", relation, "--budget", "4000", *offset)
        cut = CUT.search(page)
        pages.append(page[:cut.start()] if cut else page)
        if not cut:
            return "".join(pages)
        if cursor and int(cut[1]) <= int(cursor):
            raise ValueError("fox cursor did not advance")
        cursor = cut[1]


def cypher(cmd, statement):
    out = json.loads(cmd.run("cypher", "--repo", cmd.root.name, statement))
    if out == []:
        return []
    if not isinstance(out, dict) or "markdown" not in out:
        raise ValueError(f"unexpected Cypher response: {out!r}")
    header, _, *data = out["markdown"].splitlines()

    def cells(line):
        return [cell.strip() for cell in line.strip("|").split("|")]

    keys = cells(header)
    rows = [dict(zip(keys, cells(line), strict=True)) for line in data]
    if len(rows) != out["row_count"]:
        raise ValueError("Cypher row count differs from table")
    return rows


def locate_decl(root, target):
    if "declaration" not in target:
        return target["path"], target["line"], target["bare"]
    path = target["anchor"]
    source = (root / path).read_text()
    match = re.search(target["declaration"], source, re.M)
    if not match:
        raise ValueError(f"missing declaration in {path}")
    return path, source.count("\n", 0, match.start()) + 1, target["symbol"]


def select(candidates, line):
    exact = [(anchor, handle) for anchor, handle in candidates if anchor == line]
    if len(exact) == 1:
        return exact[0][1]
    # Multiline declarations and leading attributes can place a symbol one
    # line away from the compiler probe's anchor.
    nearby = [(anchor, handle) for anchor, handle in candidates if abs(anchor - line) <= 1]
    return nearby[0][1] if len(nearby) == 1 else None


def target_handle(tool, cmd, path, line, name):
    if tool == "fox":
        items = [match for row in fox_code(cmd, path, "outline").splitlines()
                 if (match := OUTLINE.fullmatch(row)) and match["name"] == name]
        return select([(int(match["line"]), row_handle(match[0])) for match in items], line)
    candidates = cypher(cmd, f"MATCH (n) WHERE n.filePath={json.dumps(path)} AND n.name={json.dumps(name)} "
                        "RETURN n.id AS uid, n.startLine AS line")
    return select([(int(row["line"]) + 1, row["uid"]) for row in candidates if row["line"]], line)


def row_handle(row):
    return re.search(r"\bc:[a-f0-9]+\b", row)[0]


def position(root, path, line, symbol):
    """Recover a byte column when a reported line identifies one relevant token."""
    lines = (root / path).read_bytes().splitlines()
    if not 1 <= line <= len(lines):
        return f"{path}:{line}:?"
    source = lines[line - 1]
    token = rb"\b" + re.escape(symbol.encode()) + rb"\b"
    matches = list(re.finditer(token + rb"\s*(?:::<.*?>\s*)?\(", source))
    if not matches:
        matches = list(re.finditer(token, source))
    return f"{path}:{line}:{matches[0].start() + 1 if len(matches) == 1 else '?'}"


def impl_position(root, path, start, end, symbol):
    source = (root / path).read_bytes().splitlines()
    header = b"\n".join(source[start - 1:end]).split(b"{", 1)[0]
    matches = []
    for token in re.finditer(rb"\b" + re.escape(symbol.encode()) + rb"\b", header):
        if re.match(rb"for\b", generic_suffix(header[token.end():].lstrip())):
            offset = token.start()
            line = start + header.count(b"\n", 0, offset)
            column = offset - header.rfind(b"\n", 0, offset)
            matches.append(f"{path}:{line}:{column}")
    return matches[0] if len(matches) == 1 else f"{path}:{start}:?"


def fox_rows(cmd, task, handle, scope, path, symbol):
    _, kind, target, _ = task
    if kind == "impl-sites":
        for row in fox_code(cmd, handle, "implementors").splitlines():
            match = IMPL.match(row)
            if match:
                site_path, start, end, confidence = match.groups()
                site = impl_position(cmd.root, site_path, int(start), int(end), symbol)
                yield site, confidence == "certain"
        return

    def graph(handle, relation="callers"):
        return parse_graph(fox_code(cmd, handle, relation)).sites

    first = graph(handle)
    if kind == "call-sites":
        for site in first:
            yield position(cmd.root, site.path, site.line, symbol), not site.guess
        return

    sites = [(site, not site.guess) for site in first]
    if kind == "stores":
        called = {(site.path, site.line) for site in first}
        other = {(site["path"], site["line"]) for site in target["sites"] if site["kind"] == "other"}
        excluded = called | other | {(path, target["line"])}
        sites = [(site, not site.guess) for site in graph(handle, "refs")
                 if (site.path, site.line) not in excluded]
    elif kind == "impact2":
        via = {}
        for site in first:
            if site.handle and site.path in scope:
                via[site.handle] = via.get(site.handle, False) or not site.guess
        for caller, certain in via.items():
            sites.extend((site, certain and not site.guess) for site in graph(caller))
    for site, certain in sites:
        if site.path not in scope or site.who == "(top)":
            continue
        item = function(site.path, site.who)
        if kind != "impact2" or item != function(path, symbol):
            yield item, certain


def gnx_rows(cmd, kind, handle, scope, path, symbol, confidence):
    uid = json.dumps(handle)
    relation = "IMPLEMENTS" if kind == "impl-sites" else "CALLS"
    statement = (
        "MATCH (a)-[r:CodeRelation]->(b) "
        f"WHERE b.id={uid} AND r.type='{relation}' "
        "RETURN a.filePath AS path, a.name AS name, a.filePath AS via, "
        "r.confidence AS score, r.confidence AS via_score"
    )
    if kind == "impact2":
        statement += (
            " UNION ALL MATCH (a)-[r:CodeRelation]->(v)-[s:CodeRelation]->(b) "
            f"WHERE b.id={uid} AND r.type='CALLS' AND s.type='CALLS' "
            "RETURN a.filePath AS path, a.name AS name, v.filePath AS via, "
            "r.confidence AS score, s.confidence AS via_score"
        )
    for row in cypher(cmd, statement):
        if not row["path"] or not row["name"]:
            continue
        if scope is not None and (row["path"] not in scope or row["via"] not in scope):
            continue
        item = function(row["path"], row["name"])
        if kind != "impact2" or item != function(path, symbol):
            scores = (row["score"], row["via_score"])
            yield item, all(score and float(score) >= confidence for score in scores)


def unsupported(tool, kind):
    if kind == "cargo-impact":
        return "requires the active Cargo normal-dependency graph"
    if kind == "edit":
        return "requires source edits and compiler validation"
    if tool == "gitnexus":
        return {"stores": "no function-value reference edge",
                "call-sites": "CALLS edges lack call-site positions",
                "impl-sites": "IMPLEMENTS identifies types, without impl-header positions"}.get(kind)
    return None


def run_task(tool, cmd, task, scope, output, repeats, confidence):
    key, kind, target, gold = task
    reason = unsupported(tool, kind)
    if reason and (tool == "fox" or kind not in {"call-sites", "impl-sites"}):
        return {"status": "unsupported", "reason": reason}
    cmd.raw.clear()
    try:
        path, line, symbol = locate_decl(cmd.root, target)
        handle = target_handle(tool, cmd, path, line, symbol)
        result = {"status": "unsupported" if reason else "ok", "target": handle}
        if reason:
            result["reason"] = reason
        if not handle:
            result["target_missing"] = True
        samples = []
        predictions = {}
        iterations = (1 if reason else repeats) if handle else 0
        for _ in range(iterations):
            offset = len(cmd.raw)
            if tool == "fox":
                rows = fox_rows(cmd, task, handle, scope, path, symbol)
            else:
                rows = gnx_rows(cmd, kind, handle, scope, path, symbol, confidence)
            answer = {}
            for item, high in rows:
                answer[item] = answer.get(item, False) or high
            if samples and answer != predictions:
                raise ValueError("results differed across repetitions")
            predictions = answer
            samples.append(sum(row["seconds"] for row in cmd.raw[offset:]))
        result["samples"] = samples
        result["predictions"] = sorted(predictions)
        result["high"] = sorted(item for item, high in predictions.items() if high)
        if not reason and gold is None:
            result.update(status="no-gold", reason="compiler gold unavailable")
        elif not reason:
            high = {item for item, confidence in predictions.items() if confidence}
            result["counts"] = {"hits": len(gold & predictions.keys()), "predicted": len(predictions),
                                "gold": len(gold), "high_hits": len(gold & high), "high": len(high)}
            result["misses"] = sorted(gold - predictions.keys())
            result["extras"] = sorted(predictions.keys() - gold)
        return result
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        return {"status": "error", "reason": str(error)}
    finally:
        save(output / f"{key}.json", cmd.raw)


def disk_sizes(*paths):
    files = [file.stat() for path in paths for file in path.rglob("*") if file.is_file()]
    return {"bytes": sum(file.st_size for file in files),
            "allocated_bytes": sum(file.st_blocks * 512 for file in files)}


def summarize(results):
    thresholds = {result.get("gitnexus_confidence", LEGACY_GITNEXUS_CONFIDENCE)
                  for result in results.values()}
    if len(thresholds) != 1:
        raise ValueError("cannot pool runs with different GitNexus confidence thresholds")
    protocols = {result.get("timing_protocol", "legacy-cli") for result in results.values()}
    if len(protocols) != 1:
        raise ValueError("cannot pool different timing protocols")

    def latency(tasks):
        samples = sorted(sample for task in tasks for sample in task.get("samples", []))
        return {"samples": len(samples),
                "p50_ms": 1000 * median(samples) if samples else None,
                "p95_ms": 1000 * samples[math.ceil(0.95 * len(samples)) - 1] if samples else None}

    def totals(tasks, timed=None):
        counts = Counter()
        for task in tasks:
            counts.update(task["counts"])
        counts = dict(counts)
        for metric, numerator, denominator in (("precision", "hits", "predicted"),
                                                 ("recall", "hits", "gold"),
                                                 ("high_precision", "high_hits", "high")):
            counts[metric] = counts[numerator] / counts[denominator] if counts.get(denominator) else None
        return {"tasks": len(tasks), "counts": counts, **(latency(timed) if timed is not None else {})}

    report = {"gitnexus_confidence": thresholds.pop(), "timing_protocol": protocols.pop(), "repos": {}}
    pooled = {"fox": {}, "gitnexus": {}}
    pooled_timed = set()
    probes = {task["id"] for task in tomllib.loads(LARGE_SPEC.read_text())["task"] if "probe" in task}
    for name, result in results.items():
        arms = result["tools"]
        for tool in pooled:
            if arms.get(tool, {}).get("index", {}).get("status") != "ok":
                raise ValueError(f"{name}: {tool} index did not complete")
        tasks = {tool: arms[tool]["tasks"] for tool in pooled}
        expected = set(result.get("expected_tasks", tasks["fox"]))
        for tool, arm in tasks.items():
            if arm.keys() != expected:
                raise ValueError(f"{name}: {tool} has an incomplete task set")
            for key, task in arm.items():
                if task["status"] not in {"ok", "unsupported"}:
                    raise ValueError(f"{name}: {tool} {key}: {task['status']}")
        paired = [key for key in expected
                  if all(arm[key]["status"] == "ok" for arm in tasks.values())]
        timed = [key for key in paired if all(arm[key].get("samples") for arm in tasks.values())]
        if any(len(tasks["fox"][key]["samples"]) != len(tasks["gitnexus"][key]["samples"])
               for key in timed):
            raise ValueError(f"{name}: paired tasks must have equal sample counts")
        if report["timing_protocol"] == "legacy-cli":
            timed = []
        pooled_timed.update((name, key) for key in timed)
        repo = report["repos"][name] = {"revision": result["revision"],
                                      "started_at": result.get("started_at"), "tools": {}}
        for tool, arm in tasks.items():
            shared = [arm[key] for key in paired]
            for key in paired:
                pooled[tool][name, key] = arm[key]
            unpaired = {key: task for key, task in arm.items() if key not in paired and task["status"] == "ok"}
            probe_results = {key: arm[key] for key in probes & arm.keys()}
            repo["tools"][tool] = {
                "index": arms.get(tool, {}).get("index"),
                "statuses": dict(Counter(task["status"] for task in arm.values())),
                "paired": totals(shared, (arm[key] for key in timed)),
                "unpaired": {key: totals([task]) for key, task in unpaired.items()},
                "probe_candidates": {key: len(task["predictions"]) for key, task in probe_results.items()
                                     if "predictions" in task},
            }
    report["pooled_paired"] = {
        tool: totals(list(tasks.values()), (tasks[key] for key in pooled_timed))
        for tool, tasks in pooled.items()
    }
    report["pooled_by_relation"] = {
        rel: {tool: totals([task for (_, key), task in tasks.items() if key.startswith(rel + "-")],
                           (tasks[key] for key in pooled_timed if key[1].startswith(rel + "-")))
              for tool, tasks in pooled.items()}
        for rel in ("callers", "impact2")
    }
    return report


def main():
    if sys.argv[1:2] == ["--report"]:
        report_args = argparse.ArgumentParser(description="Summarize saved comparison runs")
        report_args.add_argument("--report", type=Path, nargs="+", required=True)
        results = {}
        for directory in report_args.parse_args().report:
            paths = sorted(directory.glob("*/results.json"))
            manifest = directory / "repos.json"
            if manifest.exists() and {path.parent.name for path in paths} != set(load(manifest)):
                report_args.error(f"{directory}: incomplete repository set")
            for path in paths:
                if path.parent.name in results:
                    report_args.error(f"duplicate result for {path.parent.name}")
                results[path.parent.name] = load(path)
        if not results:
            report_args.error("no results.json files found")
        try:
            report = summarize(results)
        except ValueError as error:
            report_args.error(str(error))
        print(json.dumps(report, indent=2, sort_keys=True))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fox", type=Path, required=True)
    parser.add_argument("--gitnexus", type=Path, required=True)
    parser.add_argument("--repos", type=Path, required=True, help="parent of the clean checkouts")
    parser.add_argument("--gold", type=Path, required=True, help="parent of <repo>/gold/")
    parser.add_argument("--out", type=Path, required=True, help="new raw-output directory")
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument("--gitnexus-confidence", type=float, default=GITNEXUS_NON_FUZZY)
    parser.add_argument("names", nargs="+", help="checkout directory names")
    args = parser.parse_args()
    if args.iterations < 1:
        parser.error("--iterations must be positive")
    if not 0 <= args.gitnexus_confidence <= 1:
        parser.error("--gitnexus-confidence must be between 0 and 1")
    if any(Path(name).name != name or name in {".", ".."} for name in args.names):
        parser.error("checkout names must be single directory names")
    if len(set(args.names)) != len(args.names):
        parser.error("checkout names must be unique")
    output = args.out.resolve()
    live = [Path.home() / ".foxdb", Path.home() / ".gitnexus"]
    if any(output.is_relative_to(home.resolve()) for home in live):
        parser.error("--out must be outside the live tool state")
    output.mkdir(parents=True, exist_ok=False)
    save(output / "repos.json", args.names)
    rng = random.Random(1)
    for i, name in enumerate(args.names):
        root = (args.repos / name).resolve()
        revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
        if subprocess.check_output(["git", "status", "--porcelain"], cwd=root):
            raise ValueError(f"{name}: checkout must be clean")
        if (root / ".gitnexus").exists():
            raise ValueError(f"{name}: checkout already has a GitNexus index")
        tasks, scope = tasks_for(name, args.gold / name / "gold", revision)
        rng.shuffle(tasks)
        result = {"revision": revision, "gitnexus_confidence": args.gitnexus_confidence,
                  "started_at": datetime.now(timezone.utc).isoformat(),
                  "timing_protocol": "fresh-cli-single-cypher",
                  "expected_tasks": sorted(key for key, _, _, _ in tasks), "tools": {}}
        fox_home = output / name / "fox-home"
        gnx_home = output / name / "gitnexus-home"
        commands = {
            "fox": Commands(str(args.fox.absolute()), root,
                            os.environ | {"FOXDB_HOME": str(fox_home), "FOXDB_NO_DAEMON": "1"}),
            "gitnexus": Commands(str(args.gitnexus.absolute()), root,
                                 os.environ | {"GITNEXUS_HOME": str(gnx_home)}),
        }
        order = list(commands)
        if i % 2:
            order.reverse()
        for tool in order:
            cmd = commands[tool]
            tool_out = output / name / tool
            index = ("index", str(root), "--quiet", "--no-global") if tool == "fox" else (
                "analyze", "--index-only", "--skip-fts")
            stores = (fox_home,) if tool == "fox" else (root / ".gitnexus", gnx_home)
            entry = result["tools"][tool] = {"index": {}, "tasks": {}}
            print(f"{name}: indexing with {tool}", flush=True)
            try:
                version = cmd.run("--version").strip()
                cmd.run(*index)
                if tool == "gitnexus":
                    meta = load(root / ".gitnexus" / "meta.json")
                    if not isinstance(meta, dict) or meta.get("lastCommit") != revision:
                        raise ValueError(f"{name}: GitNexus index revision differs from checkout")
                entry["index"] = {"status": "ok", "version": version,
                                  "seconds": cmd.raw[-1]["seconds"], **disk_sizes(*stores)}
            except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
                entry["index"] = {"status": "error", "reason": str(error)}
            finally:
                save(tool_out / "index.json", cmd.raw)
                save(output / name / "results.json", result)
        for key, kind, target, gold in tasks:
            for tool in order:
                entry = result["tools"][tool]
                if entry["index"]["status"] != "ok":
                    continue
                task = key, kind, target, gold
                entry["tasks"][key] = run_task(tool, commands[tool], task, scope,
                                                output / name / tool, args.iterations,
                                                args.gitnexus_confidence)
            save(output / name / "results.json", result)


if __name__ == "__main__":
    main()
