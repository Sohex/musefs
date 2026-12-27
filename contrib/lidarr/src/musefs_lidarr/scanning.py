"""Running ``musefs`` over files of which some may go meanwhile."""

from __future__ import annotations

import os

from musefs_common import SCAN_TIMEOUT_SECONDS, ScanError


def _nothing(path: str, why: str) -> None:
    pass


def _why_not(path: str) -> str | None:
    """Why there is nothing to scan at ``path``, or None if there is."""
    try:
        os.stat(path)
    except (FileNotFoundError, NotADirectoryError):
        return "not there"
    except OSError as exc:  # it can well be there
        return f"cannot be reached ({exc.strerror})"
    return None


def scan_present(runner, binary: str, db_path: str, paths, *, on_missing=_nothing, **kwargs):
    """Scan those of ``paths`` that are there, and return the result, or None without any.
    ``musefs`` stops at one that is not, and would leave the rest undone. ``on_missing``
    is told of each, and why."""

    def there(paths):
        missing = {path: why for path in paths if (why := _why_not(path))}
        for path, why in sorted(missing.items()):
            on_missing(path, why)
        return [path for path in paths if path not in missing]

    present = there(paths)
    while present:
        try:
            return runner(binary, db_path, present, timeout=SCAN_TIMEOUT_SECONDS, **kwargs)
        except ScanError as exc:
            before, present = present, there(present)
            if exc.kind != "failed" or len(present) == len(before):
                raise  # not for one that went since it was looked for
    return None
