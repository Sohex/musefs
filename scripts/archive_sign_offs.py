#!/usr/bin/env python3
"""Move old entries of docs/sign-offs.toml, whole and unchanged, to a new file in docs/sign-offs/.

    archive_sign_offs.py MAIN [--if-over N]

It moves all but the newest 10, and of those only what is signed on MAIN, the main branch. With
`--if-over` it does nothing unless there are more than N entries. It changes the working tree and
commits nothing. It prints the path of the new file, or nothing if it moved none.
check_sign_offs.py is what shows that nothing was lost or changed.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path

import check_sign_offs as c

KEPT = 10
HEADER = f"""\
# Old sign-offs, moved here unchanged from {c.PAGE}, which says what they are.
# Nothing is added to this file or changed in it.

"""


def split(text: str) -> tuple[str, list[tuple[dict, str]]]:
    """What stands above the first entry, and each entry with its text."""
    header, *blocks = re.split(r"^(?=\[\[change\]\]\s*$)", text, flags=re.MULTILINE)
    # A text of several lines can have a line like that itself.
    try:
        parts = [(tomllib.loads(block)["change"], block) for block in blocks]
        whole = tomllib.loads(text).get("change", [])
    except tomllib.TOMLDecodeError:
        parts, whole = [], None
    if whole != [entry for listed, _ in parts for entry in listed]:
        raise SystemExit(f"{c.PAGE}: cannot tell where each entry begins")
    return header, [(listed[0], block) for listed, block in parts]


def next_file() -> Path:
    numbers = [int(path.stem) for path in Path(c.ARCHIVE).glob("[0-9]*.toml")]
    return Path(c.ARCHIVE, f"{max(numbers, default=0) + 1:04}.toml")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.partition("\n")[0])
    parser.add_argument("main", help="the main branch, or a commit of it")
    parser.add_argument("--if-over", type=int, default=0, metavar="N")
    arguments = parser.parse_args(argv[1:])

    page = Path(c.PAGE)
    header, parts = split(page.read_text(encoding="utf-8"))
    if len(parts) <= arguments.if_over:
        return 0
    there = c.entries(c.text_at(arguments.main, c.PAGE))
    moved, stay = [], []
    for n, (entry, block) in enumerate(parts):
        old = n < len(parts) - KEPT and c.is_signed(entry) and there.get(entry["id"]) == entry
        (moved if old else stay).append(block)
    if not moved:
        return 0

    file = next_file()
    file.parent.mkdir(exist_ok=True)
    with file.open("x", encoding="utf-8") as archive:
        archive.write(HEADER + "".join(moved).rstrip("\n") + "\n")
    page.write_text(header + "".join(stay), encoding="utf-8")
    print(file)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
