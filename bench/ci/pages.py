"""The benchmark site (GitHub Pages): lamelle against OpenSlide and fastslide, on develop and on
each release.

bench.yml's `pages` job runs this after the `compare` jobs, on a push to develop or a published
release. It reads the artifacts of the run (one directory a family of formats, with `fs/` and
`bucket/`, each a `summary.json` and the `README.md` of `lamelle-bench report`), fetches what the
live site already holds (the history and the release reports: the site is the only store), and
writes the whole site again:

    index.html                 latest develop, the releases, the history
    develop/index.html         the full report of the latest develop run
    releases/<v>/index.html    the full report of each release, kept forever
    data/history.jsonl         one line a run: its ratios per slide
    data/runs/develop.json     the latest develop run (the full report's data)
    data/runs/<v>.json         each release's run

The ratios are lamelle's tiles/s over the other library's, measured in the same job: runs on
GitHub's shared runners are compared only within one job, so the history shows ratios, never
tiles/s across runs.

Python standard library only; no network but the GETs of the live site.
"""

from __future__ import annotations

import argparse
import html
import json
import math
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

OTHERS = ("openslide", "fastslide")
# a release's name is a path segment of the site
VERSION = re.compile(r"^[0-9A-Za-z][0-9A-Za-z._+-]{0,63}$")
ROW_FIELDS = (
    "slide",
    "lib",
    "storage",
    "variant",
    "scenario",
    "threads",
    "pass",
    "status",
    "tiles_per_s",
    "lat_p95_ms",
    "cpu_ms_per_tile",
    "rss_peak_mib",
    "reason",
)


# --- the run ----------------------------------------------------------------------------------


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


def load_artifacts(root: Path) -> tuple[dict, list[dict]]:
    """The reports (family -> storage -> markdown) and the rows of every summary under `root`."""
    reports: dict[str, dict[str, str]] = {}
    rows: list[dict] = []
    for family, d in sorted(latest_attempts(root).items()):
        for storage in ("fs", "bucket"):
            summary = d / storage / "summary.json"
            if not summary.is_file():
                continue
            data = json.loads(summary.read_text(encoding="utf-8"))
            rows += [{k: r.get(k) for k in ROW_FIELDS} for r in data.get("rows", [])]
            readme = summary.parent / "README.md"
            if readme.is_file():
                reports.setdefault(family, {})[storage] = readme.read_text(encoding="utf-8")
    return reports, rows


def ratios(rows: list[dict]) -> dict[str, dict[str, float]]:
    """Per slide, lamelle's tiles/s over each other library's: the geometric mean over the
    scenarios and thread counts both read, local files, warm page cache. A library that does not
    read the slide, or reads another image (not comparable), has no ratio."""
    timed: dict[tuple, float] = {}
    for r in rows:
        if r["storage"] != "fs" or r["pass"] != "warm" or r["status"] != "ok":
            continue
        tps = r.get("tiles_per_s")
        if not tps or tps <= 0:
            continue
        timed[(r["slide"], r["scenario"], r["threads"], r["lib"])] = tps
    logs: dict[str, dict[str, list[float]]] = {}
    for (slide, scenario, threads, lib), tps in timed.items():
        if lib != "lamelle":
            continue
        for other in OTHERS:
            theirs = timed.get((slide, scenario, threads, other))
            if theirs:
                logs.setdefault(slide, {}).setdefault(other, []).append(math.log(tps / theirs))
    return {
        slide: {lib: round(math.exp(sum(v) / len(v)), 3) for lib, v in libs.items()}
        for slide, libs in sorted(logs.items())
    }


def overall(entry_ratios: dict[str, dict[str, float]], lib: str) -> float | None:
    """The geometric mean of one library's ratios over every slide."""
    v = [math.log(r[lib]) for r in entry_ratios.values() if lib in r]
    return round(math.exp(sum(v) / len(v)), 3) if v else None


def merge_history(history: list[dict], entry: dict) -> list[dict]:
    """The history with `entry`, replacing a previous entry of the same run id (a re-run)."""
    return [h for h in history if h.get("id") != entry["id"]] + [entry]


# --- the live site ----------------------------------------------------------------------------


def fetch(url: str) -> bytes | None:
    """The body at `url`, None on a 404 (the first deploy). Any other failure stops the job: a
    site deployed without its history would lose it."""
    try:
        with urllib.request.urlopen(url, timeout=60) as resp:
            return resp.read()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise


def fetch_previous(site: str) -> tuple[list[dict], dict[str, dict]]:
    """The history and the run records (latest develop, every release) of the live site."""
    base = site.rstrip("/")
    body = fetch(f"{base}/data/history.jsonl")
    history = [json.loads(line) for line in (body or b"").decode().splitlines() if line.strip()]
    runs: dict[str, dict] = {}
    wanted = {"develop"} | {h["id"] for h in history if h.get("kind") == "release"}
    for rid in sorted(wanted):
        if rid != "develop" and not VERSION.match(rid):
            continue
        record = fetch(f"{base}/data/runs/{rid}.json")
        if record is None:
            print(f"pages: no previous data/runs/{rid}.json", file=sys.stderr)
            continue
        runs[rid] = json.loads(record)
    return history, runs


# --- HTML -------------------------------------------------------------------------------------

STYLE = """
body{font:15px/1.5 system-ui,sans-serif;margin:0 auto;max-width:1200px;padding:1rem 1.5rem;color:#1f2328}
h1{font-size:1.6rem}h2{font-size:1.25rem;margin-top:2rem}h3{font-size:1.05rem}
table{border-collapse:collapse;margin:.5rem 0 1rem;font-size:13px}
th,td{border:1px solid #d0d7de;padding:3px 8px}th{background:#f6f8fa}
td.n{text-align:right;font-variant-numeric:tabular-nums}
.good{color:#1a7f37}.bad{color:#cf222e}.muted{color:#656d76}
.banner{background:#fff8c5;border:1px solid #d4a72c;padding:.5rem 1rem}
details{margin:.4rem 0}summary{cursor:pointer;font-weight:600}
code{background:#f6f8fa;padding:0 .25em}
svg{vertical-align:middle}
"""


def esc(s: object) -> str:
    return html.escape(str(s), quote=True)


def inline(s: str) -> str:
    """Escaped markdown inline: **bold** and `code`."""
    s = esc(s)
    s = re.sub(r"\*\*(.+?)\*\*", r"<b>\1</b>", s)
    return re.sub(r"`([^`]*)`", r"<code>\1</code>", s)


def markdown(md: str) -> str:
    """The markdown of `lamelle-bench report`: headings, lists, tables and paragraphs."""
    out: list[str] = []
    lines = md.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        if not line.strip():
            i += 1
        elif m := re.match(r"^(#{1,6}) (.*)", line):
            level = min(len(m.group(1)) + 2, 6)
            out.append(f"<h{level}>{inline(m.group(2))}</h{level}>")
            i += 1
        elif line.startswith("|"):
            block = []
            while i < len(lines) and lines[i].startswith("|"):
                block.append(lines[i])
                i += 1
            out.append(table_md(block))
        elif line.startswith("- "):
            out.append("<ul>")
            while i < len(lines) and lines[i].startswith("- "):
                out.append(f"<li>{inline(lines[i][2:])}</li>")
                i += 1
            out.append("</ul>")
        else:
            para = []
            while i < len(lines) and lines[i].strip() and not lines[i].startswith(("|", "#", "- ")):
                para.append(lines[i])
                i += 1
            out.append(f"<p>{inline(' '.join(para))}</p>")
    return "\n".join(out)


def cells(line: str) -> list[str]:
    return [c.strip() for c in line.strip().strip("|").split("|")]


def table_md(block: list[str]) -> str:
    head = cells(block[0])
    align = cells(block[1]) if len(block) > 1 else []
    right = [a.endswith(":") for a in align]
    body = block[2:] if len(block) > 1 and set(block[1]) <= set("|-: ") else block[1:]
    out = ["<table><tr>" + "".join(f"<th>{inline(h)}</th>" for h in head) + "</tr>"]
    for line in body:
        tds = []
        for j, c in enumerate(cells(line)):
            cls = ' class="n"' if j < len(right) and right[j] else ""
            tds.append(f"<td{cls}>{inline(c)}</td>")
        out.append("<tr>" + "".join(tds) + "</tr>")
    out.append("</table>")
    return "\n".join(out)


def ratio_cell(r: float | None) -> str:
    if r is None:
        return '<td class="n muted">–</td>'
    cls = "good" if r >= 1 else "bad"
    return f'<td class="n {cls}">×{r:.2f}</td>'


def sparkline(points: list[tuple[float, bool, str]], w: int = 220, h: int = 36) -> str:
    """An inline SVG of the ratios (value, is a release, label), oldest first; the dashed line is
    ×1 (as fast as the other library), release points are larger."""
    if not points:
        return '<span class="muted">–</span>'
    vals = [p[0] for p in points]
    lo, hi = min(vals + [1.0]), max(vals + [1.0])
    span = (hi - lo) or 1.0
    pad = 4

    def x(i: int) -> float:
        return pad + (w - 2 * pad) * (i / max(len(points) - 1, 1))

    def y(v: float) -> float:
        return h - pad - (h - 2 * pad) * ((v - lo) / span)

    path = " ".join(f"{'M' if i == 0 else 'L'}{x(i):.1f},{y(v):.1f}" for i, v in enumerate(vals))
    dots = "".join(
        f'<circle cx="{x(i):.1f}" cy="{y(v):.1f}" r="{3.5 if rel else 1.8}" '
        f'fill="{"#8250df" if rel else "#0969da"}"><title>{esc(label)}: ×{v:.2f}</title></circle>'
        for i, (v, rel, label) in enumerate(points)
    )
    one = f'<line x1="{pad}" x2="{w - pad}" y1="{y(1.0):.1f}" y2="{y(1.0):.1f}" stroke="#8c959f" stroke-dasharray="3,3"/>'
    return (
        f'<svg width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img">{one}'
        f'<path d="{path}" fill="none" stroke="#0969da" stroke-width="1.5"/>{dots}</svg>'
    )


def page(title: str, body: str, depth: int) -> str:
    home = "../" * depth or "./"
    return (
        "<!doctype html><html lang=en><head><meta charset=utf-8>"
        '<meta name=viewport content="width=device-width,initial-scale=1">'
        f"<title>{esc(title)}</title><style>{STYLE}</style></head><body>"
        f'<p class="muted"><a href="{home}">lamelle benchmarks</a> · '
        '<a href="https://github.com/AzAvalon/lamelle/">repository</a></p>'
        f"{body}</body></html>\n"
    )


def run_meta(run: dict) -> str:
    sha = esc(run["sha"])
    what = f"release {esc(run['ref'])}" if run["kind"] == "release" else "develop"
    return (
        f"<p>{what}, commit <a href=\"https://github.com/AzAvalon/lamelle/commit/{sha}\">"
        f"<code>{sha[:12]}</code></a>, {esc(run['date'])} · "
        f'<a href="{esc(run["run_url"])}">workflow run</a></p>'
    )


def report_page(run: dict, depth: int) -> str:
    """The full report of one run: the ratios per slide, then each family's reports."""
    title = (
        f"lamelle {run['ref']}: benchmark"
        if run["kind"] == "release"
        else "lamelle develop: benchmark"
    )
    parts = [f"<h1>{esc(title)}</h1>", run_meta(run)]
    if not run.get("complete", True):
        parts.append(
            '<p class="banner">Some families of formats failed in this run: their reports are '
            "missing below (see the workflow run).</p>"
        )
    parts.append(
        "<p>lamelle against OpenSlide and fastslide on GitHub's 4-vCPU Arm runner, in one job a "
        "family of formats. Ratios: lamelle's tiles/s over the other library's, geometric mean "
        "of the scenarios and thread counts both read, local files, warm page cache; above ×1, "
        "lamelle is faster. A library that does not read a slide, or reads another image, has "
        "no ratio.</p>"
    )
    r = run["ratios"]
    rows = "".join(
        f"<tr><td>{esc(s)}</td>{ratio_cell(v.get('openslide'))}{ratio_cell(v.get('fastslide'))}</tr>"
        for s, v in r.items()
    )
    parts.append(
        "<h2>lamelle against OpenSlide and fastslide</h2>"
        "<table><tr><th>slide</th><th>÷ OpenSlide</th><th>÷ fastslide</th></tr>"
        f"{rows}<tr><th>all slides</th>{ratio_cell(overall(r, 'openslide'))}"
        f"{ratio_cell(overall(r, 'fastslide'))}</tr></table>"
    )
    parts.append("<h2>Full reports</h2>")
    for family, reports in sorted(run["reports"].items()):
        inner = ""
        if "fs" in reports:
            inner += "<h3>Local files: lamelle, OpenSlide, fastslide</h3>" + markdown(reports["fs"])
        if "bucket" in reports:
            inner += "<h3>Object storage: lamelle</h3>" + markdown(reports["bucket"])
        parts.append(f"<details><summary>{esc(family)}</summary>{inner}</details>")
    return page(title, "\n".join(parts), depth)


def index_page(history: list[dict], runs: dict[str, dict]) -> str:
    parts = ["<h1>lamelle benchmarks</h1>"]
    parts.append(
        "<p>lamelle against OpenSlide and fastslide, on every merge to develop and on every "
        "release, on GitHub's 4-vCPU Arm runner. Each number below is a ratio measured within one "
        "job: lamelle's tiles/s over the other library's (above ×1, lamelle is faster). Shared "
        "runners differ from run to run, so tiles/s of two runs are never compared.</p>"
    )
    develop = runs.get("develop")
    if develop:
        parts.append(
            '<h2>Latest develop</h2>'
            + run_meta(develop)
            + "<table><tr><th>÷ OpenSlide</th><th>÷ fastslide</th><th></th></tr><tr>"
            + ratio_cell(overall(develop["ratios"], "openslide"))
            + ratio_cell(overall(develop["ratios"], "fastslide"))
            + '<td><a href="develop/">full report</a></td></tr></table>'
        )
    releases = [h for h in history if h.get("kind") == "release"]
    if releases:
        rows = "".join(
            f"<tr><td>{esc(h['ref'])}</td><td>{esc(h['date'])}</td>"
            f"{ratio_cell(overall(h['ratios'], 'openslide'))}"
            f"{ratio_cell(overall(h['ratios'], 'fastslide'))}"
            + (
                f'<td><a href="releases/{esc(h["id"])}/">full report</a></td>'
                if h["id"] in runs
                else '<td class="muted">–</td>'
            )
            + "</tr>"
            for h in reversed(releases)
        )
        parts.append(
            "<h2>Releases</h2><table><tr><th>version</th><th>date</th><th>÷ OpenSlide</th>"
            f"<th>÷ fastslide</th><th></th></tr>{rows}</table>"
        )
    if history:
        slides = sorted({s for h in history for s in h["ratios"]})
        rows = []
        for s in slides:
            cols = []
            for lib in OTHERS:
                pts = [
                    (
                        h["ratios"][s][lib],
                        h.get("kind") == "release",
                        f"{h['ref'] if h.get('kind') == 'release' else h['sha'][:12]} {h['date']}",
                    )
                    for h in history
                    if lib in h["ratios"].get(s, {})
                ]
                cols.append(ratio_cell(pts[-1][0] if pts else None) + f"<td>{sparkline(pts)}</td>")
            rows.append(f"<tr><td>{esc(s)}</td>{''.join(cols)}</tr>")
        parts.append(
            "<h2>History</h2><p>One point a run, oldest on the left; large points are releases, "
            "the dashed line is ×1. The ratio shown is the latest run's.</p>"
            "<table><tr><th>slide</th><th colspan=2>÷ OpenSlide</th><th colspan=2>÷ fastslide</th>"
            f"</tr>{''.join(rows)}</table>"
        )
    return page("lamelle benchmarks", "\n".join(parts), 0)


# --- the site ---------------------------------------------------------------------------------


def write_site(out: Path, history: list[dict], runs: dict[str, dict]) -> None:
    (out / "data" / "runs").mkdir(parents=True, exist_ok=True)
    (out / "data" / "history.jsonl").write_text(
        "".join(json.dumps(h, sort_keys=True) + "\n" for h in history), encoding="utf-8"
    )
    for rid, run in runs.items():
        (out / "data" / "runs" / f"{rid}.json").write_text(json.dumps(run), encoding="utf-8")
        where = out / "develop" if rid == "develop" else out / "releases" / rid
        where.mkdir(parents=True, exist_ok=True)
        (where / "index.html").write_text(report_page(run, 1 if rid == "develop" else 2), encoding="utf-8")
    (out / "index.html").write_text(index_page(history, runs), encoding="utf-8")
    (out / ".nojekyll").write_text("", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--artifacts", type=Path, required=True, help="the run's compare artifacts")
    p.add_argument("--site", required=True, help="the live site's URL (its history)")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--kind", choices=("develop", "release"), required=True)
    p.add_argument("--ref", required=True, help="develop, or the release's tag")
    p.add_argument("--sha", required=True)
    p.add_argument("--date", required=True)
    p.add_argument("--run-url", required=True)
    p.add_argument("--incomplete", action="store_true", help="some compare jobs failed")
    a = p.parse_args(argv)

    if a.kind == "release" and not VERSION.match(a.ref):
        p.error(f"not a release name: {a.ref!r}")
    reports, rows = load_artifacts(a.artifacts)
    if not rows:
        print("pages: no benchmark results under --artifacts: nothing deployed", file=sys.stderr)
        return 1
    rid = a.ref if a.kind == "release" else "develop"
    entry_ratios = ratios(rows)
    run = {
        "id": rid,
        "kind": a.kind,
        "ref": a.ref,
        "sha": a.sha,
        "date": a.date,
        "run_url": a.run_url,
        "complete": not a.incomplete,
        "ratios": entry_ratios,
        "reports": reports,
    }
    history, runs = fetch_previous(a.site)
    entry = {k: run[k] for k in ("kind", "ref", "sha", "date", "run_url", "ratios")}
    # develop's runs are one entry each (by commit); a release is one entry, re-runs replace it
    entry["id"] = rid if a.kind == "release" else f"develop-{a.sha}"
    history = merge_history(history, entry)
    runs[rid] = run
    write_site(a.out, history, runs)
    print(f"pages: {rid} ({len(rows)} rows, {len(reports)} families), {len(history)} runs in the history")
    return 0


if __name__ == "__main__":
    sys.exit(main())
