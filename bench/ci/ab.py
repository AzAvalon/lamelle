#!/usr/bin/env python3
"""A/B report of a pull request's lamelle against its base, from one `lamelle-bench matrix` run
with both builds as sides (`--libs lamelle,lamelle --sides base=...,pr=...`): the sides run one
after the other, in an order that alternates from one repetition to the next, on the same runner.

usage:
  ab.py DIR [DIR ...] [--json OUT]
      DIR: a matrix output directory (its results.jsonl); one per storage, for example.
      Prints the report (Markdown) on stdout; --json writes every cell's numbers to OUT.

Per cell (slide, scenario, api, storage, variant, threads, pass) and metric (tiles/s, p95, p99, peak
memory): the median of each side's repetitions, and the ratio PR / base. A cell is flagged only
when the change is past its noise bound:

  bound   max(FLOOR[metric], 2 x the larger spread of the two sides), a spread being
          (max - min) / median of a side's repetitions; floors: tiles/s 5 %, p95 15 %, p99 25 %,
          peak memory 10 % (GitHub's runners are shared machines)
  flag    the ratio is past 1 +- bound, and every repetition of the PR is past every
          repetition of the base in the same direction (the ranges do not overlap)

p95 and p99 cells where both medians are under 1 ms are never flagged (a tail that short is not
a latency anyone waits for). A cell measured on the base whose runs all fail on the PR is
counted apart, first, as broken by the PR. Report only: the exit status is 0 unless the input is unusable.
Only the standard library.
"""
import json
import math
import os
import statistics
import sys

METRICS = [
    # key, label, +1 higher is better / -1 lower is better, floor of the noise bound
    ("tiles_per_s", "tiles/s", +1, 0.05),
    ("lat_p95_ms", "p95", -1, 0.15),
    ("lat_p99_ms", "p99", -1, 0.25),
    ("rss_peak_mib", "peak memory", -1, 0.10),
]
# the bound is this many times the larger spread of the two sides
FACTOR = 2.0
CELL = ["slide", "scenario", "api", "storage", "variant", "threads", "pass"]
SIDES = ("base", "pr")
UNDER_MS = 1.0


def records(dirs):
    out = []
    for d in dirs:
        path = os.path.join(d, "results.jsonl")
        if not os.path.exists(path):
            sys.exit(f"ab.py: no {path}")
        with open(path) as f:
            for line in f:
                try:
                    r = json.loads(line)
                except ValueError:
                    continue
                if isinstance(r, dict) and r.get("kind") == "run" and r.get("side") in SIDES:
                    out.append(r)
    return out


def key(r):
    return tuple(str(r.get(k, "")) for k in CELL)


def judge(metric, direction, floor, base, pr):
    """One metric of one cell: {base, pr, ratio, bound, verdict}; verdict None, "worse" or
    "better"."""
    mb, mp = statistics.median(base), statistics.median(pr)
    spread = lambda v, m: (max(v) - min(v)) / m if m else 0.0
    bound = max(floor, FACTOR * max(spread(base, mb), spread(pr, mp)))
    ratio = mp / mb if mb else math.nan
    verdict = None
    if mb and not (metric.startswith("lat_") and mb < UNDER_MS and mp < UNDER_MS):
        # "up": the PR's value is higher than the base's past the bound, every repetition
        up = ratio > 1 + bound and min(pr) > max(base)
        down = ratio < 1 - bound and max(pr) < min(base)
        if up or down:
            verdict = "better" if (up and direction > 0) or (down and direction < 0) else "worse"
    return {"base": mb, "pr": mp, "ratio": ratio, "bound": bound, "verdict": verdict}


def analyse(rs):
    cells, missing = {}, []
    by_cell = {}
    for r in rs:
        by_cell.setdefault(key(r), {s: [] for s in SIDES})[r["side"]].append(r)
    for k, sides in sorted(by_cell.items()):
        ok = {s: [r for r in sides[s] if r.get("status") == "ok" and not r.get("errors")] for s in SIDES}
        if not ok["base"] or not ok["pr"]:
            why = "; ".join(
                f"{s}: {sides[s][0].get('status')} {sides[s][0].get('reason', '')}".strip()
                if sides[s] else f"{s}: no record"
                for s in SIDES if not ok[s]
            )
            missing.append((k, why, bool(ok["base"])))
            continue
        cell = {}
        for m, _, direction, floor in METRICS:
            vb = [r[m] for r in ok["base"] if isinstance(r.get(m), (int, float))]
            vp = [r[m] for r in ok["pr"] if isinstance(r.get(m), (int, float))]
            if vb and vp:
                cell[m] = judge(m, direction, floor, vb, vp)
        cell["reps"] = (len(ok["base"]), len(ok["pr"]))
        cells[k] = cell
    return cells, missing


def fmt(v):
    if v is None or (isinstance(v, float) and math.isnan(v)):
        return "–"
    return f"{v:.0f}" if abs(v) >= 100 else f"{v:.1f}" if abs(v) >= 10 else f"{v:.2f}"


def label(k):
    d = dict(zip(CELL, k))
    storage = "S3" if d["storage"] == "bucket" else "file"
    if d["variant"] == "dc":
        storage += " + disk cache"
    if d["api"] == "async":
        storage += " async"
    return f"{d['slide']} | {d['scenario']} | {storage} | {d['threads']} | {d['pass']}"


def s3_requests(rs):
    """(reads, opens): the S3 requests lamelle's store counted in the runs of the bucket, both
    sides and every repetition; None without such a run."""
    bucket = [r for r in rs if r.get("storage") == "bucket"]
    if not bucket:
        return None
    n = lambda k: sum(r[k] for r in bucket if isinstance(r.get(k), int))
    return n("s3_requests"), n("s3_open_requests")


def markdown(cells, missing, requests=None):
    out = ["## Benchmark: this pull request against its base", ""]
    ratios = [c["tiles_per_s"]["ratio"] for c in cells.values() if "tiles_per_s" in c]
    ratios = [x for x in ratios if x > 0 and not math.isnan(x)]
    flagged = [(k, m, c[m]) for k, c in cells.items() for m, *_ in METRICS if m in c and c[m]["verdict"]]
    broken = [(k, why) for k, why, base_ok in missing if base_ok]
    other = [(k, why) for k, why, base_ok in missing if not base_ok]
    worse = [f for f in flagged if f[2]["verdict"] == "worse"]
    better = [f for f in flagged if f[2]["verdict"] == "better"]
    if ratios:
        g = math.exp(sum(math.log(x) for x in ratios) / len(ratios))
        out.append(f"Throughput, geometric mean over {len(ratios)} cells: **{g:.3f}×** the base "
                   "(> 1: the pull request is faster).")
    if broken:
        out.append(f"**{len(broken)} cells measured on the base fail on the pull request.**")
    out.append(f"Past the noise bound: **{len(worse)} worse**, {len(better)} better"
               + (f"; {len(other)} cells not measured on either side." if other else "."))
    if requests:
        out.append(f"S3 requests of the bucket runs: {sum(requests)} ({requests[0]} for the reads, "
                   f"{requests[1]} for the opens), by lamelle's store.")
    out.append("")
    if broken:
        out += ["### Fail on the pull request", "", "| cell | why |", "|---|---|"]
        out += [f"| {label(k).replace(' | ', ' · ')} | {why.replace('|', '/')[:160]} |" for k, why in broken]
        out.append("")
    names = {m: lab for m, lab, *_ in METRICS}
    for title, rows in (("Worse", worse), ("Better", better)):
        if not rows:
            continue
        out += [f"### {title}", "", "| slide | scenario | storage | threads | pass | metric | base | PR | PR ÷ base | bound |",
                "|---|---|---|--:|---|---|--:|--:|--:|--:|"]
        def size(f):
            r = f[2]["ratio"]
            return abs(math.log(r)) if r > 0 else math.inf
        for k, m, j in sorted(rows, key=size, reverse=True):
            out.append(f"| {label(k)} | {names[m]} | {fmt(j['base'])} | {fmt(j['pr'])} | "
                       f"{fmt(j['ratio'])} | ±{j['bound'] * 100:.0f} % |")
        out.append("")
    if other:
        out += ["### Not measured on the base", "", "| cell | why |", "|---|---|"]
        out += [f"| {label(k).replace(' | ', ' · ')} | {why.replace('|', '/')[:160]} |" for k, why in other]
        out.append("")
    out += ["<details><summary>Every cell (PR ÷ base; * past the noise bound)</summary>", "",
            "| slide | scenario | storage | threads | pass | tiles/s | p95 | p99 | peak memory | reps |",
            "|---|---|---|--:|---|--:|--:|--:|--:|--:|"]
    for k, c in sorted(cells.items()):
        def cellv(m):
            j = c.get(m)
            return "–" if not j else f"{j['ratio']:.3f}{'*' if j['verdict'] else ''}"
        out.append(f"| {label(k)} | " + " | ".join(cellv(m) for m, *_ in METRICS)
                   + f" | {c['reps'][0]}+{c['reps'][1]} |")
    out += ["", "</details>", ""]
    return "\n".join(out)


def main(argv):
    dirs, out_json = [], None
    it = iter(argv)
    for a in it:
        if a == "--json":
            out_json = next(it, None) or sys.exit("ab.py: --json OUT")
        else:
            dirs.append(a)
    if not dirs:
        sys.exit(__doc__)
    rs = records(dirs)
    cells, missing = analyse(rs)
    if not cells and not missing:
        sys.exit("ab.py: no record of sides base and pr")
    print(markdown(cells, missing, s3_requests(rs)))
    if out_json:
        with open(out_json, "w") as f:
            json.dump({"cells": [{"cell": dict(zip(CELL, k)), **c} for k, c in cells.items()],
                       "missing": [{"cell": dict(zip(CELL, k)), "why": w, "fails_on_pr": b} for k, w, b in missing]},
                      f, indent=1)


if __name__ == "__main__":
    main(sys.argv[1:])
