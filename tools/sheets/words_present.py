#!/usr/bin/env python3
"""Is any word of the source *absent* from the rendered spreadsheet?

The no-loss bench counts words as whitespace-separated tokens of the text read
back from the rendered PDF, so a word that is present but re-tokenised — two
adjacent cells drawn with no gap, a word broken across two lines — counts as
lost. This answers the question the bench cannot: for every word of the source,
is it in the rendered sheet at all, as a substring of the normalised text?

Usage: words_present.py <source.txt> <rendered.pdf>
Exit code 1 when a word is absent.
"""
import re
import subprocess
import sys
from collections import Counter


def norm(text):
    return "".join(ch for ch in text.lower() if ch.isalnum())


def main():
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    source = open(sys.argv[1], encoding="utf-8").read()
    rendered = subprocess.run(
        ["pdftotext", sys.argv[2], "-"], capture_output=True, text=True, check=True
    ).stdout
    flat = norm(rendered)
    words = Counter(w for w in (norm(t) for t in re.split(r"\s+", source)) if w)
    absent = [w for w in words if w not in flat]
    print(f"{sys.argv[2]}")
    print(f"  distinct source words : {len(words)}")
    print(f"  absent from the render: {len(absent)} {absent[:20]}")
    return 1 if absent else 0


if __name__ == "__main__":
    sys.exit(main())
