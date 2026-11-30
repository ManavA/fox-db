import hashlib
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from large_oracle import grade, grade_set


class GradeSetTests(unittest.TestCase):
    def test_requires_an_exact_json_set(self):
        gold = {"src/lib.rs:15:7", "src/io.rs:8:2"}
        self.assertTrue(grade_set('["src/io.rs:8:2", "src/lib.rs:15:7"]', gold)["pass"])
        self.assertEqual(grade_set('["src/io.rs:8:2"]', gold)["recall"], 0.5)
        self.assertEqual(grade_set('["src/io.rs:8:2", "extra"]', gold)["precision"], 0.5)
        for answer in ('[]', '"src/io.rs:8:2"', '[1]', '["src/io.rs:8:2", "src/io.rs:8:2"]',
                       '["src/io.rs:8:2", "src/lib.rs:15:7"] extra'):
            with self.subTest(answer=answer):
                self.assertFalse(grade_set(answer, gold)["pass"])


class GradeEditTests(unittest.TestCase):
    def test_requires_the_rename_and_no_other_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            source = checkout / "lib.rs"
            source.write_text("/// Use [old].\npub fn old() {}\n")
            lock = checkout / "Cargo.lock"
            lock.write_text("test lockfile\n")
            subprocess.run(["git", "init", "--quiet"], cwd=checkout, check=True)
            subprocess.run(["git", "add", "lib.rs", "Cargo.lock"], cwd=checkout, check=True)
            commit = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                      "commit", "--quiet", "--no-gpg-sign", "-m", "fixture"]
            subprocess.run(commit, cwd=checkout, check=True)
            revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=checkout, text=True).strip()
            command = [sys.executable, "-c", "pass"]
            task = {"kind": "edit", "rename": ["old", "new"], "anchor": "lib.rs",
                    "edit_command": command, "edit_test": command}
            gold = {"paths": ["lib.rs"], "revision": revision,
                    "lock_sha256": hashlib.sha256(lock.read_bytes()).hexdigest()}
            source.write_text("/// Use [old].\npub fn new() {}\n")
            self.assertFalse(grade(task, "", checkout, gold, os.environ)["pass"])
            source.write_text("/// Use [new].\npub fn new() {}\n")
            self.assertTrue(grade(task, "", checkout, gold, os.environ)["pass"])
            source.chmod(0o755)
            self.assertFalse(grade(task, "", checkout, gold, os.environ)["pass"])
