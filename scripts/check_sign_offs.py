#!/usr/bin/env python3
"""Check a pull request against docs/sign-offs.toml, where the maintainer signs off material
changes before work on them begins. What it fails for is in the entry `sign-off-check` there.

    check_sign_offs.py BASE [HEAD]

BASE is the branch that the pull request goes to. It needs the whole history. It goes by files and
lines, so it finds what was forgotten, and not what someone wants to hide.
"""

from __future__ import annotations

import ast
import datetime
import re
import subprocess
import sys
import tomllib
from collections import Counter
from dataclasses import dataclass, field

PAGE = "docs/sign-offs.toml"
# Old entries, moved there whole by archive_sign_offs.py.
ARCHIVE = "docs/sign-offs/"
_ARCHIVED = re.compile(re.escape(ARCHIVE) + r"\d{4}\.toml")
CLI = "musefs-cli/src/lib.rs"
WATCHED = re.compile(
    r"CLAUDE\.md|docs/src/contributing/guarantees\.md|\.github/workflows/.*|\.githooks/.*"
)
TEXTS = ("id", "change", "reason", "cost", "alternatives", "signed_off")
FIELDS = {*TEXTS, "proposed", "direction", "where"}
# Optional: that the change was found during the work, and at which commit.
FOUND = "found_during_work"
FOUND_FIELDS = ("discovered", "not_apparent", "commit")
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
# What keeps a test from running, or a lint from speaking up: in any file, and in those of one
# language. `_SKIPS` is what keeps a test from running; the check looks for the test it is on.
_SPARED = re.compile(
    r"(?<!#\[)\bignore\s*=|shellcheck\s+disable|yamllint\s+disable"
    r"|^\s*[\w:-]+\s*=\s*(?:\"allow\"|\{[^}]*\"allow\")"
)
_SPARED_IN = {
    ".rs": re.compile(r"#!?\[(?:allow|expect)\(|#!?\[cfg_attr\(.*\b(?:allow|expect)\b"),
    ".py": re.compile(r"#\s*noqa\b|#\s*type:\s*ignore\b"),
}
_SKIPS = {
    ".rs": re.compile(r"#\[ignore\b|#!?\[cfg_attr\(.*\bignore\b"),
    ".py": re.compile(r"\bpytest\.(?:mark\.)?(?:skip|skipif|xfail|importorskip)\b"),
}
_RUST_FN = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)\s*(?:<[^>]*>)?\("
)
_RUST_SKIP = re.compile(r"#\[ignore\b|#\[cfg_attr\(.*\bignore\b", re.DOTALL)
_RUST_REASON = re.compile(r'#\[ignore\s*=\s*"(?:[^"\\]|\\.)*"\]')
_WHOLE_FILE = "the whole file"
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


def archive_at(commit: str) -> dict[str, str]:
    """The files of the archive in that commit, by path."""
    paths = git("ls-tree", "-r", "--name-only", "-z", commit, "--", ARCHIVE).split("\0")
    return {path: git("show", f"{commit}:{path}") for path in paths if path}


def is_signed(entry: dict) -> bool:
    signed = entry.get("signed_off")
    return isinstance(signed, str) and bool(signed.strip())


def problems_of_form(text: str, path: str = PAGE, seen: set | None = None) -> list[str]:
    """`seen` is the ids in the files before this one; those in this one are added."""
    seen = set() if seen is None else seen
    try:
        page = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        return [f"{path}: {e}"]
    found = [f"{path}: `{key}` is not known" for key in sorted(page.keys() - {"change"})]
    for n, entry in enumerate(page.get("change", []), 1):
        name = f"entry `{entry.get('id') or n}`"
        found += [f"{name} has no `{f}`" for f in sorted(FIELDS - entry.keys())]
        found += [f"{name}: `{f}` is not known" for f in sorted(entry.keys() - FIELDS - {FOUND})]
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
        if FOUND in entry:
            found += [f"{name}: {problem}" for problem in problems_of_found(entry[FOUND])]
        if entry.get("id") in seen:
            found.append(f"{name} is there twice")
        seen.add(entry.get("id"))
    return found


def problems_of_found(told: object) -> list[str]:
    if not isinstance(told, dict):
        return [f"`{FOUND}` is not a table"]
    found = [f"`{FOUND}.{f}` is not known" for f in sorted(told.keys() - set(FOUND_FIELDS))]
    for f in FOUND_FIELDS:
        if not (isinstance(told.get(f), str) and told[f].strip()):
            found.append(f"`{FOUND}` has no `{f}`")
        elif f == "commit" and not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", told[f]):
            found.append(f"`{FOUND}.commit` is not the full id of a commit")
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


def problems_of_archive(archive: dict[str, str], signed: dict[str, tuple[str, dict]]) -> list[str]:
    found = []
    for path, text in archive.items():
        if not _ARCHIVED.fullmatch(path):
            found.append(f"{path} is not named as a file of the archive is, such as 0001.toml")
        for name in entries(text).keys() - signed.keys():
            found.append(f"entry `{name}` is in {path}, and was never signed in {PAGE}")
    return found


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


@dataclass
class Tests:
    """What was read of the tests in a file."""

    # What skips each test, by its name. In Python a class and the whole file count here too.
    skips: dict[str, tuple[str, ...]] = field(default_factory=dict)
    # The tests by their bare name. One that a macro names counts under the empty name.
    names: Counter[str] = field(default_factory=Counter)
    # The numbers of the lines, from 0, with a marker that is in `skips`.
    read: set[int] = field(default_factory=set)


def rust_tests(text: str) -> Tests:
    """By lines, as rustfmt leaves them: a test is a function with `#[test]` above it."""
    lines = [line.strip() for line in text.splitlines()]
    found, read, twice = Tests(), {}, set()
    for at, line in enumerate(lines):
        function = _RUST_FN.match(line)
        if not function:
            continue
        # Its attributes, which can span lines, are what stands above it up to the item before.
        attributes: list[list[int]] = [[]]
        for n in range(at - 1, -1, -1):
            if not lines[n] or lines[n].startswith("//"):
                continue
            if lines[n][-1] in "{};":
                break
            attributes[-1].insert(0, n)
            if lines[n].startswith("#["):
                attributes.append([])
        texts = [(" ".join(lines[n] for n in part), part) for part in attributes if part]
        if not any(attribute == "#[test]" for attribute, _ in texts):
            continue
        name = function[1]
        found.names[name] += 1
        if name in read:
            twice.add(name)
        marks = [(attribute, part) for attribute, part in texts if _RUST_SKIP.match(attribute)]
        found.skips[name] = tuple(sorted(attribute for attribute, _ in marks))
        read[name] = {n for _, part in marks for n in part}
    found.names[""] = lines.count("#[test]") - found.names.total()
    return without(found, read, twice)


def without(found: Tests, read: dict[str, set[int]], twice: set[str]) -> Tests:
    """Two of one name cannot be told apart, so they are left to the count of lines."""
    for name in twice:
        del found.skips[name], read[name]
    found.read = set().union(*read.values())
    return found


def python_marks(node: ast.AST) -> dict[str, set[int]]:
    """What of pytest skips something in there, with the conditions around it, and on which lines.

    The conditions are those of each `if`, `while` and `except` that it stands in. What else
    decides whether it is reached, such as an earlier `return`, is not looked at.
    """
    marks: dict[str, set[int]] = {}

    def visit(part: ast.AST, when: tuple[str, ...]) -> None:
        chain = part.func if isinstance(part, ast.Call) else part
        if isinstance(chain, ast.Attribute) and _SKIPS[".py"].fullmatch(ast.unparse(chain)):
            lines = range(chain.lineno - 1, chain.end_lineno)
            marks.setdefault(" ".join((ast.unparse(part), *when)), set()).update(lines)
            return
        for name, value in ast.iter_fields(part):
            inside = when
            if isinstance(part, (ast.If, ast.IfExp, ast.While)) and name in ("body", "orelse"):
                word = "if" if name == "body" else "if not"
                inside = (*when, f"{word} ({ast.unparse(part.test)})")
            elif isinstance(part, ast.ExceptHandler) and name == "body":
                caught = ast.unparse(part.type) if part.type else "anything"
                inside = (*when, f"on ({caught})")
            for child in value if isinstance(value, list) else [value]:
                if isinstance(child, ast.AST):
                    visit(child, inside)

    visit(node, ())
    return marks


def python_tests(text: str) -> Tests:
    try:
        module = ast.parse(text)
    except (SyntaxError, ValueError):
        return Tests()
    found, read, twice = Tests(), {}, set()

    def add(name: str, *nodes: ast.AST) -> None:
        texts = list(found.skips.get(name, ()))
        for node in nodes:
            for mark, lines in python_marks(node).items():
                texts.append(mark)
                read.setdefault(name, set()).update(lines)
        read.setdefault(name, set())
        found.skips[name] = tuple(sorted(texts))

    def is_pytestmark(node: ast.AST) -> bool:
        return isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == "pytestmark" for target in node.targets
        )

    def walk(body: list[ast.stmt], inside: str) -> None:
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                if node.name.startswith("test"):
                    found.names[node.name] += 1
                    name = f"{inside}{node.name}"
                    if name in read:
                        twice.add(name)
                    add(name, node)
            elif isinstance(node, ast.ClassDef):
                name = f"{inside}{node.name}"
                add(name, *node.decorator_list, *filter(is_pytestmark, node.body))
                walk(node.body, f"{name}::")
            elif not inside and (
                is_pytestmark(node)
                or (isinstance(node, (ast.Expr, ast.Assign)) and isinstance(node.value, ast.Call))
            ):
                call = node.value.func if isinstance(node.value, ast.Call) else None
                if is_pytestmark(node) or _SKIPS[".py"].fullmatch(ast.unparse(call)):
                    add(_WHOLE_FILE, node.value)

    walk(module.body, "")
    return without(found, read, twice)


def tests_in(path: str, text: str) -> Tests:
    if path.endswith(".rs"):
        return rust_tests(text)
    return python_tests(text) if path.endswith(".py") else Tests()


def spared(path: str, text: str, tests: Tests) -> Counter[str]:
    """The lines with a marker, but for those that are known to skip a certain test."""
    # Entries only tell of markers, there as here, and are compared with what was signed.
    if path == PAGE or _ARCHIVED.fullmatch(path):
        return Counter()
    if not (path.endswith(_CODE) or path.startswith(".githooks/")):
        return Counter()
    kind = path[path.rfind(".") :]
    lints, skips = _SPARED_IN.get(kind), _SKIPS.get(kind)
    found: Counter[str] = Counter()
    for n, line in enumerate(text.splitlines()):
        if n in tests.read:
            if not lints.search(line):
                continue
        elif not (
            _SPARED.search(line) or (lints and lints.search(line)) or (skips and skips.search(line))
        ):
            continue
        found[line.strip()] += 1
    return found


@dataclass
class Skipped:
    """What skips a test and did not before."""

    path: str
    name: str
    marks: tuple[str, ...]
    before: tuple[str, ...]
    why_not_new: str = ""  # Why it fails, or nothing if it is only listed.

    def __str__(self) -> str:
        was = f", before: {'; '.join(self.before)}" if self.before else ""
        return f"{self.path}: {self.name}: {'; '.join(self.marks)}{was}"


def around(tests: Tests, name: str) -> tuple[str, ...]:
    """What skips the classes and the file that a Python test is in."""
    classes = name.split("::")[:-1]
    outer = ["::".join(classes[: n + 1]) for n in range(len(classes))]
    return tuple(mark for o in (_WHOLE_FILE, *outer) for mark in tests.skips.get(o, ()))


def moved_to_be_skipped(read: dict[str, tuple[Tests, Tests]]) -> list[Skipped]:
    """The tests that were moved to a class or a file that something skips."""
    left = {}
    for path, (before, after) in read.items():
        for name in before.skips.keys() - after.skips.keys():
            left.setdefault(name.rpartition("::")[2], []).append((path, around(before, name)))
    found = []
    for path, (before, after) in read.items():
        for name in sorted(after.skips.keys() - before.skips.keys()):
            marks = around(after, name)
            for origin, was in left.get(name.rpartition("::")[2], []):
                if path.endswith(".py") and set(marks) - set(was) and name != _WHOLE_FILE:
                    why = f"it was in {origin} before"
                    found.append(Skipped(path, name, marks, was, why))
    return found


def newly_skipped(
    base: str, changed: dict[str, tuple[str, str]], read: dict[str, tuple[Tests, Tests]]
) -> list[Skipped]:
    """Each test that something skips which did not before. It fails unless the test is certainly
    new, or only the reason for an `#[ignore]` is."""
    gone = {kind: Counter() for kind in _SKIPS}
    moved = set()
    for path, (before, after) in read.items():
        kind = path[path.rfind(".") :]
        gone[kind].update(before.names)
        if before.names - after.names:
            moved.add(kind)
    for path, (_, after) in read.items():
        gone[path[path.rfind(".") :]].subtract(after.names)

    found = moved_to_be_skipped(read)
    for path, (before, after) in read.items():
        kind = path[path.rfind(".") :]
        removed = sorted(name or "one that a macro names" for name in +gone[kind])
        for name, marks in after.skips.items():
            was = before.skips.get(name, ())
            if not marks or marks == was:
                continue
            skipped = Skipped(path, name, marks, was)
            found.append(skipped)
            bare = name.rpartition("::")[2]
            if name in before.skips:
                if not (
                    len(marks) == len(was) == 1
                    and _RUST_REASON.fullmatch(marks[0])
                    and _RUST_REASON.fullmatch(was[0])
                ):
                    skipped.why_not_new = "it was there before"
            elif removed:
                skipped.why_not_new = f"it could be a removed test under a new name: {removed[0]}"
            elif name == _WHOLE_FILE:
                if changed[path][0]:
                    skipped.why_not_new = "the file was there before"
                elif kind in moved:
                    skipped.why_not_new = "it could have tests that were in another file"
            elif not after.names[bare]:
                skipped.why_not_new = "it is a class, and could have tests that were there before"
            elif there := git("grep", "-lwF", "-e", bare, base, "--", f"*{kind}", ok=(0, 1)):
                file = there.splitlines()[0].partition(":")[2]
                skipped.why_not_new = f"its name was in {file} before"
    return found


def only_versions(before: str, after: str) -> bool:
    return _VERSION.sub("VERSION", before) == _VERSION.sub("VERSION", after)


def problems_of_changes(
    base: str, head: str, new: dict[str, dict]
) -> tuple[list[str], list[Skipped]]:
    """What fails, and the skipped tests that do not."""
    named = {path for entry in new.values() for path in entry.get("where", [])}
    paths = git("diff", "--no-renames", "--name-only", "-z", base, head).split("\0")
    changed = {path: (text_at(base, path), text_at(head, path)) for path in paths if path}
    read = {
        path: (tests_in(path, before), tests_in(path, after))
        for path, (before, after) in changed.items()
        if path.endswith(tuple(_SKIPS))
    }
    found, listed = [], []
    for skipped in newly_skipped(base, changed, read):
        if skipped.why_not_new and skipped.path not in named:
            found.append(
                f"{skipped}: is newly skipped, and no new entry names the file "
                f"({skipped.why_not_new})"
            )
        else:
            listed.append(skipped)
    for path, (before, after) in changed.items():
        if path in named:
            continue
        if WATCHED.fullmatch(path):
            if not (_VERSIONED.fullmatch(path) and only_versions(before, after)):
                found.append(f"{path} changed, and no new entry names it")
            continue
        if path == CLI and command_line(before) != command_line(after):
            found.append(f"{path}: a flag, default or help text changed, and no new entry names it")
        was, now = read.get(path, (Tests(), Tests()))
        for line in spared(path, after, now) - spared(path, before, was):
            found.append(f"{path}: `{line}` is new, and no new entry names the file")
    return found, listed


def problems_of_order(
    base: str, head: str, new: dict[str, dict], signed: dict[str, tuple[str, dict]]
) -> tuple[list[str], list[str]]:
    """What fails, and what an entry says was found during the work."""
    commits = git("rev-list", "--reverse", f"{base}..{head}").split()
    files = {commit: set(touched(commit)) for commit in commits}
    found, told = [], []
    for name in sorted(new.keys() & signed.keys()):
        signature = signed[name][0]
        during = new[name].get(FOUND)
        discovery = during["commit"] if during else ""
        if during:
            told += [
                f"entry `{name}`, at {discovery[:10]}",
                f"  discovered: {' '.join(during['discovered'].split())}",
                f"  not apparent before: {' '.join(during['not_apparent'].split())}",
            ]
            if discovery not in files:
                found.append(f"entry `{name}`: {discovery[:10]} is no commit of this pull request")
                continue
            if not is_before(discovery, signature):
                found.append(f"entry `{name}`: {discovery[:10]} does not come before its signature")
                continue
        for commit in commits:
            for path in sorted(files[commit] & set(new[name]["where"])):
                if is_before(signature, commit):
                    continue
                if during and (commit == discovery or is_before(commit, discovery)):
                    told.append(f"  {path} changed in {commit[:10]}")
                    continue
                found.append(
                    f"{path} changed in {commit[:10]}, before entry `{name}` was signed "
                    f"in {signature[:10]}" + (f", and after {discovery[:10]}" if during else "")
                )
    return found, told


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
    seen: set = set()
    found = problems_of_form(page, seen=seen) if page else [f"{PAGE} is not there"]
    archive = archive_at(head)
    for path, text in archive.items():
        found += problems_of_form(text, path, seen)
    here, signed = entries(page), signatures(head)
    archived = {name: e for text in archive.values() for name, e in entries(text).items()}
    found += problems_of_archive(archive, signed)
    found += problems_of_signatures(archived | here, signed)
    if not found:
        before = set(entries(text_at(base, PAGE))).union(*map(entries, archive_at(base).values()))
        # One that is in the archive is not new.
        new = {name: entry for name, entry in here.items() if name not in before}
        of_changes, listed = problems_of_changes(base, head, new)
        found += of_changes
        if listed:
            print("Tests that are newly skipped, or have a new reason. Is each what was meant?")
            print("\n".join(f"  {skipped}" for skipped in listed))
        of_order, told = problems_of_order(base, head, new, signed)
        found += of_order
        if told:
            print("Found during the work, with what was changed before the signature:")
            print("\n".join(f"  {line}" for line in told))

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
