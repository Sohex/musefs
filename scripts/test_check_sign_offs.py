import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

import check_sign_offs as c  # noqa: E402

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


def entry(name="faster", signed="", where=("CLAUDE.md",), **other):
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

    def commit(self, files, message="work"):
        for name, text in files.items():
            file = self.path / name
            file.parent.mkdir(parents=True, exist_ok=True)
            if text is None:
                file.unlink()
            else:
                file.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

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
