"""Tests of pages.py (`make rules` runs them)."""

import json
import tempfile
import unittest
from pathlib import Path

import pages
import store_aws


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


class Aws(unittest.TestCase):
    def test_a_stored_run_keeps_what_the_pages_show(self):
        row = {"lib": "lamelle", "slide": "svs", "status": "ok", "tiles_per_s": 1234.567, "host": "h"}
        lost = {"lib": "fastslide", "slide": "svs", "status": "error", "reason": "cannot open /work/x"}
        meta = {"fs": {"host": "h", "cpu": "c", "reps": 3}}
        got = store_aws.compact({"commit": {}, "run": {}, "meta": meta, "rows": [row, lost], "verify": []})
        self.assertEqual(got["meta"], {"fs": {"cpu": "c", "reps": 3}})
        self.assertNotIn("/work", json.dumps(got))
        self.assertEqual(dict(zip(got["columns"], got["values"][0]))["tiles_per_s"], 1235.0)

    def test_is_listed_before_the_later_commits(self):
        with tempfile.TemporaryDirectory() as d:
            stored, out = Path(d) / "aws", Path(d) / "site"
            stored.mkdir()
            (out / "data" / "runs").mkdir(parents=True)
            sha = "b" * 40
            commit = {"sha": sha, "ref": "0.4.0", "date": "2026-01-02T01:00:00+01:00", "message": "m"}
            (stored / f"{sha}.json").write_text(json.dumps({"commit": commit, "run": {"url": "u"}}))
            idx = [
                dict(entry("a" * 40), date="2026-01-01T00:00:00Z"),
                dict(entry(sha), date="2026-01-02T00:00:00Z"),
                dict(entry("c" * 40), date="2026-01-03T00:00:00Z"),
            ]
            got = pages.add_aws(idx, stored, out)
            self.assertEqual([(e["sha"][0], e["ref"]) for e in got][1:3], [("b", "develop"), ("b", "0.4.0")])
            self.assertEqual([e.get("machine") for e in got], [None, None, "aws", None])
            self.assertEqual(len(pages.add_aws(got, stored, out)), 4)
            self.assertTrue((out / "data" / "runs" / f"{sha}-aws.json").is_file())


if __name__ == "__main__":
    unittest.main()
