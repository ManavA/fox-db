"""Compiler and Cargo metadata oracles for the pinned large-repository suite."""

import argparse
import collections
import hashlib
import json
import os
import re
import subprocess
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PRIVATE = ROOT / "private"
SPEC = ROOT / "large_repos.toml"
MARKER = "foxdb eval probe "


def grade_set(answer, expected):
    try:
        items = json.loads(answer)
    except (ValueError, TypeError):
        items = None
    valid = (isinstance(items, list) and all(isinstance(item, str) for item in items)
             and len(set(items)) == len(items))
    found = set(items) if valid else set()
    hits = len(found & expected)
    precision = hits / len(found) if found else 0.0
    recall = hits / len(expected) if expected else float(valid and not found)
    return {"precision": precision, "recall": recall,
            "f1": 2 * precision * recall / (precision + recall) if hits else float(recall == 1 and not found),
            "pass": valid and found == expected}


def checked(args, cwd, env=None):
    proc = subprocess.run(args, cwd=cwd, env=env, capture_output=True, timeout=1800)
    if proc.returncode:
        output = proc.stderr.decode(errors="replace") + proc.stdout.decode(errors="replace")
        raise RuntimeError(f"{' '.join(args)} failed in {cwd.name}:\n{output[-6000:]}")
    return proc.stdout


def tracked(checkout, *args):
    return checked(["git", *args], checkout).decode().rstrip("\0").split("\0")


def lock_digest(checkout):
    path = checkout / "Cargo.lock"
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None


def task_digest(task, repo):
    data = json.dumps([task, repo], sort_keys=True).encode()
    return hashlib.sha256(data).hexdigest()


def grade(task, answer, checkout, gold, env):
    if task["kind"] == "set":
        return grade_set(answer, set(gold["items"]))

    old, new = task["rename"]
    definition = checkout / task["anchor"]
    names = definition.read_text() if definition.is_file() else ""
    okay = bool(re.search(rf"\bfn\s+{re.escape(new)}\b", names)
                and not re.search(rf"\bfn\s+{re.escape(old)}\b", names))
    reason = "renamed definition missing or original definition retained"
    if okay:
        base = gold["revision"]
        changed = set(tracked(checkout, "diff", "--name-only", "-z", base)) - {""}
        extra = set(tracked(checkout, "ls-files", "--others", "--exclude-standard", "-z")) - {""}
        metadata_changes = checked(["git", "diff", "--summary", base], checkout)
        okay = (changed == set(gold["paths"]) and not extra and not metadata_changes
                and lock_digest(checkout) == gold["lock_sha256"])
        reason = "unexpected modified or untracked paths, file modes, or Cargo.lock"
    if okay:
        reason = "changes outside the requested identifier rename"
        pattern = rb"\b" + re.escape(old.encode()) + rb"\b"
        for name in changed:
            previous = checked(["git", "show", f"{base}:{name}"], checkout)
            path = checkout / name
            if path.is_symlink() or not path.is_file():
                okay = False
                break
            if re.sub(pattern, new.encode(), previous) != path.read_bytes():
                okay = False
                break
    if okay:
        reason = ""
        for command in (task["edit_command"], task["edit_test"]):
            try:
                checked(command, checkout, env)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                okay, reason = False, str(error)
                break
    return {"pass": okay, "precision": float(okay), "recall": float(okay), "f1": float(okay),
            "grade_detail": reason}


def dependency_gold(checkout, repo, tasks, env):
    metadata = json.loads(checked(repo["metadata"], checkout, env))
    members = set(metadata["workspace_members"])
    names = {pkg["id"]: pkg["name"] for pkg in metadata["packages"] if pkg["id"] in members}
    reverse = collections.defaultdict(set)
    for node in metadata["resolve"]["nodes"]:
        if node["id"] in members:
            for dependency in node["deps"]:
                if dependency["pkg"] in members and any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                    reverse[names[dependency["pkg"]]].add(names[node["id"]])

    result = {}
    for task in tasks:
        seed = task["seed_crate"]
        if seed not in names.values():
            raise ValueError(f"unknown workspace crate {seed}")
        seen, pending = {seed}, [seed]
        while pending:
            deps = reverse[pending.pop()] - seen
            seen.update(deps)
            pending.extend(deps)
        result[task["id"]] = {"items": sorted(seen - {seed} - set(task.get("exclude", [])))}
    return result


def identifier_end(line, column, name):
    """Find the named token inside the primary rustc span."""
    match = re.search(rb"\b" + re.escape(name.encode()) + rb"\b", line[column:])
    return (column + match.start(), column + match.end()) if match else None


def generic_suffix(text):
    if not text.startswith(b"<"):
        return text
    depth = 0
    for index, character in enumerate(text):
        if character == ord("<"):
            depth += 1
        elif character == ord(">"):
            depth -= 1
            if depth == 0:
                return text[index + 1:].lstrip()
    return b""


def probe_gold(checkout, repo, tasks, env):
    original = {}
    insertions = collections.defaultdict(list)
    collected = {task["id"]: set() for task in tasks}
    by_id = {task["id"]: task for task in tasks}
    try:
        for task in tasks:
            path = task["anchor"]
            if path not in original:
                original[path] = (checkout / path).read_bytes()
            source = original[path]
            declaration = re.search(task["declaration"].encode(), source, re.MULTILINE)
            if declaration is None:
                raise ValueError(f"{task['id']}: probe declaration missing")
            offset = declaration.start()
            row = source.count(b"\n", 0, offset) + 1
            col = offset - (source.rfind(b"\n", 0, offset) + 1)
            attribute = f'#[deprecated(note = "{MARKER}{task["id"]}")] '.encode()
            insertions[path].append((offset, row, col, attribute))

        for path, entries in insertions.items():
            source = original[path]
            for offset, _, _, attribute in sorted(entries, reverse=True):
                source = source[:offset] + attribute + source[offset:]
            (checkout / path).write_bytes(source)

        diagnostics = checked(repo["check"] + ["--message-format=json"], checkout, env)
        for raw in diagnostics.splitlines():
            message = json.loads(raw)
            if message.get("reason") != "compiler-message":
                continue
            diagnostic = message["message"]
            code = diagnostic.get("code")
            if not code or code["code"] != "deprecated" or MARKER not in diagnostic["message"]:
                continue
            task_id = diagnostic["message"].rsplit(MARKER, 1)[1]
            task = by_id[task_id]
            for span in diagnostic["spans"]:
                path = span["file_name"]
                if not span["is_primary"] or Path(path).is_absolute() or not (checkout / path).is_file():
                    continue
                # No newline was inserted. Map the diagnostic byte column back to the pinned tree.
                row = span["line_start"]
                source = original.get(path)
                if source is None:
                    source = (checkout / path).read_bytes()
                first = source.splitlines()[row - 1]
                emitted = span["text"][0]["text"]
                col = len(emitted[:span["column_start"] - 1].encode())
                for _, probe_row, probe_col, attribute in sorted(insertions.get(path, []), reverse=True):
                    if row == probe_row and col >= probe_col + len(attribute):
                        col -= len(attribute)
                token = identifier_end(first, col, task["symbol"])
                if token is None or token[0] >= col + span["byte_end"] - span["byte_start"]:
                    continue
                tail = b"\n".join(source.splitlines()[row - 1:])
                tail = tail[token[1]:].lstrip()
                if task["probe"] == "impl":
                    match = re.match(rb"for\b", generic_suffix(tail))
                else:
                    if tail.startswith(b"::<"):
                        tail = generic_suffix(tail[2:])
                    match = tail.startswith(b"(")
                if match:
                    collected[task_id].add(f"{path}:{row}:{token[0] + 1}")
    finally:
        for path, source in original.items():
            (checkout / path).write_bytes(source)
    return {key: {"items": sorted(items)} for key, items in collected.items()}


def edit_gold(checkout, task, repo, env, output):
    old, new = task["rename"]
    pattern = re.compile(rb"\b" + re.escape(old.encode()) + rb"\b")
    previous = {}
    try:
        for name in tracked(checkout, "ls-files", "-z", "--", "*.rs"):
            path = checkout / name
            data = path.read_bytes()
            replacement, count = pattern.subn(new.encode(), data)
            if count:
                previous[name] = data
                path.write_bytes(replacement)
        gold = {"paths": sorted(previous), "revision": repo["revision"], "lock_sha256": lock_digest(checkout)}
        result = grade(task, "", checkout, gold, env)
        if not result["pass"]:
            raise ValueError(f"{task['id']}: {result['grade_detail']}")
        output.with_suffix(".patch").write_bytes(checked(["git", "diff", "HEAD"], checkout))
    finally:
        for name, data in previous.items():
            (checkout / name).write_bytes(data)
    if grade(task, "", checkout, gold, env)["pass"]:
        raise ValueError(f"{task['id']}: unchanged checkout passed")
    return gold


def verify_sets(result):
    for task_id, gold in result.items():
        items = gold["items"]
        if not items or not grade_set(json.dumps(items), set(items))["pass"]:
            raise ValueError(f"{task_id}: empty or rejected gold")
        for decoy in (items[1:], items + ["bogus"], items + items[:1]):
            if grade_set(json.dumps(decoy), set(items))["pass"]:
                raise ValueError(f"{task_id}: accepted a decoy")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", choices=["rust-analyzer", "tokio"])
    args = parser.parse_args()
    spec = tomllib.loads(SPEC.read_text())
    gold_dir = PRIVATE / "gold"
    gold_dir.mkdir(parents=True, exist_ok=True)
    for name, repo in spec["repos"].items():
        if args.repo and name != args.repo:
            continue
        source = PRIVATE / "repos" / name
        if checked(["git", "rev-parse", "HEAD"], source).decode().strip() != repo["revision"]:
            raise ValueError(f"{name}: unexpected source revision")
        tasks = [task for task in spec["task"] if task["repo"] == name]
        env = os.environ | {"CARGO_TARGET_DIR": str(PRIVATE / f"target-{name}")}
        with tempfile.TemporaryDirectory(prefix=f"oracle-{name}-", dir=PRIVATE) as directory:
            checkout = Path(directory) / name
            checked(["git", "clone", "--quiet", "--shared", str(source), str(checkout)], PRIVATE)
            lockfile = source / "Cargo.lock"
            if lockfile.exists():
                (checkout / lockfile.name).write_bytes(lockfile.read_bytes())
            if name == "tokio":
                (gold_dir / f"{name}.Cargo.lock").write_bytes(lockfile.read_bytes())
            result = dependency_gold(checkout, repo, [t for t in tasks if "seed_crate" in t], env)
            result.update(probe_gold(checkout, repo, [t for t in tasks if "probe" in t], env))
            verify_sets(result)
            for task in tasks:
                key = task["id"]
                output = gold_dir / f"{key}.json"
                gold = edit_gold(checkout, task, repo, env, output) if task["kind"] == "edit" else result[key]
                gold["task_sha256"] = task_digest(task, repo)
                output.write_text(json.dumps(gold, indent=2) + "\n")
                print(f"{key}: PASS ({len(gold.get('items', gold.get('paths', [])))} entries)", flush=True)


if __name__ == "__main__":
    main()
