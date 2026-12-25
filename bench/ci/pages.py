"""The benchmark site (GitHub Pages): bench/pages/ and the runs it shows.

bench.yml's `pages` job runs this after the `compare` jobs, on a push to develop or a published
release. It merges the summaries of the run (one artifact a family of formats, `fs/` and
`bucket/` each with a `summary.json`) into one run, fetches the runs the live site already holds,
and writes the whole site again:

    index.html, commit.html, bench.js, bench.css    bench/pages/
    data/index.json                                 the runs, oldest first
    data/runs/<commit>.json                         one run: commit, run, meta, rows, verify
    data/runs/<commit>-aws.json                     the same benchmark of that commit on AWS

A release is a run whose `ref` is its tag: every release is kept; of develop, the last
DEVELOP_KEPT runs. The live site is the only store: a 404 on data/index.json is the first deploy,
any other failure stops the job, so a deploy never drops the runs. The runs on AWS are made by hand
and kept in the repository (bench/results/aws/, written by store_aws.py): each deploy adds them.

Python standard library only; no network but the GETs of the live site.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import urllib.error
import urllib.request
from datetime import datetime
from pathlib import Path

PAGES = Path(__file__).resolve().parent.parent / "pages"
AWS = Path(__file__).resolve().parent.parent / "results" / "aws"
# about 1.6 MB a run
DEVELOP_KEPT = 100
SHA = re.compile(r"^[0-9a-f]{40}$")
ARTIFACT = re.compile(r"^extra-\d+-(\d+)-bench-(.+)$")


def latest_attempts(root: Path) -> dict[str, Path]:
    """Family -> its artifact directory (`extra-<run>-<attempt>-bench-<family>`), of the latest
    attempt: re-running the failed jobs of a run leaves the others' artifacts of attempt 1."""
    best: dict[str, tuple[int, Path]] = {}
    for d in root.iterdir():
        m = ARTIFACT.match(d.name)
        if d.is_dir() and m and m.group(2) != "self":
            attempt, family = int(m.group(1)), m.group(2)
            if family not in best or attempt > best[family][0]:
                best[family] = (attempt, d)
    return {family: d for family, (_, d) in best.items()}


def merge_run(root: Path, commit: dict, run: dict) -> dict:
    """One run from every family's summaries: meta merged, rows and verify concatenated."""
    meta: dict = {}
    rows: list = []
    verify: list = []
    for _, d in sorted(latest_attempts(root).items()):
        for storage in ("fs", "bucket"):
            summary = d / storage / "summary.json"
            if summary.is_file():
                s = json.loads(summary.read_text(encoding="utf-8"))
                meta.update(s.get("meta", {}))
                rows += s.get("rows", [])
                verify += s.get("verify", [])
    return {"commit": commit, "run": run, "meta": meta, "rows": rows, "verify": verify}


def entry_of(run: dict, arch: str) -> dict:
    c = run["commit"]
    return {
        "sha": c["sha"],
        "ref": c["ref"],
        "date": c["date"],
        "message": c["message"],
        "arch": arch,
        "run": run["run"]["url"],
        "file": f"runs/{c['sha']}.json",
    }


def merge_index(index: list[dict], entry: dict) -> list[dict]:
    """The runs with `entry` last (replacing an earlier entry of its commit and ref): every
    release, and the last DEVELOP_KEPT runs of develop."""
    runs = [e for e in index if not (e["sha"] == entry["sha"] and e["ref"] == entry["ref"])] + [entry]
    develop = [e for e in runs if e["ref"] == "develop"]
    dropped = {id(e) for e in develop[:-DEVELOP_KEPT]}
    return [e for e in runs if id(e) not in dropped]


def add_aws(index: list[dict], stored: Path, out: Path) -> list[dict]:
    """The runs of `stored`, their files copied under `out`, each before the first run of a later
    commit."""
    runs = [e for e in index if e.get("machine") != "aws"]
    for f in sorted(stored.glob("*.json")):
        run = json.loads(f.read_text(encoding="utf-8"))
        entry = dict(entry_of(run, "x86_64"), file=f"runs/{run['commit']['sha']}-aws.json", machine="aws")
        shutil.copy(f, out / "data" / entry["file"])
        when = datetime.fromisoformat(entry["date"])
        at = next((i for i, e in enumerate(runs) if datetime.fromisoformat(e["date"]) > when), len(runs))
        runs.insert(at, entry)
    return runs


def fetch(url: str) -> bytes | None:
    """The body at `url`, None on a 404. Any other failure stops the job: a site deployed
    without its runs would lose them."""
    try:
        with urllib.request.urlopen(url, timeout=60) as resp:
            return resp.read()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise


def fetch_previous(site: str, out: Path) -> list[dict]:
    """The live site's index, its run files written under `out`; an entry whose file is gone
    is dropped."""
    base = site.rstrip("/")
    body = fetch(f"{base}/data/index.json")
    if body is None:
        print("pages: no data/index.json on the site: the first deploy", file=sys.stderr)
        return []
    kept = []
    for e in json.loads(body):
        if e.get("machine") == "aws":
            continue  # from the repository
        if not SHA.match(str(e.get("sha", ""))) or e.get("file") != f"runs/{e['sha']}.json":
            print(f"pages: entry left out: {e!r:.120}", file=sys.stderr)
            continue
        run = fetch(f"{base}/data/{e['file']}")
        if run is None:
            print(f"pages: {e['file']} gone from the site: entry left out", file=sys.stderr)
            continue
        (out / "data" / e["file"]).write_bytes(run)
        kept.append(e)
    return kept


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--artifacts", type=Path, required=True, help="the run's compare artifacts")
    p.add_argument("--site", required=True, help="the live site's URL (its runs)")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--sha", required=True)
    p.add_argument("--ref", required=True, help="develop, or the release's tag")
    p.add_argument("--date", required=True, help="the commit's date (ISO 8601)")
    p.add_argument("--message", required=True, help="the commit's subject")
    p.add_argument("--event", required=True)
    p.add_argument("--run-url", required=True)
    p.add_argument("--arch", default="arm64")
    a = p.parse_args(argv)

    if not SHA.match(a.sha):
        p.error(f"not a commit: {a.sha!r}")
    commit = {
        "sha": a.sha,
        "ref": a.ref,
        "date": a.date,
        "message": a.message,
        "url": f"https://github.com/AzAvalon/lamelle/commit/{a.sha}",
    }
    run = merge_run(a.artifacts, commit, {"event": a.event, "url": a.run_url})
    if not run["rows"]:
        print("pages: no benchmark results under --artifacts: nothing deployed", file=sys.stderr)
        return 1

    (a.out / "data" / "runs").mkdir(parents=True, exist_ok=True)
    for f in PAGES.iterdir():
        if f.is_file():
            shutil.copy(f, a.out / f.name)
    index = merge_index(fetch_previous(a.site, a.out), entry_of(run, a.arch))
    index = add_aws(index, AWS, a.out)
    (a.out / "data" / "runs" / f"{a.sha}.json").write_text(json.dumps(run), encoding="utf-8")
    kept = {e["file"] for e in index}
    for f in (a.out / "data" / "runs").iterdir():
        if f"runs/{f.name}" not in kept:
            f.unlink()
    (a.out / "data" / "index.json").write_text(json.dumps(index, indent=1), encoding="utf-8")
    (a.out / ".nojekyll").write_text("", encoding="utf-8")
    print(f"pages: {a.ref} {a.sha[:12]} ({len(run['rows'])} rows), {len(index)} runs on the site")
    return 0


if __name__ == "__main__":
    sys.exit(main())
