#!/usr/bin/env python3
"""Replay a manifest of frozen edits against local Git clones and a built fox."""

import argparse
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


def run(command, checkout, env):
    start = time.perf_counter()
    process = subprocess.run(
        command, cwd=checkout, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, errors="replace", check=False,
    )
    return {
        "command": [str(part) for part in command],
        "exit": process.returncode,
        "seconds": time.perf_counter() - start,
        "stdout": process.stdout,
        "stderr": process.stderr,
    }


def require_success(result):
    if result["exit"] != 0:
        command = " ".join(result["command"])
        raise SystemExit(f'{command} exited {result["exit"]}\n{result["stdout"]}{result["stderr"]}')
    return result


def require_clean(checkout, env):
    status = require_success(run(["git", "status", "--porcelain"], checkout, env))
    if status["stdout"]:
        raise SystemExit(f'Expected a clean checkout at {checkout}\n{status["stdout"]}')


def scratch_env(scratch):
    env = os.environ.copy()
    home = Path.home()
    for name, default in {
        "CARGO_HOME": home / ".cargo",
        "RUSTUP_HOME": home / ".rustup",
        "GOMODCACHE": home / "go/pkg/mod",
    }.items():
        env.setdefault(name, str(default))
    env.update(
        HOME=str(scratch / "home"),
        FOXDB_HOME=str(scratch / "store"),
        XDG_CONFIG_HOME=str(scratch / "config"),
        XDG_CACHE_HOME=str(scratch / "cache"),
        XDG_DATA_HOME=str(scratch / "data"),
        CARGO_TARGET_DIR=str(scratch / "target"),
        GOCACHE=str(scratch / "go-build"),
        GOPATH=str(scratch / "go"),
        GOPROXY="off",
        GOTOOLCHAIN="local",
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        LC_ALL="C",
    )
    Path(env["HOME"]).mkdir()
    return env


def reported_sites(output):
    rows = {"certain": [], "guessed": []}
    section = "certain"
    truncated = False
    for line in output.splitlines():
        if line.startswith("guessed callers "):
            section = "guessed"
        if re.fullmatch(r"\s+\+\d+ more", line):
            truncated = True
        match = re.fullmatch(r"\s+(\S+:\d+) (.+) calls (.+)", line)
        if match:
            site, caller, target = match.groups()
            rows[section].append({"site": site, "caller": caller, "target": target})
    return rows, truncated


def replay(case, checkout, corpus, fox, compiler, env, scratch):
    case_env = dict(env, FOXDB_HOME=str(scratch / "stores" / case["id"]))
    require_clean(checkout, case_env)
    index = require_success(run([fox, "index", "."], checkout, case_env))
    patch = corpus / case["patch"]
    require_success(run(["git", "apply", patch], checkout, case_env))
    check = run([fox, "check"], checkout, case_env)
    compiled = run(compiler, checkout, case_env)
    require_success(run(["git", "apply", "--reverse", patch], checkout, case_env))
    require_clean(checkout, case_env)

    diagnostic = compiled["stdout"] + compiled["stderr"]
    if case["expected"] == "omission":
        confirmed = (
            compiled["exit"] > 0
            and case["missed_site"] + ":" in diagnostic
            and case["diagnostic"] in diagnostic
        )
    else:
        confirmed = compiled["exit"] == 0
    sites, truncated = reported_sites(check["stdout"])
    return {
        **case, "index": index, "fox": check, "compiler": compiled,
        "compiler_confirmed": confirmed, "sites": sites, "sites_truncated": truncated,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fox", type=Path, required=True, help="path to the release binary")
    parser.add_argument("--repos", type=Path, required=True, help="directory containing the manifest's Git clones")
    parser.add_argument("--manifest", type=Path, required=True, help="JSON manifest next to the patches")
    parser.add_argument("--output", type=Path, required=True, help="path for the replay results JSON")
    args = parser.parse_args()
    fox = args.fox.resolve(strict=True)
    repos = args.repos.resolve(strict=True)
    manifest = json.loads(args.manifest.read_text())
    corpus = args.manifest.resolve().parent
    results = {"manifest": manifest, "baselines": {}, "cases": []}
    with tempfile.TemporaryDirectory(prefix="replay-", dir=repos) as temp:
        scratch = Path(temp)
        env = scratch_env(scratch)
        results["fox_version"] = require_success(run([fox, "--version"], scratch, env))["stdout"].strip()
        for name, repo in manifest["repos"].items():
            checkout = scratch / name
            require_success(run(["git", "clone", "--quiet", "--no-hardlinks", repos / name, checkout], scratch, env))
            require_success(run(["git", "checkout", "--quiet", "--detach", repo["revision"]], checkout, env))
            baseline = run(repo["compiler"], checkout, env)
            results["baselines"][name] = baseline
            args.output.write_text(json.dumps(results, indent=2) + "\n")
            require_success(baseline)

        for case in manifest["cases"]:
            name = case["repo"]
            result = replay(case, scratch / name, corpus, fox, manifest["repos"][name]["compiler"], env, scratch)
            results["cases"].append(result)
            args.output.write_text(json.dumps(results, indent=2) + "\n")
            check = result["fox"]
            print(f'{case["id"]} fox={check["exit"]} {check["seconds"]:.3f}s compiler={result["compiler"]["exit"]}',
                  file=sys.stderr)

    cases = results["cases"]
    timings = sorted(case["fox"]["seconds"] for case in cases)
    results["p95_seconds_nearest_rank"] = timings[math.ceil(0.95 * len(timings)) - 1]
    args.output.write_text(json.dumps(results, indent=2) + "\n")
    return 0 if all(case["compiler_confirmed"] and case["fox"]["exit"] in (0, 3) for case in cases) else 1


if __name__ == "__main__":
    sys.exit(main())
