import re
import shlex
import stat
from pathlib import Path

import pytest

from musefs_common import run_scan, scan
from musefs_common.errors import ScanError


def _fake_binary(tmp_path, body):
    p = tmp_path / "fakemusefs"
    p.write_text("#!/bin/sh\n" + body + "\n")
    p.chmod(p.stat().st_mode | stat.S_IEXEC)
    return str(p)


def _seen(tmp_path):
    """The file ``seen``, as a word of a shell script: the folder can have a space in it."""
    return shlex.quote(str(tmp_path / "seen"))


def test_run_scan_success(tmp_path):
    binary = _fake_binary(tmp_path, "exit 0")
    run_scan(binary, str(tmp_path / "m.db"), str(tmp_path / "a.flac"))  # no raise


def test_run_scan_binary_not_found(tmp_path):
    with pytest.raises(ScanError) as ei:
        run_scan(str(tmp_path / "does-not-exist"), str(tmp_path / "m.db"), "/a.flac")
    assert ei.value.kind == "not_found"
    assert ei.value.binary.endswith("does-not-exist")


def test_run_scan_nonzero_exit_carries_stderr(tmp_path):
    binary = _fake_binary(tmp_path, "echo 'bad file' >&2; exit 3")
    with pytest.raises(ScanError) as ei:
        run_scan(binary, str(tmp_path / "m.db"), "/a.flac")
    assert ei.value.kind == "failed"
    assert ei.value.returncode == 3
    assert ei.value.stderr == "bad file"


def test_run_scan_timeout(tmp_path):
    binary = _fake_binary(tmp_path, "sleep 5")
    with pytest.raises(ScanError) as ei:
        run_scan(binary, str(tmp_path / "m.db"), "/a.flac", timeout=1)
    assert ei.value.kind == "timeout"
    assert ei.value.timeout == 1


@pytest.fixture
def runs(monkeypatch):
    """The command lines that ``run_scan`` runs, each answered with ``runs.answer``."""

    class Runs(list):
        answer = (0, "")

    runs = Runs()
    monkeypatch.setattr(scan, "_run", lambda argv, timeout: runs.append(argv) or runs.answer)
    return runs


def test_run_scan_multiple_targets_one_invocation(runs):
    run_scan("musefs", "/db.sqlite", ["/a.flac", "/b.flac"])
    assert runs == [["musefs", "scan", "--db=/db.sqlite", "--", "/a.flac", "/b.flac"]]


def test_run_scan_force_appends_force(runs):
    run_scan("musefs", "/db.sqlite", "/only.flac", force=True)
    assert runs == [["musefs", "scan", "--db=/db.sqlite", "--force", "--", "/only.flac"]]


def test_run_scan_revalidate_uses_subcommand_and_prune(runs):
    run_scan("musefs", "/db.sqlite", "/only.flac", revalidate=True, prune=True)
    assert runs == [["musefs", "revalidate", "--db=/db.sqlite", "--prune", "--", "/only.flac"]]


def test_run_scan_rejects_incompatible_flags(runs):
    with pytest.raises(ValueError):
        run_scan("musefs", "/db.sqlite", "/only.flac", revalidate=True, force=True)
    with pytest.raises(ValueError):
        run_scan("musefs", "/db.sqlite", "/only.flac", prune=True)  # prune without revalidate
    with pytest.raises(ValueError):
        run_scan("musefs", "/db.sqlite", [])
    assert runs == []


@pytest.mark.parametrize("path", ["/only.flac", b"/only.flac", Path("/only.flac")])
def test_run_scan_takes_a_path_of_any_kind(runs, path):
    run_scan("musefs", path, path)
    run_scan("musefs", path, [path])
    assert runs == [["musefs", "scan", "--db=/only.flac", "--", "/only.flac"]] * 2


def test_run_scan_takes_a_name_that_is_not_text(tmp_path):
    binary = _fake_binary(tmp_path, f'printf %s "$4" > {_seen(tmp_path)}')
    run_scan(binary, "/db", b"/m/caf\xe9.flac")
    assert (tmp_path / "seen").read_bytes() == b"/m/caf\xe9.flac"


def test_run_scan_hard_failure_error_names_count(runs):
    runs.answer = (1, "boom")
    with pytest.raises(ScanError) as ei:
        run_scan("musefs", "/db.sqlite", ["/a.flac", "/b.flac"])
    assert ei.value.kind == "failed"
    assert ei.value.target == "2 target(s)"


def test_more_paths_than_fit_on_a_command_line(tmp_path):
    """The kernel refuses these as one (#868): 5 MB, where Linux allows 2 MiB."""
    paths = [f"/music/{n:05}-" + "x" * 110 for n in range(40_000)]
    binary = _fake_binary(tmp_path, f'shift; for p; do echo "$p"; done >> {_seen(tmp_path)}')
    assert run_scan(binary, "/db", paths, timeout=60).partial is False
    seen = (tmp_path / "seen").read_text().split("\n")
    assert [line for line in seen if line.startswith("/music")] == paths


def test_a_low_stack_limit_leaves_less_of_a_command_line(tmp_path):
    """128 KiB on Linux, with the environment, and these are 160 KB."""
    resource = pytest.importorskip("resource")
    soft, hard = resource.getrlimit(resource.RLIMIT_STACK)
    paths = [f"/music/{n:05}-" + "x" * 86 for n in range(1_600)]
    binary = _fake_binary(tmp_path, f'shift; for p; do echo "$p"; done >> {_seen(tmp_path)}')
    resource.setrlimit(resource.RLIMIT_STACK, (512 * 1024, hard))
    try:
        run_scan(binary, "/db", paths, timeout=60)
    finally:
        resource.setrlimit(resource.RLIMIT_STACK, (soft, hard))
    seen = (tmp_path / "seen").read_text().split("\n")
    assert [line for line in seen if line.startswith("/music")] == paths


def test_the_result_of_several_command_lines_is_one(monkeypatch):
    answers = [(0, ""), (2, "skipping b"), (0, "a warning"), (2, "skipping d")]
    monkeypatch.setattr(scan, "_ARGV_BYTES", 1)
    monkeypatch.setattr(scan, "_run", lambda argv, timeout: answers.pop(0))
    result = run_scan("musefs", "/db", ["/a", "/b", "/c", "/d"])
    assert (result.partial, result.returncode, result.target) == (True, 2, "4 target(s)")
    assert result.stderr == "skipping b\na warning\nskipping d"


def test_a_failed_command_line_is_the_last(monkeypatch):
    answers = [(2, "skipping a"), (1, "no such file"), (0, "")]
    monkeypatch.setattr(scan, "_ARGV_BYTES", 1)
    monkeypatch.setattr(scan, "_run", lambda argv, timeout: answers.pop(0))
    with pytest.raises(ScanError, match="no such file"):
        run_scan("musefs", "/db", ["/a", "/b", "/c"])
    assert len(answers) == 1


def test_a_scan_that_shows_progress_is_not_stuck(tmp_path):
    """It took three times the limit. It is stopped only once it is silent."""
    lines = "processed 1/3 (33%)", "still working", "a warning", "processed 3/3 (100%)"
    body = "; ".join(f'echo "{line}" >&2; sleep 0.6' for line in lines)
    result = run_scan(_fake_binary(tmp_path, body), "/db", "/m", timeout=1.5)
    assert result.stderr == "a warning"
    with pytest.raises(ScanError) as ei:
        run_scan(_fake_binary(tmp_path, body + "; sleep 5"), "/db", "/m", timeout=1.5)
    assert ei.value.kind == "timeout"


# --- the three-state exit contract (#647) ---------------------------------
#
# 0 = success, 2 = partial success (the batch committed; some files failed to
# ingest), anything else = hard failure.


def test_run_scan_success_returns_non_partial_result(runs):
    runs.answer = (0, "")
    result = run_scan("musefs", "/db.sqlite", "/a.flac")
    assert result.partial is False
    assert result.returncode == 0
    assert result.verb == "scan"
    assert result.warning() is None


def test_run_scan_partial_returns_result_instead_of_raising(runs):
    runs.answer = (2, "skipping /b.flac: no parseable audio metadata")
    result = run_scan("musefs", "/db.sqlite", ["/a.flac", "/b.flac"])
    assert result.partial is True
    assert result.returncode == 2
    assert result.target == "2 target(s)"
    assert "no parseable audio metadata" in result.stderr


def test_run_scan_partial_warning_names_binary_target_and_stderr(runs):
    runs.answer = (2, "skipping /b.flac: no parseable audio metadata")
    warning = run_scan("musefs", "/db.sqlite", "/b.flac").warning()
    assert "musefs scan" in warning
    assert "/b.flac" in warning
    assert "continuing" in warning
    assert "no parseable audio metadata" in warning


def test_run_scan_partial_revalidate_names_the_verb(runs):
    runs.answer = (2, "")
    result = run_scan("musefs", "/db.sqlite", "/a.flac", revalidate=True)
    assert result.verb == "revalidate"
    assert "musefs revalidate" in result.warning()


def test_run_scan_other_nonzero_is_still_a_hard_failure(runs):
    runs.answer = (1, "opening database: permission denied")
    with pytest.raises(ScanError) as ei:
        run_scan("musefs", "/db.sqlite", "/a.flac")
    assert ei.value.kind == "failed"
    assert ei.value.returncode == 1


def test_what_would_delete_or_overwrite_is_not_inherited(monkeypatch, tmp_path):
    """The user set these for their own runs (#847). The rest of theirs is passed on."""
    names = ("MUSEFS_FORCE", "MUSEFS_PRUNE", "MUSEFS_QUIET", "MUSEFS_JOBS")
    for name in names:
        monkeypatch.setenv(name, "from the user")
    binary = _fake_binary(tmp_path, f"env > {shlex.quote(str(tmp_path / 'seen'))}")
    run_scan(binary, "/db", "/music", revalidate=True)
    seen = (tmp_path / "seen").read_text()
    assert "PATH=" in seen
    assert [name for name in names if f"{name}=from the user" in seen] == ["MUSEFS_JOBS"]


def test_the_progress_lines_are_those_that_musefs_prints():
    source = Path(__file__).parents[3] / "musefs-cli" / "src" / "progress.rs"
    body = re.search(r"fn plain_line\(.*?\n    }\n", source.read_text(), re.DOTALL).group()
    printed = re.findall(r'"([^"]*)"', re.sub(r"//.*", "", body))
    assert len(printed) == 3
    for line in printed:
        line = re.sub(r"\{\w*\}", "7", line).encode()
        assert scan._PROGRESS_LINE.fullmatch(line), line


@pytest.mark.parametrize("option", ["--force", "--prune", "-v", "--"])
def test_a_target_that_is_called_like_an_option_is_a_target(tmp_path, option):
    binary = _fake_binary(tmp_path, f'printf "%s\\n" "$@" > {_seen(tmp_path)}')
    run_scan(binary, "--force", [option, "b.flac"])
    given = (tmp_path / "seen").read_text().splitlines()
    assert given == ["scan", "--db=--force", "--", option, "b.flac"]
