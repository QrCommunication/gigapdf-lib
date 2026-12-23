#!/usr/bin/env python3
"""Fail when a Hebrew training line's image and its label disagree.

The recognizer is trained to emit, left to right, exactly the glyphs it sees. That only
holds when the image is the line **as a scan shows it** — the logical string shaped by a
bidi-capable rasteriser — and the label is that rendering's left-to-right glyph order
(the visual string, `bidi.algorithm.get_display`).

This check renders sample lines with the trainer's own renderer and verifies that

  * the label is `get_display(text)`, and
  * the image is the correct bidi rendering of `text`, and
  * the image is NOT the rendering of the already-visual string (the double-bidi image a
    rasteriser produces when it is handed `get_display(text)` and re-runs the bidi
    algorithm on it).

Run:  python3 check_hebrew_labels.py [font.ttf ...]
Exit: 0 when every sample agrees, 1 otherwise, 2 when no Hebrew font was found.
"""
import ast
import os
import sys

import numpy as np
from PIL import Image, ImageDraw, ImageFont

try:
    from bidi.algorithm import get_display
except Exception:  # pragma: no cover - environment guard
    raise SystemExit("pip install python-bidi  (required for Hebrew RTL visual ordering)")

HERE = os.path.dirname(os.path.abspath(__file__))
TRAIN_PY = os.path.join(HERE, "train_hebrew.py")
REC_H = 48
SIZE = 32

SAMPLES = [
    "שלום עולם",
    "תלמיד שמיני טלפון מאי איך",
    "מספר 12345 תל אביב",
    "דוח מס 2026 סהכ 15000",
    "אבגד",
]


class _Random:
    """Deterministic stand-in for the renderer's randomness (one font, one size, no noise)."""

    @staticmethod
    def choice(seq):
        return seq[0]

    @staticmethod
    def randint(_a, _b):
        return SIZE

    @staticmethod
    def random():
        return 1.0  # never below the augmentation thresholds

    @staticmethod
    def uniform(a, _b):
        return a


def load_renderer():
    """The trainer's `render_line`, from the shared module or from the legacy inline copy."""
    sys.path.insert(0, HERE)
    try:
        import hebrew_render as shared

        shared.random = _Random  # one font, one size, no augmentation
        return shared.render_line, shared
    except ImportError:
        pass
    tree = ast.parse(open(TRAIN_PY, encoding="utf-8").read())
    fn = next(
        n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "render_line"
    )
    module = ast.Module(body=[fn], type_ignores=[])
    namespace = {
        "random": _Random,
        "np": np,
        "Image": Image,
        "ImageDraw": ImageDraw,
        "ImageFont": ImageFont,
        "get_display": get_display,
        "REC_H": REC_H,
    }
    exec(compile(module, TRAIN_PY, "exec"), namespace)  # noqa: S102 - checked source
    return namespace["render_line"], namespace


def reference(text, font):
    """Render `text` the way a scan shows it (logical string, bidi-shaped)."""
    probe = ImageDraw.Draw(Image.new("RGB", (8, 8)))
    bb = probe.textbbox((0, 0), text, font=font, direction="rtl", language="he")
    w, h = max(bb[2] - bb[0] + 12, 8), max(bb[3] - bb[1] + 12, 8)
    img = Image.new("RGB", (w, h), (255, 255, 255))
    ImageDraw.Draw(img).text(
        (6 - bb[0], 6 - bb[1]), text, font=font, fill=(0, 0, 0), direction="rtl", language="he"
    )
    return np.asarray(img.resize((max(1, round(REC_H * w / h)), REC_H), Image.BILINEAR), dtype=np.float32)


def diff(a, b):
    w = min(a.shape[1], b.shape[1])
    h = min(a.shape[0], b.shape[0])
    if w < 4 or h < 4:
        return float("inf")
    return float(np.abs(a[:h, :w] - b[:h, :w]).mean())


def main():
    fonts = [a for a in sys.argv[1:] if a.endswith((".ttf", ".otf"))]
    if not fonts:
        fonts = [
            p
            for p in (
                "/usr/share/fonts/truetype/noto/NotoSerifHebrew-Regular.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            )
            if os.path.exists(p)
        ]
    if not fonts:
        print("no Hebrew font found — pass one: check_hebrew_labels.py <font.ttf>", file=sys.stderr)
        return 2

    render_line, _ns = load_renderer()
    font = ImageFont.truetype(fonts[0], SIZE)
    failures = 0
    for text in SAMPLES:
        arr, label = render_line(text, fonts)
        correct = reference(text, font)
        mirrored = reference(get_display(text), font)
        problems = []
        if label != get_display(text):
            problems.append(f"label {label!r} is not get_display(text) {get_display(text)!r}")
        d_ok = diff(arr, correct)
        d_bad = diff(arr, mirrored)
        if d_ok > 1.0:
            problems.append(
                f"image is not the bidi rendering of the text (|Δ|={d_ok:.2f}); "
                f"it matches the double-bidi rendering instead (|Δ|={d_bad:.2f})"
                if d_bad < 1.0
                else f"image is not the bidi rendering of the text (|Δ|={d_ok:.2f})"
            )
        if problems:
            failures += 1
            print(f"FAIL {text!r}")
            for p in problems:
                print(f"     {p}")
        else:
            print(f"ok   {text!r}  label={label!r}")

    if failures:
        print(f"\n{failures}/{len(SAMPLES)} samples disagree: image and label are misaligned")
        return 1
    print(f"\n{len(SAMPLES)}/{len(SAMPLES)} samples agree: the image is the scan, the label is its glyph order")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
