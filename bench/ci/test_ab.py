"""Tests of ab.py: python3 -m unittest discover -s bench/ci -p 'test_*.py'"""
import json
import os
import tempfile
import unittest

import ab


def rec(side, tps, p95=5.0, p99=9.0, mem=500.0, **kw):
    r = {"kind": "run", "side": side, "status": "ok", "lib": "lamelle", "slide": "svs",
         "scenario": "random", "storage": "fs", "variant": "plain", "threads": 4, "pass": "warm",
         "tiles_per_s": tps, "lat_p95_ms": p95, "lat_p99_ms": p99, "rss_peak_mib": mem}
    r.update(kw)
    return r


class Judge(unittest.TestCase):
    def test_noise_is_not_flagged(self):
        j = ab.judge("tiles_per_s", +1, 0.05, [1000, 1010, 990], [985, 1005, 995])
        self.assertIsNone(j["verdict"])

    def test_a_clear_slowdown_is_flagged_worse(self):
        j = ab.judge("tiles_per_s", +1, 0.05, [1000, 1010, 990], [800, 810, 790])
        self.assertEqual(j["verdict"], "worse")
        self.assertAlmostEqual(j["ratio"], 0.8)

    def test_overlapping_ranges_are_not_flagged(self):
        # median 20 % lower, but one PR repetition beats a base one: the bound is the spread
        j = ab.judge("tiles_per_s", +1, 0.05, [1000, 1000, 600], [800, 800, 1100])
        self.assertIsNone(j["verdict"])

    def test_lower_latency_is_better(self):
        j = ab.judge("lat_p99_ms", -1, 0.25, [20, 21, 20], [10, 11, 10])
        self.assertEqual(j["verdict"], "better")

    def test_sub_millisecond_tails_are_never_flagged(self):
        j = ab.judge("lat_p95_ms", -1, 0.15, [0.2, 0.2, 0.2], [0.6, 0.6, 0.6])
        self.assertIsNone(j["verdict"])


class Report(unittest.TestCase):
    def test_report_from_a_matrix_directory(self):
        with tempfile.TemporaryDirectory() as d:
            rows = [rec("base", 1000), rec("base", 1005), rec("pr", 700), rec("pr", 705),
                    rec("base", 50, slide="ndpi"), rec("pr", 50, slide="ndpi", status="error", reason="open")]
            with open(os.path.join(d, "results.jsonl"), "w") as f:
                f.write("\n".join(json.dumps(r) for r in rows) + "\n")
            cells, missing = ab.analyse(ab.records([d]))
            text = ab.markdown(cells, missing)
        self.assertIn("**1 worse**", text)
        self.assertIn("| svs | random | file | 4 | warm | tiles/s |", text)
        self.assertEqual(len(missing), 1)
        self.assertIn("pr: error open", missing[0][1])
        # measured on the base, failing on the PR: counted first, never neutral
        self.assertIn("**1 cells measured on the base fail on the pull request.**", text)

    def test_blocking_and_async_are_two_cells(self):
        rows = [rec("base", 1000), rec("base", 1002), rec("pr", 1001), rec("pr", 1003),
                rec("base", 900, api="async"), rec("base", 902, api="async"),
                rec("pr", 600, api="async"), rec("pr", 602, api="async")]
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "results.jsonl"), "w") as f:
                f.write("\n".join(json.dumps(r) for r in rows) + "\n")
            cells, missing = ab.analyse(ab.records([d]))
            text = ab.markdown(cells, missing)
        self.assertEqual(len(cells), 2)
        self.assertIn("| svs | random | file async | 4 | warm | tiles/s |", text)

    def test_the_disk_cache_has_cells_of_its_own(self):
        rows = [rec("base", 100, storage="bucket"), rec("base", 101, storage="bucket"),
                rec("pr", 100, storage="bucket"), rec("pr", 101, storage="bucket"),
                rec("base", 900, storage="bucket", variant="dc"), rec("base", 902, storage="bucket", variant="dc"),
                rec("pr", 600, storage="bucket", variant="dc"), rec("pr", 602, storage="bucket", variant="dc")]
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "results.jsonl"), "w") as f:
                f.write("\n".join(json.dumps(r) for r in rows) + "\n")
            cells, missing = ab.analyse(ab.records([d]))
            text = ab.markdown(cells, missing)
        self.assertEqual(len(cells), 2)
        self.assertIn("| svs | random | S3 + disk cache | 4 | warm | tiles/s |", text)

    def test_s3_requests_of_the_bucket_runs_are_summed(self):
        rs = [rec("base", 100, storage="bucket", s3_requests=300, s3_open_requests=4),
              rec("pr", 100, storage="bucket", s3_requests=200, s3_open_requests=3),
              rec("pr", 100, s3_requests=999)]
        self.assertEqual(ab.s3_requests(rs), (500, 7))
        self.assertIsNone(ab.s3_requests(rs[2:]))
        text = ab.markdown(*ab.analyse(rs), ab.s3_requests(rs))
        self.assertIn("S3 requests of the bucket runs: 507 (500 for the reads, 7 for the opens)", text)
        self.assertNotIn("S3 requests", ab.markdown(*ab.analyse(rs[2:]), ab.s3_requests(rs[2:])))

    def test_a_zero_median_is_reported_not_a_crash(self):
        rows = [rec("base", 1000), rec("base", 1001), rec("pr", 0), rec("pr", 0)]
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "results.jsonl"), "w") as f:
                f.write("\n".join(json.dumps(r) for r in rows) + "\n")
            text = ab.markdown(*ab.analyse(ab.records([d])))
        self.assertIn("**1 worse**", text)


if __name__ == "__main__":
    unittest.main()
