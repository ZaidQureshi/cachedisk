#!/usr/bin/env python3
"""Draws the performance charts of the README and the website.

Reads docs/perf/results.json and writes, for each chart in it,
docs/perf/NAME-light.svg and docs/perf/NAME-dark.svg (the README picks one
by the reader's theme) and docs/perf/NAME.svg, which takes its colours from
the reader's system setting (the website inlines it). Standard library only.

    python3 scripts/perf-charts.py
"""

import json
import sys
from html import escape
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PERF = ROOT / "docs" / "perf"

# Fixed series order and colours (checked for colour-blind separation; every
# bar also carries its value and the legend names each series).
SERIES = {
    "nas": {"light": "#C2410C", "dark": "#EA580C"},
    "disk": {"light": "#15803D", "dark": "#22A355"},
    "local": {"light": "#2563EB", "dark": "#3B82F6"},
}
THEMES = {
    "light": {"ink": "#14171C", "muted": "#5B6472", "grid": "#E3E6EB", "bg": "#FFFFFF"},
    "dark": {"ink": "#ECEEF2", "muted": "#9AA3B2", "grid": "#2E343E", "bg": "#181C22"},
}

W = 760
LEFT = 150
RIGHT = 70
BAR = 14
GAP = 2
GROUP_GAP = 18
TOP = 74
FONT = "Inter, system-ui, -apple-system, 'Segoe UI', sans-serif"


def fmt(v, unit):
    if unit == "IOPS":
        if v >= 1_000_000:
            return f"{v / 1_000_000:g}M"
        return f"{v / 1000:,.0f}k" if v >= 10000 else f"{v / 1000:,.1f}k"
    return f"{v:,.0f}"


def nice_max(v):
    """The axis end and tick step: 3 to 5 ticks of 1, 2, 2.5 or 5 x 10^k."""
    k = 10 ** (len(str(int(v))) - 2)
    for step in (m * k * t for t in (1, 10, 100) for m in (1, 2, 2.5, 5)):
        if step * 5 >= v:
            n = -(-v // step)
            return n * step, step
    return v, v


def chart(spec, mode):
    """One chart; mode 'light', 'dark' or 'auto' (CSS classes, both)."""
    series = spec["series"]
    groups = spec["groups"]
    unit = spec["unit"]
    vmax = max(v for g in groups for v in g["values"].values() if v is not None)
    axis_max, step = nice_max(vmax)
    plot_w = W - LEFT - RIGHT
    per_group = len(series) * BAR + (len(series) - 1) * GAP
    h = TOP + len(groups) * (per_group + GROUP_GAP) + 34

    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {h}" width="{W}" height="{h}" '
        f'role="img" aria-labelledby="t-{spec["name"]} d-{spec["name"]}" font-family="{FONT}">',
        f'<title id="t-{spec["name"]}">{escape(spec["title"])}</title>',
        f'<desc id="d-{spec["name"]}">{escape(describe(spec))}</desc>',
    ]
    if mode == "auto":
        lt, dk = THEMES["light"], THEMES["dark"]
        # Class names start with "pc-": the website inlines these charts.
        css = [f".pc-bg{{fill:{lt['bg']}}}.pc-ink{{fill:{lt['ink']}}}.pc-mu{{fill:{lt['muted']}}}.pc-gr{{stroke:{lt['grid']}}}"]
        css += [f".pc-s-{k}{{fill:{c['light']}}}" for k, c in SERIES.items()]
        css.append("@media (prefers-color-scheme: dark){" + f".pc-bg{{fill:{dk['bg']}}}.pc-ink{{fill:{dk['ink']}}}.pc-mu{{fill:{dk['muted']}}}.pc-gr{{stroke:{dk['grid']}}}")
        css += [f".pc-s-{k}{{fill:{c['dark']}}}" for k, c in SERIES.items()]
        css.append("}")
        out.append("<style>" + "".join(css) + "</style>")

        def paint(kind):
            return f'class="pc-{kind}"'
    else:
        t = THEMES[mode]
        colours = {"bg": t["bg"], "ink": t["ink"], "mu": t["muted"]}
        colours.update({f"s-{k}": c[mode] for k, c in SERIES.items()})

        def paint(kind):
            if kind == "gr":
                return f'stroke="{t["grid"]}"'
            return f'fill="{colours[kind]}"'

    out.append(f'<rect {paint("bg")} x="0" y="0" width="{W}" height="{h}" rx="8"/>')
    out.append(f'<text {paint("ink")} x="16" y="28" font-size="16" font-weight="600">{escape(spec["title"])}</text>')
    out.append(f'<text {paint("mu")} x="16" y="48" font-size="12.5">{escape(spec["subtitle"])}</text>')
    # Legend.
    x = LEFT
    for s in series:
        out.append(f'<rect {paint("s-" + s["key"])} x="{x}" y="58" width="10" height="10" rx="2"/>')
        out.append(f'<text {paint("ink")} x="{x + 15}" y="67" font-size="12">{escape(s["label"])}</text>')
        x += 26 + 6.6 * len(s["label"])
    # Grid and axis.
    y0, y1 = TOP - 2, h - 30
    v = 0
    while v <= axis_max + 1e-9:
        gx = LEFT + plot_w * v / axis_max
        out.append(f'<line {paint("gr")} x1="{gx:.1f}" y1="{y0}" x2="{gx:.1f}" y2="{y1}" stroke-width="1"/>')
        out.append(f'<text {paint("mu")} x="{gx:.1f}" y="{y1 + 16}" font-size="11" text-anchor="middle">{fmt(v, unit) if v else "0"}</text>')
        v += step
    out.append(f'<text {paint("mu")} x="{LEFT - 10}" y="{y1 + 16}" font-size="11" text-anchor="end">{escape(unit)}</text>')
    # Bars.
    y = TOP + 4
    for g in groups:
        mid = y + per_group / 2
        lines = g["label"].split("\n")
        for i, line in enumerate(lines):
            dy = (i - (len(lines) - 1) / 2) * 15 + 4
            cls = "ink" if i == 0 else "mu"
            size = 12.5 if i == 0 else 11
            out.append(f'<text {paint(cls)} x="{LEFT - 10}" y="{mid + dy:.1f}" font-size="{size}" text-anchor="end">{escape(line)}</text>')
        for s in series:
            val = g["values"].get(s["key"])
            if val is not None:
                bw = max(plot_w * val / axis_max, 2)
                tip = f'{g["label"].splitlines()[0]}, {s["label"]}: {val:,.0f} {unit}'
                # Square at the baseline, rounded at the data end.
                r = 4 if bw > 8 else 0
                path = (f"M{LEFT},{y} h{bw - r:.1f} a{r},{r} 0 0 1 {r},{r} v{BAR - 2 * r} "
                        f"a{r},{r} 0 0 1 -{r},{r} h-{bw - r:.1f} z")
                out.append(f'<path {paint("s-" + s["key"])} d="{path}"><title>{escape(tip)}</title></path>')
                out.append(f'<text {paint("ink")} x="{LEFT + bw + 6:.1f}" y="{y + BAR - 3}" font-size="11.5">{fmt(val, unit)}</text>')
            y += BAR + GAP
        y += GROUP_GAP - GAP
    out.append("</svg>")
    return "\n".join(out) + "\n"


def describe(spec):
    parts = []
    for g in spec["groups"]:
        vals = ", ".join(
            f'{s["label"]} {g["values"][s["key"]]:,.0f}' for s in spec["series"] if g["values"].get(s["key"]) is not None
        )
        parts.append(f'{g["label"].splitlines()[0]}: {vals} {spec["unit"]}')
    return "; ".join(parts) + "."


def main():
    data = json.loads((PERF / "results.json").read_text())
    for spec in data["charts"]:
        for mode in ("light", "dark", "auto"):
            name = spec["name"] + ("" if mode == "auto" else f"-{mode}") + ".svg"
            (PERF / name).write_text(chart(spec, mode))
            print(f"wrote docs/perf/{name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
