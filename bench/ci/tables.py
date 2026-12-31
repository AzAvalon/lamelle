"""Writes the charts and tables of BENCH.md from a run on AWS kept in the repository.

    python3 -I bench/ci/tables.py            rewrite BENCH.md
    python3 -I bench/ci/tables.py --check    fail if BENCH.md does not match the result files

It reads three files of bench/results/aws/:

    <NEW>.json       the run BENCH.md reports (store_aws.py)
    <OLD>.json       the release it is compared with, measured in the same run (store_aws.py)
    <NEW>.gain.tsv   for each lamelle cell, the change from OLD to NEW in two parts: lamelle itself
                     (NEW built with OLD's decoders over OLD) and the new decoders (NEW over NEW built
                     with OLD's decoders), each with its 95 % interval over the rounds

It rewrites the chart and the tables of every format section, and every block between
`<!-- tables.py: NAME -->` and `<!-- tables.py: end -->`. The rest of the text is written by hand.
For a new release, change NEW and OLD below.

Python standard library only.
"""

import argparse
import collections
import csv
import json
import math
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
AWS = ROOT / "bench" / "results" / "aws"
NEW = "d2c2cbfbfbb5971d7e85b26b567fc67a372dd8c9"
OLD = "43339e355a89a3261b9fc76f3bd47ab1e9fa2226"
# runs made at other times, named in the notes on comparing versions
EARLIER = {
    "0.1.0": "8062060e3764c455930bf1e18e5694691d8cae55",
    "0.2.0": "b1352d827108987216a619eb432031e5b2f12e15",
    "195372f": "195372fa7771b7c5212665e8acebcbba975f2c91",
    "0.3.0": "03dea2cb06aeca6d19a563ebda2a95303320875a",
    "a781fe5": "a781fe5c2f4f638006603f5253c1795c4317bd95",
    "9047c8f": "9047c8f166ccfb024d21422e0b335ef4ee496f76",
}

SCENARIOS = ["viewer", "random", "scan224@0.5", "scan512@4"]
# the libraries in the order of the tables: label, chart label, colour
LIBS = [
    ("lamelle, local file", "lamelle", "#0072b2"),
    ("lamelle, S3", "lamelle S3", "#56b4e9"),
    ("lamelle, S3 + disk cache", "lamelle S3 + disk cache", "#009e73"),
    ("OpenSlide", "OpenSlide", "#e69f00"),
    ("fastslide", "fastslide", "#cc79a7"),
]
LOCAL, S3, DC = LIBS[0][0], LIBS[1][0], LIBS[2][0]
STORAGES = [("local file", "fs", "plain"), ("S3", "bucket", "plain"), ("S3 + disk cache", "bucket", "dc")]
PARTS = [("lamelle itself", "newold_v030"), ("new decoders", "newnew_newold"), ("both", "newnew_v030")]
# below this ratio a cell is listed as slower
SLOWER = 0.97
# slides whose scans with a disk cache read few tiles and vary much from one round to the next
SHORT = ("vmu", "tiff-strips", "huron-raw")


def label(row):
    if row["lib"] != "lamelle":
        return {"openslide": "OpenSlide", "fastslide": "fastslide"}[row["lib"]]
    if row["storage"] == "fs":
        return LOCAL
    return DC if row["variant"] == "dc" else S3


def load(sha):
    """(release name, cells measured, cells not comparable) of a stored run. A cell is
    (scenario, slide, library, pass, threads)."""
    run = json.loads((AWS / f"{sha}.json").read_text(encoding="utf-8"))
    cells, apart = {}, []
    for values in run["values"]:
        row = dict(zip(run["columns"], values))
        if row["pass"] is None:
            continue  # the library does not read the format
        key = (row["scenario"], row["slide"], label(row), row["pass"], int(row["threads"]))
        if row["status"] == "ok":
            cells[key] = row
        elif row["status"] == "not_comparable":
            apart.append(key)
    return run["commit"]["ref"].split()[0].removeprefix("pre-"), cells, apart


def geomean(values):
    return math.exp(sum(map(math.log, values)) / len(values))


def tiles(v):
    return f"{v:.0f}" if v >= 100 else f"{v:.1f}" if v >= 10 else f"{v:.2f}"


def mib(v):
    return f"{v:.0f}" if v >= 100 else f"{v:.1f}"


def table(header, align, rows):
    return ["| " + " | ".join(header) + " |", "|" + "|".join(align) + "|"] + [
        "| " + " | ".join(map(str, row)) + " |" for row in rows
    ]


def axis_top(v):
    e = 10 ** math.floor(math.log10(v))
    return next(int(m * e) for m in (1, 1.5, 2, 3, 4, 5, 6, 8, 10) if m * e >= v)


def chart(slide, cells):
    bars = [
        (sc, lib, cells[(sc, slide, lib[0], "warm", 4)]["tiles_per_s"])
        for sc in SCENARIOS
        for lib in LIBS
        if (sc, slide, lib[0], "warm", 4) in cells
    ]
    series = [lib for lib in LIBS if any(b[1] == lib for b in bars)]
    axis = ", ".join(f'"{sc} {lib[1]} {v:.0f}"' for sc, lib, v in bars)
    out = ["```mermaid", "---", "config:", "  xyChart:", "    width: 720", "    yAxis:", "      showLabel: false"]
    out += ["      showTick: false", f"    height: {120 + 26 * len(bars)}", "  themeVariables:", "    xyChart:"]
    out += [f'      plotColorPalette: "{", ".join(lib[2] for lib in series)}"', "---", "xychart-beta horizontal"]
    out += [f'    title "{slide}: read_region, tiles/s, 4 threads, warm"', f"    x-axis [{axis}]"]
    out.append(f'    y-axis "tiles/s, linear scale" 0 --> {axis_top(max(v for _, _, v in bars))}')
    for s in series:
        out.append("    bar [%s]" % ", ".join(f"{v:.0f}" if lib == s else "0" for _, lib, v in bars))
    return out + ["```"]


def scenario_tables(slides, cells):
    out = []
    for sc in SCENARIOS:
        rows = []
        for slide in slides:
            for lib, _, _ in LIBS:
                warm, cold = (cells.get((sc, slide, lib, p, 4)) for p in ("warm", "cold"))
                if not (warm or cold):
                    continue

                def num(row, column, fmt):
                    return fmt(row[column]) if row else "n/c"

                name = f"**{lib}**" if lib == LOCAL else lib
                values = [slide, name]
                for row in (warm, cold):
                    values += [num(row, "tiles_per_s", tiles), num(row, "lat_p95_ms", tiles)]
                    values.append(num(row, "lat_p99_ms", tiles))
                rows.append(values + [num(warm, "rss_peak_mib", mib)])
        header = ["slide", "library", "warm tiles/s", "p95 ms", "p99 ms", "cold tiles/s", "p95 ms", "p99 ms"]
        out += ["", f"**read_region, {sc}**, 4 threads", ""]
        out += table(header + ["warm peak MiB"], ["---", "---"] + ["--:"] * 7, rows)
    return out


def format_sections(text, cells):
    """The chart and the tables of every section that has them; the notes under them stay."""
    parts = re.split(r"(?m)^(?=## )", text)
    done = set()
    for i, part in enumerate(parts):
        if "```mermaid" not in part:
            continue
        slides = list(dict.fromkeys(re.findall(r"(?m)^\| ([a-z0-9-]+) \| \*?\*?lamelle", part)))
        done.update(slides)
        start = part.index("```mermaid")
        notes = part.find("\n¹ ", start)
        tail = part[notes:] if notes >= 0 else "\n"
        parts[i] = part[:start] + "\n".join(chart(slides[0], cells) + scenario_tables(slides, cells)) + "\n" + tail
    missing = {k[1] for k in cells} - done
    if missing:
        sys.exit(f"slides measured but in no section: {sorted(missing)}")
    return "".join(parts)


def against_local(cells, others):
    """(lamelle tiles/s, other tiles/s, cell, other) of every cell both measured, lamelle on a local file."""
    return [
        (cells[(sc, s, LOCAL, p, t)]["tiles_per_s"], row["tiles_per_s"], (sc, s, p, t), lib)
        for (sc, s, lib, p, t), row in sorted(cells.items())
        if lib in others and (sc, s, LOCAL, p, t) in cells
    ]


BOTH = ("OpenSlide", "fastslide")
AGAINST = [
    ("OpenSlide and fastslide", BOTH, None, None),
    ("OpenSlide", ("OpenSlide",), None, None),
    ("fastslide", ("fastslide",), None, None),
    ("OpenSlide, warm, 4 threads", ("OpenSlide",), "warm", 4),
    ("fastslide, warm, 4 threads", ("fastslide",), "warm", 4),
    ("OpenSlide, cold, 4 threads", ("OpenSlide",), "cold", 4),
    ("fastslide, cold, 4 threads", ("fastslide",), "cold", 4),
]


def speed_up(cells, others, ps, threads):
    pairs = [(a, b) for a, b, k, _ in against_local(cells, others) if ps is None or k[2:] == (ps, threads)]
    won = sum(a >= b for a, b in pairs)
    return len(pairs), won, geomean([a / b for a, b in pairs])


def summary_block(new, old):
    (name, cells, apart), (old_name, old_cells, _) = new, old
    families = [("CZI", "czi"), ("Huron", "huron"), ("OME-TIFF", "ome"), ("strip TIFF", "tiff"), ("Trestle", "trestle")]
    counts = collections.Counter(k[1].split("-")[0] for k in apart)
    if set(counts) - {f for _, f in families}:
        sys.exit(f"not comparable cells of a family without a name: {dict(counts)}")
    why = ", ".join(f"{n} {counts[f]}" for n, f in families if counts[f])
    out = [
        f"Throughput of lamelle {name} on local files against each library, over every cell both measured (every "
        "slide and scenario; 1 and 4 threads; warm and cold). A cell is won when lamelle reads at least as many "
        f"tiles per second. {len(apart)} cells against fastslide are left out as not comparable: there fastslide "
        "reads another image or another level than lamelle, or returns pixels the check cannot compare with "
        f"lamelle's ({why}; the reason under each format).",
        "",
    ]
    rows, versus = [], []
    for title, others, ps, threads in AGAINST:
        n, won, x = speed_up(cells, others, ps, threads)
        rows.append([title, n, won, n - won, f"{x:.2f}×"])
        old_n, old_won, old_x = speed_up(old_cells, others, ps, threads)
        versus.append([title, f"{old_x:.2f}×", f"{x:.2f}×", f"{old_won} of {old_n}", f"{won} of {n}"])
    header = ["lamelle against", "cells", "won", "lost", "geometric mean of the speed-up"]
    out += table(header, ["---"] + ["--:"] * 4, rows)
    out += ["", f"The same ratios for {old_name} and {name}, measured in the same run against the same numbers of "
            "OpenSlide and fastslide:", ""]
    header = ["lamelle against", f"speed-up, {old_name}", f"speed-up, {name}", f"won, {old_name}", f"won, {name}"]
    out += table(header, ["---"] + ["--:"] * 4, versus)

    rows = []
    for lib in (S3, DC):
        row = [lib]
        for ps in ("warm", "cold"):
            v = [
                r["tiles_per_s"] / cells[(sc, s, LOCAL, ps, t)]["tiles_per_s"]
                for (sc, s, l, p, t), r in cells.items()
                if l == lib and p == ps and (sc, s, LOCAL, ps, t) in cells
            ]
            row.append(f"{geomean(v):.2f} ({len(v)} cells)")
        rows.append(row)
    out += ["", f"lamelle {name} reading the slide from S3 with the async API, against the blocking reads of the "
            "local file (geometric mean of tiles/s, S3 ÷ local file, over every slide, scenario and thread "
            "count). `random` and the scans make 32 reads at once from S3, more than on the local file, which "
            "helps S3:", ""]
    return out + table(["storage", "warm", "cold"], ["---", "--:", "--:"], rows)


def mean(rows, column):
    return f"{geomean([float(r[column]) for r in rows]):.2f}"


def gain_block(gain, name, old_name):
    rows = []
    for storage, kind, variant in STORAGES:
        here = [r for r in gain if (r["storage"], r["variant"]) == (kind, variant)]
        for sc in SCENARIOS:
            cells = [r for r in here if r["scenario"] == sc]
            rows.append([storage, sc] + [mean(cells, c) for _, c in PARTS])
        rows.append([f"**{storage}**", "**all**"] + [f"**{mean(here, c)}**" for _, c in PARTS])
    out = [f"tiles/s of {name} ÷ {old_name}, geometric mean over the slides, 1 and 4 threads, cold and warm "
           f"({len(gain)} cells). Above 1, {name} is faster.", ""]
    out += table(["storage", "scenario"] + [p for p, _ in PARTS], ["---", "---"] + ["--:"] * 3, rows)

    rows = []
    for slide in sorted({r["slide"] for r in gain}):
        row = [slide]
        for _, column in PARTS[:2]:
            for _, kind, variant in STORAGES:
                row.append(mean([r for r in gain if (r["slide"], r["storage"], r["variant"]) == (slide, kind, variant)], column))
        rows.append(row)
    header = ["slide"] + [f"{p}: {s}" for p in ("lamelle", "decoders") for s in ("local", "S3", "S3 + cache")]
    out += ["", "By slide, over every scenario, thread count and pass:", ""]
    return out + table(header, ["---"] + ["--:"] * 6, rows)


def bounds(row):
    """The 95 % interval of both parts together."""
    return float(row["newnew_v030_lo"]), float(row["newnew_v030_hi"])


def read_gain_rows():
    with open(AWS / f"{NEW}.gain.tsv", encoding="utf-8") as f:
        return list(csv.DictReader(f, delimiter="\t"))


def slower_block(gain, name, old_name):
    names = {(kind, variant): storage for storage, kind, variant in STORAGES}
    under = sorted((r for r in gain if float(r["newnew_v030"]) < SLOWER), key=lambda r: float(r["newnew_v030"]))
    sure = [r for r in under if bounds(r)[1] < 1]
    short = [
        r for r in under
        if r not in sure and r["variant"] == "dc" and r["scenario"].startswith("scan") and r["slide"].startswith(SHORT)
    ]
    local = sum(r["storage"] == "fs" for r in under)

    def rows(cells):
        return [
            [r["slide"], names[(r["storage"], r["variant"])], r["scenario"], r["threads"], r["pass"],
             "%.2f [%.2f to %.2f]" % (float(r["newnew_v030"]), *bounds(r)), f"{float(r['newold_v030']):.2f}", f"{float(r['newnew_newold']):.2f}"]
            for r in cells
        ]

    header = ["slide", "storage", "scenario", "threads", "pass", f"{name} ÷ {old_name} [95 % interval]",
              "lamelle itself", "new decoders"]
    align = ["---", "---", "---", "--:", "---", "--:", "--:", "--:"]
    out = [f"Of {len(gain)} cells, {len(under)} read fewer than {SLOWER} times as many tiles per second with {name} as "
           f"with {old_name}: {local} on local files, {len(under) - local} from S3. For {len(sure)} of them the whole "
           f"95 % interval is below 1:", ""]
    out += table(header, align, rows(sure))
    out += ["", "Scans of VMU, strip TIFF and raw Huron with a disk cache that are below "
            f"{SLOWER}, but whose interval reaches 1 or more:", ""]
    out += table(header, align, rows(short))
    rest = [r for r in gain if float(r["newnew_v030"]) >= SLOWER and bounds(r)[1] < 1]
    return out + ["", f"{len(rest)} more cells are at {SLOWER} or above and still have their whole interval below 1, "
                  f"{sum(r['storage'] == 'fs' for r in rest)} of them on local files. The other cells are in the "
                  f"[gain file](bench/results/aws/{NEW}.gain.tsv)."]


def behind_block(new):
    name, cells, _ = new
    slow = [(a, b, k, lib) for a, b, k, lib in against_local(cells, BOTH) if a < b]
    rows = [
        [k[1], "read_region", k[0], k[2], k[3], tiles(a), lib, tiles(b), f"{a / b:.2f}"]
        for a, b, k, lib in sorted(slow, key=lambda x: (x[2][1], x[2][0], x[2][2], x[2][3]))
    ]
    header = ["slide", "read", "scenario", "pass", "threads", f"lamelle {name}", "other", "other tiles/s",
              "lamelle ÷ other"]
    align = ["---"] * 4 + ["--:", "--:", "---", "--:", "--:"]
    return table(header, align, rows or [["none"] + [""] * 8]) + ["", memory_sentence(cells)]


def memory_sentence(cells):
    """How often lamelle, on a local file, peaks above each library in memory."""
    parts = []
    for other in BOTH:
        pairs = [
            (cells[(sc, s, LOCAL, p, t)]["rss_peak_mib"] / row["rss_peak_mib"], s)
            for (sc, s, lib, p, t), row in cells.items()
            if lib == other and (sc, s, LOCAL, p, t) in cells
        ]
        above = [x for x in pairs if x[0] > 1]
        most, slide = max(above)
        parts.append(f"above {other}'s in {len(above)} of {len(pairs)} cells (up to {most:.2f} times, on {slide})")
    return f"Peak memory is not always lower: on local files, lamelle's is {' and '.join(parts)}."


def drift_block(new):
    name, cells, _ = new
    out = []
    for other, sha in EARLIER.items():
        _, earlier, _ = load(sha)
        parts = []
        for lib in BOTH:
            v = [earlier[k]["tiles_per_s"] / cells[k]["tiles_per_s"] for k in cells if k[2] == lib and k in earlier]
            parts.append(f"{lib} {(geomean(v) - 1) * 100:+.1f} %")
        out.append(f"{other}: {', '.join(parts)}")
    return [f"- The libraries lamelle is compared with did not read at quite the same speed in the runs made at other "
            f"times. Against the run of {name}, geometric mean of tiles/s: {'; '.join(out)}."]


def block(text, name, lines):
    pattern = re.compile(rf"(<!-- tables\.py: {name} -->\n).*?(<!-- tables\.py: end -->)", re.DOTALL)
    text, n = pattern.subn(lambda m: m.group(1) + "\n".join(lines) + "\n" + m.group(2), text)
    if n != 1:
        sys.exit(f"BENCH.md: {n} blocks named {name}")
    return text


def render(text):
    """BENCH.md `text` with its generated parts written again."""
    new, old = load(NEW), load(OLD)
    gain = read_gain_rows()
    text = format_sections(text, new[1])
    text = block(text, "summary", summary_block(new, old))
    text = block(text, "gain", gain_block(gain, new[0], old[0]))
    text = block(text, "slower", slower_block(gain, new[0], old[0]))
    text = block(text, "behind", behind_block(new))
    return block(text, "drift", drift_block(new))


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--check", action="store_true", help="change nothing; fail if BENCH.md would change")
    a = p.parse_args()
    path = ROOT / "BENCH.md"
    text = path.read_text(encoding="utf-8")
    out = render(text)
    if a.check:
        if out != text:
            print("BENCH.md does not match the result files: run python3 -I bench/ci/tables.py", file=sys.stderr)
            return 1
    else:
        path.write_text(out, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
