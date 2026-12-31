# GENERATED from python-musefs/src/musefs_common/scan.py — do not edit.
# Run contrib/python-musefs/vendor_to_picard.py after changing the library.
#
import contextlib
import os
import re
import selectors
import subprocess
from dataclasses import dataclass

from .errors import ScanError

# What a user sets for their own `musefs` runs, and would have these delete or overwrite
# what the caller did not ask for (#847). Only the arguments of `run_scan` do that. And
# without its output a scan that takes long looks like one that is stuck.
_NOT_INHERITED = ("MUSEFS_FORCE", "MUSEFS_PRUNE", "MUSEFS_QUIET")

# The most that the targets of one `musefs` take of a command line, in bytes.
_ARGV_BYTES = 256 * 1024

# What `musefs` prints to show that it is getting on. It says nothing of what went wrong.
_PROGRESS_LINE = re.compile(rb"(processed \d+/\d+ \(\d+%\)|still working)")

# `musefs scan` / `musefs revalidate` exit 2 when the batch itself completed and
# committed but at least one file could not be ingested — the documented
# partial-success signal (docs/src/guide/scanning.md), and the only
# machine-detectable one: per-file failures otherwise appear on stderr alone.
# It is deliberately not a hard failure: everything parseable is in the store,
# so a host adapter warns and goes on to sync rather than aborting (#647).
PARTIAL_EXIT_CODE = 2


@dataclass(frozen=True)
class ScanResult:
    """What a completed ``run_scan`` invocation did.

    ``partial`` is True for the exit-2 partial success: the batch committed, and
    ``stderr`` names the file(s) that failed to ingest. A hard failure never
    yields a ``ScanResult`` — it raises ``ScanError``."""

    binary: str
    target: str
    verb: str = "scan"
    returncode: int = 0
    partial: bool = False
    stderr: str = ""

    def warning(self):
        """A one-line, non-fatal message for a partial run, else ``None``. Host
        adapters prefix it with their own tag and surface it without aborting."""
        if not self.partial:
            return None
        detail = f":\n{self.stderr}" if self.stderr else ""
        return (
            f"`{self.binary} {self.verb}` left some of {self.target} undone "
            f"(exit {self.returncode}); the rest was stored, continuing{detail}"
        )


def _room():
    """How many bytes of targets fit on a command line, with as much again to spare. The
    environment takes from the same. Linux allows a quarter of the stack limit, which is
    2 MiB by default and at least 128 KiB, and macOS 1 MiB."""
    try:
        allowed = os.sysconf("SC_ARG_MAX")
    except (AttributeError, OSError, ValueError):
        allowed = -1
    if allowed <= 0:
        allowed = 128 * 1024
    taken = sum(len(os.fsencode(f"{name}={value}")) + 9 for name, value in os.environ.items())
    return min(_ARGV_BYTES, (allowed - taken) // 2)


def _batches(targets):
    """``targets`` in runs that each fit on a command line."""
    room = _room()
    batch, size = [], 0
    for target in targets:
        length = len(os.fsencode(target)) + 9  # its end, and a pointer to it
        if batch and size + length > room:
            yield batch
            batch, size = [], 0
        batch.append(target)
        size += length
    yield batch


def _run(argv, timeout):
    """Run ``argv``; return its exit code and what it wrote to stderr, without the lines
    that only show progress. Raises ``subprocess.TimeoutExpired`` once it has written
    nothing for ``timeout`` seconds."""
    env = {name: value for name, value in os.environ.items() if name not in _NOT_INHERITED}
    process = subprocess.Popen(
        argv,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        env=env,
    )
    written = bytearray()
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(process.stderr, selectors.EVENT_READ)
            while True:
                if not selector.select(timeout):
                    raise subprocess.TimeoutExpired(argv, timeout)
                data = os.read(process.stderr.fileno(), 65536)
                if not data:
                    break
                written += data
        code = process.wait(timeout)
    except BaseException:
        process.kill()
        # One stuck on a disk that does not answer cannot be killed either.
        with contextlib.suppress(subprocess.TimeoutExpired):
            process.wait(5)
        raise
    finally:
        process.stderr.close()
    lines = [line for line in written.splitlines() if not _PROGRESS_LINE.fullmatch(line)]
    return code, b"\n".join(lines).decode(errors="replace").strip()


def run_scan(binary, db_path, target, *, revalidate=False, force=False, prune=False, timeout=None):
    """Run musefs for ``target`` (a path or iterable of paths, ``str``, ``bytes`` or
    ``PathLike``).

    - default: ``<binary> scan --db=<db_path> -- <targets...>`` (additive)
    - ``force``: with ``--force``, to rescan existing rows from disk
    - ``revalidate``: ``<binary> revalidate --db=<db_path> -- <targets...>``,
      and ``prune`` with ``--prune``

    More targets than fit on one command line go to several, one after the other, and the
    result is of them all. Creates the DB if absent and fills the structural columns a
    plugin can't compute. ``MUSEFS_FORCE``, ``MUSEFS_PRUNE`` and ``MUSEFS_QUIET`` in the
    environment are not passed on; every other ``MUSEFS_*`` variable is.

    ``timeout`` is how many seconds musefs may go without a sign of life, not how long it
    may take. While it gets on it writes a line every ten seconds, or once the file it is
    at is done.

    Exit codes are three-state: ``0`` success, ``PARTIAL_EXIT_CODE`` (2) partial
    success, anything else a hard failure. Returns a ``ScanResult`` for the first
    two — ``result.partial`` distinguishes them, and ``result.warning()`` renders
    the non-fatal message a caller should log before proceeding. Raises
    ``ScanError`` (with ``kind`` in ``"not_found" | "timeout" | "failed"``) on a
    hard failure; the caller formats its own user-facing message from the
    exception attributes. What was scanned before it stays in the store."""
    if isinstance(target, (str, bytes, os.PathLike)):
        targets = [os.fsdecode(target)]
    else:
        targets = [os.fsdecode(t) for t in target]
    if not targets:
        raise ValueError("run_scan: at least one target is required")
    if revalidate and force:
        raise ValueError("run_scan: force is incompatible with revalidate")
    if prune and not revalidate:
        raise ValueError("run_scan: prune requires revalidate")
    display = targets[0] if len(targets) == 1 else f"{len(targets)} target(s)"
    verb = "revalidate" if revalidate else "scan"
    options = [f"--db={os.fsdecode(db_path)}"]
    if prune:
        options.append("--prune")
    if force:
        options.append("--force")
    returncode, written = 0, []
    for batch in _batches(targets):
        try:
            code, stderr = _run([binary, verb, *options, "--", *batch], timeout)
        except FileNotFoundError as exc:
            raise ScanError("not_found", binary=binary, target=display) from exc
        except subprocess.TimeoutExpired as exc:
            raise ScanError("timeout", binary=binary, target=display, timeout=timeout) from exc
        if code not in (0, PARTIAL_EXIT_CODE):
            raise ScanError("failed", binary=binary, target=display, returncode=code, stderr=stderr)
        returncode = max(returncode, code)
        if stderr:
            written.append(stderr)
    return ScanResult(
        binary=binary,
        target=display,
        verb=verb,
        returncode=returncode,
        partial=returncode == PARTIAL_EXIT_CODE,
        stderr="\n".join(written),
    )
