#!/usr/bin/env python3
"""How many source words are *really* absent from the rendered sheet?

The no-loss bench counts a word as lost when it is not a token of the text read
back from the render. That over-reports: a token the **source extraction itself**
glues across runs (`זיכוי4000000`, `121110`, `ltablissement`) can never be found
as one token, because the sheet holds its parts as separate words — which is the
right answer, not a loss.

This recomputes the recall the way the question is actually meant: a source word
counts as present when it is a token of the render, or when the render holds its
parts as separate tokens. What is left is genuinely absent.

Usage: absent_words.py <source.txt> <rendered.pdf>
"""
import re
import subprocess
import sys
from collections import Counter


def norm(text: str) -> str:
    return "".join(ch for ch in text.lower() if ch.isalnum())


def words(text: str) -> Counter:
    return Counter(w for w in (norm(t) for t in re.split(r"\s+", text)) if w)


def held_by_parts(word: str, out: Counter, depth: int = 0) -> bool:
    """Is every part of `word` a token of the render?"""
    if word in out:
        return True
    if depth >= 3 or len(word) < 2:
        return False
    return any(
        part in out and held_by_parts(word[cut:], out, depth + 1)
        for cut in range(1, len(word))
        for part in (word[:cut],)
    )


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    source = open(sys.argv[1], encoding="utf-8").read()
    rendered = subprocess.run(
        ["pdftotext", sys.argv[2], "-"], capture_output=True, text=True, check=True
    ).stdout
    src, out = words(source), words(rendered)

    token_matched = sum(min(n, out.get(w, 0)) for w, n in src.items())
    absent = []
    for word, n in src.items():
        missing = n - out.get(word, 0)
        if missing <= 0:
            continue
        if not held_by_parts(word, out):
            absent.append((word, missing))
    really_absent = sum(n for _, n in absent)

    total = sum(src.values())
    print(f"{sys.argv[2].split('/')[-2]}/{sys.argv[2].split('/')[-1]}")
    print(f"  source words                     : {total}")
    print(f"  matched as a token (bench recall): {token_matched} ({token_matched / total:.1%})")
    print(
        f"  held as separate parts           : "
        f"{total - token_matched - really_absent}"
    )
    print(f"  REALLY absent                    : {really_absent} ({really_absent / total:.1%}) {absent[:10]}")
    return 1 if really_absent else 0


if __name__ == "__main__":
    sys.exit(main())
