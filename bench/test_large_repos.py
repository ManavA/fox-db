import json
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from large_repos import run_cell


class RunCellTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        private = self.root / "private"
        source = private / "repos" / "fixture"
        source.mkdir(parents=True)
        (source / "Cargo.lock").write_text("fixture lockfile\n")
        (source / "lib.rs").write_text("pub fn fixture() {}\n")
        subprocess.run(["git", "init", "--quiet"], cwd=source, check=True)
        subprocess.run(["git", "add", "."], cwd=source, check=True)
        subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                        "commit", "--quiet", "--no-gpg-sign", "-m", "fixture"], cwd=source, check=True)
        self.revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
        private_patch = patch("large_repos.PRIVATE", private)
        private_patch.start()
        self.addCleanup(private_patch.stop)

    def run_fixture(self, payload, actions=""):
        claude = self.root / "claude-fixture"
        response = shlex.quote(json.dumps(payload))
        claude.write_text(f"#!/bin/sh\nset -eu\n{actions}\nprintf '%s\\n' {response}\n")
        claude.chmod(0o755)
        args = SimpleNamespace(fox="/bin/true", claude=str(claude), model=None, stage_cap_usd=0.25, timeout=30)
        task = {"repo": "fixture", "kind": "set", "prompts": ["Investigate", "Report"], "fresh_sessions": True}
        cell = {"slot": 1, "arm": "none"}
        return run_cell(args, cell, task, {"revision": self.revision}, {"items": ["fixture"]}, self.root)

    def test_staged_set_can_write_handoff_notes_but_cannot_change_source(self):
        payload = {"result": '["fixture"]'}
        self.assertTrue(self.run_fixture(payload, 'echo notes > "$TMPDIR/notes"')["pass"])
        row = self.run_fixture(payload, 'echo changed >> lib.rs')
        self.assertFalse(row["pass"])
        self.assertIn("modified the source checkout", row["grade_detail"])

    def test_malformed_claude_results_are_recorded_as_failed_cells(self):
        for payload in ([], {"result": []}, {"usage": {"input_tokens": "13"}}, {"total_cost_usd": float("inf")}):
            with self.subTest(payload=payload):
                row = self.run_fixture(payload)
                self.assertFalse(row["pass"])
                self.assertEqual(row["error"], "Claude stage 1 failed")
                self.assertTrue(row["stages"][0]["parse_error"])
