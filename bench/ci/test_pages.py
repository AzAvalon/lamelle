"""Tests of pages.py (`make rules` runs them)."""

import json
import tempfile
import unittest
from pathlib import Path

import pages


def entry(sha, ref="develop"):
    return {"sha": sha, "ref": ref, "file": f"runs/{sha}.json"}


class Artifacts(unittest.TestCase):
    def test_the_latest_attempt_of_each_family(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            for name in (
                "extra-9-1-bench-svs",
                "extra-9-1-bench-ndpi",
                "extra-9-2-bench-ndpi",
                "extra-9-1-bench-self",
                "other",
            ):
                (root / name).mkdir()
            got = {f: p.name for f, p in pages.latest_attempts(root).items()}
            self.assertEqual(got, {"svs": "extra-9-1-bench-svs", "ndpi": "extra-9-2-bench-ndpi"})

    def test_merges_every_family_and_storage(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            for fam, storage in (("svs", "fs"), ("svs", "bucket"), ("ndpi", "fs")):
                p = root / f"extra-9-1-bench-{fam}" / storage
                p.mkdir(parents=True)
                (p / "summary.json").write_text(
                    json.dumps({"meta": {storage: {"x": fam}}, "rows": [{"slide": fam}], "verify": [{}]})
                )
            run = pages.merge_run(root, {"sha": "a"}, {"url": "u"})
            self.assertEqual(len(run["rows"]), 3)
            self.assertEqual(len(run["verify"]), 3)
            self.assertEqual(set(run["meta"]), {"fs", "bucket"})


class Index(unittest.TestCase):
    def test_a_rerun_replaces_its_entry(self):
        idx = pages.merge_index([entry("a"), entry("b")], dict(entry("a"), date="new"))
        self.assertEqual([e["sha"] for e in idx], ["b", "a"])
        self.assertEqual(idx[-1]["date"], "new")

    def test_releases_kept_develop_capped(self):
        old = [entry(f"{i:040x}") for i in range(pages.DEVELOP_KEPT)]
        idx = pages.merge_index([entry("r" * 40, "0.1.0")] + old, entry("f" * 40))
        self.assertEqual(sum(e["ref"] == "develop" for e in idx), pages.DEVELOP_KEPT)
        self.assertEqual(idx[0]["ref"], "0.1.0")
        self.assertNotIn(old[0], idx)
        self.assertEqual(idx[-1]["sha"], "f" * 40)


if __name__ == "__main__":
    unittest.main()
