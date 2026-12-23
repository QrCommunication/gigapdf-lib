"""Hebrew line renderer shared by the trainer and its label check.

A training line is rendered **the way a scan shows it** — the logical string shaped by a
bidi-capable rasteriser — and labelled with its **visual** order, which is the order the
glyphs appear in from left to right. The recognizer therefore only has to learn to read
what it sees; the engine turns the visual order back into logical order at inference
(`visual_to_logical` in `crates/ocr-rten/src/lib.rs`, `rtl: true`).

Handing a rasteriser an already-visual string makes it run the bidi algorithm a second
time, so the image ends up showing the glyphs in logical order while the label stays
visual: image and label disagree, and the recognizer has to learn a whole-line reversal
instead of reading. `check_hebrew_labels.py` fails on that misalignment.
"""
import random

import numpy as np
from PIL import Image, ImageDraw, ImageFont

try:
    from bidi.algorithm import get_display
except Exception:  # pragma: no cover - environment guard
    raise SystemExit("pip install python-bidi  (required for Hebrew RTL visual ordering)")

REC_H = 48  # must match OcrEngine REC_H


def render_line(text, fonts, rec_h=REC_H, augment=True):
    """Render a logical Hebrew string as a scan shows it.

    Returns `(image, visual_label)`: the image is the line at `rec_h` pixels high, RGB
    float32 in 0..255; the label is `get_display(text)`, the left-to-right glyph order.
    """
    visual = get_display(text)
    font = ImageFont.truetype(random.choice(fonts), random.randint(28, 40))
    probe = ImageDraw.Draw(Image.new("RGB", (8, 8)))
    bb = probe.textbbox((0, 0), text, font=font, direction="rtl", language="he")
    w, h = max(bb[2] - bb[0] + 12, 8), max(bb[3] - bb[1] + 12, 8)
    img = Image.new("RGB", (w, h), (255, 255, 255))
    ImageDraw.Draw(img).text(
        (6 - bb[0], 6 - bb[1]), text, font=font, fill=(0, 0, 0), direction="rtl", language="he"
    )
    # scale to height REC_H
    nw = max(1, round(rec_h * w / h))
    img = img.resize((nw, rec_h), Image.BILINEAR)
    # light scan-like augmentation (kept gentle — heavy noise made the small model underfit)
    if augment and random.random() < 0.35:
        img = img.rotate(random.uniform(-1.5, 1.5), expand=False, fillcolor=(255, 255, 255))
    arr = np.asarray(img, dtype=np.float32)
    if augment and random.random() < 0.35:
        arr += np.random.normal(0, random.uniform(2, 7), arr.shape)
    arr = np.clip(arr, 0, 255)
    return arr, visual
