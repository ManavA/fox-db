#!/usr/bin/env python3
"""Plan or run the three-arm Claude benchmark on pinned public repositories.

The agent receives a fresh checkout and scoped task instructions. The Bash tool
still inherits host filesystem access, so masking inputs relies on the agent
following those instructions. Claude's bare mode disables automatic memory and
hooks. Explicit notes and Fox tools provide the staged handoff.
"""

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path
from urllib.parse import urlsplit
from uuid import uuid4

import ab
from large_oracle import grade, task_digest

BENCH = Path(__file__).resolve().parent
PRIVATE = BENCH / "private"
ARMS = ("none", "fox", "fox+fox-dev")
USAGE_FIELDS = ("input", "cache_read", "cache_write", "output", "cost_usd", "turns")
ID = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_-]*")
TASK_SCOPE = (
    "Use the pinned checkout, its dependencies, the available tools, and the provided handoff "
    "directory as the only sources for the task."
)


def command_list(value):
    return isinstance(value, list) and value and all(isinstance(s, str) and s.strip() for s in value)


def load_config(path):
    spec = tomllib.loads(path.read_text())
    repos = spec.get("repos")
    tasks = spec.get("task")
    if not isinstance(repos, dict) or not repos or not isinstance(tasks, list) or not tasks:
        raise ValueError("config must specify repos and at least one task")
    for name, repo in repos.items():
        if not ID.fullmatch(name) or not isinstance(repo, dict):
            raise ValueError(f"invalid repository ID or definition: {name}")
        url = urlsplit(repo.get("url", ""))
        if url.scheme != "https" or not url.hostname or url.username or url.password or url.query or url.fragment:
            raise ValueError(f"{name}: expected a public HTTPS URL")
        if not re.fullmatch(r"[0-9a-f]{40}", repo.get("revision", "")):
            raise ValueError(f"{name}: expected a full lowercase commit SHA")
    by_id = {}
    for task in tasks:
        name = task.get("id", "")
        if not ID.fullmatch(name) or name in by_id:
            raise ValueError(f"invalid or duplicate task ID: {name!r}")
        if task.get("repo") not in repos or task.get("kind") not in {"set", "edit"}:
            raise ValueError(f"{name}: expected a declared repo and a set or edit task")
        if not command_list(task.get("prompts")):
            raise ValueError(f"{name}: expected one or more nonempty stage prompts")
        if not isinstance(task.get("fresh_sessions", False), bool):
            raise ValueError(f"{name}: fresh_sessions must be a boolean")
        commands = ("edit_command", "edit_test") if task["kind"] == "edit" else ()
        for field in commands:
            if not command_list(task.get(field)):
                raise ValueError(f"{name}: {field} must be a nonempty array of strings")
        by_id[name] = task
    return repos, by_id


def git_value(checkout, *args):
    result = subprocess.run(["git", "-C", str(checkout), *args], capture_output=True, text=True)
    return result.stdout.strip() if result.returncode == 0 else None


def preflight(repos, tasks, fox, plugin):
    gold = {}
    issues = []
    for name, repo in repos.items():
        source = PRIVATE / "repos" / name
        if not source.is_dir():
            issues.append(f"missing source clone: {source}")
            continue
        origin = git_value(source, "remote", "get-url", "origin")
        if not origin or origin.rstrip("/").removesuffix(".git") != repo["url"].rstrip("/").removesuffix(".git"):
            issues.append(f"{name}: source clone origin does not match {repo['url']}")
        revision = repo["revision"]
        if git_value(source, "rev-parse", "--verify", revision + "^{commit}") != revision:
            issues.append(f"{name}: source clone lacks pinned commit {revision}")
    for name, task in tasks.items():
        path = PRIVATE / "gold" / f"{name}.json"
        if path.is_file():
            data = json.loads(path.read_text())
            repo = repos[task["repo"]]
            field = "items" if task["kind"] == "set" else "paths"
            if (not isinstance(data, dict) or data.get("task_sha256") != task_digest(task, repo)
                    or not command_list(data.get(field)) or len(data[field]) != len(set(data[field]))
                    or (task["kind"] == "edit" and (data.get("revision") != repo["revision"]
                        or not re.fullmatch(r"[0-9a-f]{64}", data.get("lock_sha256", ""))))):
                issues.append(f"{name}: malformed or stale gold in {path}")
            else:
                gold[name] = data
        else:
            issues.append(f"missing gold: {path}")
    for repo_name, repo in repos.items():
        expected = {gold[tid]["lock_sha256"] for tid, task in tasks.items()
                    if task["repo"] == repo_name and task["kind"] == "edit" and tid in gold}
        if not expected:
            continue
        source = PRIVATE / "repos" / repo_name
        tracked_lock = git_value(source, "cat-file", "-t", f'{repo["revision"]}:Cargo.lock')
        lock = source / "Cargo.lock" if tracked_lock else PRIVATE / "gold" / f"{repo_name}.Cargo.lock"
        if expected != {ab.sha256_file(lock)}:
            issues.append(f"{repo_name}: missing or mismatched lockfile: {lock}")
    if not shutil.which(fox):
        issues.append(f"missing fox executable: {fox}")
    if not (plugin / ".claude-plugin" / "plugin.json").is_file():
        issues.append(f"missing Claude plugin manifest: {plugin}")
    return gold, issues


def default_fox():
    for profile in ("release", "debug"):
        candidate = BENCH.parent / "target" / profile / "fox"
        if shutil.which(candidate):
            return str(candidate)
    live = ab.LIVE_HOME.resolve()
    for directory in os.get_exec_path():
        path = Path(directory).resolve()
        candidate = path / "fox"
        if not path.is_relative_to(live) and shutil.which(candidate) and not candidate.resolve().is_relative_to(live):
            return str(candidate)
    return str(BENCH.parent / "target/release/fox")


def arm_path(fox, indexed, work):
    live = ab.LIVE_HOME.resolve()
    paths = []
    if indexed:
        selected = work / "fox-bin"
        selected.mkdir()
        (selected / "fox").symlink_to(fox)
        paths.append(str(selected))
    for position, directory in enumerate(os.get_exec_path()):
        source = Path(directory).resolve()
        if source.is_relative_to(live):
            continue
        if indexed or not (source / "fox").exists():
            paths.append(str(source))
            continue
        # Preserve the other commands in shared directories that also contain fox.
        filtered = work / f"path-{position}"
        filtered.mkdir()
        for command in source.iterdir():
            if command.name != "fox":
                (filtered / command.name).symlink_to(command)
        paths.append(str(filtered))
    return os.pathsep.join(paths)


def plugin_sha256(plugin):
    digest = hashlib.sha256()
    for path in sorted(plugin.rglob("*")):
        if path.is_file():
            digest.update(path.relative_to(plugin).as_posix().encode() + b"\0")
            digest.update(bytes.fromhex(ab.sha256_file(path)))
    return digest.hexdigest()


def model_command(args, prompt, cfg, arm, session, fresh, kind, handoff):
    cmd = ab.claude_cmd(prompt, cfg, args.stage_cap_usd, args.model)
    cmd.remove("--no-session-persistence")
    cmd[0] = args.claude
    # Explicit plugin loading still works in bare mode, which disables local hooks and memories.
    cmd[cmd.index("--setting-sources") + 1] = ""
    cmd += ["--bare", "--session-id" if fresh else "--resume", session, "--add-dir", str(handoff)]
    tools = ["Bash", "Read", "Glob", "Grep", "Agent", "Skill", "Write", "Edit"]
    allowed = [tool for tool in tools if tool not in ("Write", "Edit")]
    if kind == "edit":
        allowed.extend(["Write", "Edit"])
    else:
        allowed.extend([f"Write(/{handoff}/**)", f"Edit(/{handoff}/**)"])
    if arm != "none":
        allowed.append("mcp__foxdb__*")
    cmd += ["--allowed-tools", ",".join(allowed), "--tools", ",".join(tools)]
    cmd += ["--permission-prompts", "none", "--append-system-prompt", TASK_SCOPE]
    if arm == "fox+fox-dev":
        cmd += ["--plugin-dir", str(args.fox_dev)]
    return cmd


def stage_prompt(task, index, handoff):
    prompt = task["prompts"][index]
    if not task.get("fresh_sessions") or len(task["prompts"]) == 1:
        return prompt + f"\n\nUse {handoff} for workflow notes if needed."
    if index:
        prompt += "\n\nThis stage starts in a fresh conversation. Recover any prior handoff before proceeding."
    if index < len(task["prompts"]) - 1:
        prompt += "\n\nThe next stage starts in a fresh conversation. Leave a handoff it can recover."
    return prompt + (f" Use {handoff} for handoff files and other workflow notes."
                     " You may also use any handoff or memory tools available in this session.")


def checkout_repo(task, repo, checkout):
    source = PRIVATE / "repos" / task["repo"]
    revision = repo["revision"]
    checkout.mkdir()
    subprocess.run(["git", "init", "--quiet"], cwd=checkout, check=True)
    subprocess.run(["git", "fetch", "--quiet", "--depth=1", "--no-write-fetch-head", str(source), revision],
                   cwd=checkout, check=True)
    subprocess.run(["git", "checkout", "--quiet", "--detach", revision], cwd=checkout, check=True)
    lock = checkout / "Cargo.lock"
    prepared = PRIVATE / "gold" / f"{task['repo']}.Cargo.lock"
    if not lock.exists():
        if prepared.is_file():
            shutil.copyfile(prepared, lock)
    return ab.sha256_file(lock)


def failure_score():
    return dict(precision=0.0, recall=0.0, f1=0.0, **{"pass": False})


def run_cell(args, cell, task, repo, gold, root):
    arm = cell["arm"]
    started = time.monotonic()
    row = {**cell, "foxdb": arm, "repo": task["repo"], "kind": task["kind"],
           "revision": repo["revision"], "fresh_sessions": task.get("fresh_sessions", False), "stages": []}
    answer = ""
    try:
        with tempfile.TemporaryDirectory(prefix=f"{cell['slot']:03}-", dir=root) as temp:
            work = Path(temp)
            checkout = work / "checkout"
            handoff = work / "handoff"
            handoff.mkdir()
            plan = ab.store_plan("scratch", args.fox, checkout, work / "foxdb")
            ab.fresh_home(work / "foxdb")
            codex_sessions = work / "foxdb" / "codex-sessions"
            codex_sessions.mkdir()
            plan["env"]["FOXDB_CODEX_SESSIONS"] = str(codex_sessions)
            cfg = work / "mcp.json"
            indexed = arm != "none"
            mcp = ab.mcp_config_json(args.fox, indexed, plan["env"])
            cfg.write_text(json.dumps(mcp))
            env = {key: value for key, value in ab.env_for("off", {}).items()
                   if not key.startswith(("FOXDB_", "CLAUDE"))}
            env |= plan["env"] | {
                "CLAUDE_CONFIG_DIR": str(work / "claude"),
                "CARGO_TARGET_DIR": str(work / "target"),
                "TMPDIR": str(handoff),
                "PATH": arm_path(args.fox, indexed, work),
            }
            session = None
            row["cargo_lock_sha256"] = checkout_repo(task, repo, checkout)
            if indexed:
                subprocess.run(plan["index"], cwd=checkout, env=env, check=True, timeout=args.timeout)
            row["setup_secs"] = round(time.monotonic() - started, 3)
            for index in range(len(task["prompts"])):
                stage_start = time.monotonic()
                fresh = session is None or row["fresh_sessions"]
                if fresh:
                    session = str(uuid4())
                prompt = stage_prompt(task, index, handoff)
                command = model_command(args, prompt, cfg, arm, session, fresh, task["kind"], handoff)
                log = root / f"{cell['slot']:03}-stage-{index + 1:02}"
                with log.with_suffix(".json").open("w") as stdout, log.with_suffix(".stderr").open("w") as stderr:
                    try:
                        result = subprocess.run(command, cwd=checkout, env=env, stdout=stdout, stderr=stderr,
                                                timeout=args.timeout)
                        exit_code = result.returncode
                    except subprocess.TimeoutExpired:
                        exit_code = None
                raw = log.with_suffix(".json").read_text(errors="replace")
                try:
                    usage = ab.usage_from_claude(raw)
                    invalid_counts = any(
                        usage.get(field) is not None
                        and (type(usage[field]) is not int or usage[field] < 0)
                        for field in USAGE_FIELDS if field != "cost_usd"
                    )
                    cost = usage.get("cost_usd")
                    invalid_cost = cost is not None and (
                        type(cost) not in (int, float) or not math.isfinite(cost) or cost < 0
                    )
                    if invalid_counts or invalid_cost or not isinstance(usage.get("answer", ""), str):
                        usage = {"parse_error": True}
                except (AttributeError, OverflowError, RecursionError, TypeError, ValueError):
                    usage = {"parse_error": True}
                answer = usage.pop("answer", "")
                stage = {"stage": index + 1, "session": session, "fresh": fresh, "exit": exit_code,
                         "secs": round(time.monotonic() - stage_start, 3), **usage}
                row["stages"].append(stage)
                if exit_code is None:
                    raise RuntimeError(f"Claude stage {index + 1} timed out")
                if exit_code or usage.get("parse_error") or json.loads(raw).get("is_error"):
                    raise RuntimeError(f"Claude stage {index + 1} failed")
            grade_start = time.monotonic()
            if task["kind"] == "set" and row["fresh_sessions"] and (
                git_value(checkout, "diff", "--name-only", repo["revision"]) != ""
                or git_value(checkout, "ls-files", "--others", "--exclude-standard") != ""
                or ab.sha256_file(checkout / "Cargo.lock") != row["cargo_lock_sha256"]
            ):
                row.update(failure_score(), grade_detail="staged set task modified the source checkout")
            else:
                row.update(grade(task, answer, checkout, gold, env))
            row["grade_secs"] = round(time.monotonic() - grade_start, 3)
    except (OSError, subprocess.SubprocessError, RuntimeError) as exc:
        row.update(failure_score(), error=str(exc))
    for field in USAGE_FIELDS:
        known = [s[field] for s in row["stages"] if s.get(field) is not None]
        row[field] = sum(known) if known else None
        if len(known) != len(row["stages"]):
            row.setdefault("incomplete_usage", []).append(field)
    row["answer"] = answer
    row["secs"] = round(time.monotonic() - started, 3)
    return row


def describe(args, tasks, cells):
    stages = sum(len(tasks[cell["task"]]["prompts"]) for cell in cells)
    print(f"{'PAID RUN' if args.run else 'DRY RUN'} · {len(tasks)} tasks · {len(cells)} cells · {stages} stage calls"
          f" · seed {args.seed} · model {args.model or 'Claude default'}")
    print(f"Configured budget estimate: ${stages * args.stage_cap_usd:.2f}"
          f" ({stages} calls × ${args.stage_cap_usd:.2f} Claude per-call cap).")
    print("Claude's cap is checked during the call. Actual cost can vary.")
    for cell in cells:
        task = tasks[cell["task"]]
        sessions = "fresh sessions" if task.get("fresh_sessions") else "shared session"
        print(f"{cell['slot']:03}  rep {cell['rep'] + 1}  {cell['arm']:11}  {task['repo']}/{task['id']}"
              f"  {len(task['prompts'])} stages  {task['kind']} · {sessions}")


def summarize(rows):
    print("arm          cells  pass      F1  input  cache-read  cache-write  output  turns  cost USD    wall s")
    for arm in ARMS:
        group = [row for row in rows if row["arm"] == arm]
        if not group:
            continue
        sums = [sum(row[k] or 0 for row in group) for k in USAGE_FIELDS]
        unknown = sum(bool(row.get("incomplete_usage")) for row in group)
        print(f"{arm:11}  {len(group):5}  {sum(row['pass'] for row in group):4}  "
              f"{sum(row['f1'] for row in group) / len(group):6.3f}  "
              f"{sums[0]:5}  {sums[1]:10}  {sums[2]:11}  {sums[3]:6}  {sums[5]:5}  {sums[4]:8.4f}"
              f"  {sum(row['secs'] for row in group):8.1f}")
        if unknown:
            print(f"  Usage totals are partial for {unknown} {arm} cells.")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=BENCH / "large_repos.toml")
    parser.add_argument("--run", action="store_true", help="opt in to paid Claude calls (requires ANTHROPIC_API_KEY)")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--model")
    parser.add_argument("--fox", default=default_fox(), help="fox executable (defaults to a local build or non-live PATH)")
    parser.add_argument("--fox-dev", type=Path, default=Path.home() / "fox-dev/plugin",
                        help="fox-dev checkout or its plugin/ directory (default: ~/fox-dev/plugin)")
    parser.add_argument("--stage-cap-usd", type=float, default=0.25)
    parser.add_argument("--timeout", type=int, default=1800, help="timeout per index or Claude call, in seconds")
    args = parser.parse_args(argv)
    if args.repeat < 1 or args.timeout < 1 or not math.isfinite(args.stage_cap_usd) or args.stage_cap_usd <= 0:
        parser.error("repeat, timeout and stage cap must be positive and finite")
    args.fox = str(Path(shutil.which(args.fox) or args.fox).expanduser().resolve())
    args.fox_dev = args.fox_dev.expanduser().resolve()
    if (args.fox_dev / "plugin/.claude-plugin/plugin.json").is_file():
        args.fox_dev /= "plugin"
    try:
        repos, tasks = load_config(args.config)
        gold, issues = preflight(repos, tasks, args.fox, args.fox_dev)
    except (OSError, ValueError, TypeError, AttributeError) as exc:
        parser.error(str(exc))
    cells = ab.schedule(list(tasks), ["claude"], args.repeat, args.seed, {"claude": ARMS})
    cells = [dict(cell, slot=slot) for slot, cell in enumerate(cells, 1)]
    describe(args, tasks, cells)
    for issue in issues:
        print(f"Prerequisite: {issue}", file=sys.stderr)
    if not args.run:
        return int(bool(issues))
    if issues:
        parser.error("resolve the missing prerequisites before running the paid benchmark")
    args.claude = shutil.which("claude")
    if not args.claude or not os.getenv("ANTHROPIC_API_KEY"):
        parser.error("paid runs require Claude Code and ANTHROPIC_API_KEY")
    runs = PRIVATE / "runs"
    runs.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="large-", dir=runs))
    (root / "manifest.json").write_text(json.dumps({
        "seed": args.seed, "model": args.model, "stage_cap_usd": args.stage_cap_usd,
        "config_sha256": ab.sha256_file(args.config), "fox_sha256": ab.sha256_file(args.fox),
        "claude_version": ab._out([args.claude, "--version"]),
        "plugin_sha256": plugin_sha256(args.fox_dev),
        "gold_sha256": {name: ab.sha256_file(PRIVATE / "gold" / f"{name}.json") for name in tasks},
        "repositories": repos, "cells": cells,
    }, indent=2) + "\n")
    rows = []
    with (root / "results.jsonl").open("w") as results:
        for cell in cells:
            task = tasks[cell["task"]]
            row = run_cell(args, cell, task, repos[task["repo"]], gold[task["id"]], root)
            rows.append(row)
            results.write(json.dumps(row) + "\n")
            results.flush()
    summarize(rows)
    print(f"Results: {root}")
    return int(any("error" in row for row in rows))


if __name__ == "__main__":
    sys.exit(main())
