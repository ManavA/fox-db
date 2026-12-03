import tempfile
import unittest
from pathlib import Path

from scale import diff_dirs, edit_plan, parse_time_v, parse_trace, percentiles, probe

TIME_V = """\tCommand being timed: "fox index linux"
\tElapsed (wall clock) time (h:mm:ss or m:ss): {wall}
\tMaximum resident set size (kbytes): 4194304
"""


class ScaleTests(unittest.TestCase):
    def test_time_v_parse_reads_wall_and_peak_rss(self):
        self.assertEqual(parse_time_v(TIME_V.format(wall="1:02:03")), (3723.0, 4194304))
        wall, rss = parse_time_v(TIME_V.format(wall="4:05.50"))
        self.assertAlmostEqual(wall, 245.5)
        self.assertEqual(rss, 4194304)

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

    def test_diff_reports_first_differing_query_and_masks_only_named_lines(self):
        with tempfile.TemporaryDirectory() as t:
            a, b = Path(t, "a"), Path(t, "b")
            for d, (q1, ms) in ((a, ("x:1", "12 ms")), (b, ("x:2", "15 ms"))):
                (d / "q").mkdir(parents=True)
                (d / "q" / "000.txt").write_text(f"find x\n{ms}\n")
                (d / "q" / "001.txt").write_text(f"find y\n{q1}\n")
            self.assertEqual(diff_dirs(a, b)[0], "q/000.txt")
            self.assertEqual(diff_dirs(a, b, ["elapsed"]), ("q/001.txt", 2, "x:1", "x:2"))
            (b / "q" / "001.txt").write_text("find y\nx:1\n")
            self.assertIsNone(diff_dirs(a, b, ["elapsed"]))

    def test_trace_parse_turns_cumulative_stamps_into_stage_deltas(self):
        text = "ts parse 2.5s\nresolve: refs loaded 500ms\nts parse+store 10s\nresolve: scored 1.5s\ntotal: node insert 3s\nnoise\n"
        self.assertEqual(
            parse_trace(text),
            [("ts parse", 2.5), ("resolve: refs loaded", 0.5), ("ts parse+store", 7.5), ("resolve: scored", 1.0), ("total: node insert", 3.0)],
        )


if __name__ == "__main__":
    unittest.main()
