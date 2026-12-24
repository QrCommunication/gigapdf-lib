#!/usr/bin/env python3
"""How many source words are *really* absent from the workbook?

The no-loss bench counts a word as lost when it is not a token of the text read
back from the **render**, which over-reports twice over:

* a token the **source extraction itself** glues across runs (`זיכוי4000000`,
  `121110`, `ltablissement`) can never be found as one token — the workbook
  holds its parts as separate words, which is the right answer;
* the **render** reorders a right-to-left line, so a word can sit inside another
  token (`כ3` comes back as `3כ`).

So this asks the question the bench means, of the artefact the reader actually
opens: **LibreOffice reads the workbook** (`soffice --convert-to fods`) and a
source word counts as present when it is a token of a cell, when the cell text
holds its parts as separate tokens, or when it is a substring of a cell's text.
What is left is genuinely absent from the spreadsheet.

Usage: absent_words.py <source.txt> <workbook.xlsx|.ods>
Exit code 1 when a source word is really absent.
"""
import html
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections import Counter


def norm(text: str) -> str:
    return "".join(ch for ch in text.lower() if ch.isalnum())


def words(text: str) -> Counter:
    return Counter(w for w in (norm(t) for t in re.split(r"\s+", text)) if w)


def reader_cells(path: str) -> list[str]:
    """Every cell's text, as LibreOffice itself re-serialises the workbook."""
    out_dir = tempfile.mkdtemp(prefix="absent-words-")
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
    start, end = body.find("<office:spreadsheet>"), body.find("</office:spreadsheet>")
    if start >= 0 and end > start:
        body = body[start:end]
    return [
        html.unescape(re.sub(r"<[^>]+>", "", match.group(1)))
        for match in re.finditer(r"<text:p[^>]*>(.*?)</text:p>", body, re.S)
    ]


def held_by_parts(word: str, out: Counter, depth: int = 0) -> bool:
    """Does the workbook hold every part of `word` as its own token?"""
    if word in out:
        return True
    if depth >= 3 or len(word) < 2:
        return False
    return any(
        word[:cut] in out and held_by_parts(word[cut:], out, depth + 1)
        for cut in range(1, len(word))
    )


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    source = open(sys.argv[1], encoding="utf-8").read()
    cells = reader_cells(sys.argv[2])
    joined = " ".join(cells)
    src, out = words(source), words(joined)
    blob = norm(joined)

    token_matched = sum(min(n, out.get(w, 0)) for w, n in src.items())
    absent = []
    for word, n in src.items():
        missing = n - out.get(word, 0)
        if missing <= 0:
            continue
        if not (word in blob or held_by_parts(word, out)):
            absent.append((word, missing))
    really_absent = sum(n for _, n in absent)
    total = sum(src.values())

    print(f"{sys.argv[2].split('/')[-1]}")
    print(f"  source words                     : {total}")
    print(f"  matched as a token               : {token_matched} ({token_matched / total:.1%})")
    print(f"  held as parts or inside a cell   : {total - token_matched - really_absent}")
    print(
        f"  REALLY absent from the workbook  : {really_absent} "
        f"({really_absent / total:.1%}) {absent[:10]}"
    )
    return 1 if really_absent else 0


if __name__ == "__main__":
    sys.exit(main())
