#!/usr/bin/env python3
"""Do two neighbouring cells ever render as one glued word?

`pdftotext` on the rendered workbook sometimes yields a token that is two words
stuck together (`513637595תחילת`). This classifies every such token:

  * **intra-cell** — both halves live in the *same* cell: poppler reordered a
    right-to-left line and emitted an LTR island (a number) glued to the RTL run
    that follows it;
  * **cross-cell** — the halves come from two different cells, i.e. two
    neighbouring cells were drawn with no gap between them.

Cross-cell is the number a column width, an indent or a padding can fix, and it
must stay at zero. Intra-cell is what the exporter's direction-boundary gap
(`separate_direction_runs`) addresses.

A token counts as glued when the render holds it, the source does not, and it is
not merely a source token the render split into its parts.

Usage: glued_check.py <source.txt> <workbook.xlsx> <rendered.pdf>
Exit code 1 when a token spans two cells.
"""
import html
import re
import subprocess
import sys
import zipfile
from collections import Counter


def norm(text):
    return "".join(ch for ch in text.lower() if ch.isalnum())


def words(text):
    return Counter(w for w in (norm(t) for t in re.split(r"\s+", text)) if w)


def cells_of(path):
    """The normalised text of every non-empty cell of an XLSX workbook."""
    out = []
    with zipfile.ZipFile(path) as archive:
        for name in sorted(archive.namelist()):
            if not name.startswith("xl/worksheets/sheet"):
                continue
            xml = archive.read(name).decode("utf-8", "replace")
            for match in re.finditer(r'<c r="[A-Z]+\d+"[^>]*>(.*?)</c>', xml, re.S):
                pieces = re.findall(r"<t[^>]*>(.*?)</t>", match.group(1), re.S)
                pieces += re.findall(r"<v>(.*?)</v>", match.group(1), re.S)
                text = html.unescape(" ".join(pieces))
                if norm(text):
                    out.append(norm(text))
    return out


def main():
    if len(sys.argv) != 4:
        print(__doc__)
        return 2
    source = open(sys.argv[1], encoding="utf-8").read()
    rendered = subprocess.run(
        ["pdftotext", sys.argv[3], "-"], capture_output=True, text=True, check=True
    ).stdout
    src_words, out_words = words(source), words(rendered)
    src_blob = norm(source)
    cell_chars = [Counter(cell) for cell in cells_of(sys.argv[2])]

    glued = [w for w, n in out_words.items() if n > src_words.get(w, 0) and w not in src_blob]
    intra, cross = 0, []
    for token in glued:
        need = Counter(token)
        if any(all(cell.get(ch, 0) >= n for ch, n in need.items()) for cell in cell_chars):
            intra += 1
        else:
            cross.append(token)
    print(f"{sys.argv[2].split('/')[-1]}  ({sys.argv[3].split('/')[-2]})")
    print(f"  glued tokens {len(glued)}: intra-cell {intra}, cross-cell {len(cross)} {cross[:6]}")
    return 1 if cross else 0


if __name__ == "__main__":
    sys.exit(main())
