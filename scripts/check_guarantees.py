#!/usr/bin/env python3
"""Check that every guarantee in docs/src/contributing/guarantees.md names tests, that
each of those tests exists, and that some CI job runs it.

A guarantee is a `###` heading. Below it, under `**Tests**`, each bullet starts with one
test in backticks: `path/to/file.rs::name` or `path/to/test_file.py::name`. A Rust test
in a module is named by its function alone.

A job runs a test if one of its `cargo test` or `pytest` commands covers it: the crate or
folder, the feature its file needs, and `--ignored` for a test that is `#[ignore]`d. Only
jobs that can turn a pull request red count, so neither a scheduled workflow does, nor a
job or step with `continue-on-error` or `if: false`. A command has to be what the line
runs, and its failure has to count: `echo cargo test` runs nothing, and `! cargo test` and
`cargo test || true` cannot fail for a test that does. Where that takes more of the shell's
rules to tell, the command does not count: give it a line of its own. What a job filters by
name or skips at run time is not looked at.
"""

from __future__ import annotations

import re
import shlex
import sys
from dataclasses import dataclass, field
from pathlib import Path

PAGE = "docs/src/contributing/guarantees.md"

_HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*$")
_BULLET = re.compile(r"^- `([^`]+)`")
_FEATURE = re.compile(r'^#!\[cfg\(.*?feature\s*=\s*"([^"]+)"', re.MULTILINE)


@dataclass
class Guarantee:
    title: str
    line: int
    tests: list[tuple[int, str]] = field(default_factory=list)


def parse_page(text: str) -> tuple[list[Guarantee], list[str]]:
    """The guarantees on the page, and what is wrong with how they are written."""
    guarantees: list[Guarantee] = []
    problems = []
    current = None
    in_tests = False
    for number, line in enumerate(text.splitlines(), 1):
        heading = _HEADING.match(line)
        if heading:
            in_tests = False
            current = None
            if len(heading[1]) == 3:
                current = Guarantee(heading[2], number)
                guarantees.append(current)
        elif line.startswith("**"):
            in_tests = line.startswith("**Tests**")
        elif in_tests and current and line.startswith("- "):
            bullet = _BULLET.match(line)
            if bullet and "::" in bullet[1]:
                current.tests.append((number, bullet[1]))
            else:
                problems.append(f"{PAGE}:{number}: starts with no `file::test`: {line}")
    if not guarantees:
        problems.append(f"{PAGE}: no guarantee found")
    problems += [f"{PAGE}:{g.line}: no test for: {g.title}" for g in guarantees if not g.tests]
    return guarantees, problems


@dataclass(frozen=True)
class RustTest:
    crate: str
    target: str | None  # the integration test's name; None for a unit test
    ignored: bool
    feature: str | None


@dataclass(frozen=True)
class CargoRun:
    crate: str | None  # None is the whole workspace
    target: str | None
    lib: bool
    ignored: bool
    normal: bool
    features: frozenset[str]
    all_features: bool = False
    excluded: frozenset[str] = frozenset()

    def covers(self, test: RustTest) -> bool:
        return (
            self.crate in (None, test.crate)
            and test.crate not in self.excluded
            and (self.target is None or self.target == test.target)
            and (not self.lib or test.target is None)
            and (self.ignored if test.ignored else self.normal)
            and (test.feature is None or self.all_features or test.feature in self.features)
        )


def find_rust_test(root: Path, file: str, name: str) -> RustTest | str:
    """The test, or why there is none."""
    source = (root / file).read_text()
    lines = [line.strip() for line in source.splitlines()]
    at = next((i for i, x in enumerate(lines) if x.startswith(f"fn {name}(")), None)
    if at is None:
        return "no such test"
    # Its attributes, which can span lines, are what stands above it up to the item before.
    # Comments among them can end in anything.
    attributes: list[str] = []
    for line in reversed(lines[:at]):
        if not line or line.startswith("//"):
            continue
        if line[-1] in "{};":
            break
        attributes.append(line)
    if "#[test]" not in attributes:
        return "is not marked #[test]"
    parts = Path(file).parts
    feature = _FEATURE.search(source)
    return RustTest(
        crate=parts[0],
        target=Path(file).stem if parts[1] == "tests" else None,
        ignored=any(a.startswith("#[ignore") for a in attributes),
        feature=feature[1] if feature else None,
    )


def gating_text(workflow: str) -> str:
    """The jobs of a workflow that can fail a pull request; nothing if it runs on none."""
    head, _, jobs = workflow.partition("\njobs:")
    if not re.search(
        r"^\s*(pull_request|workflow_call)\b|^on:.*\bpull_request\b", head, re.MULTILINE
    ):
        return ""
    counting = []
    for job in re.split(r"^(?=  [\w-]+:)", jobs, flags=re.MULTILINE):
        if not _counts_for_nothing(job, indent=4):
            steps = re.split(r"^(?=      - )", job, flags=re.MULTILINE)
            counting += [step for step in steps if not _counts_for_nothing(step, indent=8)]
    return "".join(counting)


def _counts_for_nothing(block: str, indent: int) -> bool:
    """Whether a job or a step is turned off, or can fail without consequence."""
    # The first key of a step stands behind its dash.
    block = re.sub(r"^      - ", "        ", block)
    # Only the bare literal. What a longer expression comes to is not worked out here.
    return any(
        re.search(
            rf"^ {{{indent}}}{key}:[ ]*({value}|\$\{{\{{\s*{value}\s*\}}\}})[ ]*(#.*)?$",
            block,
            re.MULTILINE,
        )
        for key, value in (("continue-on-error", "true"), ("if", "false"))
    )


def split_commands(line: str) -> list[list[str]]:
    """The commands on a shell line whose failure surely ends the script, as words.

    Of a list with `&&` that is the last one: `bash -e` passes over the others, and goes on
    with the next line. A line with a `||`, a pipe, a single `&` or a subshell has none,
    since each can hide what fails before it, or in it.
    """
    lexer = shlex.shlex(line, posix=True, punctuation_chars=True)
    lexer.whitespace_split = True
    commands: list[list[str]] = [[]]
    for word in lexer:
        if word == "&&":
            commands[-1] = []
        elif word == ";":
            commands.append([])
        elif set(word) <= set("&|;()"):
            return []
        else:
            commands[-1].append(word)
    return [command for command in commands if command]


def workflow_commands(root: Path) -> list[list[str]]:
    """Every test command in the jobs that gate a pull request and the scripts they call."""
    workflows = sorted((root / ".github/workflows").glob("*.yml"))
    sources = [gating_text(path.read_text()) for path in workflows]
    called = "".join(sources)
    scripts = [p.read_text() for p in sorted((root / "scripts").glob("*.sh")) if p.name in called]
    # A step's own lines run under `bash -e`. A script has to ask for that.
    sources += [text for text in scripts if re.search(r"^set -[a-z]*e", text, re.MULTILINE)]
    commands = []
    for source in sources:
        for line in re.sub(r"\\\n\s*", " ", source).splitlines():
            line = re.sub(r"^\s*(- )?(run: )?", "", line)
            # Any other key, such as a step's name, can mention a command and runs none.
            if re.match(r"#|[\w-]+:(\s|$)", line) or not re.search(
                r"\b(cargo test|pytest)\b", line
            ):
                continue
            try:
                commands += split_commands(line)
            except ValueError:
                continue
    return commands


def without_prefix(words: list[str]) -> list[str]:
    """A command without what can stand before it: `sudo env X=1 cargo` is `cargo`."""
    for at, word in enumerate(words):
        if not re.match(r"\w+=", word) and word not in ("sudo", "env", "time"):
            return words[at:]
    return []


def cargo_run(words: list[str]) -> CargoRun | None:
    """The tests a `cargo test` command runs."""
    words = without_prefix(words)
    if words[:2] != ["cargo", "test"]:
        return None
    rest = words[2:]
    if "--no-run" in rest or "--doc" in rest:
        return None
    split = rest.index("--") if "--" in rest else len(rest)
    cargo, harness = rest[:split], rest[split + 1 :]

    # `--flag=value` is `--flag value`.
    cargo = [
        part for word in cargo for part in (word.split("=", 1) if word[:2] == "--" else [word])
    ]

    def values(*flags: str) -> list[str]:
        return [cargo[i + 1] for i in range(len(cargo) - 1) if cargo[i] in flags]

    def value(*flags: str) -> str | None:
        return next(iter(values(*flags)), None)

    crate = value("-p", "--package")
    if crate is None and "--workspace" not in cargo:
        return None
    return CargoRun(
        crate=crate,
        target=value("--test"),
        lib="--lib" in cargo,
        ignored="--ignored" in harness or "--include-ignored" in harness,
        normal="--ignored" not in harness,
        features=frozenset(re.split(r"[,\s]+", ",".join(values("--features", "-F")))),
        all_features="--all-features" in cargo,
        excluded=frozenset(values("--exclude")),
    )


def pytest_covers(words: list[str], file: str) -> bool:
    words = without_prefix(words)
    if words[1:3] == ["-m", "pytest"] and re.match(r"python[\d.]*$", Path(words[0]).name):
        words = words[2:]
    if words[:1] != ["pytest"] or "--collect-only" in words:
        return False
    paths = [w for w in words[1:] if "/" in w]
    return any(Path(file).is_relative_to(p) for p in paths)


def check_test(root: Path, reference: str, commands: list[list[str]]) -> str | None:
    """What is wrong with one named test."""
    file, name = reference.split("::", 1)
    if not (root / file).is_file():
        return "no such file"
    if file.endswith(".py"):
        source = (root / file).read_text()
        if not re.search(rf"^\s*def {re.escape(name)}\(", source, re.MULTILINE):
            return "no such test"
        if not any(pytest_covers(words, file) for words in commands):
            return "no CI job runs it"
        return None
    if not file.endswith(".rs"):
        return "neither a Rust nor a Python file"
    test = find_rust_test(root, file, name)
    if isinstance(test, str):
        return test
    runs = filter(None, map(cargo_run, commands))
    if not any(run.covers(test) for run in runs):
        return "no CI job runs it" + (" with --ignored" if test.ignored else "")
    return None


def check(root: Path) -> list[str]:
    guarantees, problems = parse_page((root / PAGE).read_text())
    commands = workflow_commands(root)
    for guarantee in guarantees:
        for line, reference in guarantee.tests:
            wrong = check_test(root, reference, commands)
            if wrong:
                problems.append(f"{PAGE}:{line}: {reference}: {wrong}")
    return problems


def main() -> int:
    problems = check(Path(__file__).resolve().parent.parent)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
