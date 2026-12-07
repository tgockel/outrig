#!/usr/bin/env python3
"""Capture run-new's ratatui buffer as two reproducible SVG terminal images.

The Rust fixture renders the same conversation at 16-color and truecolor depth.
This script paints the actual buffer cells against representative light and dark
terminal palettes. It does not start an agent or require an interactive terminal.
"""

import html
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
OUTPUT = ROOT / "doc/reference/images"
COL = 9
ROW = 19


def svg(rows, name):
    light = name == "light-ansi"
    background = "#f9f9f7" if light else "#141820"
    foreground = "#202124" if light else "#eceef2"
    palette = {
        "Reset": foreground,
        "Black": "#111111",
        "Gray": "#c8c8c8",
        "DarkGray": "#686868",
        "Magenta": "#83318c",
        "Red": "#b02b43",
    }

    def color(value, default):
        if value == "Reset":
            return default
        if value.startswith("Rgb("):
            return "#" + "".join(f"{int(x):02x}" for x in value[4:-1].split(", "))
        return palette[value]

    width = len(rows[0]) * COL + 32
    height = len(rows) * ROW + 48
    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" '
        f'aria-label="run-new conversation in a {"light 16-color" if light else "dark truecolor"} terminal">',
        f'<rect width="{width}" height="{height}" rx="10" fill="{background}"/>',
        f'<rect x="0.5" y="0.5" width="{width-1}" height="{height-1}" rx="10" '
        f'fill="none" stroke="{"#c2c2c2" if light else "#414851"}"/>',
    ]
    for y, row in enumerate(rows):
        for x, (symbol, fg, bg, modifier) in enumerate(row):
            if bg != "Reset" or "REVERSED" in modifier:
                fill = color(bg, background)
                if "REVERSED" in modifier:
                    fill = color(fg, foreground)
                parts.append(f'<rect x="{16+x*COL}" y="{23+y*ROW}" width="{COL}" '
                             f'height="{ROW}" fill="{fill}"/>')
            if not symbol.strip():
                continue
            ink = color(fg, foreground)
            if "REVERSED" in modifier:
                ink = color(bg, background)
            attrs = [f'fill="{ink}"']
            if "BOLD" in modifier:
                attrs.append('font-weight="bold"')
            if "ITALIC" in modifier:
                attrs.append('font-style="italic"')
            if "UNDERLINED" in modifier:
                attrs.append('text-decoration="underline"')
            if "DIM" in modifier:
                attrs.append('opacity="0.65"')
            parts.append(f'<text x="{16+x*COL}" y="{38+y*ROW}" '
                         f'{" ".join(attrs)}>{html.escape(symbol)}</text>')
    parts.insert(3, '<g font-family="DejaVu Sans Mono, monospace" font-size="15" '
                    'xml:space="preserve">')
    parts.append('</g></svg>')
    return "\n".join(parts) + "\n"


def main():
    OUTPUT.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        env = dict(os.environ, OUTRIG_SCREENSHOT_DIR=directory)
        subprocess.run(
            ["cargo", "test", "-p", "outrig-cli", "--lib",
             "cli::run_new::screen::render::tests::export_visual_fixture"],
            cwd=ROOT, env=env, check=True,
        )
        for name in ("light-ansi", "dark-truecolor"):
            rows = json.loads((Path(directory) / f"{name}.json").read_text())
            (OUTPUT / f"run-new-{name}.svg").write_text(svg(rows, name))


if __name__ == "__main__":
    main()
