import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

import check_guarantees as g  # noqa: E402

PAGE = """# Guarantees

Text with a `file.rs::name` that is not in a list of tests.

### Bytes are right

**Limits**

- `not/a/test.rs` is only mentioned.

**Tests**

- `crate-a/tests/mounted.rs::it_holds`, on a mount, and
  more on the next line.
- `crate-a/src/lib.rs::unit`

## Later

- a promise with no test yet
"""

MOUNTED = """
#[test]
#[ignore = "needs a mount"]
fn it_holds() {}

fn helper() {}

#[test]
fn plain() {}
"""

UNIT = """
mod tests {
    #[test]
    #[expect(
        clippy::something,
        reason = "why"
    )]
    fn unit() {}
}
"""

CI = """
on:
  pull_request:

jobs:
  a:
    steps:
      - name: Install pytest
        run: pip install pytest contrib/x
      - run: cargo test --workspace
      - name: Mounted
        run: |
          cargo test -p crate-a \\
            -- --ignored
      - run: python -m pytest contrib/x/tests -v
"""


def job(run, top="on:\n  pull_request:\n", more=""):
    return f"{top}\njobs:\n  a:\n{more}    steps:\n      - run: {run}\n"


@pytest.fixture
def repo(tmp_path):
    def write(path, text):
        file = tmp_path / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)

    write(g.PAGE, PAGE)
    write("crate-a/tests/mounted.rs", MOUNTED)
    write("crate-a/src/lib.rs", UNIT)
    write("contrib/x/tests/test_x.py", "def test_it():\n    pass\n")
    write("contrib/y/tests/test_y.py", "def test_it():\n    pass\n")
    write(".github/workflows/ci.yml", CI)
    tmp_path.joinpath("scripts").mkdir()
    return tmp_path, write


def test_a_page_whose_tests_all_run_passes(repo):
    assert g.check(repo[0]) == []


def test_the_page_in_this_repository_passes():
    assert g.check(Path(__file__).resolve().parent.parent) == []


@pytest.mark.parametrize(
    ("reference", "wrong"),
    [
        ("crate-a/tests/mounted.rs::it_holds", None),
        ("crate-a/tests/mounted.rs::plain", None),
        ("crate-a/tests/mounted.rs::it_hold", "no such test"),
        ("crate-a/tests/mounted.rs::helper", "is not marked #[test]"),
        ("crate-a/tests/gone.rs::it_holds", "no such file"),
        ("contrib/x/tests/test_x.py::test_it", None),
        ("contrib/x/tests/test_x.py::test_other", "no such test"),
        ("contrib/y/tests/test_y.py::test_it", "no CI job runs it"),
        ("scripts::x", "no such file"),
    ],
)
def test_each_reference_is_looked_up(repo, reference, wrong):
    root, _ = repo
    assert g.check_test(root, reference, g.workflow_commands(root)) == wrong


def test_an_ignored_test_needs_a_job_that_runs_ignored_ones(repo):
    root, write = repo
    write(".github/workflows/ci.yml", job("cargo test --workspace"))
    (problem,) = g.check(root)
    assert problem.endswith("it_holds: no CI job runs it with --ignored")


def test_a_test_behind_a_feature_needs_a_job_that_turns_it_on(repo):
    root, write = repo
    write("crate-a/src/lib.rs", '#![cfg(feature = "metrics")]\n' + UNIT)
    (problem,) = g.check(root)
    assert problem.endswith("lib.rs::unit: no CI job runs it")
    write(
        ".github/workflows/more.yml",
        job("cargo test -p crate-a --features metrics"),
    )
    assert g.check(root) == []


@pytest.mark.parametrize(
    ("command", "covers"),
    [
        ("cargo test -p crate-a -- --ignored", True),
        ("cargo test -p crate-a -- --include-ignored", True),
        ("cargo test -p crate-a --test mounted -- --ignored", True),
        ("sudo env X=1 cargo test --workspace -- --ignored", True),
        ("cargo test -p crate-a", False),
        ("cargo test -p crate-b -- --ignored", False),
        ("cargo test -p crate-a --test other -- --ignored", False),
        ("cargo test -p crate-a --lib -- --ignored", False),
        ("cargo test -p crate-a --no-run -- --ignored", False),
        ("cargo test -- --ignored", False),
        ("cargo test --workspace --exclude crate-a -- --ignored", False),
        ("cargo test --workspace --exclude=crate-a -- --ignored", False),
        ("cargo test --workspace --exclude crate-b -- --ignored", True),
        ("cargo test -p crate-a --doc -- --ignored", False),
        ("X=1 cargo test -p crate-a -- --ignored", True),
        ("echo cargo test --workspace -- --ignored", False),
        ("! cargo test --workspace -- --ignored", False),
        ("if cargo test --workspace -- --ignored", False),
    ],
)
def test_which_commands_run_an_ignored_integration_test(command, covers):
    run = g.cargo_run(command.split())
    test = g.RustTest("crate-a", "mounted", ignored=True, feature=None)
    assert bool(run and run.covers(test)) == covers


@pytest.mark.parametrize(
    ("command", "covers"),
    [
        ("pytest contrib/x -v", True),
        ("X=1 python -m pytest contrib/x", True),
        ("/venv/bin/python3.12 -m pytest contrib/x/tests", True),
        ("python -m pytest contrib/y", False),
        ("pip install pytest contrib/x", False),
        ("python -m pip install pytest contrib/x", False),
        ("echo python -m pytest contrib/x", False),
        ("! pytest contrib/x", False),
        ("if python -m pytest contrib/x", False),
        ("grep -m pytest contrib/x", False),
        ("pytest --collect-only contrib/x", False),
        ("sudo", False),
    ],
)
def test_which_commands_run_a_python_test(command, covers):
    assert g.pytest_covers(command.split(), "contrib/x/tests/test_x.py") == covers


def test_a_commented_out_command_runs_nothing(repo):
    root, write = repo
    text = job("cargo test --workspace")
    write(".github/workflows/ci.yml", text.replace("- run", "# - run"))
    assert g.workflow_commands(root) == []


@pytest.mark.parametrize(
    ("top", "more", "counts"),
    [
        ("on:\n  pull_request:\n", "", True),
        ("on: [push, pull_request]\n", "", True),
        ("on:\n  workflow_call:\n", "", True),
        ("on:\n  schedule:\n    - cron: '0 3 * * 1'\n  workflow_dispatch:\n", "", False),
        ("on:\n  pull_request:\n", "    continue-on-error: true\n", False),
        ("on:\n  pull_request:\n", "    continue-on-error: false\n", True),
        ("on:\n  pull_request:\n", "    continue-on-error: ${{ true }}\n", False),
        ("on:\n  pull_request:\n", "    continue-on-error: ${{ true && false }}\n", True),
        ("on:\n  pull_request:\n", "    if: false\n", False),
        ("on:\n  pull_request:\n", "    if: false # for now\n", False),
        ("on:\n  pull_request:\n", "    if: ${{ false || true }}\n", True),
        ("on:\n  pull_request:\n", "    if: false || true\n", True),
        ("on:\n  pull_request:\n", "    if: ${{ false }}\n", False),
        ("on:\n  pull_request:\n", "    if: github.event_name != 'push'\n", True),
    ],
)
def test_only_a_job_that_can_fail_a_pull_request_counts(repo, top, more, counts):
    root, write = repo
    write(".github/workflows/ci.yml", job("cargo test --workspace", top, more))
    assert bool(g.workflow_commands(root)) == counts


def test_a_step_that_only_mentions_a_command_runs_nothing(repo):
    root, write = repo
    text = job("true") + "      - name: Mounted (cargo test -p crate-a -- --ignored)\n"
    write(".github/workflows/ci.yml", text + "        if: pytest contrib/x\n")
    assert g.workflow_commands(root) == []


def test_a_job_that_may_fail_takes_no_other_with_it(repo):
    root, write = repo
    text = job("cargo test -p one", more="    continue-on-error: true\n")
    text += "  b:\n    steps:\n      - run: cargo test -p two\n"
    write(".github/workflows/ci.yml", text)
    assert g.workflow_commands(root) == [["cargo", "test", "-p", "two"]]


@pytest.mark.parametrize("off", ["if: false", "continue-on-error: true"])
def test_a_step_that_is_off_or_may_fail_takes_no_other_with_it(repo, off):
    root, write = repo
    text = job("cargo test -p one") + f"        {off}\n"
    text += f"      - {off}\n        run: cargo test -p two\n"
    text += "      - run: cargo test -p three\n"
    write(".github/workflows/ci.yml", text)
    assert g.workflow_commands(root) == [["cargo", "test", "-p", "three"]]


def test_a_script_counts_when_a_job_calls_it(repo):
    root, write = repo
    write("scripts/called.sh", "set -euo pipefail\ncargo test -p one\n")
    write("scripts/by_hand.sh", "set -euo pipefail\ncargo test -p two\n")
    write("scripts/goes_on.sh", "set -u\ncargo test -p three\n")
    write(".github/workflows/ci.yml", job("./scripts/called.sh; ./scripts/goes_on.sh"))
    assert g.workflow_commands(root) == [["cargo", "test", "-p", "one"]]


def test_commands_on_one_line_are_taken_apart():
    line = "cargo test -p b -- --ignored; cd x&&pytest x/y > log 2>&1;tee log # a || b"
    commands = g.split_commands(line)
    assert [words[:3] for words in commands] == [
        ["cargo", "test", "-p"],
        ["pytest", "x/y", ">"],
        ["tee", "log"],
    ]


@pytest.mark.parametrize(
    "line",
    [
        "TEST || true",
        "TEST||true",
        "TEST ||",
        "TEST && true || true",
        "true && TEST || true",
        "(TEST && true) || true",
        "true || TEST",
        "TEST | tee log",
        "TEST |& tee log",
        "TEST && true | tee log",
        "TEST & wait",
        "TEST && true & wait",
        "TEST && true",
        "TEST && true; true",
        "TEST &&",
        "echo $(TEST)",
    ],
)
def test_a_command_whose_failure_can_be_passed_over_is_left_out(line):
    commands = g.split_commands(line.replace("TEST", "cargo test -p a"))
    assert not any(words[:1] == ["cargo"] for words in commands)


@pytest.mark.parametrize(
    "flags",
    ["--all-features", "--features=x", "--features a,x", "-F a -F x", "--features a --features x"],
)
def test_every_way_to_turn_a_feature_on_is_read(flags):
    run = g.cargo_run(f"cargo test -p crate-a {flags}".split())
    assert run.covers(g.RustTest("crate-a", None, ignored=False, feature="x"))


def test_a_comment_among_the_attributes_hides_none_of_them(repo):
    root, write = repo
    text = '#[test]\n#[ignore = "why"]\n/// Ends like code;\n// and so does this }\n\nfn it() {}\n'
    write("crate-a/tests/odd.rs", "fn before() {}\n" + text)
    test = g.find_rust_test(root, "crate-a/tests/odd.rs", "it")
    assert test == g.RustTest("crate-a", "odd", ignored=True, feature=None)


def test_a_guarantee_without_tests_is_refused():
    _, problems = g.parse_page("### One\n\n**Tests**\n\n### Two\n")
    assert [p.split(": ", 1)[1] for p in problems] == [
        "no test for: One",
        "no test for: Two",
    ]


def test_a_bullet_without_a_test_is_refused():
    _, problems = g.parse_page("### One\n\n**Tests**\n\n- `a.rs::b`\n- we tried it\n")
    (problem,) = problems
    assert problem.endswith("starts with no `file::test`: - we tried it")


def test_an_empty_page_is_refused():
    assert g.parse_page("# Guarantees\n")[1] == [f"{g.PAGE}: no guarantee found"]
