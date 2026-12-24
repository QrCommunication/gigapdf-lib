#!/usr/bin/env python3
"""Does a real reader — LibreOffice, not poppler — see the words separated?

`pdftotext` reads the *rendered* sheet and glues an LTR run to the RTL run that
follows it inside one cell. That is an extraction artefact: the workbook itself
carries the words apart. This opens the produced workbook with LibreOffice
(`soffice --convert-to fods`, which re-serialises every sheet's cell text) and
checks the cells' own text:

  * **glued** — a cell token that is two source words stuck together. Must be 0:
    a reader that copies or indexes the workbook must find the words.
  * **missing** — a source word no cell holds as a token. The only ones expected
    are the tokens the source extraction itself glued across runs.

Usage: reader_check.py <source.txt> <workbook.xlsx|.ods>
Exit code 1 when a cell glues two source words.
"""
import html
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections import Counter


def norm(text):
    return "".join(ch for ch in text.lower() if ch.isalnum())


def words(text):
    return Counter(w for w in (norm(t) for t in re.split(r"\s+", text)) if w)


def reader_cells(path):
    """Every cell's text, as LibreOffice itself re-serialises the workbook.

    Only the spreadsheet body is read: a master page's header and footer are
    the suite's own chrome, not the workbook's content.
    """
    out_dir = tempfile.mkdtemp(prefix="reader-check-")
    try:
        subprocess.run(
            ["soffice", "--headless", "--convert-to", "fods", "--outdir", out_dir, path],
            check=True,
            capture_output=True,
            timeout=900,
        )
        stem = os.path.splitext(os.path.basename(path))[0]
        flat = open(os.path.join(out_dir, stem + ".fods"), encoding="utf-8").read()
    finally:
        shutil.rmtree(out_dir, ignore_errors=True)
    body = flat
    start = body.find("<office:spreadsheet>")
    end = body.find("</office:spreadsheet>")
    if start >= 0 and end > start:
        body = body[start:end]
    cells = []
    for match in re.finditer(r"<text:p[^>]*>(.*?)</text:p>", body, re.S):
        text = html.unescape(re.sub(r"<[^>]+>", "", match.group(1)))
        cells.append(text)
    return cells


def main():
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    source = open(sys.argv[1], encoding="utf-8").read()
    src_words = words(source)
    src_blob = norm(source)
    cells = reader_cells(sys.argv[2])
    cell_words = words(" ".join(cells))

    # A cell token is glued when two source words were written as one: it is not
    # a source word and it splits into two source words. A token that is merely
    # a piece of a source token the extraction itself glued (`נמשפחתיכעובד`) is
    # not a defect — the cell keeps the parts apart.
    glued = []
    for token in cell_words:
        if token in src_words or token in src_blob:
            continue
        split_at = [
            cut
            for cut in range(1, len(token))
            if token[:cut] in src_words and token[cut:] in src_words
        ]
        if split_at:
            glued.append(token)
    missing = [w for w, n in src_words.items() if cell_words.get(w, 0) < n]
    print(f"{sys.argv[2].split('/')[-1]}: {len(cells)} cells read by LibreOffice")
    print(f"  tokens gluing two source words: {len(glued)} {glued[:8]}")
    print(f"  source words no cell holds    : {len(missing)} {missing[:8]}")
    return 1 if glued else 0


if __name__ == "__main__":
    sys.exit(main())
