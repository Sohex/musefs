"""SQLite goes by the name of the files it keeps beside a database. ``connect`` must not
let it write over one that is a hard link to a song."""

import os
import shutil
import sqlite3

import pytest

from musefs_common import ForeignSideFile, connect

SUFFIXES = ("-wal", "-shm", "-journal")


def _store(path):
    conn = sqlite3.connect(path)
    conn.execute("PRAGMA journal_mode = WAL")
    conn.execute("CREATE TABLE t (x)")
    conn.commit()
    return conn


@pytest.mark.parametrize("suffix", SUFFIXES)
@pytest.mark.parametrize("put", [os.link, os.symlink, shutil.copy])
@pytest.mark.parametrize("song", [b"fLaC" + b"\x07" * 20_000, bytes(8192)])
@pytest.mark.parametrize("name", ["s.db", "linked.db"])
def test_a_file_that_is_not_sqlites_is_left_alone(tmp_path, suffix, put, song, name):
    if put is shutil.copy and not any(song):
        pytest.skip("nothing to tell it from one of SQLite's by, and nobody's original")
    _store(tmp_path / "s.db").close()
    os.symlink("s.db", tmp_path / "linked.db")
    original, side = tmp_path / "a.flac", tmp_path / f"s.db{suffix}"
    original.write_bytes(song)
    put(original, side)
    with pytest.raises(ForeignSideFile) as refused:
        connect(str(tmp_path / name))
    assert refused.value.path == str(side)
    assert isinstance(refused.value, sqlite3.Error)
    assert original.read_bytes() == side.read_bytes() == song


def test_a_journal_that_was_cut_off_is_no_obstacle(tmp_path):
    path = tmp_path / "s.db"
    conn = sqlite3.connect(path)
    conn.executescript("PRAGMA cache_size = 1; CREATE TABLE t (x);")
    conn.execute("INSERT INTO t VALUES (zeroblob(100000))")
    conn.commit()
    conn.execute("UPDATE t SET x = zeroblob(200000)")
    journal = (tmp_path / "s.db-journal").read_bytes()
    conn.rollback()
    conn.close()
    # SQLite writes the first 12 bytes last, once the rest is on the disk.
    for head in (journal[:12], bytes(12)):
        (tmp_path / "s.db-journal").write_bytes(head + journal[12:])
        assert any(journal[12:32])
        connect(str(path)).close()


def test_sqlites_own_files_are_no_obstacle(tmp_path):
    first = _store(tmp_path / "s.db")
    assert (tmp_path / "s.db-wal").stat().st_size and (tmp_path / "s.db-shm").stat().st_size
    for suffix in ("", "-wal", "-shm"):
        shutil.copy(tmp_path / f"s.db{suffix}", tmp_path / f"crashed.db{suffix}")
    for name in ("s.db", "crashed.db", "new.db"):
        connect(str(tmp_path / name)).close()
    connect(os.fsencode(tmp_path / "s.db")).close()
    connect(":memory:").close()
    first.close()
