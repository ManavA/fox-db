import contextlib
import io
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import scale
from scale import build_queries, diff_dirs, edit_plan, masked, mem_available_kib, parse_trace, percentiles, probe, run_measured


CAP_MARKER = "(the scan stops at a size and time cap)"
CAP_STATUS = f"; partial at d1: counted in 3 of the 9 files naming it {CAP_MARKER}"


class ScaleTests(unittest.TestCase):
    def test_run_measured_reads_wall_and_peak_rss_of_the_child(self):
        grow = "b = bytearray(64 << 20); b[::4096] = b'x' * len(b[::4096]); print('ok')"
        code, out, _, wall, rss = run_measured([sys.executable, "-c", grow], None)
        self.assertEqual((code, out), (0, "ok\n"))
        self.assertGreater(rss, 64 << 10)
        self.assertGreater(wall, 0)

    def test_percentiles_use_per_query_medians(self):
        runs = [[i, i, 1000] for i in range(1, 21)]
        self.assertEqual(percentiles(runs), (10, 19))

    def test_edit_plan_is_deterministic_and_spread(self):
        files = [f"d{d:02}/f{i:03}.c" for d in range(30) for i in range(40)]
        a = edit_plan(list(reversed(files)), 100)
        self.assertEqual(a, edit_plan(files, 100))
        self.assertEqual(len(set(a)), 100)
        self.assertEqual(len({p.split("/")[0] for p in a}), 30)
        self.assertEqual(edit_plan(files, 1), [files[0]])
        self.assertNotEqual(probe(".c", 0, 1), probe(".c", 1, 1))
        self.assertIn("fn fox_scale_probe_2_3()", probe(".rs", 2, 3))

    def test_diff_reports_first_differing_query_and_masks_only_named_files(self):
        with tempfile.TemporaryDirectory() as t:
            a, b = Path(t, "a"), Path(t, "b")
            for d, (n, q1) in ((a, ("3 lines", "x:1")), (b, ("5 lines", "x:2"))):
                (d / "q").mkdir(parents=True)
                (d / "q" / "000.txt").write_text(f"impact x\n{n}{CAP_STATUS}\n")
                (d / "q" / "001.txt").write_text(f"find y\n{q1}\n")
            self.assertEqual(diff_dirs(a, b)[0], "q/000.txt")
            self.assertEqual(diff_dirs(a, b, ["time-capped-scan"]), ("q/001.txt", 2, b"x:1\n", b"x:2\n"))
            (b / "q" / "001.txt").write_text("find y\nx:1\n")
            self.assertIsNone(diff_dirs(a, b, ["time-capped-scan"]))
            self.assertEqual(masked(a, ["time-capped-scan"]), ["q/000.txt"])

    def test_query_output_preserves_bytes_and_rejects_failed_queries(self):
        q = {"cat": "find", "q": "x"}
        with patch.object(scale.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, b"x\r\n", b"")) as run:
            self.assertEqual(scale.fox_out(".", ".", {}, q), b"x\r\n")
            self.assertFalse(run.call_args.kwargs.get("text"))
        with patch.object(scale.subprocess, "run", return_value=subprocess.CompletedProcess([], 1, b"", b"failure")):
            with self.assertRaisesRegex(RuntimeError, "failure"):
                scale.fox_out(".", ".", {}, q)

    def test_dump_keeps_multiline_queries_in_single_headers(self):
        with tempfile.TemporaryDirectory() as t:
            args = scale.parser().parse_args([
                "dump", "--bin", ".", "--repo", ".", "--home", t,
                "--queries", "unused", "--out", t, "--queries-only",
            ])
            queries = [{"cat": "impact", "q": "x\n" + CAP_MARKER},
                       {"cat": "impact", "q": "x\ny"}]
            with patch.object(scale, "load_queries", return_value=queries), patch.object(scale, "fox_out", return_value=b"answer"):
                scale.cmd_dump(args)
            headers = [(Path(t, "q", f"{i:03}.txt")).read_bytes().split(b"\n") for i in range(2)]
            self.assertEqual([parts[1:] for parts in headers], [[b"answer"], [b"answer"]])
            self.assertNotEqual(headers[0][0], headers[1][0])
            self.assertEqual(masked(t, ["time-capped-scan"]), [])

    def test_diff_detects_byte_differences(self):
        with tempfile.TemporaryDirectory() as t:
            a, b = Path(t, "a"), Path(t, "b")
            a.mkdir()
            b.mkdir()
            for left, right in ((b"same\r\n", b"same\n"), (b"x\xff", b"x\xfe")):
                (a / "row").write_bytes(left)
                (b / "row").write_bytes(right)
                self.assertEqual(diff_dirs(a, b)[:2], ("row", 1))

    def test_equality_minimum_counts_only_distinct_unmasked_queries(self):
        with tempfile.TemporaryDirectory() as t:
            a, b = Path(t, "a"), Path(t, "b")
            for d in (a, b):
                (d / "q").mkdir(parents=True)
                (d / "store.txt").write_text("equal store")
                for name, header in (("000", "find x"), ("001", "find x"), ("002", "impact y")):
                    cap = CAP_STATUS if name == "002" else "answer"
                    (d / "q" / f"{name}.txt").write_text(f"{header}\n{cap}\n")
            args = [str(a), str(b), "--mask", "time-capped-scan", "--min-queries"]
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(scale.cmd_diff(scale.parser().parse_args(["diff", *args, "2"])), 1)
                self.assertEqual(scale.cmd_diff(scale.parser().parse_args(["diff", *args, "1"])), 0)

    def test_mask_leaves_store_files_and_other_query_kinds_in_comparison(self):
        with tempfile.TemporaryDirectory() as t:
            a, b = Path(t, "a"), Path(t, "b")
            for d in (a, b):
                (d / "q").mkdir(parents=True)
            for rel, header in (("store.txt", "row"), ("q/000.txt", "find x"), ("q/001.txt", "impact x")):
                cap = CAP_MARKER if header.startswith("impact ") else CAP_STATUS
                (a / rel).write_text(f"{header}\na{cap}\n")
                (b / rel).write_text(f"{header}\nb{cap}\n")
                self.assertEqual(diff_dirs(a, b, ["time-capped-scan"])[0], rel)
                (a / rel).unlink()
                (b / rel).unlink()

    def test_trace_parse_turns_cumulative_stamps_into_stage_deltas(self):
        text = "ts parse 2.5s\nresolve: refs loaded 500ms\nts parse+store 10s\nresolve: scored 1.5s\ntotal: node insert 3s\nnoise\n"
        self.assertEqual(
            parse_trace(text),
            [("ts parse", 2.5), ("resolve: refs loaded", 0.5), ("ts parse+store", 7.5), ("resolve: scored", 1.0), ("total: node insert", 3.0)],
        )

    def test_every_usage_line_in_the_docstring_parses(self):
        lines = [l.strip() for l in scale.__doc__.splitlines() if l.strip().startswith("scale.py ")]
        self.assertEqual({l.split()[1] for l in lines}, {"index", "queries", "latency", "edits", "dump", "diff"})
        for line in lines:
            argv = re.sub(r"\[[^]]*\]", "", line).split()[1:]
            scale.parser().parse_args(argv)
            for opt in re.findall(r"\[([^]]*)\]", line):
                scale.parser().parse_args(argv + opt.replace("...", "").split())

    def test_mem_available_reads_meminfo(self):
        text = "MemTotal:       131072000 kB\nMemFree:         2000000 kB\nMemAvailable:   48000000 kB\n"
        self.assertEqual(mem_available_kib(text), 48000000)
        self.assertIsNone(mem_available_kib("MemTotal: 1 kB\n"))

    def test_query_set_has_per_kind_queries_of_each_kind(self):
        names = [f"symbol_name_{i:04}" for i in range(400)]
        deg = [(f"hub_{i:04}", 1000 - i) for i in range(300)]
        paths = [f"src/d{i % 7}/file_{i:03}.rs" for i in range(120)]
        for per_kind in (50, 70):
            qs = build_queries(names, deg, paths, 7, per_kind)
            self.assertEqual(qs, build_queries(names, deg, paths, 7, per_kind))
            for cat in ("find", "callers", "impact"):
                self.assertEqual(sum(q["cat"] == cat for q in qs), per_kind)
            for cat in ("callers", "impact"):
                self.assertEqual(sum(q["cat"] == cat and q["q"] < "hub_0100" for q in qs), per_kind // 5)


if __name__ == "__main__":
    unittest.main()
