"""Test of tables.py (`make rules` runs it)."""

import unittest

import tables


class BenchMd(unittest.TestCase):
    def test_bench_md_matches_the_result_files(self):
        text = (tables.ROOT / "BENCH.md").read_text(encoding="utf-8")
        self.assertTrue(tables.render(text) == text, "run: python3 -I bench/ci/tables.py")


if __name__ == "__main__":
    unittest.main()
