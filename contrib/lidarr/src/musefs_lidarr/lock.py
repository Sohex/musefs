from __future__ import annotations

import contextlib
import fcntl
import os
import time

from .errors import LockError

# How long a sync waits for its turn. With ``--all`` running that is one artist's sync,
# which on a slow disk can take minutes, and each sync that came before.
LOCK_TIMEOUT_SECONDS = 30 * 60
_POLL_SECONDS = 0.05


def _open(path: str) -> int:
    try:
        return os.open(path, os.O_RDWR | os.O_CREAT, 0o666)
    except PermissionError:
        # Another user's, as when `--all` is run by hand. Reading is enough to lock it.
        return os.open(path, os.O_RDONLY)


@contextlib.contextmanager
def _locked(path: str, until: float, waiting):
    """Hold the file ``path`` locked, or raise ``LockError`` if it is not to be had
    ``until`` then. The file stays, but the lock goes with the process, whatever ends it."""
    try:
        fd = _open(path)
    except OSError as exc:
        raise LockError(f"cannot open the lock file {path!a}: {exc.strerror}") from exc
    try:
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                pass
            except OSError as exc:
                raise LockError(f"cannot lock {path!a}: {exc.strerror}") from exc
            if time.monotonic() >= until:
                raise LockError(
                    f"another sync has held {path!a} for too long; this one did nothing, "
                    "and can be made up for with musefs-lidarr-sync --all"
                )
            waiting()
            time.sleep(_POLL_SECONDS)
        yield
    finally:
        os.close(fd)


@contextlib.contextmanager
def store_lock(db_path: str, *, timeout: float = LOCK_TIMEOUT_SECONDS, printer=print):
    """Keep every other Lidarr sync of this store out.

    It has to be taken before Lidarr is asked anything. A sync that asked first and wrote
    last would put what Lidarr said before an upgrade on the file that came with it (#869).

    There are two locks. Whoever waits for the second has the first, so ``--all``, which
    lets go between two artists only to come straight back, waits behind them.
    """
    base = os.path.realpath(db_path)
    until = time.monotonic() + timeout
    said = False

    def waiting():
        nonlocal said
        if not said:
            said = True
            printer("musefs-lidarr-sync: waiting for another sync to finish")

    with contextlib.ExitStack() as held:
        with _locked(f"{base}.lidarr-queue", until, waiting):
            held.enter_context(_locked(f"{base}.lidarr-lock", until, waiting))
        yield
