"""Keeps a run of `make bench-compare` made on AWS for the benchmark site.

    python3 -I bench/ci/store_aws.py --results DIR --sha COMMIT --ref 0.4.0 --label "m6a.2xlarge, ..."

DIR has a directory a machine, `extra-1-1-bench-NAME/` with `fs/summary.json` and
`bucket/summary.json` (BENCH_OUT of that machine). Writes bench/results/aws/<commit>.json: what
the pages show, without the names of the machines. pages.py adds it to the site at the next deploy.

Python standard library and git only.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pages  # noqa: E402

# what identifies a row, then what the pages show of it (bench.js: KEY, METRICS)
COLUMNS = ["lib", "slide", "scenario", "storage", "variant", "threads", "pass", "status", "reason"]
METRICS = ["tiles_per_s", "lat_p95_ms", "lat_p99_ms", "rss_peak_mib"]
META = ["cpu", "date", "kernel", "reps", "profile", "scenario_opts"]


def compact(run: dict) -> dict:
    """`run` as columns and values, four significant digits, with the metadata the pages show."""
    columns = COLUMNS + METRICS

    def value(row: dict, column: str):
        v = row.get(column)
        if column == "reason" and row["status"] != "not_comparable":
            return None  # an error may name a file of the machine
        return float(f"{v:.4g}") if isinstance(v, float) else v

    meta = {s: {k: m[k] for k in META if m.get(k) is not None} for s, m in run["meta"].items()}
    values = [[value(row, c) for c in columns] for row in run["rows"]]
    return {"commit": run["commit"], "run": run["run"], "meta": meta, "columns": columns, "values": values}


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--results", type=Path, required=True)
    p.add_argument("--sha", required=True, help="the commit measured")
    p.add_argument("--ref", default="develop", help="the tag of a release, or develop")
    p.add_argument("--label", required=True, help="the machine, as the page shows it")
    a = p.parse_args()

    if not pages.SHA.match(a.sha):
        p.error(f"not a commit: {a.sha!r}")
    git = ["git", "show", "-s", "--format=%cI%n%s", a.sha]
    date, message = subprocess.run(git, check=True, capture_output=True, text=True).stdout.strip().split("\n", 1)
    url = f"https://github.com/AzAvalon/lamelle/commit/{a.sha}"
    commit = {"sha": a.sha, "ref": a.ref, "date": date, "message": message, "url": url}
    run = pages.merge_run(a.results, commit, {"event": "manual", "url": url, "label": a.label})
    if not run["rows"]:
        p.error(f"no results under {a.results}")
    pages.AWS.mkdir(parents=True, exist_ok=True)
    out = pages.AWS / f"{a.sha}.json"
    c = compact(run)
    head = json.dumps({k: v for k, v in c.items() if k != "values"})[:-1]
    rows = ",\n".join(json.dumps(v) for v in c["values"])
    out.write_text(f'{head}, "values": [\n{rows}\n]}}\n', encoding="utf-8")
    print(f"{out}: {len(run['rows'])} rows")
    return 0


if __name__ == "__main__":
    sys.exit(main())
