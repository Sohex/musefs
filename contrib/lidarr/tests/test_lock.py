from __future__ import annotations

import os
import subprocess
import sys
import threading
import time

import pytest

from musefs_lidarr.errors import LockError
from musefs_lidarr.lock import store_lock


def quiet(_message):
    pass


def test_only_one_sync_has_the_store(tmp_path):
    db = str(tmp_path / "s.db")
    said = []
    with (
        store_lock(db),
        pytest.raises(LockError, match="another sync has held"),
        store_lock(db, timeout=0.2, printer=said.append),
    ):
        pytest.fail("both have it")
    assert said == ["musefs-lidarr-sync: waiting for another sync to finish"]
    with store_lock(db, timeout=0), store_lock(str(tmp_path / "other.db"), timeout=0):
        pass


def test_a_store_has_one_lock_whatever_leads_to_it(tmp_path):
    (tmp_path / "link.db").symlink_to(tmp_path / "s.db")
    with (
        store_lock(str(tmp_path / "s.db")),
        pytest.raises(LockError),
        store_lock(str(tmp_path / "link.db"), timeout=0, printer=quiet),
    ):
        pytest.fail("both have it")


def test_the_lock_is_free_after_an_error(tmp_path):
    db = str(tmp_path / "s.db")
    with pytest.raises(RuntimeError), store_lock(db):
        raise RuntimeError
    with store_lock(db, timeout=0):
        pass


def test_the_lock_goes_with_a_process_that_is_killed(tmp_path):
    db = str(tmp_path / "s.db")
    code = (
        "import sys, time; from musefs_lidarr.lock import store_lock\n"
        "with store_lock(sys.argv[1]): print('locked', flush=True); time.sleep(60)"
    )
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(sys.path)}
    argv = [sys.executable, "-c", code, db]
    with subprocess.Popen(argv, stdout=subprocess.PIPE, env=env) as holder:
        assert holder.stdout.readline() == b"locked\n"
        with pytest.raises(LockError), store_lock(db, timeout=0, printer=quiet):
            pytest.fail("both have it")
        holder.kill()
    with store_lock(db, timeout=5, printer=quiet):
        pass


def test_whoever_waits_goes_before_the_one_that_comes_back(tmp_path):
    """As ``--all`` does after each artist."""
    db = str(tmp_path / "s.db")
    order, waits = [], threading.Event()

    def event():
        with store_lock(db, printer=lambda _: waits.set()):
            order.append("event")
            time.sleep(0.1)

    thread = threading.Thread(target=event)
    with store_lock(db):
        thread.start()
        assert waits.wait(10)
    with store_lock(db, printer=quiet):
        order.append("all")
    thread.join()
    assert order == ["event", "all"]


def test_a_lock_file_of_another_user_is_enough(tmp_path):
    for name in ("s.db.lidarr-queue", "s.db.lidarr-lock"):
        (tmp_path / name).touch(mode=0o444)
    with store_lock(str(tmp_path / "s.db"), timeout=0):
        pass


def test_a_folder_that_is_not_there_is_named(tmp_path):
    with pytest.raises(LockError, match="cannot open the lock file"):
        store_lock(str(tmp_path / "no" / "s.db")).__enter__()
