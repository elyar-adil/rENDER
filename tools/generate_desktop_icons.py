#!/usr/bin/env python3
"""Convert a selected square PNG into the checked-in desktop icon assets."""

import argparse
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="approved square PNG (at least 1024 px)")
    parser.add_argument("--out", type=Path, default=ROOT / "crates/render-browser/assets")
    args = parser.parse_args()
    source = Image.open(args.source).convert("RGBA")
    if source.width != source.height or source.width < 1024:
        parser.error("source must be square and at least 1024 px")
    args.out.mkdir(parents=True, exist_ok=True)
    for size in (16, 32, 48, 64, 128, 256, 512):
        source.resize((size, size), Image.Resampling.LANCZOS).save(
            args.out / f"render-{size}.png", optimize=True
        )
    source.resize((256, 256), Image.Resampling.LANCZOS).save(
        args.out / "render.ico",
        sizes=[(size, size) for size in (16, 24, 32, 48, 64, 128, 256)],
    )
    source.resize((1024, 1024), Image.Resampling.LANCZOS).save(args.out / "render.icns")


if __name__ == "__main__":
    main()
