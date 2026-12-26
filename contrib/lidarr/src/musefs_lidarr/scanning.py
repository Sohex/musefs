"""Running ``musefs`` over files of which some may go meanwhile."""

from __future__ import annotations

import os

from musefs_common import SCAN_TIMEOUT_SECONDS, ScanError


def _nothing(path: str) -> None:
    pass


def scan_present(runner, binary: str, db_path: str, paths, *, on_missing=_nothing, **kwargs):
    """Scan those of ``paths`` that are there, and return the result, or None without any.
    ``musefs`` stops at one that is not, and would leave the rest undone. ``on_missing``
    is told of each."""

    def there(paths):
        present = [path for path in paths if os.path.exists(path)]
        for path in sorted(set(paths) - set(present)):
            on_missing(path)
        return present

    present = there(paths)
    while present:
        try:
            return runner(binary, db_path, present, timeout=SCAN_TIMEOUT_SECONDS, **kwargs)
        except ScanError as exc:
            before, present = present, there(present)
            if exc.kind != "failed" or len(present) == len(before):
                raise  # not for one that went since it was looked for
    return None
