from __future__ import annotations

import os
import sqlite3
import threading
from functools import partial
from pathlib import Path
from urllib.error import HTTPError

import pytest
from musefs_common import ScanError, connect, replace_tags, tags_for_track
from musefs_common.schema import SCHEMA_SQL

from musefs_lidarr import cli_sync
from musefs_lidarr.api import LidarrClient
from musefs_lidarr.cli_import import run as run_import
from musefs_lidarr.cli_sync import run as run_sync
from musefs_lidarr.errors import LidarrApiError
from musefs_lidarr.events import LidarrEvent
from musefs_lidarr.lock import store_lock
from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
from musefs_lidarr.sync import LidarrStats

ENV = {"MUSEFS_LIDARR_URL": "http://lidarr.local", "MUSEFS_LIDARR_API_KEY": "secret"}


class FakeStats:
    def __init__(self, summary_text: str = "synced=1 skipped=0 art_linked=0 skipped_art=0"):
        self._summary_text = summary_text

    def summary(self) -> str:
        return self._summary_text


def test_import_cli_test_event_exits_zero(capsys):
    rc = run_import({"Lidarr_EventType": "Test"})

    assert rc == 0
    assert "test ok" in capsys.readouterr().out


def test_import_cli_creates_symlink(tmp_path):
    src = tmp_path / "src.flac"
    dst = tmp_path / "library" / "dst.flac"
    src.write_bytes(b"audio")

    rc = run_import(
        {
            "Lidarr_SourcePath": str(src),
            "Lidarr_DestinationPath": str(dst),
        }
    )

    assert rc == 0
    assert dst.is_symlink()


def test_sync_cli_test_event_exits_zero(capsys):
    rc = run_sync([], {"Lidarr_EventType": "Test"})

    assert rc == 0
    assert "test ok" in capsys.readouterr().out


def test_sync_cli_unsupported_event_exits_zero(capsys):
    rc = run_sync([], {"Lidarr_EventType": "Grab"})

    assert rc == 0
    assert "unsupported event" in capsys.readouterr().out


def test_sync_cli_track_retag_skips_without_db_or_api(capsys):
    rc = run_sync([], {"Lidarr_EventType": "TrackRetag", "Lidarr_Artist_Id": "5"})

    assert rc == 0
    captured = capsys.readouterr()
    assert "TrackRetag" in captured.err


def test_sync_cli_doctor_reports_success(capsys):
    class SafeClient:
        def metadata_provider_config(self):
            return {"writeAudioTags": "no"}

        def media_management_config(self):
            return {"fileDate": "none", "setPermissionsLinux": False}

    rc = run_sync(
        ["--doctor"],
        {
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
        },
        client_factory=lambda config: SafeClient(),
    )

    assert rc == 0
    assert "doctor ok" in capsys.readouterr().out


def test_sync_cli_doctor_redacts_api_key(capsys):
    def opener(request, timeout):
        raise HTTPError(request.full_url, 401, "Unauthorized", hdrs=None, fp=None)

    rc = run_sync(
        ["--doctor"],
        {
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "supersecret",
        },
        client_factory=lambda config: LidarrClient(config, opener=opener),
    )

    assert rc == 1
    captured = capsys.readouterr()
    assert "supersecret" not in captured.err
    assert "<redacted>" in captured.err


def test_sync_cli_skip_preflight_allows_sync(
    tmp_path, sample_track_file, sample_track, sample_album, sample_artist
):
    calls = []

    class UnsafeClient:
        def track_files(self, **kwargs):
            return [sample_track_file]

        def tracks(self, **kwargs):
            return [sample_track]

        def album(self, album_id):
            return sample_album

        def artist(self, artist_id):
            return sample_artist

        def metadata_provider_config(self):
            raise AssertionError("preflight should be skipped")

        def media_management_config(self):
            raise AssertionError("preflight should be skipped")

    def fake_sync(**kwargs):
        calls.append(kwargs)
        return FakeStats()

    rc = run_sync(
        ["--skip-lidarr-preflight"],
        {
            "Lidarr_EventType": "AlbumDownload",
            "Lidarr_Artist_Id": "10",
            "Lidarr_Album_Id": "20",
            "Lidarr_AddedTrackPaths": sample_track_file["path"],
            "MUSEFS_DB": str(tmp_path / "musefs.db"),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
        },
        client_factory=lambda config: UnsafeClient(),
        sync_runner=fake_sync,
    )

    assert rc == 0
    assert calls
    assert calls[0]["event"].raw_type == "AlbumDownload"


def test_sync_cli_api_backed_event_sync(
    tmp_path, sample_track_file, sample_track, sample_album, sample_artist, capsys
):
    calls = []

    class SafeClient:
        def track_files(self, **kwargs):
            return [sample_track_file]

        def tracks(self, **kwargs):
            return [sample_track]

        def album(self, album_id):
            return sample_album

        def artist(self, artist_id):
            return sample_artist

        def metadata_provider_config(self):
            return {"writeAudioTags": "no"}

        def media_management_config(self):
            return {"fileDate": "none", "setPermissionsLinux": False}

    def fake_sync(**kwargs):
        calls.append(kwargs)
        return FakeStats()

    rc = run_sync(
        [],
        {
            "Lidarr_EventType": "AlbumDownload",
            "Lidarr_Artist_Id": "10",
            "Lidarr_Album_Id": "20",
            "Lidarr_AddedTrackPaths": sample_track_file["path"],
            "MUSEFS_DB": str(tmp_path / "musefs.db"),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
        },
        client_factory=lambda config: SafeClient(),
        sync_runner=fake_sync,
    )

    assert rc == 0
    assert calls[0]["track_files"] == [sample_track_file]
    assert calls[0]["tracks"] == [sample_track]
    assert calls[0]["albums_by_id"] == {20: sample_album}
    assert calls[0]["artists_by_id"] == {10: sample_artist}
    assert (
        "musefs-lidarr-sync: synced=1 skipped=0 art_linked=0 skipped_art=0"
        in capsys.readouterr().out
    )


def test_sync_cli_all_runs_manual_backfill(
    tmp_path, sample_track_file, sample_track, sample_album, sample_artist, capsys
):
    calls = []

    class SafeClient:
        def artists(self):
            return [{**sample_artist, "artistName": "as it was when --all began"}]

        def artist(self, artist_id):
            return sample_artist

        def track_files(self, **kwargs):
            return [sample_track_file]

        def tracks(self, **kwargs):
            return [sample_track]

        def album(self, album_id):
            return sample_album

        def metadata_provider_config(self):
            return {"writeAudioTags": "no"}

        def media_management_config(self):
            return {"fileDate": "none", "setPermissionsLinux": False}

    def fake_sync(**kwargs):
        calls.append(kwargs)
        return LidarrStats(synced=1)

    rc = run_sync(
        ["--all"],
        {
            "MUSEFS_DB": str(tmp_path / "musefs.db"),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
        },
        client_factory=lambda config: SafeClient(),
        sync_runner=fake_sync,
    )

    assert rc == 0
    assert calls[0]["event"].raw_type == "ManualAll"
    assert calls[0]["event"].paths == [sample_track_file["path"]]
    assert calls[0]["artists_by_id"] == {10: sample_artist}
    assert "doctor ok" in capsys.readouterr().out


def test_sync_cli_album_deleted_prunes_without_api(tmp_path, capsys):
    import sqlite3

    from musefs_common import connect
    from musefs_common.schema import SCHEMA_SQL
    from musefs_common.store import replace_tags

    from musefs_lidarr.cli_sync import run
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE

    db = tmp_path / "musefs.db"
    raw = sqlite3.connect(str(db))
    raw.executescript(SCHEMA_SQL)
    raw.commit()
    raw.close()

    conn = connect(str(db))
    try:
        tid = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (CAST('/m/a.flac' AS BLOB), 'flac', 0, 0, 0, 0, 0)"
        ).lastrowid
        replace_tags(conn, tid, [("musicbrainz_albumid", "rg-1"), (MANAGED_KEY, MANAGED_VALUE)])
        conn.commit()
    finally:
        conn.close()

    def boom(_config):
        raise AssertionError("there is no Lidarr to ask")

    rc = run(
        [],
        {
            "Lidarr_EventType": "AlbumDeleted",
            "Lidarr_Artist_DeletedFiles": "True",
            "Lidarr_Album_MBId": "rg-1",
            "MUSEFS_DB": str(db),
        },
        client_factory=boom,
    )

    assert rc == 0
    assert "pruned 1 rows" in capsys.readouterr().out
    conn = connect(str(db))
    try:
        assert conn.execute("SELECT COUNT(*) FROM tracks").fetchone()[0] == 0
    finally:
        conn.close()


def test_sync_cli_delete_without_mbid_is_skipped(tmp_path, capsys):
    from musefs_lidarr.cli_sync import run

    def boom(_config):
        raise AssertionError("must not construct a client")

    rc = run(
        [],
        {
            "Lidarr_EventType": "AlbumDeleted",
            "Lidarr_Artist_DeletedFiles": "True",
            "MUSEFS_DB": str(tmp_path / "musefs.db"),
        },
        client_factory=boom,
    )

    assert rc == 0
    captured = capsys.readouterr()
    assert "no MusicBrainz id" in captured.err
    # No DB was created/opened — the skip happens before any connection.
    assert not (tmp_path / "musefs.db").exists()


@pytest.mark.parametrize("how", ["--all", "event"])
def test_the_rows_a_sync_may_delete_are_read_before_lidarr_is_asked(
    how, db_path, monkeypatch, sample_track_file, sample_track, sample_album, sample_artist
):
    order = []

    class Client:
        def artists(self):
            return [sample_artist]

        def track_files(self, **kwargs):
            order.append("lidarr")
            return [sample_track_file]

        def tracks(self, **kwargs):
            return [sample_track]

        def album(self, album_id):
            return sample_album

        def artist(self, artist_id):
            return sample_artist

    def rows(config):
        order.append("rows")
        return {7: b"/m/a.flac"}

    def sync(**kwargs):
        order.append(kwargs["rows_before"])
        return LidarrStats()

    monkeypatch.setattr("musefs_lidarr.cli_sync.managed_rows", rows)
    env = {
        "MUSEFS_DB": db_path,
        "MUSEFS_LIDARR_URL": "http://lidarr.local",
        "MUSEFS_LIDARR_API_KEY": "secret",
        "Lidarr_EventType": "AlbumDownload",
        "Lidarr_Artist_Id": "10",
        "Lidarr_Album_Id": "20",
    }
    argv = ["--skip-lidarr-preflight", *(["--all"] if how == "--all" else [])]
    assert run_sync(argv, env, client_factory=lambda config: Client(), sync_runner=sync) == 0
    assert order == ["rows", "lidarr", {7: b"/m/a.flac"}]


class Artists:
    """A Lidarr with ``count`` artists of one file each. ``broken`` are those it fails for."""

    def __init__(self, count, broken=()):
        self.ids, self.broken = range(1, count + 1), broken
        self.asked = []

    def artists(self):
        return [{"id": n} for n in self.ids]

    def artist(self, artist_id):
        return {"id": artist_id}

    def track_files(self, *, artist_id):
        self.asked.append(artist_id)
        if artist_id in self.broken:
            raise LidarrApiError("Lidarr API request failed with HTTP 500")
        return [{"id": artist_id, "albumId": artist_id, "path": f"/m/{artist_id}.flac"}]

    def tracks(self, *, artist_id):
        return []

    def album(self, album_id):
        return {"id": album_id}


def sync_all(client, tmp_path, runner):
    env = {**ENV, "MUSEFS_DB": str(tmp_path / "s.db")}
    argv = ["--all", "--skip-lidarr-preflight"]
    return run_sync(argv, env, client_factory=lambda _: client, sync_runner=runner)


def test_all_goes_on_after_an_artist_that_fails(tmp_path, capsys):
    """One can have been deleted since the list was made, or have a file that cannot be read."""
    client = Artists(9, broken=(2, 3, 5))
    synced = []

    def runner(*, event, **_kwargs):
        if event.paths == ["/m/7.flac"]:
            raise ScanError("failed", binary="musefs", target="/m/7.flac", returncode=1)
        synced.extend(event.paths)
        return LidarrStats(synced=1)

    assert sync_all(client, tmp_path, runner) == 1
    assert synced == [f"/m/{n}.flac" for n in (1, 4, 6, 8, 9)]
    out, err = capsys.readouterr()
    assert "synced=5" in out
    assert "artist 2 was not synced: Lidarr API request failed with HTTP 500" in err
    assert "artist 7 was not synced" in err
    assert "4 artist(s) failed" in err


def test_all_gives_up_when_nothing_works(tmp_path, capsys):
    client = Artists(50, broken=range(3, 51))
    assert sync_all(client, tmp_path, lambda **_: LidarrStats(synced=1)) == 1
    assert client.asked == [1, 2, 3, 4, 5]
    out, err = capsys.readouterr()
    assert "synced=2" in out
    assert "gave up at artist 5 of 50" in err


def test_another_sync_gets_in_between_two_artists_of_all(tmp_path):
    """And is not held up until the last (#869)."""
    order, waits = [], threading.Event()
    threads = []

    def other():
        with store_lock(str(tmp_path / "s.db"), printer=lambda _: waits.set()):
            order.append("event")

    def runner(*, event: LidarrEvent, **_kwargs):
        order.append(event.paths[0])
        if len(order) == 2:
            threads.append(threading.Thread(target=other))
            threads[0].start()
            assert waits.wait(10)
        return LidarrStats()

    assert sync_all(Artists(4), tmp_path, runner) == 0
    threads[0].join()
    assert order == ["/m/1.flac", "/m/2.flac", "event", "/m/3.flac", "/m/4.flac"]


@pytest.mark.parametrize("event", ["AlbumDownload", "AlbumDeleted"])
def test_an_event_asks_nothing_until_it_has_the_store(event, tmp_path, monkeypatch, capsys):
    db = str(tmp_path / "s.db")
    lock = partial(store_lock, timeout=0.1)
    monkeypatch.setattr("musefs_lidarr.cli_sync.store_lock", lock)
    env = {**ENV, "MUSEFS_DB": db, "Lidarr_EventType": event, "Lidarr_Album_Id": "20"}
    env.update(Lidarr_Album_MBId="rg-1", Lidarr_Artist_DeletedFiles="True")
    with store_lock(db):  # a client with nothing to ask
        rc = run_sync(["--skip-lidarr-preflight"], env, client_factory=lambda _: object())
    assert rc == 1
    assert "another sync has held" in capsys.readouterr().err


def test_what_goes_wrong_is_a_message(tmp_path, capsys):
    def runner(**_kwargs):
        raise ScanError("timeout", binary="musefs", target="/m", timeout=600)

    env = {**ENV, "MUSEFS_DB": str(tmp_path / "s.db"), "Lidarr_EventType": "AlbumDownload"}
    client = Artists(1)
    client.album = lambda album_id: {"id": 1}
    client.track_files = lambda **_: []
    client.tracks = lambda **_: []
    env["Lidarr_Album_Id"] = "1"
    argv = ["--skip-lidarr-preflight"]
    assert run_sync(argv, env, client_factory=lambda _: client, sync_runner=runner) == 1
    assert "gave no sign of life for 600s" in capsys.readouterr().err


def test_all_leaves_a_file_of_two_artists_to_the_first(tmp_path, capsys):
    """Each has a turn of its own, and the second would write over what the first wrote."""
    client = Artists(3)
    shared = tmp_path / "shared.flac"
    for name in ("one.flac", "two.flac"):
        (tmp_path / name).symlink_to(shared)
    names = {1: "one.flac", 2: "two.flac", 3: "own.flac"}
    client.track_files = lambda *, artist_id: [
        {"id": artist_id, "albumId": artist_id, "path": str(tmp_path / names[artist_id])}
    ]
    synced = []

    def runner(*, event, **_kwargs):
        synced.extend(event.paths)
        return LidarrStats()

    assert sync_all(client, tmp_path, runner) == 0
    assert synced == [str(tmp_path / name) for name in ("one.flac", "own.flac")]
    assert "two.flac: it is a file of artist 1 as well" in capsys.readouterr().err


def test_all_passes_over_artists_that_lidarr_no_longer_has(tmp_path, capsys):
    """Deleted since the list was made. That is no failure, however many there are."""
    client = Artists(6)

    def artist(artist_id):
        if artist_id < 6:
            raise LidarrApiError("Lidarr API request failed with HTTP 404", status=404)
        return {"id": artist_id}

    client.artist = artist
    synced = []

    def runner(*, event, **_kwargs):
        synced.extend(event.paths)
        return LidarrStats()

    assert sync_all(client, tmp_path, runner) == 0
    assert client.asked == [6]
    assert synced == ["/m/6.flac"]
    assert "artist 5 is no longer in Lidarr" in capsys.readouterr().err


def test_all_deletes_nothing_for_a_file_that_another_artist_has(db_path, tmp_path, make_track):
    """The second artist's track moved to a file that the first has too. Its row is the
    first's, and the row it had is the only one with the track."""
    rows = {name: str(tmp_path / f"{name}.flac") for name in ("shared", "own", "old")}
    ids = {}
    for name, path in rows.items():
        Path(path).write_bytes(b"")
        ids[name] = make_track(path)
    files = {
        1: [{"id": 1, "albumId": 1, "artistId": 1, "path": rows["shared"]}],
        2: [
            {"id": 2, "albumId": 2, "artistId": 2, "path": rows["shared"]},
            {"id": 3, "albumId": 2, "artistId": 2, "path": rows["own"]},
        ],
    }
    conn = connect(db_path)
    tags = {
        MANAGED_KEY: MANAGED_VALUE,
        "musicbrainz_releasegroupid": "group-2",
        "musicbrainz_trackid": "recording-2",
    }
    replace_tags(conn, ids["old"], list(tags.items()))
    for name, path in rows.items():  # as a scan has them, or no row stands in for another
        now = os.stat(path)
        conn.execute(
            "UPDATE tracks SET backing_mtime_ns = ?, backing_ctime_ns = ? WHERE id = ?",
            (now.st_mtime_ns, now.st_ctime_ns, ids[name]),
        )
    conn.commit()

    client = Artists(2)
    client.track_files = lambda *, artist_id: files[artist_id]
    client.tracks = lambda *, artist_id: [
        {"trackFileId": file["id"], "title": "T", "foreignRecordingId": f"recording-{file['id']}"}
        for file in files[artist_id]
    ]
    client.album = lambda n: {"id": n, "title": f"Album {n}", "foreignAlbumId": f"group-{n}"}
    env = {**ENV, "MUSEFS_DB": db_path, "MUSEFS_LIDARR_AUTOSCAN": "0"}
    env["MUSEFS_LIDARR_TAGS"] = "replace"  # which deletes the most
    argv = ["--all", "--skip-lidarr-preflight"]
    assert run_sync(argv, env, client_factory=lambda _: client) == 0
    try:
        for name, group in {"old": "group-2", "own": "group-2", "shared": "group-1"}.items():
            stored = {tag.key: tag.value for tag in tags_for_track(conn, ids[name])}
            assert stored["musicbrainz_releasegroupid"] == group
    finally:
        conn.close()


@pytest.mark.parametrize("turn", ["before", "after"])
@pytest.mark.parametrize("other", ["has it", "gets it later", "is gone", "does not answer"])
def test_all_keeps_the_row_of_a_file_that_another_artist_has(
    db_path, tmp_path, make_track, turn, other
):
    """One file was the first artist's and is another's now. The first one's upgrade took its
    row, and without a scan nothing made another."""
    if (turn, other) == ("before", "gets it later"):
        pytest.skip("it is not asked before")
    first, second = (1, 2) if turn == "before" else (2, 1)
    conn = connect(db_path)
    paths = {name: tmp_path / f"{name}.flac" for name in ("shared", "new")}
    ids = {name: make_track(str(path)) for name, path in paths.items()}
    for name, path in paths.items():
        path.write_bytes(b"")
        now = path.stat()
        conn.execute(
            "UPDATE tracks SET backing_mtime_ns = ?, backing_ctime_ns = ? WHERE id = ?",
            (now.st_mtime_ns, now.st_ctime_ns, ids[name]),
        )
    # Edited, so that the other artist's own turn does not make it that artist's.
    mine = {
        MANAGED_KEY: MANAGED_VALUE,
        "musicbrainz_releasegroupid": f"group-{first}",
        "musicbrainz_trackid": f"recording-{first}",
        "mood": "calm",
    }
    replace_tags(conn, ids["shared"], list(mine.items()))
    conn.commit()
    has = {first: "new", second: "shared"}

    asked = []

    def track_files(*, artist_id):
        asked.append(artist_id)
        if other == "gets it later" and artist_id == second and asked.count(second) == 1:
            return []
        if artist_id == second and other in ("is gone", "does not answer"):
            status = 404 if other == "is gone" else 500
            raise LidarrApiError(f"HTTP {status}", status=status)
        path = str(tmp_path / f"{has[artist_id]}.flac")
        return [{"id": artist_id, "albumId": artist_id, "artistId": artist_id, "path": path}]

    client = Artists(2)
    client.track_files = track_files
    client.tracks = lambda *, artist_id: [
        {"trackFileId": artist_id, "title": "T", "foreignRecordingId": f"recording-{artist_id}"}
    ]
    client.album = lambda n: {"id": n, "title": f"Album {n}", "foreignAlbumId": f"group-{n}"}
    env = {**ENV, "MUSEFS_DB": db_path, "MUSEFS_LIDARR_AUTOSCAN": "0"}
    # Both delete it: "keep" would move the tags to the first artist's new file.
    env["MUSEFS_LIDARR_TAGS"] = "replace"
    argv = ["--all", "--skip-lidarr-preflight"]
    code = run_sync(argv, env, client_factory=lambda _: client)
    assert code == (other == "does not answer")
    left = conn.execute("SELECT COUNT(*) FROM tracks WHERE id = ?", (ids["shared"],)).fetchone()
    conn.close()
    assert left == (0 if other == "is gone" else 1,)


def test_all_asks_for_the_files_of_others_again_before_that_is_long_ago(monkeypatch):
    """Lidarr can have given one a file since. But to ask for them all takes a while itself."""
    now = 0
    monkeypatch.setattr(cli_sync, "monotonic", lambda: now)
    client = Artists(3)
    has = client.track_files

    def slowly(*, artist_id):
        nonlocal now
        now += 2
        return has(artist_id=artist_id)

    client.track_files = slowly
    files = cli_sync._Files(client, [1, 2, 3])
    paths = {"/m/1.flac", "/m/2.flac", "/m/3.flac", "/m/new.flac"}
    assert files.of_others(2, paths) == {"/m/1.flac", "/m/3.flac"}
    assert files.of_others(2, {"/m/2.flac"}) == set()
    now += 59
    assert files.of_others(1, paths) == {"/m/2.flac", "/m/3.flac"}
    assert client.asked == [1, 2, 3]
    now += 1
    has = lambda *, artist_id: [{"path": "/m/new.flac"}]
    assert files.of_others(1, paths) == {"/m/new.flac"}


@pytest.mark.parametrize("made", ["not there", "empty"])
def test_files_that_are_not_there_are_no_failure_before_the_first_scan(made, tmp_path, capsys):
    """Three in a row, and `--all` would give up, and say that the store has to be migrated."""
    db = tmp_path / "s.db"
    if made == "empty":
        db.write_bytes(b"")
    env = {**ENV, "MUSEFS_DB": str(db), "MUSEFS_BIN": str(tmp_path / "not-run")}
    client = Artists(4)
    argv = ["--all", "--skip-lidarr-preflight"]
    assert run_sync(argv, env, client_factory=lambda _: client) == 0
    out, err = capsys.readouterr()
    assert "synced=0 skipped=4" in out
    assert err.count("not scanned, not there") == 4
    assert "migrate" not in err
    assert db.exists() == (made == "empty")


@pytest.mark.parametrize("made", ["not there", "empty"])
def test_without_autoscan_a_store_that_is_not_there_is_a_failure(made, tmp_path, capsys):
    db = tmp_path / "s.db"
    if made == "empty":
        db.write_bytes(b"")
    env = {**ENV, "MUSEFS_DB": str(db), "MUSEFS_LIDARR_AUTOSCAN": "0"}
    client = Artists(1)
    argv = ["--all", "--skip-lidarr-preflight"]
    assert run_sync(argv, env, client_factory=lambda _: client) == 1
    err = capsys.readouterr().err
    assert "there is no store at" in err and "musefs scan" in err
    assert "migrate" not in err
    assert db.exists() == (made == "empty")


def test_a_delete_before_the_first_scan_has_nothing_to_delete(tmp_path, capsys):
    db = tmp_path / "s.db"
    env = {"MUSEFS_DB": str(db), "Lidarr_EventType": "AlbumDeleted"}
    env.update(Lidarr_Album_MBId="rg-1", Lidarr_Artist_DeletedFiles="True")
    assert run_sync([], env) == 0
    assert "pruned 0 rows" in capsys.readouterr().out
    assert not db.exists()


def store_with_a_managed_track(tmp_path):
    db = str(tmp_path / "s.db")
    conn = sqlite3.connect(db)
    conn.executescript(SCHEMA_SQL)
    conn.execute(
        "INSERT INTO tracks (id, backing_path, format, audio_offset, audio_length, "
        "backing_size, backing_mtime_ns, updated_at) VALUES (1, x'2f', 'flac', 0, 0, 0, 0, 0)"
    )
    tags = [("musicbrainz_releasegroupid", "rg-1"), ("musicbrainz_artistid", "a-1")]
    replace_tags(conn, 1, [*tags, (MANAGED_KEY, MANAGED_VALUE)])
    conn.commit()
    return conn, {**ENV, "MUSEFS_DB": db, "Lidarr_Artist_MBId": "a-1"}


@pytest.mark.parametrize("value", ["False", None])
@pytest.mark.parametrize("event", ["AlbumDeleted", "ArtistDeleted"])
def test_a_delete_that_keeps_the_files_keeps_their_tracks(tmp_path, capsys, event, value):
    conn, env = store_with_a_managed_track(tmp_path)
    env.update(Lidarr_EventType=event, Lidarr_Album_MBId="rg-1")
    if value is not None:
        env["Lidarr_Artist_DeletedFiles"] = value
    assert run_sync([], env, client_factory=lambda _: pytest.fail("asked")) == 0
    assert "did not delete the files, so their tracks stay" in capsys.readouterr().out
    assert conn.execute("SELECT count(*) FROM tracks").fetchone() == (1,)


@pytest.mark.parametrize(
    ("event", "asked"),
    [("AlbumDeleted", {"album_mbid": "rg-1"}), ("ArtistDeleted", {"artist_mbid": "a-1"})],
)
@pytest.mark.parametrize("answers", [True, False])
def test_a_delete_asks_lidarr_what_it_has_now(tmp_path, capsys, event, asked, answers):
    conn, env = store_with_a_managed_track(tmp_path)
    env.update(Lidarr_EventType=event, Lidarr_Artist_DeletedFiles="True", Lidarr_Album_MBId="rg-1")

    class Client:
        def files_now(self, **kwargs):
            assert kwargs == asked
            if not answers:
                raise LidarrApiError("Lidarr API request failed with HTTP 500")
            return []

    assert run_sync([], env, client_factory=lambda _: Client()) == (0 if answers else 1)
    assert conn.execute("SELECT count(*) FROM tracks").fetchone() == (0 if answers else 1,)
    assert ("HTTP 500" in capsys.readouterr().err) == (not answers)
