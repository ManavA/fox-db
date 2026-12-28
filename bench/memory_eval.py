#!/usr/bin/env python3
"""Compare decisions from Fox context in two fixed, local tasks."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def evaluate(fox):
    with tempfile.TemporaryDirectory() as directory:
        home = Path(directory)
        env = dict(os.environ, HOME=str(home), FOXDB_HOME=str(home / "store"), FOXDB_NO_GLOBAL="1")
        project = home / "project"
        project.mkdir()
        (project / "worker.rs").write_text("fn checkpoint() {}\n")

        def run(*args, payload=None):
            proc = subprocess.run(
                [fox, *args], cwd=project, env=env, text=True, check=True,
                input=json.dumps(payload) if payload is not None else None, capture_output=True,
            )
            return proc.stdout

        def note(text, *args):
            return run("mem", "note", text, *args).split()[1]

        def contexts():
            return (
                run("mem", "brief"),
                run("hook", "memory-context", payload={"error": "CHECKPOINT_MISSING"}),
            )

        def score(evidence):
            tasks = [
                # Pick the format from the earlier decision.
                ("format Indigo", "format Amber"),
                # Pick the recovery action from the earlier failed attempt.
                ("rebuild the checkpoint", "retry the batch"),
            ]
            return {
                "success": sum(expected in text and old not in text for text, (expected, old) in zip(evidence, tasks)),
                "wrong_old_choice": sum(old in text for text, (_, old) in zip(evidence, tasks)),
                "context_tokens_estimate": sum((len(text.encode()) + 3) // 4 for text in evidence),
                "tasks": len(tasks),
            }

        run("index", "--quiet")
        empty = contexts()
        old = note("Use format Amber", "--kind", "decision", "--reason", "The old reader accepts Amber")
        note("For CHECKPOINT_MISSING, retry the batch", "--kind", "how-to", "--error", "CHECKPOINT_MISSING",
             "--file", "worker.rs")
        prior = contexts()
        note("Use format Indigo", "--kind", "decision", "--reason", "The reader now accepts Indigo", "--supersedes", old)
        (project / "worker.rs").write_text("fn checkpoint_v2() {}\n")
        note("Retrying lost work. For CHECKPOINT_MISSING, rebuild the checkpoint", "--kind", "failed",
             "--error", "CHECKPOINT_MISSING", "--file", "worker.rs")
        current = contexts()
        return {"without_notes": score(empty), "old_notes_only": score(prior), "current_notes": score(current)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fox", type=Path, default=Path("target/release/fox"))
    args = parser.parse_args()
    result = evaluate(str(args.fox.resolve()))
    print(json.dumps(result, indent=2))
    if result["current_notes"]["success"] != 2 or result["current_notes"]["wrong_old_choice"]:
        raise SystemExit(1)
