"""SQLite goes by the name of the files it keeps beside a database. ``connect`` must not
let it write over one that is a hard link to a song."""

import os
import shutil
import sqlite3
import subprocess
import sys

import pytest

from musefs_common import ForeignSideFile, connect, store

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


@pytest.mark.parametrize("suffix", SUFFIXES)
@pytest.mark.parametrize("way", ["s.db/", "s.db/.", "gone/../s.db", "a.flac/../s.db", "l.db/"])
def test_however_the_path_is_written_what_is_beside_the_store_is_seen(tmp_path, suffix, way):
    _store(tmp_path / "s.db").close()
    os.symlink("s.db/", tmp_path / "l.db")
    song = tmp_path / "a.flac"
    song.write_bytes(b"fLaC" * 1000)
    os.link(song, tmp_path / f"s.db{suffix}")
    with pytest.raises(ForeignSideFile):
        connect(f"{tmp_path}/{way}")
    assert song.read_bytes() == b"fLaC" * 1000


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
    first.close()


def test_a_database_in_memory_has_no_files(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    (tmp_path / ":memory:-wal").write_bytes(b"fLaC")
    for name in (":memory:", b":memory:"):
        connect(name).close()
    assert [path.name for path in tmp_path.iterdir()] == [":memory:-wal"]


def test_a_name_is_that_of_a_file(tmp_path, monkeypatch):
    # Some builds of SQLite would take it for a URI, of m.db.
    monkeypatch.chdir(tmp_path)
    _store("./file:m.db").close()
    connect("file:m.db").close()
    assert [path.name for path in tmp_path.iterdir()] == ["file:m.db"]
    (tmp_path / "file:m.db-wal").write_bytes(b"fLaC" * 10)
    with pytest.raises(ForeignSideFile):
        connect("file:m.db")


@pytest.mark.parametrize("suffix", ["-wal", "-journal"])
def test_one_of_sqlites_that_has_another_name_is_not_opened(tmp_path, suffix):
    # Closing it would drop the locks that this process may have on it.
    _store(tmp_path / "s.db").close()
    side = tmp_path / f"s.db{suffix}"
    magic = b"\x37\x7f\x06\x82" if suffix == "-wal" else bytes.fromhex("d9d505f920a163d7")
    side.write_bytes(magic + bytes(64))
    os.link(side, tmp_path / "copy")
    with pytest.raises(ForeignSideFile):
        connect(str(tmp_path / "s.db"))


def test_a_log_that_is_a_hard_link_keeps_its_changes_as_the_refusal_says(tmp_path):
    writer = _store(tmp_path / "live.db")
    writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    writer.execute("INSERT INTO t VALUES (1)")
    writer.commit()
    # As a power cut leaves it.
    log = tmp_path / "s.db-wal"
    shutil.copy(tmp_path / "live.db", tmp_path / "s.db")
    shutil.copy(tmp_path / "live.db-wal", log)
    os.link(log, tmp_path / "backup")
    before = log.read_bytes()
    with pytest.raises(ForeignSideFile) as refused:
        connect(str(tmp_path / "s.db"))
    assert "may hold its latest changes" in str(refused.value)
    assert "put a copy of it in its place" in str(refused.value)

    shutil.copy(log, tmp_path / "copy")
    os.replace(tmp_path / "copy", log)
    conn = connect(str(tmp_path / "s.db"))
    assert conn.execute("SELECT x FROM t").fetchall() == [(1,)]
    conn.close()
    writer.close()
    assert (tmp_path / "backup").read_bytes() == before


def _assert_locked(path):
    # Another process, as the locks are for those.
    code = "import sqlite3, sys; sqlite3.connect(sys.argv[1], timeout=0).execute('BEGIN IMMEDIATE')"
    other = subprocess.run([sys.executable, "-c", code, str(path)], capture_output=True, text=True)
    assert "database is locked" in other.stderr


@pytest.mark.parametrize("suffix", ["-wal", "-journal"])
@pytest.mark.parametrize("state", ["used", "new", "unreadable"])
def test_a_database_that_is_called_like_a_side_file_keeps_its_locks(
    tmp_path, monkeypatch, suffix, state
):
    path = tmp_path / f"s.db{suffix}"
    holder = sqlite3.connect(path)
    if state != "new":
        holder.execute("CREATE TABLE t (x)")
    holder.execute("BEGIN IMMEDIATE")

    def fail(*_):
        raise OSError("no")

    if state == "unreadable":
        monkeypatch.setattr(os, "read", fail)
    # Of the other two there is nothing to see. SQLite would go on to take them for its own.
    assert store._may_be_sqlites(str(path), suffix) == (state != "used")
    monkeypatch.undo()
    _assert_locked(path)
    if state == "used":
        with pytest.raises(ForeignSideFile):
            connect(str(tmp_path / "s.db"))
        _assert_locked(path)
    holder.close()


@pytest.mark.parametrize("unreadable", [False, True])
def test_a_database_is_left_open_once_however_often_it_is_looked_at(
    tmp_path, monkeypatch, unreadable
):
    path = tmp_path / "s.db-wal"
    conn = sqlite3.connect(path)
    conn.execute("CREATE TABLE t (x)")
    conn.close()
    opened = []
    real = os.open
    monkeypatch.setattr(os, "open", lambda *args: opened.append(args) or real(*args))

    def fail(*_):
        raise OSError("no")

    if unreadable:
        monkeypatch.setattr(os, "read", fail)
    for _ in range(5):
        assert store._may_be_sqlites(str(path), "-wal") == unreadable
    assert len(opened) == 1
    # Another file in its place is looked at anew.
    monkeypatch.undo()
    path.unlink()
    path.write_bytes(bytes(64))
    assert store._may_be_sqlites(str(path), "-wal")
