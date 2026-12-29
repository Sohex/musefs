#!/usr/bin/env python3
"""Check a pull request against docs/sign-offs.toml, where the maintainer signs off material
changes before work on them begins. What it fails for is in the entry `sign-off-check` there.

    check_sign_offs.py BASE [HEAD]

BASE is the branch that the pull request goes to. It needs the whole history. It goes by files and
lines, so it finds what was forgotten, and not what someone wants to hide.
"""

from __future__ import annotations

import datetime
import re
import subprocess
import sys
import tomllib
from collections import Counter

PAGE = "docs/sign-offs.toml"
CLI = "musefs-cli/src/lib.rs"
WATCHED = re.compile(
    r"CLAUDE\.md|docs/src/contributing/guarantees\.md|\.github/workflows/.*|\.githooks/.*"
)
TEXTS = ("id", "change", "reason", "cost", "alternatives", "signed_off")
FIELDS = {*TEXTS, "proposed", "direction", "where"}
DIRECTIONS = ("removes", "loosens", "adds", "tightens")

# Where a change of versions alone needs no entry, and what a version is. The glibc of a build
# target, `gnu.2.17`, is not one: it is the oldest that a release runs on. It has a dot before it.
_VERSIONED = re.compile(r"\.github/workflows/.*|\.githooks/.*")
_VERSION = re.compile(
    r"(?<![\w.])(?:v?\d+(?:\.\d+)+|v\d+\b)"
    r"|\b(?:[0-9a-f]{64}|[0-9a-f]{40})\b"
)

_CLAUDE = re.compile(r"^co-authored-by:.*claude", re.IGNORECASE | re.MULTILINE)
_CLI_TYPE = re.compile(r"#\[derive\([^)]*\b(?:Parser|Subcommand|Args|ValueEnum)\b")
# What keeps a test from running, or a lint from speaking up.
_SPARED = re.compile(
    r"#\[ignore\b|\bignore\s*=|#!?\[(?:allow|expect)\(|#!?\[cfg_attr\(.*\b(?:allow|expect|ignore)\b"
    r"|\bpytest\.(?:mark\.)?(?:skip|skipif|xfail|importorskip)\b"
    r"|#\s*noqa\b|#\s*type:\s*ignore\b|shellcheck\s+disable|yamllint\s+disable"
    r"|^\s*[\w:-]+\s*=\s*(?:\"allow\"|\{[^}]*\"allow\")",
    re.MULTILINE,
)
_CODE = (".rs", ".py", ".sh", ".toml", ".yml", ".yaml")
_ASSERTS = re.compile(
    r"\bassert\w*!|\bprop_assert\w*!|^\s*assert\b|\bpytest\.raises\b|should_panic"
)


def git(*args: str, ok: tuple[int, ...] = (0,)) -> str:
    done = subprocess.run(
        ["git", *args], capture_output=True, encoding="utf-8", errors="surrogateescape"
    )
    if done.returncode not in ok:
        raise SystemExit(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done.stdout


def text_at(commit: str, path: str) -> str:
    """The file in that commit, or nothing if it is not there."""
    if not git("ls-tree", commit, "--", path):
        return ""
    return git("show", f"{commit}:{path}")


def is_before(first: str, then: str) -> bool:
    if first == then:
        return False
    done = subprocess.run(["git", "merge-base", "--is-ancestor", first, then], capture_output=True)
    if done.returncode > 1:
        raise SystemExit(f"git merge-base: {done.stderr.decode().strip()}")
    return done.returncode == 0


def touched(commit: str) -> list[str]:
    """The files that a commit changes. For a merge, those that are as in none of its parents."""
    out = git("diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "-z", "-c", commit)
    return [path for path in out.split("\0") if path]


def entries(text: str) -> dict[str, dict]:
    """The entries by id. Those of an old version may be of any form."""
    try:
        listed = tomllib.loads(text).get("change", [])
    except tomllib.TOMLDecodeError:
        return {}
    return {e["id"]: e for e in listed if isinstance(e, dict) and isinstance(e.get("id"), str)}


def is_signed(entry: dict) -> bool:
    signed = entry.get("signed_off")
    return isinstance(signed, str) and bool(signed.strip())


def problems_of_form(text: str) -> list[str]:
    try:
        page = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        return [f"{PAGE}: {e}"]
    found = [f"{PAGE}: `{key}` is not known" for key in sorted(page.keys() - {"change"})]
    seen = set()
    for n, entry in enumerate(page.get("change", []), 1):
        name = f"entry `{entry.get('id') or n}`"
        found += [f"{name} has no `{f}`" for f in sorted(FIELDS - entry.keys())]
        found += [f"{name}: `{f}` is not known" for f in sorted(entry.keys() - FIELDS)]
        for f in TEXTS:
            if f in entry and not (isinstance(entry[f], str) and entry[f].strip()):
                found.append(
                    f"{name} is not signed off" if f == "signed_off" else f"{name}: `{f}` is empty"
                )
        if "proposed" in entry and type(entry["proposed"]) is not datetime.date:
            found.append(f"{name}: `proposed` is not a date")
        if "direction" in entry and entry["direction"] not in DIRECTIONS:
            found.append(f"{name}: `direction` is none of {', '.join(DIRECTIONS)}")
        where = entry.get("where")
        if "where" in entry and not (
            isinstance(where, list) and where and all(isinstance(w, str) and w for w in where)
        ):
            found.append(f"{name}: `where` is not a list of files")
        if entry.get("id") in seen:
            found.append(f"{name} is there twice")
        seen.add(entry.get("id"))
    return found


def signatures(head: str) -> dict[str, tuple[str, dict]]:
    """For each entry that was ever signed, the first commit in which it was, and how it read."""
    signed: dict[str, tuple[str, dict]] = {}
    history = git("rev-list", "--topo-order", "--reverse", "--full-history", head, "--", PAGE)
    for commit in history.split():
        for name, entry in entries(text_at(commit, PAGE)).items():
            if is_signed(entry):
                signed.setdefault(name, (commit, entry))
    return signed


def problems_of_signatures(now: dict[str, dict], signed: dict[str, tuple[str, dict]]) -> list[str]:
    found = []
    for name, (commit, entry) in signed.items():
        at = f"entry `{name}`, signed in {commit[:10]}"
        if touched(commit) != [PAGE]:
            found.append(f"{at}: that commit is not only for the signature")
        if _CLAUDE.search(git("log", "-1", "--format=%B", commit)):
            found.append(f"{at}: that commit is by Claude")
        if name not in now:
            found.append(f"{at}: it is gone")
        elif now[name] != entry:
            found.append(f"{at}: it is not as it was signed")
    return found


def command_line(source: str) -> list[str]:
    """What says what the flags are: the types that clap reads, without their comments."""
    kept, depth, inside = [], 0, False
    for line in source.splitlines():
        code = line.strip()
        if not inside and _CLI_TYPE.search(code):
            inside, depth, opened = True, 0, False
        if not inside or not code or (code.startswith("//") and not code.startswith("///")):
            continue
        kept.append(code)
        if not code.startswith(("//", "#")):
            depth += code.count("{") - code.count("}")
            opened = opened or "{" in code
            inside = not (opened and depth == 0) and not (not opened and code.endswith(";"))
    return kept


def spared(path: str, text: str) -> Counter:
    if not path.endswith(_CODE) and not path.startswith(".githooks/"):
        return Counter()
    lines = (line.strip() for line in text.splitlines() if _SPARED.search(line))
    return Counter(lines)


def only_versions(before: str, after: str) -> bool:
    return _VERSION.sub("VERSION", before) == _VERSION.sub("VERSION", after)


def problems_of_changes(base: str, head: str, new: dict[str, dict]) -> list[str]:
    named = {path for entry in new.values() for path in entry.get("where", [])}
    found = []
    for path in filter(
        None, git("diff", "--no-renames", "--name-only", "-z", base, head).split("\0")
    ):
        if path in named:
            continue
        before, after = text_at(base, path), text_at(head, path)
        if WATCHED.fullmatch(path):
            if not (_VERSIONED.fullmatch(path) and only_versions(before, after)):
                found.append(f"{path} changed, and no new entry names it")
            continue
        if path == CLI and command_line(before) != command_line(after):
            found.append(f"{path}: a flag, default or help text changed, and no new entry names it")
        for line in spared(path, after) - spared(path, before):
            found.append(f"{path}: `{line}` is new, and no new entry names the file")
    return found


def problems_of_order(
    base: str, head: str, new: dict[str, dict], signed: dict[str, tuple[str, dict]]
) -> list[str]:
    commits = git("rev-list", "--reverse", f"{base}..{head}").split()
    files = {commit: set(touched(commit)) for commit in commits}
    found = []
    for name in new.keys() & signed.keys():
        signature = signed[name][0]
        for commit in commits:
            for path in sorted(files[commit] & set(new[name]["where"])):
                if not is_before(signature, commit):
                    found.append(
                        f"{path} changed in {commit[:10]}, before entry `{name}` was signed "
                        f"in {signature[:10]}"
                    )
    return found


def changed_assertions(base: str, head: str) -> list[str]:
    """The lines with an assertion that were in a file and are not any more."""
    lines, path = [], ""
    for line in git(
        "diff", "--no-renames", "--unified=0", base, head, "--", "*.rs", "*.py"
    ).splitlines():
        if line.startswith("--- "):
            path = line[4:].removeprefix("a/")
        elif line.startswith("-") and _ASSERTS.search(line[1:]):
            lines.append(f"{path}: {line[1:].strip()}")
    return lines


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    head = git(
        "rev-parse", "--verify", (argv[2] if len(argv) == 3 else "HEAD") + "^{commit}"
    ).strip()
    if git("rev-parse", "--is-shallow-repository").strip() != "false":
        raise SystemExit("the history is not all here: fetch it with `git fetch --unshallow`")
    base = git("merge-base", argv[1], head).strip()

    if not text_at(base, PAGE):
        print(f"Not checked: {argv[1]} has no {PAGE} yet, so the rule does not hold there.")
        return 0

    page = text_at(head, PAGE)
    found = problems_of_form(page) if page else [f"{PAGE} is not there"]
    now, signed = entries(page), signatures(head)
    found += problems_of_signatures(now, signed)
    if not found:
        before = entries(text_at(base, PAGE))
        new = {name: entry for name, entry in now.items() if name not in before}
        found += problems_of_changes(base, head, new)
        found += problems_of_order(base, head, new, signed)

    asserts = changed_assertions(base, head)
    if asserts:
        print("Assertions that were changed or removed. Is each what was meant?")
        print("\n".join(f"  {line}" for line in asserts))
    for problem in found:
        print(f"error: {problem}", file=sys.stderr)
    if found:
        print("What to do is in CLAUDE.md, under Material Changes.", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
