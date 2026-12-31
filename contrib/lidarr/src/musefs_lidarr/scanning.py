"""Running ``musefs`` over files of which some may go meanwhile."""

from __future__ import annotations

import errno
import os
import stat

from musefs_common import SCAN_TIMEOUT_SECONDS, ScanError


def _nothing(path: str, why: str) -> None:
    pass


def why_unread(path: str) -> str | None:
    """Why ``musefs`` cannot read the file at ``path``, or None if nothing is known to be in
    the way. This does not open the file: on a disk that hangs, a read has no end, and only a
    run of ``musefs`` has a time limit."""
    try:
        mode = os.stat(path).st_mode
    except (FileNotFoundError, NotADirectoryError):
        return "not there"
    except OSError as exc:
        return f"cannot be read ({exc.strerror})"
    if not stat.S_ISREG(mode):
        return "not a file"  # of a folder, musefs would take all that is in it
    if not os.access(path, os.R_OK):
        return f"cannot be read ({os.strerror(errno.EACCES)})"
    return None


def scan_present(runner, binary: str, db_path: str, paths, *, on_missing=_nothing, **kwargs):
    """Scan those of ``paths`` that are there, and return the result, or None without any.
    ``musefs`` stops at one that is not, and would leave the rest undone. ``on_missing``
    is told of each, and why."""

    def there(paths):
        missing = {path: why for path in paths if (why := why_unread(path))}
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
