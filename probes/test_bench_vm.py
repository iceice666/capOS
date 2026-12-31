"""Offline checks for the two VM benchmark CSVs."""

import contextlib
import csv
import io
import runpy
import tempfile
import unittest
from pathlib import Path

bench = runpy.run_path(str(Path(__file__).with_name("bench-vm.py")))


class BenchmarkReport(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.directory = Path(tmp.name)
        self.vm = [
            dict(case=case, total_ms=10, rss_mib=25, prepare_ms=1, boot_ms=1,
                 first_ms=1, finish_ms=1, tmp_mib=0, normalize_ms=0, repeat_ms=1, diff_ms=1)
            for _ in range(30) for case in bench["CASES"]
        ]
        self.profiles = [
            dict(case=case, total_ms=ms, rss_mib=50, rebuilds=builds)
            for _ in range(30)
            for case, ms, builds in [("plain", 10, 1), ("miss", 15, 1), ("hit", 7, 0), ("five", 20, 1)]
        ]

    def report(self):
        for name, rows in [("vm", self.vm), ("profiles", self.profiles)]:
            with (self.directory / f"bench-{name}.csv").open("w", newline="") as stream:
                writer = csv.DictWriter(stream, fieldnames=rows[0])
                writer.writeheader()
                writer.writerows(rows)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            bench["verify"](self.directory, 30)
        return out.getvalue()

    def test_full_sample_keeps_outliers_and_counts_extra_compilations(self):
        self.vm[0]["total_ms"] = 1000
        self.vm[5]["total_ms"] = 20
        self.profiles[3]["rebuilds"] = 2
        report = self.report()
        self.assertIn("| empty | 30 | 10.000 | 20.000 | 1000.000 |", report)
        self.assertIn("31/150", report)
        self.assertIn("break even: 2", report)
        self.assertIn("30.000 ms (60.0%)", report)

    def test_exact_break_even_uses_unrounded_csv_times(self):
        for row in self.profiles:
            row["total_ms"] = {"plain": 10, "miss": 10.3, "hit": 9.9, "five": 20}[row["case"]]
        self.assertIn("break even: 3", self.report())

    def test_hit_without_savings(self):
        for row in self.profiles:
            if row["case"] == "hit":
                row["total_ms"] = 10
        self.assertIn("do not save time", self.report())

    def test_wrong_counts_or_invalid_samples_fail(self):
        for rows, index, key, bad in [
            (self.vm, 1, "case", "empty"),
            (self.vm, 1, "diff_ms", ""),
            (self.vm, 0, "total_ms", "nan"),
            (self.profiles, 2, "rebuilds", 1),
            (self.profiles, 3, "rebuilds", 6),
        ]:
            original = rows[index][key]
            rows[index][key] = bad
            with self.subTest(key=key, bad=bad), self.assertRaises(ValueError):
                self.report()
            rows[index][key] = original
        self.profiles.pop()
        with self.assertRaises(ValueError):
            self.report()


if __name__ == "__main__":
    unittest.main()
