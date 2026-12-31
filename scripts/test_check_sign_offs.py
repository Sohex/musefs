import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

import archive_sign_offs as a
import check_sign_offs as c

CLI = """
use clap::Parser;

#[derive(Parser)]
struct Cli {
    /// How many at once.
    #[arg(long, default_value_t = 4)]
    jobs: usize,
}

fn helper() -> usize {
    1
}
"""


def entry(name="faster", signed="", where=("CLAUDE.md",), found=None, **other):
    fields = {
        "id": name,
        "change": "It is faster.",
        "direction": "adds",
        "reason": "It was slow.",
        "cost": "None.",
        "alternatives": "Nothing.",
        "signed_off": signed,
        **other,
    }
    lines = [f'{key} = "{value}"' for key, value in fields.items() if value is not None]
    lines += ["proposed = 2026-12-28", f"where = {list(where)}"]
    if found:
        lines += ["[change.found_during_work]", *(f'{k} = "{v}"' for k, v in found.items())]
    return "\n".join(["[[change]]", *lines, ""])


class Repo:
    def __init__(self, path):
        self.path = path
        self.git("init", "-q", "-b", "main")
        self.commit({
            c.PAGE: "# None yet.\n",
            "CLAUDE.md": "rules\n",
            c.CLI: CLI,
            "a.rs": "fn a() {}\n",
        })
        self.git("switch", "-q", "-c", "work")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.path, check=True, capture_output=True)

    def head(self):
        done = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=self.path, check=True, capture_output=True, text=True
        )
        return done.stdout.strip()

    def commit(self, files, message="work"):
        for name, text in files.items():
            file = self.path / name
            file.parent.mkdir(parents=True, exist_ok=True)
            if text is None:
                file.unlink()
            else:
                file.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def sign(self, **fields):
        self.commit({c.PAGE: entry(**fields)}, "propose")
        self.commit({c.PAGE: entry(signed="yes", **fields)}, "sign")


@pytest.fixture
def repo(tmp_path, monkeypatch):
    for who in ("AUTHOR", "COMMITTER"):
        monkeypatch.setenv(f"GIT_{who}_NAME", "Someone")
        monkeypatch.setenv(f"GIT_{who}_EMAIL", "someone@example.invalid")
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", "/dev/null")
    monkeypatch.setenv("GIT_CONFIG_SYSTEM", "/dev/null")
    monkeypatch.chdir(tmp_path)
    return Repo(tmp_path)


@pytest.fixture
def check(repo, capsys):
    def run():
        code = c.main(["check", "main"])
        out = capsys.readouterr()
        assert (code == 1) == ("error:" in out.err)
        return out.err

    return run


def test_a_change_that_was_signed_first_passes(repo, check):
    repo.sign()
    repo.commit({"CLAUDE.md": "new rules\n"})
    assert check() == ""


def test_a_change_of_anything_else_needs_no_entry(repo, check):
    repo.commit({"a.rs": "fn b() {}\n", "README.md": "hello\n"})
    assert check() == ""


@pytest.mark.parametrize(
    "path",
    [
        "CLAUDE.md",
        "docs/src/contributing/guarantees.md",
        ".github/workflows/x.yml",
        ".githooks/pre-commit",
    ],
)
def test_a_watched_file_needs_an_entry(repo, check, path):
    repo.commit({path: "other\n"})
    assert f"{path} changed, and no new entry names it" in check()


def test_a_watched_file_that_is_removed_or_renamed_needs_an_entry(repo, check):
    repo.git("mv", "CLAUDE.md", "OTHER.md")
    repo.git("commit", "-q", "-m", "rename")
    assert "CLAUDE.md changed" in check()


def test_an_entry_from_an_earlier_pull_request_does_not_count(repo, check):
    repo.sign()
    repo.git("branch", "-f", "main", "work")
    repo.commit({"CLAUDE.md": "new rules\n"})
    assert "no new entry names it" in check()


def test_an_unsigned_entry_fails(repo, check):
    repo.commit({c.PAGE: entry()})
    assert "entry `faster` is not signed off" in check()


@pytest.mark.parametrize(
    ("text", "problem"),
    [
        (entry(signed="yes", cost=None), "has no `cost`"),
        (entry(signed="yes", cost=" "), "`cost` is empty"),
        (entry(signed="yes", note="x"), "`note` is not known"),
        (entry(signed="yes", direction="changes"), "`direction` is none of"),
        (entry(signed="yes", where=()), "`where` is not a list of files"),
        (entry(signed="yes") + entry(signed="yes"), "is there twice"),
        (entry(signed="yes").replace("2026-12-28", '"soon"'), "`proposed` is not a date"),
        ("[[change]\n", "docs/sign-offs.toml:"),
        ("[other]\n", "`other` is not known"),
    ],
)
def test_an_entry_of_the_wrong_form_fails(repo, check, text, problem):
    repo.commit({c.PAGE: text})
    assert problem in check()


def test_a_signature_together_with_work_fails(repo, check):
    repo.commit({c.PAGE: entry(signed="yes"), "a.rs": "fn b() {}\n"})
    assert "that commit is not only for the signature" in check()


def test_a_signature_by_claude_fails(repo, check):
    repo.commit(
        {c.PAGE: entry(signed="yes")}, "sign\n\nCo-Authored-By: Claude X <x@example.invalid>"
    )
    assert "that commit is by Claude" in check()


def test_work_before_the_signature_fails(repo, check):
    repo.commit({"CLAUDE.md": "new rules\n"})
    repo.sign()
    assert "before entry `faster` was signed" in check()


def test_work_on_a_branch_that_did_not_have_the_signature_fails(repo, check):
    repo.git("switch", "-q", "-c", "side")
    repo.commit({"CLAUDE.md": "new rules\n"})
    repo.git("switch", "-q", "work")
    repo.sign()
    repo.git("merge", "-q", "--no-edit", "side")
    assert "before entry `faster` was signed" in check()


def found(commit, **other):
    return {"discovered": "It is slow.", "not_apparent": "It was fast.", "commit": commit, **other}


def test_work_up_to_the_discovery_is_listed(repo, capsys):
    repo.commit({"CLAUDE.md": "new rules\n"})
    early = repo.head()
    repo.commit({"a.rs": "fn b() {}\n"})
    repo.sign(found=found(repo.head()))
    repo.commit({"CLAUDE.md": "newer rules\n"})
    late = repo.head()
    assert c.main(["check", "main"]) == 0
    out = capsys.readouterr().out
    assert "discovered: It is slow." in out
    assert "not apparent before: It was fast." in out
    assert f"CLAUDE.md changed in {early[:10]}" in out
    assert late[:10] not in out


def test_work_between_the_discovery_and_the_signature_fails(repo, check):
    repo.commit({"CLAUDE.md": "new rules\n"})
    discovery = repo.head()
    repo.commit({"CLAUDE.md": "newer rules\n"})
    late = repo.head()
    repo.sign(found=found(discovery))
    error = check()
    assert f"CLAUDE.md changed in {late[:10]}, before entry `faster` was signed" in error
    assert f"CLAUDE.md changed in {discovery[:10]}" not in error


def test_work_beside_the_discovery_fails(repo, check):
    repo.git("switch", "-q", "-c", "side")
    repo.commit({"CLAUDE.md": "new rules\n"})
    repo.git("switch", "-q", "work")
    repo.commit({"a.rs": "fn b() {}\n"})
    repo.sign(found=found(repo.head()))
    repo.git("merge", "-q", "--no-edit", "side")
    assert "before entry `faster` was signed" in check()


def test_a_discovery_in_another_pull_request_fails(repo, check):
    repo.sign(found=found(repo.head()))
    assert "is no commit of this pull request" in check()


def test_a_discovery_after_the_signature_fails(repo, check):
    # The commit cannot be known beforehand, so it is one of a branch that is merged later.
    repo.git("switch", "-q", "-c", "side")
    repo.commit({"a.rs": "fn b() {}\n"})
    discovery = repo.head()
    repo.git("switch", "-q", "work")
    repo.sign(found=found(discovery))
    repo.git("merge", "-q", "--no-edit", "side")
    assert "does not come before its signature" in check()


@pytest.mark.parametrize(
    ("told", "problem"),
    [
        (found("abc1234"), "is not the full id"),
        (found("a" * 40, discovered=" "), "has no `discovered`"),
        (found("a" * 40, not_apparent=""), "has no `not_apparent`"),
        (found("a" * 40, note="x"), "`found_during_work.note` is not known"),
        ({"commit": "a" * 40}, "has no `discovered`"),
    ],
)
def test_a_discovery_of_the_wrong_form_fails(repo, check, told, problem):
    repo.sign(found=told)
    assert problem in check()


def test_a_discovery_that_is_no_table_fails(repo, check):
    repo.sign(found_during_work="yes")
    assert "`found_during_work` is not a table" in check()


def test_a_discovery_that_changed_once_signed_fails(repo, check):
    repo.commit({"CLAUDE.md": "new rules\n"})
    told = found(repo.head())
    repo.sign(found=told)
    repo.commit({c.PAGE: entry(signed="yes", found={**told, "discovered": "Else."})})
    assert "it is not as it was signed" in check()


def test_what_came_from_the_base_branch_is_not_work(repo, check):
    repo.git("switch", "-q", "main")
    repo.commit({"CLAUDE.md": "rules\nand another\n"})
    repo.git("switch", "-q", "work")
    repo.sign()
    repo.git("merge", "-q", "--no-edit", "main")
    repo.commit({"CLAUDE.md": "new rules\n"})
    assert check() == ""


def test_a_merge_of_the_base_branch_before_the_signature_is_not_work(repo, check):
    repo.commit({"a.rs": "fn b() {}\n"})
    repo.git("switch", "-q", "main")
    repo.commit({"CLAUDE.md": "rules\nand another\n"})
    repo.git("switch", "-q", "work")
    repo.git("merge", "-q", "--no-edit", "main")
    repo.sign()
    repo.commit({"CLAUDE.md": "new rules\n"})
    assert check() == ""


def test_what_the_base_branch_has_since_is_not_a_change(repo, check):
    repo.commit({"a.rs": "fn b() {}\n"})
    repo.git("switch", "-q", "main")
    repo.commit({"CLAUDE.md": "rules\nand another\n"})
    repo.git("switch", "-q", "work")
    assert check() == ""


def test_an_entry_that_changed_once_signed_fails(repo, check):
    repo.sign()
    repo.commit({c.PAGE: entry(signed="yes", cost="A lot.")})
    assert "it is not as it was signed" in check()


def test_a_signed_entry_that_is_gone_fails_in_later_pull_requests_too(repo, check):
    repo.sign()
    repo.git("branch", "-f", "main", "work")
    repo.commit({c.PAGE: "# None.\n"})
    assert "it is gone" in check()


WORKFLOW = f"""
runs-on: ubuntu-24.04
timeout-minutes: 30
uses: a/b@{"a" * 40} # v1.14.3
uses: a/c@v4
run: cargo install x --version '^0.19'
target: x86_64-unknown-linux-gnu.2.17
sum: {"b" * 64}
"""


@pytest.mark.parametrize("path", [".github/workflows/x.yml", ".githooks/pre-commit"])
@pytest.mark.parametrize(
    ("old", "new", "passes"),
    [
        ("24.04", "26.04", True),
        ("a" * 40, "c" * 40, True),
        ("v1.14.3", "v1.15", True),
        ("@v4", "@v5", True),
        ("^0.19", "^0.20", True),
        ("b" * 64, "d" * 64, True),
        ("gnu.2.17", "gnu.2.28", False),
        (": 30", ": 60", False),
        ("a/c@v4", "a/d@v5", False),
        ("--version '^0.19'", "", False),
    ],
)
def test_versions_alone_need_no_entry(repo, check, path, old, new, passes):
    assert WORKFLOW.count(old) == 1
    repo.commit({path: WORKFLOW})
    repo.git("branch", "-f", "main", "work")
    repo.commit({path: WORKFLOW.replace(old, new)})
    assert (check() == "") == passes


def test_a_version_in_a_promise_needs_an_entry(repo, check):
    page = "docs/src/contributing/guarantees.md"
    repo.commit({page: "Linux 6.9 or later.\n"})
    repo.git("branch", "-f", "main", "work")
    repo.commit({page: "Linux 6.12 or later.\n"})
    assert "guarantees.md changed" in check()


def test_a_base_branch_without_the_file_is_not_checked(repo, capsys):
    repo.git("switch", "-q", "main")
    repo.commit({c.PAGE: None})
    repo.git("switch", "-q", "-c", "other")
    repo.commit({"CLAUDE.md": "new rules\n", c.PAGE: entry()})
    assert c.main(["check", "main"]) == 0
    assert "Not checked: main has no" in capsys.readouterr().out


def test_removing_the_file_does_not_end_the_check(repo, check):
    repo.commit({c.PAGE: None})
    assert "docs/sign-offs.toml is not there" in check()


@pytest.mark.parametrize(
    ("old", "new"),
    [("= 4", "= 8"), ("How many at once.", "How many."), ("jobs: usize", "threads: usize")],
)
def test_a_flag_needs_an_entry(repo, check, old, new):
    repo.commit({c.CLI: CLI.replace(old, new)})
    assert "a flag, default or help text changed" in check()


def test_other_code_of_the_command_line_needs_none(repo, check):
    repo.commit({c.CLI: CLI.replace("    1\n", "    2\n")})
    assert check() == ""


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("a.rs", '#[ignore = "slow"]'),
        ("a.rs", "#[allow(dead_code)]"),
        ("a.rs", "#![expect(unused)]"),
        ("a.rs", '#[cfg_attr(target_os = "macos", ignore)]'),
        ("a.py", "@pytest.mark.skip"),
        ("a.py", "import x  # noqa: F401"),
        ("a.sh", "# shellcheck disable=SC2086"),
        ("Cargo.toml", 'unused = "allow"'),
        ("Cargo.toml", 'unused = { level = "allow", priority = 1 }'),
    ],
)
def test_a_test_ignored_or_a_lint_allowed_needs_an_entry(repo, check, path, line):
    repo.commit({path: f"{line}\n"})
    assert f"{path}: `{line}` is new" in check()
    repo.git("branch", "-f", "main", "work")
    repo.commit({path: f"\n{line}\nx\n"})
    assert check() == ""


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("a.py", '#[ignore = "slow"]'),
        ("a.sh", "#[ignore]"),
        ("a.toml", "#[allow(dead_code)]"),
        ("a.rs", "@pytest.mark.skip"),
        ("a.sh", "# noqa: F401"),
        (c.PAGE, "# with `#[ignore]`, `# noqa` and ignore = 1"),
    ],
)
def test_a_marker_counts_only_in_its_own_language(repo, check, path, line):
    repo.commit({path: f"# None.\n{line}\n"})
    assert check() == ""


@pytest.fixture
def listed(repo, capsys):
    """What a check that passes lists of skipped tests."""

    def run():
        code = c.main(["check", "main"])
        out = capsys.readouterr()
        assert (code, out.err) == (0, "")
        return out.out

    return run


def rust(name="slow", *attributes):
    return "\n".join(["", "#[test]", *attributes, f"fn {name}() {{", "    work();", "}", ""])


def python(name="test_slow", *decorators, body="work()"):
    return "\n".join([*decorators, f"def {name}():", f"    {body}", "", ""])


IGNORE = '#[ignore = "needs a mount"]'
SKIPIF = '@pytest.mark.skipif(ROOT, reason="root may")'

# A file's tests, and the same with one that is skipped in addition.
NEW_TESTS = [
    ("a.rs", rust("old"), rust("slow", IGNORE), f"a.rs: slow: {IGNORE}"),
    ("a.rs", "", rust("slow", "#[ignore]"), "a.rs: slow: #[ignore]"),
    (
        "a.rs",
        rust("old", IGNORE),
        rust("slow", "#[cfg_attr(", "    not(unix),", '    ignore = "unix"', ")]"),
        'a.rs: slow: #[cfg_attr( not(unix), ignore = "unix" )]',
    ),
    (
        "a.py",
        python("test_old"),
        python("test_slow", SKIPIF),
        "a.py: test_slow: pytest.mark.skipif(",
    ),
    ("a.py", "", python(body='pytest.skip("why")'), "a.py: test_slow: pytest.skip('why')"),
    (
        "a.py",
        "",
        'pytest.importorskip("beets")\n' + python(),
        "a.py: the whole file: pytest.import",
    ),
]


@pytest.mark.parametrize(("path", "old", "new", "line"), NEW_TESTS)
def test_a_new_test_that_is_skipped_is_listed(repo, listed, path, old, new, line):
    if old:
        repo.commit({path: old})
        repo.git("branch", "-f", "main", "work")
    repo.commit({path: old + new})
    assert line in listed()


@pytest.mark.parametrize(("path", "old", "new", "line"), NEW_TESTS)
def test_a_skipped_test_that_can_be_a_removed_one_fails(repo, check, path, old, new, line):
    other = "b" + path[1:]
    repo.commit({path: old, other: rust("gone") if path == "a.rs" else python("test_gone")})
    repo.git("branch", "-f", "main", "work")
    repo.commit({path: old + new, other: None})
    error = check()
    assert line in error
    assert "gone" in error or "the file was there before" in error


@pytest.mark.parametrize(
    ("path", "test", "skipped"),
    [
        ("a.rs", rust(), rust("slow", IGNORE)),
        ("a.py", python(), python("test_slow", SKIPIF)),
        ("a.py", python(), python(body='pytest.skip("why")')),
        ("a.py", python(), 'pytest.importorskip("beets")\n' + python()),
        ("a.py", python(), "pytestmark = pytest.mark.skip\n" + python()),
    ],
)
def test_a_test_that_was_there_and_is_now_skipped_fails(repo, check, path, test, skipped):
    repo.commit({path: test})
    repo.git("branch", "-f", "main", "work")
    repo.commit({path: skipped})
    assert "is newly skipped" in check()
    # With an entry that names the file it passes.
    repo.git("reset", "-q", "--hard", "main")
    repo.sign(where=[path])
    repo.commit({path: skipped})
    assert check() == ""


def test_an_ignore_that_goes_from_one_test_to_another_fails(repo, check):
    repo.commit({"a.rs": rust("one", IGNORE) + rust("two")})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.rs": rust("one") + rust("two", IGNORE)})
    assert f"a.rs: two: {IGNORE}: is newly skipped" in check()


def test_a_skipped_test_whose_name_was_in_another_file_fails(repo, check):
    # As the argument of a macro, where it cannot be seen that it is a test.
    repo.commit({"b.rs": "tests! {\n    slow: 1,\n}\n"})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.rs": rust("slow", IGNORE)})
    assert "its name was in b.rs before" in check()


def test_a_skipped_test_that_a_macro_names_fails(repo, check):
    repo.commit({"a.rs": rust("$name", IGNORE)})
    assert f"a.rs: `{IGNORE}` is new" in check()


def test_two_tests_of_one_name_go_by_lines(repo, check):
    repo.commit({"a.rs": rust("slow", IGNORE) + rust("slow")})
    assert f"a.rs: `{IGNORE}` is new" in check()
    repo.commit({"a.rs": None, "a.py": python("test_slow", SKIPIF) + python()})
    assert f"a.py: `{SKIPIF}` is new" in check()


def test_a_skip_in_a_helper_fails(repo, check):
    repo.commit({"a.py": python("helper", body='pytest.skip("why")')})
    assert 'a.py: `pytest.skip("why")` is new' in check()


def test_a_new_class_that_is_skipped_fails(repo, check):
    repo.commit({"a.py": "@pytest.mark.skip\nclass TestIt:\n    def test_a(self): pass\n"})
    assert "a.py: TestIt: pytest.mark.skip: is newly skipped" in check()


def test_a_test_that_moves_to_a_file_that_is_skipped_fails(repo, check):
    whole = 'pytest.importorskip("beets")\n' + python("test_old")
    repo.commit({"a.py": python(), "b.py": whole})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.py": "", "b.py": whole + python()})
    assert "(it was in a.py before)" in check()


def test_a_file_that_moves_and_is_skipped_now_fails(repo, check):
    repo.commit({"a.py": python()})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.py": None, "b.py": 'pytest.importorskip("beets")\n' + python()})
    assert "it could have tests that were in another file" in check()


def test_a_lint_beside_a_skip_still_fails(repo, check):
    line = 'pytest.importorskip("beets")  # noqa: E402'
    repo.commit({"a.py": f"{line}\n"})
    assert f"a.py: `{line}` is new" in check()


@pytest.mark.parametrize(
    ("before", "after", "passes"),
    [
        (IGNORE, '#[ignore = "needs \\"/dev/fuse\\""]', True),
        (IGNORE, "#[ignore]", False),
        (IGNORE, '#[cfg_attr(unix, ignore = "needs a mount")]', False),
        ("#[cfg_attr(unix, ignore)]", "#[cfg_attr(windows, ignore)]", False),
    ],
)
def test_only_a_new_reason_for_an_ignore_is_listed(repo, capsys, before, after, passes):
    repo.commit({"a.rs": rust("slow", before)})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.rs": rust("slow", after)})
    assert c.main(["check", "main"]) == (0 if passes else 1)
    out = capsys.readouterr()
    assert f"a.rs: slow: {after}, before: {before}" in (out.out if passes else out.err)


def test_a_new_condition_or_text_in_python_fails(repo, check):
    repo.commit({"a.py": python("test_slow", SKIPIF)})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.py": python("test_slow", SKIPIF.replace("ROOT", "True"))})
    assert "is newly skipped" in check()


ROOT_ONLY = """
def test_it(how):
    if how not in ("gone", "damaged") and os.geteuid() == 0:
        pytest.skip("root may read everything")
    work()
"""
NO_SUCH_NAME = """
def test_it():
    try:
        make()
    except OSError as e:
        pytest.skip(f"no such name: {e}")
"""


@pytest.mark.parametrize(
    ("test", "old", "new", "passes"),
    [
        (ROOT_ONLY, 'how not in ("gone", "damaged") and ', "", False),
        (ROOT_ONLY, "    if how", "    if True:\n        pass\n    elif how", False),
        (ROOT_ONLY, "work()", "work(how)", True),
        (ROOT_ONLY, "    if how", "    # As in CI.\n    if how", True),
        (NO_SUCH_NAME, "OSError", "Exception", False),
        (NO_SUCH_NAME, "OSError as e", "", False),
        (NO_SUCH_NAME, "make()", "make(1)", True),
    ],
)
def test_a_new_condition_around_a_skip_fails(repo, check, test, old, new, passes):
    assert test.count(old) == 1
    repo.commit({"a.py": test})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.py": test.replace(old, new)})
    assert ("is newly skipped" in check()) != passes


def test_the_two_branches_of_an_if_are_told_apart(repo, check):
    test = "def test_it():\n    if a:\n        {}\n    else:\n        {}\n"
    repo.commit({"a.py": test.format('pytest.skip("x")', "work()")})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.py": test.format("work()", 'pytest.skip("x")')})
    assert "pytest.skip('x') if not (a)" in check()


def test_a_test_that_is_no_longer_skipped_passes(repo, check):
    repo.commit({"a.rs": rust("slow", IGNORE), "a.py": python("test_slow", SKIPIF)})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"a.rs": rust(), "a.py": python()})
    assert check() == ""


def test_changed_assertions_are_listed_and_do_not_fail(repo, capsys):
    repo.commit({"t.rs": "assert_eq!(a, 1);\nassert!(b);\n"})
    repo.git("branch", "-f", "main", "work")
    repo.commit({"t.rs": "assert_eq!(a, 2);\nassert!(b);\n"})
    assert c.main(["check", "main"]) == 0
    out = capsys.readouterr().out
    assert "t.rs: assert_eq!(a, 1);" in out
    assert "assert!(b)" not in out


def test_part_of_the_history_is_not_enough(repo, tmp_path, monkeypatch):
    repo.commit({"a.rs": "fn b() {}\n"})
    repo.git("clone", "-q", "--depth", "1", f"file://{tmp_path}", "shallow")
    monkeypatch.chdir(tmp_path / "shallow")
    with pytest.raises(SystemExit, match="unshallow"):
        c.main(["check", "HEAD"])


ONE = "docs/sign-offs/0001.toml"
TWO = "docs/sign-offs/0002.toml"
HEADER = "# How it goes.\n\n"


def many(first, last):
    """Entries whose texts look like entries themselves."""
    return "\n".join(
        entry(f"e{n}", signed="yes", cost=None) + 'cost = """\n[change]\n # [[change]]\n"""\n'
        for n in range(first, last + 1)
    )


@pytest.fixture
def full(repo):
    """The main branch has 14 signed entries, and `work` is on it."""
    repo.commit({c.PAGE: HEADER + many(1, 14)}, "sign")
    repo.git("branch", "-f", "main", "work")
    return repo


def ids(path):
    return list(c.entries(Path(path).read_text()))


def test_old_entries_are_archived_whole(full, check, capsys):
    before = Path(c.PAGE).read_text()
    assert a.main(["archive", "main"]) == 0
    assert capsys.readouterr().out == f"{ONE}\n"
    assert ids(ONE) == ["e1", "e2", "e3", "e4"]
    assert ids(c.PAGE) == [f"e{n}" for n in range(5, 15)]
    assert Path(c.PAGE).read_text() == HEADER + before[before.index(many(5, 14)) :]
    assert many(1, 4).rstrip() in Path(ONE).read_text()
    full.commit({}, "archive")
    assert check() == ""


def test_a_second_move_makes_a_second_file(full, check):
    a.main(["archive", "main"])
    first = Path(ONE).read_text()
    full.commit({}, "archive")
    full.commit({c.PAGE: Path(c.PAGE).read_text() + "\n" + many(15, 16)}, "sign")
    full.git("branch", "-f", "main", "work")
    assert a.main(["archive", "main"]) == 0
    assert Path(ONE).read_text() == first
    assert ids(TWO) == ["e5", "e6"]
    full.commit({}, "archive")
    assert check() == ""


@pytest.mark.parametrize("arguments", [["--if-over", "14"], ["--if-over", "50"]])
def test_few_entries_are_left_where_they_are(full, capsys, arguments):
    before = Path(c.PAGE).read_text()
    assert a.main(["archive", "main", *arguments]) == 0
    assert capsys.readouterr().out == ""
    assert Path(c.PAGE).read_text() == before
    assert not Path(c.ARCHIVE).exists()


def test_more_than_that_many_are_moved(full, capsys):
    assert a.main(["archive", "main", "--if-over", "13"]) == 0
    assert capsys.readouterr().out == f"{ONE}\n"


def test_what_is_not_signed_on_the_main_branch_stays(repo):
    # The first is not signed there, and the second not there at all.
    old = entry("e1") + "\n" + many(3, 14)
    repo.commit({c.PAGE: old}, "sign")
    repo.git("branch", "-f", "main", "work")
    repo.commit({c.PAGE: many(1, 14)}, "sign")
    assert a.main(["archive", "main"]) == 0
    assert ids(ONE) == ["e3", "e4"]
    assert ids(c.PAGE)[:3] == ["e1", "e2", "e5"]


def test_a_page_that_cannot_be_split_is_left(full):
    text = Path(c.PAGE).read_text().replace(" # [[change]]\n", "[[change]]\n", 1)
    full.commit({c.PAGE: text})
    with pytest.raises(SystemExit, match="cannot tell where each entry begins"):
        a.main(["archive", "main"])
    assert Path(c.PAGE).read_text() == text
    assert not Path(c.ARCHIVE).exists()


def archived(repo):
    a.main(["archive", "main"])
    repo.commit({}, "archive")


def test_an_entry_that_tells_of_a_marker_can_be_archived(repo, check):
    told = entry("e0", signed="yes", cost="A `shellcheck disable`, `yamllint disable`, ignore = 1.")
    repo.commit({c.PAGE: told + "\n" + many(1, 10)}, "sign")
    repo.git("branch", "-f", "main", "work")
    archived(repo)
    assert ids(ONE) == ["e0"]
    assert check() == ""


def test_an_archived_entry_that_changed_fails(full, check):
    archived(full)
    full.commit({ONE: Path(ONE).read_text().replace("It was slow.", "It was fast.", 1)})
    assert "entry `e1`, signed in" in check()


def test_an_archived_entry_that_is_gone_fails_in_later_pull_requests_too(full, check):
    archived(full)
    full.git("branch", "-f", "main", "work")
    full.commit({ONE: None})
    assert "it is gone" in check()


def test_an_entry_in_two_places_fails(full, check):
    archived(full)
    full.commit({TWO: Path(ONE).read_text()})
    assert "entry `e1` is there twice" in check()
    full.commit({TWO: None, c.PAGE: Path(c.PAGE).read_text() + "\n" + many(1, 1)})
    assert "entry `e1` is there twice" in check()


def test_an_entry_that_was_signed_in_the_archive_fails(full, check):
    archived(full)
    full.commit({TWO: many(20, 20)}, "sign")
    assert f"entry `e20` is in {TWO}, and was never signed in" in check()


def test_an_archived_entry_covers_no_later_change(full, check):
    # Archived in the pull request itself, and on the main branch.
    full.commit({"CLAUDE.md": "new rules\n"})
    a.main(["archive", "main"])
    full.commit({}, "archive")
    assert "CLAUDE.md changed, and no new entry names it" in check()
    full.git("branch", "-f", "main", "work")
    full.commit({"CLAUDE.md": "newer rules\n"})
    assert "CLAUDE.md changed, and no new entry names it" in check()


def test_a_new_entry_that_is_in_the_archive_already_covers_nothing(repo, check):
    repo.sign()
    repo.commit({ONE: Path(c.PAGE).read_text(), c.PAGE: "# None.\n", "CLAUDE.md": "new rules\n"})
    assert "CLAUDE.md changed, and no new entry names it" in check()


@pytest.mark.parametrize("name", ["notes.toml", "1.toml", "old/0001.toml"])
def test_any_other_file_in_the_archive_fails(repo, check, name):
    repo.commit({f"docs/sign-offs/{name}": "# None.\n"})
    assert f"docs/sign-offs/{name} is not named as a file of the archive is" in check()


def test_the_form_holds_in_the_archive_too(full, check):
    archived(full)
    full.commit({ONE: Path(ONE).read_text() + "\n[other]\n"})
    assert f"{ONE}: `other` is not known" in check()
