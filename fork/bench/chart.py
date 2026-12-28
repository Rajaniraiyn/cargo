#!/usr/bin/env python3
"""Draws the chart for the README and the website from projects.json, which projects.py writes.

    python -I fork/bench/chart.py
"""

import json
from html import escape
from pathlib import Path

HERE = Path(__file__).resolve().parent
WIDTH, LEFT, RIGHT, TOP, ROW, BAR = 760, 100, 70, 96, 48, 14
TITLE = "Building in a second git worktree"
STEP = "second worktree"
STYLE = """
.bg { fill: #ffffff } .title, .value { fill: #191919 } .text { fill: #666666 }
.fork { fill: #257de0 } .official { fill: #b4b4b4 } .axis { stroke: #dcdcdc }
@media (prefers-color-scheme: dark) {
  .bg { fill: #191919 } .title, .value { fill: #efefef } .text { fill: #9c9c9c }
  .fork { fill: #338ced } .official { fill: #6e6e6e } .axis { stroke: #383838 }
}
text { font: 13px system-ui, -apple-system, "Segoe UI", sans-serif } .title { font-size: 16px; font-weight: 600 }
.value { font-variant-numeric: tabular-nums }
"""


def bar(x, y, width, name):
    """Square at the baseline, rounded at the end."""
    r = min(4, width / 2)
    return (f'<path class="{name}" d="M{x} {y}h{width - r:.1f}q{r:.1f} 0 {r:.1f} {r:.1f}v{BAR - 2 * r:.1f}'
            f'q0 {r:.1f} {-r:.1f} {r:.1f}h{r - width:.1f}z"/>')


def main():
    projects = json.loads((HERE / "projects.json").read_text(encoding="utf-8"))
    rows = [(name, project["official"][STEP]["seconds"], project["fork"][STEP]["seconds"])
            for name, project in projects.items()]
    height = TOP + ROW * len(rows) + 8
    scale = (WIDTH - LEFT - RIGHT) / max(max(row[1:]) for row in rows)
    description = "; ".join(f"{name}: {a:.1f} seconds with official Cargo, {b:.1f} with this fork" for name, a, b in rows)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {height}" role="img" aria-labelledby="t">',
           f'<title id="t">{escape(TITLE)}. {escape(description)}</title>',
           f"<style>{STYLE}</style>", f'<rect class="bg" width="{WIDTH}" height="{height}" rx="8"/>',
           f'<text class="title" x="20" y="32">{escape(TITLE)}</text>',
           f'<text class="text" x="{WIDTH - 20}" y="32" text-anchor="end">seconds, shorter is better</text>']
    for x, name, label in ((20, "official", "Official Cargo"), (150, "fork", "This fork")):
        out.append(f'<rect class="{name}" x="{x}" y="52" width="12" height="12" rx="3"/>'
                   f'<text class="text" x="{x + 18}" y="63">{escape(label)}</text>')
    for i, (name, *values) in enumerate(rows):
        y = TOP + ROW * i
        out.append(f'<text class="title" style="font-size:13px;font-weight:400" x="{LEFT - 12}" y="{y + BAR + 6}" text-anchor="end">{escape(name)}</text>')
        for j, (kind, value) in enumerate(zip(("official", "fork"), values)):
            top, width = y + j * (BAR + 2), max(2, value * scale)
            out.append(bar(LEFT, top, width, kind))
            out.append(f'<text class="value" x="{LEFT + width + 7:.1f}" y="{top + 12}">{value:.1f}</text>')
    out.append(f'<path class="axis" d="M{LEFT - .5} {TOP - 6}V{height - 16}"/></svg>')
    (HERE.parent / "site" / "chart.svg").write_bytes(("\n".join(out) + "\n").encode())


if __name__ == "__main__":
    main()
