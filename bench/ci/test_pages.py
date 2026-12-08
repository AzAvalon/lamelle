"""Tests of pages.py (`make lint` runs them)."""

import json
import tempfile
import unittest
from pathlib import Path

import pages


def row(slide, lib, tps, scenario="viewer", threads=1, status="ok", storage="fs", pass_="warm"):
    return {
        "slide": slide,
        "lib": lib,
        "storage": storage,
        "variant": "plain",
        "scenario": scenario,
        "threads": threads,
        "pass": pass_,
        "status": status,
        "tiles_per_s": tps,
    }


class Ratios(unittest.TestCase):
    def test_geometric_mean_of_the_scenarios_both_read(self):
        rows = [
            row("svs", "lamelle", 400),
            row("svs", "openslide", 100),
            row("svs", "lamelle", 100, scenario="random"),
            row("svs", "openslide", 100, scenario="random"),
        ]
        self.assertEqual(pages.ratios(rows), {"svs": {"openslide": 2.0}})

    def test_not_comparable_cold_and_bucket_are_left_out(self):
        rows = [
            row("svs", "lamelle", 400),
            row("svs", "fastslide", 0, status="not_comparable"),
            row("svs", "openslide", 1, pass_="cold"),
            row("svs", "openslide", 1, storage="bucket"),
        ]
        self.assertEqual(pages.ratios(rows), {})

    def test_overall_over_every_slide(self):
        self.assertEqual(
            pages.overall({"a": {"openslide": 4.0}, "b": {"openslide": 1.0}, "c": {}}, "openslide"),
            2.0,
        )
        self.assertIsNone(pages.overall({"a": {}}, "fastslide"))


class Charts(unittest.TestCase):
    def test_series_and_passes(self):
        rows = [
            dict(row("svs", "lamelle", 500), variant="plain"),
            dict(row("svs", "lamelle", 300, storage="bucket"), variant="dc"),
            dict(row("svs", "openslide", None, status="n/a", pass_=None)),
            dict(row("svs", "fastslide", 0, status="not_comparable", pass_="cold")),
        ]
        pts = pages.chart_points(rows)
        self.assertIn(["svs", "viewer", 1, "warm", 0, "ok", 500], pts)
        self.assertIn(["svs", "viewer", 1, "warm", 2, "ok", 300], pts)
        # not read: shown in both passes
        self.assertIn(["svs", "viewer", 1, "warm", 3, "n/a", None], pts)
        self.assertIn(["svs", "viewer", 1, "cold", 3, "n/a", None], pts)
        svg = pages.bar_chart(pts, "warm")
        self.assertIn("lamelle, S3 + disk cache: 300 tiles/s", svg)
        self.assertIn("does not read it", svg)
        self.assertIn("n/c: reads another image", pages.bar_chart(pts, "cold"))


class History(unittest.TestCase):
    def test_a_rerun_replaces_its_entry(self):
        h = [{"id": "0.1.0", "x": 1}, {"id": "develop-a", "x": 2}]
        merged = pages.merge_history(h, {"id": "0.1.0", "x": 3})
        self.assertEqual([e["id"] for e in merged], ["develop-a", "0.1.0"])
        self.assertEqual(merged[-1]["x"], 3)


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


class Markdown(unittest.TestCase):
    def test_table_heading_list_and_escaping(self):
        md = "# lamelle-bench: <host>\n\n- **bold** `code`\n\n| a | b |\n|---|---:|\n| x | **1** |\n"
        out = pages.markdown(md)
        self.assertIn("<h3>lamelle-bench: &lt;host&gt;</h3>", out)
        self.assertIn("<li><b>bold</b> <code>code</code></li>", out)
        self.assertIn('<td class="n"><b>1</b></td>', out)
        self.assertNotIn("<host>", out)

    def test_release_names_are_path_segments(self):
        self.assertTrue(pages.VERSION.match("0.2.0-rc.1"))
        for bad in ("../x", "a/b", "", ".hidden"):
            self.assertFalse(pages.VERSION.match(bad), bad)


class Site(unittest.TestCase):
    def test_writes_index_develop_and_releases(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d)
            run = {
                "id": "0.1.0",
                "kind": "release",
                "ref": "0.1.0",
                "sha": "a" * 40,
                "date": "2026-12-07",
                "run_url": "https://example.invalid/run",
                "ratios": {"svs": {"openslide": 6.3, "fastslide": 1.4}},
                "reports": {"svs": {"fs": "# r\n\n| a |\n|---|\n| 1 |\n"}},
            }
            history = [{k: run[k] for k in ("id", "kind", "ref", "sha", "date", "run_url", "ratios")}]
            pages.write_site(out, history, {"0.1.0": run, "develop": dict(run, id="develop", kind="develop", ref="develop")})
            self.assertIn("releases/0.1.0/", (out / "index.html").read_text())
            self.assertIn("×6.30", (out / "releases/0.1.0/index.html").read_text())
            self.assertTrue((out / "develop/index.html").is_file())
            line = (out / "data/history.jsonl").read_text().splitlines()[0]
            self.assertEqual(json.loads(line)["ref"], "0.1.0")


if __name__ == "__main__":
    unittest.main()
